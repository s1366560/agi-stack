import { TenantMemberEditor } from './TenantMemberEditor';
import { InlineIssues } from './notifications/InlineIssues';
import { usePanel } from './notifications/panels';
import type { Access } from './settings/catalog';
import React, { useCallback, useEffect, useRef, useState } from 'react';
import { Building2, KeyRound, Plus, RefreshCw, Shield, Trash2, Users } from 'lucide-react';

import { ConfirmDialog } from '@agistack/ui-primitives';
import { useI18n } from '@/i18n/localeRuntime';
import { hostApiClient } from '@/services/hostApiClient';

import type { ApiKeySummaryDto } from '@/generated/ApiKeySummaryDto';
import type { MembershipDto } from '@/generated/MembershipDto';
import type { PermissionCatalogDto } from '@/generated/PermissionCatalogDto';
import type { PrincipalDto } from '@/generated/PrincipalDto';
import type { SecurityAuditDto } from '@/generated/SecurityAuditDto';
import type { TenantDto } from '@/generated/TenantDto';
import type { UserDto } from '@/generated/UserDto';

type SecuritySubTab = 'tenants' | 'users' | 'keys' | 'permissions' | 'audit';

/**
 * Pure Host Security, Tenant, User, RBAC, and API Key Admin Console (Responsibility #5).
 */
type AdminProps = { access: Access; principal: PrincipalDto | null };
export function HostSecurityAdminPanel({access,principal}:AdminProps): React.JSX.Element {
  // Never reuse a populated directory or a pending assignment for a new authorization scope.
  const scope = [principal?.tenant_id, principal?.project_id, principal?.user_id,
    principal?.auth_method, principal?.role, principal?.permissions,
    access.can_admin_tenants, access.can_manage_users, access.can_inspect_events, access.can_create_tenants];
  return <SecurityAdmin key={JSON.stringify(scope)} principal={principal} access={access}/>;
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

function SecurityAdmin({ access, principal }: AdminProps): React.JSX.Element {
  const { t } = useI18n();
  const [subTab, setSubTab] = useState<SecuritySubTab>(access.can_admin_tenants ? 'tenants' : 'users');
  const request = useRef(0);
  const [refreshMembers, setRefreshMembers] = useState(0);
  const [tenants, setTenants] = useState<TenantDto[]>([]);
  const [selectedTenant, setSelectedTenant] = useState(principal?.tenant_id ?? '');
  const [members, setMembers] = useState<MembershipDto[]>([]);
  const [users, setUsers] = useState<UserDto[]>([]);
  const [apiKeys, setApiKeys] = useState<ApiKeySummaryDto[]>([]);
  const [targetKey, setTargetKey] = useState<ApiKeySummaryDto>();
  const pendingRevokes = useRef(new Set<string>());
  const [revoking, setRevoking] = useState(new Set<string>());
  const [keyStatus, setKeyStatus] = useState('');
  const [catalog, setCatalog] = useState<PermissionCatalogDto[]>([]);
  const [audit, setAudit] = useState<SecurityAuditDto[]>([]);

  const [newTenantId, setNewTenantId] = useState('');
  const [newTenantName, setNewTenantName] = useState('');
  const [newUserEmail, setNewUserEmail] = useState('');
  const [newUserName, setNewUserName] = useState('');
  const [newUserPass, setNewUserPass] = useState('');
  const [newKeyLabel, setNewKeyLabel] = useState('');
  const [newKeyRole, setNewKeyRole] = useState('member');
  const [mintedSecret, setMintedSecret] = useState<string | null>(null);
  const panel = usePanel('settings:security');

  const loadAll = useCallback(async () => {
    const id = ++request.current;
    const results = await Promise.allSettled([
      !access.can_admin_tenants ? [] : hostApiClient.listTenants(),
      !access.can_manage_users ? [] : hostApiClient.listUsers(),
      !access.can_admin_tenants ? [] : hostApiClient.listApiKeys(),
      hostApiClient.listPermissionCatalog(),
      !access.can_inspect_events ? [] : hostApiClient.listSecurityAudit(100),
    ]);
    if (id !== request.current) return;
    if (results.some(r => r.status === 'rejected')) panel.report('read','notice.adminRead');
    else panel.resolve('read');
    setTenants(results[0].status === 'fulfilled' ? results[0].value : []);
    setUsers(results[1].status === 'fulfilled' ? results[1].value : []);
    setApiKeys(results[2].status === 'fulfilled' ? results[2].value : []);
    setCatalog(results[3].status === 'fulfilled' ? results[3].value : []);
    setAudit(results[4].status === 'fulfilled' ? results[4].value : []);
    setRefreshMembers(count => count + 1);
    if (results[2].status === 'fulfilled') return results[2].value;
  }, [access, panel]);

  useEffect(() => {
    void loadAll();
    return () => { request.current++; };
  }, [loadAll]);

  useEffect(() => {
    if (!access.can_admin_tenants || !selectedTenant || !refreshMembers) return;
    let active = true;
    void hostApiClient.listTenantMembers(selectedTenant).then(items => {
      if (!active) return;
      setMembers(items.filter(item => item.tenant_id === selectedTenant));
      panel.resolve('members');
    }).catch(() => { if (active) {
      setMembers([]);
      panel.report('members','notice.membersRead');
    } });
    return () => { active = false; };
  }, [access.can_admin_tenants, refreshMembers, selectedTenant, panel]);

  const switchTenant = (id: string) => {
    if (selectedTenant === id) return;
    panel.resolve('members','removed');
    userForm.edit();
    setSelectedTenant(id);
    setMembers([]);
    setNewUserEmail('');
    setNewUserName('');
    setNewUserPass('');
  };

  const revokeKey = async () => {
    const target = targetKey;
    if (!access.can_admin_tenants || !target || !apiKeys.includes(target) ||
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
      const latest = await loadAll();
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

  const handleCreateTenant = (e: React.FormEvent) => {
    e.preventDefault();
    if (!newTenantId.trim() || !newTenantName.trim()) return;
    return tenantForm.run(
      () => hostApiClient.createTenant({ id: newTenantId.trim(), name: newTenantName.trim() }),
      (_, unchanged) => {
        if (unchanged) { setNewTenantId(''); setNewTenantName(''); }
        return loadAll();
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
        return loadAll();
      },
      () => panel.report('user','notice.checkChange'),
    );
  };

  const handleMintKey = (e: React.FormEvent) => {
    e.preventDefault();
    if (!newKeyLabel.trim()) return;
    return keyForm.run(
      () => hostApiClient.mintApiKey({ label: newKeyLabel.trim(), role: newKeyRole }),
      (minted, unchanged) => {
        setMintedSecret(minted.plaintext_key);
        if (unchanged) setNewKeyLabel('');
        return loadAll();
      },
      () => panel.report('key','notice.checkChange'),
    );
  };

  return (
    <div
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
          <button type="button" className="btn ghost sm" onClick={() => void loadAll()}>
            <RefreshCw size={12} />
            {t('common.refresh')}
          </button>
        </div>
      </div>

      <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
        {(
          [
            ['tenants', t('security.tab.tenants', { count: tenants.length })],
            ['users', t('security.tab.users', { count: users.length })],
            ['keys', t('security.tab.keys', { count: apiKeys.length })],
            ['permissions', t('security.tab.permissions', { count: catalog.length })],
            ['audit', t('security.tab.audit', { count: audit.length })],
          ] as const
        ).filter(([id]) => id === 'permissions' || (id === 'users'
          ? access.can_manage_users : id === 'audit' ? access.can_inspect_events : access.can_admin_tenants)).map(([id, label]) => (
          <button
            key={id}
            type="button"
            className={`btn sm ${subTab === id ? 'primary' : 'ghost'}`}
            onClick={() => setSubTab(id)}
          >
            {label}
          </button>
        ))}
      </div>

      <InlineIssues panel={panel} reload={() => void loadAll()} />

      {subTab === 'tenants' && access.can_admin_tenants && (
        <div style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
          {access.can_create_tenants && <form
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
            <div style={{ display: 'flex', gap: 6, flexWrap: 'wrap' }}>
              {tenants.map((tenant) => (
                <button
                  key={tenant.id}
                  type="button"
                  className={`btn sm ${selectedTenant === tenant.id ? 'primary' : 'ghost'}`}
                  onClick={() => switchTenant(tenant.id)}
                >
                  {tenant.name} ({tenant.id})
                </button>
              ))}
            </div>
            {tenants.filter(tenant => tenant.id === selectedTenant).map(tenant => (
              <TenantMemberEditor key={JSON.stringify([tenant.id,principal?.tenant_id,principal?.user_id,access.can_manage_users])}
                tenant={tenant} principal={principal} members={members}
                users={access.can_manage_users ? users : undefined} refresh={loadAll} />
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

      {subTab === 'users' && (
        <div style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
          <form
            className="card"
            onSubmit={(e) => void handleCreateUser(e)}
            style={{ display: 'flex', gap: 8, flexWrap: 'wrap', alignItems: 'center' }}
          >
            <Users size={14} /><span className="mono">{selectedTenant}</span>
            <input
              aria-label={t('security.userEmail')}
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
          </form>
          <div className="card" style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
            <div className="card-title">{t('security.registeredUsers')}</div>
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

      {subTab === 'keys' && (
        <div style={{ display: 'flex', flexDirection: 'column', gap: 12 }}>
          <form
            className="card"
            onSubmit={(e) => void handleMintKey(e)}
            style={{ display: 'flex', gap: 8, flexWrap: 'wrap', alignItems: 'center' }}
          >
            <KeyRound size={14} />
            <input
              aria-label={t('security.apiKeyLabel')}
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
              {(access.can_create_tenants || principal?.role === 'owner') && <option value="owner">owner</option>}
              <option value="admin">admin</option>
              <option value="member">member</option>
              <option value="viewer">viewer</option>
            </select>
            <button type="submit" className="btn primary sm" disabled={keyForm.busy}>
              {t('security.mintKey')}
            </button>
          </form>
          {mintedSecret && (
            <div className="card" data-testid="minted-api-key">
              <div className="card-title">{t('security.copyOnce')}</div>
              <code className="mono" style={{ fontSize: 12, wordBreak: 'break-all' }}>
                {mintedSecret}
              </code>
            </div>
          )}
          <div className="card" style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
            <div className="card-title">{t('security.activeKeys')}</div>
            {keyStatus && <div role="status">{keyStatus}</div>}
            {targetKey && apiKeys.includes(targetKey) && targetKey.tenant_id === principal?.tenant_id && (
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
                  disabled={revoking.has(k.id) || k.tenant_id !== principal?.tenant_id}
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
          {catalog.map((p) => (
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

      {subTab === 'audit' && (
        <div className="card" style={{ display: 'flex', flexDirection: 'column', gap: 6 }}>
          <div className="card-title">{t('security.auditTitle')}</div>
          {audit.length === 0 ? (
            <div style={{ fontSize: 12, color: 'var(--text-muted)' }}>
              {t('security.auditEmpty')}
            </div>
          ) : (
            audit.map((a) => (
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
            ))
          )}
        </div>
      )}
    </div>
  );
}
