import { useEffect, useMemo, useRef, useState, type JSX } from 'react';
import { CheckCircle2, Cpu, XCircle } from 'lucide-react';

import { errorText, type BotClient } from './client';
import { useBotI18n } from './i18n';
import { BotAvatar } from './ui/Avatar';
import { EmptyState } from './ui/Controls';

import type { BotBatchModelSelection } from '@agistack/bot-contracts/generated/BotBatchModelSelection';
import type { BotBatchModelTarget } from '@agistack/bot-contracts/generated/BotBatchModelTarget';
import type { BotBatchModelResult } from '@agistack/bot-contracts/generated/BotBatchModelResult';
import type { BotCapabilities } from '@agistack/bot-contracts/generated/BotCapabilities';
import type { BotModelOption } from '@agistack/bot-contracts/generated/BotModelOption';
import type { BotSnapshot } from '@agistack/bot-contracts/generated/BotSnapshot';

const REASONING_KEEP = '__keep__';

function modelOptionLabel(option: BotModelOption): string {
  const id = option.provider + '/' + option.model;
  return option.name && option.name !== option.model ? option.name + ' · ' + id : id;
}

export interface BatchModelsPanelProps {
  data: BotSnapshot;
  client: BotClient;
}

export function ConsoleBatchModelsPanel({ data, client }: BatchModelsPanelProps): JSX.Element {
  const { bt } = useBotI18n();
  const activeBots = useMemo(
    () => data.bots.filter((b) => !b.archived && !b.disabled),
    [data.bots],
  );
  const [selected, setSelected] = useState<BotBatchModelTarget[]>([]);
  const [catalog, setCatalog] = useState<BotCapabilities | null>(null);
  const [modelChoice, setModelChoice] = useState('');
  const [provider, setProvider] = useState('');
  const [model, setModel] = useState('');
  const [reasoning, setReasoning] = useState(REASONING_KEEP);
  const [applying, setApplying] = useState(false);
  const [error, setError] = useState('');
  const [result, setResult] = useState<BotBatchModelResult | null>(null);

  const clientRef = useRef(client);
  clientRef.current = client;
  const mountedRef = useRef(true);

  useEffect(() => {
    mountedRef.current = true;
    void clientRef.current
      .capabilities()
      .then((cap) => {
        if (mountedRef.current) setCatalog(cap);
      })
      .catch((err) => {
        if (mountedRef.current) setError(errorText(err, clientRef.current.getLocale()));
      });
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const models = catalog?.models ?? [];
  const manual = modelChoice === 'manual';

  function handleSelectModel(choice: string) {
    setModelChoice(choice);
    if (choice === 'manual') return;
    if (!choice || choice === 'default') {
      setProvider('');
      setModel('');
      return;
    }
    const option = models[Number(choice)];
    setProvider(option?.provider ?? '');
    setModel(option?.model ?? '');
  }

  const supportsPatch = catalog?.batch_model_patch === true;
  const choice: BotBatchModelSelection = !modelChoice ? {kind:'keep'}
    : modelChoice === 'default' ? {kind:'default'}
    : {kind:'set', provider:provider.trim(), model:model.trim()};
  const active = new Map(activeBots.map(bot => [bot.id,bot]));
  const activeSelected = selected.filter(row => active.has(row.bot_id));
  const stale = activeSelected.some(row => active.get(row.bot_id)?.version !== row.version);
  const targets = activeSelected.filter(row => {
    const bot = active.get(row.bot_id)!;
    const changesModel = choice.kind === 'default' ? !!(bot.provider || bot.model)
      : choice.kind === 'set' && (choice.provider !== bot.provider || choice.model !== bot.model);
    return changesModel || (reasoning !== REASONING_KEEP && bot.reasoning !== reasoning);
  });
  const validSelection = choice.kind === 'set' ? !!(choice.provider && choice.model) : supportsPatch;
  const canApply = catalog && !applying && !stale && validSelection &&
    targets.length > 0 && targets.length <= 256;

  function toggleBot(id: string, version:number) {
    setSelected(prev => prev.some(row => row.bot_id === id)
      ? prev.filter(row => row.bot_id !== id)
      : [...prev,{bot_id:id,version}]);
  }

  async function applyBatch() {
    if (!canApply) return;
    setApplying(true);
    setError('');
    setResult(null);
    try {
      const effort = reasoning === REASONING_KEEP ? {} : {reasoning};
      // The two payloads cannot be confused by an older host. Never retry a
      // rejected versioned request through the legacy full-replacement API.
      const res = supportsPatch
        ? await clientRef.current.batchModels({targets,selection:choice,...effort})
        : await clientRef.current.batchModels({
            bot_ids:targets.map(row=>row.bot_id),provider:provider.trim(),model:model.trim(),...effort,
          });
      if (!mountedRef.current) return;
      if (res.results.length !== targets.length ||
          res.results.some((row,i)=>row.bot_id !== targets[i].bot_id)) {
        throw Error('Invalid batch result');
      }
      setResult(res);
      setSelected(targets.filter((_,i)=>!res.results[i].ok));
    } catch (err) {
      if (mountedRef.current) setError(errorText(err, clientRef.current.getLocale()));
    } finally {
      if (mountedRef.current) setApplying(false);
    }
  }

  const botNameById = useMemo(() => new Map(data.bots.map((b) => [b.id, b.name])), [data.bots]);

  return (
    <div className="bt-batch-panel">
      <div className="bt-console-head">
        <div>
          <h2>{bt('bot.console.batchTitle')}</h2>
          <p className="bt-console-sub">{bt('bot.console.batchDesc')}</p>
        </div>
        {activeBots.length > 0 && (
          <div className="bt-console-actions">
            <button
              type="button"
              className="btn ghost sm"
              disabled={applying}
              onClick={() => setSelected(activeBots.map((b) => ({bot_id:b.id,version:b.version})))}
            >
              {bt('bot.console.selectAll')}
            </button>
            <button
              type="button"
              className="btn ghost sm"
              disabled={applying || activeSelected.length === 0}
              onClick={() => setSelected([])}
            >
              {bt('bot.console.clearSelection')}
            </button>
          </div>
        )}
      </div>

      {error && <div className="bot-banner" role="alert">{error}</div>}

      {activeBots.length === 0 ? (
        <EmptyState
          icon={<Cpu size={24} />}
          title={bt('bot.console.batchNoActiveBots')}
          description={bt('bot.console.batchNoActiveBotsDesc')}
        />
      ) : (
        <>
          <div className="bt-console-list">
            {activeBots.map((bot) => {
              const checked = activeSelected.some(row=>row.bot_id === bot.id);
              const currentModel = [bot.provider.trim(), bot.model.trim()].filter(Boolean).join('/')
                || bt('bot.model.systemDefault');
              return (
                <label key={bot.id} className="bt-batch-bot-row">
                  <input
                    type="checkbox"
                    checked={checked}
                    disabled={applying}
                    onChange={() => toggleBot(bot.id,bot.version)}
                  />
                  <BotAvatar bot={bot} size={30} showBadge={false} />
                  <div className="bt-console-card-meta">
                    <span className="bt-console-card-title">{bot.name}</span>
                    <span className="bt-console-card-desc">{currentModel}</span>
                  </div>
                  {bot.model_blocked && (
                    <span className="bt-console-pill" data-tone="danger">
                      {bt('bot.console.modelBlockedBadge')}
                    </span>
                  )}
                </label>
              );
            })}
          </div>

          <div className="bt-batch-form">
            <div className="bt-batch-fields">
              <label>
                {bt('bot.console.targetModel')}
                <select
                  className="select-input"
                  disabled={applying}
                  value={modelChoice}
                  onChange={(e) => handleSelectModel(e.target.value)}
                >
                  <option value="">{bt('bot.console.batchKeepReasoning')}</option>
                  <option value="default" disabled={!supportsPatch}>{bt('bot.model.systemDefault')}</option>
                  {models.length > 0 && (
                    <optgroup label={bt('bot.model.configuredModels')}>
                      {models.map((opt, idx) => (
                        <option key={`${opt.provider}/${opt.model}`} value={String(idx)}>
                          {modelOptionLabel(opt)}
                        </option>
                      ))}
                    </optgroup>
                  )}
                  <option value="manual">{bt('bot.model.manualIds')}</option>
                </select>
              </label>

              <label>
                {bt('bot.model.reasoningEffort')}
                <select
                  className="select-input"
                  disabled={applying}
                  value={reasoning}
                  onChange={(e) => setReasoning(e.target.value)}
                >
                  <option value={REASONING_KEEP}>{bt('bot.console.batchKeepReasoning')}</option>
                  <option value="">{bt('bot.console.batchResetReasoning')}</option>
                  <option value="low">{bt('bot.model.low')}</option>
                  <option value="medium">{bt('bot.model.medium')}</option>
                  <option value="high">{bt('bot.model.high')}</option>
                </select>
              </label>
            </div>

            {manual && (
              <div className="bt-batch-fields">
                <label>
                  {bt('bot.model.provider')}
                  <input
                    className="text-input"
                    disabled={applying}
                    value={provider}
                    required
                    autoComplete="off"
                    spellCheck={false}
                    onChange={(e) => setProvider(e.target.value)}
                  />
                </label>
                <label>
                  {bt('bot.model.modelId')}
                  <input
                    className="text-input"
                    disabled={applying}
                    value={model}
                    required
                    autoComplete="off"
                    spellCheck={false}
                    onChange={(e) => setModel(e.target.value)}
                  />
                </label>
              </div>
            )}

            {catalog && !supportsPatch && <small>{bt('bot.console.batchUpgrade')}</small>}
            {stale && <span role="alert">{bt('bot.console.batchStale')}</span>}
            {targets.length > 256 && <span role="alert">{bt('bot.console.batchLimit')}</span>}
            <div className="bt-console-actions">
              <span className="bt-console-sub">
                {bt('bot.console.selectedCount', { count: activeSelected.length })}
              </span>
              <button
                type="button"
                className="btn primary sm"
                disabled={!canApply}
                onClick={() => void applyBatch()}
              >
                {applying
                  ? bt('bot.console.applyingBatch')
                  : bt('bot.console.applyBatch', { count: targets.length || activeSelected.length })}
              </button>
            </div>
          </div>

          {result && (
            <section className="bt-batch-results" role="status">
              <strong>
                {bt('bot.console.batchSummary', { updated: result.updated, failed: result.failed })}
              </strong>
              {result.results.map((item) => (
                <div key={item.bot_id} className="bt-batch-result-item">
                  <span>{botNameById.get(item.bot_id) || item.bot_id}</span>
                  {item.ok ? (
                    <span className="bt-console-pill" data-tone="ok">
                      <CheckCircle2 size={12} />
                      {bt('bot.console.batchItemOk')}
                    </span>
                  ) : (
                    <span className="bt-batch-err bot-row">
                      <XCircle size={13} />
                      {item.error === 'stale bot version' ? bt('bot.console.batchStale') : item.error || bt('bot.error.generic')}
                    </span>
                  )}
                </div>
              ))}
            </section>
          )}
        </>
      )}
    </div>
  );
}
