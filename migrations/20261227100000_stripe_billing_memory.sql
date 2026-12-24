-- What the server has to remember about Stripe beyond an organization's current
-- subscription. New tables only: a server of the version before this one keeps
-- working beside them.

SET LOCAL lock_timeout = '5s';

-- Checkout sessions this server created. No foreign key: a session can still be
-- paid after its organization was deleted, and the row is then the proof that
-- the payment belongs here (several installs can share one Stripe account).
CREATE TABLE IF NOT EXISTS stripe_checkout_sessions (
    session_id TEXT PRIMARY KEY,
    organization_id TEXT NOT NULL,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX IF NOT EXISTS idx_stripe_checkout_sessions_org
    ON stripe_checkout_sessions (organization_id, created_at);

-- Subscriptions that ended. Stripe never brings one back and does not deliver
-- its events in order, so a late event must not attach such a subscription again.
CREATE TABLE IF NOT EXISTS stripe_ended_subscriptions (
    subscription_id TEXT PRIMARY KEY,
    ended_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- Organizations whose plan an operator set by hand. Stripe events leave such a
-- plan alone and only note here which plan the subscription pays for.
CREATE TABLE IF NOT EXISTS operator_plans (
    organization_id TEXT PRIMARY KEY REFERENCES organizations(id) ON DELETE CASCADE,
    paid_plan_tier TEXT NOT NULL,
    set_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);
