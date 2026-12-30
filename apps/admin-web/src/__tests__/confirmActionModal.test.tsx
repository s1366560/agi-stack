import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { adminApi } from '@/api/adminApi';
import { ConfirmActionModal } from '@/components/ConfirmActionModal';

describe('ConfirmActionModal double-confirmation flow', () => {
  beforeEach(() => {
    vi.restoreAllMocks();
  });

  afterEach(() => {
    cleanup();
  });

  it('fetches challenge, displays blast radius, guards phrase mismatch, and submits signed token', async () => {
    const issueSpy = vi.spyOn(adminApi, 'issueConfirmChallenge').mockResolvedValue({
      confirm_token: 'hmac.token.signed',
      required_phrase: 'CONFIRM tenant.suspend tenant-alpha',
      action: 'tenant.suspend',
      target_ref: 'tenant-alpha',
      impact_summary: 'Will suspend tenant-alpha and immediately block data-plane traffic',
      affected_tenants: ['tenant-alpha'],
      rollback_guidance: 'PATCH /admin/api/v1/tenants/tenant-alpha with status=active',
      expires_at_ms: Date.now() + 180_000,
    });
    const onExecute = vi.fn().mockResolvedValue(undefined);
    const onClose = vi.fn();

    render(
      <ConfirmActionModal
        spec={{
          title: 'Suspend tenant tenant-alpha',
          action: 'tenant.suspend',
          targetRef: 'tenant-alpha',
          payload: { status: 'suspended' },
          confirmButtonLabel: 'Suspend Tenant',
        }}
        onClose={onClose}
        onExecute={onExecute}
      />,
    );

    await waitFor(() => {
      expect(screen.getByText(/Will suspend tenant-alpha/)).toBeInTheDocument();
      expect(screen.getByText(/PATCH \/admin\/api\/v1\/tenants\/tenant-alpha/)).toBeInTheDocument();
    });

    expect(issueSpy).toHaveBeenCalledWith({
      action: 'tenant.suspend',
      target_ref: 'tenant-alpha',
      payload: { status: 'suspended' },
    });

    const submitBtn = screen.getByRole('button', { name: 'Suspend Tenant' });
    expect(submitBtn).toBeDisabled();

    const phraseInput = screen.getByLabelText('Type confirmation phrase to authorize');
    fireEvent.change(phraseInput, { target: { value: 'WRONG PHRASE' } });
    expect(submitBtn).toBeDisabled();

    fireEvent.change(phraseInput, { target: { value: 'CONFIRM tenant.suspend tenant-alpha' } });
    expect(submitBtn).toBeEnabled();

    fireEvent.click(submitBtn);
    await waitFor(() => {
      expect(onExecute).toHaveBeenCalledTimes(1);
    });

    const submission = onExecute.mock.calls[0][0];
    expect(submission.confirm_token).toBe('hmac.token.signed');
    expect(submission.confirm_phrase).toBe('CONFIRM tenant.suspend tenant-alpha');
    expect(submission.idempotency_key).toMatch(/^tenant-suspend-/);
    expect(onClose).toHaveBeenCalledTimes(1);
  });
});
