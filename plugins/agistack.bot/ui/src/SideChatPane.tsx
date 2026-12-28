import { useDraftPort } from '@agistack/plugin-ui-sdk';
import { useRecoveryStore } from './recovery';
import { useCallback, useEffect, useMemo, useRef, useState, type JSX } from 'react';
import { ArrowUp, CircleAlert, Info, MessageSquareDashed, MoreHorizontal, Plus } from 'lucide-react';

import { ConfirmDialog, MarkdownBody } from '@agistack/ui-primitives';
import { errorText, type BotClient } from './client';
import { useBotI18n } from './i18n';
import { EmptyState } from './ui/Controls';
import { isImeComposing } from './ui/motion';
import './MemorySide.css';

import type { BotDefinition } from '@agistack/bot-contracts/generated/BotDefinition';
import type { BotSideChat } from '@agistack/bot-contracts/generated/BotSideChat';

export type PendingSideQuestion = string | { question: string; seq: number };

export interface SideChatPaneProps {
  bot: BotDefinition;
  client: Pick<
    BotClient,
    'listSideChats' | 'askSideChat' | 'deleteSideChat' | 'getLocale'
  >;
  pendingQuestion?: PendingSideQuestion | null;
  onConsumedPending?: () => void;
}

function upsertSideChat(list: BotSideChat[], next: BotSideChat): BotSideChat[] {
  const filtered = list.filter((item) => item.id !== next.id);
  return [next, ...filtered].sort(
    (a, b) => b.updated_at - a.updated_at || a.id.localeCompare(b.id),
  );
}

function mergeLoadedChats(current: BotSideChat[], loaded: BotSideChat[]): BotSideChat[] {
  const byId = new Map<string, BotSideChat>();
  for (const item of loaded) byId.set(item.id, item);
  for (const item of current) {
    const existing = byId.get(item.id);
    if (!existing || item.turns.length > existing.turns.length || item.updated_at > existing.updated_at) {
      byId.set(item.id, item);
    }
  }
  return [...byId.values()].sort(
    (a, b) => b.updated_at - a.updated_at || a.id.localeCompare(b.id),
  );
}

export function SideChatPane({
  bot,
  client,
  pendingQuestion,
  onConsumedPending,
}: SideChatPaneProps): JSX.Element {
  const { bt } = useBotI18n();
  const [chats, setChats] = useState<BotSideChat[]>([]);
  const [loading, setLoading] = useState(true);
  const [activeChatId, setActiveChatId] = useState<string | null>(null);
  const sideKey = 'bot:side:' + encodeURIComponent(JSON.stringify([bot.id,activeChatId]));
  const local = useDraftPort(useRecoveryStore(sideKey),sideKey);
  const {value:draft,setValue:setDraft} = local;
  const returnedKey = 'bot:unsent:' + encodeURIComponent(bot.id);
  const returned = useDraftPort(useRecoveryStore(returnedKey),returnedKey);
  const [asking, setAsking] = useState(false);
  const [prompt, setPendingPrompt] = useState<{ chat: string | null; text: string }>();
  const pendingPrompt = prompt?.chat === activeChatId ? prompt.text : '';
  const blockedInput = asking && (!prompt || prompt.chat === activeChatId);
  const selection = useRef(0);
  const [error, setError] = useState('');

  const [removal, setRemoval] = useState<BotSideChat>();
  const [deleting, setDeleting] = useState<string>();
  const [scheduled, setScheduled] = useState<BotSideChat>();
  const deletion = useRef<symbol | null>(null);
  const inputRef = useRef<HTMLTextAreaElement>(null);
  const mountedRef = useRef(true);
  const creatingNewRef = useRef(false);
  const activeChatRef = useRef<string | null>(null);
  const lastConsumedTokenRef = useRef<string | null>(null);
  const askSeqRef = useRef(0);
  const inFlightPromptsRef = useRef<Map<number, string>>(new Map());
  const botIdRef = useRef(bot.id);
  botIdRef.current = bot.id;
  activeChatRef.current = activeChatId;

  useEffect(() => {
    mountedRef.current = true;
    return () => {
      mountedRef.current = false;
    };
  }, []);

  const { listSideChats, askSideChat, getLocale } = client;

  // Lazy load side chats only while SideChatPane is mounted inside the active Side Chat tab.
  useEffect(() => {
    const controller = new AbortController();
    creatingNewRef.current = false;
    askSeqRef.current += 1;
    inFlightPromptsRef.current.clear();
    deletion.current = null;
    setRemoval(undefined);
    setDeleting(undefined);
    setScheduled(undefined);
    setChats([]);
    setActiveChatId(null);
    setLoading(true);
    setAsking(false);
    setError('');
    setPendingPrompt(undefined);

    listSideChats(bot.id, controller.signal)
      .then((loaded) => {
        if (controller.signal.aborted || !mountedRef.current) return;
        setChats((prev) => mergeLoadedChats(prev, loaded));
        if (!creatingNewRef.current && !activeChatRef.current && loaded.length > 0) {
          setActiveChatId(loaded[0].id);
        }
      })
      .catch((err) => {
        if (!controller.signal.aborted && mountedRef.current) {
          setError(errorText(err, getLocale()));
        }
      })
      .finally(() => {
        if (!controller.signal.aborted && mountedRef.current) {
          setLoading(false);
        }
      });

    return () => controller.abort();
  }, [bot.id, listSideChats, getLocale]);

  const submitQuestion = useCallback(
    async (rawQuestion: string, targetChatId: string | undefined, clearDraft: boolean) => {
      const trimmed = rawQuestion.trim();
      if (!trimmed) return;
      setScheduled(chat => chat?.id === targetChatId ? undefined : chat);
      const targetBotId = bot.id;
      const reqId = ++askSeqRef.current;
      inFlightPromptsRef.current.set(reqId, trimmed);
      setAsking(true);
      const selectedAtStart = selection.current;
      setPendingPrompt({ chat: targetChatId ?? null, text: trimmed });
      setError('');
      const submitted = local.revision;
      if (!clearDraft) returned.setValue(rawQuestion);
      if (!targetChatId) {
        creatingNewRef.current = true;
        setActiveChatId(null);
      }
      try {
        const updated = await askSideChat({
          bot_id: targetBotId,
          ...(targetChatId ? { chat_id: targetChatId } : {}),
          question: trimmed,
        });
        if (!mountedRef.current || botIdRef.current !== targetBotId) return;
        if (!inFlightPromptsRef.current.has(reqId)) return;
        if (updated.bot_id !== targetBotId || (targetChatId && updated.id !== targetChatId)) {
          throw Error('Mismatched side chat');
        }
        setChats((prev) => upsertSideChat(prev, updated));
        // A recorded failure is still an unanswered question. Leave it in
        // its original draft instead of switching to a fresh, empty composer.
        if (updated.turns.at(-1)?.status === 'failed') {
          if (!targetChatId && reqId === askSeqRef.current && selectedAtStart === selection.current) {
            setError(bt('bot.side.failedTurn'));
          }
          return;
        }
        if (clearDraft) local.clear(submitted);
        else if (reqId === askSeqRef.current) returned.setValue('');
        if (reqId === askSeqRef.current && selectedAtStart === selection.current) {
          creatingNewRef.current = false;
          setActiveChatId(updated.id);
        }
      } catch (err) {
        if (!mountedRef.current || botIdRef.current !== targetBotId) return;
        if (reqId === askSeqRef.current && selectedAtStart === selection.current) {
          setError(errorText(err, getLocale()));
        }
      } finally {
        if (mountedRef.current && botIdRef.current === targetBotId) {
          inFlightPromptsRef.current.delete(reqId);
          if (inFlightPromptsRef.current.size === 0) {
            setAsking(false);
            setPendingPrompt(undefined);
          } else if (reqId === askSeqRef.current) {
            setPendingPrompt(undefined);
          }
        }
      }
    },
    [bot.id, bt, askSideChat, getLocale, local.clear, local.revision, returned.setValue],
  );

  // Consume question handed off from `/side <question>` in the main composer.
  useEffect(() => {
    if (!pendingQuestion) {
      lastConsumedTokenRef.current = null;
      return;
    }
    const text =
      typeof pendingQuestion === 'string'
        ? pendingQuestion.trim()
        : pendingQuestion.question.trim();
    const token =
      typeof pendingQuestion === 'string'
        ? `str:${bot.id}:${text}`
        : `seq:${bot.id}:${pendingQuestion.seq}:${text}`;
    if (!text || lastConsumedTokenRef.current === token) return;
    lastConsumedTokenRef.current = token;
    onConsumedPending?.();
    void submitQuestion(text, undefined, false);
  }, [pendingQuestion, bot.id, onConsumedPending, submitQuestion]);

  async function handleDelete(chat: BotSideChat) {
    if (deletion.current || !chats.includes(chat) || chat.bot_id !== bot.id) return;
    const op = Symbol();
    const current = () => mountedRef.current && deletion.current === op && botIdRef.current === bot.id;
    deletion.current = op;
    setDeleting(chat.id);
    setError('');
    try {
      const result = await client.deleteSideChat(chat.id, bot.id);
      if (!current()) return;
      if (!result?.ok) {
        setError(bt('bot.side.deleteUnknown'));
        return;
      }
      setChats((prev) => {
        const remaining = prev.filter((item) => item.id !== chat.id);
        if (activeChatRef.current === chat.id) {
          setActiveChatId(remaining[0]?.id ?? null);
        }
        return remaining;
      });
    } catch (err) {
      if (current()) setError(errorText(err, client.getLocale()));
    } finally {
      if (current()) {
        deletion.current = null;
        setRemoval(undefined);
        setDeleting(undefined);
      }
    }
  }

  // The service has no undelete operation. Keep the original row intact
  // until the grace period expires. Navigating away cancels the timer.
  const remove = useRef(handleDelete);
  remove.current = handleDelete;
  const sameTarget = scheduled && scheduled.bot_id === bot.id && chats.includes(scheduled);
  useEffect(() => {
    if (!scheduled) return;
    if (!sameTarget) {
      setScheduled(undefined);
      return;
    }
    const timeout = window.setTimeout(() => {
      if (!mountedRef.current || scheduled.bot_id !== botIdRef.current) return;
      setScheduled(undefined);
      void remove.current(scheduled);
    }, 10_000);
    return () => window.clearTimeout(timeout);
  }, [scheduled, sameTarget]);

  const removingCurrent = !!deleting && deleting === activeChatId;
  const activeChat = useMemo(
    () => chats.find((item) => item.id === activeChatId) ?? null,
    [chats, activeChatId],
  );

  return (
    <div className="bt-side-pane">
      {removal && removal.bot_id === bot.id && chats.includes(removal) && (
        <ConfirmDialog open destructive busy={!!deleting}
          title={bt('bot.side.deleteThread', {title:removal.title})}
          description={<div style={{overflowWrap:'anywhere'}}>
            <p>{bt('bot.side.deleteImpact', {count:removal.turns.length})}</p>
            {removal.turns.length > 0 && <blockquote>{removal.turns.at(-1)?.question.slice(0,160)}</blockquote>}
          </div>}
          confirmLabel={bt('bot.side.confirmDelete')}
          cancelLabel={bt('bot.common.cancel')}
          onCancel={() => setRemoval(undefined)} onConfirm={() => {
            setScheduled(removal);
            setRemoval(undefined);
          }} />
      )}
      {deleting && <div className="bt-side-banner" role="status">{bt('bot.side.deleting')}</div>}
      {scheduled && sameTarget && (
        <div className="bt-side-banner" role="status">
          <span>{bt('bot.side.pendingDelete', {title: scheduled.title})}</span>
          <button type="button" className="btn sm" onClick={() => setScheduled(undefined)}>
            {bt('bot.side.undoDelete')}
          </button>
        </div>
      )}
      <div className="bt-side-banner" role="note">
        <Info size={14} aria-hidden="true" />
        <span>{bt('bot.side.banner')}</span>
      </div>

      <div className="bt-side-bar">
        <button
          type="button"
          className="btn ghost sm"
          disabled={asking}
          onClick={() => {
            creatingNewRef.current = true;
            setActiveChatId(null);
            setError('');
            inputRef.current?.focus({ preventScroll: true });
          }}
        >
          <Plus size={13} aria-hidden="true" />
          <span>{bt('bot.side.newThread')}</span>
        </button>

        {chats.length > 0 && (
          <div className="bt-side-threads" aria-label={bt('bot.side.threadsLabel')}>
            {chats.map((chat) => {
              const selected = chat.id === activeChatId;
              return (
                <div
                  key={chat.id}
                  className="bt-side-chip"
                  data-active={selected ? 'true' : undefined}
                >
                  <button
                    type="button"
                    className="bt-side-chip-select"
                    aria-pressed={selected}
                    title={chat.title}
                    onClick={() => {
                      if (activeChatRef.current !== chat.id) selection.current++;
                      creatingNewRef.current = false;
                      setActiveChatId(chat.id);
                      setError('');
                    }}
                  >
                    {chat.title}
                  </button>
                  <button
                    type="button"
                    className="bt-side-chip-del"
                    aria-label={bt('bot.side.more', { title: chat.title })}
                    aria-haspopup="dialog"
                    disabled={asking || !!deleting || !!scheduled}
                    onClick={() => setRemoval(chat)}
                  >
                    <MoreHorizontal size={14} aria-hidden="true" />
                  </button>
                </div>
              );
            })}
          </div>
        )}
      </div>

      {error && (
        <div className="bt-mem-alert" role="alert">
          <CircleAlert size={14} aria-hidden="true" />
          <span>{error}</span>
        </div>
      )}

      <div className="bt-side-turns">
        {loading && chats.length === 0 && !asking ? (
          <small role="status">{bt('bot.side.loading')}</small>
        ) : activeChat ? (
          activeChat.turns.map((turn) => (
            <div key={turn.id} className="bt-side-turn">
              <div className="bt-side-q">{turn.question}</div>
              {turn.status === 'failed' ? (
                <div className="bt-mem-alert" role="alert">
                  <CircleAlert size={14} aria-hidden="true" />
                  <span>{turn.error || bt('bot.side.failedTurn')}</span>
                </div>
              ) : turn.answer ? (
                <div className="bt-side-a">
                  <MarkdownBody text={turn.answer} allowImages={false} />
                </div>
              ) : null}
            </div>
          ))
        ) : !asking ? (
          <EmptyState
            icon={<MessageSquareDashed size={22} aria-hidden="true" />}
            title={bt('bot.details.sideChatEmptyTitle')}
            description={bt('bot.side.emptyDesc')}
          />
        ) : null}

        {asking && pendingPrompt && (
          <div className="bt-side-turn">
            <div className="bt-side-q">{pendingPrompt}</div>
            <div className="bt-side-thinking" role="status">
              {bt('bot.side.thinking')}
            </div>
          </div>
        )}
      </div>

      {!asking && returned.value && <section role="status">
        <span>{getLocale().startsWith('zh') ? '侧聊问题尚未确认送达' : 'Side question delivery unconfirmed'}</span>
        <textarea readOnly value={returned.value} aria-label={bt('bot.side.inputAria')}/>
        <button type="button" disabled={!!draft} onClick={()=>{
          setDraft(returned.value);
          returned.clear(returned.revision);
        }}>{getLocale().startsWith('zh') ? '恢复问题' : 'Restore question'}</button>
      </section>}
      <form
        className="bt-side-composer"
        onSubmit={(e) => {
          e.preventDefault();
          if (!asking && !removingCurrent && draft.trim()) {
            void submitQuestion(draft, activeChatId ?? undefined, true);
          }
        }}
      >
        <textarea
          ref={inputRef}
          rows={2}
          aria-label={bt('bot.side.inputAria')}
          placeholder={bt('bot.side.inputPlaceholder')}
          value={draft}
          disabled={blockedInput || removingCurrent}
          onChange={(e) => {
            if (scheduled?.id === activeChatId) setScheduled(undefined);
            setDraft(e.target.value);
          }}
          onKeyDown={(e) => {
            if (isImeComposing(e)) return;
            if (e.key === 'Enter' && !e.shiftKey) {
              e.preventDefault();
              if (!asking && !removingCurrent && draft.trim()) {
                void submitQuestion(draft, activeChatId ?? undefined, true);
              }
            }
          }}
        />
        <button
          type="submit"
          className="btn primary sm"
          aria-label={bt('bot.side.send')}
          disabled={asking || removingCurrent || !draft.trim()}
        >
          <ArrowUp size={14} aria-hidden="true" />
          <span>{bt('bot.side.send')}</span>
        </button>
      </form>
    </div>
  );
}
