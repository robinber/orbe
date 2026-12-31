-- NULL for ordinary requests, zero until this turn's web evidence is confirmed.
ALTER TABLE requests ADD COLUMN web_verified INTEGER CHECK (web_verified IN (0, 1));

PRAGMA user_version = 4;
