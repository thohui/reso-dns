use std::{collections::HashMap, net::IpAddr};

use rusqlite::{params, types::Value};

use crate::database::models::Page;
use crate::database::models::domain_rule::DomainRule;
use crate::database::query::WhereBuilder;
use crate::database::{DatabaseError, MetricsDatabasePool};
use crate::uuid::EntityId;

#[derive(Debug, Clone)]
pub struct ActivityLog {
    /// Identifier, autoincremented by db
    pub id: i64,
    /// Timestamp in milliseconds
    pub ts_ms: i64,
    /// Kind
    pub kind: String,
    pub transport: i64,
    /// Client
    pub client: String,
    /// Client display name or hostname at the time of the query
    pub client_name: Option<String>,
    /// Domain name
    pub qname: Option<String>,
    /// Record type
    pub qtype: Option<i64>,
    /// Response code
    pub rcode: Option<i64>,
    /// Whether the request was blocked
    pub blocked: Option<bool>,
    /// The rule that is associated with the block (or allow).
    pub rule_id: Option<EntityId<DomainRule>>,
    /// Whether the request's response was served by the cache
    pub cache_hit: Option<bool>,
    /// Whether the request was rate limited.
    pub rate_limited: Option<bool>,
    /// The duration in milliseconds.
    pub dur_ms: i64,
    /// Error type
    pub error_type: Option<i64>,
    /// Error message
    pub error_message: Option<String>,
    /// Response protocol
    pub upstream_protocol: Option<i64>,
}

#[derive(Debug, Default)]
pub struct ListFilter {
    /// Matches the client ip, client name or qname.
    pub search: Option<String>,
    pub client: Option<String>,
    pub qname: Option<String>,
    pub qtype: Option<i64>,
    pub blocked: Option<bool>,
    pub cache_hit: Option<bool>,
    pub rate_limited: Option<bool>,
    pub error_only: bool,
}

impl ListFilter {
    fn build_where(&self, param_offset: usize) -> (String, Vec<Value>) {
        let mut b = WhereBuilder::new(param_offset);
        if let Some(ref v) = self.search {
            // a full ip is matched exactly so the indexes are used
            match v.parse::<IpAddr>() {
                Ok(ip) => b.eq_any(&["client", "qname"], Value::Text(ip.to_canonical().to_string())),
                Err(_) => b.like_any(&["client", "client_name", "qname"], v),
            }
        }
        if let Some(ref v) = self.client {
            b.like("client", v);
        }
        if let Some(ref v) = self.qname {
            b.like("qname", v);
        }
        if let Some(v) = self.qtype {
            b.eq("qtype", Value::Integer(v));
        }
        if let Some(v) = self.blocked {
            b.eq("blocked", Value::Integer(v as i64));
        }
        if let Some(v) = self.cache_hit {
            b.eq("cache_hit", Value::Integer(v as i64));
        }
        if let Some(v) = self.rate_limited {
            b.eq("rate_limited", Value::Integer(v as i64));
        }
        if self.error_only {
            b.raw("AND kind = 'error'");
        }
        b.build()
    }
}

pub enum SortColumn {
    Timestamp,
    Client,
    Qname,
    Duration,
}

impl SortColumn {
    fn as_sql(&self) -> &'static str {
        match self {
            SortColumn::Timestamp => "ts_ms",
            SortColumn::Client => "client",
            SortColumn::Qname => "qname",
            SortColumn::Duration => "dur_ms",
        }
    }
}

pub enum SortDir {
    Asc,
    Desc,
}

impl SortDir {
    fn as_sql(&self) -> &'static str {
        match self {
            SortDir::Asc => "ASC",
            SortDir::Desc => "DESC",
        }
    }
}

fn map_row(row: &rusqlite::Row<'_>) -> Result<ActivityLog, rusqlite::Error> {
    Ok(ActivityLog {
        ts_ms: row.get(0)?,
        kind: row.get(1)?,
        id: row.get(2)?,
        transport: row.get(3)?,
        client: row.get(4)?,
        qname: row.get(5)?,
        qtype: row.get(6)?,
        rcode: row.get(7)?,
        blocked: row.get(8)?,
        cache_hit: row.get(9)?,
        dur_ms: row.get(10)?,
        error_type: row.get(11)?,
        error_message: row.get(12)?,
        rate_limited: row.get(13)?,
        rule_id: row.get::<_, Option<uuid::Uuid>>(14)?.map(EntityId::from),
        upstream_protocol: row.get(15)?,
        client_name: row.get(16)?,
    })
}

pub struct RuleStats {
    pub blocked: i64,
    pub allowed: i64,
    pub last_seen_at: Option<i64>,
}

pub async fn stats_by_domain_rule(
    db: &MetricsDatabasePool,
    rule_id: EntityId<DomainRule>,
) -> Result<RuleStats, DatabaseError> {
    db.interact(move |c| {
        c.query_row(
            r#"
            SELECT
                COALESCE(SUM(CASE WHEN blocked = 1 THEN 1 ELSE 0 END), 0) as blocked,
                COALESCE(SUM(CASE WHEN blocked = 0 THEN 1 ELSE 0 END), 0) as allowed,
                MAX(ts_ms) as last_seen_at
            FROM activity_log
            WHERE rule_id = ?1
            "#,
            params![rule_id],
            |r| {
                Ok(RuleStats {
                    blocked: r.get(0)?,
                    allowed: r.get(1)?,
                    last_seen_at: r.get(2)?,
                })
            },
        )
    })
    .await
}

/// The most recent activity attributed to a single domain rule, newest first.
pub async fn recent_by_rule(
    db: &MetricsDatabasePool,
    rule_id: EntityId<DomainRule>,
    limit: i64,
) -> Result<Vec<ActivityLog>, DatabaseError> {
    db.interact(move |c| {
        let mut stmt = c.prepare(
            r#"
            SELECT
              ts_ms,
              kind,
              id,
              transport,
              client,
              qname,
              qtype,
              rcode,
              blocked,
              cache_hit,
              dur_ms,
              error_type,
              error_message,
              rate_limited,
              rule_id,
              upstream_protocol,
              client_name
            FROM activity_log
            WHERE rule_id = ?1
            ORDER BY ts_ms DESC, id DESC
            LIMIT ?2
            "#,
        )?;
        let iter = stmt.query_map(params![rule_id, limit], map_row)?;
        iter.collect()
    })
    .await
}

// TODO: remove with backfill_client_names_hook
pub fn backfill_client_names(
    c: &rusqlite::Connection,
    names: &HashMap<String, String>,
    since_ms: i64,
) -> Result<usize, rusqlite::Error> {
    if names.is_empty() {
        return Ok(0);
    }

    c.execute_batch("CREATE TEMP TABLE backfill_client_names (ip TEXT PRIMARY KEY, name TEXT NOT NULL)")?;
    {
        let mut stmt = c.prepare("INSERT INTO temp.backfill_client_names (ip, name) VALUES (?1, ?2)")?;
        for (ip, name) in names {
            stmt.execute(params![ip, name])?;
        }
    }

    let updated = c.execute(
        "UPDATE activity_log SET client_name = t.name
         FROM temp.backfill_client_names t
         WHERE t.ip = activity_log.client AND activity_log.ts_ms >= ?1",
        params![since_ms],
    )?;

    c.execute_batch("DROP TABLE temp.backfill_client_names")?;
    Ok(updated)
}

pub async fn fill_missing_client_names(
    db: &MetricsDatabasePool,
    names: Vec<(String, String)>,
    since_ms: i64,
) -> Result<usize, DatabaseError> {
    if names.is_empty() {
        return Ok(0);
    }

    db.interact(move |c| {
        let tx = c.transaction()?;
        let mut updated = 0;
        {
            let mut stmt = tx.prepare(
                "UPDATE activity_log SET client_name = ?2
                 WHERE client = ?1 AND ts_ms >= ?3 AND client_name IS NULL",
            )?;
            for (ip, name) in &names {
                updated += stmt.execute(params![ip, name, since_ms])?;
            }
        }
        tx.commit()?;
        Ok(updated)
    })
    .await
}

pub async fn batch_insert(db: &MetricsDatabasePool, rows: &[ActivityLog]) -> Result<(), DatabaseError> {
    if rows.is_empty() {
        return Ok(());
    }

    let owned = rows.to_vec();

    db.interact(move |c| {
        let tx = c.transaction()?;

        {
            let mut stmt = tx.prepare(
                r#"
                INSERT INTO activity_log
                  (ts_ms, kind, transport, client, qname, qtype, dur_ms,
                   rcode, blocked, cache_hit, rate_limited, error_type, error_message, rule_id, upstream_protocol,
                   client_name)
                VALUES
                  (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
                "#,
            )?;

            for r in owned {
                stmt.execute(params![
                    r.ts_ms,
                    r.kind,
                    r.transport,
                    r.client,
                    r.qname,
                    r.qtype,
                    r.dur_ms,
                    r.rcode,
                    r.blocked,
                    r.cache_hit,
                    r.rate_limited,
                    r.error_type,
                    r.error_message,
                    r.rule_id,
                    r.upstream_protocol,
                    r.client_name
                ])?;
            }
        }

        tx.commit()?;
        Ok(())
    })
    .await?;

    Ok(())
}

pub async fn list(
    db: &MetricsDatabasePool,
    limit: i64,
    offset: i64,
    filter: ListFilter,
    sort: SortColumn,
    dir: SortDir,
    include_count: bool,
) -> Result<Page<ActivityLog>, DatabaseError> {
    db.interact(move |c| {
        let (where_clause, filter_params) = filter.build_where(2);

        let select_sql = format!(
            r#"
                SELECT
                  ts_ms,
                  kind,
                  id,
                  transport,
                  client,
                  qname,
                  qtype,
                  rcode,
                  blocked,
                  cache_hit,
                  dur_ms,
                  error_type,
                  error_message,
                  rate_limited,
                  rule_id,
                  upstream_protocol,
                  client_name
                FROM activity_log
                WHERE 1=1 {where_clause}
                ORDER BY {sort_col} {sort_dir}, kind ASC, id DESC
                LIMIT ?1 OFFSET ?2
                "#,
            sort_col = sort.as_sql(),
            sort_dir = dir.as_sql(),
        );

        let mut list_params: Vec<Value> = vec![Value::Integer(limit), Value::Integer(offset)];
        list_params.extend(filter_params);

        let tx = c.transaction()?;

        let items = {
            let mut stmt = tx.prepare(&select_sql)?;
            let iter = stmt.query_map(rusqlite::params_from_iter(&list_params), map_row)?;
            iter.collect::<Result<Vec<_>, rusqlite::Error>>()?
        };

        let total = if include_count {
            let (count_where, count_params) = filter.build_where(0);
            let count_sql = format!("SELECT COUNT(*) FROM activity_log WHERE 1=1 {count_where}");
            Some(tx.query_row(&count_sql, rusqlite::params_from_iter(&count_params), |r| r.get(0))?)
        } else {
            None
        };

        tx.commit()?;

        Ok(Page { items, total })
    })
    .await
}

pub async fn delete_before(db: &MetricsDatabasePool, cutoff_ts_ms: i64) -> Result<bool, DatabaseError> {
    let rows = db
        .interact(move |c| {
            let rows = c.execute("DELETE FROM activity_log WHERE ts_ms < ?1", params![cutoff_ts_ms])?;
            Ok(rows)
        })
        .await?;
    Ok(rows > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::database::setup_metrics_test_db;

    fn make_query(ts_ms: i64) -> ActivityLog {
        ActivityLog {
            ts_ms,
            kind: "query".to_string(),
            id: 0,
            transport: 1,
            client: "127.0.0.1".to_string(),
            client_name: None,
            qname: Some("example.com".to_string()),
            qtype: Some(1),
            dur_ms: 10,
            rcode: Some(0),
            blocked: Some(false),
            cache_hit: Some(false),
            rate_limited: Some(false),
            error_type: None,
            error_message: None,
            rule_id: Some(EntityId::new()),
            upstream_protocol: None,
        }
    }

    fn make_error(ts_ms: i64) -> ActivityLog {
        ActivityLog {
            ts_ms,
            kind: "error".to_string(),
            id: 0,
            transport: 1,
            client: "127.0.0.1".to_string(),
            client_name: None,
            qname: Some("fail.com".to_string()),
            qtype: Some(1),
            dur_ms: 50,
            rcode: None,
            rule_id: None,
            blocked: None,
            cache_hit: None,
            rate_limited: None,
            error_type: Some(1),
            error_message: Some("timeout".to_string()),
            upstream_protocol: None,
        }
    }

    async fn insert_and_list(
        db: &MetricsDatabasePool,
        rows: &[ActivityLog],
        limit: i64,
        offset: i64,
    ) -> Page<ActivityLog> {
        batch_insert(db, rows).await.unwrap();
        list(
            db,
            limit,
            offset,
            ListFilter::default(),
            SortColumn::Timestamp,
            SortDir::Desc,
            true,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn test_query_row_surfaces_as_query_kind() {
        let db = setup_metrics_test_db().await.unwrap();

        let page = insert_and_list(&db.conn, &[make_query(1000)], 10, 0).await;
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.total, Some(1));

        let r = &page.items[0];
        assert_eq!(r.kind, "query");
        assert_eq!(r.ts_ms, 1000);
        assert_eq!(r.client, "127.0.0.1");
        assert_eq!(r.qname.as_deref(), Some("example.com"));
        assert!(r.rcode.is_some());
        assert!(r.blocked.is_some());
        assert!(r.cache_hit.is_some());
        assert!(r.error_type.is_none());
        assert!(r.error_message.is_none());
    }

    #[tokio::test]
    async fn test_error_row_surfaces_as_error_kind() {
        let db = setup_metrics_test_db().await.unwrap();

        let page = insert_and_list(&db.conn, &[make_error(1000)], 10, 0).await;
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.total, Some(1));

        let r = &page.items[0];
        assert_eq!(r.kind, "error");
        assert_eq!(r.ts_ms, 1000);
        assert_eq!(r.client, "127.0.0.1");
        assert!(r.error_type.is_some());
        assert!(r.error_message.is_some());
        assert!(r.rcode.is_none());
        assert!(r.blocked.is_none());
        assert!(r.cache_hit.is_none());
    }

    #[tokio::test]
    async fn test_errors_ordered_before_queries_at_same_timestamp() {
        let db = setup_metrics_test_db().await.unwrap();

        let page = insert_and_list(&db.conn, &[make_query(1000), make_error(1000)], 10, 0).await;
        assert_eq!(page.items.len(), 2);
        assert_eq!(page.items[0].kind, "error");
        assert_eq!(page.items[1].kind, "query");
    }

    #[tokio::test]
    async fn test_page_total_includes_both_kinds() {
        let db = setup_metrics_test_db().await.unwrap();

        let page = insert_and_list(&db.conn, &[make_query(1000), make_query(2000), make_error(3000)], 10, 0).await;
        assert_eq!(page.total, Some(3));
    }

    #[tokio::test]
    async fn test_list_pagination() {
        let db = setup_metrics_test_db().await.unwrap();

        let rows: Vec<_> = (1..=4)
            .map(|i| make_query(i * 1000))
            .chain(std::iter::once(make_error(5000)))
            .collect();
        batch_insert(&db.conn, &rows).await.unwrap();

        let page1 = list(
            &db.conn,
            3,
            0,
            ListFilter::default(),
            SortColumn::Timestamp,
            SortDir::Desc,
            true,
        )
        .await
        .unwrap();
        let page2 = list(
            &db.conn,
            3,
            3,
            ListFilter::default(),
            SortColumn::Timestamp,
            SortDir::Desc,
            true,
        )
        .await
        .unwrap();

        assert_eq!(page1.items.len(), 3);
        assert_eq!(page1.total, Some(5));
        assert_eq!(page2.items.len(), 2);
        assert_eq!(page2.total, Some(5));
    }

    #[tokio::test]
    async fn test_filter_error_only() {
        let db = setup_metrics_test_db().await.unwrap();
        batch_insert(&db.conn, &[make_query(1000), make_error(2000)])
            .await
            .unwrap();

        let page = list(
            &db.conn,
            10,
            0,
            ListFilter {
                error_only: true,
                ..Default::default()
            },
            SortColumn::Timestamp,
            SortDir::Desc,
            true,
        )
        .await
        .unwrap();

        assert_eq!(page.items.len(), 1);
        assert_eq!(page.total, Some(1));
        assert_eq!(page.items[0].kind, "error");
    }

    #[tokio::test]
    async fn test_filter_blocked() {
        let db = setup_metrics_test_db().await.unwrap();
        let mut blocked = make_query(1000);
        blocked.blocked = Some(true);
        let rule_id = blocked.rule_id;
        batch_insert(&db.conn, &[make_query(2000), blocked]).await.unwrap();

        let page = list(
            &db.conn,
            10,
            0,
            ListFilter {
                blocked: Some(true),
                ..Default::default()
            },
            SortColumn::Timestamp,
            SortDir::Desc,
            true,
        )
        .await
        .unwrap();

        assert_eq!(page.items.len(), 1);
        assert_eq!(page.total, Some(1));
        assert_eq!(page.items[0].blocked, Some(true));
        assert_eq!(page.items[0].rule_id, rule_id);
    }

    async fn list_search(db: &MetricsDatabasePool, filter: ListFilter) -> Page<ActivityLog> {
        list(db, 10, 0, filter, SortColumn::Timestamp, SortDir::Asc, true)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn test_filter_search_matches_client_or_qname() {
        let db = setup_metrics_test_db().await.unwrap();
        let mut by_client = make_query(1000);
        by_client.client = "10.0.0.42".to_string();
        let mut by_qname = make_query(2000);
        by_qname.qname = Some("ads.42.net".to_string());
        let mut neither = make_query(3000);
        neither.qname = Some("other.com".to_string());
        batch_insert(&db.conn, &[by_client, by_qname, neither]).await.unwrap();

        let page = list_search(
            &db.conn,
            ListFilter {
                search: Some("42".to_string()),
                ..Default::default()
            },
        )
        .await;

        assert_eq!(page.total, Some(2));
        let ts: Vec<i64> = page.items.iter().map(|a| a.ts_ms).collect();
        assert_eq!(ts, vec![1000, 2000]);
    }

    #[tokio::test]
    async fn test_filter_search_full_ip_matches_client_or_qname_exactly() {
        let db = setup_metrics_test_db().await.unwrap();
        let mut exact = make_query(1000);
        exact.client = "10.0.0.4".to_string();
        let mut longer = make_query(2000);
        longer.client = "10.0.0.42".to_string();
        let mut as_qname = make_query(3000);
        as_qname.qname = Some("10.0.0.4".to_string());
        let mut in_qname = make_query(4000);
        in_qname.qname = Some("10.0.0.4.nip.io".to_string());
        batch_insert(&db.conn, &[exact, longer, as_qname, in_qname])
            .await
            .unwrap();

        let page = list_search(
            &db.conn,
            ListFilter {
                search: Some("10.0.0.4".to_string()),
                ..Default::default()
            },
        )
        .await;

        assert_eq!(page.total, Some(2));
        let ts: Vec<i64> = page.items.iter().map(|a| a.ts_ms).collect();
        assert_eq!(ts, vec![1000, 3000]);
    }

    #[tokio::test]
    async fn test_filter_search_combined_with_other_filters() {
        let db = setup_metrics_test_db().await.unwrap();
        let mut blocked_aaaa = make_query(1000);
        blocked_aaaa.qname = Some("tracker.com".to_string());
        blocked_aaaa.blocked = Some(true);
        blocked_aaaa.qtype = Some(28);
        let mut blocked_a = make_query(2000);
        blocked_a.qname = Some("tracker.com".to_string());
        blocked_a.blocked = Some(true);
        let mut allowed_aaaa = make_query(3000);
        allowed_aaaa.qname = Some("tracker.com".to_string());
        allowed_aaaa.qtype = Some(28);
        batch_insert(&db.conn, &[blocked_aaaa, blocked_a, allowed_aaaa])
            .await
            .unwrap();

        let page = list_search(
            &db.conn,
            ListFilter {
                search: Some("tracker".to_string()),
                blocked: Some(true),
                qtype: Some(28),
                ..Default::default()
            },
        )
        .await;

        assert_eq!(page.total, Some(1));
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].ts_ms, 1000);
    }

    #[tokio::test]
    async fn test_filter_search_matches_client_name() {
        let db = setup_metrics_test_db().await.unwrap();
        let mut named = make_query(1000);
        named.client_name = Some("thomas-iphone".to_string());
        batch_insert(&db.conn, &[named, make_query(2000)]).await.unwrap();

        let page = list_search(
            &db.conn,
            ListFilter {
                search: Some("iphone".to_string()),
                ..Default::default()
            },
        )
        .await;

        assert_eq!(page.total, Some(1));
        assert_eq!(page.items[0].client_name.as_deref(), Some("thomas-iphone"));
    }

    #[tokio::test]
    async fn test_fill_missing_client_names_only_recent_unnamed_rows() {
        let db = setup_metrics_test_db().await.unwrap();
        let mut too_old = make_query(1000);
        too_old.client = "10.0.0.5".to_string();
        let mut unnamed = make_query(2000);
        unnamed.client = "10.0.0.5".to_string();
        let mut named = make_query(3000);
        named.client = "10.0.0.5".to_string();
        named.client_name = Some("old-name".to_string());
        let mut other_client = make_query(4000);
        other_client.client = "10.0.0.6".to_string();
        batch_insert(&db.conn, &[too_old, unnamed, named, other_client])
            .await
            .unwrap();

        let updated = fill_missing_client_names(&db.conn, vec![("10.0.0.5".into(), "laptop.lan".into())], 1500)
            .await
            .unwrap();
        assert_eq!(updated, 1);

        let page = list(
            &db.conn,
            10,
            0,
            ListFilter::default(),
            SortColumn::Timestamp,
            SortDir::Asc,
            false,
        )
        .await
        .unwrap();
        let names: Vec<Option<&str>> = page.items.iter().map(|a| a.client_name.as_deref()).collect();
        assert_eq!(names, vec![None, Some("laptop.lan"), Some("old-name"), None]);
    }

    #[tokio::test]
    async fn test_backfill_client_names_skips_rows_before_cutoff() {
        let db = setup_metrics_test_db().await.unwrap();
        batch_insert(&db.conn, &[make_query(1000), make_query(2000)])
            .await
            .unwrap();

        let names = HashMap::from([("127.0.0.1".to_string(), "laptop.lan".to_string())]);
        let updated = db
            .conn
            .interact(move |c| backfill_client_names(c, &names, 1500))
            .await
            .unwrap();
        assert_eq!(updated, 1);

        let page = list(
            &db.conn,
            10,
            0,
            ListFilter::default(),
            SortColumn::Timestamp,
            SortDir::Asc,
            false,
        )
        .await
        .unwrap();
        let names: Vec<Option<&str>> = page.items.iter().map(|a| a.client_name.as_deref()).collect();
        assert_eq!(names, vec![None, Some("laptop.lan")]);
    }

    #[tokio::test]
    async fn test_filter_qtype() {
        let db = setup_metrics_test_db().await.unwrap();
        let mut quad_a = make_query(1000);
        quad_a.qtype = Some(28);
        batch_insert(&db.conn, &[make_query(2000), quad_a]).await.unwrap();

        let page = list(
            &db.conn,
            10,
            0,
            ListFilter {
                qtype: Some(28),
                ..Default::default()
            },
            SortColumn::Timestamp,
            SortDir::Desc,
            true,
        )
        .await
        .unwrap();

        assert_eq!(page.items.len(), 1);
        assert_eq!(page.total, Some(1));
        assert_eq!(page.items[0].qtype, Some(28));
    }

    #[tokio::test]
    async fn test_filter_cache_hit() {
        let db = setup_metrics_test_db().await.unwrap();
        let mut cached = make_query(1000);
        cached.cache_hit = Some(true);
        batch_insert(&db.conn, &[make_query(2000), cached]).await.unwrap();

        let page = list(
            &db.conn,
            10,
            0,
            ListFilter {
                cache_hit: Some(true),
                ..Default::default()
            },
            SortColumn::Timestamp,
            SortDir::Desc,
            true,
        )
        .await
        .unwrap();

        assert_eq!(page.items.len(), 1);
        assert_eq!(page.total, Some(1));
        assert_eq!(page.items[0].cache_hit, Some(true));
    }

    #[tokio::test]
    async fn test_filter_rate_limited() {
        let db = setup_metrics_test_db().await.unwrap();
        let mut limited = make_query(1000);
        limited.rate_limited = Some(true);
        batch_insert(&db.conn, &[make_query(2000), limited]).await.unwrap();

        let page = list(
            &db.conn,
            10,
            0,
            ListFilter {
                rate_limited: Some(true),
                ..Default::default()
            },
            SortColumn::Timestamp,
            SortDir::Desc,
            true,
        )
        .await
        .unwrap();

        assert_eq!(page.items.len(), 1);
        assert_eq!(page.total, Some(1));
        assert_eq!(page.items[0].rate_limited, Some(true));
    }

    #[tokio::test]
    async fn test_filter_client() {
        let db = setup_metrics_test_db().await.unwrap();
        let mut other = make_query(1000);
        other.client = "10.0.0.1".to_string();
        batch_insert(&db.conn, &[make_query(2000), other]).await.unwrap();

        let page = list(
            &db.conn,
            10,
            0,
            ListFilter {
                client: Some("10.0.0.1".to_string()),
                ..Default::default()
            },
            SortColumn::Timestamp,
            SortDir::Desc,
            true,
        )
        .await
        .unwrap();

        assert_eq!(page.items.len(), 1);
        assert_eq!(page.total, Some(1));
        assert_eq!(page.items[0].client, "10.0.0.1");
    }

    #[tokio::test]
    async fn test_filter_qname() {
        let db = setup_metrics_test_db().await.unwrap();
        let mut other = make_query(1000);
        other.qname = Some("other.com".to_string());
        batch_insert(&db.conn, &[make_query(2000), other]).await.unwrap();

        let page = list(
            &db.conn,
            10,
            0,
            ListFilter {
                qname: Some("other.com".to_string()),
                ..Default::default()
            },
            SortColumn::Timestamp,
            SortDir::Desc,
            true,
        )
        .await
        .unwrap();

        assert_eq!(page.items.len(), 1);
        assert_eq!(page.total, Some(1));
        assert_eq!(page.items[0].qname.as_deref(), Some("other.com"));
    }

    #[tokio::test]
    async fn test_filter_qname_substring() {
        let db = setup_metrics_test_db().await.unwrap();
        let mut q1 = make_query(1000);
        q1.qname = Some("ads.google.com".to_string());
        let mut q2 = make_query(2000);
        q2.qname = Some("mail.google.com".to_string());
        batch_insert(&db.conn, &[make_query(3000), q1, q2]).await.unwrap();

        let page = list(
            &db.conn,
            10,
            0,
            ListFilter {
                qname: Some("google".to_string()),
                ..Default::default()
            },
            SortColumn::Timestamp,
            SortDir::Desc,
            true,
        )
        .await
        .unwrap();

        assert_eq!(page.items.len(), 2);
        assert_eq!(page.total, Some(2));
    }

    #[tokio::test]
    async fn test_filter_combined() {
        let db = setup_metrics_test_db().await.unwrap();
        let mut target = make_query(1000);
        target.client = "10.0.0.1".to_string();
        target.blocked = Some(true);

        let mut other = make_query(3000);
        other.client = "10.0.0.1".to_string();

        batch_insert(&db.conn, &[make_query(2000), other, target])
            .await
            .unwrap();

        let page = list(
            &db.conn,
            10,
            0,
            ListFilter {
                client: Some("10.0.0.1".to_string()),
                blocked: Some(true),
                ..Default::default()
            },
            SortColumn::Timestamp,
            SortDir::Desc,
            true,
        )
        .await
        .unwrap();

        assert_eq!(page.items.len(), 1);
        assert_eq!(page.total, Some(1));
        assert_eq!(page.items[0].client, "10.0.0.1");
        assert_eq!(page.items[0].blocked, Some(true));
    }

    #[tokio::test]
    async fn test_sort_by_duration_asc() {
        let db = setup_metrics_test_db().await.unwrap();
        let rows: Vec<_> = [30, 10, 20]
            .iter()
            .map(|&dur| {
                let mut q = make_query(1000);
                q.dur_ms = dur;
                q
            })
            .collect();
        batch_insert(&db.conn, &rows).await.unwrap();

        let page = list(
            &db.conn,
            10,
            0,
            ListFilter::default(),
            SortColumn::Duration,
            SortDir::Asc,
            true,
        )
        .await
        .unwrap();

        let durations: Vec<i64> = page.items.iter().map(|r| r.dur_ms).collect();
        assert_eq!(durations, vec![10, 20, 30]);
    }

    #[tokio::test]
    async fn test_filter_client_sql_injection() {
        let db = setup_metrics_test_db().await.unwrap();
        batch_insert(&db.conn, &[make_query(1000)]).await.unwrap();

        let page = list(
            &db.conn,
            10,
            0,
            ListFilter {
                client: Some("' OR '1'='1".to_string()),
                ..Default::default()
            },
            SortColumn::Timestamp,
            SortDir::Desc,
            true,
        )
        .await
        .unwrap();

        assert_eq!(page.items.len(), 0, "injection payload should not match any rows");
        assert_eq!(page.total, Some(0), "injection payload should not match any rows");
    }

    #[tokio::test]
    async fn test_filter_qname_sql_injection() {
        let db = setup_metrics_test_db().await.unwrap();
        batch_insert(&db.conn, &[make_query(1000)]).await.unwrap();

        let page = list(
            &db.conn,
            10,
            0,
            ListFilter {
                qname: Some("example.com' OR '1'='1".to_string()),
                ..Default::default()
            },
            SortColumn::Timestamp,
            SortDir::Desc,
            true,
        )
        .await
        .unwrap();

        assert_eq!(page.items.len(), 0, "injection payload should not match any rows");
        assert_eq!(page.total, Some(0), "injection payload should not match any rows");
    }

    #[tokio::test]
    async fn test_delete_before() {
        let db = setup_metrics_test_db().await.unwrap();
        batch_insert(&db.conn, &[make_query(1000), make_query(2000), make_error(3000)])
            .await
            .unwrap();

        delete_before(&db.conn, 2000).await.unwrap();

        let page = list(
            &db.conn,
            10,
            0,
            ListFilter::default(),
            SortColumn::Timestamp,
            SortDir::Desc,
            true,
        )
        .await
        .unwrap();

        assert_eq!(page.items.len(), 2);
        assert!(page.items.iter().all(|r| r.ts_ms >= 2000));
    }

    #[tokio::test]
    async fn test_batch_insert_empty() {
        let db = setup_metrics_test_db().await.unwrap();
        batch_insert(&db.conn, &[]).await.unwrap();
    }
}
