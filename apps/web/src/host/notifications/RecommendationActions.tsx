import { useEffect, useLayoutEffect, useRef, useState } from 'react';
import { useStore, type StoreApi } from 'zustand';
import { PluginInstallReview } from '@/components/PluginInstallReview';
import { desktopOnly } from '@/components/pluginRequirements';
import type { PluginRecommendation } from '@/generated/PluginRecommendation';
import type { PluginInspectDto } from '@/generated/PluginInspectDto';
import type { PluginInstallRequestDto } from '@/generated/PluginInstallRequestDto';
import type { InstalledPluginDto } from '@/generated/InstalledPluginDto';
import { useI18n, type I18nKey } from '@/i18n/localeRuntime';
import { hostApiClient } from '@/services/hostApiClient';
import { HttpError } from '@/services/httpBase';
import { inProgress, usePluginProgress, usePluginTasks } from './pluginTasks';

export type RecommendationAccess = { manage:boolean; grants:boolean; profile?:string };
type Review = {report:PluginInspectDto; installed?:InstalledPluginDto[]};

function RequestAccess({rec}:{rec:PluginRecommendation}) {
  const { t }=useI18n();
  const [copied,setCopied]=useState<boolean>();
  const plugin=rec.plugin_id+(rec.version ? '@'+rec.version : '');
  const message=t('plugin.review.request',{plugin,action:t(rec.action==='install' ? 'plugin.action.install' : 'plugin.enable')});
  return <>
    <span>{t('plugin.review.admin')}</span>
    <button className="btn sm" type="button" onClick={async()=>{
      try { await navigator.clipboard.writeText(message); setCopied(true); }
      catch { setCopied(false); }
    }}>{t(copied?'plugin.review.copied':'plugin.review.copy')}</button>
    {copied===false && <input aria-label={t('plugin.review.copy')} readOnly value={message} onFocus={e=>e.target.select()}/>}
  </>;
}

// A recommendation is a hint, never an inspection or a grant. Do not resolve
// arbitrary sources until the user explicitly requests the package preview.
export function RecommendationActions({ rec, pending, ticket, permission, current, dismiss, refresh, reportUnconfirmed }: {
  rec: PluginRecommendation;
  pending: StoreApi<boolean>;
  ticket: StoreApi<string|null>;
  permission: StoreApi<RecommendationAccess>;
  current: () => boolean;
  dismiss: () => void;
  refresh: () => Promise<void>;
  reportUnconfirmed: () => void;
}) {
  const tasks = usePluginTasks();
  const feed = usePluginProgress();
  const { t } = useI18n();
  const access = useStore(permission);
  const busy = useStore(pending);
  const id = useStore(ticket);
  const [review,setReview]=useState<Review>();
  const [checking,setChecking]=useState(false);
  const [failure,setFailure]=useState<I18nKey>();
  const generation=useRef(0);
  const task = id ? feed?.receipt(id) : feed?.lookup(rec.plugin_id,rec.source ?? undefined);
  const locked = busy || !!feed?.locked(rec.plugin_id,rec.source ?? undefined);
  useLayoutEffect(()=>{
    setReview(undefined);
    setChecking(false);
    setFailure(undefined);
    return ()=>{generation.current++;};
  },[rec,access]);
  useEffect(()=>{
    if (current() && id && task && !inProgress(task)) dismiss();
  },[id,task,current,dismiss]);

  async function inspect() {
    if (!permission.getState().manage || !current() || !rec.source || locked || checking) return;
    const started=++generation.current;
    const valid=()=>current() && permission.getState()===access && generation.current===started;
    setChecking(true);
    setFailure(undefined);
    try {
      const report=await hostApiClient.inspectPlugin({spec:rec.source});
      if (!valid()) return;
      if (report.id!==rec.plugin_id || (rec.version && report.version!==rec.version)) {
        setFailure('plugin.review.verify');
      } else if (report.installed) {
        setFailure('plugin.review.installed');
      } else if (desktopOnly(report.platforms,access.profile)) {
        setFailure('plugin.review.desktop');
      } else if (report.compatibility.state!=='compatible') {
        setFailure('plugin.review.version');
      } else if (!report.entries_valid || !report.trusted || !report.signer_key_id?.trim() ||
          !/^[a-f0-9]{64}$/.test(report.package_sha256 ?? '')) {
        setFailure('plugin.review.verify');
      } else {
        const installed=report.dependencies?.length ? (await hostApiClient.getPluginsOverview()).plugins : undefined;
        if (valid()) setReview({report,installed});
      }
    } catch (error) {
      if (valid()) setFailure(error instanceof HttpError && error.status===403 ? 'plugin.install.denied' : 'plugin.review.verify');
    } finally {
      if (valid()) setChecking(false);
    }
  }

  const confirm = async (request?:PluginInstallRequestDto) => {
    if (!current() || pending.getState() || ticket.getState() || permission.getState()!==access || !access.manage) return;
    if (rec.action==='install' && (!request || !review || request.expected_sha256!==review.report.package_sha256 ||
        request.spec!==rec.source || request.allow_incompatible || request.accept_risk)) return;
    pending.setState(true);
    let waiting=false;
    try {
      if (rec.action==='install' && request) {
        const queued=await hostApiClient.installPlugin(request);
        tasks?.submitted([queued]);
        if (tasks && queued.id && inProgress(queued) && current()) {
          waiting=true;
          ticket.setState(queued.id);
        }
      } else {
        if (feed?.locked(rec.plugin_id)) return;
        const result=await hostApiClient.togglePlugin(rec.plugin_id,{enabled:true});
        tasks?.toggled(result);
      }
    } catch {
      if (rec.action==='install' && tasks) tasks.reportSubmissionFailure();
      else if (current()) reportUnconfirmed();
      dismiss();
      return;
    } finally {
      pending.setState(false);
    }
    if (!current()) return;
    if (!waiting) dismiss();
    await refresh();
  };

  let action;
  if (!access.manage) action=<RequestAccess rec={rec}/>;
  else if (task) action=<span role="status" data-testid="recommend-progress">
    {t('plugin.ops.progress',{status:t(`plugin.ops.task.${task.status}`),progress:task.progress})}
  </span>;
  else if (id) action=<span role="status">{t('plugin.review.lost')}</span>;
  else if (rec.action==='enable' || busy) action=<button className="btn primary sm" type="button"
    data-testid="plugin-recommend-confirm-btn" disabled={locked} onClick={()=>void confirm()}>
    {t(busy?'common.loading':'plugin.enable')}
  </button>;
  else if (review && rec.source) action=<div style={{flex:'1 1 100%',minWidth:0,overflowWrap:'anywhere'}}>
    <strong>{review.report.name} · {review.report.version}</strong>
    <PluginInstallReview report={review.report} spec={rec.source} profile={access.profile}
      canManageGrants={access.grants} installedPlugins={review.installed} onInstall={confirm}
      confirmTestId="plugin-recommend-confirm-btn" onCancel={()=>setReview(undefined)}/>
  </div>;
  else action=<>
    {failure && <span role="status">{t(failure)}</span>}
    <button type="button" className="btn primary sm" disabled={locked || checking}
      data-testid="recommend-review-notifications" onClick={()=>void inspect()}>
      {t(checking?'common.loading':locked?'plugin.review.busy':'plugin.review.inspect')}
    </button>
  </>;
  return <div className="approval-card-actions" style={{flexWrap:'wrap'}}>
    {action}
    <button type="button" className="btn ghost sm" disabled={busy}
      data-testid="plugin-recommend-dismiss-btn" onClick={dismiss}>{t('common.dismiss')}</button>
  </div>;
}
