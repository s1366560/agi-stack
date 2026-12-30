import React, { useLayoutEffect, useMemo, useRef, useState } from 'react';
import {
  ChevronDown,
  ChevronRight,
  Code2,
  FileCode2,
  FileDiff,
  Globe,
  Layers,
  Search,
  Terminal,
  Wrench,
} from 'lucide-react';

import { useI18n } from '@agistack/plugin-ui-sdk';
import { SlotHost } from '@agistack/plugin-ui-sdk';
import { isProgram, programSummary, programTitle, stepLabel, toolState } from './executionSummary';
import { useReviewFocus } from './reviewFocus';
import { TextShimmer } from './MessagePrimitives';
import {
  extractPartialByteSize,
  extractPartialField,
  formatByteSize,
  scanTopLevelPartialStrings,
} from './partialJson';
import { SkillToolRow } from './SkillTimelineViews';
import {
  DiffBlockBody,
  GenericToolBody,
  ReadBlockBody,
  SearchBlockBody,
  TerminalBlockBody,
  ToolCopyButton,
} from './ToolBlockBodies';

import { changeFolder, type TimelineToolItem } from './timelineExtractors';

export interface ToolRowProps {
  tool: TimelineToolItem;
  nested?: boolean;
  onOpenFile?: (path: string, line?: number) => void;
  onOpenChanges?: (path?: string, folderRoot?: string) => void;
}

/**
 * Core borderless 24px disclosure row primitive matching deepseek-harness `DisclosureRow`.
 * Shows semantic icon at rest and smoothly crossfades to chevron on hover or open.
 */
export function DisclosureRow({
  icon,
  title,
  summary,
  trailing,
  action,
  detailedSummary,
  running = false,
  failed = false,
  awaiting = false,
  expandable = true,
  open = false,
  sticky = false,
  onToggle,
  testId,
  ariaLabel,
  children,
}: {
  icon: React.ReactNode;
  title: React.ReactNode;
  summary?: React.ReactNode;
  trailing?: React.ReactNode;
  action?: React.ReactNode;
  detailedSummary?: boolean;
  running?: boolean;
  failed?: boolean;
  awaiting?: boolean;
  expandable?: boolean;
  open?: boolean;
  sticky?: boolean;
  onToggle?: () => void;
  testId?: string;
  ariaLabel?: string;
  children?: React.ReactNode;
}): React.JSX.Element {
  const detailsId = React.useId();
  const summaryId = React.useId();
  const rowContent = (
    <>
      <span className={`disclosure-lead ${expandable ? 'swappable' : ''}`} aria-hidden="true">
        <span className="disclosure-icon">{icon}</span>
        {expandable && (
          <span className="disclosure-chevron">
            {open ? <ChevronDown size={14} /> : <ChevronRight size={14} />}
          </span>
        )}
      </span>
      <span className="disclosure-title">
        {running ? <TextShimmer active>{title}</TextShimmer> : title}
      </span>
      {summary && (
        <>
          <span className="disclosure-dot" aria-hidden="true" />
          <span id={summaryId} className="disclosure-summary">{summary}</span>
        </>
      )}
      {trailing && <span className="disclosure-trailing">{trailing}</span>}
    </>
  );

  return (
    <div
      className={`disclosure-row ${open ? 'open' : ''} ${failed ? 'failed' : ''} ${awaiting ? 'awaiting' : ''}`.trim()}
      data-testid={testId}
    >
      <div className={action ? "disclosure-with-action" : "disclosure-head"}>
      {expandable && onToggle ? (
        <div
          role="button"
          tabIndex={0}
          className={`disclosure-header ${detailedSummary ? "execution-summary" : ""} ${sticky ? 'sticky' : ''}`}
          aria-expanded={open}
          aria-controls={open ? detailsId : undefined}
          aria-describedby={detailedSummary && summary ? summaryId : undefined}
          aria-label={ariaLabel}
          onClick={onToggle}
          onKeyDown={(ev) => {
            if (ev.target !== ev.currentTarget || ev.repeat || ev.nativeEvent.isComposing ||
                ev.nativeEvent.keyCode === 229) return;
            if (ev.key === 'Enter' || ev.key === ' ') {
              ev.preventDefault();
              onToggle();
            }
          }}
        >
          {rowContent}
        </div>
      ) : (
        <div className={detailedSummary ? "disclosure-header static execution-summary" : "disclosure-header static"}>{rowContent}</div>
      )}
      {action}
      </div>
      {open && <div className="disclosure-detail" id={detailsId}>{children}</div>}
    </div>
  );
}

function ProgramCallBranchBody({
  tool,
  onOpenFile,
  onOpenChanges,
}: ToolRowProps): React.JSX.Element {
  const { t } = useI18n();
  const [sourceOpen, setSourceOpen] = useState(false);
  const [outputOpen, setOutputOpen] = useState(false);
  const [subLimit, setSubLimit] = useState(20);
  const firstFailed = tool.subCalls.findIndex(item=>item.isError);
  const visibleLimit = Math.max(firstFailed+1, subLimit);
  const sourceCode = useMemo(() => {
    if (!tool.rawArguments) return null;
    const fields = scanTopLevelPartialStrings(tool.rawArguments);
    return fields.source || fields.code || fields.script;
  }, [tool.rawArguments]);

  return (
    <div className="program-call-branch" data-testid={`program-branch-${tool.callId}`}>
      {tool.replayPrevented && <p>{t('execution.noReplay')}</p>}
      {tool.subCalls.length>0 && <ol aria-label={t('execution.steps')} className="execution-steps">
        {tool.subCalls.slice(0,visibleLimit).map((sub,index)=>(
          <li key={JSON.stringify([sub.callId,index])}>
            <SpecializedToolRow nested tool={sub} onOpenFile={onOpenFile} onOpenChanges={onOpenChanges} />
          </li>
        ))}
      </ol>}
      {tool.subCalls.length > visibleLimit && (
        <button
          type="button"
          className="tool-fold-more-btn mono"
          onClick={() => setSubLimit(visibleLimit + 20)}
        >
          {t('workspace.showMore', { count: tool.subCalls.length - visibleLimit })}
        </button>
      )}
      {sourceCode && (
        <DisclosureRow
          icon={<Code2 size={14} />}
          title={t('timeline.tool.sourceCode')}
          open={sourceOpen}
          onToggle={() => setSourceOpen((v) => !v)}
        >
          <div className="tool-block">
            <div className="tool-block-toolbar">
              <span className="mono tool-block-meta">js</span>
              <ToolCopyButton text={sourceCode} />
            </div>
            <pre className="tool-io-scroll mono">{sourceCode}</pre>
          </div>
        </DisclosureRow>
      )}
      {tool.outputPreview && (
        <DisclosureRow icon={<Terminal size={14} />} title={t('execution.output')}
          open={outputOpen} onToggle={()=>setOutputOpen(value=>!value)}>
          <pre className="tool-io-scroll mono">{tool.outputPreview}</pre>
        </DisclosureRow>
      )}
    </div>
  );
}

function pickToolIcon(tool: TimelineToolItem): React.ReactNode {
  const view = tool.card?.view;
  if (view?.card === 'diff' || tool.category === 'edit' || tool.category === 'write') {
    return <FileDiff size={14} />;
  }
  if (view?.card === 'terminal' || tool.category === 'commands') {
    return <Terminal size={14} />;
  }
  if (view?.card === 'search' || tool.category === 'search') {
    return <Search size={14} />;
  }
  if (tool.category === 'code') {
    return <Code2 size={14} />;
  }
  if (tool.category === 'web') {
    return <Globe size={14} />;
  }
  if (view?.card === 'mcp_app') {
    return <Layers size={14} />;
  }
  if (tool.category === 'read') {
    return <FileCode2 size={14} />;
  }
  return <Wrench size={14} />;
}

/**
 * Quiet Studio borderless tool call row aligned 1:1 with deepseek-harness `ui-tool`.
 * Supports `preparing` (non-expandable streaming argument preview + byte size),
 * `running` (TextShimmer), quiet `succeeded` (zero green checkmarks), `stopped`, and `failed`.
 */
export function SpecializedToolRow({
  tool,
  nested,
  onOpenFile,
  onOpenChanges,
}: ToolRowProps): React.JSX.Element {
  const { t } = useI18n();
  const [expanded, setExpanded] = useState(false);
  const focus = useReviewFocus();
  const token = focus?.selected === tool ? focus.token : undefined;
  const row = useRef<HTMLDivElement>(null);
  useLayoutEffect(() => {
    if (!token) return;
    setExpanded(true);
    const header = row.current?.querySelector<HTMLElement>('.disclosure-header');
    if (!header) return;
    header.focus({preventScroll:true});
    // Wait for the expanded row, paged-history anchoring and initial session
    // scroll restoration to commit. Do not steal focus after another selection.
    const scroll = () => {
      if (document.activeElement === header) header.scrollIntoView?.({block:'center'});
    };
    if (typeof requestAnimationFrame === 'undefined') return scroll();
    const frame = requestAnimationFrame(scroll);
    return () => cancelAnimationFrame(frame);
  }, [token]);

  const skipped = tool.status === 'skipped';
  const view = skipped ? undefined : tool.card?.view;
  const isPreparing = tool.status === 'preparing';
  const isRunning = tool.status === 'running' || isPreparing;
  const isAwaitingHuman = tool.status === 'awaiting_human';
  const isFailed = !isAwaitingHuman && (tool.status === 'failed' || tool.isError);
  const isStopped = tool.status === 'stopped' || Boolean(tool.isAborted);

  const isProgramCall = isProgram(tool);
  const parsedFields = useMemo(
    () => (!isProgramCall && tool.rawArguments ? scanTopLevelPartialStrings(tool.rawArguments) : {}),
    [isProgramCall,tool.rawArguments],
  );

  const filePath = useMemo(() => {
    if (view?.card === 'diff') return view.path;
    const raw =
      parsedFields.file_path ??
      parsedFields.filepath ??
      parsedFields.path ??
      parsedFields.target ??
      parsedFields.filename ??
      parsedFields.file;
    return raw && raw.trim() ? raw.trim() : null;
  }, [parsedFields, view]);

  const startLine = useMemo(() => {
    const raw = parsedFields.offset ?? parsedFields.line ?? parsedFields.start_line;
    if (!raw) return undefined;
    const num = Number(raw);
    return Number.isFinite(num) && num > 0 ? num : undefined;
  }, [parsedFields]);

  const command = useMemo(() => {
    if (view?.card === 'terminal') return view.command;
    return parsedFields.command ?? parsedFields.cmd ?? '';
  }, [parsedFields, view]);

  const partialByteSize = useMemo(() => {
    if (tool.category !== 'edit' && tool.category !== 'write') return null;
    return extractPartialByteSize(tool.rawArguments);
  }, [tool.category, tool.rawArguments]);

  const canExpand = !isPreparing && !!(tool.subCalls.length || tool.rawArguments || tool.outputPreview || view || tool.replayPrevented || token);
  const stateText = toolState(tool,t);
  const file = !isProgramCall && (view?.card === 'diff' ||
    tool.category === 'edit' || tool.category === 'write' || tool.category === 'read') ? filePath : null;
  const change = tool.category !== 'read' && onOpenChanges;
  const url = !isProgramCall && tool.category === 'web' && parsedFields.url?.trim();
  const linkedUrl = url && /^https?:\/\//i.test(url) ? url : null;
  const rowAction = file && (change || (tool.category === 'read' && onOpenFile)) ? (
    <button type="button" className="disclosure-file-link mono"
      onClick={()=>change ? change(file,changeFolder(tool)) : onOpenFile?.(file,startLine)}
      title={change ? t('timeline.reviewInSidebar') : t('timeline.openFile',{path:file})}>
      {file}{startLine ? ':'+startLine : ''}
    </button>
  ) : linkedUrl ? (
    <a className="disclosure-file-link" href={linkedUrl} target="_blank" rel="noreferrer">{linkedUrl}</a>
  ) : null;

  const summaryNode = (() => {
    if (isProgramCall) return programSummary(tool,t);
    if (rowAction) return null;
    if (file) return <span className="mono">{file}</span>;
    if (view?.card === 'terminal' || tool.category === 'commands') {
      const desc = parsedFields.description?.trim();
      if (desc) return desc;
      const firstLine = command.split('\n')[0]?.trim() ?? '';
      return firstLine ? <span className="mono">{firstLine}</span> : null;
    }

    if (view?.card === 'search') {
      return (
        <span className="mono">
          {view.query} ({view.hit_count})
        </span>
      );
    }

    if (tool.category === 'code' || tool.name === 'cua') return null;
    const preview = extractPartialField(tool.rawArguments);
    if (preview) return <span className="mono">{preview}</span>;
    if (view?.card === 'generic' && view.summary) return view.summary;
    return null;
  })();

  const trailingNode = useMemo<React.ReactNode>(() => {
    if (skipped) return <span className="stopped-inline-pill">{t('timeline.tool.skipped')}</span>;
    const items: React.ReactNode[] = [];

    if (!isProgramCall && !isStopped && !isAwaitingHuman && (isRunning || isFailed || tool.unknownOutcome)) {
      items.push(<span className="execution-state" key="state">{stateText}</span>);
    }
    if (isPreparing && partialByteSize) {
      items.push(
        <span key="bytes" className="tool-trailing-muted mono">
          {formatByteSize(partialByteSize)}
        </span>,
      );
    }

    if (view?.card === 'diff') {
      items.push(
        <span key="diff" className="tool-diff-stat mono">
          <span className="stat-add">+{view.added_lines}</span>
          <span className="stat-del">-{view.removed_lines}</span>
        </span>,
      );
    }

    if (view?.card === 'terminal' && view.exit_code !== null && view.exit_code !== 0) {
      items.push(
        <span key="exit" className="exit-code-badge mono">
          <span className="exit-code-dot" aria-hidden="true" />
          {t('timeline.tool.exitCode', { code: view.exit_code })}
        </span>,
      );
    }

    if (isAwaitingHuman) {
      items.push(
        <span key="awaiting" className="tool-awaiting-pill" data-testid="tool-awaiting-pill">
          {tool.name === 'ask_user' ? t('timeline.awaitingAnswer') : t('timeline.awaitingApproval')}
        </span>,
      );
    } else if (tool.hitlDecision) {
      const decisionLabel =
        tool.hitlDecision === 'approve_once'
          ? t('hitl.resolvedApproveOnce')
          : tool.hitlDecision === 'approve_session'
            ? t('hitl.resolvedApproveSession')
            : tool.hitlDecision === 'deny'
              ? t('hitl.resolvedDeny')
              : t('hitl.resolvedAnswer');
      items.push(
        <span
          key="hitl-resolved"
          className={`tool-resolved-pill ${tool.hitlDecision === 'deny' ? 'denied' : 'approved'}`}
        >
          {decisionLabel}
        </span>,
      );
    }

    if (isStopped && tool.hitlDecision !== 'deny') {
      items.push(
        <span key="stopped" className="stopped-inline-pill">
          {t('timeline.stoppedBadge')}
        </span>,
      );
    }

    return items.length > 0 ? <>{items}</> : null;
  }, [isProgramCall, stateText, isRunning, isFailed, tool.unknownOutcome, skipped, isAwaitingHuman, isPreparing, isStopped, partialByteSize, t, tool.hitlDecision, tool.name, view]);

  const renderExpandedBody = (): React.ReactNode => {
    if (skipped && !isProgramCall) return <pre className="mono">{command || tool.rawArguments}</pre>;
    if (isProgramCall) {
      return (
        <ProgramCallBranchBody
          tool={tool}
          onOpenFile={onOpenFile}
          onOpenChanges={onOpenChanges}
        />
      );
    }
    if (view?.card === 'diff' || tool.category === 'edit' || tool.category === 'write') {
      return (
        <DiffBlockBody
          tool={tool}
          filePath={filePath}
          onOpenChanges={onOpenChanges}
        />
      );
    }
    if (view?.card === 'terminal' || tool.category === 'commands') {
      return <TerminalBlockBody tool={tool} command={command} />;
    }
    if (view?.card === 'search' || tool.category === 'search') {
      return <SearchBlockBody tool={tool} onOpenFile={onOpenFile} />;
    }
    if (tool.category === 'read') {
      return (
        <ReadBlockBody
          tool={tool}
          filePath={filePath}
          startLine={startLine}
          onOpenFile={onOpenFile}
        />
      );
    }
    return <GenericToolBody tool={tool} />;
  };

  const title = isProgramCall ? programTitle(tool,t) : nested ? stepLabel(tool.name,t)
    : view?.title && !filePath ? view.title : tool.name;
  const defaultRow =
    tool.name === 'skill' ? (
      <SkillToolRow tool={tool} onOpenFile={onOpenFile} />
    ) : (
      <div className="tool-item-wrap" ref={row} data-review-target={token ? true : undefined}>
        <DisclosureRow
          icon={pickToolIcon(tool)}
          title={title}
          action={rowAction}
          detailedSummary={isProgramCall}
          summary={summaryNode}
          trailing={trailingNode}
          running={isRunning}
          failed={isFailed && !tool.unknownOutcome}
          awaiting={isAwaitingHuman}
          expandable={canExpand}
          open={canExpand && expanded}
          onToggle={() => setExpanded((v) => !v)}
          testId={`timeline-tool-${tool.callId}`}
          ariaLabel={[t('timeline.inspectRaw'),title,file,!isProgramCall && stateText].filter(Boolean).join(' · ')}
        >
          <div className="disclosure-indent-body">{renderExpandedBody()}</div>
        </DisclosureRow>


      </div>
    );

  return (
    <SlotHost
      name="tool.call.toolview"
      matchKey={tool.name}
      props={{ tool, onOpenFile, onOpenChanges }}
      fallback={defaultRow}
    />
  );
}
