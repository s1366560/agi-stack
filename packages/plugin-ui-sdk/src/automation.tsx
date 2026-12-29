import { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { usePluginScope } from './context';
import type { AutomationReceipt } from '@agistack/plugin-contracts/generated/AutomationReceipt';
import type { AutomationRequest } from '@agistack/plugin-contracts/generated/AutomationRequest';
import type { PluginUiSdk } from './types';

function valid(value: AutomationReceipt) {
  return value && typeof value.target_id === 'string' && value.target_id.length > 0 &&
    Number.isSafeInteger(value.revision) && value.revision > 0 &&
    typeof value.manual === 'boolean' && typeof value.can_control === 'boolean' &&
    typeof value.blocked_by_other === 'boolean' &&
    ['running', 'pausing', 'paused', 'unconfirmed'].includes(value.status);
}

/** The target and authority come from the authenticated plugin service. Changing
 * the visible chat does not change the device being controlled. */
export function AutomationControls({ sdk, target, zh, onChange }: {
  sdk: PluginUiSdk;
  target: 'browser' | 'cua';
  zh: boolean;
  onChange?: () => void;
}) {
  const { capabilityGeneration } = usePluginScope(sdk);
  const [current, setCurrent] = useState<AutomationReceipt>();
  const [writing, setWriting] = useState<'pause' | 'resume'>();
  const [issue, setIssue] = useState<'denied' | 'unknown' | 'changed'>();
  const observed = useRef<string | null>(null);
  useEffect(() => {
    if (!current) return;
    const key = JSON.stringify([current.target_id, current.revision, current.status, current.blocked_by_other]);
    if (observed.current && observed.current !== key) onChange?.();
    observed.current = key;
  }, [current, onChange]);
  const serial = useRef(0);
  const busy = useRef(false);
  const reading = useRef(false);
  const denied = useRef(false);
  const expected = useRef<AutomationRequest | undefined>(undefined);
  const latest = useRef<AutomationReceipt | undefined>(undefined);
  const read = useCallback(async () => {
    if (busy.current || reading.current) return;
    reading.current = true;
    const token = ++serial.current;
    try {
      const data = await sdk.routes.fetch<AutomationReceipt>('/automation', { signal: AbortSignal.timeout(8000) });
      if (!valid(data)) throw Error();
      if (token !== serial.current) return;
      denied.current = false;
      const previous = latest.current;
      if (previous?.target_id === data.target_id && previous.revision > data.revision) return;
      const pending = expected.current;
      const replaced = previous && previous.target_id !== data.target_id;
      const lost = pending && pending.operation_id !== data.operation_id;
      latest.current = data;
      setCurrent(data);
      if (replaced) {
        expected.current = undefined;
        setIssue('changed');
      } else if (lost && data.revision <= pending.expected_revision) setIssue('unknown');
      else {
        expected.current = undefined;
        setIssue(undefined);
      }
    } catch (err) {
      if (token !== serial.current) return;
      setCurrent(undefined);
      denied.current = [401, 403].includes((err as { status?: number })?.status ?? 0);
      setIssue(denied.current ? 'denied' : 'unknown');
    } finally {
      if (token === serial.current) reading.current = false;
    }
  }, [sdk]);

  useLayoutEffect(() => {
    observed.current = null;
    latest.current = undefined;
    expected.current = undefined;
    busy.current = false;
    reading.current = false;
    denied.current = false;
    setCurrent(undefined);
    setWriting(undefined);
    setIssue(undefined);
    void read();
    const visible = () => { if (!document.hidden) void read(); };
    const timer = setInterval(() => { if (!denied.current) visible(); }, 3000);
    window.addEventListener('online', visible);
    window.addEventListener('focus', visible);
    document.addEventListener('visibilitychange', visible);
    return () => {
      ++serial.current;
      clearInterval(timer);
      window.removeEventListener('online', visible);
      window.removeEventListener('focus', visible);
      document.removeEventListener('visibilitychange', visible);
    };
  }, [read, capabilityGeneration]);

  async function change() {
    if (!current?.can_control || busy.current || current.status === 'pausing' || issue ||
        current !== latest.current || sdk.scope.getSnapshot().capabilityGeneration !== capabilityGeneration) return;
    const token = ++serial.current;
    const request: AutomationRequest = {
      target_id: current.target_id, expected_revision: current.revision,
      operation_id: crypto.randomUUID(), pause: current.status !== 'paused',
    };
    expected.current = request;
    busy.current = true;
    reading.current = false;
    setWriting(request.pause ? 'pause' : 'resume');
    setIssue(undefined);
    let reconcile = false;
    try {
      let result = await sdk.routes.fetch<AutomationReceipt>('/automation', {
        method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(request),
        signal: AbortSignal.timeout(12000),
      });
      if (token !== serial.current) return;
      if (!valid(result) || result.target_id !== request.target_id || result.operation_id !== request.operation_id ||
          result.revision !== request.expected_revision + 1 ||
          (request.pause ? result.status === 'running' : result.status !== 'running')) throw Error();
      if (result.status === 'paused') {
        // A second window may already have resumed while the pause reply
        // was in flight. Only the latest observation may invite manual input.
        const now = await sdk.routes.fetch<AutomationReceipt>('/automation', {
          signal: AbortSignal.timeout(8000),
        });
        if (token !== serial.current) return;
        if (!valid(now) || now.target_id !== result.target_id ||
            now.operation_id !== result.operation_id || now.revision !== result.revision ||
            now.status !== 'paused' || !now.can_control) throw Error();
        result = now;
      }
      latest.current = result;
      expected.current = undefined;
      setCurrent(result);
    } catch {
      if (token !== serial.current) return;
      setIssue('unknown');
      setCurrent(undefined);
      reconcile = true;
    } finally {
      if (token === serial.current) {
        busy.current = false;
        setWriting(undefined);
        if (reconcile) void read();
      }
    }
  }

  const t = (cn: string, en: string) => zh ? cn : en;
  const computer = target === 'cua';
  const paused = current?.status === 'paused';
  const pausing = writing === 'pause' || current?.status === 'pausing';
  const retry = current?.status === 'unconfirmed';
  const label = paused && current.blocked_by_other
    ? computer ? t('仅解除整机暂停', 'Release the whole-computer pause') : t('仅解除此浏览器暂停', 'Release this browser pause')
    : paused ? t('恢复自动控制', 'Resume automation') :
    retry ? t('重试暂停', 'Retry pause') :
    current?.manual ? t('立即接管', 'Take over now') : t('暂停自动操作', 'Pause automation');
  const other = current?.blocked_by_other && (computer
    ? t('电脑自动输入仍受浏览器接管限制，请在浏览器面板核对状态。', 'Browser takeover still restricts computer input. Check the browser panel.')
    : t('整机接管仍限制浏览器自动操作，请在电脑面板核对状态。', 'Whole-computer takeover still restricts this browser. Check the computer panel.'));
  const warning = issue === 'denied' ? t('只有获授权的设备管理者可以接管。', 'Only an authorized device manager can take over.') :
    issue === 'changed' ? t('控制目标已变更，请核对当前状态。', 'The target changed. Check its current status.') :
    paused && !current.can_control ? t('已由另一位用户暂停，只有发起人可以恢复。', 'Another user paused automation. Only they can resume it.') :
    retry && !current?.can_control ? t('暂停状态未确认，请设备管理者检查控制记录。', 'Pause unconfirmed. Ask the device owner to check the control record.') :
    current && !current.can_control ? t('只读。你无权更改这台设备的自动控制。','Read only. You cannot change automation on this device.') :
    issue || retry ? t('尚未确认自动操作已停止，暂勿手动输入。', 'Pause unconfirmed. Wait before entering anything manually.') : null;
  const progress = writing === 'resume' ? t('正在恢复自动控制…','Resuming automation…') :
    pausing ? t('正在停止自动操作…','Stopping automation…') : null;
  if (!current && !warning && !progress) return <small role="status">{t('正在核对控制状态…','Checking automation…')}</small>;
  const name = computer ? t('整台电脑', 'Whole computer') : t('浏览器', 'Browser');
  // The target is an opaque device identifier, independent of the selected conversation.
  const id = current?.target_id;
  const suffix = id && /^[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}$/i.test(id)
    ? id.slice(-8) : id?.match(/^(?:browser|device)-([a-z0-9]{1,12})$/i)?.[1];
  return <section style={{display:'grid', gap:8, fontSize:13}}>
    <strong data-testid={target+'-automation-target'}>{suffix ? name + ' · ' + suffix : name}</strong>
    <div>{computer
      ? t('暂停本机所有会话的电脑和浏览器操作，释放键鼠。', 'Pause computer and browser automation across sessions on this device and release held inputs.')
      : t('暂停此浏览器所有窗口和标签页的自动操作。', 'Pause automation in every window and tab of this browser.')}</div>
    {!computer && current?.manual && <small>{t('为避免焦点切换时误输入，接管期间也会暂停本机的电脑自动输入。', 'Computer input also pauses so changing focus cannot redirect a keystroke here.')}</small>}
    {progress ? <div role="status">{progress}</div> :
      warning ? <div role="alert">{warning}</div> :
      paused && other ? <div role="status">{t('这里的自动操作已暂停。', 'Automation is paused here.')}</div> :
      paused ? <div role="status">{current.manual ? t('自动操作已暂停，可以手动操作。','Automation paused. You can take control.') :
        t('自动操作已暂停。此浏览器没有可手动操作的窗口。','Automation paused. This browser has no interactive window.')}</div> :
      current && !other && <div role="status">{t('已启用自动控制。','Automation enabled.')}</div>}
    {other && <div role="status">{other}</div>}
    <div style={{display:'flex',gap:8}}>
      {current?.can_control && !issue && (computer || !other || paused || retry) && <button type="button" className={'btn sm ' + (paused ? 'primary' : 'danger')}
        data-testid={target + (paused ? '-resume-btn' : '-stop-takeover-btn')}
        disabled={!!writing || pausing} onClick={() => void change()}>{label}</button>}
      {issue && issue !== 'denied' && <button type="button" className="btn sm" disabled={!!writing}
        onClick={() => void read()}>{t('重新检查', 'Check again')}</button>}
    </div>
    <small>{t('只想结束当前任务？请在对话中点“停止”。', 'To end only the current task, choose Stop in the conversation.')}</small>
  </section>;
}
