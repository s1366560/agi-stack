import type { AdminApiKeyStatus } from '@agistack/admin-contracts/generated/AdminApiKeyStatus';
import type { AdminTenantStatus } from '@agistack/admin-contracts/generated/AdminTenantStatus';
import type { FreshnessState } from '@agistack/admin-contracts/generated/FreshnessState';
import type { PlatformAuditOutcome } from '@agistack/admin-contracts/generated/PlatformAuditOutcome';
import type { PlatformRoleDto } from '@agistack/admin-contracts/generated/PlatformRoleDto';
import type { QuotaMeteringSupport } from '@agistack/admin-contracts/generated/QuotaMeteringSupport';
import type { SandboxAttributionStatus } from '@agistack/admin-contracts/generated/SandboxAttributionStatus';
import type { BadgeTone } from '@agistack/ui-primitives';

export function formatTimestamp(ms: number | null | undefined): string {
  if (ms === null || ms === undefined || !Number.isFinite(ms) || ms <= 0) {
    return '-';
  }
  return new Date(ms).toISOString().replace('T', ' ').replace(/\.\d+Z$/, ' UTC');
}

export function formatNumber(value: number | bigint | null | undefined): string {
  if (value === null || value === undefined) return 'Unbounded';
  if (typeof value === 'bigint') return value.toString();
  return value.toLocaleString('en-US');
}

export function formatBytes(bytes: number | null | undefined): string {
  if (bytes === null || bytes === undefined) return '-';
  if (bytes < 1024) return `${bytes} B`;
  const units = ['KB', 'MB', 'GB', 'TB'];
  let n = bytes / 1024;
  let idx = 0;
  while (n >= 1024 && idx < units.length - 1) {
    n /= 1024;
    idx += 1;
  }
  return `${n.toFixed(1)} ${units[idx]}`;
}

export function generateIdempotencyKey(prefix: string): string {
  const random =
    typeof crypto !== 'undefined' && typeof crypto.randomUUID === 'function'
      ? crypto.randomUUID().slice(0, 12)
      : `${Date.now().toString(36)}-${Math.random().toString(36).slice(2, 8)}`;
  return `${prefix}-${random}`;
}

export function freshnessTone(state: FreshnessState): BadgeTone {
  switch (state) {
    case 'fresh':
      return 'ok';
    case 'stale':
      return 'warn';
    case 'unknown':
      return 'neutral';
  }
}

export function meteringTone(support: QuotaMeteringSupport): BadgeTone {
  switch (support) {
    case 'authoritative':
      return 'ok';
    case 'estimated':
      return 'warn';
    case 'unsupported':
      return 'err';
  }
}

export function apiKeyStatusTone(status: AdminApiKeyStatus): BadgeTone {
  switch (status) {
    case 'active':
      return 'ok';
    case 'expired':
      return 'warn';
    case 'revoked':
      return 'err';
  }
}

export function tenantStatusTone(status: AdminTenantStatus): BadgeTone {
  switch (status) {
    case 'active':
      return 'ok';
    case 'suspended':
      return 'warn';
    case 'deprovisioning':
      return 'err';
  }
}

export function attributionTone(status: SandboxAttributionStatus): BadgeTone {
  switch (status) {
    case 'attributed':
      return 'ok';
    case 'orphan':
      return 'warn';
    case 'drift':
      return 'err';
  }
}

export function auditOutcomeTone(outcome: PlatformAuditOutcome): BadgeTone {
  switch (outcome) {
    case 'allowed':
      return 'ok';
    case 'denied':
      return 'warn';
    case 'failed':
      return 'err';
  }
}

export function roleLabel(role: PlatformRoleDto | null | undefined): string {
  switch (role) {
    case 'platform_superadmin':
      return 'PlatformSuperadmin';
    case 'platform_operator':
      return 'PlatformOperator';
    case 'platform_auditor':
      return 'PlatformAuditor';
    default:
      return 'No Platform Role';
  }
}

export function roleTone(role: PlatformRoleDto | null | undefined): BadgeTone {
  switch (role) {
    case 'platform_superadmin':
      return 'violet';
    case 'platform_operator':
      return 'neutral';
    case 'platform_auditor':
      return 'ok';
    default:
      return 'err';
  }
}

export function errorMessage(err: unknown): string {
  if (err instanceof Error) return err.message;
  return String(err);
}
