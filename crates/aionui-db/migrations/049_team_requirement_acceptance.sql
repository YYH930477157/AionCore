-- What the user said when confirming each team requirement, and the user's acceptance of the
-- finished change: accepted (or accepted although the check did not pass), or sent back for changes.

ALTER TABLE team_requirement_confirmations ADD COLUMN record_json TEXT NOT NULL DEFAULT '[]';
ALTER TABLE team_requirement_confirmations ADD COLUMN accepted_at INTEGER;
ALTER TABLE team_requirement_confirmations ADD COLUMN accepted_waived INTEGER NOT NULL DEFAULT 0;
ALTER TABLE team_requirement_confirmations ADD COLUMN reopened_at INTEGER;
