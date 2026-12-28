-- The transport state and the last displayed turn do not describe playback.
-- Existing turns and typed messages have no pending voice delivery.
ALTER TABLE requests ADD COLUMN outcome TEXT
    CHECK (outcome IN ('completed', 'failed', 'interrupted', 'refused'));
ALTER TABLE requests ADD COLUMN playback TEXT
    CHECK (playback IN ('pending', 'played'));

-- Keep watching open receipts even when their parent finished before migration.
ALTER TABLE delegations ADD COLUMN tracked INTEGER NOT NULL DEFAULT 1
    CHECK (tracked IN (0, 1));
UPDATE delegations SET tracked = 0 WHERE status NOT IN ('unconfirmed', 'accepted', 'timed_out');

PRAGMA user_version = 5;
