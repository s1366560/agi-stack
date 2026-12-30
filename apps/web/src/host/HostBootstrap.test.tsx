import { cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';

import { HostAppShell } from '@/host/HostAppShell';
import { localeRuntime } from '@/i18n/localeRuntime';
import { hostApiClient } from '@/services/hostApiClient';
import { getHostAuthToken, HttpError, setHostAuthToken } from '@/services/httpBase';
import { SlotRegistry, SlotRegistryProvider } from '@/slots/SlotRegistry';

const identity = {
  user_id: 'test-user', role: 'member', email: 'demo@example.invalid', tenant_id: 'demo',
};
const assembly = { views: [], slots: [], commands: [], active_plugins: [], settings_sections: [] };
const user = { ...identity, permissions: [], auth_method: 'jwt' };
const unauthorized = new HttpError(401, 'private server response');

function mountShell() {
  return render(<SlotRegistryProvider registry={new SlotRegistry()}><HostAppShell /></SlotRegistryProvider>);
}

describe('Cloud login on startup', () => {
  beforeEach(() => {
    vi.spyOn(hostApiClient, 'getHealth').mockResolvedValue({
      status: 'ok', profile: 'cloud', version: '0.2.0', active_capabilities: [], active_plugins: [],
    });
    vi.spyOn(hostApiClient, 'getPrincipal').mockRejectedValueOnce(unauthorized).mockResolvedValue(user);
    vi.spyOn(hostApiClient, 'getUiAssembly').mockRejectedValueOnce(unauthorized).mockResolvedValue(assembly);
  });
  afterEach(() => {
    cleanup();
    setHostAuthToken(null);
    vi.restoreAllMocks();
    vi.unstubAllGlobals();
    localeRuntime.setLocale('en');
  });

  it('mounts the authenticated shell after a successful login and only uses an in-memory token', async () => {
    const fakeToken = crypto.randomUUID();
    const fakePassword = crypto.randomUUID();
    const write = vi.spyOn(Storage.prototype, 'setItem');
    const login = vi.spyOn(hostApiClient, 'login').mockResolvedValue({ ...identity, token: fakeToken });
    mountShell();
    await screen.findByRole('button', { name: 'Sign in' });
    expect(screen.queryByTestId('host-app-shell')).toBeNull();
    fireEvent.change(screen.getByTestId('host-login-email'), { target: { value: identity.email } });
    fireEvent.change(screen.getByTestId('host-login-password'), { target: { value: fakePassword } });
    expect(screen.queryByTestId('host-login-tenant')).toBeNull();
    fireEvent.click(screen.getByRole('button',{name:'Use organization ID'}));
    fireEvent.change(screen.getByTestId('host-login-tenant'), { target: { value: ' demo ' } });
    fireEvent.click(screen.getByRole('button',{name:'简体中文'}));
    expect(screen.getByTestId('host-login-tenant')).toHaveValue(' demo ');
    fireEvent.click(screen.getByTestId('host-login-submit'));
    expect(await screen.findByTestId('host-app-shell')).toBeVisible();
    expect(login).toHaveBeenCalledExactlyOnceWith({
      email: identity.email, password: fakePassword, tenant_id: 'demo',
    });
    expect(hostApiClient.getUiAssembly).toHaveBeenCalledTimes(2);
    expect(hostApiClient.getPrincipal).toHaveBeenCalledTimes(2);
    expect(getHostAuthToken()).toBe(fakeToken);
    expect(write.mock.calls.some(([, value]) => value.includes(fakeToken) || value.includes(fakePassword))).toBe(false);
  });

  it.each([new TypeError('connection'), new HttpError(503,'private data')])('retains the form for an explicit retry after %s', async error => {
    const login=vi.spyOn(hostApiClient,'login').mockRejectedValueOnce(error)
      .mockResolvedValue({...identity,token:crypto.randomUUID()});
    mountShell();
    const form=await screen.findByTestId('host-login');
    const password=crypto.randomUUID();
    fireEvent.change(screen.getByTestId('host-login-email'),{target:{value:identity.email}});
    fireEvent.change(screen.getByTestId('host-login-password'),{target:{value:password}});
    fireEvent.click(screen.getByRole('button',{name:'Use organization ID'}));
    fireEvent.change(screen.getByTestId('host-login-tenant'),{target:{value:'demo'}});
    fireEvent.submit(form);
    fireEvent.submit(form);
    const status=await screen.findByRole('alert');
    expect(status).toHaveTextContent(error instanceof HttpError ? /service/i : /network/i);
    expect(status).not.toHaveTextContent(/password|private data/i);
    expect(screen.getByTestId('host-login-password')).toHaveValue(password);
    expect(screen.getByTestId('host-login-tenant')).toHaveValue('demo');
    fireEvent(window,new Event('online'));
    if (!(error instanceof HttpError)) expect(status).toHaveTextContent(/back online/i);
    expect(login).toHaveBeenCalledTimes(1);
    fireEvent.click(screen.getByRole('button',{name:'Retry'}));
    expect(await screen.findByTestId('host-app-shell')).toBeVisible();
    expect(login).toHaveBeenCalledTimes(2);
  });

  it('remembers a manually entered ID on collapse but never uses a hidden ID', async()=>{
    const login=vi.spyOn(hostApiClient,'login').mockRejectedValueOnce(unauthorized);
    mountShell();
    const toggle=await screen.findByRole('button',{name:'Use organization ID'});
    fireEvent.click(toggle);
    fireEvent.change(screen.getByTestId('host-login-tenant'),{target:{value:'typed-id'}});
    fireEvent.click(toggle);
    fireEvent.click(screen.getByRole('button',{name:'简体中文'}));
    fireEvent.submit(screen.getByTestId('host-login'));
    await screen.findByRole('alert');
    expect(login.mock.calls[0][0].tenant_id).toBeNull();
    fireEvent.click(screen.getByRole('button',{name:'使用组织编号'}));
    expect(screen.getByTestId('host-login-tenant')).toHaveValue('typed-id');
  });

  it('waits for an explicit organization and reauthenticates with that ID',async()=>{
    const password=crypto.randomUUID();
    const conflict=new HttpError(409, JSON.stringify({organizations:[{id:'one',name:'One Inc'},{id:'demo',name:'Two Labs'}]}));
    const login=vi.spyOn(hostApiClient,'login').mockRejectedValueOnce(conflict)
      .mockRejectedValueOnce(new HttpError(503,'temporary'))
      .mockResolvedValue({...identity,token:crypto.randomUUID()});
    mountShell();
    fireEvent.change(await screen.findByTestId('host-login-email'),{target:{value:identity.email}});
    fireEvent.change(screen.getByTestId('host-login-password'),{target:{value:password}});
    fireEvent.submit(screen.getByTestId('host-login'));
    const choose=await screen.findByRole('combobox');
    await waitFor(() => expect(choose).toHaveFocus());
    expect(choose).toHaveValue('');
    expect(getHostAuthToken()).toBeNull();
    expect(screen.getByTestId('host-login-submit')).toBeDisabled();
    fireEvent.submit(screen.getByTestId('host-login'));
    expect(login).toHaveBeenCalledTimes(1);
    fireEvent.change(choose,{target:{value:'demo'}});
    fireEvent.click(screen.getByRole('button',{name:'简体中文'}));
    expect(choose).toHaveValue('demo');
    fireEvent.submit(screen.getByTestId('host-login'));
    await screen.findByRole('alert');
    expect(choose).toHaveValue('demo');
    expect(getHostAuthToken()).toBeNull();
    fireEvent.click(screen.getByRole('button',{name:'重试'}));
    expect(await screen.findByTestId('host-app-shell')).toBeVisible();
    expect(login).toHaveBeenLastCalledWith({email:identity.email,password,tenant_id:'demo'});
  });

  it('drops verified options and the password on account change',async()=>{
    const choices = {organizations:[{id:'one',name:'Shared'},{id:'two',name:'Shared'}]};
    vi.spyOn(hostApiClient,'login').mockRejectedValue(new HttpError(409,JSON.stringify(choices)));
    mountShell();
    fireEvent.change(await screen.findByTestId('host-login-password'),{target:{value:crypto.randomUUID()}});
    fireEvent.submit(screen.getByTestId('host-login'));
    expect(await screen.findByRole('option',{name:'Shared (two)'})).toBeInTheDocument();
    const input = screen.getByTestId<HTMLInputElement>('host-login-email');
    const focused = vi.fn();
    input.addEventListener('focus', () => focused(input.readOnly));
    fireEvent.click(screen.getByRole('button',{name:'Use another account'}));
    expect(screen.queryByRole('combobox')).toBeNull();
    expect(screen.getByTestId('host-login-password')).toHaveValue('');
    expect(focused).toHaveBeenCalledWith(false);
    expect(input).toHaveFocus();
    expect(getHostAuthToken()).toBeNull();
  });

  it('supports Chinese, omits a blank tenant and never displays the failed response', async () => {
    localeRuntime.setLocale('zh-CN');
    const login = vi.spyOn(hostApiClient, 'login').mockRejectedValue(unauthorized);
    mountShell();
    await screen.findByRole('button', { name: '登录' });
    fireEvent.change(screen.getByTestId('host-login-email'), { target: { value: identity.email } });
    const password = screen.getByTestId('host-login-password');
    fireEvent.change(password, { target: { value: crypto.randomUUID() } });
    fireEvent.click(screen.getByTestId('host-login-submit'));
    expect(await screen.findByRole('alert')).not.toHaveTextContent('private server response');
    expect(login.mock.calls[0][0].tenant_id).toBeNull();
    expect(password).toHaveValue('');
    expect(getHostAuthToken()).toBeNull();
    expect(screen.queryByTestId('host-app-shell')).toBeNull();
  });

  it('rolls back the token if the authenticated assembly still fails', async () => {
    vi.mocked(hostApiClient.getUiAssembly).mockRejectedValue(unauthorized);
    vi.spyOn(hostApiClient, 'login').mockResolvedValue({ ...identity, token: crypto.randomUUID() });
    mountShell();
    fireEvent.submit(await screen.findByTestId('host-login'));
    await screen.findByRole('alert');
    expect(getHostAuthToken()).toBeNull();
    expect(screen.queryByTestId('host-app-shell')).toBeNull();
  });

  it('keeps the token and waits for identity when the assembly recovers first', async () => {
    vi.mocked(hostApiClient.getPrincipal).mockRejectedValueOnce(new TypeError('offline'));
    const token = crypto.randomUUID();
    vi.spyOn(hostApiClient, 'login').mockResolvedValue({ ...identity, token });
    mountShell();
    fireEvent.submit(await screen.findByTestId('host-login'));
    const retry = await screen.findByRole('button', {name: 'Retry'});
    expect(screen.queryByTestId('host-app-shell')).toBeNull();
    expect(screen.queryByTestId('host-login')).toBeNull();
    expect(screen.getByText('Identity')).toBeVisible();
    expect(getHostAuthToken()).toBe(token);
    fireEvent.click(retry);
    expect(await screen.findByTestId('host-app-shell')).toBeVisible();
    expect(hostApiClient.login).toHaveBeenCalledTimes(1);
  });

  it('never offers bearer login as a fallback for missing Desktop IPC authorization', async () => {
    vi.stubGlobal('agistackDesktop', {});
    const login = vi.spyOn(hostApiClient, 'login');
    mountShell();
    const retry = await screen.findByRole('button', {name:'Retry'});
    expect(screen.queryByTestId('host-login')).toBeNull();
    fireEvent.click(retry);
    await waitFor(() => expect(screen.getByTestId('host-app-shell')).toBeVisible());
    expect(login).not.toHaveBeenCalled();
  });
});
