-- The API connects as app_api, an ordinary role that row-level security
-- applies to (ADR-002 §F). Its tenant mutations (rename, settings change,
-- soft delete) update only these columns; the id, slug, type and creation
-- time are not the API's to change.
GRANT UPDATE (name, settings, deleted_at, deletion_reason) ON tenants TO app_api;
