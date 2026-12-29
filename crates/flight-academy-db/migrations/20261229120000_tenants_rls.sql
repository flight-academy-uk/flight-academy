-- Row-level security on tenants: app_api reads and updates only the row
-- of its transaction's tenant context (app.current_tenant), whatever the
-- query's WHERE clause says. An unset or empty setting matches nothing.
--
-- The tenants migration left RLS off because the slug had to be resolved
-- before a tenant context could be set. That no longer holds: the
-- viewer's tenant id comes from the authenticated subject, not from the
-- slug, so the lookup runs inside the viewer's own context and finds only
-- that tenant's row.
--
-- RLS is enabled but not forced: the table owner (app_migrator) is not
-- subject to it, so a later data migration on tenants sees every row.
-- app_api is not the owner and holds no BYPASSRLS, so the policies
-- always apply to it; serve refuses to start if RLS here is turned off.
ALTER TABLE tenants ENABLE ROW LEVEL SECURITY;

CREATE POLICY tenants_context_read ON tenants
    FOR SELECT
    TO app_api
    USING (id = NULLIF(current_setting('app.current_tenant', true), '')::uuid);

CREATE POLICY tenants_context_update ON tenants
    FOR UPDATE
    TO app_api
    USING (id = NULLIF(current_setting('app.current_tenant', true), '')::uuid)
    WITH CHECK (id = NULLIF(current_setting('app.current_tenant', true), '')::uuid);
