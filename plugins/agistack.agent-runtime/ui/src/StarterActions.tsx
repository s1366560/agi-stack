import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { StarterRequest } from '@agistack/plugin-contracts/generated/StarterRequest';
import type { StarterOptionsDto } from '@agistack/plugin-contracts/generated/StarterOptionsDto';
import { useLayoutEffect, useRef, useState } from 'react';
import { translateLocal } from './locale';
import type { WorkspaceDraft } from './ports';

type Props = {
  sdk: PluginUiSdk;
  workspace: WorkspaceDraft;
  preset: string | null;
  session?: string | null;
  locale: string;
  onChoose: (draft: string) => void;
};

const known = ['files', 'diff', 'test', 'memory'] as const;

export function StarterActions(props: Props) {
  if (props.workspace.folders.some(folder => folder.mode)) return null;
  // Retire in-flight results immediately, including a return to the first folder.
  const user = props.sdk.auth.getPrincipal();
  return <Options key={JSON.stringify([props.workspace, props.preset, props.session, user?.user_id,
    user?.tenant_id, user?.project_id, user?.role, user?.permissions, props.sdk.scope.getSnapshot().capabilityGeneration])}
    {...props}/>;
}

function Options({ sdk, workspace, preset, locale, session, onChoose }: Props) {
  const [result, setResult] = useState<StarterOptionsDto>();
  const [asking, setAsking] = useState(false);
  const [notice, setNotice] = useState('');
  const pending = useRef(0);
  const zh = locale.startsWith('zh');
  const query = async (recommend:boolean) => {
    const id = ++pending.current;
    setNotice('');
    setAsking(recommend);
    try {
      const request: StarterRequest = {workspace_binding: workspace, preset_id: preset, recommend};
      const path = session ? '/starters?session_id=' + encodeURIComponent(session) : '/starters';
      const next = await sdk.routes.fetch<StarterOptionsDto>(path, {
        method: 'POST', headers: {'Content-Type':'application/json'}, body: JSON.stringify(request),
      });
      if (id !== pending.current) return;
      if (!Array.isArray(next?.available)) throw Error();
      setResult(next);
      if (recommend && !next.recommended) setNotice(zh ? '暂无明确推荐，可直接选择任务。' : 'No recommendation. Choose any available task.');
    } catch {
      if (id !== pending.current) return;
      setResult(undefined);
      if (recommend || notice) setNotice(zh ? '暂时无法核实可用任务。' : 'Could not verify available tasks.');
    } finally {
      if (id === pending.current) setAsking(false);
    }
  };
  useLayoutEffect(() => {
    setResult(undefined);
    void query(false);
    return () => { pending.current++; };
  }, [sdk]);

  const options = known.filter(id => result?.available.includes(id));
  if (!options.length && !notice) return null;
  return <div className="starter-grid">
    {options.map(id => <button className="starter-chip" type="button" key={id}
      onClick={() => onChoose(translateLocal(`timeline.starter.${id}.prompt`, locale))}>
      {result?.recommended === id && (zh ? '推荐 · ' : 'Recommended · ')}
      {translateLocal(`timeline.starter.${id}.label`, locale)}
    </button>)}
    {options.length > 1 && !result?.recommended &&
      <button className="btn sm ghost" type="button" disabled={asking} aria-busy={asking}
        onClick={() => void query(true)}>
        {asking ? (zh ? '正在推荐…' : 'Choosing…') : (zh ? '请模型推荐' : 'Ask model to recommend')}
      </button>}
    {notice && <span role="status">{notice}</span>}
    {notice && !result && <button className="btn sm ghost" type="button" onClick={() => void query(false)}>
      {zh ? '重新检查' : 'Check again'}
    </button>}
  </div>;
}
