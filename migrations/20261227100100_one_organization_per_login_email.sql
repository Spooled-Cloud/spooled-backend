-- Email login opens the organization by its verified billing email. Two live
-- organizations could hold the same one, because the check and the write were
-- separate; the login then always opened the one that was verified first, and
-- the other could be reached with its API keys only.
--
-- The first keeps the address. The others keep it as an unverified contact
-- address: nothing about their login changes, and their owner can verify another.
--
-- One transaction under a lock against writes, so that no new pair can appear
-- between the clean-up and the index. The table has one short row per
-- organization, so this takes a moment only.

SET LOCAL lock_timeout = '5s';

LOCK TABLE organizations IN SHARE ROW EXCLUSIVE MODE;

DO $$
DECLARE
    v_ids TEXT;
BEGIN
    WITH ranked AS (
        SELECT id, row_number() OVER (
                   PARTITION BY lower(billing_email)
                   ORDER BY billing_email_verified_at, id) AS place
        FROM organizations
        WHERE billing_email IS NOT NULL
          AND billing_email_verified_at IS NOT NULL
          AND plan_tier <> 'deleted'
    ), released AS (
        UPDATE organizations o
        SET billing_email_verified_at = NULL
        FROM ranked r
        WHERE r.id = o.id AND r.place > 1
        RETURNING o.id
    )
    SELECT string_agg(id, ', ') INTO v_ids FROM released;
    IF v_ids IS NOT NULL THEN
        RAISE WARNING 'billing email no longer verified, an older organization has the same one: %', v_ids;
    END IF;
END $$;

CREATE UNIQUE INDEX IF NOT EXISTS uq_organizations_login_email
    ON organizations (lower(billing_email))
    WHERE billing_email_verified_at IS NOT NULL AND plan_tier <> 'deleted';
