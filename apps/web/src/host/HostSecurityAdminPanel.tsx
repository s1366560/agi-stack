import { TenantMemberEditor } from './TenantMemberEditor';
import { useAdminList, type AdminListState } from './useAdminList';
import { InlineIssues } from './notifications/InlineIssues';
import { usePanel } from './notifications/panels';
import type { Access } from './settings/catalog';
import React, { useCallback, useEffect, useLayoutEffect, useRef, useState } from 'react';
import { Building2, KeyRound, Plus, RefreshCw, Shield, Trash2, Users } from 'lucide-react';

import { ConfirmDialog } from '@agistack/ui-primitives';
import { useI18n } from '@/i18n/localeRuntime';
import { hostApiClient } from '@/services/hostApiClient';

import type { ApiKeySummaryDto } from '@/generated/ApiKeySummaryDto';
import type { PrincipalDto } from '@/generated/PrincipalDto';

const readAudit = () => hostApiClient.listSecurityAudit(100);

function ListStatus({list,empty}:{list:AdminListState; empty:string}) {
  const { t,locale } = useI18n();
  if (list.phase === 'ready') return list.rows.length ? null : <div role="status">{empty}</div>;
  return <div role="status">
    {t('security.read.' + list.phase)}
    {list.checkedAt != null && list.rows.length > 0 && <> {t('security.read.previous', {
      time: new Date(list.checkedAt).toLocaleString(locale),
    })}</>}
  </div>;
}

type SecuritySubTab = 'tenants' | 'users' | 'keys' | 'permissions' | 'audit';

/**
 * Pure Host Security, Tenant, User, RBAC, and API Key Admin Console (Responsibility #5).
 */
type AdminProps = {
  access: Access;
  principal: PrincipalDto | null;
  destination?: {field?: string};
  registerCloseGuard?: (guard: () => boolean | string) => () => void;
};
export function HostSecurityAdminPanel({access,principal,...options}:AdminProps): React.JSX.Element {
  // Never reuse a populated directory or a pending assignment for a new authorization scope.
  const scope = [principal?.tenant_id, principal?.project_id, principal?.user_id,
    principal?.auth_method, principal?.role, principal?.permissions,
    access.can_admin_tenants, access.can_manage_users, access.can_inspect_events, access.can_create_tenants];
  return <SecurityAdmin {...options} key={JSON.stringify(scope)} principal={principal} access={principal ? access : {}}/>;
}

// Keep each form independent. A late receipt may clear only the submitted edit.
function useCreation() {
  const [busy, setBusy] = useState(false);
  const posting = useRef(false);
  const revision = useRef(0);
  useEffect(() => () => { posting.current = false; }, []);
  return {
    busy,
    edit() { revision.current++; },
    async run<T>(send: () => Promise<T>, accept: (result: T, unchanged: boolean) => Promise<unknown>, fail: () => void) {
      if (posting.current) return;
      posting.current = true;
      setBusy(true);
      const submitted = revision.current;
      try {
        const response = await send();
        if (posting.current) await accept(response, submitted === revision.current);
      } catch {
        if (posting.current) fail();
      } finally {
        posting.current = false;
        setBusy(false);
      }
    },
  };
}

function SecurityAdmin({ access, principal, destination, registerCloseGuard }: AdminProps): React.JSX.Element {
  const { t } = useI18n();
  const [subTab, setSubTab] = useState<SecuritySubTab>(access.can_admin_tenants ? 'tenants' :
    access.can_manage_users ? 'users' : access.can_inspect_events ? 'audit' : 'permissions');
  const [selectedTenant, setSelectedTenant] = useState(principal?.tenant_id ?? '');
  const [nextTenant, setNextTenant] = useState<string>();
  const tenantList = useAdminList(!!access.can_admin_tenants,hostApiClient.listTenants);
  const userList = useAdminList(!!access.can_manage_users,hostApiClient.listUsers);
  const keyList = useAdminList(!!access.can_admin_tenants,hostApiClient.listApiKeys);
  const permissionList = useAdminList(!!principal,hostApiClient.listPermissionCatalog);
  const auditList = useAdminList(!!access.can_inspect_events,readAudit);
  const tenants = tenantList.rows;
  const users = userList.rows;
  const apiKeys = keyList.rows;
  const readMembers = useCallback(async () => (await hostApiClient.listTenantMembers(selectedTenant))
    .filter(item=>item.tenant_id===selectedTenant),[selectedTenant]);
  const memberList = useAdminList(!!access.can_admin_tenants && !!selectedTenant &&
    tenants.some(tenant=>tenant.id===selectedTenant),readMembers);
  const members = memberList.rows;
  const [targetKey, setTargetKey] = useState<ApiKeySummaryDto>();
  const pendingRevokes = useRef(new Set<string>());
  const [revoking, setRevoking] = useState(new Set<string>());
  const [keyStatus, setKeyStatus] = useState('');
  const mounted = useRef(false);

  const [newTenantId, setNewTenantId] = useState('');
  const [newTenantName, setNewTenantName] = useState('');
  const [newUserEmail, setNewUserEmail] = useState('');
  const [newUserName, setNewUserName] = useState('');
  const [newUserPass, setNewUserPass] = useState('');
  const [newKeyLabel, setNewKeyLabel] = useState('');
  const [newKeyRole, setNewKeyRole] = useState('member');
  const [mintedSecret, setMintedSecret] = useState<string | null>(null);
  const panel = usePanel('settings:security');

  const regions = {tenants:tenantList,users:userList,keys:keyList,permissions:permissionList,audit:auditList};
  const root = useRef<HTMLDivElement>(null);
  const [issuing, setIssuing] = useState(false);
  useLayoutEffect(() => {
    const field = destination?.field as SecuritySubTab | undefined;
    if (field && Object.hasOwn(regions, field) && regions[field].enabled) setSubTab(field);
  }, [destination]);
  useLayoutEffect(() => {
    if (destination?.field !== subTab) return;
    const node = root.current?.querySelector<HTMLElement>('[data-admin-field]') ??
      root.current?.querySelector<HTMLElement>('[aria-pressed="true"]');
    node?.focus();
  }, [destination, subTab]);
  useLayoutEffect(() => {
    if (userList.phase === 'denied') {
      setNewUserPass('');
      setNewUserName('');
      setNewUserEmail('');
    }
    if (keyList.phase !== 'ready') setIssuing(false);
    if (keyList.phase === 'denied') setNewKeyLabel('');
  }, [userList.phase, keyList.phase]);
  const lists = Object.values(regions).filter(list=>list.enabled);
  const failed = lists.some(list=>list.phase==='failed');
  const retrying = lists.some(list=>list.retrying);
  const failedMembers = memberList.enabled && memberList.phase==='failed';
  useEffect(()=>{
    mounted.current = true;
    return ()=>{ mounted.current = false; };
  },[]);
  useEffect(()=>{
    if (failed) panel.report('read','notice.adminRead');
    else if (!retrying) panel.resolve('read');
  },[panel,failed,retrying]);
  useEffect(()=>{
    if (failedMembers) panel.report('members','notice.membersRead');
    else if (memberList.phase !== 'loading') panel.resolve('members');
  },[panel,failedMembers,memberList.phase]);
  useEffect(()=>{
    if (keyList.phase !== 'ready') setTargetKey(undefined);
    if (keyList.phase === 'denied') {
      setKeyStatus('');
      setMintedSecret(null);
    }
  },[keyList.phase]);
  const retryFailed = () => {
    for (const list of [...lists,memberList]) if (list.phase === 'failed') void list.reload();
  };
  const refresh = () => {
    if (failed || failedMembers) return retryFailed();
    for (const list of [...lists,memberList]) if (list.phase !== 'loading') void list.reload();
  };

  useLayoutEffect(() => {
    if (tenantList.phase !== 'ready') setNextTenant(undefined);
  }, [tenantList.phase]);

  const switchTenant = (id: string, confirmed = false) => {
    if (selectedTenant === id || userForm.busy || tenantList.phase !== 'ready' ||
        !tenants.some(tenant => tenant.id === id)) return;
    if (!confirmed && (newUserEmail || newUserName || newUserPass)) {
      setNextTenant(id);
      return;
    }
    setNextTenant(undefined);
    panel.resolve('members','removed');
    userForm.edit();
    setSelectedTenant(id);
    setNewUserEmail('');
    setNewUserName('');
    setNewUserPass('');
  };

  const revokeKey = async () => {
    const target = targetKey;
    if (keyList.phase !== 'ready' || !access.can_admin_tenants || !target || !apiKeys.includes(target) ||
        target.tenant_id !== principal?.tenant_id || pendingRevokes.current.has(target.id)) return;
    const locks = pendingRevokes.current;
    locks.add(target.id);
    setRevoking(new Set(locks));
    setTargetKey(undefined);
    setKeyStatus('');
    const info = { label: target.label, prefix: target.key_prefix };
    try {
      let confirmed = false;
      try {
        const response = await hostApiClient.revokeApiKey(target.id);
        confirmed = response.key_id === target.id && response.revoked;
      } catch {
        // A lost response is not permission to send a second DELETE.
      }
      if (!mounted.current) return;
      const latest = await keyList.reload();
      if (!mounted.current) return;
      if (confirmed) setKeyStatus(t('security.revoked', info));
      else if (latest) setKeyStatus(t(latest.some(k => k.id === target.id)
        ? 'security.keyStillActive' : 'security.keyInactive', info));
      else panel.report('revoke', 'notice.checkChange');
    } finally {
      locks.delete(target.id);
      setRevoking(new Set(locks));
    }
  };

  const tenantForm = useCreation();
  const userForm = useCreation();
  const keyForm = useCreation();

  const busy = tenantForm.busy || userForm.busy || keyForm.busy || revoking.size > 0;
  const dirty = !!(newTenantId || newTenantName || newUserEmail || newUserName ||
    newUserPass || newKeyLabel || mintedSecret);
  useLayoutEffect(() => registerCloseGuard?.(() =>
    busy ? false : mintedSecret ? t('security.discardKey') : dirty ? t('security.discardDraft') : true
  ), [registerCloseGuard, busy, dirty, mintedSecret, t]);

  const handleCreateTenant = (e: React.FormEvent) => {
    e.preventDefault();
    if (!newTenantId.trim() || !newTenantName.trim()) return;
    return tenantForm.run(
      () => hostApiClient.createTenant({ id: newTenantId.trim(), name: newTenantName.trim() }),
      (_, unchanged) => {
        if (unchanged) { setNewTenantId(''); setNewTenantName(''); }
        return tenantList.reload();
      },
      () => panel.report('tenant','notice.checkChange'),
    );
  };

  const handleCreateUser = (e: React.FormEvent) => {
    e.preventDefault();
    if (!selectedTenant || !newUserEmail.trim() || !newUserPass.trim()) return;
    return userForm.run(
      () => hostApiClient.createUser({
        email: newUserEmail.trim(),
        display_name: newUserName.trim() || newUserEmail.trim(),
        password: newUserPass,
        tenant_id: selectedTenant,
        role: 'member',
      }),
      (_, unchanged) => {
        if (unchanged) { setNewUserEmail(''); setNewUserName(''); setNewUserPass(''); }
        return Promise.all([userList.reload(),memberList.reload()]);
      },
      () => panel.report('user','notice.checkChange'),
    );
  };

  const keyRoles = ['member','viewer','admin',...(access.can_create_tenants || principal?.role === 'owner' ? ['owner'] : [])];
  const handleMintKey = (e: React.FormEvent) => {
    e.preventDefault();
    if (keyList.phase === 'ready' && newKeyLabel.trim() && !keyForm.busy && !mintedSecret) setIssuing(true);
  };

  const issueKey = () => {
    setIssuing(false);
    if (!issuing || !keyRoles.includes(newKeyRole) || !access.can_admin_tenants || !principal || keyList.phase !== 'ready' ||
        !newKeyLabel.trim() || mintedSecret || keyForm.busy) return;
    return keyForm.run(
      () => hostApiClient.mintApiKey({ label: newKeyLabel.trim(), role: newKeyRole }),
      (minted, unchanged) => {
        if (!minted.key_id || !minted.plaintext_key || minted.label !== newKeyLabel.trim() || minted.role !== newKeyRole) {
          panel.report('key','notice.checkChange');
          return keyList.reload();
        }
        setMintedSecret(minted.plaintext_key);
        if (unchanged) setNewKeyLabel('');
        return keyList.reload();
      },
      () => panel.report('key','notice.checkChange'),
    );
  };

  return (
    <div
      ref={root}
      data-testid="host-security-admin"
      style={{ display: 'flex', flexDirection: 'column', gap: 14 }}
    >
      <div
        style={{
          display: 'flex',
          justifyContent: 'space-between',
          alignItems: 'center',
          gap: 8,
          flexWrap: 'wrap',
        }}
      >
        <span style={{ display: 'inline-flex', alignItems: 'center', gap: 8, fontWeight: 600 }}>
          <Shield size={16} />
          {t('security.title')}
        </span>
        <div style={{ display: 'flex', gap: 6, alignItems: 'center' }}>
          {principal && (
            <span className="pill ok mono" style={{ fontSize: 11 }}>
              {principal.user_id}@{principal.tenant_id} ({principal.role})
            </span>
          )}
          <button type="button" className="btn ghost sm" onClick={refresh}>
            <RefreshCw size={12} />
            {t('common.refresh')}
          </button>
        </div>
      </div>

      <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
        {(Object.keys(regions) as SecuritySubTab[]).filter(id => regions[id].enabled || id==='permissions').map(id => {
          const list = regions[id];
          const count = list.phase === 'ready' ? list.rows.length : t('security.state.' + list.phase);
          return (
            <button
              key={id}
              aria-pressed={subTab === id}
              type="button"
              className={`btn sm ${subTab === id ? 'primary' : 'ghost'}`}
              onClick={() => setSubTab(id)}
            >
              {t('security.tab.' + id, {count})}
            </button>
          );
        })}
      </div>

      <InlineIssues panel={panel} reload={retryFailed} busy={!failed && !failedMembers} />

      {subTab === 'tenants' && access.can_admin_tenants && (
        <div style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
          {access.can_create_tenants && tenantList.phase !== 'denied' && <form
            className="card"
            onSubmit={(e) => void handleCreateTenant(e)}
            style={{ display: 'flex', gap: 8, flexWrap: 'wrap', alignItems: 'center' }}
          >
            <Building2 size={14} />
            <input
              aria-label={t('security.newTenantId')}
              className="text-input mono"
              placeholder="tenant-slug"
              value={newTenantId}
              onChange={(e) => { tenantForm.edit(); setNewTenantId(e.target.value); }}
            />
            <input
              aria-label={t('security.newTenantName')}
              className="text-input"
              placeholder={t('security.orgPlaceholder')}
              value={newTenantName}
              onChange={(e) => { tenantForm.edit(); setNewTenantName(e.target.value); }}
            />
            <button type="submit" className="btn primary sm" disabled={tenantForm.busy}>
              <Plus size={12} />
              {t('security.createTenant')}
            </button>
          </form>}

          <div className="card" style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
            <div className="card-title">{t('security.tenantsTitle')}</div>
            <ListStatus list={tenantList} empty={t('security.empty.tenants')} />
            <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
              {tenants.map((tenant) => (
                <button
                  key={tenant.id}
                  type="button"
                  className={`btn sm ${selectedTenant === tenant.id ? 'primary' : 'ghost'}`}
                  disabled={userForm.busy || tenantList.phase !== 'ready'}
                  onClick={() => switchTenant(tenant.id)}
                >
                  {tenant.name} ({tenant.id})
                </button>
              ))}
            </div>
            {nextTenant && tenantList.phase === 'ready' && (
              <ConfirmDialog open destructive title={t('security.switchTenant')}
                description={t('security.switchDetails', {current:selectedTenant, next:nextTenant})}
                confirmLabel={t('security.switchConfirm')} cancelLabel={t('common.cancel')}
                onCancel={() => setNextTenant(undefined)} onConfirm={() => switchTenant(nextTenant, true)} />
            )}
            {tenants.filter(tenant => tenant.id === selectedTenant).map(tenant => (
              <React.Fragment key={tenant.id}>
                <ListStatus list={memberList} empty={t('security.empty.members')} />
                {memberList.phase !== 'denied' && (!access.can_manage_users || userList.phase !== 'denied') &&
                  <fieldset style={{margin:0,padding:0,border:0,minWidth:0}}
                    disabled={tenantList.phase !== 'ready' || memberList.phase !== 'ready' ||
                      (!!access.can_manage_users && userList.phase !== 'ready')}>
                    <TenantMemberEditor tenant={tenant} principal={principal} members={members}
                      users={access.can_manage_users ? users : undefined} refresh={memberList.reload} />
                  </fieldset>}
              </React.Fragment>
            ))}
            <div style={{ display: 'flex', flexDirection: 'column', gap: 4 }}>
              {members.map((m) => (
                <div
                  key={`${m.tenant_id}:${m.user_id}`}
                  style={{ display: 'flex', justifyContent: 'space-between', fontSize: 12 }}
                >
                  <span className="mono">
                    {m.user_id} ({m.email})
                  </span>
                  <span className="pill">{m.role}</span>
                </div>
              ))}
            </div>
          </div>
        </div>
      )}

      {subTab === 'users' && access.can_manage_users && (
        <div style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
          {userList.phase !== 'denied' && <form
            className="card"
            onSubmit={(e) => void handleCreateUser(e)}
            style={{ display: 'flex', gap: 8, flexWrap: 'wrap', alignItems: 'center' }}
          >
            <Users size={14} /><span className="mono">{selectedTenant}</span>
            <input
              data-admin-field="users" aria-label={t('security.userEmail')}
              className="text-input"
              placeholder="alice@example.com"
              value={newUserEmail}
              onChange={(e) => { userForm.edit(); setNewUserEmail(e.target.value); }}
            />
            <input
              aria-label={t('security.userDisplayName')}
              className="text-input"
              placeholder={t('security.displayNamePlaceholder')}
              value={newUserName}
              onChange={(e) => { userForm.edit(); setNewUserName(e.target.value); }}
            />
            <input
              aria-label={t('security.userPassword')}
              type="password"
              className="text-input"
              placeholder={t('security.passwordPlaceholder')}
              value={newUserPass}
              onChange={(e) => { userForm.edit(); setNewUserPass(e.target.value); }}
            />
            <button type="submit" className="btn primary sm" disabled={userForm.busy}>
              <Plus size={12} />
              {t('security.createUser')}
            </button>
          </form>}
          <div className="card" style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
            <div className="card-title">{t('security.registeredUsers')}</div>
            <ListStatus list={userList} empty={t('security.empty.users')} />
            {users.map((u) => (
              <div
                key={u.id}
                style={{ display: 'flex', justifyContent: 'space-between', fontSize: 12 }}
              >
                <span>
                  {u.display_name}{' '}
                  <span className="mono" style={{ color: 'var(--text-muted)' }}>
                    ({u.email})
                  </span>
                </span>
                <span className="pill mono">{u.id}</span>
              </div>
            ))}
          </div>
        </div>
      )}

      {subTab === 'keys' && access.can_admin_tenants && (
        <div style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
          {keyList.phase !== 'denied' && <form
            className="card"
            onSubmit={(e) => void handleMintKey(e)}
            style={{ display: 'flex', gap: 8, flexWrap: 'wrap', alignItems: 'center' }}
          >
            <KeyRound size={14} />
            <span>{t('security.currentTenant', {tenant: principal?.tenant_id ?? ''})}</span>
            <input
              data-admin-field="keys" aria-label={t('security.apiKeyLabel')}
              className="text-input"
              placeholder={t('security.apiKeyPlaceholder')}
              value={newKeyLabel}
              onChange={(e) => { keyForm.edit(); setNewKeyLabel(e.target.value); }}
            />
            <select
              aria-label={t('security.apiKeyRole')}
              className="select-input"
              value={newKeyRole}
              onChange={(e) => { keyForm.edit(); setNewKeyRole(e.target.value); }}
            >
              {keyRoles.map(role => <option key={role} value={role}>{t('security.role.' + role)}</option>)}
            </select>
            <button type="submit" className="btn primary sm" disabled={keyForm.busy || !!mintedSecret || !newKeyLabel.trim() || keyList.phase !== 'ready'}>
              {t('security.mintKey')}
            </button>
          </form>}
          <ConfirmDialog open={issuing && keyList.phase === 'ready'} destructive
            title={t('security.issueTitle')}
            description={t('security.issueDetails', {
              tenant: principal?.tenant_id ?? '', label: newKeyLabel.trim(), role: t('security.role.' + newKeyRole),
            })}
            confirmLabel={t('security.issueConfirm')} cancelLabel={t('common.cancel')}
            onCancel={() => setIssuing(false)} onConfirm={() => void issueKey()} />
          {mintedSecret && keyList.phase !== 'denied' && (
            <div className="card" data-testid="minted-api-key">
              <div className="card-title">{t('security.copyOnce')}</div>
              <code className="mono" style={{ fontSize: 12, wordBreak: 'break-all' }}>
                {mintedSecret}
              </code>
              <div style={{ display: 'flex', gap: 8, flexWrap: 'wrap' }}>
                <button
                  type="button"
                  className="btn primary sm"
                  data-testid="copy-minted-api-key"
                  onClick={() => {
                    void navigator.clipboard?.writeText(mintedSecret).then(
                      () => setKeyStatus(t('security.secretCopied')),
                      () => setKeyStatus(t('notice.failed')),
                    );
                  }}
                >
                  {t('security.copySecret')}
                </button>
                <button type="button" className="btn ghost sm" onClick={() => setMintedSecret(null)}>
                  {t('security.hideSecret')}
                </button>
              </div>
            </div>
          )}
          <div className="card" style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
            <div className="card-title">{t('security.activeKeys')}</div>
            <ListStatus list={keyList} empty={t('security.empty.keys')} />
            {keyStatus && <div role="status">{keyStatus}</div>}
            {keyList.phase === 'ready' && targetKey && apiKeys.includes(targetKey) && targetKey.tenant_id === principal?.tenant_id && (
              <ConfirmDialog open destructive
                title={t('security.revokeTitle')}
                description={t('security.revokeDescription', { label: targetKey.label, prefix: targetKey.key_prefix })}
                confirmLabel={t('security.revokeConfirm')} cancelLabel={t('common.cancel')}
                onCancel={() => setTargetKey(undefined)} onConfirm={() => void revokeKey()} />
            )}
            {apiKeys.map((k) => (
              <div
                key={k.id}
                style={{
                  display: 'flex',
                  justifyContent: 'space-between',
                  alignItems: 'center',
                  fontSize: 12,
                }}
              >
                <span>
                  {k.label}{' '}
                  <span className="mono" style={{ color: 'var(--text-muted)' }}>
                    {k.key_prefix}... ({k.role})
                  </span>
                </span>
                <button
                  type="button"
                  className="btn ghost sm"
                  disabled={keyList.phase !== 'ready' || revoking.has(k.id) || k.tenant_id !== principal?.tenant_id}
                  aria-busy={revoking.has(k.id)}
                  onClick={() => setTargetKey(k)}
                >
                  <Trash2 size={12} />
                  {t(revoking.has(k.id) ? 'security.revoking' : 'security.revoke')}
                </button>
              </div>
            ))}
          </div>
        </div>
      )}

      {subTab === 'permissions' && (
        <div className="card" style={{ display: 'flex', flexDirection: 'column', gap: 8 }}>
          <div className="card-title">{t('security.catalogTitle')}</div>
          <ListStatus list={permissionList} empty={t('security.empty.permissions')} />
          {permissionList.rows.map((p) => (
            <div
              key={p.id}
              style={{
                display: 'flex',
                justifyContent: 'space-between',
                alignItems: 'center',
                gap: 8,
                fontSize: 12,
                borderBottom: '1px solid var(--border-subtle)',
                paddingBottom: 6,
              }}
            >
              <div>
                <div className="mono" style={{ fontWeight: 600 }}>
                  {p.id}
                </div>
                <div style={{ color: 'var(--text-muted)' }}>{p.description}</div>
              </div>
              <div style={{ display: 'flex', gap: 4, flexWrap: 'wrap' }}>
                <span className="pill mono">{p.owner}</span>
                {p.default_roles.map((r) => (
                  <span key={r} className="pill ok">
                    {r}
                  </span>
                ))}
              </div>
            </div>
          ))}
        </div>
      )}

      {subTab === 'audit' && access.can_inspect_events && (
        <div className="card" style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
          <div className="card-title">{t('security.auditTitle')}</div>
          <ListStatus list={auditList} empty={t('security.auditEmpty')} />
          {auditList.rows.map((a) => (
              <div
                key={a.seq}
                style={{
                  display: 'flex',
                  justifyContent: 'space-between',
                  gap: 8,
                  fontSize: 12,
                  borderBottom: '1px solid var(--border-subtle)',
                  paddingBottom: 4,
                }}
              >
                <span className="mono">
                  #{a.seq} [{a.plugin_id}] {a.capability}
                </span>
                <span className={a.allowed ? 'pill ok' : 'pill err'}>
                  {a.allowed ? t('security.allow') : t('security.deny', { reason: a.reason })}
                </span>
              </div>
          ))}
        </div>
      )}
    </div>
  );
}
