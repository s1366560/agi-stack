import { useEffect, useLayoutEffect, useMemo, useState } from 'react';
import { Copy, FileCode2, FileDiff, PackageCheck, RefreshCw, RotateCcw, Trash2 } from 'lucide-react';
import type {
  HostViewContext,
  PluginSlotProps,
  PluginUiSdk,
  RightbarTabProps,
} from '@agistack/plugin-ui-sdk';
import { Button, MarkdownBody } from '@agistack/ui-primitives';
import type { WorkspaceChangeDto } from '@agistack/dev-workspace-contracts/generated/WorkspaceChangeDto';
import { RevertDialog } from './RevertDialog';
import { lookupDeliverablesMessage } from './locale';
import type { DeliverablesMessageKey } from './locale';
import { changeKey, diffLineClass, useChanges } from './useChanges';

export interface ChangesReviewTabProps {
  sdk: PluginUiSdk;
  host?: Pick<HostViewContext, 'onOpenFile' | 'onNotify'>;
  params?: Record<string, unknown>;
  tab?: RightbarTabProps;
  revision: number;
  fullPage?: boolean;
}

interface SplitRow {
  left: string;
  leftKind: 'ctx' | 'del' | 'meta' | 'empty';
  right: string;
  rightKind: 'ctx' | 'add' | 'meta' | 'empty';
}

function buildSplitRows(diff: string): SplitRow[] {
  const lines = diff.split('\n');
  const rows: SplitRow[] = [];
  let i = 0;
  while (i < lines.length) {
    const line = lines[i];
    if (line.startsWith('@@') || line.startsWith('+++') || line.startsWith('---')) {
      rows.push({ left: line, leftKind: 'meta', right: line, rightKind: 'meta' });
      i += 1;
      continue;
    }
    if (line.startsWith('-')) {
      const dels: string[] = [];
      const adds: string[] = [];
      while (i < lines.length && lines[i].startsWith('-') && !lines[i].startsWith('---')) {
        dels.push(lines[i].slice(1));
        i += 1;
      }
      while (i < lines.length && lines[i].startsWith('+') && !lines[i].startsWith('+++')) {
        adds.push(lines[i].slice(1));
        i += 1;
      }
      const maxLen = Math.max(dels.length, adds.length);
      for (let k = 0; k < maxLen; k += 1) {
        rows.push({
          left: dels[k] ?? '',
          leftKind: k < dels.length ? 'del' : 'empty',
          right: adds[k] ?? '',
          rightKind: k < adds.length ? 'add' : 'empty',
        });
      }
      continue;
    }
    if (line.startsWith('+')) {
      rows.push({ left: '', leftKind: 'empty', right: line.slice(1), rightKind: 'add' });
      i += 1;
      continue;
    }
    const text = line.startsWith(' ') ? line.slice(1) : line;
    rows.push({ left: text, leftKind: 'ctx', right: text, rightKind: 'ctx' });
    i += 1;
  }
  return rows;
}

const fullPath = (file:WorkspaceChangeDto) =>
  file.folder_root ? file.folder_root.replace(/[\\/]$/, '') + '/' + file.path : file.path;

// Resolve only identities from the current authorized review. A stale or
// ambiguous hint must never silently select a different destructive target.
function resolveFile(files:WorkspaceChangeDto[], params?:Record<string,unknown>, key?:string) {
  if (key) {
    const file = files.find(item => changeKey(item) === key);
    return file ? {file} : {issue:'deliverables.missing' as const};
  }
  const path = params?.path;
  if (typeof path !== 'string' || !path) return {file:files[0]};
  const root = params?.folderRoot;
  const matches = files.filter(file => (root === undefined || file.folder_root === root) &&
    (file.path === path || fullPath(file) === path));
  return matches.length === 1 ? {file:matches[0]} :
    {issue: matches.length ? 'deliverables.ambiguous' as const : 'deliverables.missing' as const};
}

export function ChangesReviewTab({sdk,host,params,tab,revision,fullPage}:ChangesReviewTabProps) {
  const t = sdk.ui.translate;
  const canOpen = sdk.commands.available('workspace.openFile');
  const { failure, copy, changes, busyKey, load, inspection, revert, deliverables, deliveryPhase, isMultiFolder,
    canRevert, versioned, writable, copyFile, clipboard, resultMsg, selectedKey, setSelectedKey, sharedVersion,
    sessionId, refreshDeliverables, loadOlder, loadingOlder, scope } = useChanges(sdk,revision,tab);
  const locale = sdk.scope.getSnapshot().locale;
  const tr = (key: DeliverablesMessageKey, vars?: Record<string, string | number>) => {
    const val = t(key, vars);
    return val !== key ? val : lookupDeliverablesMessage(locale, key, vars);
  };
  const [message,setMessage] = useState<{scope:string;text:string;error?:boolean}>();
  const [viewMode,setViewMode] = useState<'unified'|'split'>('unified');
  const [expanded,setExpanded] = useState(false);
  const [pending,setPending] = useState<WorkspaceChangeDto>();
  const busy = busyKey !== null || inspection === 'loading';
  const target = JSON.stringify([scope,params?.path,params?.folderRoot,revision]);
  const [choice,setChoice] = useState<{target:string;key:string;prior?:string}>();
  const local = choice?.target === target ? choice : undefined;
  // An explicit request outranks the shared selection. Once resolved, follow
  // later selections from either view without re-applying the initial hint.
  const followShared = local && sharedVersion !== local.prior && changes.some(c=>c.file_version === sharedVersion);
  const key = local ? (followShared ? selectedKey ?? local.key : local.key)
    : params?.path ? undefined : selectedKey ?? undefined;
  const {file,issue} = resolveFile(changes,params,key);
  function select(key:string) {
    setChoice({target,key,prior:sharedVersion});
    setSelectedKey(key);
    setMessage(undefined);
  }
  useLayoutEffect(() => {
    if (followShared && file) {
      setChoice({target,key:changeKey(file),prior:sharedVersion});
    } else if (params?.path && file && !local && !busy && inspection === 'ready') select(changeKey(file));
  }, [target,file,local,busy,inspection,sharedVersion,followShared]);
  useLayoutEffect(() => {
    setMessage(undefined);
  }, [sdk,target,selectedKey,resultMsg]);
  useEffect(() => {
    if (!writable || busy || tab?.visible === false || pending !== file || inspection !== 'ready') setPending(undefined);
  }, [file,pending,tab?.visible,inspection,writable,busy]);
  const splitRows = useMemo(() => viewMode === 'split' && file ? buildSplitRows(file.diff) : [],[file,viewMode]);
  const feedback = message?.scope === scope ? message.text : clipboard ? copy[clipboard] : resultMsg;
  const error = message?.scope === scope ? message.error : clipboard === 'copy';
  const failed = deliveryPhase === 'failed' || deliveryPhase === 'historyFailed';
  const latest = deliverables.length === 1;

  async function openFile(path:string,folderRoot?:string) {
    setMessage(undefined);
    try {
      if (!host || folderRoot) await sdk.commands.execute('workspace.openFile',{path,folderRoot});
      else await host.onOpenFile(path);
    } catch {
      setMessage({scope,text:copy.file,error:true});
    }
  }
  async function confirm(item:WorkspaceChangeDto) {
    setPending(undefined);
    setMessage(undefined);
    try {
      const result = await revert(item);
      const key = item.status === 'untracked' ? 'deliverables.deleted' : 'deliverables.reverted';
      setMessage({scope,text:tr(result.reverted ? key : 'deliverables.noRevertNeeded',{path:fullPath(item)})});
    } catch { /* useChanges retains unconfirmed writes until a successful read. */ }
  }

  const deliveries = sessionId && (fullPage || failed || deliverables.length > 0 || deliveryPhase === 'loading') && (
    <section className={fullPage ? 'card' : 'deliverables-strip'}>
      {fullPage && <h3 className="card-title"><PackageCheck size={15}/>{tr('deliverables.sectionTitle')}</h3>}
      {failed && <div role="alert" className="pill warn">{copy.artifacts}
        <Button type="button" className="btn sm" onClick={() => void (deliveryPhase === 'historyFailed'
          ? loadOlder?.() : refreshDeliverables(sessionId))}>{tr('deliverables.retryArtifacts')}</Button>
      </div>}
      {deliveryPhase === 'loading' && <span role="status">{tr('deliverables.loadingLatest')}</span>}
      {fullPage && deliveryPhase === 'complete' && !deliverables.length &&
        <div className="empty-state">{tr('deliverables.empty')}</div>}
      {!fullPage && deliverables.length > 0 && <Button type="button" className="btn ghost sm"
        aria-expanded={expanded} onClick={() => setExpanded(value=>!value)}>
        <PackageCheck size={12}/>{latest ? tr('deliverables.latest') + ' · ' + deliverables[0].title :
          t('rightbar.changes.deliverables',{count:deliverables.length})}
      </Button>}
      {(fullPage || expanded) && deliverables.length > 0 && <>
        <div className={fullPage ? 'panel-grid-2' : 'deliverables-strip-list'}>
          {deliverables.map(d=>{
            const label = <><span className="mono" title={d.path ?? d.title}>{d.title}</span>
              <span className="pill">{d.attachment?.filename ?? d.kind}</span></>;
            const preview = <div className="deliverable-preview">
              {d.kind === 'markdown' ? <MarkdownBody text={d.content} allowImages={false}/>
                : <pre>{d.content || d.path || d.title}</pre>}
            </div>;
            if (sdk.commands.available('delivery.preview')) {
              return <article key={d.id} className={fullPage ? 'sub-card' : undefined}>
                <Button type="button" className="deliverable-chip" aria-label={tr('deliverables.view',{title:d.title})}
                  onClick={()=>void sdk.commands.execute('delivery.preview',{session:sessionId,id:d.id})
                    .catch(()=>setMessage({scope,text:copy.artifacts,error:true}))}>{label}</Button>
                {fullPage && preview}
                {!fullPage && d.content && <small>{d.content.slice(0,120)}</small>}
              </article>;
            }
            return fullPage ? <article key={d.id} className="sub-card">
              <strong>{d.title}</strong>{d.path && <div className="mono">{d.path}</div>}{preview}
            </article> : <details key={d.id}><summary className="deliverable-chip">{label}</summary>{preview}</details>;
          })}
        </div>
        {deliveryPhase === 'latest' && <Button type="button" className="btn ghost sm"
          onClick={()=>void loadOlder?.()}>{tr(latest ? 'deliverables.history' : 'deliverables.older')}</Button>}
        {loadingOlder && <span role="status">{tr('deliverables.loadingHistory')}</span>}
      </>}
    </section>
  );

  const refresh = <Button type="button" className="btn ghost sm icon-only" aria-label={t('common.refresh')}
    disabled={busy} onClick={()=>void load()}><RefreshCw size={13}/></Button>;
  return <>
    <div className={fullPage ? 'changes-review-tab changes-page' : 'changes-review-tab'}
      data-testid={fullPage ? 'changes-page' : 'rightbar-changes-tab'}>
      {fullPage && <h3 className="card-title"><FileDiff size={15}/>{tr('deliverables.title')}
        {inspection === 'ready' && <span className="pill">{tr('deliverables.filesCount',{count:changes.length})}</span>}
        {inspection === 'ready' && changes.length > 0 && <span className="pill">
          <span className="diff-add">+{changes.reduce((sum,c)=>sum+c.added_lines,0)}</span>
          /<span className="diff-del">-{changes.reduce((sum,c)=>sum+c.removed_lines,0)}</span>
        </span>}
      </h3>}
      {failure === 'revert' || failure === 'changed' ? <div role="alert" className="pill warn">{copy[failure]}</div>
        : feedback && <div role={error?'alert':'status'} className={error?'pill err':'pill ok'}>{feedback}</div>}
      {changes.length > 0 && <div className="rightbar-toolbar">
        <div className="rightbar-toolbar-left">
          <FileDiff size={13}/>
          <select aria-label={t('rightbar.tab.changes')} className="select-input compact-select"
            value={file ? changeKey(file) : ''} title={file && fullPath(file)} disabled={busy}
            onChange={e=>select(e.target.value)}>
            {!file && <option disabled value="">{tr('deliverables.pick')}</option>}
            {changes.map(item=><option key={changeKey(item)} value={changeKey(item)}>
              {isMultiFolder || issue ? fullPath(item) : item.path} (+{item.added_lines}/-{item.removed_lines})
            </option>)}
          </select>
          {isMultiFolder && file?.folder_name && <span className="ws-mini-tag" title={file.folder_root}>
            {file.folder_name}</span>}
        </div>
        <div className="rightbar-toolbar-actions">
          {file && <>
            <div className="segmented-sm" role="group" aria-label={tr('deliverables.diffViewMode')}>
              {(['unified','split'] as const).map(mode=><Button key={mode} type="button"
                className={viewMode===mode?'active':''} aria-pressed={viewMode===mode} onClick={()=>setViewMode(mode)}>
                {t('rightbar.changes.'+mode)}
              </Button>)}
            </div>
            {canOpen && <Button type="button" className="btn ghost sm icon-only"
              title={tr('deliverables.openFile',{path:fullPath(file)})} aria-label={tr('deliverables.openFile',{path:fullPath(file)})}
              onClick={()=>void openFile(file.path,file.folder_root)}><FileCode2 size={13}/></Button>}
            <Button type="button" className="btn ghost sm icon-only" aria-label={tr('deliverables.copyPath')}
              title={tr('deliverables.copyPath')} onClick={()=>{setMessage(undefined); void copyFile(file);}}><Copy size={13}/></Button>
          </>}
          {refresh}
          {file && (writable && canRevert(file) ? <Button type="button" className="btn ghost sm review-destructive"
            disabled={busy || failure === 'revert'} aria-haspopup="dialog" onClick={()=>setPending(file)}>
            {file.status === 'untracked' ? <Trash2 size={12}/> : <RotateCcw size={12}/>}
            {file.status === 'untracked' ? tr('deliverables.deleteNew') :
              fullPage ? tr('deliverables.revert') : t('rightbar.changes.revert')}
          </Button> : <span>{tr(versioned(file) ? 'deliverables.readOnly' : 'deliverables.versionMissing')}</span>)}
        </div>
      </div>}
      {!fullPage && deliveries}
      <div className="changes-diff-scroll">
        {!file ? <div className="rightbar-empty">
          <FileDiff size={20}/>
          {inspection === 'loading' ? <span role="status">{t('common.loading')}</span> : <>
            {inspection === 'failed' ? <span role="alert">{t('rightbar.changes.failed')}</span>
              : inspection === 'unavailable' ? <span>{tr('deliverables.localUnavailable')}</span>
              : issue ? <span role="status">{tr(issue)}</span>
              : <span>{t('rightbar.changes.clean')}</span>}
            {!changes.length && inspection !== 'unavailable' && <Button className="btn ghost sm" disabled={busy} onClick={()=>void load()}>
              <RefreshCw size={13}/>{t(inspection === 'ready' ? 'common.refresh' : 'rightbar.changes.retry')}
            </Button>}
          </>}
        </div> : !file.diff ? <div className="rightbar-empty">{tr('deliverables.noDiff')}</div>
        : viewMode === 'unified' ? <pre className="diff-code">{file.diff.split('\n').map((line,i)=>
          <div key={i} className={diffLineClass(line)}>{line || ' '}</div>)}</pre>
        : <div className="diff-split-table">{splitRows.map((row,i)=><div key={i} className="diff-split-row">
          <div className={`diff-split-cell ${row.leftKind}`}>{row.leftKind==='del'?'- ':''}{row.left || ' '}</div>
          <div className={`diff-split-cell ${row.rightKind}`}>{row.rightKind==='add'?'+ ':''}{row.right || ' '}</div>
        </div>)}</div>}
      </div>
      {pending && pending === file && writable && !busy && canRevert(file) && inspection === 'ready' && tab?.visible !== false &&
        <RevertDialog file={pending} busy={busy} tr={tr} onConfirm={()=>void confirm(pending)}
          onCancel={()=>setPending(undefined)}/>}
    </div>
    {fullPage && deliveries}
  </>;
}

export function ChangesTabSlot({ sdk, props }: PluginSlotProps<RightbarTabProps>) {
  return <ChangesReviewTab sdk={sdk} tab={props} params={props.params} revision={props.revision} />;
}
