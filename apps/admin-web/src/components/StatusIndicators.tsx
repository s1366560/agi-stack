import type { AdminApiKeyStatus } from '@agistack/admin-contracts/generated/AdminApiKeyStatus';
import type { AdminTenantStatus } from '@agistack/admin-contracts/generated/AdminTenantStatus';
import type { FreshnessState } from '@agistack/admin-contracts/generated/FreshnessState';
import type { PlatformAuditOutcome } from '@agistack/admin-contracts/generated/PlatformAuditOutcome';
import type { PlatformRoleDto } from '@agistack/admin-contracts/generated/PlatformRoleDto';
import type { QuotaMeteringSupport } from '@agistack/admin-contracts/generated/QuotaMeteringSupport';
import type { SandboxAttributionStatus } from '@agistack/admin-contracts/generated/SandboxAttributionStatus';
import { Badge } from '@agistack/ui-primitives';

import {
  apiKeyStatusTone,
  attributionTone,
  auditOutcomeTone,
  freshnessTone,
  meteringTone,
  roleLabel,
  roleTone,
  tenantStatusTone,
} from '@/utils/format';

export function FreshnessBadge({
  state,
  label,
}: {
  state: FreshnessState;
  label?: string;
}) {
  return (
    <Badge tone={freshnessTone(state)} caps>
      {label ? `${label}: ${state}` : state}
    </Badge>
  );
}

export function MeteringSupportBadge({ support }: { support: QuotaMeteringSupport }) {
  return (
    <Badge tone={meteringTone(support)} caps>
      {support}
    </Badge>
  );
}

export function ApiKeyStatusBadge({ status }: { status: AdminApiKeyStatus }) {
  return (
    <Badge tone={apiKeyStatusTone(status)} caps>
      {status}
    </Badge>
  );
}

export function TenantStatusBadge({ status }: { status: AdminTenantStatus }) {
  return (
    <Badge tone={tenantStatusTone(status)} caps>
      {status}
    </Badge>
  );
}

export function AttributionBadge({ status }: { status: SandboxAttributionStatus }) {
  return (
    <Badge tone={attributionTone(status)} caps>
      {status}
    </Badge>
  );
}

export function AuditOutcomeBadge({ outcome }: { outcome: PlatformAuditOutcome }) {
  return (
    <Badge tone={auditOutcomeTone(outcome)} caps>
      {outcome}
    </Badge>
  );
}

export function PlatformRoleBadge({ role }: { role: PlatformRoleDto | null | undefined }) {
  return <Badge tone={roleTone(role)}>{roleLabel(role)}</Badge>;
}
