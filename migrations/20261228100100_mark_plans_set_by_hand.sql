-- Plans that an operator set before the server wrote that down. Nothing at Stripe
-- pays for `enterprise`, so whoever has it got it by hand, and an event of an old
-- subscription must not take it away. What a live subscription pays for is
-- corrected by its next event. `starter` and `pro` can be either; a private or
-- hosted install sets those once more (see the changelog).

SET LOCAL lock_timeout = '5s';

INSERT INTO operator_plans (organization_id, paid_plan_tier)
SELECT id, 'free' FROM organizations WHERE plan_tier = 'enterprise'
ON CONFLICT (organization_id) DO NOTHING;
