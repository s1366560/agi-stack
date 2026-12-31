import type { LocalRecovery } from '@agistack/plugin-ui-sdk';
import type { TerminalSessionDto } from '@agistack/dev-workspace-contracts/generated/TerminalSessionDto';
import type { BackgroundJobInfo } from '@agistack/orchestration-contracts/generated/BackgroundJobInfo';
import type { SessionList } from './frame/agentSurface';
import type { NotificationStore } from './notifications/store';
import { localeRuntime, type I18nKey } from '@/i18n/localeRuntime';
import { displayText } from './notifications/displayText';

type Guard = ()=>'dirty'|'busy'|'ready';
type Area = 'settings'|'editor'|'saving'|'approval';
const guards = new Map<Guard,Area>();

export function registerRestartGuard(area:Area, guard:Guard) {
  guards.set(guard,area);
  return ()=>{guards.delete(guard);};
}

const recoveries=new Map<string,{owner:string;session:string;attachments:number;approvals:number}>();
export function updateRecoveryRisk(owner:string,session:string,data:LocalRecovery) {
  const attachments=data.edit?.attachmentIds?.filter(id=>id.startsWith('local-')).length ?? 0;
  const approvals=data.operations.filter(op=>op.kind==='approval').length;
  const key=JSON.stringify([owner,session]);
  if (attachments || approvals) recoveries.set(key,{owner,session,attachments,approvals});
  else recoveries.delete(key);
}

export interface DesktopWork {
  owner:string;
  active:readonly string[];
  guard:string;
  readChat?:()=>undefined | Pick<SessionList,'sessions'|'sessionStatusById'> & {
    sessionSummaries:Readonly<Record<string,Pick<SessionList['sessionSummaries'][string],'title'>>>;
  };
}
export type InspectionScope = 'host-restart' | 'page-reload';

type Check = DesktopWork & {
  scope?: InspectionScope;
  locale:string;
  notices:ReturnType<NotificationStore['read']>['current'];
  risks:readonly {session:string;plugin:string;receipt:boolean;draft:boolean}[];
  activePluginTasks?: readonly string[];
  read?:(plugin:string,path:string,options:RequestInit)=>Promise<unknown>;
};
const clean=(value:unknown)=>displayText(value,75).replace(/[\p{Cc}\p{Cf}]/gu,'');

// The renderer holds object identities. Only short display labels and a
// one-use comparison token leave the trusted page, never command output,
// draft text, folder paths, credentials or approval responses.
export function restartInspection() {
  let previous='';
  let token='';
  return async (current:()=>Check)=>{
    const first=current();
    const scope: InspectionScope = first.scope ?? 'host-restart';
    const isPageReload = scope === 'page-reload';
    const tr = (key: I18nKey) => localeRuntime.translateForLocale(first.locale, key);
    const names = {
      settings: tr('restart.settings'),
      editor: tr('restart.editor'),
      saving: tr('restart.saving'),
      approval: tr('restart.approval'),
      session: tr('restart.session'),
      job: tr('restart.job'),
      terminal: tr('restart.terminal'),
      pending: tr('restart.pending'),
      unsaved: tr('restart.unsaved'),
      unknown: tr('restart.unknown'),
      pluginTask: tr('restart.pluginTask'),
    };
    const work=new Map<string,string>();
    let blocked=false;
    const initial=first.readChat?.();
    const ids=initial?.sessions ?? [];
    const title=(id:string)=>clean(initial?.sessionSummaries[id]?.title) || clean(id) || names.session;
    const workspace='agistack.dev-workspace';
    const jobs='agistack.orchestration';
    const agent='agistack.agent-runtime';
    const fail=(id:string,name:string)=>{
      work.set('failed:'+id,names.unknown+' · '+name);
      blocked=true;
    };
    if (!isPageReload && (!first.guard || (first.active.includes(agent) && !initial))) fail(agent,names.session);
    const controller=new AbortController();
    const timeout=setTimeout(()=>controller.abort(),11000);
    const tasks:(()=>Promise<void>)[]=[];
    // Backend terminals and background jobs survive a frontend page reload,
    // so only host restarts need to inspect backend terminal/job routes.
    if (!isPageReload && first.read) {
      const read = first.read;
      // GET /terminals without a session covers only the unbound terminal group.
      for(const sid of [null,...ids]) {
        const suffix=sid?'?session_id='+encodeURIComponent(sid):'';
        if (first.active.includes(workspace)) tasks.push(async()=>{
          const session=sid?title(sid):'';
          try {
            const rows=await read(workspace,'/terminals'+suffix,{signal:controller.signal}) as TerminalSessionDto[];
            if (!Array.isArray(rows)) throw Error();
            for(const row of rows) {
              if (row.session_id!==sid || typeof row.terminal_id!=='string' || typeof row.alive!=='boolean') throw Error();
              if (row.alive) work.set('terminal:'+row.terminal_id,
                [names.terminal,session,clean(row.shell.split(/[/\\]/).at(-1)).slice(0,32),clean(row.terminal_id).slice(0,8)].filter(Boolean).join(' · '));
            }
          } catch {fail('terminal:'+sid,[names.terminal,session].filter(Boolean).join(' · '));}
        });
        if (sid && first.active.includes(jobs)) tasks.push(async()=>{
          try {
            const rows=await read(jobs,'/jobs'+suffix,{signal:controller.signal}) as BackgroundJobInfo[];
            if (!Array.isArray(rows)) throw Error();
            for (const row of rows) {
              if (row.session_id!==sid || typeof row.job_id!=='string' || !['running','completed','cancelled','failed'].includes(row.status)) throw Error();
              if (row.status==='running') work.set('job:'+row.job_id,[names.job,title(sid),clean(row.label).slice(0,48)].join(' · '));
            }
          } catch {fail('job:'+sid,names.job+' · '+title(sid));}
        });
      }
    }
    let cursor=0;
    const worker=async()=>{
      while(cursor<tasks.length && !controller.signal.aborted) {
        if (current().guard!==first.guard) {controller.abort();return;}
        await tasks[cursor++]();
      }
    };
    try {await Promise.all(Array.from({length:Math.min(tasks.length,6)},worker));}
    finally {clearTimeout(timeout);}
    const latest=current();
    const chat=latest.readChat?.();
    if (controller.signal.aborted || latest.guard!==first.guard || latest.readChat!==first.readChat ||
        JSON.stringify(chat?.sessions)!==JSON.stringify(initial?.sessions)) throw Error('Restart scope changed');
    for (const sid of ids) {
      const status=chat?.sessionStatusById?.[sid];
      if (status==='running') work.set('running:'+sid,names.session+' · '+title(sid));
      if (status==='awaiting_approval') work.set('approval:'+sid,names.pending+' · '+title(sid));
    }
    for (const notice of latest.notices) {
      if (notice.kind!=='action_required') continue;
      const sid=notice.sessionId;
      const label=sid ? title(sid) : clean(notice.source);
      work.set('approval:'+(sid||notice.key),[names.pending,label].filter(Boolean).join(' · '));
    }
    for (const pluginId of latest.activePluginTasks ?? []) {
      const label = clean(pluginId);
      if (label) work.set('plugin_task:' + label, [names.pluginTask, label].join(' · '));
    }
    if (latest.active.includes(agent)) for (const saved of recoveries.values()) {
      if (saved.owner!==latest.owner) continue;
      const target=ids.includes(saved.session)?title(saved.session):names.editor;
      const attachCopy = isPageReload
        ? tr('restart.reselectAttachmentsReload')
        : tr('restart.reselectAttachments');
      if (saved.attachments) work.set('attachment:'+saved.session,
        [target,attachCopy,saved.attachments].join(' · '));
      if (saved.approvals) work.set('receipt:'+saved.session,
        [target,tr('restart.unconfirmedApproval'),saved.approvals].join(' · '));
    }
    for (const risk of latest.risks) {
      work.set(JSON.stringify([risk.plugin,risk.session]),names.unsaved+' · '+(ids.includes(risk.session)?title(risk.session):names.editor));
    }
    for (const [guard,area] of guards) {
      const result=guard();
      if (result==='busy') blocked=true;
      if (result!=='ready') work.set(area,result==='dirty'?names.unsaved+' · '+names[area]:names[area]);
    }
    const rows=[...work.entries()].sort(([a],[b])=>a.localeCompare(b));
    const key=JSON.stringify([scope,first.guard,rows,blocked]);
    if (key!==previous) {previous=key;token=crypto.randomUUID();}
    const items=rows.slice(0,99).map(([,text])=>text);
    if (rows.length>99) items.push('+'+(rows.length-99));
    return {blocked,items,token};
  };
}

export function inspectPageReload(current: () => Omit<Check, 'scope'>) {
  return restartInspection()(() => ({ ...current(), scope: 'page-reload' }));
}

