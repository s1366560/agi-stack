import type { AdminApiKeyStatus } from '@agistack/admin-contracts/generated/AdminApiKeyStatus';
import type { AdminTenantStatus } from '@agistack/admin-contracts/generated/AdminTenantStatus';
import type { FreshnessState } from '@agistack/admin-contracts/generated/FreshnessState';
import type { PlatformAuditOutcome } from '@agistack/admin-contracts/generated/PlatformAuditOutcome';
import type { PlatformRoleDto } from '@agistack/admin-contracts/generated/PlatformRoleDto';
import type { QuotaMeteringSupport } from '@agistack/admin-contracts/generated/QuotaMeteringSupport';
import type { SandboxAttributionStatus } from '@agistack/admin-contracts/generated/SandboxAttributionStatus';
import { Badge } from '@agistack/ui-primitives';

import { useAdminI18n } from '@/i18n';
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
  const { t } = useAdminI18n();
  const stateText = t(`common:freshness.${state}`);
  return (
    <Badge tone={freshnessTone(state)} caps>
      {label ? `${label}: ${stateText}` : stateText}
    </Badge>
  );
}

export function MeteringSupportBadge({ support }: { support: QuotaMeteringSupport }) {
  const { t } = useAdminI18n();
  return (
    <Badge tone={meteringTone(support)} caps>
      {t(`common:metering.${support}`)}
    </Badge>
  );
}

export function ApiKeyStatusBadge({ status }: { status: AdminApiKeyStatus }) {
  const { t } = useAdminI18n();
  return (
    <Badge tone={apiKeyStatusTone(status)} caps>
      {t(`common:apiKeyStatus.${status}`)}
    </Badge>
  );
}

export function TenantStatusBadge({ status }: { status: AdminTenantStatus }) {
  const { t } = useAdminI18n();
  return (
    <Badge tone={tenantStatusTone(status)} caps>
      {t(`common:tenantStatus.${status}`)}
    </Badge>
  );
}

export function AttributionBadge({ status }: { status: SandboxAttributionStatus }) {
  const { t } = useAdminI18n();
  return (
    <Badge tone={attributionTone(status)} caps>
      {t(`common:attribution.${status}`)}
    </Badge>
  );
}

export function AuditOutcomeBadge({ outcome }: { outcome: PlatformAuditOutcome }) {
  const { t } = useAdminI18n();
  return (
    <Badge tone={auditOutcomeTone(outcome)} caps>
      {t(`common:auditOutcome.${outcome}`)}
    </Badge>
  );
}

export function PlatformRoleBadge({ role }: { role: PlatformRoleDto | null | undefined }) {
  useAdminI18n();
  return <Badge tone={roleTone(role)}>{roleLabel(role)}</Badge>;
}
