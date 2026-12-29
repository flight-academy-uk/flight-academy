//! The role the API's pool runs as, checked once at startup.
//!
//! The API connects as `app_api`, an ordinary role that row-level
//! security applies to. Audit rows reach `audit_events` only through
//! `audit_lock_tip` and `audit_append`, which run as `audit_writer`, so
//! the process that serves requests cannot write audit rows or chain
//! heads directly. [`verify_runtime_role`] refuses to start when the
//! pool's role could bypass that boundary, or lacks what the API needs.

use crate::{Error, Result};

/// Check the session role of `conn` (`current_user`) for the API's
/// runtime invariant, and refuse with [`Error::RuntimeRoleUnfit`] listing
/// every problem found:
///
/// - it is a superuser, or bypasses row-level security;
/// - it is a member of `audit_writer` or of `app_migrator`, the owner of
///   the schema, and so could act with their privileges;
/// - it holds INSERT, UPDATE, DELETE or TRUNCATE on `audit_events` or
///   any of its partitions (table-wide or on any column), or any
///   privilege on `audit_chain_heads`;
/// - it cannot execute `audit_lock_tip` and `audit_append`, read
///   `audit_events`, or read and update `tenants`;
/// - row-level security on `tenants` is turned off, so the role would
///   see every tenant's row.
///
/// Call it once at startup, on a connection from the pool the API uses,
/// after migrations have run.
pub async fn verify_runtime_role(conn: &mut sqlx::PgConnection) -> Result<()> {
    let row = sqlx::query!(
        r#"SELECT
             current_user::text AS "role!",
             COALESCE((SELECT rolsuper FROM pg_roles WHERE rolname = current_user), false)
                 AS "superuser!",
             COALESCE((SELECT rolbypassrls FROM pg_roles WHERE rolname = current_user), false)
                 AS "bypasses_rls!",
             EXISTS (SELECT 1 FROM pg_roles r
                      WHERE r.rolname IN ('audit_writer', 'app_migrator')
                        AND pg_has_role(current_user, r.oid, 'MEMBER'))
                 AS "privileged_member!",
             (has_table_privilege(current_user, 'public.audit_events',
                                  'INSERT, UPDATE, DELETE, TRUNCATE')
              OR has_any_column_privilege(current_user, 'public.audit_events',
                                  'INSERT, UPDATE')
              OR EXISTS (SELECT 1 FROM pg_inherits i
                          WHERE i.inhparent = 'public.audit_events'::regclass
                            AND (has_table_privilege(current_user, i.inhrelid,
                                     'INSERT, UPDATE, DELETE, TRUNCATE')
                                 OR has_any_column_privilege(current_user, i.inhrelid,
                                     'INSERT, UPDATE')))
              OR has_table_privilege(current_user, 'public.audit_chain_heads',
                                  'SELECT, INSERT, UPDATE, DELETE, TRUNCATE')
              OR has_any_column_privilege(current_user, 'public.audit_chain_heads',
                                  'SELECT, INSERT, UPDATE'))
                 AS "writes_audit_tables!",
             (has_function_privilege(current_user,
                  'public.audit_lock_tip(text, uuid)', 'EXECUTE')
              AND has_function_privilege(current_user,
                  'public.audit_append(text, uuid, bigint, bytea, timestamptz, text, uuid, uuid, jsonb, bytea)',
                  'EXECUTE')) AS "can_append!",
             has_table_privilege(current_user, 'public.audit_events', 'SELECT')
                 AS "can_read_audit!",
             (has_table_privilege(current_user, 'public.tenants', 'SELECT')
              AND has_column_privilege(current_user, 'public.tenants', 'name', 'UPDATE')
              AND has_column_privilege(current_user, 'public.tenants', 'settings', 'UPDATE')
              AND has_column_privilege(current_user, 'public.tenants', 'deleted_at', 'UPDATE')
              AND has_column_privilege(current_user, 'public.tenants', 'deletion_reason', 'UPDATE'))
                 AS "can_update_tenants!",
             COALESCE((SELECT relrowsecurity FROM pg_class
                        WHERE oid = 'public.tenants'::regclass), false)
                 AS "tenants_rls!""#
    )
    .fetch_one(&mut *conn)
    .await?;

    let problems: Vec<&'static str> = [
        (row.superuser, "is a superuser"),
        (row.bypasses_rls, "bypasses row-level security"),
        (
            row.privileged_member,
            "is a member of audit_writer or app_migrator",
        ),
        (
            row.writes_audit_tables,
            "can write audit_events or access audit_chain_heads directly",
        ),
        (
            !row.can_append,
            "cannot execute audit_lock_tip and audit_append",
        ),
        (!row.can_read_audit, "cannot read audit_events"),
        (!row.can_update_tenants, "cannot read and update tenants"),
        (
            !row.tenants_rls,
            "tenants is not protected by row-level security",
        ),
    ]
    .into_iter()
    .filter_map(|(failed, problem)| failed.then_some(problem))
    .collect();

    if problems.is_empty() {
        return Ok(());
    }
    Err(Error::RuntimeRoleUnfit {
        role: row.role,
        problems,
    })
}
