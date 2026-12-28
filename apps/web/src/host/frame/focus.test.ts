import { expect, it, vi } from 'vitest';
import { focusSurface, openSessionMenu } from './focus';

it('restores the guest browsing context, never a stale iframe element', () => {
  const frame = document.createElement('iframe');
  document.body.append(frame);
  const outer = vi.spyOn(frame, 'focus');
  const inner = vi.spyOn(frame.contentWindow!, 'focus').mockImplementation(() => {});
  try {
    focusSurface(frame);
    expect(inner).toHaveBeenCalledOnce();
    expect(outer).not.toHaveBeenCalled();
  } finally {
    frame.remove();
  }
  focusSurface(frame);
  expect(inner).toHaveBeenCalledOnce();
});

it('returns focus to a host control when it opened the dialog', () => {
  const button = document.createElement('button');
  document.body.append(button);
  try {
    focusSurface(button);
    expect(document.activeElement).toBe(button);
  } finally {
    button.remove();
  }
});

it('returns from a menu to its originating control only when the shell restores that document', async () => {
  const button = document.createElement('button');
  const outside = document.createElement('input');
  document.body.append(button,outside);
  try {
    const request = vi.fn().mockResolvedValueOnce(false).mockResolvedValueOnce(true).mockRejectedValueOnce(Error());
    outside.focus();
    await openSessionMenu(request,'one',button);
    expect(document.activeElement).toBe(outside);
    await openSessionMenu(request,'one',button);
    expect(document.activeElement).toBe(button);
    outside.focus();
    await openSessionMenu(request,'one',button);
    expect(document.activeElement).toBe(outside);
  } finally {
    button.remove();
    outside.remove();
  }
});

it('restores the button when the iframe focus event follows the menu response', async () => {
  const button = document.createElement('button');
  document.body.append(button);
  const focused = vi.spyOn(document, 'hasFocus').mockReturnValue(false);
  try {
    await openSessionMenu(vi.fn().mockResolvedValue(true), 'one', button);
    expect(document.activeElement).not.toBe(button);
    focused.mockReturnValue(true);
    window.dispatchEvent(new Event('focus'));
    expect(document.activeElement).toBe(button);
  } finally {
    focused.mockRestore();
    button.remove();
  }
});

it.each(['pointerdown', 'keydown', 'timeout'])('abandons late focus restoration after %s', async action => {
  vi.useFakeTimers();
  const button = document.createElement('button');
  document.body.append(button);
  const focused = vi.spyOn(document, 'hasFocus').mockReturnValue(false);
  try {
    await openSessionMenu(vi.fn().mockResolvedValue(true), 'one', button);
    if (action==='timeout') vi.advanceTimersByTime(250);
    else document.dispatchEvent(new Event(action, {bubbles:true}));
    focused.mockReturnValue(true);
    window.dispatchEvent(new Event('focus'));
    expect(document.activeElement).not.toBe(button);
  } finally {
    focused.mockRestore();
    button.remove();
    vi.useRealTimers();
  }
});

it('does not override a new selection before the close response arrives', async () => {
  const button = document.createElement('button');
  const search = document.createElement('input');
  document.body.append(button, search);
  try {
    button.focus();
    const reply = openSessionMenu(vi.fn().mockResolvedValue(true), 'one', button);
    search.focus();
    await reply;
    expect(document.activeElement).toBe(search);
  } finally {
    button.remove();
    search.remove();
  }
});
