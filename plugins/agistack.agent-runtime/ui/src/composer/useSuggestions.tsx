import { useEffect, useState } from 'react';
import { useI18n } from '@agistack/plugin-ui-sdk';
import { useAgentRuntime } from '../AgentRuntimeContext';
import { useAgentPorts } from '../ports';
import { translateLocal } from '../locale';
import type { TriggerMode } from './inputTrigger';
import type { SkillSummaryDto } from '@agistack/skills-rules-contracts/generated/SkillSummaryDto';
import type { WorkspaceFileEntryDto } from '@agistack/dev-workspace-contracts/generated/WorkspaceFileEntryDto';

export function useSuggestions(activeMode:TriggerMode,activeSessionId:string|null,query?:string) {
  const {t,locale}=useI18n();
  const {localSession} = useAgentRuntime();
  const selection = localSession?.selection;
  const {workspace,workspaceRevision:revision,skillsRevision,listSkills}=useAgentPorts();
  const [atFiles,setAtFiles] = useState<WorkspaceFileEntryDto[]>([]);
  const [skills,setSkills] = useState<SkillSummaryDto[]>([]);
  const [status,setStatus] = useState<'ready'|'failed'|'loading'|'workspace'>('loading');
  const [retry,setRetry] = useState(0);
  useEffect(() => {
    setAtFiles([]);
    if (activeMode !== 'at' || !workspace) return;
    if (!activeSessionId && workspace.draft && !selection) {
      setStatus('workspace');
      return;
    }
    setStatus('loading');
    const params = new URLSearchParams({ q: query ?? '', limit: '12' });
    if (activeSessionId) params.set('session_id', activeSessionId);
    let cancelled = false;
    const timer = setTimeout(() => {
      void workspace.files(params,selection)
        .then((files) => {
          if (!cancelled) {
            setAtFiles(files);
            setStatus('ready');
          }
        })
        .catch(() => {
          if (!cancelled) setStatus('failed');
        });
    }, 90);
    return () => {
      clearTimeout(timer);
      cancelled = true;
    };
  }, [activeMode, activeSessionId, query, workspace, revision, selection,retry]);

  useEffect(() => {
    setSkills([]);
    if (activeMode !== 'slash') return;
    setStatus('loading');
    let cancelled = false;
    const draftScope = !activeSessionId && workspace?.draft && !selection ? null : selection;
    void listSkills(activeSessionId, draftScope)
      .then((list) => {
        if (!cancelled) {
          setStatus('ready');
          setSkills(
            list.filter((s) => s.enabled && (s.invocation?.user_invocable ?? true)),
          );
        }
      })
      .catch(() => {
        if (!cancelled) setStatus('failed');
      });
    return () => {
      cancelled = true;
    };
  }, [activeMode, activeSessionId, listSkills, revision, skillsRevision, selection, workspace,retry]);

  const feedback = (empty:boolean,focus:()=>void) => {
    if (activeMode !== 'at' && activeMode !== 'slash') return null;
    if (status==='ready' && !empty) return null;
    const key = status==='failed' ? (activeMode==='at' ? 'suggest.filesFailed' : 'suggest.skillsFailed')
      : status==='workspace' ? 'suggest.workspace' : status==='loading' ? 'suggest.loading' : 'suggest.none';
    return <div className="hitl-actions" role="status">
      <span>{translateLocal(key,locale,t)}</span>
      {status==='failed' && <button type="button" className="btn sm" onMouseDown={e=>e.preventDefault()}
        onClick={()=>{setRetry(n=>n+1);focus();}}>{translateLocal('chat.checkAgain',locale,t)}</button>}
    </div>;
  };
  return {atFiles,skills,feedback};
}
