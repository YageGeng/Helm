-- M5: unread turns and queued messages outlive a core restart.

-- A turn ended that no client has shown yet.
ALTER TABLE conversations
    ADD COLUMN unread INTEGER NOT NULL DEFAULT 0;

-- Messages waiting for a conversation's turn to end, as one JSON list.
CREATE TABLE conversation_queues (
    conversation_id TEXT PRIMARY KEY
        REFERENCES conversations (id) ON DELETE CASCADE,
    entries TEXT NOT NULL
);
