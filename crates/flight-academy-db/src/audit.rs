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
//! locks that row (`SELECT ... FOR UPDATE`) at READ COMMITTED, so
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

impl Db {
    /// Append a row to `chain` in its own transaction. See
    /// [`Db::write_tenant_audit_event`] for the arguments and the pool-role
    /// invariant, which apply unchanged.
    pub async fn write_audit_event(
        &self,
        chain: Chain,
        actor_class: &'static str,
        actor_id: Option<UserId>,
        payload: serde_json::Value,
    ) -> Result<AuditEvent> {
        let mut tx = self.begin_audited().await?;
        let event = append_in_tx(&mut tx, chain, actor_class, actor_id, &payload).await?;
        tx.commit().await?;
        Ok(event)
    }

    /// Append a row to the tenant audit chain. The chain is selected by
    /// `tenant_id`; `chain_kind` is `'tenant'`. Returns the new row's
    /// `(id, occurred_at, payload_hash, prev_hash)` — useful for response
    /// envelopes and for tests that want to verify chain linkage without
    /// re-querying.
    ///
    /// `actor_class` must be one of `"member"` / `"staff"` / `"system"`
    /// (the audit_events CHECK constraint). Invariant is enforced at the
    /// DB layer; passing anything else surfaces as an Sqlx error. A
    /// type-level guard (an `ActorClass` enum) would be more Rustic;
    /// adding it requires moving `flight_academy_auth::ActorClass` to
    /// `flight-academy-core` so this crate can depend on it without a
    /// dependency cycle. Tracked for a follow-up PR; the DB CHECK is
    /// the load-bearing defence until then.
    ///
    /// # Pool-role invariant
    ///
    /// The transaction comes from `Db::begin_audited`, which begins it on
    /// the pool's session role directly, **not** through `begin_tenant`.
    /// Two reasons:
    ///
    /// 1. `audit_chain_heads` has row-level security enabled and no policy,
    ///    so only a role that bypasses RLS can read or advance a head.
    /// 2. There is no INSERT policy on `audit_events` for `app_api` today,
    ///    so an INSERT under that role would be denied.
    ///
    /// The audit writer therefore **requires** the pool's session role to
    /// bypass RLS (checked at startup by [`verify_pool_role`]). If the pool
    /// is ever hardened to connect as a role that does not bypass RLS, an
    /// INSERT and SELECT policy for the audit chain writer must be added
    /// first. The same holds for every caller of
    /// [`write_tenant_audit_event_in_tx`]: [`Db::update_tenant`] and
    /// [`Db::soft_delete_tenant`] run it inside `Db::begin_audited` for
    /// this reason.
    pub async fn write_tenant_audit_event(
        &self,
        actor_class: &'static str,
        actor_id: Option<UserId>,
        tenant_id: TenantId,
        payload: serde_json::Value,
    ) -> Result<AuditEvent> {
        self.write_audit_event(Chain::Tenant(tenant_id), actor_class, actor_id, payload)
            .await
    }
}

/// Append a tenant-chain audit row inside an existing caller-owned
/// transaction. Used by mutation handlers (PATCH, DELETE, …) that need
/// the audit row and the mutation to commit or fail together — calling
/// [`Db::write_tenant_audit_event`] alongside an UPDATE in two separate
/// transactions risks the mutation committing while the audit insert
/// fails (or vice versa), breaking the regulator-facing guarantee that
/// every state change has a corresponding audit row.
///
/// # Caller responsibilities
///
/// * Open the transaction at READ COMMITTED, as `Db::begin_audited`
///   does. Under REPEATABLE READ or SERIALIZABLE, a writer that waited for
///   the chain head would fail with a serialization error when the holder
///   commits.
/// * Call this after locking or changing the domain rows, as the last
///   statement before commit, so the chain head is locked last and held
///   only for the append.
/// * Open the transaction on a pool role that bypasses RLS (see the
///   pool-role invariant on
///   [`Db::write_tenant_audit_event`]).
pub async fn write_tenant_audit_event_in_tx(
    conn: &mut sqlx::PgConnection,
    actor_class: &'static str,
    actor_id: Option<UserId>,
    tenant_id: TenantId,
    payload: &serde_json::Value,
) -> Result<AuditEvent> {
    append_in_tx(
        conn,
        Chain::Tenant(tenant_id),
        actor_class,
        actor_id,
        payload,
    )
    .await
}

/// Append a row to `chain` inside a caller-owned transaction, under the
/// same caller responsibilities as [`write_tenant_audit_event_in_tx`].
async fn append_in_tx(
    conn: &mut sqlx::PgConnection,
    chain: Chain,
    actor_class: &'static str,
    actor_id: Option<UserId>,
    payload: &serde_json::Value,
) -> Result<AuditEvent> {
    // Audit rows and their hash input hold bare UUIDs: the canonical row is
    // part of the chain format and must not change with the wire form.
    let actor_id = actor_id.map(|id| id.as_uuid());
    let (chain_kind, chain_id, tenant_id) = (chain.kind(), chain.id(), chain.tenant_id());

    // Lock this chain's head, creating it on the chain's first append.
    // Under READ COMMITTED a writer that waits here resumes with the head
    // as the previous holder committed it.
    let head = lock_chain_head(conn, chain_kind, chain_id).await?;
    let prev_hash = head.tip_hash;
    let seq = head.seq + 1;

    // Read after the lock, so a writer that began earlier but waited does
    // not record a time older than the row it links to.
    let occurred_at: OffsetDateTime = sqlx::query_scalar!(r#"SELECT clock_timestamp() AS "now!""#)
        .fetch_one(&mut *conn)
        .await?;

    // UUID v4 (random) here, deliberately not v7. The row's primary key is
    // `(occurred_at, id)`: the timestamp already carries the time, and `id`
    // only breaks ties within a partition. Putting a coarse insert time
    // into the id as well (as v7 does) would add nothing and would make
    // ids guessable.
    let row_id = Uuid::new_v4();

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

    sqlx::query!(
        "INSERT INTO audit_events
            (id, occurred_at, actor_class, actor_id, tenant_id,
             chain_kind, chain_id, seq, prev_hash, payload, payload_hash)
         VALUES
            ($1, $2, $3, $4, $5,
             $6, $7, $8, $9, $10, $11)",
        row_id,
        occurred_at,
        actor_class,
        actor_id,
        tenant_id,
        chain_kind,
        chain_id,
        seq,
        prev_hash.as_deref(),
        payload,
        &payload_hash
    )
    .execute(&mut *conn)
    .await?;

    sqlx::query!(
        "UPDATE audit_chain_heads
            SET seq              = $3,
                tip_hash         = $4,
                last_occurred_at = $5
          WHERE chain_kind = $1 AND chain_id = $2",
        chain_kind,
        chain_id,
        seq,
        &payload_hash,
        occurred_at
    )
    .execute(&mut *conn)
    .await?;

    Ok(AuditEvent {
        id: row_id,
        seq,
        occurred_at,
        payload_hash,
        prev_hash,
    })
}

/// The tip of a chain, read from its locked `audit_chain_heads` row.
struct ChainHead {
    /// Rows appended so far; 0 for an empty chain.
    seq: i64,
    /// `None` while the chain has no rows.
    tip_hash: Option<Vec<u8>>,
}

/// Lock a chain's head row until the transaction ends, creating the row
/// first if this is the chain's first append. Two first appends racing to
/// create it both end up locking the same row: the loser's
/// `ON CONFLICT DO NOTHING` waits for the winner and then does nothing.
async fn lock_chain_head(
    conn: &mut sqlx::PgConnection,
    chain_kind: &str,
    chain_id: Uuid,
) -> Result<ChainHead> {
    loop {
        let head = sqlx::query_as!(
            ChainHead,
            "SELECT seq, tip_hash FROM audit_chain_heads
              WHERE chain_kind = $1 AND chain_id = $2
                FOR UPDATE",
            chain_kind,
            chain_id
        )
        .fetch_optional(&mut *conn)
        .await?;
        if let Some(head) = head {
            return Ok(head);
        }
        sqlx::query!(
            "INSERT INTO audit_chain_heads (chain_kind, chain_id)
             VALUES ($1, $2)
             ON CONFLICT (chain_kind, chain_id) DO NOTHING",
            chain_kind,
            chain_id
        )
        .execute(&mut *conn)
        .await?;
    }
}

/// Verify that the given connection's session role can drive the audit
/// chain writer. Designed to be called once at process startup against a
/// connection acquired from the same pool the writer will use.
///
/// Four capabilities are checked, against `current_user` on `conn`:
///
/// 1. **INSERT grant** on `audit_events` — without this the writer's
///    INSERT fails immediately with a SQL error. Loud failure at first
///    write; checking at startup turns it into refuse-to-start.
/// 2. **SELECT grant** on `audit_events`, which the chain verifier and the
///    tenant audit count read. Same loud-failure shape as INSERT.
/// 3. **SELECT, INSERT and UPDATE grants** on `audit_chain_heads`, which
///    every append locks, creates on a chain's first write, and advances.
/// 4. **RLS bypass** — `rolbypassrls OR rolsuper` on the row in
///    `pg_roles` matching `current_user`. `audit_chain_heads` has RLS
///    enabled and forced with no policy, so without bypass every head
///    lookup finds nothing and the first INSERT of a head is refused.
///
/// PG semantics note: role attributes (BYPASSRLS, SUPERUSER) do not
/// inherit through `GRANT role TO role` — only the role's own row in
/// `pg_roles` matters. Checking `current_user` directly is therefore
/// correct.
///
/// Failures produce [`Error::AuditPoolRoleUnfit`] carrying which
/// specific capabilities were missing, so the operator log line is
/// actionable.
pub async fn verify_pool_role(conn: &mut sqlx::PgConnection) -> Result<()> {
    let row = sqlx::query!(
        r#"SELECT
             current_user::text AS "role!",
             has_table_privilege(current_user, 'audit_events', 'INSERT') AS "can_insert!",
             has_table_privilege(current_user, 'audit_events', 'SELECT') AS "can_select!",
             has_table_privilege(current_user, 'audit_chain_heads', 'SELECT, INSERT, UPDATE')
                 AS "can_write_heads!",
             COALESCE(
                 (SELECT rolbypassrls OR rolsuper FROM pg_roles WHERE rolname = current_user),
                 false
             ) AS "bypasses_rls!""#
    )
    .fetch_one(&mut *conn)
    .await?;
    let (role, can_insert, can_select, can_write_heads, bypasses_rls) = (
        row.role,
        row.can_insert,
        row.can_select,
        row.can_write_heads,
        row.bypasses_rls,
    );

    if can_insert && can_select && can_write_heads && bypasses_rls {
        return Ok(());
    }
    Err(Error::AuditPoolRoleUnfit {
        role,
        can_insert,
        can_select,
        can_write_heads,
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
