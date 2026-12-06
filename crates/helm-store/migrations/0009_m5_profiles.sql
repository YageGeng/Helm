-- M5: "my agents", saved agents with a name, a role and settings.
CREATE TABLE agent_profiles (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    description TEXT NOT NULL,
    instructions TEXT NOT NULL,
    agent_id TEXT NOT NULL,
    -- Settings its chats start with, a JSON object.
    options TEXT NOT NULL,
    read_only INTEGER NOT NULL,
    -- JSON list of the profiles it may delegate to; NULL is every one.
    callable TEXT,
    pinned INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    archived_at INTEGER
);

-- Names are unique among profiles in use, ignoring case.
CREATE UNIQUE INDEX agent_profiles_name
    ON agent_profiles (name COLLATE NOCASE)
    WHERE archived_at IS NULL;
