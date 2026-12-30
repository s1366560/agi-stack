-- SaaS governance hardening (PR-2A):
-- 1. Plaintext tenant_id attribution on client_ui_leases for accurate per-tenant UI lease quota metering
-- 2. Strict CHECK constraint on tenants.status ('active', 'suspended', 'deprovisioning')
-- 3. Durable single-use redemption ledger for double-confirmation tokens (jti + idempotency_key)
-- 4. Retention indexes for periodic background pruning of expired sessions and terminal reservations

ALTER TABLE client_ui_leases
    ADD COLUMN IF NOT EXISTS tenant_id TEXT;

CREATE INDEX IF NOT EXISTS idx_client_ui_leases_tenant_expires
    ON client_ui_leases (tenant_id, expires_at_ms)
    WHERE tenant_id IS NOT NULL;

DO $$
BEGIN
    IF NOT EXISTS (
        SELECT 1 FROM pg_constraint
        WHERE conname = 'tenants_status_check'
          AND conrelid = 'tenants'::regclass
    ) THEN
        ALTER TABLE tenants
            ADD CONSTRAINT tenants_status_check
            CHECK (status IN ('active', 'suspended', 'deprovisioning'));
    END IF;
END $$;

CREATE TABLE IF NOT EXISTS confirm_token_redemptions (
    jti TEXT PRIMARY KEY,
    idempotency_key TEXT NOT NULL UNIQUE,
    action TEXT NOT NULL,
    actor_user_id TEXT NOT NULL,
    consumed_at_ms BIGINT NOT NULL,
    expires_at_ms BIGINT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_confirm_token_redemptions_expires
    ON confirm_token_redemptions (expires_at_ms);

CREATE INDEX IF NOT EXISTS idx_user_sessions_expires
    ON user_sessions (expires_at_ms);

CREATE INDEX IF NOT EXISTS idx_quota_reservations_terminal_updated
    ON quota_reservations (updated_at_ms)
    WHERE state <> 'active';
