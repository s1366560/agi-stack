import { useEffect, useRef, useState } from 'react';
import { RotateCcw, Square } from 'lucide-react';
import type { TeamActionReceipt } from '@agistack/plugin-contracts/generated/TeamActionReceipt';
import type { TeamActionRequest } from '@agistack/plugin-contracts/generated/TeamActionRequest';
import type { TeamTaskDto } from '@agistack/plugin-contracts/generated/TeamTaskDto';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';

export function TeamControls({ sdk, task, sid, zh }: {
  sdk: PluginUiSdk;
  task: TeamTaskDto;
  sid: string;
  zh: boolean;
}) {
  const [receipt, setReceipt] = useState<TeamActionReceipt>();
  const [busy, setBusy] = useState<'retry' | 'cancel'>();
  const [unknown, setUnknown] = useState(false);
  const [confirmation, setConfirmation] = useState<TeamActionReceipt>();
  const confirm = !!confirmation && confirmation.attempt_id === receipt?.attempt_id &&
    confirmation.descendants === receipt?.descendants;
  const inFlight = useRef(false);
  const checkNow = useRef<() => void>(() => {});
  const generation = useRef(0);
  const owner = task.owner_id;
  const t = (cn: string, en: string) => zh ? cn : en;
  const matches = (row?: TeamActionReceipt) => row && row.task_id === task.id &&
    row.session_id === sid && row.owner_id === owner && row.revision === task.revision &&
    !!row.attempt_id && Number.isSafeInteger(row.descendants) && row.descendants >= 0 &&
    typeof row.can_cancel === 'boolean' && typeof row.can_retry === 'boolean' &&
    (!row.can_cancel || row.status === 'running') && (!row.can_retry || row.status === 'failed');
  const principal = sdk.auth.getPrincipal();
  const enabled = !!owner && ['in_progress','pending'].includes(task.status) &&
    ['read', 'write'].every(key => principal?.permissions.some(value =>
      ['*', 'agistack.agent-runtime:*', 'agistack.agent-runtime:' + key].includes(value)));

  useEffect(() => {
    setBusy(undefined);
    setReceipt(undefined);
    setConfirmation(undefined);
    setUnknown(false);
    if (!enabled || !owner) return;
    const query = new URLSearchParams({session_id: sid, task_id: task.id, revision: String(task.revision), owner_id: owner});
    let reading = false;
    let unavailable = false;
    let retired = false;
    async function check() {
      if (retired || reading || inFlight.current || sdk.scope.getSnapshot().sessionId !== sid) return;
      reading = true;
      const ticket = generation.current;
      try {
        const row = await sdk.routes.fetch<TeamActionReceipt>('/control?' + query, { signal: AbortSignal.timeout(8000) });
        if (retired || ticket !== generation.current) return;
        if (!matches(row)) throw Error();
        unavailable = false;
        setReceipt(row);
        setUnknown(false);
      } catch (error) {
        if (!retired && ticket === generation.current) {
          unavailable = [401, 403, 404, 409].includes((error as { status?: number })?.status ?? 0);
          setReceipt(undefined);
          setConfirmation(undefined);
        }
      } finally { reading = false; }
    }
    checkNow.current = () => void check();
    void check();
    const timer = setInterval(() => { if (!document.hidden && !unavailable) void check(); }, 3500);
    window.addEventListener('online', check);
    window.addEventListener('focus', check);
    return () => {
      retired = true;
      inFlight.current = false;
      ++generation.current;
      clearInterval(timer);
      window.removeEventListener('online', check);
      window.removeEventListener('focus', check);
    };
  }, [enabled, owner, sdk, sid, task.id, task.revision]);

  async function act(action: 'cancel' | 'retry') {
    if (!receipt || !owner || !enabled || inFlight.current || sdk.scope.getSnapshot().sessionId !== sid) return;
    if (action === 'cancel' && receipt.descendants > 0 && !confirm) {
      setConfirmation(receipt);
      return;
    }
    setConfirmation(undefined);
    inFlight.current = true;
    const token = ++generation.current;
    setBusy(action);
    const command: TeamActionRequest = {
      action, session_id: sid, task_id: task.id, revision: task.revision,
      owner_id: owner, expected_attempt: receipt.attempt_id, expected_descendants: receipt.descendants,
    };
    try {
      const next = await sdk.routes.fetch<TeamActionReceipt>('/control',{
        method: 'POST', headers: { 'content-type': 'application/json' }, body: JSON.stringify(command),
        signal: AbortSignal.timeout(15000),
      });
      if (token !== generation.current) return;
      if (!matches(next)) throw Error();
      if (action === 'retry' && next.attempt_id === receipt.attempt_id) throw Error();
      if (action === 'cancel' && (next.attempt_id !== receipt.attempt_id || next.status === 'running')) throw Error();
      setReceipt(next);
      setUnknown(false);
    } catch {
      if (token !== generation.current) return;
      setReceipt(undefined);
      setUnknown(true);
    } finally {
      if (token === generation.current) {
        inFlight.current = false;
        setBusy(undefined);
      }
    }
  }

  if (!enabled) return null;
  if (unknown) return (
    <div role="alert">
      {t('操作结果尚未确认，请核对原任务。', 'Outcome unconfirmed. Check the original task.')}
      <button type="button" className="btn sm" onClick={() => checkNow.current()}>
        {t('重新核对', 'Check again')}
      </button>
    </div>
  );
  if (!receipt) return null;
  const status: Partial<Record<TeamActionReceipt['status'], string>> = {
    running:t('执行中','Running'), cancelling:t('正在停止…','Stopping…'),
    cancelled:t('子智能体已停止','Subagent stopped'), completed:t('子智能体已完成','Subagent finished'),
    failed:t('子智能体执行失败','Subagent failed'), awaiting_user:t('等待你处理','Waiting for your input'),
  };
  return <div style={{display:'flex',alignItems:'center',flexWrap:'wrap',gap:8}}>
    <span role="status">{busy ? (busy === 'retry' ? t('正在重试…','Retrying…') : t('正在停止…','Stopping…')) : status[receipt.status]}</span>
    {receipt.can_cancel && <>
      {confirm && <span>{t('将同时停止下级任务，数量为 ', 'This will also stop dependent runs, total ')}{receipt.descendants}</span>}
      <button type="button" className="btn sm danger" disabled={!!busy} onClick={() => void act('cancel')}>
        <Square size={12}/>{confirm ? t('确认停止','Confirm stop') : t('取消子智能体','Cancel subagent')}
      </button>
      {confirm && <button type="button" className="btn sm" onClick={() => setConfirmation(undefined)}>{t('返回','Back')}</button>}
    </>}
    {receipt.can_retry && <button type="button" className="btn sm" disabled={!!busy} onClick={() => void act('retry')}>
      <RotateCcw size={12}/>{t('重试任务','Retry task')}
    </button>}
  </div>;
}
