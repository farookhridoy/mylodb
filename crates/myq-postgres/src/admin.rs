//! Server tools for PostgreSQL: overview, sessions, settings, statistics, maintenance and the costliest statements. They answer in the
//! shapes the MySQL tools use, so the same pages show them.

use crate::backend::{explain, PgBackend};
use myq_admin::{KillKind, Maintenance, MaintenanceRow, Process, ProcessList, ServerInfo, TopStatement, Variable};
use myq_core::{BackendError, BackendResult, Dialect, Postgres};
use serde::Serialize;

fn bad(e: impl std::fmt::Display) -> BackendError {
    BackendError(e.to_string())
}

fn s(r: &tokio_postgres::Row, i: usize) -> String {
    r.get::<_, Option<String>>(i).unwrap_or_default()
}

pub async fn server_info(b: &PgBackend) -> BackendResult<ServerInfo> {
    let r = b
        .query(
            "SELECT version(), COALESCE(host(inet_server_addr()), ''), current_setting('port'), \
                    COALESCE((SELECT setting FROM pg_settings WHERE name = 'data_directory'), ''), \
                    current_setting('server_encoding'), \
                    COALESCE((SELECT datcollate FROM pg_database WHERE datname = current_database()), ''), \
                    current_setting('search_path'), current_setting('TimeZone'), current_setting('max_connections'), \
                    EXTRACT(EPOCH FROM now() - pg_postmaster_start_time())::bigint::text, \
                    (SELECT cipher FROM pg_stat_ssl WHERE pid = pg_backend_pid())",
            &[],
        )
        .await?;
    let r = &r[0];
    let version = s(r, 0);
    Ok(ServerInfo {
        version_comment: version.clone(),
        version: version.split_whitespace().nth(1).unwrap_or("").to_string(),
        hostname: s(r, 1),
        port: s(r, 2).parse().unwrap_or(0),
        datadir: s(r, 3),
        charset: s(r, 4),
        collation: s(r, 5),
        // the closest thing PostgreSQL has to an SQL mode that changes what a statement means
        sql_mode: format!("search_path = {}", s(r, 6)),
        time_zone: s(r, 7),
        max_connections: s(r, 8).parse().unwrap_or(0),
        uptime_seconds: s(r, 9).parse().unwrap_or(0),
        ssl_cipher: r.get::<_, Option<String>>(10),
    })
}

/// What the home page shows beyond the server facts.
#[derive(Serialize)]
pub struct Home {
    pub info: ServerInfo,
    pub account: String,
    pub connections: u64,
    pub collation: String,
    pub schemas: usize,
}

pub async fn server_home(b: &PgBackend) -> BackendResult<Home> {
    let info = server_info(b).await?;
    let r = b
        .query(
            "SELECT current_user::text, (SELECT count(*) FROM pg_stat_activity WHERE datname = current_database())::text, \
                    (SELECT count(*) FROM pg_namespace n WHERE NOT (n.nspname LIKE 'pg\\_%' OR n.nspname = 'information_schema'))::text",
            &[],
        )
        .await?;
    let r = &r[0];
    Ok(Home { collation: info.collation.clone(), account: s(r, 0), connections: s(r, 1).parse().unwrap_or(0), schemas: s(r, 2).parse().unwrap_or(0), info })
}

/// Sessions on this database (PostgreSQL shows other databases' sessions too; they are not listed here).
pub async fn process_list(b: &PgBackend) -> BackendResult<ProcessList> {
    let c = b.checkout().await?;
    let own: i32 = c.query_one("SELECT pg_backend_pid()", &[]).await.map_err(explain)?.get(0);
    let rows = c
        .query(
            "SELECT pid::text, COALESCE(usename, ''), COALESCE(host(client_addr), 'local'), datname, COALESCE(state, backend_type), \
                    COALESCE(EXTRACT(EPOCH FROM now() - COALESCE(query_start, backend_start))::bigint, 0)::text, \
                    NULLIF(concat_ws(': ', wait_event_type, wait_event), ''), NULLIF(query, '') \
             FROM pg_stat_activity WHERE datname = current_database() OR datname IS NULL ORDER BY pid",
            &[],
        )
        .await
        .map_err(explain);
    b.give_back(c).await;
    let processes = rows?
        .iter()
        .filter_map(|r| {
            Some(Process {
                id: s(r, 0).parse().ok()?,
                user: s(r, 1),
                host: s(r, 2),
                db: r.get::<_, Option<String>>(3),
                command: s(r, 4),
                time: s(r, 5).parse().unwrap_or(0),
                state: r.get::<_, Option<String>>(6),
                info: r.get::<_, Option<String>>(7),
            })
        })
        .collect();
    Ok(ProcessList { processes, self_id: own as u64 })
}

/// Cancel the statement (`pg_cancel_backend`) or end the session (`pg_terminate_backend`).
pub async fn kill(b: &PgBackend, pid: u64, kind: KillKind) -> BackendResult<()> {
    let c = b.checkout().await?;
    let own: i32 = c.query_one("SELECT pg_backend_pid()", &[]).await.map_err(explain)?.get(0);
    if pid == own as u64 {
        b.give_back(c).await;
        return Err(bad("this is the connection used for monitoring; it cannot stop itself"));
    }
    let f = match kind {
        KillKind::Query => "pg_cancel_backend",
        KillKind::Connection => "pg_terminate_backend",
    };
    let r = c.query_one(&format!("SELECT {f}($1::int)"), &[&(pid as i32)]).await.map_err(explain);
    b.give_back(c).await;
    if r?.get::<_, bool>(0) {
        Ok(())
    } else {
        Err(bad("the server did not stop it: the session may have ended already"))
    }
}

/// `pg_settings` with each value as the server writes it (`128MB`), which is also a form it accepts back, and where it came from.
pub async fn settings(b: &PgBackend) -> BackendResult<Vec<Variable>> {
    let rows = b.query("SELECT name, COALESCE(current_setting(name, true), setting), source FROM pg_settings ORDER BY name", &[]).await?;
    Ok(rows.iter().map(|r| Variable { name: s(r, 0), value: s(r, 1), source: Some(s(r, 2)) }).collect())
}

/// Settings that hold a list: each item is a value of its own, since one quoted text would be one item with commas in it.
const LISTS: [&str; 7] = ["search_path", "shared_preload_libraries", "session_preload_libraries", "local_preload_libraries", "temp_tablespaces", "unix_socket_directories", "createrole_self_grant"];

fn setting_literal(name: &str, value: &str) -> String {
    let quote = |v: &str| format!("'{}'", v.replace('\'', "''"));
    if LISTS.contains(&name) && !value.trim().is_empty() {
        return value.split(',').map(|v| quote(v.trim().trim_matches('"'))).collect::<Vec<_>>().join(", ");
    }
    quote(value.trim())
}

/// `ALTER SYSTEM SET` and a reload. The change is stored for every session; a setting that needs a restart says so.
pub async fn set_setting(b: &PgBackend, name: &str, value: &str) -> BackendResult<Vec<String>> {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '.') {
        return Err(bad(format!("\"{name}\" is not a valid setting name")));
    }
    let literal = setting_literal(name, value);
    let c = b.checkout().await?;
    let r = async {
        let ctx: Option<String> = c.query_opt("SELECT context FROM pg_settings WHERE name = $1", &[&name]).await.map_err(explain)?.map(|r| r.get(0));
        let Some(ctx) = ctx else { return Err(bad(format!("there is no setting named \"{name}\""))) };
        if ctx == "internal" {
            return Err(bad(format!("\"{name}\" is fixed when the server is built and cannot be changed")));
        }
        // two calls: statements sent together form a transaction, where ALTER SYSTEM is refused
        c.batch_execute(&format!("ALTER SYSTEM SET {name} = {literal}")).await.map_err(explain)?;
        c.batch_execute("SELECT pg_reload_conf()").await.map_err(explain)?;
        Ok(if ctx == "postmaster" { vec![format!("\"{name}\" changes only after the server restarts")] } else { vec![] })
    }
    .await;
    b.give_back(c).await;
    r
}

/// Cumulative counters of this database plus the figures the charts use, as name and value.
pub async fn status(b: &PgBackend) -> BackendResult<Vec<(String, String)>> {
    let r = b
        .query(
            "SELECT d.numbackends, d.xact_commit, d.xact_rollback, d.blks_read, d.blks_hit, d.tup_returned, d.tup_fetched, d.tup_inserted, d.tup_updated, \
                    d.tup_deleted, d.conflicts, d.temp_files, d.temp_bytes, d.deadlocks, pg_database_size(d.datname), \
                    (SELECT count(*) FROM pg_stat_activity a WHERE a.datname = d.datname AND a.state = 'active'), \
                    (SELECT count(*) FROM pg_stat_activity a WHERE a.datname = d.datname AND a.state = 'idle in transaction') \
             FROM pg_stat_database d WHERE d.datname = current_database()",
            &[],
        )
        .await?;
    let r = r.first().ok_or_else(|| bad("the server returned no statistics for this database"))?;
    let n = |i: usize| -> i64 { r.try_get::<_, i64>(i).or_else(|_| r.try_get::<_, i32>(i).map(i64::from)).unwrap_or(0) };
    let (commit, rollback, read, hit) = (n(1), n(2), n(3), n(4));
    Ok(vec![
        ("connections".into(), n(0).to_string()),
        ("active_connections".into(), n(15).to_string()),
        ("idle_in_transaction".into(), n(16).to_string()),
        ("xact_commit".into(), commit.to_string()),
        ("xact_rollback".into(), rollback.to_string()),
        ("xact_total".into(), (commit + rollback).to_string()),
        ("blks_read".into(), read.to_string()),
        ("blks_hit".into(), hit.to_string()),
        ("blks_total".into(), (read + hit).to_string()),
        ("tup_returned".into(), n(5).to_string()),
        ("tup_fetched".into(), n(6).to_string()),
        ("tup_read".into(), (n(5) + n(6)).to_string()),
        ("tup_inserted".into(), n(7).to_string()),
        ("tup_updated".into(), n(8).to_string()),
        ("tup_deleted".into(), n(9).to_string()),
        ("conflicts".into(), n(10).to_string()),
        ("temp_files".into(), n(11).to_string()),
        ("temp_bytes".into(), n(12).to_string()),
        ("deadlocks".into(), n(13).to_string()),
        ("database_size_bytes".into(), n(14).to_string()),
    ])
}

/// ANALYZE, VACUUM (the PostgreSQL meaning of Optimize) and REINDEX. PostgreSQL has no CHECK or REPAIR TABLE.
pub async fn maintain(b: &PgBackend, schema: &str, tables: &[String], op: Maintenance) -> BackendResult<Vec<MaintenanceRow>> {
    let (verb, name) = match op {
        Maintenance::Analyze => ("ANALYZE", "analyze"),
        Maintenance::Optimize => ("VACUUM (ANALYZE)", "vacuum"),
        Maintenance::Check { .. } | Maintenance::Repair { .. } => return Err(bad("PostgreSQL has no CHECK TABLE or REPAIR TABLE; choose Analyze or Vacuum")),
    };
    let c = b.checkout().await?;
    let mut out = Vec::new();
    for t in tables {
        let sql = format!("{verb} {}.{}", Postgres.quote_ident(schema), Postgres.quote_ident(t));
        let (msg_type, msg_text) = match c.batch_execute(&sql).await.map_err(explain) {
            Ok(()) => ("status".to_string(), "OK".to_string()),
            Err(e) => ("error".to_string(), e.0),
        };
        out.push(MaintenanceRow { table: format!("{schema}.{t}"), op: name.into(), msg_type, msg_text });
    }
    b.give_back(c).await;
    Ok(out)
}

/// The costliest statements from `pg_stat_statements`, when that extension is installed.
pub async fn top_statements(b: &PgBackend, sort: &str, limit: u32, search: &str) -> BackendResult<Vec<TopStatement>> {
    let have = b.query("SELECT 1 FROM pg_extension WHERE extname = 'pg_stat_statements'", &[]).await?;
    if have.is_empty() {
        return Err(bad("the pg_stat_statements extension is not installed. Add it to shared_preload_libraries, restart the server, then run CREATE EXTENSION pg_stat_statements"));
    }
    let order = match sort {
        "avg" => "mean_exec_time",
        "calls" => "calls",
        "examined" => "(shared_blks_hit + shared_blks_read)",
        _ => "total_exec_time",
    };
    let like = format!("%{}%", search.replace('\\', "\\\\").replace('%', "\\%").replace('_', "\\_"));
    let rows = b
        .query(
            &format!(
                "SELECT COALESCE(d.datname, ''), query, calls::text, total_exec_time::text, mean_exec_time::text, max_exec_time::text, \
                        (shared_blks_hit + shared_blks_read)::text, rows::text \
                 FROM pg_stat_statements s LEFT JOIN pg_database d ON d.oid = s.dbid \
                 WHERE d.datname = current_database() AND query ILIKE $1 ORDER BY {order} DESC LIMIT {}",
                limit.clamp(1, 500)
            ),
            &[&like],
        )
        .await?;
    let f = |r: &tokio_postgres::Row, i: usize| s(r, i).parse::<f64>().unwrap_or(0.0);
    Ok(rows
        .iter()
        .map(|r| TopStatement {
            db: s(r, 0),
            digest_text: s(r, 1),
            calls: f(r, 2) as u64,
            total_ms: f(r, 3),
            avg_ms: f(r, 4),
            max_ms: f(r, 5),
            rows_examined: f(r, 6) as u64,
            rows_sent: f(r, 7) as u64,
            no_index: 0,
            last_seen: String::new(),
        })
        .collect())
}

/// Per schema: name, number of tables and the bytes they take with their indexes (the Schemas page).
pub async fn schema_sizes(b: &PgBackend) -> BackendResult<Vec<(String, u64, u64)>> {
    let rows = b
        .query(
            "SELECT n.nspname, count(c.oid) FILTER (WHERE c.relkind IN ('r','p'))::text, COALESCE(sum(pg_total_relation_size(c.oid)) FILTER (WHERE c.relkind IN ('r','p','m')), 0)::text \
               FROM pg_namespace n LEFT JOIN pg_class c ON c.relnamespace = n.oid GROUP BY n.nspname ORDER BY n.nspname",
            &[],
        )
        .await?;
    Ok(rows.iter().map(|r| (s(r, 0), s(r, 1).parse().unwrap_or(0), s(r, 2).parse().unwrap_or(0))).collect())
}

#[cfg(test)]
mod tests {
    use super::setting_literal;

    #[test]
    fn list_settings_keep_their_items_apart() {
        assert_eq!(setting_literal("search_path", "\"$user\", public"), "'$user', 'public'");
        assert_eq!(setting_literal("work_mem", " 8MB "), "'8MB'");
        assert_eq!(setting_literal("log_line_prefix", "a, it's"), "'a, it''s'");
        assert_eq!(setting_literal("shared_preload_libraries", ""), "''");
    }
}
