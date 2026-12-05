-- M5: usage limits (docs/specs/M5-accounts.md §3.5). A conversation whose
-- account the user chose stays on it; others may move to another account.

ALTER TABLE conversations
    ADD COLUMN account_pinned INTEGER NOT NULL DEFAULT 0;

-- Accounts set before this column were all chosen by the user.
UPDATE conversations SET account_pinned = 1 WHERE account_id IS NOT NULL;
