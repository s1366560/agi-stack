import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, describe, expect, it, vi } from 'vitest';
import { CommandPalette, type CommandAction } from '@/components/CommandPalette';
import { localeRuntime } from '@/i18n/localeRuntime';

describe('CommandPalette', () => {
  afterEach(() => {
    cleanup();
    vi.restoreAllMocks();
    act(() => localeRuntime.setLocale('en'));
  });

  it('releases modal focus before running a command that opens another dialog', () => {
    const run = vi.fn(() => ({
      open: screen.getByTestId('command-palette').hasAttribute('open'),
      focused: document.activeElement === screen.getByText('Launcher'),
    }));
    render(<button type="button">Launcher</button>);
    screen.getByText('Launcher').focus();
    render(
      <CommandPalette
        open
        onClose={vi.fn()}
        actions={[{ id: 'settings', group: 'Host', label: 'Settings', run }]}
      />,
    );
    const input = screen.getByLabelText('Filter commands');
    input.focus();
    fireEvent.keyDown(input, { key: 'Enter' });
    expect(run).toHaveBeenCalledTimes(1);
    expect(run).toHaveReturnedWith({ open: false, focused: true });
  });

  it('uses native dialog semantics, scrolls active item into view, localizes copy, and executes on Enter', () => {
    const scrollSpy = vi.fn();
    Element.prototype.scrollIntoView = scrollSpy;
    const runFirst = vi.fn();
    const runSecond = vi.fn(
      () => document.activeElement === launcher && !screen.getByTestId('command-palette').hasAttribute('open'),
    );
    const onClose = vi.fn();
    const actions: CommandAction[] = [
      { id: 'a', group: 'Views', label: 'Agent Chat', run: runFirst },
      { id: 'b', group: 'Settings', label: 'Workspace Settings', run: runSecond },
    ];

    render(<button>Open commands</button>);
    const launcher = screen.getByRole('button', { name: 'Open commands' });
    launcher.focus();
    render(<CommandPalette open onClose={onClose} actions={actions} />);

    const dialog = screen.getByTestId('command-palette');
    expect(dialog.tagName).toBe('DIALOG');

    const input = screen.getByPlaceholderText(/Type a command/i);
    input.focus();
    fireEvent.keyDown(input, { key: 'ArrowDown' });
    expect(scrollSpy).toHaveBeenCalledWith({ block: 'nearest' });

    fireEvent.keyDown(input, { key: 'Enter' });
    expect(onClose).toHaveBeenCalledTimes(1);
    expect(runSecond).toHaveBeenCalledTimes(1);
    expect(runSecond).toHaveReturnedWith(true);
    expect(runFirst).not.toHaveBeenCalled();

    act(() => localeRuntime.setLocale('zh-CN'));
    fireEvent.change(input, { target: { value: 'does-not-exist-xyz' } });
    expect(screen.getByText('没有匹配的命令')).toBeInTheDocument();
  });

  it('keeps IME selection inside the filter and announces only the current option', () => {
    const run = vi.fn(),
      close = vi.fn();
    const actions = ['Agent Chat', 'Team'].map((label) => ({ id: label, group: 'Views', label, run }));
    const { rerender } = render(<CommandPalette open onClose={close} actions={actions} />);
    const input = screen.getByRole('combobox');
    expect(input).toHaveAttribute('aria-controls', screen.getByRole('listbox').id);
    const active = () => document.getElementById(input.getAttribute('aria-activedescendant')!);
    expect(active()).toHaveTextContent('Agent Chat');
    fireEvent.compositionStart(input);
    for (const key of ['ArrowDown', 'Enter', 'Escape']) fireEvent.keyDown(input, { key });
    fireEvent.compositionEnd(input);
    fireEvent.keyDown(input, { key: 'Enter', keyCode: 229 });
    fireEvent.keyDown(input, { key: 'Enter', isComposing: true });
    expect(active()).toHaveTextContent('Agent Chat');
    expect(run).not.toHaveBeenCalled();
    expect(close).not.toHaveBeenCalled();
    fireEvent.keyDown(input, { key: 'ArrowDown' });
    expect(active()).toHaveTextContent('Team');
    rerender(<CommandPalette open onClose={close} actions={[]} />);
    expect(input).not.toHaveAttribute('aria-activedescendant');
    fireEvent.keyDown(input, { key: 'Enter' });
    expect(run).not.toHaveBeenCalled();
    fireEvent.keyDown(input, { key: 'Escape' });
    expect(close).toHaveBeenCalledOnce();
  });

  it('keeps the selected action through a reorder and never substitutes another when removed', () => {
    const actions = ['A', 'B', 'C'].map((label) => ({ id: label, label, group: 'Sessions', run: vi.fn() }));
    const panel = (items: CommandAction[]) => <CommandPalette open onClose={vi.fn()} actions={items} />;
    const { rerender } = render(panel(actions));
    const input = screen.getByRole('combobox');
    fireEvent.keyDown(input, { key: 'ArrowDown' });
    rerender(panel(actions.slice(1)));
    expect(screen.getByRole('option', { selected: true })).toHaveTextContent('B');
    rerender(panel(actions.slice(2)));
    expect(screen.getByRole('status')).toHaveTextContent('Select another result');
    fireEvent.keyDown(input, { key: 'Enter' });
    expect(actions[2].run).not.toHaveBeenCalled();
    fireEvent.keyDown(input, { key: 'ArrowDown' });
    fireEvent.keyDown(input, { key: 'Enter' });
    expect(actions[2].run).toHaveBeenCalledOnce();
  });
});
