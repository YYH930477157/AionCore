-- Team governance (FinOps/write-scope guardrails) and Phase 3 Convoy batch orchestration.

ALTER TABLE teams ADD COLUMN guardrails_json TEXT;

CREATE TABLE IF NOT EXISTS team_batches (
    id TEXT PRIMARY KEY,
    team_id TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'active',
    max_concurrent_workers INTEGER NOT NULL DEFAULT 3,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    FOREIGN KEY (team_id) REFERENCES teams(id) ON DELETE CASCADE
);

CREATE INDEX IF NOT EXISTS idx_team_batches_team ON team_batches(team_id, created_at);

CREATE TABLE IF NOT EXISTS team_requirements (
    id TEXT PRIMARY KEY,
    batch_id TEXT NOT NULL,
    team_id TEXT NOT NULL,
    req_key TEXT NOT NULL,
    title TEXT NOT NULL,
    stage TEXT NOT NULL DEFAULT 'planning',
    owner_slots TEXT NOT NULL DEFAULT '[]',
    rework_cycles INTEGER NOT NULL DEFAULT 0,
    task_ids TEXT NOT NULL DEFAULT '[]',
    handoffs_json TEXT NOT NULL DEFAULT '[]',
    resource_locks_json TEXT NOT NULL DEFAULT '[]',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    FOREIGN KEY (batch_id) REFERENCES team_batches(id) ON DELETE CASCADE,
    FOREIGN KEY (team_id) REFERENCES teams(id) ON DELETE CASCADE
);

CREATE UNIQUE INDEX IF NOT EXISTS idx_team_requirements_batch_key
    ON team_requirements(batch_id, req_key);

CREATE INDEX IF NOT EXISTS idx_team_requirements_team
    ON team_requirements(team_id, updated_at);
