import { act, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, beforeEach, describe, expect, it, vi } from 'vitest';
import { HostSecurityAdminPanel } from './HostSecurityAdminPanel';
import { hostApiClient } from '@/services/hostApiClient';
import { HttpError } from '@/services/httpBase';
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

  it('confirms the actual issuer tenant and clears an issued key on demand', async () => {
    vi.spyOn(hostApiClient,'listTenants').mockResolvedValue([]);
    vi.spyOn(hostApiClient,'listApiKeys').mockResolvedValue([]);
    const mint = vi.spyOn(hostApiClient,'mintApiKey').mockResolvedValue({
      key_id:'created',prefix:'test',plaintext_key:'fixture-once',label:'pipeline',role:'member',
    });
    render(<HostSecurityAdminPanel principal={principal} access={{can_admin_tenants:true}} destination={{field:'keys'}}/>);
    fireEvent.change(await screen.findByLabelText('API key label'), {target:{value:'pipeline'}});
    await waitFor(()=>expect(screen.getByText('Mint as_sk_ Key')).toBeEnabled());
    fireEvent.click(screen.getByText('Mint as_sk_ Key'));
    expect(mint).not.toHaveBeenCalled();
    expect(screen.getByText(/Tenant first .*pipeline .*Member/)).toBeVisible();
    fireEvent.click(screen.getByRole('button',{name:'Confirm key issuance'}));
    expect(await screen.findByTestId('minted-api-key')).toHaveTextContent('fixture-once');
    fireEvent.click(screen.getByText('Hide and clear key'));
    expect(screen.queryByTestId('minted-api-key')).toBeNull();
    expect(mint).toHaveBeenCalledTimes(1);
  });

  it('shows confirmed counts independently and retries only a failed audit', async () => {
    vi.mocked(hostApiClient.listPermissionCatalog).mockImplementation(()=>new Promise(()=>{}));
    let reject!: (error:Error)=>void;
    const audit = vi.spyOn(hostApiClient,'listSecurityAudit')
      .mockImplementationOnce(()=>new Promise((_,fail)=>{reject=fail;})).mockResolvedValue([]);
    render(<HostSecurityAdminPanel principal={principal} access={{can_manage_users:true,can_inspect_events:true}}/>);
    fireEvent.click(screen.getByRole('button',{name:/Security Audit/}));
    expect(screen.queryByText('Security Audit (0)')).toBeNull();
    expect(screen.queryByText(/No capability audit/)).toBeNull();
    await screen.findByText('Users (0)');
    await act(async()=>reject(Error('private detail')));
    expect(await screen.findByRole('alert')).toHaveTextContent(/administration data/);
    expect(screen.queryByText('Security Audit (0)')).toBeNull();
    expect(screen.queryByText(/No capability audit|private detail/)).toBeNull();
    fireEvent.click(screen.getByText('Retry'));
    expect(await screen.findByText('Security Audit (0)')).toBeVisible();
    expect(screen.getByText(/No capability audit/)).toBeVisible();
    await waitFor(() => expect(screen.queryByRole('alert')).toBeNull());
    expect(audit).toHaveBeenCalledTimes(2);
    expect(hostApiClient.listUsers).toHaveBeenCalledOnce();
    expect(hostApiClient.listPermissionCatalog).toHaveBeenCalledOnce();
  });

  it('labels previously loaded audit data after a failed refresh and drops it on denial', async () => {
    vi.spyOn(hostApiClient,'listSecurityAudit')
      .mockResolvedValueOnce([{seq:1,plugin_id:'old-plugin',capability:'files',allowed:true,reason:'',tenant_id:'first'}])
      .mockRejectedValueOnce(Error('disconnected')).mockRejectedValueOnce(new HttpError(403,'internal'));
    render(<HostSecurityAdminPanel principal={principal} access={{can_inspect_events:true}}/>);
    expect(await screen.findByText(/old-plugin/)).toBeVisible();
    expect(screen.queryByText('Create User')).toBeNull();
    fireEvent.click(screen.getByText('Refresh'));
    await screen.findByText(/Last updated/);
    expect(screen.getByText(/old-plugin/)).toBeVisible();
    expect(screen.queryByText('Security Audit (1)')).toBeNull();
    fireEvent.click(await screen.findByText('Retry'));
    expect(await screen.findByText(/permission to view/)).toBeVisible();
    expect(screen.queryByText(/old-plugin|Last updated|No capability audit|internal|Security Audit \(0\)/)).toBeNull();
    // A separate effect retires the transient read error once access is denied.
    await waitFor(() => expect(screen.queryByText('Retry')).toBeNull());
    expect(hostApiClient.listUsers).not.toHaveBeenCalled();
  });

  it('preserves a role edit across a directory outage and retries only the failed tenant request', async () => {
    const tenants = vi.spyOn(hostApiClient,'listTenants')
      .mockResolvedValue([{id:'first',name:'Alpha',created_at_ms:0}]);
    vi.spyOn(hostApiClient,'listApiKeys').mockResolvedValue([]);
    const members = vi.spyOn(hostApiClient,'listTenantMembers').mockResolvedValue([]);
    render(<HostSecurityAdminPanel principal={principal} access={{can_admin_tenants:true}}/>);
    const input = await screen.findByLabelText('Member user ID');
    fireEvent.change(input,{target:{value:'work-in-progress'}});
    tenants.mockRejectedValueOnce(Error('connection lost'));
    fireEvent.click(screen.getByText('Refresh'));
    await screen.findByText('Retry');
    expect(screen.getByLabelText('Member user ID')).toHaveValue('work-in-progress');
    const before = members.mock.calls.length;
    fireEvent.click(screen.getByText('Retry'));
    await screen.findByText('Tenants (1)');
    expect(screen.getByLabelText('Member user ID')).toHaveValue('work-in-progress');
    expect(members).toHaveBeenCalledTimes(before);
    expect(tenants).toHaveBeenCalledTimes(3);
  });

  it('ignores a delayed audit result after changing identity', async () => {
    let finish!: ()=>void;
    vi.spyOn(hostApiClient,'listSecurityAudit').mockImplementationOnce(()=>new Promise(resolve=>{
      finish=()=>resolve([{seq:1,plugin_id:'old-plugin',capability:'files',allowed:true,reason:'',tenant_id:'first'}]);
    })).mockResolvedValueOnce([]);
    const access = {can_inspect_events:true};
    const view = render(<HostSecurityAdminPanel principal={principal} access={access}/>);
    view.rerender(<HostSecurityAdminPanel principal={{...principal,user_id:'new'}} access={access}/>);
    await screen.findByText('Security Audit (0)');
    await act(async()=>finish());
    expect(screen.queryByText(/old-plugin/)).toBeNull();
    expect(screen.getByText(/No capability audit/)).toBeVisible();
  });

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

  it('asks before discarding a user draft when changing tenants and removes the password on confirmation', async () => {
    vi.spyOn(hostApiClient,'listTenants').mockResolvedValue(
      ['first','second'].map(id => ({id,name:id,created_at_ms:0})));
    vi.spyOn(hostApiClient,'listTenantMembers').mockResolvedValue([]);
    vi.spyOn(hostApiClient,'listApiKeys').mockResolvedValue([]);
    const create = vi.spyOn(hostApiClient,'createUser');
    render(<HostSecurityAdminPanel principal={principal} access={{can_manage_users:true, can_admin_tenants:true}}/>);
    await screen.findByText('second (second)');
    fireEvent.click(screen.getByRole('button',{name:/Users \(/}));
    fireEvent.change(screen.getByLabelText('User password'), {target:{value:'fixture'}});
    fireEvent.click(screen.getByRole('button',{name:/Tenants \(/}));
    fireEvent.click(screen.getByText('second (second)'));
    expect(screen.getByRole('dialog')).toHaveTextContent(/first.*second/);
    fireEvent.click(screen.getByRole('button',{name:'Cancel'}));
    fireEvent.click(screen.getByRole('button',{name:/Users \(/}));
    expect(screen.getByLabelText('User password')).toHaveValue('fixture');
    fireEvent.click(screen.getByRole('button',{name:/Tenants \(/}));
    fireEvent.click(screen.getByText('second (second)'));
    fireEvent.click(screen.getByRole('button',{name:'Discard and switch'}));
    fireEvent.click(screen.getByRole('button',{name:/Users \(/}));
    expect(screen.getByLabelText('User password')).toHaveValue('');
    expect(create).not.toHaveBeenCalled();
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
