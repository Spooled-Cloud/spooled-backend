-- no-transaction
-- The unique index of 20261227100100 has the same first column and serves the same
-- lookups.
--
-- CONCURRENTLY, so that no statement waits for the drop. IF EXISTS, so that a drop
-- that was interrupted runs again.
DROP INDEX CONCURRENTLY IF EXISTS idx_organizations_verified_billing_email;
