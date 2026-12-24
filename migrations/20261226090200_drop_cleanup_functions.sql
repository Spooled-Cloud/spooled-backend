-- Drop three functions of the first schema that nothing calls.
--
-- They delete jobs, history and webhook deliveries by an age given as argument,
-- whatever the plan of the organization keeps. The scheduler's sweeps have
-- replaced them long ago, in every version that can still run beside this one.

SET LOCAL lock_timeout = '5s';

DROP ROUTINE IF EXISTS cleanup_expired_jobs;
DROP ROUTINE IF EXISTS cleanup_old_job_history;
DROP ROUTINE IF EXISTS cleanup_old_webhook_deliveries;
