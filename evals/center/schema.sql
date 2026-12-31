-- Private to the evaluation service. Timestamps use UTC epoch seconds.
CREATE TABLE IF NOT EXISTS eval_suites (
 id TEXT PRIMARY KEY, tenant TEXT NOT NULL, project TEXT NOT NULL, owner_id TEXT NOT NULL,
 name TEXT NOT NULL, kind TEXT NOT NULL, version TEXT NOT NULL, status TEXT NOT NULL,
 reason TEXT, archive_key TEXT, lease TEXT, lease_until DOUBLE PRECISION, created DOUBLE PRECISION NOT NULL
);
CREATE INDEX IF NOT EXISTS eval_suites_scope ON eval_suites(tenant,project,created);
CREATE TABLE IF NOT EXISTS eval_cases (
 suite_id TEXT NOT NULL REFERENCES eval_suites ON DELETE CASCADE, case_id TEXT NOT NULL,
 definition TEXT NOT NULL, PRIMARY KEY(suite_id,case_id)
);
CREATE TABLE IF NOT EXISTS eval_publications (
 id TEXT PRIMARY KEY, suite_id TEXT NOT NULL REFERENCES eval_suites, actor TEXT NOT NULL,
 action TEXT NOT NULL, created DOUBLE PRECISION NOT NULL
);
CREATE TABLE IF NOT EXISTS eval_runs (
 id TEXT PRIMARY KEY, tenant TEXT NOT NULL, project TEXT NOT NULL, owner_id TEXT NOT NULL,
 shared INT NOT NULL, request_id TEXT NOT NULL, spec TEXT NOT NULL, suite_id TEXT NOT NULL,
 suite_name TEXT NOT NULL, status TEXT NOT NULL, created DOUBLE PRECISION NOT NULL,
 coordinator TEXT NOT NULL, heartbeat DOUBLE PRECISION NOT NULL,
 UNIQUE(tenant,project,owner_id,request_id)
);
CREATE INDEX IF NOT EXISTS eval_runs_scope ON eval_runs(tenant,project,created);
CREATE TABLE IF NOT EXISTS eval_trials (
 id TEXT PRIMARY KEY, run_id TEXT NOT NULL REFERENCES eval_runs ON DELETE CASCADE,
 ordinal INT NOT NULL, case_id TEXT NOT NULL, agent_id TEXT NOT NULL, attempt INT NOT NULL,
 status TEXT NOT NULL, reason TEXT, lease TEXT, lease_until DOUBLE PRECISION,
 elapsed_s DOUBLE PRECISION, checks TEXT, evidence TEXT,
 UNIQUE(run_id,case_id,agent_id,attempt)
);
CREATE INDEX IF NOT EXISTS eval_trials_claim ON eval_trials(status,lease_until);
CREATE TABLE IF NOT EXISTS eval_model_calls (
 id TEXT PRIMARY KEY, trial_id TEXT NOT NULL REFERENCES eval_trials ON DELETE CASCADE,
 tenant TEXT NOT NULL, role TEXT NOT NULL, model TEXT NOT NULL, created DOUBLE PRECISION NOT NULL,
 calls INT NOT NULL DEFAULT 1, input_tokens BIGINT, cached_tokens BIGINT, output_tokens BIGINT,
 cost_usd DOUBLE PRECISION, state TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS eval_calls_trial ON eval_model_calls(trial_id);
CREATE INDEX IF NOT EXISTS eval_calls_quota ON eval_model_calls(tenant,created);
CREATE TABLE IF NOT EXISTS eval_artifacts (
 trial_id TEXT PRIMARY KEY REFERENCES eval_trials ON DELETE CASCADE,
 artifact_key TEXT NOT NULL UNIQUE, expires DOUBLE PRECISION NOT NULL
);
-- Non-secret vault references. Only the authenticated Host reads credential values.
CREATE TABLE IF NOT EXISTS eval_bindings (
 tenant TEXT NOT NULL, provider TEXT NOT NULL, binding TEXT, changed_by TEXT NOT NULL,
 changed_at DOUBLE PRECISION NOT NULL, PRIMARY KEY(tenant,provider)
);
