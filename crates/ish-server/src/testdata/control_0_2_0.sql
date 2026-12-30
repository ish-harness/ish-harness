-- The schema of a control database of ish-server 0.2.0: the run log (ish-storage, wal.rs) and the
-- server's own tables (ish-server, lib.rs), as that release created them.
PRAGMA journal_mode=WAL;
CREATE TABLE IF NOT EXISTS traces (
    trace_id TEXT PRIMARY KEY,
    agent_name TEXT,
    input_prompt TEXT,
    start_time REAL,
    end_time REAL,
    status TEXT
);

CREATE TABLE IF NOT EXISTS spans (
    span_id TEXT PRIMARY KEY,
    trace_id TEXT,
    parent_id TEXT,
    name TEXT,
    entity_type TEXT,
    input TEXT,
    output TEXT,
    output_json TEXT,
    duration_ms REAL,
    tokens INTEGER
);

CREATE INDEX IF NOT EXISTS idx_spans_trace_id ON spans(trace_id);
CREATE INDEX IF NOT EXISTS idx_traces_start_time ON traces(start_time DESC);

CREATE TABLE IF NOT EXISTS step_snapshots (
    snapshot_id TEXT PRIMARY KEY,
    workflow_id TEXT,
    step_name TEXT,
    step_key TEXT,
    status TEXT,
    input_payload TEXT,
    output_payload TEXT,
    error TEXT,
    duration_ms REAL,
    created_at REAL
);

CREATE TABLE IF NOT EXISTS workflow_step_claims (
    workflow_id TEXT NOT NULL,
    step_name TEXT NOT NULL,
    step_key TEXT NOT NULL,
    input_payload TEXT NOT NULL,
    status TEXT NOT NULL,
    output_payload TEXT,
    error TEXT,
    updated_at REAL NOT NULL,
    PRIMARY KEY (workflow_id, step_name, step_key)
);

CREATE TABLE IF NOT EXISTS snapshots (
    snapshot_id TEXT PRIMARY KEY,
    payload_json TEXT NOT NULL,
    updated_at REAL NOT NULL,
    revision INTEGER NOT NULL DEFAULT 1
);

CREATE TABLE IF NOT EXISTS approval_resume_claims (
    snapshot_id TEXT PRIMARY KEY,
    snapshot_revision INTEGER NOT NULL,
    claim_token TEXT NOT NULL,
    status TEXT NOT NULL,
    updated_at REAL NOT NULL
);

CREATE TABLE IF NOT EXISTS session_messages (
    session_id TEXT,
    role TEXT,
    content TEXT,
    tool_calls_json TEXT,
    tool_call_id TEXT,
    name TEXT,
    created_at REAL
);

CREATE TABLE IF NOT EXISTS app_records (
    collection TEXT NOT NULL,
    record_key TEXT NOT NULL,
    record_json TEXT NOT NULL,
    record_revision INTEGER NOT NULL DEFAULT 1,
    PRIMARY KEY (collection, record_key)
);
CREATE INDEX IF NOT EXISTS idx_app_records_collection ON app_records(collection);

CREATE TABLE IF NOT EXISTS side_effect_intents (
    intent_id TEXT PRIMARY KEY,
    step_id TEXT,
    idempotency_key TEXT UNIQUE,
    tool_name TEXT,
    arguments_json TEXT,
    capability_tier TEXT,
    status TEXT,
    created_at REAL,
    updated_at REAL,
    result_json TEXT,
    error_message TEXT
);

CREATE TABLE IF NOT EXISTS evaluation_runs (
    run_id TEXT PRIMARY KEY,
    artifact_json TEXT NOT NULL,
    input_sha256 TEXT NOT NULL,
    report_sha256 TEXT NOT NULL,
    total INTEGER NOT NULL,
    passed INTEGER NOT NULL,
    failed INTEGER NOT NULL,
    created_at REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_evaluation_runs_created
    ON evaluation_runs(created_at DESC, run_id ASC);
CREATE TABLE IF NOT EXISTS evaluation_run_claims (
    run_id TEXT PRIMARY KEY,
    claimed_at REAL NOT NULL
);

CREATE TABLE IF NOT EXISTS runner_checkpoints (
    run_id TEXT PRIMARY KEY,
    revision INTEGER NOT NULL,
    sequence INTEGER NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('ready', 'model_in_flight', 'tool_in_flight', 'uncertain', 'completed', 'pending_async_job', 'pending_event')),
    state_json TEXT NOT NULL,
    state_sha256 TEXT NOT NULL,
    updated_at REAL NOT NULL
);
CREATE INDEX IF NOT EXISTS idx_runner_checkpoints_updated
    ON runner_checkpoints(updated_at DESC, run_id ASC);
CREATE TABLE IF NOT EXISTS audit_merkle_chain (
sequence INTEGER PRIMARY KEY,
timestamp REAL NOT NULL,
event_type TEXT NOT NULL,
prev_hash TEXT NOT NULL,
entry_hash TEXT NOT NULL,
payload_json TEXT NOT NULL,
hash_version INTEGER NOT NULL DEFAULT 1
);
CREATE TABLE IF NOT EXISTS issued_api_keys (key_hash TEXT PRIMARY KEY, tenant TEXT NOT NULL, role TEXT NOT NULL, name TEXT NOT NULL, created_at REAL NOT NULL);
CREATE TABLE IF NOT EXISTS studio_blackboard (key TEXT PRIMARY KEY, author TEXT NOT NULL, preview TEXT NOT NULL, revision INTEGER NOT NULL, timestamp REAL NOT NULL);
CREATE TABLE IF NOT EXISTS studio_skills (id TEXT PRIMARY KEY, name TEXT NOT NULL, version TEXT NOT NULL, description TEXT NOT NULL, prompt TEXT NOT NULL);
CREATE TABLE IF NOT EXISTS traces (trace_id TEXT PRIMARY KEY, agent_name TEXT, input_prompt TEXT, start_time REAL, end_time REAL, status TEXT);
CREATE TABLE IF NOT EXISTS spans (span_id TEXT PRIMARY KEY, trace_id TEXT, parent_id TEXT, name TEXT, entity_type TEXT, input TEXT, output TEXT, output_json TEXT, duration_ms REAL, tokens INTEGER);
CREATE INDEX IF NOT EXISTS idx_spans_trace_id ON spans(trace_id);
CREATE INDEX IF NOT EXISTS idx_traces_start_time ON traces(start_time DESC);
CREATE TABLE IF NOT EXISTS studio_scores (score_id TEXT PRIMARY KEY, trace_id TEXT NOT NULL, name TEXT NOT NULL, value REAL, comment TEXT, created_at REAL NOT NULL); CREATE INDEX IF NOT EXISTS idx_studio_scores_trace_id ON studio_scores(trace_id);
CREATE TABLE IF NOT EXISTS tenant_quotas (
tenant TEXT PRIMARY KEY,
req_per_min INTEGER NOT NULL,
updated_at REAL NOT NULL
);
CREATE TABLE IF NOT EXISTS studio_skill_revisions(revision_id TEXT PRIMARY KEY,skill_id TEXT NOT NULL,name TEXT NOT NULL,version TEXT NOT NULL,description TEXT NOT NULL,prompt TEXT NOT NULL,created_at REAL NOT NULL); CREATE INDEX IF NOT EXISTS idx_studio_skill_revisions ON studio_skill_revisions(skill_id,created_at DESC); CREATE TABLE IF NOT EXISTS studio_scores(score_id TEXT PRIMARY KEY,trace_id TEXT NOT NULL,name TEXT NOT NULL,value REAL,value_json TEXT,comment TEXT,created_at REAL NOT NULL); CREATE INDEX IF NOT EXISTS idx_studio_scores_trace_id ON studio_scores(trace_id); CREATE TABLE IF NOT EXISTS studio_trace_sessions(trace_id TEXT PRIMARY KEY,session_id TEXT NOT NULL); CREATE INDEX IF NOT EXISTS idx_spans_trace_id ON spans(trace_id); CREATE INDEX IF NOT EXISTS idx_traces_start_time ON traces(start_time DESC);
ALTER TABLE studio_scores ADD COLUMN value_json TEXT;
ALTER TABLE spans ADD COLUMN start_time REAL;
