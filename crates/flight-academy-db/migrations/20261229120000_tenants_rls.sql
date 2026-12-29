-- Row-level security on tenants: app_api reads and updates only the row
-- of its transaction's tenant context (app.current_tenant), whatever the
-- query's WHERE clause says. An unset or empty setting matches nothing.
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
