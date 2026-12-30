import { useState } from 'react';
import { Square } from 'lucide-react';
import { ConfirmDialog } from '@agistack/ui-primitives';
import type { BotDefinition } from '@agistack/bot-contracts/generated/BotDefinition';
import type { BotRoom } from '@agistack/bot-contracts/generated/BotRoom';
import type { BotTask } from '@agistack/bot-contracts/generated/BotTask';
import { isActive } from './client';
import { useBotI18n } from './i18n';

interface StopProps {
  disabled?: boolean;
  stopping: boolean;
  className?: string;
  onStop: () => void;
}

function StopButton({ disabled, stopping, className, onStop, label, title, description, confirmLabel }: StopProps & {
  label: string;
  title?: string;
  description?: string;
  confirmLabel?: string;
}) {
  const { bt } = useBotI18n();
  const [confirm, setConfirm] = useState(false);
  const blocked = disabled || stopping;
  return <>
    <button type="button" className={className ?? 'btn ghost sm'} aria-label={label}
      disabled={blocked} onClick={() => title ? setConfirm(true) : onStop()}>
      <Square size={11} aria-hidden="true" />
      <span>{stopping ? bt('bot.activity.stopping') : label}</span>
    </button>
    {title && confirm && !blocked && <ConfirmDialog open destructive title={title} description={description}
      confirmLabel={confirmLabel ?? label} cancelLabel={bt('bot.common.cancel')}
      onCancel={() => setConfirm(false)}
      onConfirm={() => { setConfirm(false); onStop(); }} />}
  </>;
}

export function StopTaskButton({ task, tasks, ...props }: StopProps & { task: BotTask; tasks: BotTask[] }) {
  const { bt } = useBotI18n();
  // Runtime cancellation also propagates to active children. Never stop unrelated roots.
  const cascade = tasks.some(child => child.parent_task_id === task.task_id && isActive(child));
  return <StopButton {...props} key={task.task_id + ':' + task.revision}
    label={bt('bot.island.stop')}
    title={cascade ? bt('bot.details.stopTreeTitle') : undefined}
    description={task.objective} />;
}

export function StopRoomButton({ room, member, label, ...props }: StopProps & {
  room: BotRoom; member?: BotDefinition; label: string;
}) {
  const { bt } = useBotI18n();
  const scope = { room: room.name || room.id, member: member?.name ?? '' };
  return <StopButton {...props} key={JSON.stringify([room.id, member?.id])}
    label={label} confirmLabel={member ? label : bt('bot.details.stopAll')}
    title={bt(member ? 'bot.details.stopMemberTitle' : 'bot.details.stopAllTitle', scope)}
    description={bt(member ? 'bot.details.stopMemberDescription' : 'bot.details.stopAllDescription', scope)} />;
}
