//! Monthly `audit_events` partitions: creating them ahead of time and
//! reporting how far ahead they cover without a gap.

use time::{Duration, OffsetDateTime};

use crate::{Db, Result};

/// How many months ahead partitions are created.
pub const AUDIT_PARTITION_MONTHS_AHEAD: i32 = 3;

/// Below this much unbroken coverage ahead, partition creation has stopped
/// working for weeks and needs attention. Reported as a warning; the
/// instance stays ready.
pub const PARTITION_WARNING_HEADROOM: Duration = Duration::days(60);

/// Below this much unbroken coverage ahead, audited inserts are about to
/// fail and the instance reports not ready. Every instance reads the same
/// partitions, so this takes the service out of rotation and is kept
/// short.
pub const PARTITION_READY_HEADROOM: Duration = Duration::days(3);

/// How far ahead the attached partitions of `audit_events` cover.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PartitionCoverage {
    /// Each attached partition's `[from, to)` bounds.
    bounds: Vec<(OffsetDateTime, OffsetDateTime)>,
    /// A partition whose bounds are not a plain range: a DEFAULT
    /// partition, or `MINVALUE`/`MAXVALUE`. Rows would land somewhere
    /// unexpected, so coverage is not trusted.
    unusual: bool,
}

impl PartitionCoverage {
    /// The end of the unbroken run of partitions that contains `now`, or
    /// `now` itself when no partition contains it.
    pub fn covered_until(&self, now: OffsetDateTime) -> OffsetDateTime {
        let mut sorted = self.bounds.clone();
        sorted.sort();
        let mut cursor = now;
        for (from, to) in sorted {
            if from <= cursor && cursor < to {
                cursor = to;
            }
        }
        cursor
    }

    /// Ready when every bound is a plain range and the run containing
    /// `now` reaches at least [`PARTITION_READY_HEADROOM`] ahead.
    pub fn is_ready(&self, now: OffsetDateTime) -> bool {
        !self.unusual && self.covered_until(now) - now >= PARTITION_READY_HEADROOM
    }

    /// Whether coverage is short of [`PARTITION_WARNING_HEADROOM`], or any
    /// bound is unusual, so partition creation needs looking at.
    pub fn needs_attention(&self, now: OffsetDateTime) -> bool {
        self.unusual || self.covered_until(now) - now < PARTITION_WARNING_HEADROOM
    }
}

impl Db {
    /// Create any missing monthly partition from the current UTC month
    /// through `months_ahead` months ahead, each with its TRUNCATE guard,
    /// as `app_migrator`. Returns how many were created; 0 when all
    /// already exist, or when another session is already doing it.
    /// `months_ahead` must be between 1 and 24.
    ///
    /// Like [`Db::migrate`], this needs migration credentials: a role
    /// that is, or can `SET ROLE` to, `app_migrator`. The API's own role
    /// cannot run it. Fails without waiting long when another session
    /// holds a lock on `audit_events`; callers retry.
    pub async fn ensure_audit_partitions(&self, months_ahead: i32) -> Result<i32> {
        let mut conn = self.pool.acquire().await?.detach();
        sqlx::query!("SET ROLE app_migrator")
            .execute(&mut conn)
            .await?;
        let created = sqlx::query_scalar!(
            r#"SELECT audit_ensure_partitions($1) AS "created!""#,
            months_ahead
        )
        .fetch_one(&mut conn)
        .await?;
        Ok(created)
    }

    /// The bounds of every attached `audit_events` partition.
    pub async fn audit_partition_coverage(&self) -> Result<PartitionCoverage> {
        let rows = sqlx::query!(
            r#"SELECT m[1]::timestamptz AS "from?", m[2]::timestamptz AS "to?"
                 FROM pg_inherits i
                 JOIN pg_class c ON c.oid = i.inhrelid
                 LEFT JOIN LATERAL regexp_match(
                          pg_get_expr(c.relpartbound, c.oid),
                          $$^FOR VALUES FROM \('([^']+)'\) TO \('([^']+)'\)$$) AS m ON true
                WHERE i.inhparent = 'audit_events'::regclass"#
        )
        .fetch_all(&self.pool)
        .await?;
        let mut coverage = PartitionCoverage {
            bounds: Vec::with_capacity(rows.len()),
            unusual: false,
        };
        for row in rows {
            match (row.from, row.to) {
                (Some(from), Some(to)) => coverage.bounds.push((from, to)),
                _ => coverage.unusual = true,
            }
        }
        Ok(coverage)
    }
}

#[cfg(test)]
mod tests {
    use time::macros::datetime;

    use super::*;

    fn months(spans: &[(OffsetDateTime, OffsetDateTime)]) -> PartitionCoverage {
        PartitionCoverage {
            bounds: spans.to_vec(),
            unusual: false,
        }
    }

    const NOW: OffsetDateTime = datetime!(2026-11-23 12:00 UTC);

    #[test]
    fn an_unbroken_run_is_followed_to_its_end() {
        let c = months(&[
            (
                datetime!(2026-12-01 0:00 UTC),
                datetime!(2027-01-01 0:00 UTC),
            ),
            (
                datetime!(2026-11-01 0:00 UTC),
                datetime!(2026-12-01 0:00 UTC),
            ),
            (
                datetime!(2027-01-01 0:00 UTC),
                datetime!(2027-02-01 0:00 UTC),
            ),
        ]);
        assert_eq!(c.covered_until(NOW), datetime!(2027-02-01 0:00 UTC));
        assert!(c.is_ready(NOW) && !c.needs_attention(NOW));

        let end = datetime!(2027-02-01 0:00 UTC);
        let warn = end - PARTITION_WARNING_HEADROOM;
        assert!(!c.needs_attention(warn));
        assert!(c.needs_attention(warn + Duration::minutes(1)));
        assert!(
            c.is_ready(warn + Duration::minutes(1)),
            "a warning, still ready"
        );

        let ready = end - PARTITION_READY_HEADROOM;
        assert!(c.is_ready(ready));
        assert!(!c.is_ready(ready + Duration::minutes(1)));
    }

    #[test]
    fn a_gap_ends_the_run() {
        let c = months(&[
            (
                datetime!(2026-11-01 0:00 UTC),
                datetime!(2026-12-01 0:00 UTC),
            ),
            (
                datetime!(2027-01-01 0:00 UTC),
                datetime!(2027-06-01 0:00 UTC),
            ),
        ]);
        assert_eq!(c.covered_until(NOW), datetime!(2026-12-01 0:00 UTC));
        assert!(c.needs_attention(NOW), "the gap is reported");
        assert!(
            c.is_ready(NOW),
            "about a week left: not yet out of rotation"
        );
        assert!(!c.is_ready(datetime!(2026-11-29 0:00 UTC)));
    }

    #[test]
    fn no_partition_for_now_is_not_ready() {
        let c = months(&[(
            datetime!(2027-01-01 0:00 UTC),
            datetime!(2028-01-01 0:00 UTC),
        )]);
        assert_eq!(c.covered_until(NOW), NOW);
        assert!(!c.is_ready(NOW));
        assert!(!months(&[]).is_ready(NOW));
    }

    #[test]
    fn an_unusual_partition_is_not_ready() {
        let mut c = months(&[(
            datetime!(2026-11-01 0:00 UTC),
            datetime!(2028-01-01 0:00 UTC),
        )]);
        assert!(c.is_ready(NOW));
        c.unusual = true;
        assert!(!c.is_ready(NOW) && c.needs_attention(NOW));
    }
}
