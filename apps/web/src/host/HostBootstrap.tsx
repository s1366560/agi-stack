import { Fragment, useEffect, useRef, useState } from 'react';
import { HostLogin } from './HostLogin';

import { useI18n } from '@/i18n/localeRuntime';
import { restoreStage } from './restoreStage';
import { hostApiClient } from '@/services/hostApiClient';
import { bindHostPrincipal, HttpError, retryIdentity, setHostAuthToken, verifiedPrincipal } from '@/services/httpBase';

import type { HealthResponse } from '@/generated/HealthResponse';
import type { PrincipalDto } from '@/generated/PrincipalDto';
import type { UiAssemblyDto } from '@/generated/UiAssemblyDto';

import './HostBootstrap.css';

export interface HostSession {
  health: HealthResponse | null;
  principal: PrincipalDto | null;
  initialAssembly: UiAssemblyDto;
}

type Bootstrap = HostSession | 'loading' | 'login' | 'unavailable';

type Stage = 'service' | 'identity' | 'plugins';
type Progress = Partial<Record<Stage, boolean>>;

async function loadSession(report: (stage: Stage, ok: boolean) => void): Promise<Bootstrap> {
  async function observe<T>(stage: Stage, request: Promise<T>) {
    try {
      const response = await restoreStage(stage, request);
      report(stage, true);
      return response;
    } catch (error) {
      report(stage, false);
      throw error;
    }
  }
  const [health, principal, assembly] = await Promise.allSettled([
    observe('service', hostApiClient.getHealth()),
    observe('identity', hostApiClient.getPrincipal()),
    observe('plugins', hostApiClient.getUiAssembly()),
  ]);
  const info = health.status === 'fulfilled' ? health.value : null;
  if ([principal, assembly].some(result => result.status === 'rejected' &&
    result.reason instanceof HttpError && result.reason.status === 401)) {
    // Desktop authority must always come from the native IPC boundary.
    return window.agistackDesktop || info?.profile === 'desktop' ? 'unavailable' : 'login';
  }
  if (assembly.status === 'rejected' || principal.status === 'rejected' ||
      !principal.value?.tenant_id || !principal.value.user_id) return 'unavailable';
  return {
    health: info,
    principal: principal.value,
    initialAssembly: assembly.value,
  };
}

/** Mount plugin providers only after the initial Host assembly succeeds. */
export function HostBootstrap({ children }: {
  children: (session: HostSession) => React.JSX.Element;
}): React.JSX.Element {
  const { t, locale } = useI18n();
  const [session, setSession] = useState<Bootstrap>('loading');
  const [progress, setProgress] = useState<Progress>({});
  const authenticating = useRef(false);
  const [stalled, setStalled] = useState(false);
  const [failed, setFailed] = useState(false);

  useEffect(() => {
    const login = () => {
      setFailed(authenticating.current);
      authenticating.current = false;
      setSession(window.agistackDesktop ? 'unavailable' : 'login');
    };
    const refresh = () => {
      const principal = verifiedPrincipal();
      if (principal) setSession(prev => typeof prev === 'string' ? prev : { ...prev, principal });
    };
    window.addEventListener('agistack:identity-ok', refresh);
    window.addEventListener('agistack:login-required', login);
    window.addEventListener('agistack:auth-denied', retryIdentity);
    return () => {
      window.removeEventListener('agistack:identity-ok', refresh);
      window.removeEventListener('agistack:login-required', login);
      window.removeEventListener('agistack:auth-denied', retryIdentity);
    };
  }, []);

  useEffect(() => {
    if (session !== 'loading') return;
    let cancelled = false;
    setProgress({});
    setStalled(false);
    const timeout = setTimeout(() => {
      cancelled = true;
      setStalled(true);
      setSession('unavailable');
    }, 30000);
    void loadSession((stage, ok) => {
      if (!cancelled) setProgress(prev => ({ ...prev, [stage]: ok }));
    }).then(value => {
      clearTimeout(timeout);
      if (cancelled) return;
      if (value === 'login') {
        setHostAuthToken(null);
        setFailed(authenticating.current);
      }
      authenticating.current = false;
      if (typeof value !== 'string' && value.principal) bindHostPrincipal(value.principal);
      setSession(value);
    });
    return () => { cancelled = true; clearTimeout(timeout); };
  }, [session]);

  if (typeof session !== 'string') {
    const p = session.principal;
    const owner = p?.tenant_id && p.user_id ? JSON.stringify([p.tenant_id, p.user_id, p.project_id ?? 'default']) : '';
    return <Fragment key={owner}>{children(session)}</Fragment>;
  }

  const zh = locale === 'zh-CN';
  const stages: Record<Stage, string> = zh
    ? { service: '本地或云端服务', identity: '身份验证', plugins: '插件列表' }
    : { service: 'Service', identity: 'Identity', plugins: 'Plugins' };
  return (
    <main className="host-bootstrap">
      {session !== 'login' && <section className="host-login" role="status">
        <h1>{zh ? '正在恢复 AGI Stack' : 'Restoring AGI Stack'}</h1>
        {(Object.keys(stages) as Stage[]).map(stage => (
          <div className="host-stage" key={stage}>
            <span>{stages[stage]}</span>
            <span>{progress[stage] === true ? (zh ? '已就绪' : 'Ready')
              : progress[stage] === false ? (zh ? '未就绪' : 'Unavailable')
              : stalled ? (zh ? '超时' : 'Timed out') : t('common.loading')}</span>
          </div>
        ))}
        {session === 'unavailable' && <>
          <p role="alert">{stalled ? (locale === 'zh-CN' ? '恢复登录或插件列表超时' : 'Session or plugin recovery timed out') : t('auth.loadFailed')}</p>
          {window.agistackDesktop?.startupRecovery && <button type="button" className="btn"
            onClick={() => void window.agistackDesktop?.startupRecovery?.()}>
            {locale === 'zh-CN' ? '安全模式与诊断' : 'Safe mode and diagnostics'}</button>}
          <button className="btn primary" type="button" onClick={() => setSession('loading')}>
            {t('auth.retry')}
          </button>
        </>}
      </section>}
      {session === 'login' && <HostLogin sessionRejected={failed} onSignedIn={token => {
        setHostAuthToken(token);
        authenticating.current = true;
        setSession('loading');
      }} />}
    </main>
  );
}
