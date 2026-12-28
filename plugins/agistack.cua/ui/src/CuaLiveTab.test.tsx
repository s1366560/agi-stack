import { fireEvent, render, screen } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { AutomationRequest } from '@agistack/plugin-contracts/generated/AutomationRequest';
import { CuaLiveTab } from './CuaLiveTab';

describe('CuaLiveTab', () => {
  it('pauses the device without a selected session and resumes only from the confirmed receipt', async () => {
    const target_id = 'device-1';
    const commands: AutomationRequest[] = [];
    const fetch = vi.fn(async (path: string, init?: RequestInit) => {
      if (path === '/status') return { connected: true, provider_name: 'cua-macos' };
      if (path !== '/automation') throw new Error('Unexpected ' + path);
      if (init?.method === 'POST') commands.push(JSON.parse(String(init.body)));
      const last = commands.at(-1);
      return {
        target_id, revision: commands.length + 1, manual: true, can_control: true, blocked_by_other: false,
        operation_id: last?.operation_id ?? null, status: last?.pause ? 'paused' : 'running',
      };
    });
    const snapshot = { locale: 'en', sessionId: null };
    const sdk = {
      pluginId: 'agistack.cua',
      routes: { fetch },
      scope: { getSnapshot: () => snapshot, subscribe: () => () => {} },
    } as unknown as PluginUiSdk;

    render(<CuaLiveTab sdk={sdk} />);
    expect(await screen.findByText('cua-macos')).toBeTruthy();
    const button = await screen.findByRole('button', { name: 'Take over now' });
    fireEvent.click(button);
    fireEvent.click(button);
    expect(await screen.findByText(/Automation paused/)).toBeTruthy();
    expect(commands).toEqual([{ target_id, pause: true, expected_revision: 1, operation_id: expect.any(String) }]);
    fireEvent.click(screen.getByRole('button', { name: 'Resume automation' }));
    expect(await screen.findByText(/Automation enabled/)).toBeTruthy();
    expect(commands[1]).toEqual({ target_id, pause: false, expected_revision: 2, operation_id: expect.any(String) });
    expect(commands[1].operation_id).not.toBe(commands[0].operation_id);
  });
});
