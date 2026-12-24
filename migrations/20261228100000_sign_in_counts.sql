-- Limits on signing in by email, counted in the database so that they hold
-- without Redis and over several servers. New table only: a server of the
-- version before this one keeps working beside it.

SET LOCAL lock_timeout = '5s';

-- One row is one limit and its current window. `bucket` is a keyed hash: neither
-- the email address nor the client address can be read from it. The server
-- deletes rows whose window is over.
CREATE TABLE IF NOT EXISTS sign_in_counts (
    bucket TEXT PRIMARY KEY,
    count INTEGER NOT NULL,
    resets_at TIMESTAMPTZ NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_sign_in_counts_resets_at ON sign_in_counts (resets_at);
