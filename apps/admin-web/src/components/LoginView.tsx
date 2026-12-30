import { useId, useState, type FormEvent } from 'react';
import { Eye, EyeOff, ShieldCheck } from 'lucide-react';
import { Button, StatusBanner } from '@agistack/ui-primitives';
import { useShallow } from 'zustand/react/shallow';

import { adminApi } from '@/api/adminApi';
import { useAdminStore } from '@/store/adminStore';
import { errorMessage } from '@/utils/format';

export function LoginView() {
  const { setSession } = useAdminStore(useShallow((s) => ({ setSession: s.setSession })));
  const emailId = useId();
  const passwordId = useId();
  const tenantIdField = useId();

  const [email, setEmail] = useState('');
  const [password, setPassword] = useState('');
  const [tenantId, setTenantId] = useState('');
  const [showPassword, setShowPassword] = useState(false);
  const [submitting, setSubmitting] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const handleSubmit = async (event: FormEvent<HTMLFormElement>) => {
    event.preventDefault();
    setSubmitting(true);
    setError(null);
    try {
      const resp = await adminApi.login({
        email: email.trim(),
        password,
        tenant_id: tenantId.trim() ? tenantId.trim() : null,
      });
      setSession(resp.access_token, resp.principal);
    } catch (err) {
      setError(errorMessage(err));
    } finally {
      setSubmitting(false);
    }
  };

  return (
    <main className="admin-login-page">
      <section className="admin-login-card" aria-labelledby="admin-login-heading">
        <div className="admin-brand">
          <div className="admin-brand-title" id="admin-login-heading">
            <ShieldCheck size={20} aria-hidden="true" />
            <span>AGI Stack SaaS Admin Portal</span>
          </div>
          <span className="admin-brand-sub">
            Platform governance sign-in (PlatformSuperadmin, PlatformOperator, PlatformAuditor)
          </span>
        </div>

        {error ? (
          <StatusBanner tone="danger" title="Authentication failed" role="alert">
            {error}
          </StatusBanner>
        ) : null}

        <form onSubmit={handleSubmit} method="post" className="admin-section-stack">
          <div className="form-row">
            <label htmlFor={emailId} className="form-label">
              Admin Email
            </label>
            <input
              id={emailId}
              name="email"
              type="email"
              className="text-input"
              value={email}
              onChange={(e) => {
                setEmail(e.target.value);
                if (error) setError(null);
              }}
              autoComplete="username"
              autoCorrect="off"
              autoCapitalize="none"
              spellCheck={false}
              required
              disabled={submitting}
              placeholder="superadmin@agistack.test"
            />
          </div>

          <div className="form-row">
            <label htmlFor={passwordId} className="form-label">
              Password
            </label>
            <div className="admin-password-wrap">
              <input
                id={passwordId}
                name="password"
                type={showPassword ? 'text' : 'password'}
                className="text-input"
                value={password}
                onChange={(e) => {
                  setPassword(e.target.value);
                  if (error) setError(null);
                }}
                autoComplete="current-password"
                required
                disabled={submitting}
              />
              <Button
                type="button"
                variant="ghost"
                aria-pressed={showPassword}
                aria-label={showPassword ? 'Hide password' : 'Show password'}
                onClick={() => setShowPassword((prev) => !prev)}
              >
                {showPassword ? <EyeOff size={16} aria-hidden="true" /> : <Eye size={16} aria-hidden="true" />}
              </Button>
            </div>
          </div>

          <div className="form-row">
            <label htmlFor={tenantIdField} className="form-label">
              Tenant Scope (Optional)
            </label>
            <input
              id={tenantIdField}
              name="tenant_id"
              type="text"
              className="text-input admin-mono"
              value={tenantId}
              onChange={(e) => setTenantId(e.target.value)}
              autoCorrect="off"
              autoCapitalize="none"
              spellCheck={false}
              disabled={submitting}
              placeholder="Leave blank for default home tenant"
            />
          </div>

          <Button type="submit" variant="primary" disabled={submitting}>
            {submitting ? 'Signing in...' : 'Sign in to Admin Portal'}
          </Button>
        </form>
      </section>
    </main>
  );
}
