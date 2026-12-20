-- The row number orders intents even if several are committed in the same second.
CREATE TABLE delegations (
    id INTEGER PRIMARY KEY,
    parent_id TEXT NOT NULL UNIQUE REFERENCES requests(id),
    call_id TEXT NOT NULL UNIQUE,
    tool TEXT NOT NULL DEFAULT 'orca' CHECK (tool = 'orca'),
    host TEXT NOT NULL DEFAULT 'local' CHECK (host = 'local'),
    chat_id TEXT,
    receipt_id TEXT UNIQUE,
    status TEXT NOT NULL DEFAULT 'unconfirmed' CHECK (status IN (
        'unconfirmed', 'not_sent', 'accepted', 'timed_out', 'replied', 'shared', 'failed', 'interrupted', 'refused', 'fenced'
    )),
    observed_at INTEGER NOT NULL DEFAULT (unixepoch()),
    CHECK ((status IN ('unconfirmed', 'not_sent')) = (receipt_id IS NULL)),
    CHECK (receipt_id IS NULL OR chat_id IS NOT NULL)
) STRICT;

PRAGMA user_version = 2;
