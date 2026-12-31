-- Only explicitly orchestrated assignments expect a report. No messages or task results.
ALTER TABLE delegations ADD COLUMN report TEXT CHECK (report IN ('waiting', 'ready'));
ALTER TABLE delegations ADD COLUMN run_id TEXT;
CREATE UNIQUE INDEX one_assignment_per_run ON delegations(run_id) WHERE run_id IS NOT NULL;
ALTER TABLE delegations ADD COLUMN total INTEGER CHECK (total > 0);
ALTER TABLE delegations ADD COLUMN completed INTEGER CHECK (completed >= 0);
ALTER TABLE delegations ADD COLUMN failed INTEGER CHECK (failed >= 0);
ALTER TABLE delegations ADD COLUMN blocked INTEGER CHECK (blocked >= 0);
ALTER TABLE delegations ADD COLUMN progress_at INTEGER
    CHECK (completed + failed + blocked <= total);

PRAGMA user_version = 6;
