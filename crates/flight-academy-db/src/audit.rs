//! Tamper-evident audit-chain writer per ADR-004 §D + ADR-009 §C.
//!
//! Each `audit_events` row stores
//!
//! ```text
//! payload_hash = SHA-256(canonical_json(row_input) || prev_hash)
//! ```
//!
//! where:
//!
//! * `canonical_json` is RFC 8785 (JCS) over
//!   `{occurred_at, actor_class, actor_id, tenant_id, chain_kind, chain_id, seq, payload}`.
//!   `id` and `payload_hash` are deliberately excluded from the canonical
//!   input — `id` is `gen_random_uuid` (not chain-meaningful) and
//!   `payload_hash` is the output of the hash, not an input to it.
//! * `prev_hash` is the `payload_hash` of the previous row appended to the
//!   same `(chain_kind, chain_id)` chain, as recorded in the chain's
//!   `audit_chain_heads` row. `NULL` for the first row in a chain. When
//!   `NULL`, the second hasher update is a no-op — the canonical input
//!   alone determines the first hash.
//!
//! `seq` is the row's position in its chain (1, 2, 3 ...), assigned from
//! the head under the same lock, and chains are read in `seq` order.
//! Reordering rows is already caught by `prev_hash`; hashing `seq` means a
//! row's position is authenticated by its own hash, without its neighbour,
//! so a partial segment of a chain can be re-walked on its own (ADR-004
//! §D). `seq` reaches JCS as a JSON number, so values above 2^53 are not
//! guaranteed to canonicalise distinctly.
//!
//! Changing the hash input changes the chain format. `seq` joined it
//! before any release shipped, so every stored row uses this form.
//!
//! ## Hash agility
//!
//! The canonical input is the persisted constituent fields, not the bytes
//! themselves. Future algorithm migration walks each chain under the new
//! `H` without storing anything additional today. The trigger event is
//! `ALTER TABLE audit_events ADD COLUMN payload_hash_algo text DEFAULT 'sha256'`
//! plus a new writer backend; the existing schema is implicitly
//! algorithm-v1 = SHA-256.
//!
//! ## Concurrency
//!
//! Each chain has one `audit_chain_heads` row holding its tip. An append
//! goes through two `SECURITY DEFINER` functions owned by `audit_writer`:
//! `audit_lock_tip` locks the head (`SELECT ... FOR UPDATE`) and
//! `audit_append` inserts the row only if it extends the chain exactly
//! and fits the transaction's [`AuditContext`]. The session role needs
//! EXECUTE on them and nothing on either table. The lock is taken at
//! READ COMMITTED, so
//! concurrent appends to one chain queue and each one links to the row the
//! previous lock holder committed. None fails for contention, and the chain
//! cannot fork. Appends to different chains do not wait for each other.
//!
//! `occurred_at` is `clock_timestamp()` read while the head is locked, so
//! within a chain it increases in append order unless the database clock
//! steps backwards. It orders nothing: the chain is ordered by `seq`.
//!
//! Every audited write locks its domain rows first and the chain head
//! last, which keeps the lock order fixed and the head held only for the
//! append itself.

use flight_academy_core::{TenantId, UserId};
use serde::Serialize;
use sha2::{Digest, Sha256};
use time::OffsetDateTime;
use uuid::Uuid;

use crate::{Db, Error, Result};

/// What gets fed into `serde_jcs::to_vec` to produce the canonical bytes
/// the hash covers. Field order is the struct's declaration order, but
/// JCS canonicalisation sorts object keys lexicographically — the
/// declaration order is for readability, not protocol correctness.
#[derive(Debug, Serialize)]
struct CanonicalAuditRow<'a> {
    occurred_at: String,
    actor_class: &'a str,
    actor_id: Option<Uuid>,
    tenant_id: Option<Uuid>,
    chain_kind: &'a str,
    chain_id: Option<Uuid>,
    seq: i64,
    payload: &'a serde_json::Value,
}

/// The chain-meaningful fields of a freshly-written row. Returned so
/// callers can record the audit-id on whatever they were doing (an HTTP
/// response, a logged event) and so chain-walkers in tests can verify
/// linkage without re-querying.
#[derive(Debug, Clone)]
pub struct AuditEvent {
    pub id: Uuid,
    /// Position in its chain: 1 for the first row, then one more per
    /// append. Chains are ordered by `seq`, not by `occurred_at`.
    pub seq: i64,
    pub occurred_at: OffsetDateTime,
    pub payload_hash: Vec<u8>,
    /// `None` when this was the first row in the chain.
    pub prev_hash: Option<Vec<u8>>,
}

/// The chain an audit row is appended to (ADR-009 §C). Each has its own
/// `audit_chain_heads` row, so appends to different chains never wait for
/// each other.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Chain {
    /// A tenant's chain. Its rows carry `tenant_id`, so RLS shows them in
    /// that tenant's context.
    Tenant(TenantId),
    /// A user's own chain, for events with no tenant context.
    User(UserId),
}

impl Chain {
    fn kind(self) -> &'static str {
        match self {
            Self::Tenant(_) => "tenant",
            Self::User(_) => "user",
        }
    }

    fn id(self) -> Uuid {
        match self {
            Self::Tenant(id) => id.as_uuid(),
            Self::User(id) => id.as_uuid(),
        }
    }

    fn tenant_id(self) -> Option<Uuid> {
        match self {
            Self::Tenant(id) => Some(id.as_uuid()),
            Self::User(_) => None,
        }
    }
}

/// Who an audited transaction acts for (ADR-004 §D). It decides the
/// actor fields of every row the transaction appends, and it is set as
/// transaction-local settings (user, actor class, tenant) that
/// `audit_append` checks each row against, so a row written to another
/// tenant's chain, or attributed to another user or actor class, is
/// refused with SQLSTATE `FA001`.
///
/// The check catches application mistakes. The settings are written by
/// the application, so it does not constrain a compromised one; the hash
/// chain and its verifier cover that case.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum AuditContext {
    /// An authenticated subject: build it from the request's subject,
    /// never from the chain being written. Rows may go to `tenant_id`'s
    /// chain (when set) or to `user_id`'s own chain, attributed to
    /// `user_id` with `actor_class` `"member"` or `"staff"`.
    Subject {
        user_id: UserId,
        tenant_id: Option<TenantId>,
        actor_class: &'static str,
    },
    /// Work no subject asked for: seeds, background jobs, key-store
    /// events. Rows carry `actor_class` `"system"` and no actor, and may
    /// go to any tenant or user chain.
    System,
}

impl AuditContext {
    fn actor_class(self) -> &'static str {
        match self {
            Self::Subject { actor_class, .. } => actor_class,
            Self::System => "system",
        }
    }

    fn actor_id(self) -> Option<Uuid> {
        match self {
            Self::Subject { user_id, .. } => Some(user_id.as_uuid()),
            Self::System => None,
        }
    }

    /// The `app.current_user`, `app.current_actor_class` and
    /// `app.current_tenant` values; empty means absent.
    fn settings(self) -> (String, &'static str, String) {
        match self {
            Self::Subject {
                user_id,
                tenant_id,
                actor_class,
            } => (
                user_id.as_uuid().to_string(),
                actor_class,
                tenant_id
                    .map(|t| t.as_uuid().to_string())
                    .unwrap_or_default(),
            ),
            Self::System => (String::new(), "", String::new()),
        }
    }
}

/// Set `ctx` on the current transaction with transaction-local
/// `set_config`, so it resets at commit or rollback and cannot reach the
/// next user of a pooled connection. `Db`'s own audited writes call this
/// when they begin; a caller that opens its own transaction calls it
/// before [`append_in_tx`].
pub async fn set_audit_context(conn: &mut sqlx::PgConnection, ctx: AuditContext) -> Result<()> {
    let (user, actor_class, tenant) = ctx.settings();
    sqlx::query!(
        "SELECT set_config('app.current_user', $1, true) AS user_setting,
                set_config('app.current_actor_class', $2, true) AS class_setting,
                set_config('app.current_tenant', $3, true) AS tenant_setting",
        user,
        actor_class,
        tenant
    )
    .fetch_one(conn)
    .await?;
    Ok(())
}

impl Db {
    /// Append a row to `chain` in its own transaction, acting for `ctx`.
    pub async fn write_audit_event(
        &self,
        ctx: AuditContext,
        chain: Chain,
        payload: serde_json::Value,
    ) -> Result<AuditEvent> {
        let mut tx = self.begin_audited(ctx).await?;
        let event = append_in_tx(&mut tx, ctx, chain, &payload).await?;
        tx.commit().await?;
        Ok(event)
    }
}

/// Append a row to `chain` inside a caller-owned transaction, through
/// `audit_lock_tip` and `audit_append`. Used where the audit row and a
/// mutation must commit or fail together, so a state change never lands
/// without its audit row (or the reverse).
///
/// # Caller responsibilities
///
/// * Open the transaction at READ COMMITTED and set the same `ctx` on it
///   with [`set_audit_context`]. Under REPEATABLE
///   READ or SERIALIZABLE, a writer that waited for the chain head would
///   fail with a serialization error when the holder commits.
/// * Call this after locking or changing the domain rows, as the last
///   statement before commit, so the chain head is locked last and held
///   only for the append.
///
/// The session role needs EXECUTE on the two functions and nothing on
/// `audit_events` or `audit_chain_heads`.
pub async fn append_in_tx(
    conn: &mut sqlx::PgConnection,
    ctx: AuditContext,
    chain: Chain,
    payload: &serde_json::Value,
) -> Result<AuditEvent> {
    // Audit rows and their hash input hold bare UUIDs: the canonical row is
    // part of the chain format and must not change with the wire form.
    let (chain_kind, chain_id, tenant_id) = (chain.kind(), chain.id(), chain.tenant_id());
    let (actor_class, actor_id) = (ctx.actor_class(), ctx.actor_id());

    // Locks this chain's head until the transaction ends, creating it on
    // the chain's first append, and reads the clock after the lock. Under
    // READ COMMITTED a writer that waits here resumes with the head as the
    // previous holder committed it.
    let tip = sqlx::query!(
        r#"SELECT seq AS "seq!", tip_hash, occurred_at AS "occurred_at!"
             FROM audit_lock_tip($1, $2)"#,
        chain_kind,
        chain_id
    )
    .fetch_one(&mut *conn)
    .await?;
    let (seq, prev_hash, occurred_at) = (tip.seq + 1, tip.tip_hash, tip.occurred_at);

    let payload_hash = payload_hash(
        &HashInput {
            occurred_at,
            actor_class,
            actor_id,
            tenant_id,
            chain_kind,
            chain_id: Some(chain_id),
            seq,
            payload,
        },
        prev_hash.as_deref(),
    )?;

    // The row id is a random UUID chosen by the function. The primary key
    // is `(occurred_at, id)`: the timestamp already carries the time, and
    // `id` only breaks ties within a partition.
    let id = sqlx::query_scalar!(
        r#"SELECT audit_append($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) AS "id!""#,
        chain_kind,
        chain_id,
        seq,
        prev_hash.as_deref(),
        occurred_at,
        actor_class,
        actor_id,
        tenant_id,
        payload,
        &payload_hash
    )
    .fetch_one(&mut *conn)
    .await?;

    Ok(AuditEvent {
        id,
        seq,
        occurred_at,
        payload_hash,
        prev_hash,
    })
}

/// Verify that the given connection's session role can drive the audit
/// chain writer and the tenant mutations that run beside it. Designed to
/// be called once at process startup against a connection acquired from
/// the same pool the writer will use.
///
/// Three capabilities are checked, against `current_user` on `conn`:
///
/// 1. **EXECUTE** on `audit_lock_tip` and `audit_append`, the only way to
///    append. Without it the first audited write fails; checking at
///    startup turns that into refuse-to-start.
/// 2. **SELECT** on `audit_events`, which the tenant audit count reads.
/// 3. **RLS bypass** (`rolbypassrls OR rolsuper` on the row in `pg_roles`
///    matching `current_user`). Audited tenant mutations run on the
///    pool's session role, outside a tenant's row-level security scope.
///    Role attributes do not inherit through `GRANT role TO role`, so
///    only the role's own row matters.
///
/// Failures produce [`Error::AuditPoolRoleUnfit`] naming each missing
/// capability, so the operator log line is actionable.
pub async fn verify_pool_role(conn: &mut sqlx::PgConnection) -> Result<()> {
    let row = sqlx::query!(
        r#"SELECT
             current_user::text AS "role!",
             (has_function_privilege(current_user,
                  'public.audit_lock_tip(text, uuid)', 'EXECUTE')
              AND has_function_privilege(current_user,
                  'public.audit_append(text, uuid, bigint, bytea, timestamptz, text, uuid, uuid, jsonb, bytea)',
                  'EXECUTE')) AS "can_append!",
             has_table_privilege(current_user, 'audit_events', 'SELECT') AS "can_select!",
             COALESCE(
                 (SELECT rolbypassrls OR rolsuper FROM pg_roles WHERE rolname = current_user),
                 false
             ) AS "bypasses_rls!""#
    )
    .fetch_one(&mut *conn)
    .await?;
    let (role, can_append, can_select, bypasses_rls) =
        (row.role, row.can_append, row.can_select, row.bypasses_rls);

    if can_append && can_select && bypasses_rls {
        return Ok(());
    }
    Err(Error::AuditPoolRoleUnfit {
        role,
        can_append,
        can_select,
        bypasses_rls,
    })
}

/// The persisted fields of one `audit_events` row that its hash covers.
/// Fields are public so a verifier can build one from a stored row.
#[derive(Debug, Clone, Copy)]
pub struct HashInput<'a> {
    pub occurred_at: OffsetDateTime,
    pub actor_class: &'a str,
    pub actor_id: Option<Uuid>,
    pub tenant_id: Option<Uuid>,
    pub chain_kind: &'a str,
    pub chain_id: Option<Uuid>,
    pub seq: i64,
    pub payload: &'a serde_json::Value,
}

/// Derive a row's `payload_hash` from its persisted fields and the
/// previous row's hash. The writer computes every row's hash with this
/// function, and chain-integrity verifiers (tests today, the periodic
/// audit verifier per ADR-004 §D later) use it to detect rows whose
/// fields, position or link were altered after insert.
///
/// A free function rather than a `Db` method: it is pure compute, and a
/// `Db` method would suggest a database round trip.
///
/// The inputs must be exactly the values that were inserted.
pub fn payload_hash(row: &HashInput<'_>, prev_hash: Option<&[u8]>) -> Result<Vec<u8>> {
    // RFC 3339 with UTC offset: a deterministic byte sequence independent
    // of PostgreSQL locale or session timezone. A value with no RFC 3339
    // form (possible in a stored row, never from the writer) is an error,
    // so a verifier reports it rather than aborting.
    let occurred_at = row
        .occurred_at
        .format(&time::format_description::well_known::Rfc3339)?;
    let canonical = serde_jcs::to_vec(&CanonicalAuditRow {
        occurred_at,
        actor_class: row.actor_class,
        actor_id: row.actor_id,
        tenant_id: row.tenant_id,
        chain_kind: row.chain_kind,
        chain_id: row.chain_id,
        seq: row.seq,
        payload: row.payload,
    })
    .map_err(Error::Canonicalise)?;
    // SHA-256(canonical || prev_hash). For a chain's first row prev_hash
    // is NULL and the second update is skipped; NULL is stored distinctly
    // from an empty BYTEA, so the two cannot be confused.
    let mut hasher = Sha256::new();
    hasher.update(&canonical);
    if let Some(p) = prev_hash {
        hasher.update(p);
    }
    Ok(hasher.finalize().to_vec())
}

#[cfg(test)]
mod tests {
    use super::{HashInput, payload_hash};
    use time::macros::datetime;
    use uuid::{Uuid, uuid};

    const ACTOR: Uuid = uuid!("11111111-1111-4111-8111-111111111111");
    const TENANT: Uuid = uuid!("22222222-2222-4222-8222-222222222222");
    const USER: Uuid = uuid!("33333333-3333-4333-8333-333333333333");

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn a_timestamp_with_no_rfc_3339_form_is_an_error_not_a_panic() {
        let payload = serde_json::json!({"k": "v"});
        let mut row = tenant_row(1, &payload);
        // An offset with a seconds part has no RFC 3339 form.
        row.occurred_at = datetime!(2027-01-01 0:00 +00:00:30);
        assert!(matches!(
            payload_hash(&row, None),
            Err(crate::Error::FormatTimestamp(_))
        ));
    }

    #[test]
    fn known_answer_pins_number_format_and_utf16_key_order() {
        // RFC 8785 sorts keys by UTF-16 code units, so the emoji (a
        // surrogate pair from 0xD83D) sorts before U+FB01, unlike
        // code-point order. Numbers use ECMAScript form: 1e21 is "1e+21".
        let payload = serde_json::json!({
            "z": "\u{20ac}",
            "\u{e9}": 1.5,
            "\u{fb01}": 0.1,
            "\u{1F600}": true,
            "n": 1e21,
        });
        assert_eq!(
            hex(&payload_hash(&tenant_row(1, &payload), None).unwrap()),
            "db162894fb675657827ad13b018dc047dbb5966f97acb1b6204b6c9f2d732077"
        );
    }

    fn tenant_row(seq: i64, payload: &serde_json::Value) -> HashInput<'_> {
        HashInput {
            occurred_at: datetime!(2027-01-01 0:00 UTC),
            actor_class: "member",
            actor_id: Some(ACTOR),
            tenant_id: Some(TENANT),
            chain_kind: "tenant",
            chain_id: Some(TENANT),
            seq,
            payload,
        }
    }

    // Known answers computed independently of this code: SHA-256 over the
    // RFC 8785 form of each row, followed by the previous row's hash.
    #[test]
    fn known_answers_pin_the_chain_format() {
        let first = serde_json::json!({"action": "create", "n": 1});
        let h1 = payload_hash(&tenant_row(1, &first), None).unwrap();
        assert_eq!(
            hex(&h1),
            "9fc61f3dfb474f7d54ca5d3b17a1a63dc26e3def59b84a16b50d6fdca36589ee"
        );

        let second = serde_json::json!({"action": "update", "n": 2});
        let h2 = payload_hash(&tenant_row(2, &second), Some(&h1)).unwrap();
        assert_eq!(
            hex(&h2),
            "b5b66be429e80676ba47b5d19b44aea313695b3063217b8de40833258c141b14"
        );

        // A user chain with no actor and no tenant: both encode as null.
        let payload = serde_json::json!({"k": "v"});
        let system = HashInput {
            occurred_at: datetime!(2027-01-01 0:00 UTC),
            actor_class: "system",
            actor_id: None,
            tenant_id: None,
            chain_kind: "user",
            chain_id: Some(USER),
            seq: 1,
            payload: &payload,
        };
        assert_eq!(
            hex(&payload_hash(&system, None).unwrap()),
            "d7218c8dd22a6a0a28e5eeb2a30cb7d05d843887d3158191629d938499951d31"
        );
    }
}
