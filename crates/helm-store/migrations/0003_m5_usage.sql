-- M5: token use per turn (docs/specs/M5-accounts.md §3.1).

CREATE TABLE usage (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    conversation_id TEXT NOT NULL REFERENCES conversations (id) ON DELETE CASCADE,
    -- The account the turn ran on; NULL is the user's own (default) one.
    account_id TEXT,
    agent_id TEXT NOT NULL,
    model TEXT,
    input_tokens INTEGER NOT NULL,
    output_tokens INTEGER NOT NULL,
    cached_tokens INTEGER NOT NULL,
    -- Millionths of the agent's currency; NULL when it reports no cost.
    cost_micros INTEGER,
    at INTEGER NOT NULL
);

CREATE INDEX usage_by_conversation ON usage (conversation_id, at);
