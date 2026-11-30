-- '' is no domain
CREATE TABLE domains (id INTEGER PRIMARY KEY, name TEXT NOT NULL UNIQUE);

-- '' is no name, a rename adds a new pair so older logs keep the old name
CREATE TABLE log_clients (
    id INTEGER PRIMARY KEY,
    ip TEXT NOT NULL,
    name TEXT NOT NULL DEFAULT '',
    UNIQUE (ip, name)
);

INSERT OR IGNORE INTO domains (name) SELECT COALESCE(qname, '') FROM activity_log;
INSERT OR IGNORE INTO domains (name) SELECT qname FROM metrics_by_domain;
INSERT OR IGNORE INTO log_clients (ip, name) SELECT COALESCE(client, ''), COALESCE(client_name, '') FROM activity_log;

CREATE TABLE activity_log_new (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    ts_ms INTEGER NOT NULL,
    kind INTEGER NOT NULL, -- 0 query, 1 error
    transport INTEGER NOT NULL,
    client_id INTEGER NOT NULL,
    qname_id INTEGER NOT NULL,
    qtype INTEGER,
    dur_ms INTEGER NOT NULL,
    rcode INTEGER,
    blocked INTEGER,
    cache_hit INTEGER,
    rate_limited INTEGER,
    error_type INTEGER,
    error_message TEXT,
    rule_id BLOB,
    upstream_protocol INTEGER
);

INSERT INTO activity_log_new
SELECT
    a.id,
    a.ts_ms,
    CASE a.kind WHEN 'error' THEN 1 ELSE 0 END,
    a.transport,
    c.id,
    d.id,
    a.qtype,
    a.dur_ms,
    a.rcode,
    a.blocked,
    a.cache_hit,
    a.rate_limited,
    a.error_type,
    a.error_message,
    a.rule_id,
    a.upstream_protocol
FROM activity_log a
JOIN log_clients c ON c.ip = COALESCE(a.client, '') AND c.name = COALESCE(a.client_name, '')
JOIN domains d ON d.name = COALESCE(a.qname, '');

-- keep the id counter, the old one is dropped with the table and ids are used as row keys
INSERT INTO sqlite_sequence (name, seq)
SELECT 'activity_log_new', 0
WHERE NOT EXISTS (SELECT 1 FROM sqlite_sequence WHERE name = 'activity_log_new');
UPDATE sqlite_sequence
SET seq = MAX(seq, COALESCE((SELECT seq FROM sqlite_sequence WHERE name = 'activity_log'), 0))
WHERE name = 'activity_log_new';

DROP TABLE activity_log;
ALTER TABLE activity_log_new RENAME TO activity_log;

-- kind DESC puts errors before queries at the same timestamp
CREATE INDEX idx_activity_log_ts_kind_id ON activity_log (ts_ms DESC, kind DESC, id DESC);
CREATE INDEX idx_activity_log_client_ts ON activity_log (client_id, ts_ms);
CREATE INDEX idx_activity_log_qname_ts ON activity_log (qname_id, ts_ms);
CREATE INDEX idx_activity_log_rule_id_ts ON activity_log (rule_id, ts_ms) WHERE rule_id IS NOT NULL;
CREATE INDEX idx_activity_log_blocked_ts ON activity_log (ts_ms) WHERE blocked = 1;
CREATE INDEX idx_activity_log_cache_hit_ts ON activity_log (ts_ms) WHERE cache_hit = 1;
CREATE INDEX idx_activity_log_rate_limited_ts ON activity_log (ts_ms) WHERE rate_limited = 1;
CREATE INDEX idx_activity_log_error_ts ON activity_log (ts_ms) WHERE kind = 1;

CREATE TABLE metrics_by_domain_new (
    bucket_ts INTEGER NOT NULL,
    domain_id INTEGER NOT NULL,
    total_count INTEGER NOT NULL DEFAULT 0,
    blocked_count INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (bucket_ts, domain_id)
);

INSERT INTO metrics_by_domain_new
SELECT m.bucket_ts, d.id, m.total_count, m.blocked_count
FROM metrics_by_domain m
JOIN domains d ON d.name = m.qname;

DROP TABLE metrics_by_domain;
ALTER TABLE metrics_by_domain_new RENAME TO metrics_by_domain;

CREATE INDEX idx_domain_metrics_domain_ts_total ON metrics_by_domain (domain_id, bucket_ts, total_count);
CREATE INDEX idx_domain_metrics_domain_ts_blocked ON metrics_by_domain (domain_id, bucket_ts, blocked_count);
