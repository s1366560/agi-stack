import { useCallback, useEffect, useState, type FormEvent } from 'react';
import type { AdminApiKeyDto } from '@agistack/admin-contracts/generated/AdminApiKeyDto';
import type { AdminSessionSummaryDto } from '@agistack/admin-contracts/generated/AdminSessionSummaryDto';
import type { AdminTenantDto } from '@agistack/admin-contracts/generated/AdminTenantDto';
import type { AdminUserDto } from '@agistack/admin-contracts/generated/AdminUserDto';
import type { PlatformRoleDto } from '@agistack/admin-contracts/generated/PlatformRoleDto';
import { RefreshCw } from 'lucide-react';
import { Badge, Button, Card, EmptyState, Select, StatusBanner, Tabs, useToast } from '@agistack/ui-primitives';
import { useShallow } from 'zustand/react/shallow';

import { adminApi } from '@/api/adminApi';
import { ApiKeyStatusBadge, PlatformRoleBadge } from '@/components/StatusIndicators';
import { isPlatformSuperadmin, useAdminStore } from '@/store/adminStore';
import { errorMessage, formatTimestamp } from '@/utils/format';

export function IdentityView() {
  const { principal } = useAdminStore(useShallow((s) => ({ principal: s.principal })));
  const canWrite = isPlatformSuperadmin(principal);
  const { pushToast } = useToast();

  const [tab, setTab] = useState<'users' | 'sessions' | 'keys'>('users');
  const [tenantFilter, setTenantFilter] = useState('');
  const [tenants, setTenants] = useState<AdminTenantDto[]>([]);
  const [users, setUsers] = useState<AdminUserDto[]>([]);
  const [sessions, setSessions] = useState<AdminSessionSummaryDto[]>([]);
  const [apiKeys, setApiKeys] = useState<AdminApiKeyDto[]>([]);
  const [loading, setLoading] = useState(true);
  const [error, setError] = useState<string | null>(null);

  // Create user state
  const [newEmail, setNewEmail] = useState('');
  const [newDisplay, setNewDisplay] = useState('');
  const [newPassword, setNewPassword] = useState('');
  const [newTenantId, setNewTenantId] = useState('tenant-alpha');
  const [newRole, setNewRole] = useState('member');

  // Platform role assignment state
  const [roleUserId, setRoleUserId] = useState('');
  const [roleValue, setRoleValue] = useState<PlatformRoleDto>('platform_operator');
  const [roleNamespaces, setRoleNamespaces] = useState('');

  // Membership assignment state
  const [memberTenantId, setMemberTenantId] = useState('tenant-alpha');
  const [memberUserId, setMemberUserId] = useState('');
  const [memberRole, setMemberRole] = useState('member');

  const load = useCallback(async () => {
    setLoading(true);
    setError(null);
    const tid = tenantFilter || undefined;
    try {
      const [tList, uList, sList, kList] = await Promise.all([
        adminApi.listTenants(),
        adminApi.listUsers(tid),
        adminApi.listSessions({ tenantId: tid }),
        adminApi.listApiKeys(tid),
      ]);
      setTenants(tList);
      setUsers(uList);
      setSessions(sList);
      setApiKeys(kList);
      if (tList.length > 0) {
        setNewTenantId((prev) => (tList.some((t) => t.id === prev) ? prev : tList[0].id));
        setMemberTenantId((prev) => (tList.some((t) => t.id === prev) ? prev : tList[0].id));
      }
      if (uList.length > 0) {
        setRoleUserId((prev) => (prev ? prev : uList[0].id));
        setMemberUserId((prev) => (prev ? prev : uList[0].id));
      }
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setLoading(false);
    }
  }, [tenantFilter]);

  useEffect(() => {
    void load();
  }, [load]);

  const handleToggleUserActive = async (user: AdminUserDto) => {
    if (!canWrite) return;
    setError(null);
    try {
      await adminApi.updateUser(user.id, { display_name: null, is_active: !user.is_active });
      pushToast({
        tone: user.is_active ? 'warning' : 'success',
        title: user.is_active ? 'User deactivated (0s revocation)' : 'User reactivated',
        message: `${user.email} is now ${user.is_active ? 'inactive' : 'active'}`,
      });
      await load();
    } catch (err) {
      setError(errorMessage(err));
    }
  };

  const handleCreateUser = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!canWrite) return;
    setError(null);
    try {
      await adminApi.createUser({
        email: newEmail.trim(),
        display_name: newDisplay.trim(),
        password: newPassword,
        tenant_id: newTenantId,
        role: newRole,
      });
      setNewEmail('');
      setNewDisplay('');
      setNewPassword('');
      pushToast({ tone: 'success', title: 'User created', message: newEmail.trim() });
      await load();
    } catch (err) {
      setError(errorMessage(err));
    }
  };

  const handleAssignPlatformRole = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!canWrite || !roleUserId) return;
    setError(null);
    const allowedNamespaces = roleNamespaces
      .split(',')
      .map((s) => s.trim())
      .filter(Boolean);
    try {
      await adminApi.setPlatformRole(roleUserId, {
        role: roleValue,
        allowed_namespaces: allowedNamespaces,
      });
      pushToast({ tone: 'success', title: 'Platform role updated', message: `${roleUserId} -> ${roleValue}` });
      await load();
    } catch (err) {
      setError(errorMessage(err));
    }
  };

  const handleRevokePlatformRole = async (userId: string) => {
    if (!canWrite) return;
    setError(null);
    try {
      await adminApi.revokePlatformRole(userId);
      pushToast({ tone: 'warning', title: 'Platform role revoked', message: userId });
      await load();
    } catch (err) {
      setError(errorMessage(err));
    }
  };

  const handleAssignMembership = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    if (!canWrite || !memberUserId || !memberTenantId) return;
    setError(null);
    try {
      await adminApi.assignMembership(memberTenantId, memberUserId, {
        user_id: memberUserId,
        role: memberRole,
      });
      pushToast({
        tone: 'success',
        title: 'Membership updated',
        message: `${memberUserId} -> ${memberTenantId} (${memberRole})`,
      });
      await load();
    } catch (err) {
      setError(errorMessage(err));
    }
  };

  const handleRemoveMembership = async (tenantId: string, userId: string) => {
    if (!canWrite) return;
    setError(null);
    try {
      await adminApi.removeMembership(tenantId, userId);
      pushToast({ tone: 'warning', title: 'Membership removed', message: `${tenantId}/${userId}` });
      await load();
    } catch (err) {
      setError(errorMessage(err));
    }
  };

  const handleRevokeSession = async (sessionId: string) => {
    if (!canWrite) return;
    setError(null);
    try {
      await adminApi.revokeSession(sessionId);
      pushToast({ tone: 'warning', title: 'Session revoked', message: sessionId });
      await load();
    } catch (err) {
      setError(errorMessage(err));
    }
  };

  const handleRevokeKey = async (key: AdminApiKeyDto) => {
    if (!canWrite) return;
    setError(null);
    try {
      await adminApi.revokeApiKey(key.id, key.tenant_id);
      pushToast({ tone: 'warning', title: 'Credential revoked', message: `${key.key_prefix} (${key.id})` });
      await load();
    } catch (err) {
      setError(errorMessage(err));
    }
  };

  return (
    <div className="admin-section-stack">
      <header className="admin-page-header">
        <div>
          <h1 className="admin-page-title">Users, Sessions, API Keys & Platform Roles</h1>
          <p className="admin-page-subtitle">
            0-second revocation controls across active accounts, server-tracked sessions, API keys, and platform RBAC bindings.
          </p>
        </div>
        <div className="admin-actions-row">
          <Select
            aria-label="Filter by tenant"
            value={tenantFilter}
            onChange={(e) => setTenantFilter(e.target.value)}
            options={[
              { value: '', label: 'All tenants' },
              ...tenants.map((t) => ({ value: t.id, label: t.id })),
            ]}
          />
          <Button type="button" size="sm" onClick={load} disabled={loading}>
            <RefreshCw size={14} aria-hidden="true" />
            <span>{loading ? 'Refreshing...' : 'Refresh'}</span>
          </Button>
        </div>
      </header>

      {error ? (
        <StatusBanner tone="danger" title="Identity action failed" role="alert">
          {error}
        </StatusBanner>
      ) : null}

      <Tabs
        ariaLabel="Identity governance views"
        activeId={tab}
        onChange={(id) => setTab(id as 'users' | 'sessions' | 'keys')}
        items={[
          { id: 'users', label: 'Users & Roles', count: users.length },
          { id: 'sessions', label: 'Sessions', count: sessions.length },
          { id: 'keys', label: 'API Keys & Device Tokens', count: apiKeys.length },
        ]}
      />

      {tab === 'users' ? (
        <div className="admin-section-stack">
          {canWrite ? (
            <div className="admin-grid-2">
              <Card title="Create User" description="Provision a tenant account">
                <form onSubmit={handleCreateUser} className="admin-form-grid">
                  <div className="form-row">
                    <label htmlFor="new-user-email" className="form-label">Email</label>
                    <input
                      id="new-user-email"
                      type="email"
                      className="text-input"
                      value={newEmail}
                      onChange={(e) => setNewEmail(e.target.value)}
                      required
                    />
                  </div>
                  <div className="form-row">
                    <label htmlFor="new-user-name" className="form-label">Display Name</label>
                    <input
                      id="new-user-name"
                      type="text"
                      className="text-input"
                      value={newDisplay}
                      onChange={(e) => setNewDisplay(e.target.value)}
                      required
                    />
                  </div>
                  <div className="form-row">
                    <label htmlFor="new-user-pw" className="form-label">Initial Password</label>
                    <input
                      id="new-user-pw"
                      type="password"
                      className="text-input"
                      value={newPassword}
                      onChange={(e) => setNewPassword(e.target.value)}
                      autoComplete="new-password"
                      required
                    />
                  </div>
                  <Select
                    label="Tenant"
                    value={newTenantId}
                    onChange={(e) => setNewTenantId(e.target.value)}
                    options={tenants.map((t) => ({ value: t.id, label: t.id }))}
                  />
                  <Select
                    label="Tenant Role"
                    value={newRole}
                    onChange={(e) => setNewRole(e.target.value)}
                    options={[
                      { value: 'viewer', label: 'viewer' },
                      { value: 'member', label: 'member' },
                      { value: 'admin', label: 'admin' },
                      { value: 'owner', label: 'owner' },
                    ]}
                  />
                  <Button type="submit" variant="primary">Create User</Button>
                </form>
              </Card>

              <Card
                title="Platform Roles & Memberships"
                description="Grant PlatformSuperadmin / PlatformOperator / PlatformAuditor or assign tenant memberships"
              >
                <div className="admin-section-stack">
                  <form onSubmit={handleAssignPlatformRole} className="admin-form-grid">
                    <Select
                      label="User"
                      value={roleUserId}
                      onChange={(e) => setRoleUserId(e.target.value)}
                      options={users.map((u) => ({ value: u.id, label: u.email }))}
                    />
                    <Select
                      label="Platform Role"
                      value={roleValue}
                      onChange={(e) => setRoleValue(e.target.value as PlatformRoleDto)}
                      options={[
                        { value: 'platform_superadmin', label: 'PlatformSuperadmin' },
                        { value: 'platform_operator', label: 'PlatformOperator' },
                        { value: 'platform_auditor', label: 'PlatformAuditor' },
                      ]}
                    />
                    <div className="form-row">
                      <label htmlFor="role-namespaces" className="form-label">Allowed Namespaces (CSV)</label>
                      <input
                        id="role-namespaces"
                        type="text"
                        className="text-input admin-mono"
                        value={roleNamespaces}
                        onChange={(e) => setRoleNamespaces(e.target.value)}
                        placeholder="agistack-alpha,agistack-beta"
                      />
                    </div>
                    <Button type="submit" variant="primary">Grant Platform Role</Button>
                  </form>

                  <form onSubmit={handleAssignMembership} className="admin-form-grid">
                    <Select
                      label="Membership User"
                      value={memberUserId}
                      onChange={(e) => setMemberUserId(e.target.value)}
                      options={users.map((u) => ({ value: u.id, label: u.email }))}
                    />
                    <Select
                      label="Target Tenant"
                      value={memberTenantId}
                      onChange={(e) => setMemberTenantId(e.target.value)}
                      options={tenants.map((t) => ({ value: t.id, label: t.id }))}
                    />
                    <Select
                      label="Role"
                      value={memberRole}
                      onChange={(e) => setMemberRole(e.target.value)}
                      options={[
                        { value: 'viewer', label: 'viewer' },
                        { value: 'member', label: 'member' },
                        { value: 'admin', label: 'admin' },
                        { value: 'owner', label: 'owner' },
                      ]}
                    />
                    <Button type="submit">Assign Membership</Button>
                  </form>
                </div>
              </Card>
            </div>
          ) : null}

          <Card title="Accounts" description={`${users.length} user(s)`}>
            {users.length === 0 ? (
              <EmptyState title="No users found" />
            ) : (
              <div className="admin-table-wrap" tabIndex={0} role="region" aria-label="Users table">
                <table className="admin-table">
                  <thead>
                    <tr>
                      <th>User</th>
                      <th>Status</th>
                      <th>Platform Role</th>
                      <th>Tenant Memberships</th>
                      <th>Actions</th>
                    </tr>
                  </thead>
                  <tbody>
                    {users.map((u) => (
                      <tr key={u.id}>
                        <td>
                          <div>{u.display_name}</div>
                          <div className="admin-mono admin-muted">{u.email}</div>
                        </td>
                        <td>
                          <Badge tone={u.is_active ? 'ok' : 'err'} caps>
                            {u.is_active ? 'active' : 'disabled'}
                          </Badge>
                        </td>
                        <td>
                          <PlatformRoleBadge role={u.platform_role} />
                        </td>
                        <td>
                          <div className="admin-badge-group">
                            {u.memberships.map((m) => (
                              <span key={`${m.tenant_id}:${m.user_id}`} className="admin-badge-group">
                                <Badge tone="neutral">
                                  {m.tenant_id}:{m.role}
                                </Badge>
                                {canWrite ? (
                                  <Button
                                    type="button"
                                    size="sm"
                                    variant="ghost"
                                    aria-label={`Remove ${u.email} from ${m.tenant_id}`}
                                    onClick={() => void handleRemoveMembership(m.tenant_id, u.id)}
                                  >
                                    Remove
                                  </Button>
                                ) : null}
                              </span>
                            ))}
                          </div>
                        </td>
                        <td>
                          <div className="admin-actions-row">
                            <Button
                              type="button"
                              size="sm"
                              variant={u.is_active ? 'danger' : 'primary'}
                              disabled={!canWrite}
                              onClick={() => void handleToggleUserActive(u)}
                            >
                              {u.is_active ? 'Disable User' : 'Enable User'}
                            </Button>
                            {u.platform_role ? (
                              <Button
                                type="button"
                                size="sm"
                                variant="danger"
                                disabled={!canWrite}
                                onClick={() => void handleRevokePlatformRole(u.id)}
                              >
                                Revoke Platform Role
                              </Button>
                            ) : null}
                          </div>
                        </td>
                      </tr>
                    ))}
                  </tbody>
                </table>
              </div>
            )}
          </Card>
        </div>
      ) : null}

      {tab === 'sessions' ? (
        <Card title="Server-Tracked Sessions" description="Immediate 0s revocation across Host HTTP, WS, SSE, and Admin API">
          {sessions.length === 0 ? (
            <EmptyState title="No sessions recorded" />
          ) : (
            <div className="admin-table-wrap" tabIndex={0} role="region" aria-label="Sessions table">
              <table className="admin-table">
                <thead>
                  <tr>
                    <th>Session ID</th>
                    <th>User</th>
                    <th>Tenant</th>
                    <th>State</th>
                    <th>Expires</th>
                    <th>Action</th>
                  </tr>
                </thead>
                <tbody>
                  {sessions.map((s) => (
                    <tr key={s.session_id}>
                      <td className="admin-mono">{s.session_id}</td>
                      <td className="admin-mono">{s.user_id}</td>
                      <td className="admin-mono">{s.tenant_id}</td>
                      <td>
                        <Badge tone={s.active ? 'ok' : 'err'} caps>
                          {s.active ? 'active' : 'revoked'}
                        </Badge>
                      </td>
                      <td className="admin-mono">{formatTimestamp(s.expires_at_ms)}</td>
                      <td>
                        <Button
                          type="button"
                          size="sm"
                          variant="danger"
                          disabled={!canWrite || !s.active}
                          onClick={() => void handleRevokeSession(s.session_id)}
                        >
                          Revoke Session
                        </Button>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )}
        </Card>
      ) : null}

      {tab === 'keys' ? (
        <Card title="API Keys & Device Tokens" description="Explicit active / expired / revoked credential status">
          {apiKeys.length === 0 ? (
            <EmptyState title="No API keys or device tokens found" />
          ) : (
            <div className="admin-table-wrap" tabIndex={0} role="region" aria-label="API keys table">
              <table className="admin-table">
                <thead>
                  <tr>
                    <th>Name & Prefix</th>
                    <th>Tenant</th>
                    <th>Kind / Role</th>
                    <th>Status</th>
                    <th>Expires</th>
                    <th>Action</th>
                  </tr>
                </thead>
                <tbody>
                  {apiKeys.map((k) => (
                    <tr key={k.id}>
                      <td>
                        <div>{k.name}</div>
                        <div className="admin-mono admin-muted">
                          {k.key_prefix} ({k.id})
                        </div>
                      </td>
                      <td className="admin-mono">{k.tenant_id}</td>
                      <td>
                        <Badge tone="neutral">{k.token_kind}</Badge>{' '}
                        <Badge tone="neutral">{k.role}</Badge>
                        {k.device_id ? <div className="admin-muted admin-mono">device: {k.device_id}</div> : null}
                      </td>
                      <td>
                        <ApiKeyStatusBadge status={k.status} />
                      </td>
                      <td className="admin-mono">{formatTimestamp(k.expires_at_ms)}</td>
                      <td>
                        <Button
                          type="button"
                          size="sm"
                          variant="danger"
                          disabled={!canWrite || k.status !== 'active'}
                          onClick={() => void handleRevokeKey(k)}
                        >
                          Revoke Key
                        </Button>
                      </td>
                    </tr>
                  ))}
                </tbody>
              </table>
            </div>
          )}
        </Card>
      ) : null}
    </div>
  );
}
