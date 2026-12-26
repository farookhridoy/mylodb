//! Replication status: what this server is, who follows it, what it follows, and what holds its write-ahead log back.

use crate::backend::PgBackend;
use myq_core::BackendResult;
use myq_driver::Grid;
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct Section {
    pub title: String,
    pub grid: Grid,
    /// Shown when the list is empty, or the reason it could not be read.
    pub note: String,
}

/// The write-ahead log position to measure from, on a primary and on a standby.
const HERE: &str = "CASE WHEN pg_catalog.pg_is_in_recovery() THEN COALESCE(pg_catalog.pg_last_wal_receive_lsn(), pg_catalog.pg_last_wal_replay_lsn()) ELSE pg_catalog.pg_current_wal_lsn() END";

pub async fn replication(b: &PgBackend) -> BackendResult<Vec<Section>> {
    let queries: [(&str, &[&str], String, &str); 7] = [
        (
            "This server",
            &["Role", "WAL level", "Position", "Behind the primary", "Archiving", "Archiving failures", "Last failure"],
            format!("SELECT CASE WHEN pg_catalog.pg_is_in_recovery() THEN 'standby (read-only)' ELSE 'primary' END, pg_catalog.current_setting('wal_level'), ({HERE})::text,
                CASE WHEN pg_catalog.pg_is_in_recovery() THEN CASE WHEN pg_catalog.pg_last_wal_receive_lsn() = pg_catalog.pg_last_wal_replay_lsn() THEN 'nothing waiting' ELSE date_trunc('second', now() - pg_catalog.pg_last_xact_replay_timestamp())::text END END,
                pg_catalog.current_setting('archive_mode'), a.failed_count::text, date_trunc('second', a.last_failed_time)::text FROM pg_catalog.pg_stat_archiver a"),
            "",
        ),
        (
            "Standbys and subscribers connected to it",
            &["Name", "Address", "State", "Kind", "Not sent", "Not replayed", "Replay lag"],
            format!("SELECT application_name, host(client_addr), state, sync_state, pg_catalog.pg_size_pretty(pg_catalog.pg_wal_lsn_diff({HERE}, sent_lsn)), pg_catalog.pg_size_pretty(pg_catalog.pg_wal_lsn_diff({HERE}, replay_lsn)), date_trunc('milliseconds', replay_lag)::text FROM pg_catalog.pg_stat_replication ORDER BY 1"),
            "Nothing is replicating from this server now.",
        ),
        (
            "What it follows",
            &["State", "Primary", "Port", "Slot", "Last message"],
            "SELECT status, sender_host, sender_port::text, slot_name, date_trunc('second', last_msg_receipt_time)::text FROM pg_catalog.pg_stat_wal_receiver".into(),
            "This server does not follow a primary.",
        ),
        (
            "Replication slots",
            &["Slot", "Type", "Database", "In use", "WAL kept for it", "State"],
            format!("SELECT slot_name::text, slot_type, database::text, CASE WHEN active THEN 'yes' ELSE 'no' END, pg_catalog.pg_size_pretty(pg_catalog.pg_wal_lsn_diff({HERE}, restart_lsn)), wal_status FROM pg_catalog.pg_replication_slots ORDER BY active, 1"),
            "There are no replication slots.",
        ),
        (
            "Publications in this database",
            &["Publication", "Owner", "Tables", "Sends"],
            "SELECT p.pubname::text, pg_catalog.pg_get_userbyid(p.pubowner)::text, CASE WHEN p.puballtables THEN 'all' ELSE (SELECT count(*) FROM pg_catalog.pg_publication_tables t WHERE t.pubname = p.pubname)::text END,
                concat_ws(', ', CASE WHEN p.pubinsert THEN 'insert' END, CASE WHEN p.pubupdate THEN 'update' END, CASE WHEN p.pubdelete THEN 'delete' END, CASE WHEN p.pubtruncate THEN 'truncate' END) FROM pg_catalog.pg_publication p ORDER BY 1".into(),
            "This database publishes nothing.",
        ),
        (
            "Subscriptions in this database",
            &["Subscription", "Enabled", "Working", "Last message", "Publications"],
            "SELECT s.subname::text, CASE WHEN s.subenabled THEN 'yes' ELSE 'no' END, CASE WHEN t.pid IS NULL THEN 'no' ELSE 'yes' END, date_trunc('second', t.last_msg_receipt_time)::text, array_to_string(s.subpublications, ', ')
             FROM (SELECT oid, subdbid, subname, subenabled, subpublications FROM pg_catalog.pg_subscription) s LEFT JOIN pg_catalog.pg_stat_subscription t ON t.subid = s.oid AND t.relid IS NULL
             WHERE s.subdbid = (SELECT oid FROM pg_catalog.pg_database WHERE datname = pg_catalog.current_database()) ORDER BY 1".into(),
            "This database subscribes to nothing.",
        ),
        (
            "Synchronous commit",
            &["Setting", "Value"],
            "SELECT name, setting FROM pg_catalog.pg_settings WHERE name IN ('synchronous_commit', 'synchronous_standby_names', 'max_wal_senders', 'max_replication_slots', 'hot_standby') ORDER BY 1".into(),
            "",
        ),
    ];
    let mut out = Vec::new();
    for (title, columns, sql, empty) in queries {
        let columns: Vec<String> = columns.iter().map(|c| c.to_string()).collect();
        // one part that this account may not see does not hide the others
        let (rows, note) = match b.query(&sql, &[]).await {
            Ok(rows) => (rows.iter().map(|r| (0..columns.len()).map(|i| r.get::<_, Option<String>>(i)).collect()).collect(), empty.to_string()),
            Err(e) => (vec![], format!("Not available: {}", e.0)),
        };
        out.push(Section { title: title.into(), grid: Grid { columns, rows }, note });
    }
    Ok(out)
}
