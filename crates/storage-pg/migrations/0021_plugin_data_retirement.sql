-- Plugin KV and the encrypted Vault are shared across projects and profiles.
-- Keep the generation after explicit deletion to fence late replica writes.
CREATE TABLE IF NOT EXISTS plugin_data_retirements (
    plugin_id TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    profile_name TEXT NOT NULL,
    generation TEXT NOT NULL DEFAULT gen_random_uuid()::text,
    version TEXT NOT NULL,
    signer_key_id TEXT,
    data_write BIGINT NOT NULL CHECK (data_write > 0),
    desired_revision BIGINT NOT NULL CHECK (desired_revision > 0),
    purged BOOLEAN NOT NULL DEFAULT FALSE
);

CREATE INDEX IF NOT EXISTS idx_plugin_data_retirements_scope
    ON plugin_data_retirements (project_id, profile_name) WHERE NOT purged;

-- When another profile still uses this plugin, fence only the departing
-- profile's hashed configuration slots. No credentials are stored here.
CREATE TABLE IF NOT EXISTS plugin_retired_secret_slots (
    record_key TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    profile_name TEXT NOT NULL,
    plugin_id TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_plugin_retired_secret_slots_scope
    ON plugin_retired_secret_slots (project_id, profile_name, plugin_id);

-- Writers take shared locks, so ordinary concurrent requests do not serialize.
-- Retirement takes an exclusive lock on the same database-wide namespace
-- *before* inspecting owners and counting/deleting rows. A volatile trigger
-- obtains a fresh READ COMMITTED snapshot after the lock wait.
CREATE OR REPLACE FUNCTION guard_plugin_retirement() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    pid TEXT;
BEGIN
    IF TG_TABLE_NAME = 'plugin_encrypted_secrets' THEN
        IF split_part(NEW.record_key, ':', 1) <> 'tenant'
            OR split_part(NEW.record_key, ':', 3) <> 'plugin' THEN
            RETURN NEW;
        END IF;
        pid := split_part(NEW.record_key, ':', 4);
    ELSIF TG_OP = 'DELETE' THEN
        pid := OLD.plugin_id;
    ELSE
        pid := NEW.plugin_id;
    END IF;

    PERFORM pg_advisory_xact_lock_shared(hashtextextended('plugin-retire:' || pid, 0));
    IF EXISTS (SELECT 1 FROM plugin_data_retirements
               WHERE plugin_id = pid AND (NOT purged OR TG_OP <> 'DELETE')) THEN
        RAISE EXCEPTION 'plugin namespace retired' USING ERRCODE = '55000';
    END IF;
    IF TG_TABLE_NAME = 'plugin_encrypted_secrets' THEN
        IF EXISTS (SELECT 1 FROM plugin_retired_secret_slots WHERE record_key = NEW.record_key) THEN
            RAISE EXCEPTION 'plugin credential retired' USING ERRCODE = '55000';
        END IF;
    END IF;
    IF TG_OP = 'DELETE' THEN
        RETURN OLD;
    END IF;
    RETURN NEW;
END;
$$;

CREATE OR REPLACE TRIGGER plugin_kv_retirement_guard
    BEFORE INSERT OR UPDATE OR DELETE ON plugin_scoped_kv
    FOR EACH ROW EXECUTE FUNCTION guard_plugin_retirement();
CREATE OR REPLACE TRIGGER plugin_secret_retirement_guard
    BEFORE INSERT OR UPDATE ON plugin_encrypted_secrets
    FOR EACH ROW EXECUTE FUNCTION guard_plugin_retirement();
CREATE OR REPLACE TRIGGER plugin_package_retirement_guard
    BEFORE INSERT OR UPDATE ON plugin_desired_packages
    FOR EACH ROW EXECUTE FUNCTION guard_plugin_retirement();
CREATE OR REPLACE TRIGGER plugin_row_retirement_guard
    BEFORE INSERT OR UPDATE ON plugin_desired_rows
    FOR EACH ROW EXECUTE FUNCTION guard_plugin_retirement();
CREATE OR REPLACE TRIGGER plugin_seed_retirement_guard
    BEFORE INSERT OR UPDATE ON plugin_seed_installations
    FOR EACH ROW EXECUTE FUNCTION guard_plugin_retirement();
