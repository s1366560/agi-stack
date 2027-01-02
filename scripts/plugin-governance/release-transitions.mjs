// Mirrors CompatibilityStore::evaluate_for_profile and the active-manifest
// checks in lifecycle/install/parallel_checks.rs. The publisher has no live
// registry. Instead, test each reachable choice of already enabled providers.
import { trySatisfiesRange } from './semver.mjs';

export function targets(id, manifest) {
  return [id, ...(manifest?.provides ?? []),
    ...(manifest?.events?.handles ?? []).map(({ topic }) => `event:${topic}`)];
}

export function accepts(consumer, dep, provider, version) {
  const protocol = consumer?.manifest?.delivery?.requires?.[dep.target];
  return Boolean(version)
    && (protocol === undefined || provider?.manifest?.delivery?.provides?.[dep.target] === protocol)
    && (!dep.version_range || trySatisfiesRange(version, dep.version_range).matched);
}

export function platforms(manifest, fallback = []) {
  return manifest?.compatibility?.platforms ?? manifest?.contracts?.platforms ?? manifest?.platforms ?? fallback;
}

function supports(plugin, { os, profile }) {
  const listed = platforms(plugin?.manifest);
  return !listed.length || listed.some(value => {
    const p = value.trim().toLowerCase();
    return p === '*' || p === 'all' || p === os || p === profile ||
      (p === 'web' && ['cloud', 'desktop'].includes(profile));
  });
}

const hosts = ['desktop', 'cloud', 'headless', 'acp'].flatMap(profile =>
  ['linux', 'macos', 'windows'].map(os => ({ os, profile })));

export function shareHost(consumer, provider) {
  return hosts.some(host => supports(consumer, host) && supports(provider, host));
}

// Group equivalent hosts before solving. The OS and profile belong to one
// host throughout an installation, including transitive dependency paths.
export function* hostSelections(plugins, previous = new Map()) {
  const seen = new Set();
  for (const host of hosts) {
    const select = entries => [...entries].filter(([, plugin]) => supports(plugin, host)).map(([id]) => id);
    const next = select(plugins);
    const prior = select(previous);
    const key = JSON.stringify([next, prior]);
    if (seen.has(key)) continue;
    seen.add(key);
    yield { next: new Set(next), prior: new Set(prior), host: host.os + '/' + host.profile };
  }
}

// Each reported conflict is also a witness. At least one of the named
// packages must be absent in every valid subset of this installation.
function conflict(active) {
  const owners = new Map();
  for (const [id, plugin] of active) {
    for (const key of targets(id, plugin.manifest)) {
      const other = owners.get(key);
      if (other && other !== id) {
        return { remove: [id, other], message: `conflicting providers ${other} and ${id} for ${key}` };
      }
      owners.set(key, id);
    }
  }
  const done = new Set();
  const path = new Set();
  function walk(id) {
    if (done.has(id)) return;
    if (path.has(id)) {
      const ids = [...path];
      const cycle = ids.slice(ids.indexOf(id));
      return { remove: cycle, message: 'circular dependency on ' + cycle.join(' -> ') };
    }
    path.add(id);
    const caller = active.get(id);
    for (const dep of caller.dependencies ?? []) {
      const owner = owners.get(dep.target);
      const provider = active.get(owner);
      if (!accepts(caller, dep, provider, provider?.version)) {
        if (dep.optional) continue;
        return { remove: [id], missing: dep.target, id,
          message: `${id}@${caller.version} requires unavailable provider ${dep.target}` };
      }
      const blocked = walk(owner);
      if (blocked) return blocked;
    }
    path.delete(id);
    done.add(id);
  }
  for (const id of active.keys()) {
    const blocked = walk(id);
    if (blocked) return blocked;
  }
}

// Branch only on a real conflict. Once a set is valid every smaller valid
// installation can be extended to it in dependency order, without rebinding
// an existing provider. Stop there instead of enumerating the power set.
function* installations(active, seen = new Set()) {
  const key = JSON.stringify([...active.keys()]);
  if (seen.has(key)) return;
  seen.add(key);
  const blocked = conflict(active);
  if (!blocked) {
    yield active;
    return;
  }
  for (const id of blocked.remove) {
    const subset = new Map(active);
    subset.delete(id);
    yield* installations(subset, seen);
  }
}

// A missing prerequisite may be prepared from the catalog. It must install
// before this step, and must leave both endpoints valid for reverse rollback.
function* replace(active, id, candidate, additions, failure) {
  const updated = new Map(active).set(id, candidate);
  const blocked = conflict(updated);
  if (!blocked) {
    if (!conflict(active)) yield updated;
    return;
  }
  failure.issue ??= { ...blocked, id: blocked.id ?? id };
  if (!blocked.missing) return;
  for (const [key, provider] of additions) {
    if (active.has(key) || !targets(key, provider.manifest).includes(blocked.missing)) continue;
    yield* replace(new Map(active).set(key, provider), id, candidate, additions, failure);
  }
}

// A legal final graph does not imply there is a first update. Try each
// single-package step against the installed graph, remembering dead ends.
// Reversing a successful path visits the very same validated graphs.
function sequence(active, pending, candidates, additions, failure, visited = new Set()) {
  if (!pending.length) return true;
  const key = JSON.stringify([pending, [...active.keys()].sort()]);
  if (visited.has(key)) return false;
  visited.add(key);
  for (const id of pending) {
    for (const next of replace(active, id, candidates.get(id), additions, failure)) {
      if (sequence(next, pending.filter(p => p !== id), candidates, additions, failure, visited)) return true;
    }
  }
  return false;
}

// Factor independent components across both releases. Unrelated alternate
// providers cannot influence the path or multiply the number of orders.
function* components(previous, candidates, changed) {
  const edges = new Map();
  for (const [id, plugin] of [...previous, ...candidates]) {
    for (const target of [...targets(id, plugin.manifest), ...(plugin.dependencies ?? []).map(d => d.target)]) {
      for (const [a, b] of [[id, target], [target, id]]) {
        if (!edges.has(a)) edges.set(a, new Set());
        edges.get(a).add(b);
      }
    }
  }
  const visited = new Set();
  for (const root of changed) {
    if (visited.has(root)) continue;
    const connected = new Set([root]);
    for (const id of connected) {
      visited.add(id);
      for (const next of edges.get(id) ?? []) connected.add(next);
    }
    yield connected;
  }
}

// An optional edge only participates if it closes a path in a reachable
// installation. Following every market alias at once would fabricate paths
// through mutually exclusive providers. First solve the mandatory graph,
// then walk only compatible bindings within each resulting installation.
export function cyclicOptionals(providers, versions, opaque) {
  const eligible = new Map();
  const roots = [];
  for (const [id, version] of versions) {
    if (!version || opaque.has(id)) continue;
    const plugin = providers.plugins.get(id);
    if (plugin.dependencies?.some(dep => dep.optional)) roots.push(id);
    eligible.set(id, { ...plugin, version });
  }
  const cyclic = new Set();
  for (const connected of components(new Map(), eligible, roots)) {
    const required = new Map();
    for (const [id, plugin] of eligible) {
      if (connected.has(id)) required.set(id, {
        ...plugin, dependencies: plugin.dependencies?.filter(dep => !dep.optional),
      });
    }
    for (const active of installations(required)) {
      const owners = new Map();
      for (const [id, plugin] of active) {
        for (const key of targets(id, plugin.manifest)) owners.set(key, plugin);
      }
      function resolve(caller, dep) {
        const provider = owners.get(dep.target);
        return accepts(caller, dep, provider, provider?.version) ? provider.id : null;
      }
      for (const id of active.keys()) {
        const caller = eligible.get(id);
        for (const dep of caller.dependencies ?? []) {
          if (!dep.optional || cyclic.has(dep)) continue;
          const pending = new Set([resolve(caller, dep)]);
          for (const next of pending) {
            if (!next) continue;
            if (next === id) {
              cyclic.add(dep);
              break;
            }
            const other = eligible.get(next);
            for (const edge of other.dependencies ?? []) pending.add(resolve(other, edge));
          }
        }
      }
    }
  }
  return cyclic;
}

export function transitionIssue(providers, version, predecessors, published, opaque) {
  if (!predecessors.size) return;
  const candidates = new Map();
  const previous = new Map(predecessors);
  for (const [id, plugin] of providers.plugins) {
    if (!version(id) || opaque.has(id)) continue;
    const next = { ...plugin, version: version(id) };
    candidates.set(id, next);
    if (!published.has(id)) previous.set(id, next);
  }
  for (const connected of components(previous, candidates, predecessors.keys())) {
    const relevant = ([id]) => connected.has(id);
    const before = new Map([...previous].filter(relevant));
    const after = new Map([...candidates].filter(relevant));
    for (const { next, prior, host } of hostSelections(after, before)) {
      const originals = new Map([...before].filter(([id]) => prior.has(id)));
      const additions = new Map([...after].filter(([id]) => next.has(id)));
      for (const active of installations(originals)) {
        const pending = [...active.keys()].filter(id => predecessors.has(id));
        const unsupported = pending.find(id => !next.has(id));
        if (unsupported) return { id: unsupported, message: `${unsupported} no longer supports ${host}` };
        const failure = {};
        if (!sequence(active, pending, after, additions, failure)) {
          const { id, message } = failure.issue;
          const detail = pending.length > 1 ? ' (requires a simultaneous provider and consumer transition)' : '';
          return { id, message: message + ' on ' + host + detail };
        }
      }
    }
  }
}
