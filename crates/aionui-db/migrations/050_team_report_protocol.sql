-- Team result reporting protocol: 'message' (legacy teams) or 'handoff' (new teams via team_submit_handoff).
-- Existing teams stay on 'message' so members already holding older prompts do not mix protocols.

ALTER TABLE teams ADD COLUMN report_protocol TEXT NOT NULL DEFAULT 'message';
