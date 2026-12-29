// Focusing the iframe element after a native dialog closes can leave
// document.activeElement pinned to it in Chromium, even when another guest
// receives the next click. Restore the browsing context instead.
export function focusSurface(node: HTMLElement | null) {
  if (!node?.isConnected) return;
  if (node instanceof HTMLIFrameElement) {
    node.blur();
    node.contentWindow?.focus();
  } else {
    node.focus({ preventScroll: true });
  }
}

// The shell can restore an iframe, but only the originating document can
// restore its trigger. A click outside the menu must keep the new focus.
export async function openSessionMenu(
  request:import('./channel').GuestEnvironment['request'], id:string, button:HTMLButtonElement,
) {
  const doc = button.ownerDocument;
  const origin = doc.activeElement;
  const {right, bottom} = button.getBoundingClientRect();
  const restore = await request<boolean>('menu', id, right, bottom).catch(() => false);
  if (restore) restoreGuestFocus(button, origin);
}

export function restoreGuestFocus(button: HTMLElement, origin: Element | null = button) {
  if (!button.isConnected) return;
  const doc = button.ownerDocument;
  const frame = doc.defaultView;
  if (!frame) return;
  if (doc.hasFocus()) {
    if (doc.activeElement === doc.body || doc.activeElement === origin) focusSurface(button);
    return;
  }

  // The reply on the message port can arrive before Chromium focuses the
  // sidebar process. Only honor this handoff while the user is still waiting.
  const controller = new AbortController();
  const {signal} = controller;
  const cancel = () => controller.abort();
  const timer = frame.setTimeout(cancel, 150);
  signal.addEventListener('abort', () => frame.clearTimeout(timer), {once:true});
  for (const event of ['pointerdown', 'keydown', 'focusin']) {
    doc.addEventListener(event, cancel, {capture:true, signal});
  }
  frame.addEventListener('focus', () => {
    cancel();
    if (doc.hasFocus() && doc.activeElement === doc.body) focusSurface(button);
  }, {signal});
}
