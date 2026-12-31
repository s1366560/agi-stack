import { focusSurface } from '@/host/frame/focus';
import React, { useEffect, useId, useLayoutEffect, useMemo, useRef, useState } from 'react';
import { CornerDownLeft, Search } from 'lucide-react';
import { formatShortcut } from '@agistack/ui-primitives';
import { useI18n } from '@/i18n/localeRuntime';

export interface CommandAction {
  id: string;
  label: string;
  group: string;
  shortcut?: string;
  keywords?: string;
  run: (launcher?: HTMLElement | null) => void;
}

export interface CommandPaletteProps {
  open: boolean;
  onClose: () => void;
  onRestoreFocus?: (origin: HTMLElement) => void;
  actions: CommandAction[];
}

function dismissDialog(dialog: HTMLDialogElement | null) {
  if (!dialog?.open) return;
  if (typeof dialog.close === 'function') dialog.close();
  else dialog.removeAttribute('open');
}

export function CommandPalette({
  open,
  onClose,
  onRestoreFocus,
  actions,
}: CommandPaletteProps): React.JSX.Element | null {
  const { t } = useI18n();
  const [query, setQuery] = useState('');
  const [selected, setSelected] = useState<string>();
  const restore = useRef(onRestoreFocus);
  useLayoutEffect(() => {
    restore.current = onRestoreFocus;
  }, [onRestoreFocus]);
  const dialogRef = useRef<HTMLDialogElement | null>(null);
  const opener = useRef<HTMLElement | null>(null);
  const inputRef = useRef<HTMLInputElement | null>(null);
  const composing = useRef(false);
  const listId = useId();
  const activeItemRef = useRef<HTMLButtonElement | null>(null);

  const filtered = useMemo(() => {
    const q = query.trim().toLowerCase();
    if (!q) return actions;
    return actions.filter((a) => `${a.label} ${a.group} ${a.keywords ?? ''}`.toLowerCase().includes(q));
  }, [actions, query]);
  const selectedIndex = filtered.findIndex((action) => action.id === selected);

  // Pin a result by destination. A late session or grant update must not
  // replace the highlighted command with its neighbour under Enter.
  useLayoutEffect(() => {
    if (open && selected === undefined && filtered.length) setSelected(filtered[0].id);
  }, [open, selected, filtered]);

  useLayoutEffect(() => {
    if (!open) {
      setQuery('');
      setSelected(undefined);
      return;
    }
    opener.current = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    composing.current = false;
    const dialog = dialogRef.current;
    if (dialog) {
      if (typeof dialog.showModal === 'function') {
        try {
          if (!dialog.open) dialog.showModal();
        } catch {
          dialog.setAttribute('open', '');
        }
      } else {
        dialog.setAttribute('open', '');
      }
    }
    const focusTimer = setTimeout(() => inputRef.current?.focus(), 0);
    return () => {
      clearTimeout(focusTimer);
      dismissDialog(dialog);
      const prev = opener.current;
      opener.current = null;
      if (prev && prev.isConnected) {
        queueMicrotask(() => {
          const active = document.activeElement;
          if (!prev.isConnected || (active && active !== document.body && active !== prev)) return;
          focusSurface(prev);
          restore.current?.(prev);
        });
      }
    };
  }, [open]);

  useEffect(() => {
    if (!open) return;
    const item = activeItemRef.current;
    if (item && typeof item.scrollIntoView === 'function') {
      item.scrollIntoView({ block: 'nearest' });
    }
  }, [open, selectedIndex, filtered.length]);

  if (!open) return null;

  const execute = (action: CommandAction | undefined): void => {
    if (!action) return;
    // A new dialog opened by the command needs to capture the original launcher.
    dismissDialog(dialogRef.current);
    const launcher = opener.current;
    focusSurface(launcher);
    opener.current = null;
    onClose();
    action.run(launcher);
  };

  return (
    <dialog
      ref={dialogRef}
      className="cmdk-layer"
      aria-label={t('shell.commandPalette')}
      aria-modal="true"
      data-testid="command-palette"
      onCancel={(e) => {
        e.preventDefault();
        if (!composing.current) onClose();
      }}
      onClick={(e) => {
        if (e.target === dialogRef.current) onClose();
      }}
    >
      <div className="cmdk-dialog" onClick={(e) => e.stopPropagation()}>
        <div className="cmdk-search-row">
          <Search size={15} style={{ color: 'var(--text-muted)' }} aria-hidden="true" />
          <input
            ref={inputRef}
            role="combobox"
            aria-expanded="true"
            aria-autocomplete="list"
            aria-controls={listId}
            aria-activedescendant={filtered[selectedIndex] ? `${listId}-${selectedIndex}` : undefined}
            aria-label={t('palette.filterLabel')}
            className="cmdk-input"
            placeholder={t('palette.placeholder')}
            value={query}
            onChange={(e) => {
              setQuery(e.target.value);
              setSelected(undefined);
            }}
            onCompositionStart={() => {
              composing.current = true;
            }}
            onCompositionEnd={() => {
              composing.current = false;
            }}
            onKeyDown={(e) => {
              if (composing.current || e.nativeEvent.isComposing || e.keyCode === 229) {
                e.stopPropagation();
                return;
              }
              if (e.key === 'Escape') {
                e.preventDefault();
                onClose();
              } else if (e.key === 'ArrowDown') {
                e.preventDefault();
                if (filtered.length) setSelected(filtered[(selectedIndex + 1) % filtered.length].id);
              } else if (e.key === 'ArrowUp') {
                e.preventDefault();
                if (filtered.length)
                  setSelected(filtered[selectedIndex <= 0 ? filtered.length - 1 : selectedIndex - 1].id);
              } else if (e.key === 'Enter') {
                e.preventDefault();
                execute(filtered[selectedIndex]);
              }
            }}
          />
          <span className="pill" style={{ fontSize: 10 }}>
            {formatShortcut('mod+k')}
          </span>
        </div>

        {selected !== undefined && selectedIndex < 0 && filtered.length > 0 && (
          <div role="status" style={{ padding: '8px 16px', color: 'var(--text-secondary)' }}>
            {t('palette.selectionMissing')}
          </div>
        )}
        <div className="cmdk-list" id={listId} role="listbox" aria-label={t('shell.commandPalette')}>
          {filtered.length === 0 ? (
            <div style={{ padding: 16, textAlign: 'center', color: 'var(--text-muted)' }}>
              {t('palette.empty')}
            </div>
          ) : (
            filtered.map((action, idx) => {
              const active = idx === selectedIndex;
              return (
                <button
                  key={action.id}
                  id={`${listId}-${idx}`}
                  tabIndex={-1}
                  ref={active ? activeItemRef : undefined}
                  type="button"
                  role="option"
                  aria-selected={active}
                  className={`cmdk-item ${active ? 'active' : ''}`}
                  onMouseMove={() => setSelected(action.id)}
                  onClick={() => execute(action)}
                >
                  <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8 }}>
                    <span className="pill" style={{ fontSize: 10 }}>
                      {action.group}
                    </span>
                    <span>{action.label}</span>
                  </span>
                  <span className="mono" style={{ fontSize: 11, color: 'var(--text-muted)' }}>
                    {action.shortcut ?? (active ? <CornerDownLeft size={12} aria-hidden="true" /> : '')}
                  </span>
                </button>
              );
            })
          )}
        </div>
      </div>
    </dialog>
  );
}
