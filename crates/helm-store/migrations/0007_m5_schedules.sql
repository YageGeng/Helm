-- Schedules: chats the core starts and messages it sends by itself
-- (docs/specs/M5-overview-schedules.md §4.1).
CREATE TABLE schedules (
    id TEXT PRIMARY KEY,
    title TEXT NOT NULL,
    -- When it runs, JSON ScheduleSpec.
    spec TEXT NOT NULL,
    -- What a run does, JSON ScheduleTarget.
    target TEXT NOT NULL,
    enabled INTEGER NOT NULL DEFAULT 1,
    -- Next run in Unix ms; NULL when paused, manual or a Once that ran.
    next_run_at INTEGER,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE INDEX schedules_due ON schedules (next_run_at)
    WHERE next_run_at IS NOT NULL;

CREATE TABLE schedule_runs (
    id TEXT PRIMARY KEY,
    schedule_id TEXT NOT NULL REFERENCES schedules (id) ON DELETE CASCADE,
    -- When it should have run; before started_at when caught up.
    due_at INTEGER NOT NULL,
    started_at INTEGER NOT NULL,
    -- started / failed / skipped
    status TEXT NOT NULL,
    conversation_id TEXT REFERENCES conversations (id) ON DELETE SET NULL,
    error TEXT,
    seen INTEGER NOT NULL DEFAULT 0
);
CREATE INDEX schedule_runs_by_schedule
    ON schedule_runs (schedule_id, started_at);
