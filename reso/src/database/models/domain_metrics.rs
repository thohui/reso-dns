use std::collections::HashSet;

use rusqlite::params;

use crate::database::{DatabaseError, MetricsDatabasePool};

pub struct DomainMetrics {
    /// Timestamp of the start of this bucket, in milliseconds since epoch.
    pub bucket_ts: i64,
    /// Queried domain name (qname).
    pub qname: String,
    /// Total number of queries for this domain in this bucket.
    pub total_count: i64,
    /// Total number of blocked queries for this domain in this bucket.
    pub blocked_count: i64,
}

impl DomainMetrics {
    pub fn empty(bucket_ts: i64, qname: String) -> Self {
        Self {
            bucket_ts,
            qname,
            total_count: 0,
            blocked_count: 0,
        }
    }
}

/// Batch upsert a list of domain metrics. On conflict of (bucket_ts, qname), the counts will be summed.
pub async fn batch_upsert(db: &MetricsDatabasePool, rows: Vec<DomainMetrics>) -> Result<(), DatabaseError> {
    if rows.is_empty() {
        return Ok(());
    }

    db.interact(move |c| {
        let tx = c.transaction()?;
        {
            let mut insert_domain = tx.prepare("INSERT OR IGNORE INTO domains (name) VALUES (?1)")?;
            for name in rows.iter().map(|r| r.qname.as_str()).collect::<HashSet<_>>() {
                insert_domain.execute(params![name])?;
            }

            let mut stmt = tx.prepare(
                "INSERT INTO metrics_by_domain (bucket_ts, domain_id, total_count, blocked_count)
                 VALUES (?1, (SELECT id FROM domains WHERE name = ?2), ?3, ?4)
                 ON CONFLICT(bucket_ts, domain_id) DO UPDATE SET
                     total_count = total_count + excluded.total_count,
                     blocked_count = blocked_count + excluded.blocked_count",
            )?;
            for r in &rows {
                stmt.execute(params![r.bucket_ts, r.qname, r.total_count, r.blocked_count])?;
            }
        }
        tx.commit()?;
        Ok(())
    })
    .await?;
    Ok(())
}

/// List the top domains by total query count since the given timestamp, ordered by count desc.
pub async fn top_domains(
    db: &MetricsDatabasePool,
    since: i64,
    limit: i64,
) -> Result<Vec<(String, i64)>, DatabaseError> {
    db.interact(move |c| {
        let mut stmt = c.prepare(
            "SELECT d.name, SUM(m.total_count) as count
                 FROM metrics_by_domain m
                 JOIN domains d ON d.id = m.domain_id
                 WHERE m.bucket_ts >= ?1
                 GROUP BY m.domain_id
                 ORDER BY count DESC
                 LIMIT ?2",
        )?;
        let iter = stmt.query_map(params![since, limit], |r| Ok((r.get(0)?, r.get(1)?)))?;
        iter.collect()
    })
    .await
}

/// List the top domains by blocked query count since the given timestamp, ordered by count desc.
pub async fn top_blocked(
    db: &MetricsDatabasePool,
    since: i64,
    limit: i64,
) -> Result<Vec<(String, i64)>, DatabaseError> {
    db.interact(move |c| {
        let mut stmt = c.prepare(
            "SELECT d.name, SUM(m.blocked_count) as count
                 FROM metrics_by_domain m
                 JOIN domains d ON d.id = m.domain_id
                 WHERE m.bucket_ts >= ?1 AND m.blocked_count > 0
                 GROUP BY m.domain_id
                 ORDER BY count DESC
                 LIMIT ?2",
        )?;
        let iter = stmt.query_map(params![since, limit], |r| Ok((r.get(0)?, r.get(1)?)))?;
        iter.collect()
    })
    .await
}

/// Compress old metric buckets into larger ones to save space.
/// `cutoff` is a unix timestamp in ms, all buckets with a timestamp older than the cutoff will be compressed.
/// `bucket_ms` is the target bucket width in milliseconds
pub async fn compress_before(db: &MetricsDatabasePool, cutoff: i64, bucket_ms: i64) -> Result<(), DatabaseError> {
    db.interact(move |c| {
        // find all rows older than the cutoff that aren't already aligned to bucket_ms and sum
        // them into bucket_ms-aligned buckets.
        // rows whose bucket_ts is already divisible by bucket_ms are already compressed, so we skip those.

        // (bucket_ts / bucket_ms) * bucket_ms floors the timestamp to the start of the bucket.
        // (bucket_ts, domain_id, total_count, blocked_count)
        let rolled: Vec<(i64, i64, i64, i64)> = {
            let mut q = c.prepare(&format!(
                "SELECT (bucket_ts / {bucket_ms}) * {bucket_ms} AS rolled_ts, domain_id,
                        SUM(total_count), SUM(blocked_count)
                 FROM metrics_by_domain
                 WHERE bucket_ts < ?1
                   AND bucket_ts % {bucket_ms} != 0
                 GROUP BY rolled_ts, domain_id",
            ))?;
            q.query_map(params![cutoff], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<rusqlite::Result<_>>()?
        };

        if rolled.is_empty() {
            return Ok(());
        }

        let tx = c.transaction()?;
        {
            let mut upsert = tx.prepare(
                "INSERT INTO metrics_by_domain (bucket_ts, domain_id, total_count, blocked_count)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(bucket_ts, domain_id) DO UPDATE SET
                     total_count  = total_count + excluded.total_count,
                     blocked_count = blocked_count + excluded.blocked_count",
            )?;
            for (bucket_ts, domain_id, total_count, blocked_count) in &rolled {
                upsert.execute(params![bucket_ts, domain_id, total_count, blocked_count])?;
            }
        }
        tx.execute(
            &format!("DELETE FROM metrics_by_domain WHERE bucket_ts < ?1 AND bucket_ts % {bucket_ms} != 0"),
            params![cutoff],
        )?;
        tx.commit()?;
        Ok(())
    })
    .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::setup_metrics_test_db;

    fn make_domain_metrics(bucket_ts: i64, qname: &str, total: i64, blocked: i64) -> DomainMetrics {
        DomainMetrics {
            bucket_ts,
            qname: qname.to_string(),
            total_count: total,
            blocked_count: blocked,
        }
    }

    async fn list_range(
        db: &MetricsDatabasePool,
        start_ts: i64,
        end_ts: i64,
    ) -> Result<Vec<DomainMetrics>, DatabaseError> {
        db.interact(move |c| {
            let mut stmt = c.prepare(
                "SELECT m.bucket_ts, d.name, m.total_count, m.blocked_count
                     FROM metrics_by_domain m
                     JOIN domains d ON d.id = m.domain_id
                     WHERE m.bucket_ts >= ?1 AND m.bucket_ts < ?2
                     ORDER BY m.bucket_ts",
            )?;
            let iter = stmt.query_map(params![start_ts, end_ts], |r| {
                Ok(DomainMetrics {
                    bucket_ts: r.get(0)?,
                    qname: r.get(1)?,
                    total_count: r.get(2)?,
                    blocked_count: r.get(3)?,
                })
            })?;
            iter.collect()
        })
        .await
    }

    #[tokio::test]
    async fn batch_upsert_accumulates_on_conflict() {
        let db = setup_metrics_test_db().await.unwrap();
        batch_upsert(&db.conn, vec![make_domain_metrics(1000, "example.com", 10, 3)])
            .await
            .unwrap();
        batch_upsert(&db.conn, vec![make_domain_metrics(1000, "example.com", 10, 3)])
            .await
            .unwrap();

        let result = list_range(&db.conn, 0, 2000).await.unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].total_count, 20);
        assert_eq!(result[0].blocked_count, 6);
    }

    #[tokio::test]
    async fn list_range_filters_by_timestamp() {
        let db = setup_metrics_test_db().await.unwrap();
        let rows = vec![
            make_domain_metrics(1000, "a.com", 1, 0),
            make_domain_metrics(2000, "a.com", 1, 0),
            make_domain_metrics(3000, "a.com", 1, 0),
        ];
        batch_upsert(&db.conn, rows).await.unwrap();

        let result = list_range(&db.conn, 1500, 2500).await.unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].bucket_ts, 2000);
    }

    #[tokio::test]
    async fn top_domains_returns_ordered_by_count() {
        let db = setup_metrics_test_db().await.unwrap();
        let rows = vec![
            make_domain_metrics(1000, "low.com", 5, 0),
            make_domain_metrics(1000, "high.com", 20, 0),
            make_domain_metrics(1000, "mid.com", 10, 0),
        ];
        batch_upsert(&db.conn, rows).await.unwrap();

        let result = top_domains(&db.conn, 0, 10).await.unwrap();
        assert_eq!(result.len(), 3);
        assert_eq!(result[0].0, "high.com");
        assert_eq!(result[0].1, 20);
        assert_eq!(result[1].0, "mid.com");
        assert_eq!(result[2].0, "low.com");
    }

    #[tokio::test]
    async fn top_domains_aggregates_across_buckets() {
        let db = setup_metrics_test_db().await.unwrap();
        let rows = vec![
            make_domain_metrics(1000, "a.com", 10, 0),
            make_domain_metrics(2000, "a.com", 15, 0),
        ];
        batch_upsert(&db.conn, rows).await.unwrap();

        let result = top_domains(&db.conn, 0, 10).await.unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].1, 25);
    }

    #[tokio::test]
    async fn top_blocked_returns_only_blocked_domains() {
        let db = setup_metrics_test_db().await.unwrap();
        let rows = vec![
            make_domain_metrics(1000, "clean.com", 50, 0),
            make_domain_metrics(1000, "blocked.com", 10, 8),
            make_domain_metrics(1000, "some-blocked.com", 5, 2),
        ];
        batch_upsert(&db.conn, rows).await.unwrap();

        let result = top_blocked(&db.conn, 0, 10).await.unwrap();
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].0, "blocked.com");
        assert_eq!(result[0].1, 8);
        assert_eq!(result[1].0, "some-blocked.com");
        assert_eq!(result[1].1, 2);
    }

    use crate::metrics::task::{DAY_MS, HOUR_MS, MINUTE_MS};

    #[tokio::test]
    async fn compress_before_rolls_up_minute_buckets() {
        let db = setup_metrics_test_db().await.unwrap();

        let rows = vec![
            make_domain_metrics(HOUR_MS + MINUTE_MS, "a.com", 10, 3),
            make_domain_metrics(HOUR_MS + 2 * MINUTE_MS, "a.com", 5, 2),
        ];
        batch_upsert(&db.conn, rows).await.unwrap();

        compress_before(&db.conn, HOUR_MS * 3, HOUR_MS).await.unwrap();

        let result = list_range(&db.conn, 0, HOUR_MS * 5).await.unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].bucket_ts, HOUR_MS);
        assert_eq!(result[0].total_count, 15);
    }

    #[tokio::test]
    async fn compress_before_is_idempotent() {
        let db = setup_metrics_test_db().await.unwrap();

        let rows = vec![make_domain_metrics(HOUR_MS + MINUTE_MS, "a.com", 10, 3)];
        batch_upsert(&db.conn, rows).await.unwrap();

        compress_before(&db.conn, HOUR_MS * 3, HOUR_MS).await.unwrap();
        compress_before(&db.conn, HOUR_MS * 3, HOUR_MS).await.unwrap();

        let result = list_range(&db.conn, 0, HOUR_MS * 5).await.unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].total_count, 10);
    }

    #[tokio::test]
    async fn compress_before_rolls_up_hour_buckets_into_day() {
        let db = setup_metrics_test_db().await.unwrap();

        let rows = vec![
            make_domain_metrics(DAY_MS + HOUR_MS, "a.com", 10, 3),
            make_domain_metrics(DAY_MS + 2 * HOUR_MS, "a.com", 5, 2),
        ];
        batch_upsert(&db.conn, rows).await.unwrap();

        compress_before(&db.conn, DAY_MS * 3, DAY_MS).await.unwrap();

        let result = list_range(&db.conn, 0, DAY_MS * 5).await.unwrap();
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].bucket_ts, DAY_MS);
        assert_eq!(result[0].total_count, 15);
    }
}
