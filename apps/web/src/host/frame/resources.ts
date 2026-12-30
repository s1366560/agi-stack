import { sharedModules } from '@agistack/plugin-bundler/shared';
import { parse } from 'es-module-lexer/js';

const MAX_FILES = 128;
const MAX_BYTES = 16 * 1024 * 1024;
const MAX_URL = 2048;
type Kind = 'module' | 'style';
type Enqueue = (url: string, kind: Kind) => void;
type Bindings = Readonly<Record<string, string>>;
type Resource = { kind: Kind; directory: string; imports?: Bindings };

async function fetchText(url: string, kind: Kind, signal: AbortSignal, budget: { bytes: number }) {
  signal.throwIfAborted();
  const response = await fetch(url, {
    signal, credentials: 'same-origin', mode: 'same-origin', redirect: 'error',
  });
  const mime = response.headers.get('content-type')?.split(';')[0].trim().toLowerCase();
  const valid = kind === 'style' ? mime === 'text/css' :
    mime === 'text/javascript' || mime === 'application/javascript';
  if (!response.ok || response.redirected || (response.url && response.url !== url) ||
      !valid || !response.body || Number(response.headers.get('content-length')) > budget.bytes) {
    await response.body?.cancel();
    throw Error('Invalid plugin resource response');
  }

  const reader = response.body.getReader();
  const decoder = new TextDecoder('utf-8', { fatal: true });
  let text = '';
  try {
    for (;;) {
      const { done, value } = await reader.read();
      signal.throwIfAborted();
      if (done) return text + decoder.decode();
      budget.bytes -= value.byteLength;
      if (budget.bytes < 0) throw Error('Plugin resources exceed size limit');
      text += decoder.decode(value, { stream: true });
    }
  } catch (error) {
    await reader.cancel().catch(() => {});
    throw error;
  } finally {
    reader.releaseLock();
  }
}

// The bundler appends this literal export after Rollup has produced the entry.
// Never evaluate a plugin to obtain its styles. Replace the entire array because
// relative URL construction with the guest module's blob: base would throw.
function styleExport(source: string, start: number, url: string, enqueue: Enqueue) {
  const open = /\s*=\s*\[\s*/y;
  const asset = /new\s+URL\(\s*(["'])(\.\/assets\/[\w.-]+\.[\w-]{8}\.css)\1\s*,\s*import\.meta\.url\s*\)\.href\s*/y;
  const comma = /,\s*/y;
  open.lastIndex = start;
  if (!open.test(source)) throw Error('Invalid plugin stylesheet list');
  const urls: string[] = [];
  let end = open.lastIndex;
  while (source[end] !== ']') {
    if (urls.length) {
      comma.lastIndex = end;
      if (!comma.test(source)) throw Error('Invalid plugin stylesheet list');
      end = comma.lastIndex;
    }
    asset.lastIndex = end;
    const match = asset.exec(source);
    if (!match || urls.length >= MAX_FILES) throw Error('Invalid plugin stylesheet');
    const href = new URL(match[2], url).href;
    enqueue(href, 'style');
    urls.push(href);
    end = asset.lastIndex;
  }
  return { start, end: end + 1, value: ' = ' + JSON.stringify(urls) };
}

function rewriteModule(source: string, url: string, enqueue: Enqueue, dependency: (name: string) => string) {
  const [imports, exports] = parse(source);
  const edits = [];
  const styles = exports.find(item => item.n === '__agistack_styles');
  if (styles) edits.push(styleExport(source, styles.e, url, enqueue));
  for (const item of imports) {
    // Self-referential worker chunks need their own guest blob URL.
    if (item.d === -2) continue;
    if (!item.n || item.t > 3) throw Error('Unsupported plugin module import');
    if (sharedModules.includes(item.n)) continue;
    let href: string;
    if (/^\.{1,2}\/[\w./-]+\.m?js$/i.test(item.n)) {
      href = new URL(item.n, url).href;
      enqueue(href, 'module');
    } else {
      href = dependency(item.n);
    }
    // Dynamic import offsets include the quotes, static import offsets don't.
    edits.push({ start: item.s, end: item.e, value: item.d < 0 ? href : JSON.stringify(href) });
    if (edits.length > 4096) throw Error('Too many plugin module imports');
  }
  let output = '';
  let cursor = 0;
  for (const edit of edits.sort((a, b) => a.start - b.start)) {
    if (edit.start < cursor) throw Error('Invalid plugin module syntax');
    output += source.slice(cursor, edit.start) + edit.value;
    cursor = edit.end;
  }
  return output + source.slice(cursor);
}

const MAX_CONCURRENCY = 6;

/** Load a graph-authorized entry as data. Only the sandbox evaluates its ESM. */
export async function frameResources(url: string, signal: AbortSignal, scopes: Readonly<Record<string, Bindings>> = {}) {
  signal.throwIfAborted();
  const queue = new Map<string, Resource>();
  const pending: string[] = [];
  const styleOrder: string[] = [];
  const styleTexts = new Map<string, string>();
  const prefixes = Object.keys(scopes);
  const waiters: (() => void)[] = [];
  const wake = () => {
    while (waiters.length) waiters.shift()!();
  };
  function add(href: string, resource: Resource) {
    if (!href.startsWith(resource.directory) || href.length > MAX_URL) throw Error('Invalid plugin asset path');
    if (!queue.has(href)) {
      if (queue.size >= MAX_FILES) throw Error('Too many plugin assets');
      queue.set(href, resource);
      if (resource.kind === 'style') styleOrder.push(href);
      pending.push(href);
      wake();
    }
  }
  // Only a validated entry starts a new package scope. Relative chunks
  // inherit its directory and imports, never the caller's other grants.
  function entryUrl(path: string) {
    const entry = new URL(path, location.origin);
    if (entry.origin !== location.origin || entry.username || entry.password ||
        !/^\/[\w./-]+\.m?js$/i.test(entry.href.slice(location.origin.length))) {
      throw Error('Invalid plugin module URL');
    }
    const prefix = prefixes.find(key => entry.pathname.startsWith(key));
    add(entry.href, { kind: 'module', directory: new URL('./', entry).href, imports: prefix ? scopes[prefix] : undefined });
    return entry.href;
  }
  entryUrl(url);
  const modules: Record<string, string> = {};
  const budget = { bytes: MAX_BYTES };
  let remaining = MAX_BYTES;
  const local = new AbortController();
  const onParentAbort = () => local.abort(signal.reason);
  signal.addEventListener('abort', onParentAbort, { once: true });
  let firstError: unknown;
  let hasError = false;
  let active = 0;

  const fail = (err: unknown) => {
    if (!hasError) {
      hasError = true;
      firstError = err;
      local.abort(err);
      wake();
    }
  };

  const worker = async () => {
    for (;;) {
      if (hasError || local.signal.aborted) return;
      const href = pending.shift();
      if (!href) {
        if (active === 0) return;
        await new Promise<void>(resolve => { waiters.push(resolve); });
        continue;
      }
      const { kind, directory, imports } = queue.get(href)!;
      active++;
      try {
        const source = await fetchText(href, kind, local.signal, budget);
        if (hasError || local.signal.aborted) return;
        if (kind === 'style') {
          styleTexts.set(href, source);
          remaining -= source.length;
        } else {
          const enqueue: Enqueue = (path, nextKind) => add(path, { kind: nextKind, directory, imports });
          modules[href] = rewriteModule(source, href, enqueue, name => {
            if (!imports || !Object.hasOwn(imports, name)) throw Error('Invalid plugin module import');
            return entryUrl(imports[name]);
          });
          remaining -= modules[href].length;
        }
        if (remaining < 0) throw Error('Plugin resources exceed size limit');
      } catch (err) {
        fail(err);
        return;
      } finally {
        active--;
        if (pending.length === 0 && active === 0) wake();
      }
    }
  };

  try {
    await Promise.all(Array.from({ length: MAX_CONCURRENCY }, worker));
  } finally {
    signal.removeEventListener('abort', onParentAbort);
  }
  if (hasError) throw firstError;
  signal.throwIfAborted();
  const styles = styleOrder.map(href => styleTexts.get(href)!);
  return { modules, styles };
}

