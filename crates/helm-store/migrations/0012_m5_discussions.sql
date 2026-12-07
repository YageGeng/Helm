-- M5: discussions, a conversation where agents talk a topic through.
CREATE TABLE discussions (
    conversation_id TEXT PRIMARY KEY
        REFERENCES conversations (id) ON DELETE CASCADE,
    -- The members and the chair, JSON.
    members TEXT NOT NULL,
    chair TEXT NOT NULL,
    max_rounds INTEGER NOT NULL CHECK (max_rounds BETWEEN 1 AND 5),
    topic TEXT NOT NULL DEFAULT '',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
