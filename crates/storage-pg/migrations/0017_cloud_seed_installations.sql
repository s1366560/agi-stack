-- Cloud seed packages installed independently into each replica's emptyDir
-- need a common installation identity before desired-state management takes over.
-- This table is scoped to signed Cloud seeds, never a source of package trust.
CREATE TABLE IF NOT EXISTS plugin_seed_installations (
    project_id TEXT NOT NULL,
    plugin_id TEXT NOT NULL,
    dir_sha256 TEXT NOT NULL CHECK (dir_sha256 ~ '^[0-9a-f]{64}$'),
    installation_id TEXT NOT NULL DEFAULT ('seed:' || gen_random_uuid()::text),
    PRIMARY KEY (project_id, plugin_id, dir_sha256),
    UNIQUE (project_id, plugin_id, installation_id)
);
