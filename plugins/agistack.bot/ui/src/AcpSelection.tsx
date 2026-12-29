import { useEffect, useState } from 'react';
import type { BotAcpPaths } from '@agistack/bot-contracts/generated/BotAcpPaths';
import type { BotAcpSelection } from '@agistack/bot-contracts/generated/BotAcpSelection';
import type { BotDefinition } from '@agistack/bot-contracts/generated/BotDefinition';
import type { BotClient } from './client';
import { useBotI18n } from './i18n';
import { Modal } from './shared';

interface Props {
  bot: BotDefinition;
  client: BotClient;
  send: (selection: BotAcpSelection) => void;
  close: () => void;
}

export function sharingTargets(bot?: BotDefinition) {
  if (!bot || bot.disabled || bot.archived) return [];
  return bot.acp_grants?.filter(g => bot.targets.includes(g.target) && g.target.startsWith('acp:') &&
    g.available !== false && g.binding && g.transport === 'docker_stdio' &&
    (g.workspace === 'changes' || g.workspace === 'read')) ?? [];
}

function toggle(list: string[], item: string) {
  return list.includes(item) ? list.filter(x => x !== item) : [...list, item];
}

export function AcpSelection(props: Props) {
  const { bot, close } = props;
  const { bt } = useBotI18n();
  const endpoints = sharingTargets(bot);
  const identity = (ep: typeof endpoints[number]) =>
    JSON.stringify([bot.id, bot.version, ep.target, ep.binding, ep.workspace, ep.allow_network]);
  const [selected, setSelected] = useState(() => endpoints.length === 1 ? identity(endpoints[0]) : '');
  const endpoint = endpoints.find(e => identity(e) === selected);
  return <Modal title={bt('bot.conversation.chooseFilesAcp')} close={close}>
    <div className="bot-form bot-stack">
      <label>{bt('bot.acpSelect.recipient')}
        <select className="select-input" value={endpoint?.target ?? ''} onChange={e => {
          const next = endpoints.find(ep => ep.target === e.target.value);
          setSelected(next ? identity(next) : '');
        }}>
          {!endpoint && <option value="" disabled>{bt('bot.acpSelect.choose')}</option>}
          {endpoints.map(ep => <option key={ep.target} value={ep.target}>{ep.target}</option>)}
        </select>
      </label>
      {!endpoint && selected && <p role="alert">{bt('bot.acpSelect.changed')}</p>}
      {endpoint && <SelectionFiles key={selected} {...props} endpoint={endpoint} />}
    </div>
  </Modal>;
}

function SelectionFiles({ bot, client, send, endpoint }: Props & { endpoint: ReturnType<typeof sharingTargets>[number] }) {
  const { bt } = useBotI18n();
  const target = endpoint.target;
  const changes = endpoint.workspace === 'changes';
  const [files, setFiles] = useState<string[]>();
  const [query, setQuery] = useState('');
  const [paths, setPaths] = useState<string[]>([]);
  const [editable, setEditable] = useState<string[]>([]);
  const [create, setCreate] = useState('');
  const [preview, setPreview] = useState<BotAcpSelection>();
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState('');
  const { acpFiles } = client;
  const canList = bot.tools.includes('list');
  useEffect(() => {
    if (!canList) return;
    const controller = new AbortController();
    void acpFiles(bot.id, controller.signal).then(setFiles).catch(() => {
      if (!controller.signal.aborted) setFiles([]);
    });
    return () => controller.abort();
  }, [acpFiles, bot.id, canList]);
  const add = query.trim();
  const matches = files?.filter(path => !paths.includes(path) && path.includes(add)).slice(0, 10);
  const newFiles = changes ? create.split('\n').map(p => p.trim()).filter(Boolean) : [];
  const count = paths.length + newFiles.length;
  function select(path: string) {
    setPaths(toggle(paths, path));
    setEditable(editable.filter(f => f !== path));
  }
  async function verify() {
    if (busy) return;
    setBusy(true);
    setError('');
    const request: BotAcpPaths = { bot_id: bot.id, target, paths, editable: changes ? editable : [], create: newFiles };
    try {
      const next = await client.previewAcp(request);
      if (!next.binding || next.bot_version !== bot.version || next.request.target !== target || next.workspace !== endpoint.workspace ||
          next.allow_network !== endpoint.allow_network || next.request.bot_id !== bot.id ||
          (['paths', 'editable', 'create'] as const).some(k => JSON.stringify(next.request[k]) !== JSON.stringify(request[k])) ||
          next.files.length !== paths.length || next.files.some((f, i) => f.path !== paths[i])) throw new Error();
      setPreview(next);
    } catch {
      setError(bt('bot.acpSelect.verifyError'));
    } finally { setBusy(false); }
  }
  if (preview) return <>
    <strong className="bot-text">{preview.request.target} · {preview.allow_network ? bt('bot.review.networkAllowed') : bt('bot.acpSelect.noNetwork')}</strong>
    <p>{bt('bot.acpSelect.shareOnlyThese')}</p>
    {preview.files.map(f => <div className="bot-row bot-wrap" key={f.path}>
      <code className="bot-text">{f.path}</code><span>{f.size} B</span>
      <span className="pill">{preview.request.editable.includes(f.path) ? bt('bot.acpSelect.mayProposeEdits') : bt('bot.permissions.readOnlyLabel')}</span>
    </div>)}
    {preview.request.create.map(path => <div className="bot-row bot-wrap" key={path}>
      <code className="bot-text">{path}</code><span className="pill">{bt('bot.acpSelect.mayProposeCreation')}</span>
    </div>)}
    <div className="bot-row bot-wrap">
      <button className="btn" onClick={() => setPreview(undefined)}>{bt('bot.acpSelect.changeSelection')}</button>
      <button className="btn primary" onClick={() => send(preview)}>{bt('bot.acpSelect.confirmAndSend')}</button>
    </div>
  </>;
  return <>
    <div inert={busy} className="bot-stack">
      <p>{bt('bot.acpSelect.fileLimitsHint')}</p>
      <div className="bot-row">
        <input className="text-input" aria-label={bt('bot.acpSelect.findOrEnterPath')}
          placeholder="src/main.rs" value={query} onChange={e => setQuery(e.target.value)} />
        <button className="btn sm" disabled={!add || paths.includes(add)} onClick={() => { select(add); setQuery(''); }}>
          {bt('bot.acpSelect.addPath')}
        </button>
      </div>
      <div className="bot-proposal bot-stack">
        {paths.map(path => <div className="bot-row bot-wrap" key={path}>
          <label className="bot-check bot-text"><input type="checkbox" checked onChange={() => select(path)} />{path}</label>
          {changes && <label className="bot-check"><input type="checkbox"
            aria-label={bt('bot.acpSelect.allowEditsTo', { path })}
            checked={editable.includes(path)} onChange={() => setEditable(toggle(editable, path))} />
            {bt('bot.acpSelect.allowEdits')}</label>}
        </div>)}
        {matches?.map(path => <label className="bot-check bot-text" key={path}>
          <input type="checkbox" checked={false} onChange={() => select(path)} />{path}
        </label>)}
        {!matches?.length && !paths.length && <p>{bt('bot.acpSelect.enterRelativePath')}</p>}
      </div>
      {changes && <label>{bt('bot.acpSelect.newPathsLabel')}
        <textarea className="text-area" rows={2} value={create} onChange={e => setCreate(e.target.value)} />
      </label>}
    </div>
    {error && <span role="alert">{error}</span>}
    <button className="btn primary" disabled={busy || !count || count > 256} onClick={() => void verify()}>
      {bt('bot.acpSelect.previewSharing')} · {count}
    </button>
  </>;
}
