-- M5: agent accounts (docs/specs/M5-accounts.md §3.1).
-- `conversations.account_id` already exists since 0001; SQLite cannot add
-- a foreign key to an existing column, so deleting an account clears it
-- in the same transaction instead.

CREATE TABLE accounts (
    id TEXT PRIMARY KEY NOT NULL,
    agent_id TEXT NOT NULL,
    label TEXT NOT NULL,
    -- Who is signed in; NULL until a login succeeds.
    email TEXT,
    -- Its configuration directory; never moves, Claude binds logins to it.
    home_dir TEXT NOT NULL,
    -- Unix milliseconds until which its quota is used up.
    limited_until INTEGER,
    last_used_at INTEGER,
    created_at INTEGER NOT NULL
);

CREATE INDEX accounts_by_agent ON accounts (agent_id, created_at);
