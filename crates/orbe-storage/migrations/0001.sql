CREATE TABLE sessions (
    id TEXT PRIMARY KEY DEFAULT (lower(hex(randomblob(16)))),
    workspace BLOB NOT NULL UNIQUE,
    runtime TEXT NOT NULL CHECK (runtime = 'codex'),
    thread_id TEXT NOT NULL UNIQUE,
    last_displayed TEXT
) STRICT;

CREATE TABLE requests (
    id TEXT PRIMARY KEY DEFAULT (lower(hex(randomblob(16)))),
    session_id TEXT NOT NULL REFERENCES sessions(id),
    turn_id TEXT,
    state TEXT NOT NULL DEFAULT 'pending' CHECK (state IN ('pending', 'abandoned', 'finished')),
    created_at INTEGER NOT NULL DEFAULT (unixepoch()),
    updated_at INTEGER NOT NULL DEFAULT (unixepoch()),
    UNIQUE (session_id, turn_id),
    CHECK (state != 'abandoned' OR turn_id IS NULL),
    CHECK (state != 'finished' OR turn_id IS NOT NULL)
) STRICT;

-- Both lost receipts and acknowledged turns exclude another send.
CREATE UNIQUE INDEX one_pending ON requests(session_id) WHERE state = 'pending';

PRAGMA user_version = 1;
