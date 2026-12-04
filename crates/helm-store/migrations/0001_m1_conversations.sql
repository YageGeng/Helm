-- M1: projects, conversations and the chat item log.
-- Timestamps are Unix milliseconds; JSON columns hold objects.

CREATE TABLE projects (
    id TEXT PRIMARY KEY NOT NULL,
    path TEXT NOT NULL UNIQUE,
    name TEXT NOT NULL,
    color TEXT,
    settings TEXT NOT NULL DEFAULT '{}',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE TABLE conversations (
    id TEXT PRIMARY KEY NOT NULL,
    kind TEXT NOT NULL CHECK (kind IN ('chat', 'task', 'discussion')),
    project_id TEXT REFERENCES projects (id) ON DELETE CASCADE,
    agent_id TEXT NOT NULL,
    account_id TEXT,
    profile_id TEXT,
    -- Delegated conversations point at the one that started them.
    parent_id TEXT REFERENCES conversations (id) ON DELETE SET NULL,
    acp_session_id TEXT,
    worktree TEXT,
    branch TEXT,
    title TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'idle'
        CHECK (status IN ('idle', 'running', 'waiting', 'failed')),
    -- Model, mode and reasoning effort.
    options TEXT NOT NULL DEFAULT '{}',
    pinned INTEGER NOT NULL DEFAULT 0,
    archived_at INTEGER,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX conversations_by_project
    ON conversations (project_id, archived_at, pinned, updated_at);
CREATE INDEX conversations_by_parent ON conversations (parent_id);

-- Everything said and done in a conversation, appended in order.
CREATE TABLE chat_items (
    conversation_id TEXT NOT NULL
        REFERENCES conversations (id) ON DELETE CASCADE,
    seq INTEGER NOT NULL,
    turn_id TEXT,
    kind TEXT NOT NULL,
    payload TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    PRIMARY KEY (conversation_id, seq)
) WITHOUT ROWID;
