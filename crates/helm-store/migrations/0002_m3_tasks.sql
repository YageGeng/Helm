-- M3: tasks (docs/specs/M3-tasks.md §2.1).

CREATE TABLE tasks (
    id TEXT PRIMARY KEY NOT NULL,
    project_id TEXT NOT NULL REFERENCES projects (id) ON DELETE CASCADE,
    title TEXT NOT NULL,
    body TEXT NOT NULL DEFAULT '',
    status TEXT NOT NULL DEFAULT 'pending'
        CHECK (status IN ('pending', 'running', 'review', 'done', 'abandoned')),
    agent_id TEXT NOT NULL,
    -- JSON array of task ids.
    depends_on TEXT NOT NULL DEFAULT '[]',
    conversation_id TEXT REFERENCES conversations (id) ON DELETE SET NULL,
    start_commit TEXT,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);

CREATE INDEX tasks_by_project ON tasks (project_id, updated_at);
