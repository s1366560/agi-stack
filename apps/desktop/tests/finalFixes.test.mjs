import assert from 'node:assert/strict';
import test from 'node:test';

import * as isolatedBrowser from '../dist/isolatedBrowser.js';

const leaseA = {
  plugin_id: 'agistack.opensky',
  generation: 7,
  lease_id: 'lease-final-fix-a',
};

test('IsolatedBrowserController rejects concurrent duplicate preview calls fail-closed', async () => {
  let releaseFirstShot = null;
  let shotPaused = null;
  const firstShotStarted = new Promise((resolve) => {
    shotPaused = resolve;
  });

  let attached = false;
  let detachCalls = 0;
  let currentUrl = 'https://example.org/pay';
  let destroyed = false;

  const dbg = {
    attach: () => {
      attached = true;
    },
    detach: () => {
      if (attached) detachCalls += 1;
      attached = false;
    },
    isAttached: () => attached,
    sendCommand: async (method, params = {}) => {
      if (method === 'Page.getFrameTree') {
        return { frameTree: { frame: { id: 'f-1', url: currentUrl } } };
      }
      if (method === 'Page.createIsolatedWorld') {
        return { executionContextId: 7 };
      }
      if (method === 'Runtime.callFunctionOn') {
        if (!params.objectId) return { result: { objectId: 'obj-1' } };
        const src = String(params.functionDeclaration ?? '');
        if (src.includes('this.ready')) {
          return {
            result: {
              value: {
                role: 'textbox',
                x: 10,
                y: 20,
                width: 200,
                height: 32,
                viewportWidth: 1280,
                viewportHeight: 720,
                domStateHash: 'dom-concurrent',
              },
            },
          };
        }
        return { result: { value: true } };
      }
      if (method === 'Page.captureScreenshot') {
        shotPaused();
        await new Promise((resolve) => {
          releaseFirstShot = resolve;
        });
        return { data: Buffer.from('preview-png-bytes').toString('base64') };
      }
      return {};
    },
  };

  const createSession = () => ({
    setPermissionCheckHandler() {},
    setPermissionRequestHandler() {},
    setDevicePermissionHandler() {},
    setDisplayMediaRequestHandler() {},
    on() {},
    webRequest: {
      onBeforeRequest() {},
      onHeadersReceived() {},
    },
    closeAllConnections: async () => {},
    clearCache: async () => {},
    clearStorageData: async () => {},
    clearData: async () => {},
  });

  const createWindow = () => ({
    removeMenu() {},
    loadURL: async (url) => {
      currentUrl = url;
    },
    show() {},
    isVisible: () => !destroyed,
    isMinimized: () => false,
    isDestroyed: () => destroyed,
    destroy: () => {
      destroyed = true;
    },
    on() {},
    once() {},
    webContents: {
      debugger: dbg,
      getURL: () => currentUrl,
      isDestroyed: () => destroyed,
      isLoadingMainFrame: () => false,
      setWindowOpenHandler() {},
      setWebRTCIPHandlingPolicy() {},
      on() {},
    },
  });

  const ctrl = new isolatedBrowser.IsolatedBrowserController({
    createSession,
    createWindow,
  });

  const opened = await ctrl.open({ url: currentUrl }, leaseA);
  const located = await ctrl.locate(
    {
      session_id: opened.session_id,
      query: 'Recipient',
      selector: JSON.stringify({ action: 'type' }),
    },
    leaseA,
  );

  // Start first preview and pause inside Page.captureScreenshot.
  const firstPreview = ctrl.preview(
    {
      session_id: opened.session_id,
      control_id: located.control_id,
      action: 'type',
      value: { text: 'alice@example.com' },
    },
    leaseA,
  );
  await firstShotStarted;

  // Fire a concurrent second preview for the same control_id BEFORE first finishes.
  await assert.rejects(
    () =>
      ctrl.preview(
        {
          session_id: opened.session_id,
          control_id: located.control_id,
          action: 'type',
          value: { text: 'attacker@evil.example' },
        },
        leaseA,
      ),
    /already previewed/i,
  );

  // Release first screenshot; since second invalidated controls, first must also reject fail-closed.
  releaseFirstShot();
  await assert.rejects(() => firstPreview, /invalidated|not attached|not found/i);
  assert.equal(dbg.isAttached(), false);
  assert.ok(detachCalls >= 1);
  await ctrl.destroy();
});
