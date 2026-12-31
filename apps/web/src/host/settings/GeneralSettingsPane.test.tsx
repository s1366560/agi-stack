import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';

import { localeRuntime } from '@/i18n/localeRuntime';
import { hostApiClient } from '@/services/hostApiClient';
import * as http from '@/services/httpBase';

import { GeneralSettingsPane } from './GeneralSettingsPane';

afterEach(() => {
  cleanup();
  vi.restoreAllMocks();
  localeRuntime.setLocale('en');
  localeRuntime.setTimezone('local');
  localeRuntime.resetExplicitSelection();
  localStorage.removeItem('agistack.locale');
  localStorage.removeItem('agistack.timezone');
});

function changePreferences(authMethod: string) {
  vi.spyOn(http, 'verifiedPrincipal').mockReturnValue({
    auth_method: authMethod,
    tenant_id: 'default',
    user_id: 'user',
    email: '',
    role: 'member',
    permissions: [],
  });
  const update = vi.spyOn(hostApiClient, 'updatePreferences').mockResolvedValue({
    preferred_locale: 'zh-CN',
    preferred_timezone: 'Asia/Shanghai',
    tenant_default_locale: null,
    tenant_default_timezone: null,
    effective_locale: 'zh-CN',
    effective_timezone: 'Asia/Shanghai',
  });
  render(<GeneralSettingsPane />);
  fireEvent.change(screen.getByTestId('settings-locale-select'), { target: { value: 'zh-CN' } });
  fireEvent.change(screen.getByTestId('settings-timezone-select'), { target: { value: 'Asia/Shanghai' } });
  return update;
}

it.each(['local_ipc', 'local_dev', 'system', 'none'])('persists language and timezone locally for %s', (authMethod) => {
  const update = changePreferences(authMethod);
  expect(localStorage.getItem('agistack.locale')).toBe('zh-CN');
  expect(localStorage.getItem('agistack.timezone')).toBe('Asia/Shanghai');
  expect(update).not.toHaveBeenCalled();
});

it('syncs language and timezone for an authenticated cloud user', () => {
  const update = changePreferences('jwt');
  expect(update.mock.calls).toEqual([
    [{ preferred_locale: 'zh-CN' }],
    [{ preferred_timezone: 'Asia/Shanghai' }],
  ]);
});
