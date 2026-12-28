-- app_api appends audit rows only through audit_lock_tip and audit_append,
-- and reads them only within its transaction's context.
--
-- UPDATE, DELETE and TRUNCATE on audit_events were revoked from every
-- role but the owner by 20261228120100. INSERT goes the same way here for
-- app_api and PUBLIC. Grants on the parent never reached the partitions,
-- so there is nothing to revoke on them.

REVOKE INSERT ON audit_events FROM app_api;
REVOKE INSERT ON audit_events FROM PUBLIC;

GRANT EXECUTE ON FUNCTION public.audit_lock_tip(text, uuid) TO app_api;
GRANT EXECUTE ON FUNCTION public.audit_append(text, uuid, bigint, bytea, timestamptz, text, uuid, uuid, jsonb, bytea)
    TO app_api;

-- Reads: the transaction's tenant chain, or the subject's own user chain.
-- Unset or empty settings match nothing.
DROP POLICY audit_events_tenant_isolation ON audit_events;
CREATE POLICY audit_events_context_read ON audit_events
    FOR SELECT
    TO app_api
    USING (
        (chain_kind = 'tenant'
         AND chain_id = NULLIF(current_setting('app.current_tenant', true), '')::uuid)
        OR (chain_kind = 'user'
            AND chain_id = NULLIF(current_setting('app.current_user', true), '')::uuid)
    );
