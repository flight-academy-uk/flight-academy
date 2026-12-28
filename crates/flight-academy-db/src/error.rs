//! DB-layer errors. Follows the per-crate Error pattern from
//! `flight-academy-core` (Jeremy Chone / Rust10x — `derive_more::From`,
//! Display-as-Debug). Upstream crates that wrap `Db` calls add their own
//! `From<flight_academy_db::Error>` to lift these into their own enums.

use derive_more::From;

pub type Result<T> = core::result::Result<T, Error>;

#[derive(Debug, From)]
pub enum Error {
    Sqlx(sqlx::Error),
    Migrate(sqlx::migrate::MigrateError),
    /// An audit row's hash input could not be canonicalised (RFC 8785).
    /// Not converted automatically, so other JSON errors never read as
    /// canonicalisation failures.
    #[from(skip)]
    Canonicalise(serde_json::Error),
    /// An audit row's `occurred_at` has no RFC 3339 form (a year outside
    /// 0000-9999, or an offset with a seconds part).
    FormatTimestamp(time::error::Format),
    /// The PostgreSQL server is older than the oldest supported version.
    /// Both values are in `server_version_num` form (180000 is 18.0).
    #[from(skip)]
    ServerVersionUnsupported {
        found: i32,
        minimum: i32,
    },
    /// The pool's session role does not meet the audit chain writer's
    /// invariant (see `audit::verify_pool_role`). Each field names one
    /// capability the writer needs. Every deficit would surface as an
    /// error at the first audited write; pre-flighting them at startup
    /// turns first-traffic failures into refuse-to-start.
    #[from(skip)]
    AuditPoolRoleUnfit {
        role: String,
        can_insert: bool,
        can_select: bool,
        can_write_heads: bool,
        bypasses_rls: bool,
    },
}

impl core::fmt::Display for Error {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for Error {}
