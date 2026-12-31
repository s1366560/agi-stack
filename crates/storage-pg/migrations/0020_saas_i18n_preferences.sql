-- Multi-tenant & per-user SaaS internationalization (locale & timezone) preferences.
-- Strictly expand-only nullable columns for zero-downtime rolling upgrades.

ALTER TABLE tenants
    ADD COLUMN IF NOT EXISTS default_locale TEXT,
    ADD COLUMN IF NOT EXISTS default_timezone TEXT;

ALTER TABLE users
    ADD COLUMN IF NOT EXISTS preferred_locale TEXT,
    ADD COLUMN IF NOT EXISTS preferred_timezone TEXT;
