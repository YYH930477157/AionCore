-- The user's confirmation of each team requirement (R1, R2, ...): how many confirmation rounds
-- the lead asked, when the user confirmed, and the rework count the confirmation started from.

CREATE TABLE IF NOT EXISTS team_requirement_confirmations (
    team_id TEXT NOT NULL,
    req_key TEXT NOT NULL,
    rounds INTEGER NOT NULL DEFAULT 0,
    confirmed_at INTEGER,
    rework_base INTEGER NOT NULL DEFAULT 0,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    PRIMARY KEY (team_id, req_key),
    FOREIGN KEY (team_id) REFERENCES teams(id) ON DELETE CASCADE
);
