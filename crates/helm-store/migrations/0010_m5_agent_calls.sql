-- M5: delegations, a conversation handing a subtask to another agent.
CREATE TABLE agent_calls (
    id TEXT PRIMARY KEY,
    parent_id TEXT NOT NULL REFERENCES conversations (id) ON DELETE CASCADE,
    -- The child conversation, once started.
    conversation_id TEXT REFERENCES conversations (id) ON DELETE SET NULL,
    profile_id TEXT,
    agent_id TEXT NOT NULL,
    instruction TEXT NOT NULL,
    ref TEXT NOT NULL,
    read_only INTEGER NOT NULL,
    -- queued / running / completed / failed / cancelled
    state TEXT NOT NULL,
    result TEXT,
    error TEXT,
    delivered INTEGER NOT NULL,
    created_at INTEGER NOT NULL,
    ended_at INTEGER
);

-- Sending a ref again returns the first call.
CREATE UNIQUE INDEX agent_calls_ref ON agent_calls (parent_id, ref);
CREATE INDEX agent_calls_child ON agent_calls (conversation_id);
