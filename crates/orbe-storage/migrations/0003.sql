-- Existing project CLI rows keep their implicit conversation workspace.
ALTER TABLE delegations ADD COLUMN project TEXT;
ALTER TABLE delegations ADD COLUMN instance_id TEXT
    CHECK ((project IS NULL) = (instance_id IS NULL));
CREATE INDEX delegation_project ON delegations(project, id DESC) WHERE project IS NOT NULL;

PRAGMA user_version = 3;
