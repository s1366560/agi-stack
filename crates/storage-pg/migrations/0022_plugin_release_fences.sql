-- The plain rollback API carries a revision without an installation ID.
-- Keep the last retired release per logical scope even after explicit KV
-- deletion, or an old request could target a newly installed pair of slots.
CREATE TABLE IF NOT EXISTS plugin_release_fences (
    project_id TEXT NOT NULL,
    profile_name TEXT NOT NULL,
    plugin_id TEXT NOT NULL,
    last_revision BIGINT NOT NULL CHECK (last_revision > 0),
    PRIMARY KEY (project_id, profile_name, plugin_id)
);

-- Check all dynamic owners of the shared KV namespace before installing.
CREATE INDEX IF NOT EXISTS idx_plugin_desired_packages_namespace
    ON plugin_desired_packages (plugin_id);

-- When upgrading from 0021, a still-retired plugin has already lost its
-- package row. Its retirement revision bounds the old release revision.
INSERT INTO plugin_release_fences (project_id, profile_name, plugin_id, last_revision)
SELECT project_id, profile_name, plugin_id, desired_revision FROM plugin_data_retirements
ON CONFLICT (project_id, profile_name, plugin_id) DO NOTHING;

CREATE OR REPLACE FUNCTION fence_plugin_release_revision() RETURNS trigger
LANGUAGE plpgsql AS $$
DECLARE
    retired BIGINT;
BEGIN
    IF TG_OP = 'DELETE' THEN
        INSERT INTO plugin_release_fences AS f (project_id, profile_name, plugin_id, last_revision)
        VALUES (OLD.project_id, OLD.profile_name, OLD.plugin_id, OLD.parallel_revision)
        ON CONFLICT (project_id, profile_name, plugin_id)
        DO UPDATE SET last_revision = GREATEST(f.last_revision, EXCLUDED.last_revision);
        RETURN OLD;
    END IF;
    SELECT last_revision INTO retired FROM plugin_release_fences
    WHERE project_id = NEW.project_id AND profile_name = NEW.profile_name
        AND plugin_id = NEW.plugin_id;
    IF FOUND AND NEW.parallel_revision <= retired THEN
        NEW.parallel_revision := retired + 1;
    END IF;
    RETURN NEW;
END;
$$;

CREATE OR REPLACE TRIGGER plugin_package_revision_fence
    BEFORE INSERT OR UPDATE OR DELETE ON plugin_desired_packages
    FOR EACH ROW EXECUTE FUNCTION fence_plugin_release_revision();
