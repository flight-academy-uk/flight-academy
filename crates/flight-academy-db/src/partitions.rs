//! Monthly `audit_events` partitions: creating them ahead of time and
//! reporting how far ahead they cover without a gap.

use time::{Duration, OffsetDateTime};

use crate::{Db, Result};

/// Partitions must cover at least this far ahead, without a gap, for the
/// instance to report ready. Partitions are created further ahead than
/// this, so readiness fails only when creation has stopped working for
/// weeks, well before inserts would fail.
pub const MIN_PARTITION_HEADROOM: Duration = Duration::days(60);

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
    /// `now` reaches at least [`MIN_PARTITION_HEADROOM`] ahead.
    pub fn is_ready(&self, now: OffsetDateTime) -> bool {
        !self.unusual && self.covered_until(now) - now >= MIN_PARTITION_HEADROOM
    }
}

impl Db {
    /// Create any missing monthly partition from the current UTC month
    /// through `months_ahead` months ahead, each with its TRUNCATE guard.
    /// Returns how many were created; 0 when all already exist.
    /// `months_ahead` must be between 1 and 24. Fails without waiting long
    /// when another session holds a lock on `audit_events`; callers retry.
    pub async fn ensure_audit_partitions(&self, months_ahead: i32) -> Result<i32> {
        let created = sqlx::query_scalar!(
            r#"SELECT audit_ensure_partitions($1) AS "created!""#,
            months_ahead
        )
        .fetch_one(&self.pool)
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
        assert!(c.is_ready(NOW));
        let edge = datetime!(2027-02-01 0:00 UTC) - MIN_PARTITION_HEADROOM;
        assert!(c.is_ready(edge));
        assert!(!c.is_ready(edge + Duration::minutes(1)));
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
        assert!(!c.is_ready(NOW));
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
        assert!(!c.is_ready(NOW));
    }
}
