//! Roles, ownership, grants and policies around the audit write path.
//! `schema.sql` is dumped without privileges, so this test is what
//! guards them.

#![allow(clippy::disallowed_methods)] // Test code: runtime SQL for per-test databases, seeding and catalogue checks.

use flight_academy_test_support::fresh_db;

const APPEND: &str =
    "public.audit_append(text, uuid, bigint, bytea, timestamptz, text, uuid, uuid, jsonb, bytea)";
const LOCK_TIP: &str = "public.audit_lock_tip(text, uuid)";
const PERMITS: &str = "public.audit_context_permits(text, uuid)";

#[tokio::test]
async fn audit_writer_cannot_log_in_and_is_subject_to_rls() {
    let db = fresh_db().await;
    let (login, superuser, bypass): (bool, bool, bool) = sqlx::query_as(
        "SELECT rolcanlogin, rolsuper, rolbypassrls FROM pg_roles WHERE rolname = 'audit_writer'",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert!(!login && !superuser && !bypass);
}

#[tokio::test]
async fn the_write_functions_are_owned_by_audit_writer_with_a_fixed_search_path() {
    let db = fresh_db().await;
    for (function, definer) in [(APPEND, true), (LOCK_TIP, true), (PERMITS, false)] {
        let (owner, prosecdef, config): (String, bool, Option<Vec<String>>) = sqlx::query_as(
            "SELECT pg_get_userbyid(proowner), prosecdef, proconfig
               FROM pg_proc WHERE oid = $1::regprocedure",
        )
        .bind(function)
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(owner, "audit_writer", "{function}");
        assert_eq!(prosecdef, definer, "{function}");
        assert_eq!(
            config,
            Some(vec!["search_path=pg_catalog, pg_temp".to_owned()]),
            "{function}"
        );
    }
}

#[tokio::test]
async fn app_api_may_execute_only_the_two_entry_points() {
    let db = fresh_db().await;
    for (function, allowed) in [(APPEND, true), (LOCK_TIP, true), (PERMITS, false)] {
        let (app_api, public): (bool, bool) = sqlx::query_as(
            "SELECT has_function_privilege('app_api', $1, 'EXECUTE'),
                    EXISTS (SELECT 1 FROM pg_proc p, aclexplode(p.proacl) a
                             WHERE p.oid = $1::regprocedure
                               AND a.grantee = 0 AND a.privilege_type = 'EXECUTE')",
        )
        .bind(function)
        .fetch_one(db.pool())
        .await
        .unwrap();
        assert_eq!(app_api, allowed, "{function}");
        assert!(!public, "PUBLIC must not execute {function}");
    }
}

#[tokio::test]
async fn app_api_holds_no_write_privilege_on_the_audit_tables() {
    let db = fresh_db().await;
    let (insert, update, delete, truncate, select, heads, writer, migrator): (
        bool,
        bool,
        bool,
        bool,
        bool,
        bool,
        bool,
        bool,
    ) = sqlx::query_as(
        "SELECT has_table_privilege('app_api', 'audit_events', 'INSERT'),
                has_table_privilege('app_api', 'audit_events', 'UPDATE'),
                has_table_privilege('app_api', 'audit_events', 'DELETE'),
                has_table_privilege('app_api', 'audit_events', 'TRUNCATE'),
                has_table_privilege('app_api', 'audit_events', 'SELECT'),
                has_table_privilege('app_api', 'audit_chain_heads',
                                    'SELECT, INSERT, UPDATE, DELETE, TRUNCATE'),
                pg_has_role('app_api', 'audit_writer', 'MEMBER'),
                pg_has_role('app_api', 'app_migrator', 'MEMBER')",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert!(
        !insert && !update && !delete && !truncate,
        "no direct writes"
    );
    assert!(select, "reads go through the context policy");
    assert!(!heads, "no privilege on audit_chain_heads");
    assert!(!writer, "app_api must not be a member of audit_writer");
    assert!(!migrator, "app_api must not be a member of the table owner");
}

#[tokio::test]
async fn both_audit_tables_force_rls_with_exactly_the_expected_policies() {
    let db = fresh_db().await;
    let forced: Vec<(String, bool)> = sqlx::query_as(
        "SELECT relname::text, relforcerowsecurity FROM pg_class
          WHERE oid IN ('audit_events'::regclass, 'audit_chain_heads'::regclass)
          ORDER BY 1",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(
        forced,
        [
            ("audit_chain_heads".to_owned(), true),
            ("audit_events".to_owned(), true)
        ]
    );

    let policies: Vec<(String, String, String, Vec<String>)> = sqlx::query_as(
        "SELECT tablename::text, policyname::text, cmd, roles::text[]
           FROM pg_policies
          WHERE tablename IN ('audit_events', 'audit_chain_heads')
          ORDER BY 1, 2",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    let expected = [
        (
            "audit_chain_heads",
            "audit_chain_heads_writer",
            "ALL",
            "audit_writer",
        ),
        (
            "audit_events",
            "audit_events_context_read",
            "SELECT",
            "app_api",
        ),
        (
            "audit_events",
            "audit_events_writer_insert",
            "INSERT",
            "audit_writer",
        ),
    ]
    .map(|(t, p, c, r)| (t.to_owned(), p.to_owned(), c.to_owned(), vec![r.to_owned()]));
    assert_eq!(policies, expected);
}

/// The API changes a tenant's name, settings and deletion columns, and
/// nothing else on the row; the id, slug, type and timestamps are not its
/// to change (`updated_at` is set by a trigger, which needs no grant).
#[tokio::test]
async fn app_api_may_update_only_the_tenant_columns_it_changes() {
    let db = fresh_db().await;
    let table_update: bool =
        sqlx::query_scalar("SELECT has_table_privilege('app_api', 'tenants', 'UPDATE')")
            .fetch_one(db.pool())
            .await
            .unwrap();
    assert!(!table_update, "no table-wide UPDATE");

    let updatable: Vec<String> = sqlx::query_scalar(
        "SELECT attname::text FROM pg_attribute
          WHERE attrelid = 'tenants'::regclass AND attnum > 0 AND NOT attisdropped
            AND has_column_privilege('app_api', 'tenants', attname, 'UPDATE')
          ORDER BY attname",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(
        updatable,
        ["deleted_at", "deletion_reason", "name", "settings"]
    );
}

/// Row-level security is on for `tenants`, not forced (the owner's data
/// migrations see every row), with one read and one update policy for
/// `app_api`.
#[tokio::test]
async fn tenants_has_row_level_security_for_app_api() {
    let db = fresh_db().await;
    let (enabled, forced): (bool, bool) = sqlx::query_as(
        "SELECT relrowsecurity, relforcerowsecurity FROM pg_class WHERE oid = 'tenants'::regclass",
    )
    .fetch_one(db.pool())
    .await
    .unwrap();
    assert!(enabled && !forced);
    let policies: Vec<(String, String, Vec<String>)> = sqlx::query_as(
        "SELECT policyname::text, cmd, roles::text[] FROM pg_policies
          WHERE tablename = 'tenants' ORDER BY policyname",
    )
    .fetch_all(db.pool())
    .await
    .unwrap();
    assert_eq!(
        policies,
        [
            (
                "tenants_context_read".to_owned(),
                "SELECT".to_owned(),
                vec!["app_api".to_owned()]
            ),
            (
                "tenants_context_update".to_owned(),
                "UPDATE".to_owned(),
                vec!["app_api".to_owned()]
            ),
        ]
    );
}
