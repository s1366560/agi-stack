import { PageActions } from './recovery';
import { checkpointHintKeys } from './budget';
import { createContext, useContext, useState } from 'react';
import { CircleAlert } from 'lucide-react';

import { lookupBotMessage, useBotI18n, type BotMessageKey } from './i18n';
import type { BotSourceFailure } from '@agistack/bot-contracts/generated/BotSourceFailure';
import type { FailureInfo } from '@agistack/plugin-contracts/generated/FailureInfo';
import type { ClientPluginViewProps } from '@agistack/plugin-ui-sdk';

type OpenSettings = ClientPluginViewProps['host']['onOpenSettings'];
export const BotSettings = createContext<OpenSettings | undefined>(undefined);

const failureKeys: Record<string, BotMessageKey> = {
  ...checkpointHintKeys,
  NO_DECISION_CALL: 'bot.failure.NO_DECISION_CALL',
  MULTIPLE_DECISION_CALLS: 'bot.failure.MULTIPLE_DECISION_CALLS',
  MODEL_BINDING_CHANGED: 'bot.failure.MODEL_BINDING_CHANGED',
  REQUIRED_REVIEW_MISSING: 'bot.failure.REQUIRED_REVIEW_MISSING',
  ACP_ENDPOINT_UNAVAILABLE: 'bot.failure.ACP_ENDPOINT_UNAVAILABLE',
  ACP_SNAPSHOT_REJECTED: 'bot.failure.ACP_SNAPSHOT_REJECTED',
  ACP_SELECTION_CHANGED: 'bot.failure.ACP_SELECTION_CHANGED',
  DECISION_FAILED: 'bot.failure.DECISION_FAILED',
  TOOL_FAILED: 'bot.failure.TOOL_FAILED',
  DELEGATION_FAILED: 'bot.failure.DELEGATION_FAILED',
  DELEGATION_TIMED_OUT: 'bot.failure.DELEGATION_TIMED_OUT',
  DELEGATION_ORPHANED: 'bot.failure.DELEGATION_ORPHANED',
  CONTROL_TARGET_REQUIRED: 'bot.failure.CONTROL_TARGET_REQUIRED',
  SSRF_DENIED: 'bot.failure.SSRF_DENIED',
  AUTH_ERROR: 'bot.failure.AUTH_ERROR',
  INSUFFICIENT_QUOTA: 'bot.failure.INSUFFICIENT_QUOTA',
  RATE_LIMITED: 'bot.failure.RATE_LIMITED',
  MODEL_REFUSAL: 'bot.failure.MODEL_REFUSAL',
  FIRST_TOKEN_TIMEOUT: 'bot.failure.FIRST_TOKEN_TIMEOUT',
  STREAM_IDLE_TIMEOUT: 'bot.failure.STREAM_IDLE_TIMEOUT',
  STREAM_INTERRUPTED: 'bot.failure.STREAM_INTERRUPTED',
  INVALID_STREAM: 'bot.failure.INVALID_STREAM',
  OUTPUT_LIMIT: 'bot.failure.OUTPUT_LIMIT',
  INCOMPLETE_TOOL_CALL: 'bot.failure.INCOMPLETE_TOOL_CALL',
  CONTEXT_WINDOW_EXCEEDED: 'bot.failure.CONTEXT_WINDOW_EXCEEDED',
};

export function failureHintKey(failure?: Pick<FailureInfo, 'code'>): BotMessageKey {
  return failure && Object.hasOwn(failureKeys, failure.code)
    ? failureKeys[failure.code]
    : 'bot.failure.taskIncomplete';
}

export function failureHint(failure?: FailureInfo): readonly [string, string] {
  const key = failureHintKey(failure);
  return [lookupBotMessage('zh-CN', key), lookupBotMessage('en', key)];
}

const sourceCodes = new Set([
  'PROVIDER_FAILURE', 'PARTIAL_RESPONSE', 'QUOTA_EXCEEDED', 'ABORTED', 'EMPTY_RESPONSE', 'IMAGE_OFFLOAD_REQUIRED',
  'TLS_FAILED', 'CONNECT_FAILED', 'TRANSPORT_FAILED', 'UNCLASSIFIED', 'EXECUTION_FAILED',
  'TOOL_OUTCOME_UNKNOWN', 'TOOL_TIMEOUT', 'PTC_TIMEOUT', 'PTC_FUEL_EXHAUSTED', 'PERMISSION_DENIED',
  'CUA_APP_CONSENT_REQUIRED', 'CUA_ACCESSIBILITY_REQUIRED', 'CUA_SCREEN_RECORDING_REQUIRED', 'OPENSKY_ACCESSIBILITY_REQUIRED',
  'OPENSKY_SCREEN_RECORDING_REQUIRED', 'DELIVERY_BLOCKED', 'DELIVERY_PARTIAL', 'DELIVERY_UNVERIFIED',
]);

const sourceTools = new Set(['web_fetch', 'run_code', 'bash', 'read', 'edit', 'write', 'apply_patch',
  'read_large_result', 'grep', 'glob', 'list', 'screenshot']);

function sourceLabel(source?: BotSourceFailure): BotMessageKey | undefined {
  if (!source || !(sourceCodes.has(source.code) || Object.hasOwn(failureKeys, source.code))) return;
  switch (source.stage) {
    case 'model': return 'bot.failure.sourceModel';
    case 'tool': return 'bot.failure.sourceTool';
    case 'delivery': return 'bot.failure.sourceDelivery';
  }
}

export function FailureNotice({ failure, source, compact }: {
  failure?: FailureInfo; source?: BotSourceFailure; compact?: boolean;
}) {
  const { bt } = useBotI18n();
  const settings = useContext(BotSettings);
  const copy = useContext(PageActions)?.copyDiagnostic ?? navigator.clipboard?.writeText.bind(navigator.clipboard);
  const [copied, setCopied] = useState<'ok' | 'failed'>();
  const network = failure?.code === 'SSRF_DENIED';
  const known = failure && Object.hasOwn(failureKeys, failure.code);
  const open = known && settings && (network || failure.domain === 'model') && failure.actions.includes('open_settings');
  const wrapper = known && /^(NET-[A-F0-9]{16}|[0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12})$/i.test(failure.diagnostic_id)
    ? failure.code + ' ' + failure.diagnostic_id : undefined;
  const label = sourceLabel(source);
  const origin = label && source?.diagnostic_id && /^(LLM-[A-F0-9]{24}|NET-[A-F0-9]{16})$/i.test(source.diagnostic_id)
    ? source.code + ' ' + source.diagnostic_id : undefined;
  const diagnostic = [origin, wrapper].filter(Boolean).join(' · ');
  return <section className="bot-failure bot-row bot-wrap" role="status">
    <CircleAlert size={15} aria-hidden="true" />
    <span className="bot-text">{bt(failureHintKey(failure))}</span>
    {label && source && <span className="bot-text">{[
      bt(label), source.tool && sourceTools.has(source.tool) && source.tool, source.code,
      source.stage === 'tool' && source.code === 'CUA_APP_CONSENT_REQUIRED' && bt('bot.failure.appConsent'),
      !compact && source.step != null && Number.isSafeInteger(source.step) && bt('bot.failure.sourceStep', { step: source.step }),
      !compact && source.completed_calls != null && Number.isSafeInteger(source.completed_calls) && bt('bot.failure.sourceCompleted', { count: source.completed_calls }),
      source.partial && bt('bot.failure.sourcePartial'),
    ].filter(Boolean).join(' · ')}</span>}
    {open && <button className="btn sm" onClick={() => settings(network ? 'network' : 'models')}>
      {network ? bt('bot.failure.checkNetworkSettings') : bt('bot.failure.modelSettings')}</button>}
    {!compact && diagnostic && <details>
      <summary>{bt('bot.failure.viewDiagnostic')}</summary>
      <code className="bot-text">{diagnostic}</code>
      {copy && <button className="btn sm" onClick={() => {
        void copy(diagnostic).then(() => setCopied('ok')).catch(() => setCopied('failed'));
      }}>{copied === 'ok' ? bt('bot.failure.copied') : bt('bot.failure.copyDiagnosticId')}</button>}
      {copied === 'failed' && <span role="alert">{bt('bot.failure.copyFailed')}</span>}
    </details>}
  </section>;
}
