-- Serialize first-run DDL when multiple hosts start against an empty database.
BEGIN;
SELECT pg_advisory_xact_lock(hashtextextended('rspc_change_scopes', 0));

CREATE TABLE IF NOT EXISTS rspc_change_scopes (
    -- Even six-byte JSON escapes leave space for the epoch and sequence in NOTIFY.
    scope text PRIMARY KEY CHECK (octet_length(scope) BETWEEN 1 AND 1024),
    epoch text NOT NULL DEFAULT gen_random_uuid()::text,
    seq bigint NOT NULL DEFAULT 0 CHECK (seq BETWEEN 0 AND 9007199254740991),
    updated_at timestamptz NOT NULL DEFAULT clock_timestamp()
);

CREATE TABLE IF NOT EXISTS rspc_change_events (
    scope text NOT NULL,
    epoch text NOT NULL,
    seq bigint NOT NULL CHECK (seq BETWEEN 1 AND 9007199254740991),
    tags text[] NOT NULL,
    evict text[] NOT NULL,
    created_at timestamptz NOT NULL DEFAULT clock_timestamp(),
    PRIMARY KEY (scope, epoch, seq)
);

CREATE INDEX IF NOT EXISTS rspc_change_events_created_at_idx ON rspc_change_events (created_at);
COMMIT;
