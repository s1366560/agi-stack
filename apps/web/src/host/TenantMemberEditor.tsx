import { ConfirmDialog } from '@agistack/ui-primitives';
import { useEffect, useRef, useState } from 'react';
import type { MembershipDto } from '@/generated/MembershipDto';
import type { PrincipalDto } from '@/generated/PrincipalDto';
import type { TenantDto } from '@/generated/TenantDto';
import type { UserDto } from '@/generated/UserDto';
import { useI18n } from '@/i18n/localeRuntime';
import { hostApiClient } from '@/services/hostApiClient';
import { HttpError } from '@/services/httpBase';

export function TenantMemberEditor({ principal, tenant, members, users, refresh }: {
  principal: PrincipalDto | null;
  tenant: TenantDto;
  members: MembershipDto[];
  users?: UserDto[];
  refresh: () => Promise<unknown>;
}) {
  const {t} = useI18n();
  const [query, setQuery] = useState('');
  const [selected, setSelected] = useState('');
  const [role, setRole] = useState('member');
  const [confirm, setConfirm] = useState(false);
  const [busy, setBusy] = useState(false);
  const [receipt, setReceipt] = useState<'saved'|'denied'|'unknown'>();
  const pending = useRef(false);
  const active = useRef(false);
  useEffect(() => {
    active.current = true;
    return () => { active.current = false; };
  }, []);
  const platform = principal?.role === 'superadmin' || ['system','local_ipc'].includes(principal?.auth_method ?? '');
  const owner = platform || principal?.role === 'owner';
  const roles = new Map(members.filter(m => m.tenant_id === tenant.id).map(m => [m.user_id,m.role]));
  const allowed = (id: string) => platform || (principal?.tenant_id === tenant.id && roles.has(id)
    && roles.get(id) !== 'superadmin' && (owner || roles.get(id) !== 'owner'));
  const label = (user: UserDto) => [user.display_name,user.email,user.id].filter(Boolean).join(' · ');
  const search = query.trim().toLowerCase();
  const matches = users?.filter(u => allowed(u.id) && label(u).toLowerCase().includes(search)) ?? [];
  const chosen = matches.find(u => u.id === selected);
  const id = users ? chosen?.id : query.trim();
  const valid = !!id && allowed(id) && (role !== 'owner' || owner);
  const description = t('security.roleSummary', {
    tenant: tenant.name + ' (' + tenant.id + ')', user: chosen ? label(chosen) : id ?? '',
    role: t('security.role.' + role),
  });

  function edit(value: string) {
    setQuery(value);
    setSelected('');
    setReceipt(undefined);
    setConfirm(false);
  }
  async function apply(checkOnly = false) {
    if (!valid || !id || pending.current) return;
    pending.current = true;
    setBusy(true);
    setConfirm(false);
    const matchesTarget = (m: MembershipDto) => m.tenant_id === tenant.id && m.user_id === id && m.role === role;
    try {
      let saved = false;
      if (!checkOnly) {
        try {
          saved = matchesTarget(await hostApiClient.assignTenantMembership(tenant.id,{user_id:id,role}));
        } catch (error) {
          if (error instanceof HttpError && [400,401,403,404,422].includes(error.status)) {
            setReceipt('denied');
            return;
          }
        }
      }
      if (!saved) saved = (await hostApiClient.listTenantMembers(tenant.id)).some(matchesTarget);
      if (!active.current) return;
      if (saved) {
        edit('');
        setRole('member');
        setReceipt('saved');
        await refresh();
      } else setReceipt('unknown');
    } catch {
      setReceipt('unknown');
    } finally {
      setBusy(false);
      pending.current = false;
    }
  }
  return <form onSubmit={e => { e.preventDefault(); if (valid && !busy && receipt !== 'unknown') setConfirm(true); }}>
    <fieldset disabled={busy} style={{border:0,padding:0,margin:'6px 0'}}>
      <div style={{display:'flex',gap:8,flexWrap:'wrap'}}>
        <input className="text-input" type={users ? 'search' : 'text'} value={query}
          aria-label={t(users ? 'security.memberSearch' : 'security.memberUserId')}
          placeholder={t(users ? 'security.memberSearch' : 'security.memberUserId')}
          onChange={e => edit(e.target.value)}/>
        <select className="select-input" aria-label={t('security.memberRole')} value={role}
          onChange={e => {setRole(e.target.value); setReceipt(undefined); setConfirm(false);}}>
          {['member','viewer','admin',...(owner ? ['owner'] : [])].map(r =>
            <option key={r} value={r}>{t('security.role.' + r)}</option>)}
        </select>
        <button className="btn sm" type="submit" disabled={!valid || receipt === 'unknown'}>{t('security.assignRole')}</button>
      </div>
      {!users && <small>{t('security.idOnly')}</small>}
      {users && !chosen && (search ? matches.length ? <div style={{display:'grid', gap:4}}>
        {matches.slice(0,8).map(user => <button key={user.id} type="button" className="btn ghost sm"
          onClick={() => {setSelected(user.id); setReceipt(undefined);}}>{label(user)}</button>)}
        {matches.length>8 && <small>{t('security.narrow')}</small>}
      </div> : <small>{t('security.noMembers')}</small> : <small>{t('security.pickMember')}</small>)}
      {!users && id && !valid && <small>{t('security.noMembers')}</small>}
      {valid && <div>{description}</div>}
      {receipt && <div role="status">{t('security.role.' + receipt)}</div>}
      {receipt === 'unknown' && <button className="btn sm" type="button" onClick={() => void apply(true)}>
        {t('security.checkRole')}</button>}
    </fieldset>
    {confirm && valid && <ConfirmDialog open title={t('security.assignRole')} description={description}
      confirmLabel={t('security.confirmRole')} cancelLabel={t('common.cancel')}
      onCancel={() => setConfirm(false)} onConfirm={() => void apply()}/>}
  </form>;
}
