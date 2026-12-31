import type { JSX } from 'react';
import { CalendarClock, CalendarPlus, ExternalLink, ListChecks } from 'lucide-react';
import type { BotClient } from './client';
import { useBotI18n } from './i18n';
import { RoutineCard } from './Routines';
import { draftRoutine, RoutineEditor } from './RoutineEditor';
import { useRoutines } from './useRoutines';
import { EmptyState } from './ui/Controls';
import type { BotSnapshot } from '@agistack/bot-contracts/generated/BotSnapshot';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';

export interface RoutinesPanelProps {
  sdk: PluginUiSdk;
  data: BotSnapshot;
  client: BotClient;
  onOpenRoutines?: (conversationKey: string) => boolean | void;
  onSelectConversation: (conversationKey: string) => void;
  onClose: () => void;
}

export function ConsoleRoutinesPanel({
  sdk, data, client, onOpenRoutines, onSelectConversation, onClose,
}: RoutinesPanelProps): JSX.Element {
  const { bt } = useBotI18n();
  const { targets, items, loading, edit, editing, busy, post, error, setError, reload, conflict } =
    useRoutines({ sdk, data, client, refresh: client.refresh });
  const initial = targets.length === 1 ? targets[0].key : '';
  function openInChat(id: string) {
    if (!targets.some(c => c.key === id) || onOpenRoutines?.(id) === false) {
      setError(bt('bot.workspace.restoreArchivedFirst'));
    } else if (!onOpenRoutines) {
      onSelectConversation(id);
      onClose();
    }
  }
  return <>
    <div className="bt-console-head">
      <h2>{bt('bot.console.routinesHeading')}</h2>
      {!editing && targets.length > 0 && <div className="bt-console-actions">
        <button type="button" className="btn primary sm" disabled={busy}
          onClick={() => edit(draftRoutine(initial, false))}>
          <CalendarPlus size={14} />{bt('bot.routines.newRoutine')}
        </button>
        <button type="button" className="btn sm" disabled={busy}
          onClick={() => edit(draftRoutine(initial, true))}>
          <ListChecks size={14} />{bt('bot.routines.newReport')}
        </button>
      </div>}
    </div>
    {error && <div className="bot-banner" role="alert">{error}
      {!editing && <button className="btn sm" onClick={reload}>{bt('bot.common.retry')}</button>}
    </div>}
    {editing ? <RoutineEditor initial={editing} conflict={conflict} selectTarget targets={targets} busy={busy}
      save={item => void post(item)} back={() => edit(null)} />
      : loading ? <p role="status" className="bot-empty">{bt('bot.console.routinesLoading')}</p>
      : !items.length ? <EmptyState icon={<CalendarClock size={24} />}
        title={bt('bot.console.routinesEmpty')} description={bt('bot.console.routinesEmptyDesc')} />
      : <div className="bt-console-list">
        {items.map(item => {
          const id = item.conversation_id;
          const active = targets.some(c => c.key === id);
          const name = data.bots.find(b => 'bot:' + b.id === id)?.name ?? data.rooms.find(r => 'room:' + r.id === id)?.name;
          return <RoutineCard key={item.id} item={item} active={active} name={name} busy={busy}
            sdk={sdk} client={client} edit={() => edit(item)}
            history={data.tasks.filter(t => t.routine_id === item.id && t.conversation_id === id)}
            act={action => void post({ id: item.id, version: item.version, action })}>
            <button type="button" className="btn ghost sm" disabled={!active || busy}
              title={!active ? bt('bot.workspace.restoreArchivedFirst') : undefined} onClick={() => openInChat(id)}>
              <ExternalLink size={13} />{bt('bot.console.openRoutineEditor')}
            </button>
          </RoutineCard>;
        })}
      </div>}
  </>;
}
