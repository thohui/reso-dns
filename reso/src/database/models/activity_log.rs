use std::{
    collections::{HashMap, HashSet},
    net::IpAddr,
};

use rusqlite::{
    params,
    types::{FromSql, FromSqlError, FromSqlResult, ToSql, ToSqlOutput, Value, ValueRef},
};

use crate::database::models::Page;
use crate::database::models::domain_rule::DomainRule;
use crate::database::query::WhereBuilder;
use crate::database::{DatabaseError, MetricsDatabasePool};
use crate::uuid::EntityId;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogKind {
    Query,
    Error,
}

impl ToSql for LogKind {
    fn to_sql(&self) -> rusqlite::Result<ToSqlOutput<'_>> {
        Ok(match self {
            LogKind::Query => 0,
            LogKind::Error => 1,
        }
        .into())
    }
}

impl FromSql for LogKind {
    fn column_result(value: ValueRef<'_>) -> FromSqlResult<Self> {
        match value.as_i64()? {
            0 => Ok(LogKind::Query),
            1 => Ok(LogKind::Error),
            other => Err(FromSqlError::OutOfRange(other)),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ActivityLog {
    /// Identifier, autoincremented by db
    pub id: i64,
    /// Timestamp in milliseconds
    pub ts_ms: i64,
    pub kind: LogKind,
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
    fn has_lookup(&self) -> bool {
        self.search.is_some() || self.client.is_some() || self.qname.is_some()
    }

    fn build_where(&self, param_offset: usize) -> (String, Vec<Value>) {
        let like = |v: &str| Value::Text(format!("%{}%", WhereBuilder::escape_like(v)));
        let mut b = WhereBuilder::new(param_offset);

        if let Some(term) = &self.search {
            let clause = match term.parse::<IpAddr>() {
                // exact so the indexes are used, the name also matches clients named like an ip
                Ok(ip) => {
                    let ip = b.param(Value::Text(ip.to_canonical().to_string()));
                    let raw = b.param(Value::Text(term.clone()));
                    format!(
                        "a.client_id IN (SELECT id FROM log_clients WHERE ip = {ip} OR name = {raw})
                         OR a.qname_id IN (SELECT id FROM domains WHERE name = {ip})"
                    )
                }
                Err(_) => {
                    let p = b.param(like(term));
                    format!(
                        "a.client_id IN (SELECT id FROM log_clients WHERE ip LIKE {p} ESCAPE '\\' OR name LIKE {p} ESCAPE '\\')
                         OR a.qname_id IN (SELECT id FROM domains WHERE name LIKE {p} ESCAPE '\\')"
                    )
                }
            };
            b.raw(&format!("AND ({clause})"));
        }
        if let Some(v) = &self.client {
            let p = b.param(like(v));
            b.raw(&format!(
                "AND a.client_id IN (SELECT id FROM log_clients WHERE ip LIKE {p} ESCAPE '\\')"
            ));
        }
        if let Some(v) = &self.qname {
            let p = b.param(like(v));
            b.raw(&format!(
                "AND a.qname_id IN (SELECT id FROM domains WHERE name LIKE {p} ESCAPE '\\')"
            ));
        }
        if let Some(v) = self.qtype {
            b.eq("a.qtype", Value::Integer(v));
        }
        // literals so the partial indexes can be used
        let flags = [
            ("a.blocked", self.blocked),
            ("a.cache_hit", self.cache_hit),
            ("a.rate_limited", self.rate_limited),
        ];
        for (col, v) in flags {
            if let Some(v) = v {
                b.raw(&format!("AND {col} = {}", v as i64));
            }
        }
        if self.error_only {
            b.raw("AND a.kind = 1");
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

const SELECT_COLUMNS: &str = "a.ts_ms, a.kind, a.id, a.transport, c.ip, d.name, a.qtype, a.rcode, a.blocked,
     a.cache_hit, a.dur_ms, a.error_type, a.error_message, a.rate_limited, a.rule_id, a.upstream_protocol, c.name";

// LEFT JOIN keeps activity_log as the outer table so the timestamp index drives the scan
const FROM_LOGS: &str = "activity_log a
     LEFT JOIN log_clients c ON c.id = a.client_id
     LEFT JOIN domains d ON d.id = a.qname_id";

const FROM_DOMAINS_FIRST: &str = "domains d
     CROSS JOIN activity_log a ON a.qname_id = d.id
     LEFT JOIN log_clients c ON c.id = a.client_id";

const FROM_CLIENTS_FIRST: &str = "log_clients c
     CROSS JOIN activity_log a ON a.client_id = c.id
     LEFT JOIN domains d ON d.id = a.qname_id";

impl SortColumn {
    fn order_by(&self, dir: &SortDir) -> String {
        let dir = dir.as_sql();
        match self {
            SortColumn::Timestamp => format!("a.ts_ms {dir}, a.kind DESC, a.id DESC"),
            SortColumn::Duration => format!("a.dur_ms {dir}, a.kind DESC, a.id DESC"),
            SortColumn::Qname => format!("d.name {dir}, a.ts_ms DESC, a.id DESC"),
            SortColumn::Client => format!("c.ip {dir}, c.name {dir}, a.ts_ms DESC, a.id DESC"),
        }
    }

    /// perf: when sorting by domain or client, read the rows in that order instead of sorting them all.
    /// with a search, client or domain filter only a few rows match, so sorting those is faster.
    fn tables(&self, narrowed: bool) -> &'static str {
        match self {
            SortColumn::Qname if !narrowed => FROM_DOMAINS_FIRST,
            SortColumn::Client if !narrowed => FROM_CLIENTS_FIRST,
            _ => FROM_LOGS,
        }
    }
}

fn non_empty(s: Option<String>) -> Option<String> {
    s.filter(|s| !s.is_empty())
}

fn map_row(row: &rusqlite::Row<'_>) -> Result<ActivityLog, rusqlite::Error> {
    Ok(ActivityLog {
        ts_ms: row.get(0)?,
        kind: row.get(1)?,
        id: row.get(2)?,
        transport: row.get(3)?,
        client: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
        qname: non_empty(row.get(5)?),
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
        client_name: non_empty(row.get(16)?),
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
        let mut stmt = c.prepare(&format!(
            "SELECT {SELECT_COLUMNS} FROM {FROM_LOGS}
             WHERE a.rule_id = ?1
             ORDER BY a.ts_ms DESC, a.id DESC
             LIMIT ?2"
        ))?;
        let iter = stmt.query_map(params![rule_id, limit], map_row)?;
        iter.collect()
    })
    .await
}

// TODO: remove with backfill_client_names_hook. Runs as part of migration 7, so against the v7 schema.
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
            let mut insert_pair = tx.prepare("INSERT OR IGNORE INTO log_clients (ip, name) VALUES (?1, ?2)")?;
            let mut repoint = tx.prepare(
                "UPDATE activity_log SET client_id = (SELECT id FROM log_clients WHERE ip = ?1 AND name = ?2)
                 WHERE client_id = (SELECT id FROM log_clients WHERE ip = ?1 AND name = '') AND ts_ms >= ?3",
            )?;
            for (ip, name) in &names {
                insert_pair.execute(params![ip, name])?;
                updated += repoint.execute(params![ip, name, since_ms])?;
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
            let domains: HashSet<&str> = owned.iter().map(|r| r.qname.as_deref().unwrap_or_default()).collect();
            let clients: HashSet<(&str, &str)> = owned
                .iter()
                .map(|r| (r.client.as_str(), r.client_name.as_deref().unwrap_or_default()))
                .collect();

            let mut insert_domain = tx.prepare("INSERT OR IGNORE INTO domains (name) VALUES (?1)")?;
            for name in domains {
                insert_domain.execute(params![name])?;
            }
            let mut insert_client = tx.prepare("INSERT OR IGNORE INTO log_clients (ip, name) VALUES (?1, ?2)")?;
            for (ip, name) in clients {
                insert_client.execute(params![ip, name])?;
            }

            let mut stmt = tx.prepare(
                r#"
                INSERT INTO activity_log
                  (ts_ms, kind, transport, client_id, qname_id, qtype, dur_ms,
                   rcode, blocked, cache_hit, rate_limited, error_type, error_message, rule_id, upstream_protocol)
                VALUES
                  (?1, ?2, ?3,
                   (SELECT id FROM log_clients WHERE ip = ?4 AND name = ?5),
                   (SELECT id FROM domains WHERE name = ?6),
                   ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)
                "#,
            )?;

            for r in &owned {
                stmt.execute(params![
                    r.ts_ms,
                    r.kind,
                    r.transport,
                    r.client,
                    r.client_name.as_deref().unwrap_or_default(),
                    r.qname.as_deref().unwrap_or_default(),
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
        let tx = c.transaction()?;

        // with no match the sorted page query walks the whole table, this check uses the indexes
        if filter.has_lookup() {
            let (where_clause, params) = filter.build_where(0);
            let any: bool = tx.query_row(
                &format!("SELECT EXISTS (SELECT 1 FROM activity_log a WHERE 1=1 {where_clause})"),
                rusqlite::params_from_iter(&params),
                |r| r.get(0),
            )?;
            if !any {
                return Ok(Page {
                    items: vec![],
                    total: include_count.then_some(0),
                });
            }
        }

        let (where_clause, filter_params) = filter.build_where(2);
        let from = sort.tables(filter.has_lookup());
        let order = sort.order_by(&dir);
        let select_sql = format!(
            "SELECT {SELECT_COLUMNS} FROM {from}
             WHERE 1=1 {where_clause}
             ORDER BY {order}
             LIMIT ?1 OFFSET ?2"
        );

        let mut list_params: Vec<Value> = vec![Value::Integer(limit), Value::Integer(offset)];
        list_params.extend(filter_params);

        let items = {
            let mut stmt = tx.prepare(&select_sql)?;
            let iter = stmt.query_map(rusqlite::params_from_iter(&list_params), map_row)?;
            iter.collect::<Result<Vec<_>, rusqlite::Error>>()?
        };

        let total = if include_count {
            let (count_where, count_params) = filter.build_where(0);
            let count_sql = format!("SELECT COUNT(*) FROM activity_log a WHERE 1=1 {count_where}");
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
    db.interact(move |c| {
        let tx = c.transaction()?;
        let rows = tx.execute("DELETE FROM activity_log WHERE ts_ms < ?1", params![cutoff_ts_ms])?;
        // remove leftover log_clients and domains that are not referenced anymore
        if rows > 0 {
            tx.execute(
                "DELETE FROM log_clients WHERE NOT EXISTS (SELECT 1 FROM activity_log WHERE client_id = log_clients.id)",
                [],
            )?;
            tx.execute(
                "DELETE FROM domains
                 WHERE NOT EXISTS (SELECT 1 FROM activity_log WHERE qname_id = domains.id)
                   AND NOT EXISTS (SELECT 1 FROM metrics_by_domain WHERE domain_id = domains.id)",
                [],
            )?;
        }
        tx.commit()?;
        Ok(rows > 0)
    })
    .await
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;
    use crate::database::{
        models::domain_metrics, run_metrics_db_migrations, setup_metrics_test_db, setup_metrics_test_db_at,
    };

    fn make_query(ts_ms: i64) -> ActivityLog {
        ActivityLog {
            ts_ms,
            kind: LogKind::Query,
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
            kind: LogKind::Error,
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
        assert_eq!(r.kind, LogKind::Query);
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
        assert_eq!(r.kind, LogKind::Error);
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
        assert_eq!(page.items[0].kind, LogKind::Error);
        assert_eq!(page.items[1].kind, LogKind::Query);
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
        assert_eq!(page.items[0].kind, LogKind::Error);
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
        let db = setup_metrics_test_db_at(7).await.unwrap();
        let names: Vec<Option<String>> = db
            .conn
            .interact(|c| {
                c.execute_batch(
                    "INSERT INTO activity_log (ts_ms, kind, transport, client, qname, dur_ms)
                     VALUES (1000, 'query', 0, '127.0.0.1', 'a.com', 1), (2000, 'query', 0, '127.0.0.1', 'a.com', 1)",
                )?;
                let names = HashMap::from([("127.0.0.1".to_string(), "laptop.lan".to_string())]);
                assert_eq!(backfill_client_names(c, &names, 1500)?, 1);
                let mut stmt = c.prepare("SELECT client_name FROM activity_log ORDER BY ts_ms")?;
                stmt.query_map([], |r| r.get(0))?.collect()
            })
            .await
            .unwrap();

        assert_eq!(names, vec![None, Some("laptop.lan".to_string())]);
    }

    #[tokio::test]
    async fn test_migration_8_keeps_rows_readable() {
        let db = setup_metrics_test_db_at(7).await.unwrap();
        let rule_id: EntityId<DomainRule> = EntityId::new();
        db.conn
            .interact(move |c| {
                c.execute(
                    "INSERT INTO activity_log
                       (ts_ms, kind, transport, client, client_name, qname, qtype, dur_ms, rcode, blocked, cache_hit,
                        rate_limited, rule_id)
                     VALUES (1000, 'query', 1, '10.0.0.1', 'laptop.lan', 'example.com', 1, 5, 0, 1, 0, 0, ?1)",
                    params![rule_id],
                )?;
                c.execute_batch(
                    "INSERT INTO activity_log (ts_ms, kind, transport, client, qname, dur_ms, error_type, error_message)
                     VALUES (2000, 'error', 1, '10.0.0.2', NULL, 7, 1, 'timeout');
                     INSERT INTO activity_log
                       (ts_ms, kind, transport, client, qname, qtype, dur_ms, rcode, blocked, cache_hit, rate_limited)
                     VALUES (3000, 'query', 1, '10.0.0.1', 'example.com', 28, 3, 0, 0, 1, 0);
                     INSERT INTO metrics_by_domain (bucket_ts, qname, total_count, blocked_count)
                     VALUES (0, 'only-in-metrics.com', 4, 1);",
                )
            })
            .await
            .unwrap();

        run_metrics_db_migrations(&db.conn, Arc::default()).await.unwrap();

        let rows = list_search(&db.conn, ListFilter::default()).await.items;
        assert_eq!(rows.len(), 3);

        let named = &rows[0];
        assert_eq!(named.kind, LogKind::Query);
        assert_eq!(named.client, "10.0.0.1");
        assert_eq!(named.client_name.as_deref(), Some("laptop.lan"));
        assert_eq!(named.qname.as_deref(), Some("example.com"));
        assert_eq!(named.blocked, Some(true));
        assert_eq!(named.rule_id, Some(rule_id));

        let error = &rows[1];
        assert_eq!(error.kind, LogKind::Error);
        assert_eq!(error.client_name, None);
        assert_eq!(error.qname, None);
        assert_eq!(error.error_message.as_deref(), Some("timeout"));

        let unnamed = &rows[2];
        assert_eq!(unnamed.client_name, None);
        assert_eq!(unnamed.qtype, Some(28));
        assert_eq!(unnamed.cache_hit, Some(true));

        let top = domain_metrics::top_domains(&db.conn, 0, 10).await.unwrap();
        assert_eq!(top, vec![("only-in-metrics.com".to_string(), 4)]);

        batch_insert(&db.conn, &[make_query(4000)]).await.unwrap();
        let newest = list_search(&db.conn, ListFilter::default()).await.items;
        assert!(newest[3].id > unnamed.id);
    }

    #[tokio::test]
    async fn test_upgrade_from_v1_through_normalize() {
        let db = setup_metrics_test_db_at(1).await.unwrap();
        db.conn
            .interact(|c| {
                c.execute_batch(
                    "INSERT INTO dns_query_log
                       (ts_ms, transport, client, qname, qtype, rcode, blocked, cache_hit, dur_ms, rate_limited)
                     VALUES (1000, 0, '10.0.0.1', 'example.com', 1, 0, 1, 0, 5, 0),
                            (2000, 0, NULL, 'other.com', 28, 0, 0, 1, 3, 0);
                     INSERT INTO dns_error_log (ts_ms, transport, client, dur_ms, qname, qtype, message, type)
                     VALUES (3000, 0, '10.0.0.2', 7, NULL, NULL, 'timeout', 1);",
                )
            })
            .await
            .unwrap();

        let names = Arc::new(HashMap::from([("10.0.0.1".to_string(), "laptop.lan".to_string())]));
        run_metrics_db_migrations(&db.conn, names).await.unwrap();

        let rows = list_search(&db.conn, ListFilter::default()).await.items;
        assert_eq!(rows.len(), 3);

        assert_eq!(rows[0].qname.as_deref(), Some("example.com"));
        assert_eq!(rows[0].blocked, Some(true));
        // older than the migration 7 backfill window
        assert_eq!(rows[0].client_name, None);

        assert_eq!(rows[1].client, "");
        assert_eq!(rows[1].cache_hit, Some(true));

        assert_eq!(rows[2].kind, LogKind::Error);
        assert_eq!(rows[2].qname, None);
        assert_eq!(rows[2].error_message.as_deref(), Some("timeout"));
    }

    #[tokio::test]
    async fn test_batch_insert_reuses_domains_and_clients() {
        let db = setup_metrics_test_db().await.unwrap();
        batch_insert(&db.conn, &[make_query(1000), make_query(2000)])
            .await
            .unwrap();
        batch_insert(&db.conn, &[make_query(3000)]).await.unwrap();

        let (domains, clients): (i64, i64) = db
            .conn
            .interact(|c| {
                c.query_row(
                    "SELECT (SELECT COUNT(*) FROM domains), (SELECT COUNT(*) FROM log_clients)",
                    [],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
            })
            .await
            .unwrap();
        assert_eq!((domains, clients), (1, 1));
        assert_eq!(list_search(&db.conn, ListFilter::default()).await.items.len(), 3);
    }

    #[tokio::test]
    async fn test_renamed_client_keeps_old_name_on_old_rows() {
        let db = setup_metrics_test_db().await.unwrap();
        let mut before = make_query(1000);
        before.client_name = Some("old-name".to_string());
        let mut after = make_query(2000);
        after.client_name = Some("new-name".to_string());
        batch_insert(&db.conn, &[before, after]).await.unwrap();

        let names: Vec<Option<String>> = list_search(&db.conn, ListFilter::default())
            .await
            .items
            .into_iter()
            .map(|a| a.client_name)
            .collect();
        assert_eq!(names, vec![Some("old-name".to_string()), Some("new-name".to_string())]);
    }

    #[tokio::test]
    async fn test_filter_search_full_ip_matches_client_named_like_an_ip() {
        let db = setup_metrics_test_db().await.unwrap();
        let mut named = make_query(1000);
        named.client = "10.0.0.5".to_string();
        named.client_name = Some("10.0.0.4".to_string());
        batch_insert(&db.conn, &[named, make_query(2000)]).await.unwrap();

        let page = list_search(
            &db.conn,
            ListFilter {
                search: Some("10.0.0.4".to_string()),
                ..Default::default()
            },
        )
        .await;

        assert_eq!(page.total, Some(1));
        assert_eq!(page.items[0].client, "10.0.0.5");
    }

    #[tokio::test]
    async fn test_filter_search_without_matches_returns_empty_page() {
        let db = setup_metrics_test_db().await.unwrap();
        batch_insert(&db.conn, &[make_query(1000)]).await.unwrap();

        let page = list_search(
            &db.conn,
            ListFilter {
                search: Some("nothing-matches".to_string()),
                ..Default::default()
            },
        )
        .await;

        assert!(page.items.is_empty());
        assert_eq!(page.total, Some(0));
    }

    #[tokio::test]
    async fn test_sort_by_qname_includes_rows_without_domain() {
        let db = setup_metrics_test_db().await.unwrap();
        let mut b_old = make_query(1000);
        b_old.qname = Some("b.com".to_string());
        let mut b_new = make_query(2000);
        b_new.qname = Some("b.com".to_string());
        let mut a = make_query(3000);
        a.qname = Some("a.com".to_string());
        let mut no_domain = make_error(4000);
        no_domain.qname = None;
        batch_insert(&db.conn, &[b_old, b_new, a, no_domain]).await.unwrap();

        let page = list(
            &db.conn,
            10,
            0,
            ListFilter::default(),
            SortColumn::Qname,
            SortDir::Asc,
            true,
        )
        .await
        .unwrap();

        let ts: Vec<i64> = page.items.iter().map(|a| a.ts_ms).collect();
        assert_eq!(ts, vec![4000, 3000, 2000, 1000]);
        assert_eq!(page.total, Some(4));
    }

    #[tokio::test]
    async fn test_sort_by_client_desc() {
        let db = setup_metrics_test_db().await.unwrap();
        let rows: Vec<_> = ["10.0.0.1", "10.0.0.3", "10.0.0.2"]
            .iter()
            .enumerate()
            .map(|(i, ip)| {
                let mut q = make_query(1000 + i as i64);
                q.client = ip.to_string();
                q
            })
            .collect();
        batch_insert(&db.conn, &rows).await.unwrap();

        let page = list(
            &db.conn,
            10,
            0,
            ListFilter::default(),
            SortColumn::Client,
            SortDir::Desc,
            true,
        )
        .await
        .unwrap();

        let ips: Vec<&str> = page.items.iter().map(|a| a.client.as_str()).collect();
        assert_eq!(ips, vec!["10.0.0.3", "10.0.0.2", "10.0.0.1"]);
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
    async fn test_delete_before_removes_unreferenced_domains_and_clients() {
        let db = setup_metrics_test_db().await.unwrap();
        let mut old = make_query(1000);
        old.qname = Some("old.com".to_string());
        old.client_name = Some("old-name".to_string());
        let mut in_metrics = make_query(1500);
        in_metrics.qname = Some("metrics.com".to_string());
        let mut kept = make_query(3000);
        kept.client_name = Some("laptop.lan".to_string());
        batch_insert(&db.conn, &[old, in_metrics, kept]).await.unwrap();
        domain_metrics::batch_upsert(
            &db.conn,
            vec![domain_metrics::DomainMetrics::empty(0, "metrics.com".to_string())],
        )
        .await
        .unwrap();

        assert!(delete_before(&db.conn, 2000).await.unwrap());

        let (domains, clients): (Vec<String>, Vec<String>) = db
            .conn
            .interact(|c| {
                let domains = c
                    .prepare("SELECT name FROM domains ORDER BY name")?
                    .query_map([], |r| r.get(0))?
                    .collect::<Result<_, _>>()?;
                let clients = c
                    .prepare("SELECT name FROM log_clients ORDER BY name")?
                    .query_map([], |r| r.get(0))?
                    .collect::<Result<_, _>>()?;
                Ok((domains, clients))
            })
            .await
            .unwrap();
        assert_eq!(domains, vec!["example.com", "metrics.com"]);
        assert_eq!(clients, vec!["laptop.lan"]);
    }

    async fn migrate_from_v7_and_insert(setup: &'static str) -> i64 {
        let db = setup_metrics_test_db_at(7).await.unwrap();
        db.conn.interact(move |c| c.execute_batch(setup)).await.unwrap();
        run_metrics_db_migrations(&db.conn, Arc::default()).await.unwrap();
        batch_insert(&db.conn, &[make_query(9000)]).await.unwrap();
        db.conn
            .interact(|c| c.query_row("SELECT MAX(id) FROM activity_log", [], |r| r.get(0)))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn test_migration_8_keeps_id_counter() {
        let after_deleting_newest = migrate_from_v7_and_insert(
            "INSERT INTO activity_log (ts_ms, kind, transport, client, qname, dur_ms)
             VALUES (1, 'query', 0, '10.0.0.1', 'a.com', 1), (2, 'query', 0, '10.0.0.1', 'a.com', 1),
                    (3, 'query', 0, '10.0.0.1', 'a.com', 1);
             DELETE FROM activity_log WHERE ts_ms = 3;",
        )
        .await;
        assert_eq!(after_deleting_newest, 4);

        let after_emptying = migrate_from_v7_and_insert(
            "INSERT INTO activity_log (ts_ms, kind, transport, client, qname, dur_ms)
             VALUES (1, 'query', 0, '10.0.0.1', 'a.com', 1), (2, 'query', 0, '10.0.0.1', 'a.com', 1);
             DELETE FROM activity_log;",
        )
        .await;
        assert_eq!(after_emptying, 3);

        assert_eq!(migrate_from_v7_and_insert("").await, 1);
    }

    #[tokio::test]
    async fn test_sort_by_qname_breaks_ties_by_id() {
        let db = setup_metrics_test_db().await.unwrap();
        let rows: Vec<_> = (0..3).map(|_| make_query(1000)).collect();
        batch_insert(&db.conn, &rows).await.unwrap();

        let page = list(
            &db.conn,
            10,
            0,
            ListFilter::default(),
            SortColumn::Qname,
            SortDir::Asc,
            false,
        )
        .await
        .unwrap();

        let ids: Vec<i64> = page.items.iter().map(|a| a.id).collect();
        let mut expected = ids.clone();
        expected.sort_unstable_by(|a, b| b.cmp(a));
        assert_eq!(ids, expected);
    }

    #[tokio::test]
    async fn test_sort_by_qname_with_client_filter() {
        let db = setup_metrics_test_db().await.unwrap();
        let mut b = make_query(1000);
        b.qname = Some("b.com".to_string());
        b.client = "10.0.0.5".to_string();
        let mut a = make_query(2000);
        a.qname = Some("a.com".to_string());
        a.client = "10.0.0.5".to_string();
        let mut other = make_query(3000);
        other.qname = Some("0.com".to_string());
        other.client = "10.0.0.6".to_string();
        batch_insert(&db.conn, &[b, a, other]).await.unwrap();

        let page = list(
            &db.conn,
            10,
            0,
            ListFilter {
                client: Some("10.0.0.5".to_string()),
                ..Default::default()
            },
            SortColumn::Qname,
            SortDir::Asc,
            true,
        )
        .await
        .unwrap();

        let names: Vec<Option<&str>> = page.items.iter().map(|a| a.qname.as_deref()).collect();
        assert_eq!(names, vec![Some("a.com"), Some("b.com")]);
        assert_eq!(page.total, Some(2));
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
