import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { HostSecurityAdminPanel } from './HostSecurityAdminPanel';
import { hostApiClient } from '@/services/hostApiClient';
import type { MembershipDto } from '@/generated/MembershipDto';

const principal = {
  user_id: 'admin', tenant_id: 'first', role: 'admin', permissions: [], email: 'example@test.local', auth_method: 'jwt',
};

describe('Host administration scope', () => {
  beforeEach(() => {
    vi.spyOn(hostApiClient, 'listUsers').mockResolvedValue([]);
    vi.spyOn(hostApiClient, 'listPermissionCatalog').mockResolvedValue([]);
  });
  afterEach(() => { vi.restoreAllMocks(); });

  it('dismisses a pending key revocation when the authorization scope changes', async () => {
    vi.spyOn(hostApiClient, 'listTenants').mockResolvedValue([]);
    vi.spyOn(hostApiClient, 'listTenantMembers').mockResolvedValue([]);
    let finish!: () => void;
    const keys = [{id:'id', tenant_id:'first',user_id:'admin',role:'admin',label:'old',
      key_prefix:'first',created_at_ms:0}];
    vi.spyOn(hostApiClient,'listApiKeys').mockResolvedValueOnce(keys)
      .mockImplementationOnce(() => new Promise(resolve => { finish=()=>resolve([]); }));
    const revoke = vi.spyOn(hostApiClient, 'revokeApiKey');
    const access = {can_admin_tenants:true};
    const view = render(<HostSecurityAdminPanel principal={{...principal,project_id:'one'}} access={access}/>);
    fireEvent.click(await screen.findByText(/API Keys.*1/));
    fireEvent.click(screen.getByText('Revoke'));
    expect(screen.getByRole('dialog')).toBeVisible();
    view.rerender(<HostSecurityAdminPanel principal={{...principal,project_id:'two'}} access={access}/>);
    expect(screen.queryByRole('dialog')).toBeNull();
    await act(async () => finish());
    expect(revoke).not.toHaveBeenCalled();
  });

  it('does not create a user twice or clear the next account after a delayed reply', async () => {
    let finish!: () => void;
    const create=vi.spyOn(hostApiClient,'createUser').mockImplementation(()=>new Promise(resolve=>{
      finish=()=>resolve({id:'id',display_name:'One',email:'first@example.test',created_at_ms:0});
    }));
    render(<HostSecurityAdminPanel principal={principal} access={{can_manage_users:true}}/>);
    const email=screen.getByLabelText('User email');
    const password=screen.getByLabelText('User password');
    fireEvent.change(email,{target:{value:'first@example.test'}});
    fireEvent.change(password,{target:{value:'synthetic-a'}});
    const submit=screen.getByText('Create User');
    fireEvent.click(submit);
    fireEvent.click(submit);
    fireEvent.change(email,{target:{value:'second@example.test'}});
    fireEvent.change(password,{target:{value:'synthetic-b'}});
    await act(async()=>finish());
    expect(create).toHaveBeenCalledOnce();
    expect(email).toHaveValue('second@example.test');
    expect(password).toHaveValue('synthetic-b');
  });

  it('creates users in the authenticated tenant without tenant administration', async () => {
    const tenants = vi.spyOn(hostApiClient, 'listTenants');
    const create = vi.spyOn(hostApiClient, 'createUser').mockResolvedValue({
      id: 'member', display_name: '', email: 'member@test.local', created_at_ms: 0,
    });
    render(<HostSecurityAdminPanel principal={principal} access={{ can_manage_users: true }} />);
    fireEvent.change(screen.getByLabelText('User email'), { target: { value: 'member@test.local' } });
    fireEvent.change(screen.getByLabelText('User password'), { target: { value: 'fixture' } });
    fireEvent.click(screen.getByText('Create User'));
    await waitFor(() => expect(create).toHaveBeenCalledWith(expect.objectContaining({ tenant_id: 'first' })));
    expect(tenants).not.toHaveBeenCalled();
  });

  it('only offers eligible members, confirms the exact tenant and email, and checks a lost receipt', async () => {
    const member = (id: string) => ({
      tenant_id: 'first', user_id: id, email: id + '@local.test', role: 'viewer', created_at_ms: 0,
    });
    vi.mocked(hostApiClient.listUsers).mockResolvedValue(['a', 'b', 'outsider'].map(id => ({
      id, email: id + '@local.test', display_name: 'Casey', created_at_ms: 0,
    })));
    vi.spyOn(hostApiClient, 'listTenants').mockResolvedValue([{ id: 'first', name: 'Alpha', created_at_ms: 0 }]);
    vi.spyOn(hostApiClient, 'listApiKeys').mockResolvedValue([]);
    const read = vi.spyOn(hostApiClient, 'listTenantMembers').mockResolvedValue([member('a'), member('b')]);
    const write = vi.spyOn(hostApiClient, 'assignTenantMembership').mockRejectedValue(new Error('lost'));
    render(<HostSecurityAdminPanel principal={principal} access={{ can_admin_tenants:true, can_manage_users:true }} />);
    await screen.findByText(/b@local.test/);
    const input = screen.getByRole('searchbox');
    fireEvent.change(input, { target: { value:'casey' } });
    expect(screen.queryByRole('button', {name:/outsider/})).toBeNull();
    expect(screen.getByRole('button', {name:/Casey.*a@/})).toBeVisible();
    fireEvent.click(screen.getByRole('button', {name:/Casey.*b@/}));
    fireEvent.click(screen.getByRole('button',{name:/assign role/i}));
    expect(screen.getByRole('dialog')).toHaveTextContent(/Alpha.*first.*Casey.*b@local.test.*member/i);
    expect(write).not.toHaveBeenCalled();
    read.mockResolvedValue([member('a'), {...member('b'),role:'member'}]);
    fireEvent.click(screen.getByRole('button',{name:'Confirm role'}));
    await screen.findByText(/Role saved/);
    expect(write).toHaveBeenCalledOnce();
    expect(write).toHaveBeenCalledWith('first',{user_id:'b',role:'member'});
  });

  it('drops pending role assignments and ignores a late membership response after switching tenants', async () => {
    vi.spyOn(hostApiClient, 'listTenants').mockResolvedValue(
      ['first', 'second'].map(id => ({ id, name: id, created_at_ms: 0 })));
    vi.spyOn(hostApiClient, 'listApiKeys').mockResolvedValue([]);
    let finish!: (members: MembershipDto[]) => void;
    const member = (id: string) => ({
      tenant_id: id, user_id: id, email: id + '@test.local', role: 'member', created_at_ms: 0,
    });
    const read = vi.spyOn(hostApiClient, 'listTenantMembers').mockImplementation(id =>
      id === 'first' ? new Promise(r => { finish = r; }) : Promise.resolve([member(id)]));
    render(<HostSecurityAdminPanel principal={principal} access={{ can_admin_tenants: true }} />);
    await waitFor(() => expect(read).toHaveBeenCalledWith('first'));
    expect(hostApiClient.listUsers).not.toHaveBeenCalled();
    expect(screen.getByRole('button',{name:/assign role/i})).toBeDisabled();
    expect(screen.getByText(/directory access/i)).toBeVisible();
    fireEvent.change(screen.getByLabelText('Member user ID'), { target: { value: 'draft' } });
    fireEvent.click(await screen.findByText('second (second)'));
    await screen.findByText(/second@test.local/);
    await act(async () => finish([member('first')]));
    expect(screen.getByLabelText('Member user ID')).toHaveValue('');
    expect(screen.queryByText(/first@test.local/)).toBeNull();
    expect(screen.getByText(/second@test.local/)).toBeVisible();
  });
});

it('checks the chosen key after a lost response without revoking twice', async () => {
  vi.spyOn(hostApiClient, 'listUsers').mockResolvedValue([]);
  vi.spyOn(hostApiClient, 'listPermissionCatalog').mockResolvedValue([]);
  vi.spyOn(hostApiClient, 'listTenants').mockResolvedValue([]);
  vi.spyOn(hostApiClient, 'listTenantMembers').mockResolvedValue([]);
  const keys = ['first', 'second'].map(id => ({id, tenant_id:'first', user_id:'admin', role:'admin',
    label:'automation', key_prefix:id, created_at_ms:0}));
  const read = vi.spyOn(hostApiClient, 'listApiKeys').mockResolvedValueOnce(keys).mockResolvedValue(keys.slice(0,1));
  const revoke = vi.spyOn(hostApiClient, 'revokeApiKey').mockRejectedValue(new Error('response lost'));
  try {
    render(<HostSecurityAdminPanel principal={principal} access={{can_admin_tenants:true}} />);
    fireEvent.click(await screen.findByText(/API Keys.*2/));
    const target = screen.getAllByText('Revoke')[1];
    fireEvent.click(target);
    expect(screen.getByRole('dialog')).toHaveTextContent(/automation.*second/);
    expect(screen.getByText('Cancel')).toHaveFocus();
    fireEvent.keyDown(screen.getByRole('dialog'), {key:'Escape'});
    expect(revoke).not.toHaveBeenCalled();
    fireEvent.click(target);
    const confirm = screen.getByRole('button', { name:'Revoke key' });
    await act(async()=>{ fireEvent.click(confirm); fireEvent.click(confirm); });
    expect(revoke).toHaveBeenCalledOnce();
    expect(revoke).toHaveBeenCalledWith('second');
    expect(read).toHaveBeenCalledTimes(2);
    expect(screen.getAllByText('Revoke')).toHaveLength(1);
    expect(screen.getByText(/no longer active/)).toBeVisible();
  } finally { vi.restoreAllMocks(); }
});
