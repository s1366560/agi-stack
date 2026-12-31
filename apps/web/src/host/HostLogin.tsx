import { useEffect, useLayoutEffect, useRef, useState, type FormEvent } from 'react';
import { ChevronDown, Layers } from 'lucide-react';
import type { AuthOrganizationChoice } from '@/generated/AuthOrganizationChoice';
import { useI18n } from '@/i18n/localeRuntime';
import { hostApiClient } from '@/services/hostApiClient';
import { HttpError } from '@/services/httpBase';

type Issue =
  | 'failed'
  | 'network'
  | 'online'
  | 'service'
  | 'sessionRejected'
  | 'rateLimited'
  | 'tenantSuspended';

function organizationChoice(error: unknown): AuthOrganizationChoice | undefined {
  if (!(error instanceof HttpError) || error.status !== 409) return;
  try {
    const body = JSON.parse(error.bodyText);
    const options: AuthOrganizationChoice['organizations'] = body?.organizations;
    if (!Array.isArray(options) || options.length < 2 || !options.every(org =>
      typeof org?.id === 'string' && org.id.trim() && typeof org.name === 'string' && org.name.trim()
    ) || new Set(options.map(org => org.id)).size !== options.length) return;
    return { organizations: options };
  } catch {
    return;
  }
}

function issueFor(error: unknown): Issue {
  if (error instanceof HttpError) {
    if (error.status === 429 || error.code === 'rate_limited') return 'rateLimited';
    if (error.code === 'tenant_suspended') return 'tenantSuspended';
    return [400, 401, 403].includes(error.status) ? 'failed' : 'service';
  }
  if (error instanceof TypeError || (error instanceof DOMException &&
      ['TimeoutError','NetworkError','AbortError'].includes(error.name))) return 'network';
  return 'service';
}

export function HostLogin({sessionRejected, onSignedIn}: {
  sessionRejected: boolean;
  onSignedIn: (token: string) => void;
}) {
  const {t, locale, locales, setLocale} = useI18n();
  const [manual, setManual] = useState(false);
  const [typedId, setTypedId] = useState('');
  const [choice, setChoice] = useState<AuthOrganizationChoice>();
  const [selected, setSelected] = useState('');
  const [busy, setBusy] = useState(false);
  const [issue, setIssue] = useState<Issue | undefined>(sessionRejected ? 'sessionRejected' : undefined);
  const inFlight = useRef(false);
  const focusEmail = useRef(false);
  const email = useRef<HTMLInputElement>(null);
  const password = useRef<HTMLInputElement>(null);
  const selector = useRef<HTMLSelectElement>(null);
  const manualId = useRef<HTMLInputElement>(null);
  const retry = issue === 'network' || issue === 'online' || issue === 'service' || issue === 'rateLimited';
  const currentLocaleIndex = locales.findIndex((item) => item.id === locale);
  const nextLocale = locales.length > 0
    ? locales[(currentLocaleIndex + 1 + locales.length) % locales.length]
    : undefined;

  useEffect(() => {
    const online = () => setIssue(previous => previous === 'network' ? 'online' : previous);
    window.addEventListener('online', online);
    return () => window.removeEventListener('online', online);
  }, []);
  useEffect(() => { if (choice) selector.current?.focus(); }, [choice]);
  useEffect(() => { if (manual) manualId.current?.focus(); }, [manual]);
  useLayoutEffect(() => {
    // Wait for React to remove the picker and restore the editable fields.
    if (choice || busy) return;
    if (focusEmail.current) {
      focusEmail.current = false;
      email.current?.focus();
    } else if (issue === 'failed') {
      password.current?.focus();
    }
  }, [choice, issue, busy]);

  function resetChoice() {
    setChoice(undefined);
    setSelected('');
    setIssue(undefined);
  }

  async function signIn(event: FormEvent<HTMLFormElement>) {
    event.preventDefault();
    const form = event.currentTarget;
    if (inFlight.current || (choice && !selected)) return;
    inFlight.current = true;
    setBusy(true);
    setIssue(undefined);
    const tenant = choice ? selected : manual ? typedId.trim() || null : null;
    try {
      const response = await hostApiClient.login({
        email: email.current!.value.trim(),
        password: password.current!.value,
        tenant_id: tenant,
      });
      if (!form.isConnected) return;
      if (!response?.token || (tenant && response.tenant_id !== tenant.toLowerCase())) throw new Error();
      password.current!.value = '';
      onSignedIn(response.token);
    } catch (error) {
      if (!form.isConnected) return;
      const organizations = !tenant && organizationChoice(error);
      if (organizations) {
        setChoice(organizations);
        setSelected('');
        setManual(false);
      } else {
        const failure = issueFor(error);
        if (failure === 'failed') {
          resetChoice();
          password.current!.value = '';
        }
        setIssue(failure);
      }
    } finally {
      inFlight.current = false;
      if (form.isConnected) setBusy(false);
    }
  }

  return (
    <form className="host-login" data-testid="host-login" onSubmit={signIn}
      autoComplete="on" aria-busy={busy}>
      <header>
        <Layers size={18} aria-hidden/> AGI Stack
        {nextLocale && <button type="button" className="btn ghost sm"
          title={t('auth.languageSwitch')}
          onClick={() => setLocale(nextLocale.id)}>
          {nextLocale.nativeLabel ?? nextLocale.label}
        </button>}
      </header>
      <h1>{t('auth.title')}</h1>
      <label>
        {t('auth.email')}
        <input ref={email} data-testid="host-login-email" className="text-input"
          name="email" autoComplete="username" type="email" required readOnly={busy || !!choice} autoCapitalize="none" />
      </label>
      <label hidden={!!choice}>
        {t('auth.password')}
        <input ref={password} data-testid="host-login-password" className="text-input"
          name="password" type="password" required readOnly={busy || !!choice} autoComplete="current-password" />
      </label>
      {choice ? <>
        <label>
          {t('auth.chooseTenant')}
          <select className="text-input" ref={selector} value={selected} required disabled={busy}
            onChange={e => setSelected(e.target.value)}>
            <option value="" disabled>{t('auth.selectTenant')}</option>
            {choice.organizations.map(({id,name}) =>
              <option key={id} value={id}>{choice.organizations.some(o => o.name === name && o.id !== id)
                ? name + ' (' + id + ')' : name}</option>)}
          </select>
        </label>
        <button type="button" className="btn ghost sm host-account" disabled={busy}
          onClick={() => {
            focusEmail.current = true;
            password.current!.value = '';
            setTypedId('');
            resetChoice();
          }}>
          {t('auth.changeAccount')}
        </button>
      </> : <div className="host-organization">
        <button type="button" className="btn ghost sm host-account" aria-expanded={manual}
          aria-controls="login-organization" disabled={busy} onClick={() => setManual(!manual)}>
          <ChevronDown size={14} aria-hidden/>{t('auth.useTenant')}
        </button>
        <div id="login-organization" hidden={!manual}>
          {manual && <label>
            {t('auth.tenant')}
            <input ref={manualId} data-testid="host-login-tenant" className="text-input" name="tenant"
              value={typedId} onChange={event => setTypedId(event.target.value)}
              readOnly={busy} autoCapitalize="none" aria-describedby="login-organization-help" />
            <small id="login-organization-help">{t('auth.tenantHelp')}</small>
          </label>}
        </div>
      </div>}
      {issue && <p role="alert" className={issue === 'online' ? 'host-online' : ''}>{t(`auth.${issue}`)}</p>}
      <button data-testid="host-login-submit" className="btn primary" type="submit"
        disabled={busy || (!!choice && !selected)}>
        {busy ? t('auth.signingIn') : retry ? t('auth.retry') : t('auth.signIn')}
      </button>
      <small>{t('auth.temporary')}</small>
    </form>
  );
}
