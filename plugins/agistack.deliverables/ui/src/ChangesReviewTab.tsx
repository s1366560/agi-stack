import React, { useLayoutEffect, useMemo, useState } from 'react';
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

export function ChangesReviewTab({
  sdk,
  host,
  params,
  tab,
  revision,
}: ChangesReviewTabProps): React.JSX.Element {
  const t = sdk.ui.translate;
  const canOpen = sdk.commands.available('workspace.openFile');
  const {
    failure, canRevert, failedArtifacts, retryArtifacts,
    scope, copy, copyFile, clipboard, resultMsg, writable,
    changes,
    selectedKey,
    setSelectedKey,
    busyKey,
    load,
    requestRevert,
    deliverables,
    isMultiFolder,
    inspection,
  } = useChanges(sdk, revision, tab);
  const [openError, setOpenError] = useState(false);
  const [viewMode, setViewMode] = useState<'unified' | 'split'>('unified');
  const [showDeliverables, setShowDeliverables] = useState(false);
  const [pendingRevert, setPendingRevert] = useState<WorkspaceChangeDto | null>(null);
  const locale = sdk.scope.getSnapshot().locale;
  const tr = (key: DeliverablesMessageKey, vars?: Record<string, string | number>) => {
    const val = t(key, vars);
    return val !== key ? val : lookupDeliverablesMessage(locale, key, vars);
  };

  const requested = React.useRef<string | undefined>(undefined);
  useLayoutEffect(() => {
    setPendingRevert(null);
    setOpenError(false);
  }, [sdk,scope,selectedKey,busyKey !== null]);

  // Select the requested root before painting. A same-named file in the first
  // folder must never be the temporary action target.
  useLayoutEffect(() => {
    const paramPath = typeof params?.path === 'string' ? params.path : null;
    const request = JSON.stringify([scope,revision,paramPath,params?.folderRoot]);
    if (paramPath && requested.current !== request && changes.length) {
      requested.current = request;
      const folderRoot = params?.folderRoot;
      const matches = changes.filter(
        (c) =>
          (!folderRoot || c.folder_root === folderRoot) &&
          (c.path === paramPath || changeKey(c) === paramPath),
      );
      if (matches.length === 1) {
        setSelectedKey(changeKey(matches[0]));
      }
    }
  }, [scope,params?.path, params?.folderRoot, revision, changes]);

  const activeChange = changes.find((c) => changeKey(c) === selectedKey) ?? changes[0] ?? null;
  const splitRows = useMemo(
    () => (viewMode === 'split' && activeChange ? buildSplitRows(activeChange.diff) : []),
    [viewMode, activeChange],
  );

  const openFile = async (path: string, folderRoot?: string | null) => {
    setOpenError(false);
    try {
      if (!host || folderRoot) {
        await sdk.commands.execute('workspace.openFile', {
          path,
          folderRoot: folderRoot ?? undefined,
        });
      } else {
        await host.onOpenFile(path);
      }
    } catch {
      setOpenError(true);
    }
  };

  const handleConfirmRevert = (): void => {
    const target = pendingRevert;
    setPendingRevert(null);
    if (target) void requestRevert(target);
  };

  return (
    <div className="changes-review-tab" data-testid="rightbar-changes-tab">
      {failure && failure !== 'changes' && (
        <div role="alert" className="pill warn">
          {copy[failure]}
        </div>
      )}
      {!failure && clipboard && <span role={clipboard === 'copy' ? 'alert' : 'status'}>{copy[clipboard]}</span>}
      {!failure && !clipboard && resultMsg && <span role="status">{resultMsg}</span>}
      {openError && (
        <div role="alert" className="pill err">
          {copy.file}
        </div>
      )}
      {activeChange && (
        <div className="rightbar-toolbar">
          <div className="rightbar-toolbar-left">
            <FileDiff size={13} />
            <select
              aria-label={t('rightbar.tab.changes')}
              className="select-input compact-select"
              value={changeKey(activeChange)}
              onChange={(e) => setSelectedKey(e.target.value)}
              title={activeChange.path}
              disabled={inspection === 'loading'}
            >
              {changes.map((c) => {
                const key = changeKey(c);
                const folder = isMultiFolder && c.folder_name ? ` [${c.folder_name}]` : '';
                return (
                  <option key={key} value={key}>
                    {c.path} (+{c.added_lines}/-{c.removed_lines})
                    {folder}
                  </option>
                );
              })}
            </select>
            {isMultiFolder && activeChange.folder_name && (
              <span className="ws-mini-tag" title={activeChange.folder_root ?? undefined}>
                {activeChange.folder_name}
              </span>
            )}
          </div>

          <div className="rightbar-toolbar-actions">
            <div className="segmented-sm" role="group" aria-label={tr('deliverables.diffViewMode')}>
              <Button
                type="button"
                className={viewMode === 'unified' ? 'active' : ''}
                aria-pressed={viewMode === 'unified'}
                onClick={() => setViewMode('unified')}
              >
                {t('rightbar.changes.unified')}
              </Button>
              <Button
                type="button"
                className={viewMode === 'split' ? 'active' : ''}
                aria-pressed={viewMode === 'split'}
                onClick={() => setViewMode('split')}
              >
                {t('rightbar.changes.split')}
              </Button>
            </div>
            <Button type="button" className="btn ghost sm icon-only"
              title={tr('deliverables.copyPath')} aria-label={tr('deliverables.copyPath')}
              onClick={() => void copyFile(activeChange)}><Copy size={13}/></Button>
            {canOpen && (
              <Button
                type="button"
                className="btn ghost sm icon-only"
                title={t('timeline.openFile', { path: activeChange.path })}
                onClick={() => void openFile(activeChange.path, activeChange.folder_root)}
              >
                <FileCode2 size={13} />
              </Button>
            )}
            {writable && (canRevert(activeChange) ? <Button
              type="button"
              className="btn ghost sm"
              disabled={busyKey !== null || inspection === 'loading' || failure === 'revert'}
              onClick={() => setPendingRevert(activeChange)}
            >
              {activeChange.status === 'untracked' ? <Trash2 size={12} /> : <RotateCcw size={12} />}
              {activeChange.status === 'untracked' ? tr('deliverables.deleteNew') : t('rightbar.changes.revert')}
            </Button> : <span>{tr('deliverables.versionMissing')}</span>)}
            <Button
              type="button"
              className="btn ghost sm icon-only"
              aria-label={t('common.refresh')}
              disabled={busyKey !== null}
              onClick={() => void load()}
            >
              <RefreshCw size={13} />
            </Button>
          </div>
        </div>
      )}

      {failedArtifacts && (
        <Button className="btn sm" onClick={() => void retryArtifacts()}>{tr('deliverables.retryArtifacts')}</Button>
      )}
      {deliverables.length > 0 && (
        <div className="deliverables-strip">
          <Button
            type="button"
            className="btn ghost sm"
            aria-expanded={showDeliverables}
            onClick={() => setShowDeliverables((v) => !v)}
          >
            <PackageCheck size={12} />
            {t('rightbar.changes.deliverables', { count: deliverables.length })}
          </Button>
          {showDeliverables && (
            <div className="deliverables-strip-list">
              {deliverables.map((d) => {
                const { path } = d;
                const label = (
                  <>
                    <span className="mono" title={d.path ?? d.title}>
                      {d.path ?? d.title}
                    </span>
                    <span className="pill">{d.kind}</span>
                  </>
                );
                return path && canOpen ? (
                  <Button
                    key={d.id}
                    className="deliverable-chip"
                    onClick={() => void openFile(path)}
                  >
                    {label}
                  </Button>
                ) : (
                  <details key={d.id}>
                    <summary className="deliverable-chip">{label}</summary>
                    <div className="deliverable-preview">
                      <MarkdownBody
                        text={d.content || d.path || d.title}
                        onOpenFile={canOpen ? (targetPath) => void openFile(targetPath) : undefined}
                      />
                    </div>
                  </details>
                );
              })}
            </div>
          )}
        </div>
      )}

      <div className="changes-diff-scroll">
        {!activeChange ? (
          <div className="rightbar-empty">
            <FileDiff size={20} />
            {inspection === 'loading' ? (
              <span role="status">{t('common.loading')}</span>
            ) : (
              <>
                {inspection === 'ready' ? (
                  <span>{t('rightbar.changes.clean')}</span>
                ) : inspection === 'unavailable' ? (
                  <span>{tr('deliverables.localUnavailable')}</span>
                ) : (
                  <span role="alert">{t('rightbar.changes.failed')}</span>
                )}
                {inspection !== 'unavailable' && <Button className="btn ghost sm" onClick={() => void load()}>
                  <RefreshCw size={13} />
                  {t(inspection === 'ready' ? 'common.refresh' : 'rightbar.changes.retry')}
                </Button>}
              </>
            )}
          </div>
        ) : viewMode === 'unified' ? (
          <pre className="diff-code">
            {activeChange.diff.split('\n').map((line: string, idx: number) => (
              <div key={idx} className={diffLineClass(line)}>
                {line || ' '}
              </div>
            ))}
          </pre>
        ) : (
          <div className="diff-split-table">
            {splitRows.map((row, idx) => (
              <div key={idx} className="diff-split-row">
                <div className={`diff-split-cell ${row.leftKind}`}>{row.left || ' '}</div>
                <div className={`diff-split-cell ${row.rightKind}`}>{row.right || ' '}</div>
              </div>
            ))}
          </div>
        )}
      </div>

      {writable && busyKey === null && inspection === 'ready' && pendingRevert && canRevert(pendingRevert) && changes.includes(pendingRevert) && (
        <RevertDialog file={pendingRevert} busy={busyKey !== null} tr={tr}
          onConfirm={handleConfirmRevert} onCancel={() => setPendingRevert(null)} />
      )}
    </div>
  );
}

export function ChangesTabSlot({ sdk, props }: PluginSlotProps<RightbarTabProps>) {
  return <ChangesReviewTab sdk={sdk} tab={props} params={props.params} revision={props.revision} />;
}
