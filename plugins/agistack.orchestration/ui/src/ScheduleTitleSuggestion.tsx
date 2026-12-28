import { useEffect, useRef, useState } from 'react';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { ScheduleTitleRequest } from '@agistack/orchestration-contracts/generated/ScheduleTitleRequest';
import type { ScheduleTitleResponse } from '@agistack/orchestration-contracts/generated/ScheduleTitleResponse';

type Props = {
  routes: PluginUiSdk['routes'];
  prompt: string;
  zh: boolean;
  locked: boolean;
  onTitle: (title: string) => void;
};

function request(routes: Props['routes'], input: ScheduleTitleRequest) {
  return routes.fetch<ScheduleTitleResponse>('/schedules?action=suggest_title', {
    method: 'POST',
    body: JSON.stringify(input),
  });
}

export function ScheduleTitleSuggestion({routes, prompt, zh, locked, onTitle}: Props) {
  const [available, setAvailable] = useState(false);
  const [busy, setBusy] = useState(false);
  const [failed, setFailed] = useState(false);
  const generation = useRef(0);

  useEffect(() => {
    let active = true;
    void request(routes, {probe:true}).then(result => {
      if (active) setAvailable('available' in result && result.available === true);
    }).catch(() => {
      if (active) setAvailable(false);
    });
    return () => { active = false; };
  }, [routes]);

  useEffect(() => {
    setFailed(false);
    return () => { generation.current++; };
  }, [prompt, routes, zh]);

  const suggest = async () => {
    if (locked || busy) return;
    const ticket = ++generation.current;
    setBusy(true);
    setFailed(false);
    try {
      const result = await request(routes, {prompt,locale:zh ? 'zh' : 'en'});
      const title = 'title' in result && typeof result.title === 'string' ? result.title.trim() : '';
      if (!title || [...title].length > 80 || /[\r\n]/.test(title)) throw Error('Invalid title');
      if (ticket === generation.current) onTitle(title);
    } catch {
      if (ticket === generation.current) setFailed(true);
    } finally {
      setBusy(false);
    }
  };

  if (!available) return null;
  return (
    <div className="span-all schedule-suggestion">
      <button type="button" className="btn sm" disabled={busy || locked} onClick={() => void suggest()}>
        {busy ? (zh ? '正在生成…' : 'Generating…') : (zh ? '建议名称' : 'Suggest a title')}
      </button>
      <small>{zh ? '点击后将任务内容发送给模型，可能产生费用。'
        : 'Sends your instructions to the model and may incur charges.'}</small>
      {failed && <small role="alert">{zh ? '暂时无法生成，请手动输入名称。'
        : 'Could not generate a title. Please enter a title manually.'}</small>}
    </div>
  );
}
