-- M5: teams, a leader and members that carry out a task together.
CREATE TABLE teams (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    description TEXT NOT NULL,
    instructions TEXT NOT NULL,
    -- The leader and the members, JSON.
    leader TEXT NOT NULL,
    members TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    archived_at INTEGER
);

-- Names are unique among teams in use, ignoring case.
CREATE UNIQUE INDEX teams_name
    ON teams (name COLLATE NOCASE)
    WHERE archived_at IS NULL;

-- One run per task, started with it; the members' works are the
-- delegations of its conversation.
CREATE TABLE team_runs (
    id TEXT PRIMARY KEY,
    task_id TEXT NOT NULL UNIQUE REFERENCES tasks (id) ON DELETE CASCADE,
    team_id TEXT NOT NULL REFERENCES teams (id),
    conversation_id TEXT NOT NULL
        REFERENCES conversations (id) ON DELETE CASCADE,
    -- running / review / cancelled
    state TEXT NOT NULL,
    summary TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX team_runs_by_conversation ON team_runs (conversation_id);

ALTER TABLE tasks ADD COLUMN team_id TEXT REFERENCES teams (id);

-- A delegation's child settings, and what makes it a member's work.
ALTER TABLE agent_calls ADD COLUMN options TEXT NOT NULL DEFAULT '{}';
ALTER TABLE agent_calls ADD COLUMN member_id TEXT;
ALTER TABLE agent_calls ADD COLUMN retry_of TEXT;
ALTER TABLE agent_calls ADD COLUMN preamble TEXT;
