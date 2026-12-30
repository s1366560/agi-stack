import { fireEvent, screen } from '@testing-library/react';
import { describe, expect, it, vi } from 'vitest';
import { BotHeaderAction } from '@agistack/bot-ui/header';
import { render, testSdk } from '@/integration/render';

describe('Bot workspace entry', () => {
  it('does not read counters or expose a cached indicator without the use grant', () => {
    const sdk = testSdk('bot');
    const fetch = vi.spyOn(sdk.routes, 'fetch');
    const open = vi.fn();
    const view = render(<BotHeaderAction sdk={sdk} open={open} />);
    expect(screen.queryByTestId('open-bot-workspace')).toBeNull();
    view.rerender(<BotHeaderAction sdk={sdk} open={open} indicator={{ unread: 3, pending: 4 }} />);
    expect(screen.queryByTestId('open-bot-workspace')).toBeNull();
    expect(fetch).not.toHaveBeenCalled();
    expect(open).not.toHaveBeenCalled();
  });

  it('opens scoped status and exposes unread and approval counts until access is revoked', async () => {
    const sdk = testSdk('bot');
    const principal = vi.spyOn(sdk.auth, 'getPrincipal').mockReturnValue({
      tenant_id: 't', user_id: 'u', auth_method: 'jwt', email: '', role: 'member', permissions: ['agistack.bot:use'],
    });
    vi.spyOn(sdk.routes, 'fetch').mockImplementation(async path => {
      if (path === '/status') return { revision: 12, pending_approvals: 3, unread: 1 };
      if (path === '/snapshot') return { revision: 12, bots: [], rooms: [], tasks: [], messages: [] };
      throw new Error('Unexpected path ' + path);
    });
    const open = vi.fn();
    const view = render(<BotHeaderAction sdk={sdk} open={open} />);
    fireEvent.click(await screen.findByLabelText(/1 unread · 3 pending approvals/));
    expect(open).toHaveBeenCalledOnce();
    principal.mockReturnValue(null);
    view.rerender(<BotHeaderAction sdk={sdk} open={open} />);
    expect(screen.queryByTestId('open-bot-workspace')).toBeNull();
  });
});
