import { useId, useRef, type KeyboardEvent, type ReactNode } from 'react';

export interface SwitchProps {
  checked: boolean;
  onCheckedChange: (checked: boolean) => void;
  label?: ReactNode;
  description?: ReactNode;
  ariaLabel?: string;
  disabled?: boolean;
  id?: string;
  className?: string;
  testId?: string;
}

/** Accessible toggle switch matching the Host theme design tokens. */
export function Switch({
  checked,
  onCheckedChange,
  label,
  description,
  ariaLabel,
  disabled = false,
  id,
  className,
  testId,
}: SwitchProps) {
  const generatedId = useId();
  const inputId = id ?? generatedId;

  const control = (
    <span className="toggle-switch">
      <input
        id={inputId}
        type="checkbox"
        role="switch"
        checked={checked}
        disabled={disabled}
        aria-label={label ? undefined : ariaLabel}
        data-testid={testId}
        onChange={(event) => onCheckedChange(event.target.checked)}
      />
      <span className="toggle-track" aria-hidden="true">
        <span className="toggle-thumb" />
      </span>
    </span>
  );

  if (!label && !description) {
    return <span className={['ui-switch-inline', className].filter(Boolean).join(' ')}>{control}</span>;
  }

  return (
    <label
      htmlFor={inputId}
      className={['ui-switch', disabled ? 'disabled' : '', className].filter(Boolean).join(' ')}
    >
      <span className="ui-switch-copy">
        {label ? <span className="ui-switch-label">{label}</span> : null}
        {description ? <span className="ui-switch-description">{description}</span> : null}
      </span>
      {control}
    </label>
  );
}

export interface SegmentedItem<T extends string = string> {
  value: T;
  label: ReactNode;
  disabled?: boolean;
}

export interface SegmentedProps<T extends string = string> {
  items: readonly SegmentedItem<T>[];
  value: T;
  onChange: (value: T) => void;
  ariaLabel?: string;
  className?: string;
}

/** Accessible segmented radio control with arrow-key focus management. */
export function Segmented<T extends string = string>({
  items,
  value,
  onChange,
  ariaLabel,
  className,
}: SegmentedProps<T>) {
  const refs = useRef<Map<T, HTMLButtonElement | null>>(new Map());

  const selectAndFocus = (next: T) => {
    onChange(next);
    refs.current.get(next)?.focus();
  };

  const handleKeyDown = (event: KeyboardEvent<HTMLDivElement>) => {
    const enabled = items.filter((item) => !item.disabled);
    if (enabled.length === 0) return;
    const currentIdx = enabled.findIndex((item) => item.value === value);
    const safeIdx = currentIdx >= 0 ? currentIdx : 0;
    if (event.key === 'ArrowRight' || event.key === 'ArrowDown') {
      event.preventDefault();
      selectAndFocus(enabled[(safeIdx + 1) % enabled.length].value);
    } else if (event.key === 'ArrowLeft' || event.key === 'ArrowUp') {
      event.preventDefault();
      selectAndFocus(enabled[(safeIdx - 1 + enabled.length) % enabled.length].value);
    } else if (event.key === 'Home') {
      event.preventDefault();
      selectAndFocus(enabled[0].value);
    } else if (event.key === 'End') {
      event.preventDefault();
      selectAndFocus(enabled[enabled.length - 1].value);
    }
  };

  return (
    <div
      className={['ui-segmented', className].filter(Boolean).join(' ')}
      role="radiogroup"
      aria-label={ariaLabel}
      onKeyDown={handleKeyDown}
    >
      {items.map((item) => {
        const active = item.value === value;
        return (
          <button
            key={item.value}
            ref={(el) => {
              if (el) refs.current.set(item.value, el);
              else refs.current.delete(item.value);
            }}
            type="button"
            role="radio"
            aria-checked={active}
            tabIndex={active ? 0 : -1}
            disabled={item.disabled}
            className={['ui-segmented-item', active ? 'active' : ''].filter(Boolean).join(' ')}
            onClick={() => onChange(item.value)}
          >
            {item.label}
          </button>
        );
      })}
    </div>
  );
}
