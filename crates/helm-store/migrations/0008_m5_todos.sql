-- M5: the to-dos a conversation's agent writes through helm-mcp, as one
-- JSON list of groups per conversation.
CREATE TABLE conversation_todos (
    conversation_id TEXT PRIMARY KEY
        REFERENCES conversations (id) ON DELETE CASCADE,
    groups TEXT NOT NULL
);
