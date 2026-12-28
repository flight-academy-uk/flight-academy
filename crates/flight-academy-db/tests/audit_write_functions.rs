//! `audit_lock_tip` and `audit_append`: the only way to append an audit
//! row. Each refusal, the context check, read scoping, and appending as
//! `app_api`, which does not bypass row-level security.

#![allow(clippy::disallowed_methods)] // Test code: runtime SQL for per-test databases, seeding and catalogue checks.

use flight_academy_core::{TenantId, UserId};
use flight_academy_db::audit::{self, AuditContext};
use flight_academy_db::{Chain, Db};
use flight_academy_test_support::{fresh_db, seed_tenant};
use sqlx::{PgConnection, Postgres, Transaction};
use time::OffsetDateTime;
use uuid::Uuid;

fn member(user_id: UserId, tenant: TenantId) -> AuditContext {
    AuditContext::Subject {
        user_id,
        tenant_id: Some(tenant),
        actor_class: "member",
    }
}

fn sqlstate(err: &sqlx::Error) -> Option<String> {
    err.as_database_error()
        .and_then(|d| d.code())
        .map(|c| c.into_owned())
}

/// A transaction on one connection, switched to `app_api` and given
/// `ctx`: what the API's own role can do.
async fn as_app_api(db: &Db, ctx: AuditContext) -> Transaction<'static, Postgres> {
    let mut tx = db.pool().begin().await.unwrap();
    sqlx::query("SET LOCAL ROLE app_api")
        .execute(&mut *tx)
        .await
        .unwrap();
    audit::set_audit_context(&mut tx, ctx).await.unwrap();
    tx
}

/// The arguments of one `audit_append` call.
#[derive(Clone)]
struct Append {
    chain_kind: &'static str,
    chain_id: Option<Uuid>,
    seq: i64,
    prev_hash: Option<Vec<u8>>,
    occurred_at: OffsetDateTime,
    actor_class: &'static str,
    actor_id: Option<Uuid>,
    tenant_id: Option<Uuid>,
    payload_hash: Option<Vec<u8>>,
}

async fn append(conn: &mut PgConnection, a: &Append) -> Result<Uuid, sqlx::Error> {
    sqlx::query_scalar("SELECT audit_append($1, $2, $3, $4, $5, $6, $7, $8, '{}'::jsonb, $9)")
        .bind(a.chain_kind)
        .bind(a.chain_id)
        .bind(a.seq)
        .bind(&a.prev_hash)
        .bind(a.occurred_at)
        .bind(a.actor_class)
        .bind(a.actor_id)
        .bind(a.tenant_id)
        .bind(&a.payload_hash)
        .fetch_one(conn)
        .await
}

async fn now(conn: &mut PgConnection) -> OffsetDateTime {
    sqlx::query_scalar("SELECT clock_timestamp()")
        .fetch_one(conn)
        .await
        .unwrap()
}

/// `(seq, rows)` of a tenant chain, read as the superuser.
async fn chain_state(db: &Db, tenant: TenantId) -> (i64, i64) {
    sqlx::query_as(
        "SELECT (SELECT seq FROM audit_chain_heads
                  WHERE chain_kind = 'tenant' AND chain_id = $1),
                (SELECT count(*) FROM audit_events
                  WHERE chain_kind = 'tenant' AND chain_id = $1)",
    )
    .bind(tenant.as_uuid())
    .fetch_one(db.pool())
    .await
    .unwrap()
}

/// A tenant whose chain holds one row, a member acting in it, and the
/// arguments of a valid second append. Each refusal test breaks one.
struct Setup {
    db: Db,
    tenant: TenantId,
    user: UserId,
    valid: Append,
}

async fn setup(slug: &str) -> Setup {
    let db = fresh_db().await;
    let tenant = seed_tenant(&db, slug, "Write Functions", "ato").await.id;
    let first = db
        .write_audit_event(
            AuditContext::System,
            Chain::Tenant(tenant),
            serde_json::json!({}),
        )
        .await
        .unwrap();
    let user = UserId::random();
    let valid = Append {
        chain_kind: "tenant",
        chain_id: Some(tenant.as_uuid()),
        seq: 2,
        prev_hash: Some(first.payload_hash),
        occurred_at: first.occurred_at,
        actor_class: "member",
        actor_id: Some(user.as_uuid()),
        tenant_id: Some(tenant.as_uuid()),
        payload_hash: Some(vec![7; 32]),
    };
    Setup {
        db,
        tenant,
        user,
        valid,
    }
}

/// Run `a` as `app_api` acting for `ctx`; expect `code`, and the chain
/// left as it was.
async fn expect_refusal(s: &Setup, ctx: AuditContext, a: Append, code: &str) {
    let before = chain_state(&s.db, s.tenant).await;
    let mut tx = as_app_api(&s.db, ctx).await;
    let mut a = a;
    if a.occurred_at == s.valid.occurred_at {
        a.occurred_at = now(&mut tx).await;
    }
    let err = append(&mut tx, &a).await.expect_err("must be refused");
    assert_eq!(sqlstate(&err).as_deref(), Some(code), "{err:?}");
    drop(tx);
    assert_eq!(
        chain_state(&s.db, s.tenant).await,
        before,
        "chain unchanged"
    );
}

#[tokio::test]
async fn app_api_appends_through_the_functions_without_bypassing_rls() {
    let db = fresh_db().await;
    let tenant = seed_tenant(&db, "via-app-api", "Via App Api", "ato")
        .await
        .id;
    let ctx = member(UserId::random(), tenant);

    let mut tx = as_app_api(&db, ctx).await;
    let first = audit::append_in_tx(
        &mut tx,
        ctx,
        Chain::Tenant(tenant),
        &serde_json::json!({"n": 1}),
    )
    .await
    .expect("first append");
    let second = audit::append_in_tx(
        &mut tx,
        ctx,
        Chain::Tenant(tenant),
        &serde_json::json!({"n": 2}),
    )
    .await
    .expect("second append");
    tx.commit().await.unwrap();

    assert_eq!((first.seq, second.seq), (1, 2));
    assert_eq!(second.prev_hash, Some(first.payload_hash));
    assert_eq!(chain_state(&db, tenant).await, (2, 2));
}

#[tokio::test]
async fn app_api_cannot_write_the_audit_tables_directly() {
    let db = fresh_db().await;
    for statement in [
        "INSERT INTO audit_events (actor_class, chain_kind, chain_id, seq, payload, payload_hash)
         VALUES ('system', 'tenant', gen_random_uuid(), 1, '{}', '\\x00')",
        "SELECT * FROM audit_chain_heads",
        "UPDATE audit_chain_heads SET seq = seq",
    ] {
        let mut tx = as_app_api(&db, AuditContext::System).await;
        let err = sqlx::query(statement)
            .execute(&mut *tx)
            .await
            .expect_err(statement);
        assert_eq!(sqlstate(&err).as_deref(), Some("42501"), "{statement}");
    }
}

#[tokio::test]
async fn a_valid_append_as_app_api_succeeds() {
    let s = setup("valid-append").await;
    let mut tx = as_app_api(&s.db, member(s.user, s.tenant)).await;
    let mut a = s.valid.clone();
    a.occurred_at = now(&mut tx).await;
    append(&mut tx, &a).await.expect("the valid append");
    tx.commit().await.unwrap();
    assert_eq!(chain_state(&s.db, s.tenant).await, (2, 2));
}

#[tokio::test]
async fn fa001_another_tenants_chain() {
    let s = setup("fa001-tenant").await;
    let other = seed_tenant(&s.db, "fa001-other", "Other", "ato").await.id;
    expect_refusal(&s, member(s.user, other), s.valid.clone(), "FA001").await;
}

#[tokio::test]
async fn fa001_another_users_actor_id() {
    let s = setup("fa001-actor").await;
    let a = Append {
        actor_id: Some(Uuid::new_v4()),
        ..s.valid.clone()
    };
    expect_refusal(&s, member(s.user, s.tenant), a, "FA001").await;
}

#[tokio::test]
async fn fa001_a_subject_claiming_the_system_class() {
    let s = setup("fa001-system-class").await;
    let a = Append {
        actor_class: "system",
        actor_id: None,
        ..s.valid.clone()
    };
    expect_refusal(&s, member(s.user, s.tenant), a, "FA001").await;
}

#[tokio::test]
async fn fa001_a_system_transaction_claiming_a_user() {
    let s = setup("fa001-system-ctx").await;
    expect_refusal(&s, AuditContext::System, s.valid.clone(), "FA001").await;
}

#[tokio::test]
async fn fa001_the_platform_chain() {
    let s = setup("fa001-platform").await;
    let a = Append {
        chain_kind: "platform",
        chain_id: None,
        tenant_id: None,
        actor_class: "system",
        actor_id: None,
        ..s.valid.clone()
    };
    expect_refusal(&s, AuditContext::System, a, "FA001").await;
}

#[tokio::test]
async fn fa001_locking_another_tenants_chain() {
    let s = setup("fa001-lock").await;
    let other = seed_tenant(&s.db, "fa001-lock-other", "Other", "ato")
        .await
        .id;
    let mut tx = as_app_api(&s.db, member(s.user, s.tenant)).await;
    let err = sqlx::query("SELECT * FROM audit_lock_tip('tenant', $1)")
        .bind(other.as_uuid())
        .execute(&mut *tx)
        .await
        .expect_err("another tenant's head");
    assert_eq!(sqlstate(&err).as_deref(), Some("FA001"));
}

#[tokio::test]
async fn fa001_staff_on_a_tenant_chain() {
    let s = setup("fa001-staff").await;
    let staff = AuditContext::Subject {
        user_id: s.user,
        tenant_id: Some(s.tenant),
        actor_class: "staff",
    };
    let a = Append {
        actor_class: "staff",
        ..s.valid.clone()
    };
    expect_refusal(&s, staff, a, "FA001").await;
}

/// The actor class is checked against the context, not taken from the
/// caller: a staff transaction cannot pass itself off as a member to
/// reach a tenant chain.
#[tokio::test]
async fn fa001_a_staff_context_passing_the_member_class() {
    let s = setup("fa001-staff-as-member").await;
    let staff = AuditContext::Subject {
        user_id: s.user,
        tenant_id: Some(s.tenant),
        actor_class: "staff",
    };
    expect_refusal(&s, staff, s.valid.clone(), "FA001").await;
}

#[tokio::test]
async fn staff_may_append_to_their_own_user_chain() {
    let db = fresh_db().await;
    let user = UserId::random();
    let staff = AuditContext::Subject {
        user_id: user,
        tenant_id: None,
        actor_class: "staff",
    };
    let mut tx = as_app_api(&db, staff).await;
    audit::append_in_tx(&mut tx, staff, Chain::User(user), &serde_json::json!({}))
        .await
        .expect("staff on their own user chain");
    tx.commit().await.unwrap();
}

/// A database clock that steps backwards (an NTP correction, a restored
/// VM) does not stop audited writes: the next row takes the chain's last
/// time, so times still never go backwards within a chain.
#[tokio::test]
async fn a_clock_that_steps_back_does_not_stop_appends() {
    let s = setup("clock-step").await;
    // Put the chain's last row a minute ahead of the database clock.
    let ahead: OffsetDateTime = sqlx::query_scalar(
        "UPDATE audit_chain_heads SET last_occurred_at = clock_timestamp() + interval '1 minute'
          WHERE chain_kind = 'tenant' AND chain_id = $1
         RETURNING last_occurred_at",
    )
    .bind(s.tenant.as_uuid())
    .fetch_one(s.db.pool())
    .await
    .unwrap();

    let ctx = member(s.user, s.tenant);
    let mut tx = as_app_api(&s.db, ctx).await;
    let event = audit::append_in_tx(
        &mut tx,
        ctx,
        Chain::Tenant(s.tenant),
        &serde_json::json!({}),
    )
    .await
    .expect("append despite the clock being behind the chain");
    tx.commit().await.unwrap();
    assert_eq!(event.seq, 2);
    assert_eq!(event.occurred_at, ahead, "takes the chain's last time");

    // A time beyond both the clock and the chain's last row is still refused.
    let a = Append {
        seq: 3,
        prev_hash: Some(event.payload_hash),
        occurred_at: ahead + time::Duration::hours(1),
        ..s.valid.clone()
    };
    expect_refusal(&s, ctx, a, "FA004").await;
}

#[tokio::test]
async fn fa002_a_seq_that_skips_ahead() {
    let s = setup("fa002").await;
    let a = Append {
        seq: 3,
        ..s.valid.clone()
    };
    expect_refusal(&s, member(s.user, s.tenant), a, "FA002").await;
}

#[tokio::test]
async fn fa002_a_seq_that_repeats() {
    let s = setup("fa002-repeat").await;
    let a = Append {
        seq: 1,
        prev_hash: None,
        ..s.valid.clone()
    };
    expect_refusal(&s, member(s.user, s.tenant), a, "FA002").await;
}

#[tokio::test]
async fn fa003_a_prev_hash_that_is_not_the_tip() {
    let s = setup("fa003").await;
    let a = Append {
        prev_hash: Some(vec![0; 32]),
        ..s.valid.clone()
    };
    expect_refusal(&s, member(s.user, s.tenant), a, "FA003").await;
}

#[tokio::test]
async fn fa004_a_time_before_the_last_row() {
    let s = setup("fa004-past").await;
    let a = Append {
        occurred_at: s.valid.occurred_at - time::Duration::seconds(1),
        ..s.valid.clone()
    };
    expect_refusal(&s, member(s.user, s.tenant), a, "FA004").await;
}

#[tokio::test]
async fn fa004_a_time_in_the_future() {
    let s = setup("fa004-future").await;
    let a = Append {
        occurred_at: OffsetDateTime::now_utc() + time::Duration::hours(1),
        ..s.valid.clone()
    };
    expect_refusal(&s, member(s.user, s.tenant), a, "FA004").await;
}

#[tokio::test]
async fn fa005_a_missing_or_short_hash() {
    let s = setup("fa005").await;
    for hash in [None, Some(vec![7; 31])] {
        let a = Append {
            payload_hash: hash,
            ..s.valid.clone()
        };
        expect_refusal(&s, member(s.user, s.tenant), a, "FA005").await;
    }
}

#[tokio::test]
async fn fa006_a_tenant_id_that_does_not_fit_the_chain() {
    let s = setup("fa006").await;
    let a = Append {
        tenant_id: None,
        ..s.valid.clone()
    };
    expect_refusal(&s, member(s.user, s.tenant), a, "FA006").await;
}

#[tokio::test]
async fn a_fresh_chain_needs_no_lock_call_first() {
    let db = fresh_db().await;
    let tenant = seed_tenant(&db, "self-sufficient", "Self Sufficient", "ato")
        .await
        .id;
    let user = UserId::random();
    let mut tx = as_app_api(&db, member(user, tenant)).await;
    let a = Append {
        chain_kind: "tenant",
        chain_id: Some(tenant.as_uuid()),
        seq: 1,
        prev_hash: None,
        occurred_at: now(&mut tx).await,
        actor_class: "member",
        actor_id: Some(user.as_uuid()),
        tenant_id: Some(tenant.as_uuid()),
        payload_hash: Some(vec![1; 32]),
    };
    append(&mut tx, &a)
        .await
        .expect("first row without audit_lock_tip");
    tx.commit().await.unwrap();
    assert_eq!(chain_state(&db, tenant).await, (1, 1));
}

#[tokio::test]
async fn app_api_reads_only_its_tenant_and_its_own_user_chain() {
    let db = fresh_db().await;
    let alpha = seed_tenant(&db, "read-alpha", "Alpha", "ato").await.id;
    let bravo = seed_tenant(&db, "read-bravo", "Bravo", "ato").await.id;
    let (me, someone) = (UserId::random(), UserId::random());
    for chain in [
        Chain::Tenant(alpha),
        Chain::Tenant(bravo),
        Chain::User(me),
        Chain::User(someone),
    ] {
        db.write_audit_event(AuditContext::System, chain, serde_json::json!({}))
            .await
            .unwrap();
    }

    let visible = |ctx| {
        let db = db.clone();
        async move {
            let mut tx = as_app_api(&db, ctx).await;
            let mut rows: Vec<(String, Uuid)> =
                sqlx::query_as("SELECT chain_kind, chain_id FROM audit_events")
                    .fetch_all(&mut *tx)
                    .await
                    .unwrap();
            rows.sort();
            rows
        }
    };
    assert_eq!(
        visible(member(me, alpha)).await,
        [
            ("tenant".to_owned(), alpha.as_uuid()),
            ("user".to_owned(), me.as_uuid())
        ]
    );
    assert!(visible(AuditContext::System).await.is_empty());
}
