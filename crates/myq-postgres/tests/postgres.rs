//! PostgreSQL through the engine contract, against a real server. Runs only when MYLODB_TEST_PG_PORT is set, so that a developer's
//! own server is never touched by accident. Creates and drops only its own `mylodb_itest_*` schema.

use myq_core::{Backend, Kind};
use myq_data::{Assign, CellValue, Change, ColumnFilter, Dest, ExportFormat, ExportOptions, Op, PageSpec, Sort};
use myq_driver::{ConnConfig, SslMode};
use myq_postgres::{apply_role, drop_role_sql, grant_statements, grants_of, list_roles, role_statements, Grant, Role, kill, maintain, process_list, server_home, server_info, set_setting, settings, status, top_statements, dump, is_archive, restore, DumpFormat, DumpOptions, RestoreOptions, apply_ddl, ddl_statements, drop_object_sql, explain, object_script, error_log, slow_log, replication, index_advice, find_usages, estimate_rows, refresh_view_sql, materialized_views, read_table_def, apply_changes, count_rows, estimate_count, export_query, export_table, fetch_cell, fetch_page, lookup, preview_changes, probe, table_meta, CancelToken, PgBackend};
use myq_schema::ddl::{ColumnDef, ColumnDefault, ForeignKeyDef, Generated, IndexColumn, IndexDef, IndexKind, RefAction, TableDef};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

fn cfg() -> Option<ConnConfig> {
    let port = std::env::var("MYLODB_TEST_PG_PORT").ok()?.parse().ok()?;
    Some(ConnConfig {
        host: std::env::var("MYLODB_TEST_PG_HOST").unwrap_or_else(|_| "127.0.0.1".into()),
        port,
        user: std::env::var("MYLODB_TEST_PG_USER").unwrap_or_else(|_| "postgres".into()),
        password: std::env::var("MYLODB_TEST_PG_PASSWORD").ok(),
        database: None,
        ssl: SslMode::Disabled,
        ..Default::default()
    })
}

fn text(column: &str, value: &str) -> Assign {
    Assign { column: column.into(), value: CellValue::Text(value.into()) }
}

fn filter(column: &str, op: Op, values: &[&str]) -> ColumnFilter {
    ColumnFilter { column: column.into(), op, values: values.iter().map(|v| v.to_string()).collect() }
}

/// A schema of its own, dropped afterwards even when an assertion fails.
async fn with_schema<F, Fut>(tag: &str, body: F)
where
    F: FnOnce(ConnConfig, PgBackend, String) -> Fut,
    Fut: std::future::Future<Output = ()> + Send + 'static,
{
    let Some(cfg) = cfg() else { return eprintln!("SKIP: set MYLODB_TEST_PG_PORT to run the PostgreSQL tests") };
    let b = PgBackend::new(cfg.clone());
    let s = format!("mylodb_itest_{tag}_{}", std::process::id());
    let made = b.run(None, &format!("DROP SCHEMA IF EXISTS {s} CASCADE; CREATE SCHEMA {s}")).await.expect("a server is expected");
    assert!(made.iter().all(|r| r.error.is_none()), "{made:?}");
    let outcome = tokio::spawn(body(cfg, b.clone(), s.clone())).await;
    let _ = b.run(None, &format!("DROP SCHEMA IF EXISTS {s} CASCADE")).await;
    outcome.unwrap();
}

#[tokio::test]
async fn browse_and_run() {
    with_schema("browse", |cfg, b, s| async move {
        assert!(probe(&cfg).await.unwrap().version.starts_with("PostgreSQL "));
        let setup = format!(
            "CREATE TABLE {s}.item (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, code text UNIQUE, name varchar(20), blob bytea);
             COMMENT ON TABLE {s}.item IS 'things';
             CREATE INDEX item_name ON {s}.item (name, code);
             CREATE TABLE {s}.\"Odd name\" (\"A;b\" serial);
             CREATE VIEW {s}.v_item AS SELECT id FROM {s}.item;
             CREATE FUNCTION {s}.two() RETURNS int LANGUAGE plpgsql AS $$ BEGIN RETURN 2; END; $$"
        );
        let r = b.run(None, &setup).await.unwrap();
        assert!(r.len() == 6 && r.iter().all(|r| r.error.is_none()), "{r:?}");

        assert!(b.databases().await.unwrap().iter().any(|d| d.name == s && !d.system));
        let index = b.index(false).await.unwrap();
        assert!(index.iter().all(|n| !n.database.starts_with("pg_")), "system schemas are hidden");
        let mine: Vec<_> = index.iter().filter(|n| n.database == s).map(|n| (n.name.as_str(), format!("{:?}", n.kind))).collect();
        assert_eq!(mine, [(s.as_str(), "Database".into()), ("Odd name", "Table".into()), ("item", "Table".into()), ("v_item", "View".into()), ("two()", "Function".into()), ("Odd name_A;b_seq", "Sequence".into())]);
        assert!(b.column_nodes(&s).await.unwrap().iter().any(|n| n.name == "A;b" && n.parent.as_deref() == Some("Odd name")));

        let tables = b.tables(&s).await.unwrap();
        let item = tables.iter().find(|t| t.name == "item").unwrap();
        assert!(!item.is_view && item.comment == "things" && item.bytes.is_some());
        let cols = b.columns(&s, "item").await.unwrap();
        let got: Vec<_> = cols.iter().map(|c| (c.name.as_str(), c.column_type.as_str(), c.nullable, c.key.as_str(), c.extra.as_str())).collect();
        assert_eq!(got[0], ("id", "integer", false, "PRI", "identity"));
        assert_eq!(got[1], ("code", "text", true, "UNI", ""));
        assert_eq!(got[2], ("name", "character varying(20)", true, "MUL", ""));
        assert_eq!(b.columns(&s, "Odd name").await.unwrap()[0].extra, "auto_increment");
        let idx = b.indexes(&s, "item").await.unwrap();
        assert_eq!((idx[0].name.as_str(), idx[0].unique, idx[0].columns.clone()), ("PRIMARY", true, vec!["id".to_string()]));
        assert!(idx.iter().any(|i| i.name == "item_name" && !i.unique && i.columns == ["name", "code"] && i.kind == "BTREE"), "{idx:?}");

        // the chosen schema is first in the search path; values come back as text, NULL stays NULL
        let r = b.run(Some(&s), "INSERT INTO item (code, name, blob) VALUES ('a', 'Ann', '\\x0a1b'), ('b', NULL, NULL); SELECT id, name, blob, true AS t FROM item ORDER BY id; SELECT nope; SELECT two()").await.unwrap();
        assert_eq!((r[0].affected_rows, r[0].error.as_deref()), (2, None));
        let set = &r[1].sets[0];
        assert_eq!(set.columns.iter().map(|c| (c.name.as_str(), c.type_name.as_str(), c.binary)).collect::<Vec<_>>(), [("id", "int4", false), ("name", "varchar", false), ("blob", "bytea", true), ("t", "bool", false)]);
        assert_eq!(set.rows[0], vec![Some("1".to_string()), Some("Ann".into()), Some("0A1B".into()), Some("t".into())]);
        assert_eq!(set.rows[1][1], None);
        assert!(r[2].error.as_deref().unwrap().contains("42703"), "{:?}", r[2].error);
        assert_eq!(r[3].sets[0].rows[0][0].as_deref(), Some("2"), "a failing statement does not stop the ones after it");

        // an empty result still has its columns, and a long one is cut
        let r = b.run(Some(&s), "SELECT id FROM item WHERE false; SELECT g FROM generate_series(1, 10005) g; COPY item TO STDOUT").await.unwrap();
        assert_eq!((r[0].sets[0].columns.len(), r[0].sets[0].rows.len()), (1, 0));
        assert_eq!((r[1].sets[0].rows.len(), r[1].sets[0].total_rows, r[1].sets[0].truncated), (10_000, 10_005, true));
        assert!(r[2].error.as_deref().unwrap().contains("not supported"));

        // session settings do not leak into the next run
        b.run(None, "SET statement_timeout = 1; BEGIN").await.unwrap();
        let r = b.run(None, "SHOW statement_timeout").await.unwrap();
        assert_eq!(r[0].sets[0].rows[0][0].as_deref(), Some("0"));
    })
    .await;
}

#[tokio::test]
async fn a_read_only_connection_cannot_be_made_to_write() {
    with_schema("ro", |cfg, b, s| async move {
        b.run(None, &format!("CREATE TABLE {s}.t (n int); INSERT INTO {s}.t VALUES (1)")).await.unwrap();
        let ro = PgBackend::new(ConnConfig { read_only: true, ..cfg });
        for attempt in [
            format!("DELETE FROM {s}.t"),
            format!("DROP TABLE {s}.t"),
            format!("SET default_transaction_read_only = off; DELETE FROM {s}.t"),
            format!("COMMIT; DELETE FROM {s}.t"),
            format!("BEGIN READ WRITE; DELETE FROM {s}.t"),
            format!("SET SESSION CHARACTERISTICS AS TRANSACTION READ WRITE; DELETE FROM {s}.t"),
            format!("SELECT set_config('default_transaction_read_only', 'off', false); DELETE FROM {s}.t"),
            format!("WITH x AS (SELECT set_config('transaction_read_only', 'off', true)) DELETE FROM {s}.t"),
            format!("DO $$ BEGIN COMMIT; DELETE FROM {s}.t; END $$"),
        ] {
            let r = ro.run(None, &attempt).await.unwrap();
            assert!(r.last().unwrap().error.is_some(), "{attempt}: {r:?}");
        }
        let r = ro.run(None, &format!("SELECT count(*) FROM {s}.t")).await.unwrap();
        assert_eq!(r[0].sets[0].rows[0][0].as_deref(), Some("1"), "the row is still there");
    })
    .await;
}

#[tokio::test]
async fn cancel_and_timeout_stop_a_running_statement() {
    with_schema("cancel", |_, b, _| async move {
        let token = Arc::new(CancelToken::new());
        let (b2, t2) = (b.clone(), token.clone());
        let started = Instant::now();
        let run = tokio::spawn(async move { b2.run_cancellable(None, "SELECT pg_sleep(30); SELECT 1", t2, None).await });
        tokio::time::sleep(Duration::from_millis(700)).await;
        token.cancel().await.unwrap();
        let r = run.await.unwrap().unwrap();
        assert_eq!(r[0].error.as_deref(), Some("Cancelled."));
        assert!(r[1].error.as_deref().unwrap().contains("before it started"));
        let r = b.run_cancellable(None, "SELECT pg_sleep(30)", Arc::new(CancelToken::new()), Some(1)).await.unwrap();
        assert!(r[0].error.as_deref().unwrap().contains("query timeout"), "{r:?}");
        assert!(started.elapsed() < Duration::from_secs(20));
        assert!(b.run(None, "SELECT 1").await.unwrap()[0].error.is_none(), "the backend still works");
    })
    .await;
}

#[tokio::test]
async fn a_wrong_password_or_missing_tls_is_explained() {
    let Some(cfg) = cfg() else { return };
    let e = probe(&ConnConfig { database: Some("no_such_database_here".into()), ..cfg.clone() }).await.err().expect("no such database");
    assert!(e.0.contains("no_such_database_here"), "{e}");
    // encryption that was asked for is never silently dropped
    if probe(&cfg).await.unwrap().ssl_cipher.is_none() {
        match probe(&ConnConfig { ssl: SslMode::SkipVerify, ..cfg }).await {
            Ok(p) => assert!(p.ssl_cipher.is_some()),
            Err(e) => assert!(!e.0.is_empty()),
        }
    }
}

/// Needs a server with TLS whose certificate is signed by MYLODB_TEST_PG_CA for a name that is not the address connected to, and
/// MYLODB_TEST_PG_OTHER_CA, an authority that did not sign it.
#[tokio::test]
async fn each_ssl_mode_checks_what_it_says() {
    let (Some(cfg), Ok(ca), Ok(other)) = (cfg(), std::env::var("MYLODB_TEST_PG_CA"), std::env::var("MYLODB_TEST_PG_OTHER_CA")) else { return };
    let with = |ssl, ca: Option<&str>| ConnConfig { ssl, ssl_ca: ca.map(String::from), ..cfg.clone() };
    let skip = probe(&with(SslMode::SkipVerify, None)).await.unwrap();
    assert!(skip.ssl_cipher.is_some(), "the connection is encrypted");
    assert!(probe(&with(SslMode::VerifyCa, Some(&ca))).await.is_ok(), "right authority, name not checked");
    assert!(probe(&with(SslMode::VerifyCa, Some(&other))).await.is_err(), "wrong authority");
    assert!(probe(&with(SslMode::VerifyCa, None)).await.is_err(), "unknown authority");
    assert!(probe(&with(SslMode::Required, Some(&ca))).await.is_err(), "the name does not match the address");
    // cancel works over TLS too
    let b = PgBackend::new(with(SslMode::SkipVerify, None));
    let token = Arc::new(CancelToken::new());
    let (b2, t2) = (b.clone(), token.clone());
    let run = tokio::spawn(async move { b2.run_cancellable(None, "SELECT pg_sleep(20)", t2, None).await });
    tokio::time::sleep(Duration::from_millis(700)).await;
    token.cancel().await.unwrap();
    assert_eq!(run.await.unwrap().unwrap()[0].error.as_deref(), Some("Cancelled."));
}

const GRID: &str = "CREATE TYPE {s}.mood AS ENUM ('ok', 'sad');
CREATE TABLE {s}.\"Cust\" (id int GENERATED BY DEFAULT AS IDENTITY PRIMARY KEY, \"Name\" varchar(10) NOT NULL);
CREATE TABLE {s}.row (id serial PRIMARY KEY, cust int REFERENCES {s}.\"Cust\", note text, amount numeric(10,2), flag boolean DEFAULT true, at timestamptz, mood {s}.mood,
  tags text[], doc jsonb, raw bytea, twice numeric GENERATED ALWAYS AS (amount * 2) STORED);
INSERT INTO {s}.\"Cust\" (\"Name\") VALUES ('Ann'), ('Bob');
INSERT INTO {s}.row (cust, note, amount, at, mood, tags, doc, raw) SELECT 1 + g % 2, 'note ' || g, g, '2026-01-02 03:04:05.123456+00', 'ok', ARRAY['a,b', 'c'], '{\"k\": 1}', '\\x00ff' FROM generate_series(1, 25) g;
CREATE VIEW {s}.v AS SELECT id FROM {s}.row;
CREATE TABLE {s}.nokey (a int);
CREATE TABLE {s}.uniq (a int NOT NULL, b int NOT NULL, c int UNIQUE, UNIQUE (a, b))";

#[tokio::test]
async fn the_grid_pages_filters_and_counts() {
    with_schema("grid", |_, b, s| async move {
        let r = b.run(None, &GRID.replace("{s}", &s)).await.unwrap();
        assert!(r.iter().all(|r| r.error.is_none()), "{r:?}");
        let m = table_meta(&b, &s, "row").await.unwrap();
        assert_eq!((m.meta.primary_key.clone(), m.meta.row_key.clone(), m.meta.read_only_reason.clone()), (vec!["id".to_string()], vec!["id".to_string()], None));
        let col = |n: &str| m.meta.columns.iter().find(|c| c.name == n).unwrap();
        assert_eq!((col("id").data_type.as_str(), col("id").auto_increment, col("note").data_type.as_str(), col("raw").binary, col("twice").generated), ("int", true, "text", true, true));
        assert_eq!(col("flag").default.as_deref(), Some("true"));
        assert_eq!(m.meta.foreign_keys[0].ref_table, "Cust");
        assert_eq!(table_meta(&b, &s, "uniq").await.unwrap().meta.row_key, ["a", "b"].map(String::from).to_vec(), "a nullable unique column cannot identify a row");
        assert!(table_meta(&b, &s, "v").await.unwrap().meta.read_only_reason.unwrap().contains("views"));
        assert!(table_meta(&b, &s, "nokey").await.unwrap().meta.read_only_reason.is_some());
        assert!(table_meta(&b, &s, "missing").await.err().unwrap().contains("not found"));

        let page = fetch_page(&b, &m, &PageSpec { limit: 10, offset: 20, ..Default::default() }).await.unwrap();
        assert_eq!((page.rows.len(), page.has_more, page.has_prev, page.rows[0][0].as_deref()), (5, false, true, Some("21")));
        let first = &page.rows[0];
        let at = |n: &str| page.columns.iter().position(|c| c.name == n).unwrap();
        assert_eq!((first[at("raw")].as_deref(), first[at("flag")].as_deref(), first[at("tags")].as_deref()), (Some("00FF"), Some("true"), Some("{\"a,b\",c}")));

        // every filter kind, on text, numbers, dates, enums and json; the sort is by value, not by text
        let spec = |filters| PageSpec { filters, sort: vec![Sort { column: "id".into(), desc: true }], ..Default::default() };
        for (f, want) in [
            (filter("note", Op::Contains, &["NOTE 2"]), 7),
            (filter("note", Op::NotContains, &["note 2"]), 18),
            (filter("note", Op::StartsWith, &["note 1"]), 11),
            (filter("note", Op::EndsWith, &["5"]), 3),
            (filter("note", Op::Regexp, &["^note [0-9]$"]), 9),
            (filter("note", Op::IsEmpty, &[]), 0),
            (filter("amount", Op::Between, &["3", "5"]), 3),
            (filter("id", Op::In, &["1", "2", "99"]), 2),
            (filter("amount", Op::Gt, &["20"]), 5),
            (filter("mood", Op::Eq, &["ok"]), 25),
            (filter("at", Op::Le, &["2026-01-02 03:04:05.123456+00"]), 25),
            (filter("doc", Op::Contains, &["\"k\""]), 25),
            (filter("cust", Op::IsNull, &[]), 0),
        ] {
            let got = count_rows(&b, &m, std::slice::from_ref(&f), None, None).await.unwrap_or_else(|e| panic!("{f:?}: {e}"));
            assert_eq!(got, want, "{f:?}");
            assert_eq!(fetch_page(&b, &m, &spec(vec![f])).await.unwrap().rows.len() as u64, want);
        }
        assert_eq!(fetch_page(&b, &m, &spec(vec![])).await.unwrap().rows[0][0].as_deref(), Some("25"), "25 before 3: sorted as numbers");
        assert_eq!(count_rows(&b, &m, &[], Some("id < 4 -- comment"), None).await.unwrap(), 3);
        assert!(count_rows(&b, &m, &[filter("id", Op::Eq, &["x"])], None, None).await.is_err());
        assert!(count_rows(&b, &m, &[filter("nope", Op::Eq, &["1"])], None, None).await.is_err());
        // a typed condition cannot change anything, even by calling something that writes
        let seq = format!("nextval('{s}.row_id_seq') > 0");
        assert!(count_rows(&b, &m, &[], Some(&seq), None).await.unwrap_err().contains("25006"));
        b.run(None, &format!("ANALYZE {s}.row")).await.unwrap();
        assert_eq!(estimate_count(&b, &m, &[], None).await.unwrap(), Some(25));

        let cust = table_meta(&b, &s, "Cust").await.unwrap();
        let found = lookup(&b, &cust, "id", "bo", 10).await.unwrap();
        assert_eq!((found.len(), found[0].value.as_str(), found[0].label.as_deref()), (1, "2", Some("Bob")));
        let cell = fetch_cell(&b, &m, &[text("id", "1")], "raw").await.unwrap();
        assert_eq!((cell.len, cell.base64.as_deref()), (2, Some("AP8=")));
        b.run(None, &format!("UPDATE {s}.row SET note = repeat('é', 5000) WHERE id = 1")).await.unwrap();
        let page = fetch_page(&b, &m, &PageSpec { limit: 1, ..Default::default() }).await.unwrap();
        assert_eq!(page.long_cells.len(), 1);
        assert!(page.rows[0][page.long_cells[0].1].as_ref().unwrap().len() <= myq_data::CELL_PREVIEW);
        assert_eq!(fetch_cell(&b, &m, &[text("id", "1")], "note").await.unwrap().len, 10_000);
    })
    .await;
}

#[tokio::test]
async fn staged_edits_apply_together_or_not_at_all() {
    with_schema("edit", |cfg, b, s| async move {
        b.run(None, &GRID.replace("{s}", &s)).await.unwrap();
        let m = table_meta(&b, &s, "row").await.unwrap();
        let count = |sql: String| { let b = b.clone(); async move { b.run(None, &sql).await.unwrap()[0].sets[0].rows[0][0].clone().unwrap() } };
        let changes = vec![
            Change::Update { key: vec![text("id", "1")], set: vec![text("note", "O'Neil \\ x"), text("raw", "0xCAFE"), text("mood", "sad"), text("tags", "{x}"), Assign { column: "flag".into(), value: CellValue::Default }, Assign { column: "at".into(), value: CellValue::Null }] },
            Change::Insert { values: vec![text("cust", "2"), text("amount", "1.5"), Assign { column: "id".into(), value: CellValue::Default }] },
            Change::Delete { key: vec![text("id", "2")] },
        ];
        let shown = preview_changes(&m, &changes).unwrap();
        assert!(shown[0].contains("'O''Neil \\ x'") && shown[0].contains("'\\xCAFE'") && shown[0].contains("DEFAULT"), "{}", shown[0]);
        let (done, ran) = apply_changes(&b, &s, "row", &changes).await.unwrap();
        assert_eq!((done.applied, done.insert_ids.clone(), ran.len()), (3, vec![26], 3));
        assert_eq!(count(format!("SELECT concat_ws('|', note, encode(raw, 'hex'), mood, tags, flag, at IS NULL) FROM {s}.row WHERE id = 1")).await, "O'Neil \\ x|cafe|sad|{x}|t|t");
        // the preview is runnable SQL
        let r = b.run(None, &shown[0]).await.unwrap();
        assert!(r[0].error.is_none(), "{r:?}");

        // the second change fails, so the first is undone
        for bad in [
            Change::Delete { key: vec![text("id", "999")] },
            Change::Update { key: vec![text("id", "3")], set: vec![text("cust", "77")] },
            Change::Update { key: vec![text("id", "3")], set: vec![text("amount", "abc")] },
            Change::Update { key: vec![text("id", "3")], set: vec![text("twice", "1")] },
            Change::Update { key: vec![text("note", "x")], set: vec![text("amount", "1")] },
        ] {
            let e = apply_changes(&b, &s, "row", &[Change::Delete { key: vec![text("id", "4")] }, bad]).await.err().expect("refused");
            assert!(e.starts_with("change 2:"), "{e}");
        }
        assert_eq!(count(format!("SELECT count(*) FROM {s}.row WHERE id = 4")).await, "1");
        // a value too long for its column is refused, never cut
        let e = apply_changes(&b, &s, "Cust", &[Change::Update { key: vec![text("id", "1")], set: vec![text("Name", "much too long for ten")] }]).await.err().unwrap();
        assert!(e.contains("22001"), "{e}");
        let ro = PgBackend::new(ConnConfig { read_only: true, ..cfg });
        assert!(table_meta(&ro, &s, "row").await.unwrap().meta.read_only_reason.is_some());
        assert!(apply_changes(&ro, &s, "row", &[Change::Delete { key: vec![text("id", "4")] }]).await.err().unwrap().contains("read-only"));
    })
    .await;
}

#[tokio::test]
async fn exports_stream_to_every_kind_of_file() {
    with_schema("export", |_, b, s| async move {
        b.run(None, &GRID.replace("{s}", &s)).await.unwrap();
        let m = table_meta(&b, &s, "row").await.unwrap();
        let dir = std::env::temp_dir().join(format!("mylodb_pgx_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let options = |f: &str| -> ExportOptions { serde_json::from_value(serde_json::json!({ "format": f, "name": "row" })).unwrap() };
        let spec = PageSpec { filters: vec![filter("id", Op::Le, &["3"])], ..Default::default() };
        let csv = dir.join("t.csv");
        let out = export_table(&b, &m, &spec, &options("csv"), Dest::File(&csv), Arc::new(CancelToken::new()), &mut |_| true).await.unwrap();
        assert_eq!(out.rows, 3);
        assert!(std::fs::read_to_string(&csv).unwrap().contains("note 3"));
        // SQL INSERT output loads back into an empty copy of the table
        let sql = dir.join("t.sql");
        assert_eq!(options("sql_insert").format, ExportFormat::SqlInsert);
        export_query(&b, Some(&s), "SELECT id, name FROM (SELECT id, \"Name\" AS name FROM \"Cust\" ORDER BY id) q", &options("sql_insert"), Dest::File(&sql), Arc::new(CancelToken::new()), &mut |_| true).await.unwrap();
        let text = std::fs::read_to_string(&sql).unwrap();
        assert!(text.contains("INSERT INTO \"row\" (\"id\", \"name\")"), "{text}");
        let full = dir.join("full.sql");
        export_table(&b, &m, &spec, &options("sql_insert"), Dest::File(&full), Arc::new(CancelToken::new()), &mut |_| true).await.unwrap();
        // without the generated column, which cannot be inserted
        let insert = std::fs::read_to_string(&full).unwrap();
        let r = b.run(Some(&s), &format!("CREATE TABLE copy_of (LIKE row); {}", insert.replace("INSERT INTO \"row\"", "INSERT INTO copy_of"))).await.unwrap();
        assert!(r.iter().all(|r| r.error.is_none()), "{r:?}\n{insert}");
        let r = b.run(Some(&s), "SELECT count(*) FROM (SELECT id, note, amount, raw, tags, doc, at FROM row WHERE id <= 3 EXCEPT SELECT id, note, amount, raw, tags, doc, at FROM copy_of) d").await.unwrap();
        // jsonb and arrays compare by value
        assert_eq!(r[0].sets[0].rows[0][0].as_deref(), Some("0"));
        for f in ["json", "json_lines", "xml", "html", "xlsx"] {
            let p = dir.join(format!("q.{f}"));
            let out = export_query(&b, Some(&s), "TABLE \"Cust\"", &options(f), Dest::File(&p), Arc::new(CancelToken::new()), &mut |_| true).await.unwrap();
            assert!(out.rows == 2 && std::fs::metadata(&p).unwrap().len() > 0, "{f}");
        }
        for refused in ["DELETE FROM row", "SELECT 1; SELECT 2", "WITH d AS (DELETE FROM row RETURNING *) SELECT * FROM d"] {
            let e = export_query(&b, Some(&s), refused, &options("csv"), Dest::File(&dir.join("no.csv")), Arc::new(CancelToken::new()), &mut |_| true).await;
            assert!(e.is_err(), "{refused}");
        }
        // stopping part way
        let e = export_query(&b, None, "SELECT g FROM generate_series(1, 5000) g", &options("csv"), Dest::File(&dir.join("c.csv")), Arc::new(CancelToken::new()), &mut |_| false).await;
        assert_eq!(e.err().as_deref(), Some("cancelled"));
        assert!(b.run(None, "SELECT 1").await.unwrap()[0].error.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    })
    .await;
}

fn col(name: &str, ty: &str) -> ColumnDef {
    ColumnDef { name: name.into(), data_type: ty.into(), nullable: true, ..Default::default() }
}

fn index(name: &str, kind: IndexKind, columns: &[&str]) -> IndexDef {
    IndexDef { name: name.into(), original_name: None, kind, columns: columns.iter().map(|c| IndexColumn { name: c.to_string(), length: None, desc: false }).collect() }
}

/// Apply a design and read the table back; the design read back must need no further change.
async fn design(b: &PgBackend, s: &str, original: Option<&TableDef>, desired: &TableDef) -> TableDef {
    let statements = ddl_statements(s, original, desired).expect("a valid design");
    apply_ddl(b, &statements).await.unwrap_or_else(|e| panic!("{e}\n{}", statements.join(";\n")));
    let (read, warnings) = read_table_def(b, s, &desired.name).await.unwrap();
    assert!(warnings.is_empty(), "{warnings:?}");
    assert_eq!(ddl_statements(s, Some(&read), &read).unwrap(), Vec::<String>::new(), "reading it back changes nothing");
    read
}

#[tokio::test]
async fn the_designer_creates_and_alters_tables() {
    with_schema("design", |cfg, b, s| async move {
        let parent = TableDef {
            name: "Parent".into(),
            columns: vec![ColumnDef { auto_increment: true, nullable: false, ..col("id", "integer") }, ColumnDef { nullable: false, ..col("code", "text") }],
            indexes: vec![index("PRIMARY", IndexKind::Primary, &["id"]), index("parent_code", IndexKind::Unique, &["code"])],
            ..Default::default()
        };
        design(&b, &s, None, &parent).await;
        let mut item = TableDef {
            name: "item".into(),
            comment: "it's here".into(),
            columns: vec![
                ColumnDef { auto_increment: true, nullable: false, ..col("id", "bigint") },
                ColumnDef { params: Some("20".into()), default: ColumnDefault::Literal("O'Neil".into()), comment: "who".into(), ..col("name", "character varying") },
                ColumnDef { params: Some("10,2".into()), default: ColumnDefault::Expression("0".into()), nullable: false, ..col("price", "numeric") },
                ColumnDef { generated: Some(Generated { expression: "price * 2".into(), stored: true }), ..col("twice", "numeric") },
                ColumnDef { params: Some("3".into()), default: ColumnDefault::Expression("now()".into()), ..col("at", "timestamp with time zone") },
                col("parent", "integer"),
                col("tags", "text[]"),
            ],
            indexes: vec![index("PRIMARY", IndexKind::Primary, &["id"]), index("item_name", IndexKind::Index, &["name", "price"])],
            foreign_keys: vec![ForeignKeyDef { name: "item_parent".into(), original_name: None, columns: vec!["parent".into()], ref_schema: None, ref_table: "Parent".into(), ref_columns: vec!["id".into()], on_delete: RefAction::Cascade, on_update: RefAction::NoAction }],
            ..Default::default()
        };
        item.indexes[1].columns[1].desc = true;
        let read = design(&b, &s, None, &item).await;
        let got = |n: &str| read.columns.iter().find(|c| c.name == n).unwrap().clone();
        assert!(got("id").auto_increment && !got("id").nullable);
        assert_eq!((got("name").default.clone(), got("name").params.clone(), got("at").params.clone()), (ColumnDefault::Literal("O'Neil".into()), Some("20".into()), Some("3".into())));
        assert!(got("twice").generated.is_some());
        assert_eq!((read.comment.as_str(), read.foreign_keys[0].on_delete, read.indexes.len()), ("it's here", RefAction::Cascade, 2));
        assert!(read.indexes[1].columns[1].desc);
        b.run(Some(&s), "INSERT INTO \"Parent\" (code) VALUES ('a'); INSERT INTO item (parent, price) VALUES (1, 5), (1, 7)").await.unwrap();

        // rename, exchange two names, retype with data, change defaults and nullability, add and drop things, rename the table
        let mut new = read.clone();
        new.name = "items".into();
        new.comment = String::new();
        let at = |d: &TableDef, n: &str| d.columns.iter().position(|c| c.name == n).unwrap();
        let (i_name, i_price, i_tags, i_at) = (at(&new, "name"), at(&new, "price"), at(&new, "tags"), at(&new, "at"));
        new.columns[i_name].name = "tags".into();
        new.columns[i_tags].name = "name".into();
        new.columns[i_price].name = "cost".into();
        new.columns[i_price].params = Some("12,3".into());
        new.columns[i_price].default = ColumnDefault::Literal("1".into());
        new.columns[i_price].nullable = true;
        new.columns[i_at].default = ColumnDefault::None;
        new.columns[i_at].comment = "when".into();
        let twice = at(&new, "twice");
        new.columns.remove(twice);
        new.columns.push(ColumnDef { default: ColumnDefault::Literal("n".into()), nullable: false, comment: "added".into(), ..col("note", "text") });
        for i in &mut new.indexes {
            for c in &mut i.columns {
                c.name = match c.name.as_str() { "name" => "tags".into(), "price" => "cost".into(), other => other.into() };
            }
        }
        new.indexes[1].name = "item_by_name".into();
        new.indexes.push(index("item_note", IndexKind::Unique, &["id", "note"]));
        new.foreign_keys[0].on_delete = RefAction::SetNull;
        let statements = ddl_statements(&s, Some(&read), &new).unwrap();
        assert!(statements.iter().any(|x| x.contains("RENAME COLUMN \"__renaming_0\"")), "{statements:#?}");
        assert!(statements.iter().any(|x| x.starts_with("ALTER INDEX")), "only renamed, not rebuilt: {statements:#?}");
        let after = design(&b, &s, Some(&read), &new).await;
        let r = b.run(Some(&s), "SELECT id, tags, cost, note FROM items ORDER BY id").await.unwrap();
        assert_eq!(r[0].sets[0].rows[0], vec![Some("1".to_string()), Some("O'Neil".into()), Some("5.000".into()), Some("n".into())], "the values moved with their columns");

        // numbering switched off and on again continues after the highest number
        let mut off = after.clone();
        off.columns[0].auto_increment = false;
        let off_read = design(&b, &s, Some(&after), &off).await;
        let mut on = off_read.clone();
        on.columns[0].auto_increment = true;
        design(&b, &s, Some(&off_read), &on).await;
        let r = b.run(Some(&s), "INSERT INTO items (parent) VALUES (1); SELECT max(id) FROM items").await.unwrap();
        assert_eq!(r[1].sets[0].rows[0][0].as_deref(), Some("3"), "{r:?}");

        // a failing step leaves the table as it was
        let (before, _) = read_table_def(&b, &s, "items").await.unwrap();
        let mut bad = before.clone();
        bad.columns.push(col("extra", "text"));
        bad.columns[at(&before, "tags")].data_type = "integer".into();
        bad.columns[at(&before, "tags")].params = None;
        let e = apply_ddl(&b, &ddl_statements(&s, Some(&before), &bad).unwrap()).await.unwrap_err();
        assert!(e.contains("Nothing was changed"), "{e}");
        assert_eq!(read_table_def(&b, &s, "items").await.unwrap().0, before);
        let ro = PgBackend::new(ConnConfig { read_only: true, ..cfg });
        assert!(apply_ddl(&ro, &["DROP TABLE x".into()]).await.is_err());
        assert!(ddl_statements(&s, None, &TableDef { name: "t".into(), columns: vec![ColumnDef { auto_increment: true, ..col("a", "text") }], ..Default::default() }).is_err());

        // a serial column reads as self numbering; what cannot be shown is reported and kept
        b.run(Some(&s), "CREATE TABLE old (id serial PRIMARY KEY, a text CHECK (a <> ''), b int); CREATE INDEX lower_a ON old (lower(a))").await.unwrap();
        let (old, warnings) = read_table_def(&b, &s, "old").await.unwrap();
        assert!(old.columns[0].auto_increment && warnings.len() == 1 && warnings[0].contains("lower_a"), "{warnings:?}");
        let mut plain = old.clone();
        plain.columns[0].auto_increment = false;
        apply_ddl(&b, &ddl_statements(&s, Some(&old), &plain).unwrap()).await.unwrap();
        assert!(!read_table_def(&b, &s, "old").await.unwrap().0.columns[0].auto_increment);
        assert!(b.indexes(&s, "old").await.unwrap().iter().any(|i| i.name == "lower_a"));
    })
    .await;
}

#[tokio::test]
async fn functions_triggers_views_and_plans() {
    with_schema("objects", |cfg, b, s| async move {
        let setup = format!(
            "SET search_path TO {s};
             CREATE TABLE \"Log ON t\" (n int);
             CREATE TABLE t (n int);
             CREATE FUNCTION area(w numeric, h numeric) RETURNS numeric LANGUAGE sql AS 'SELECT w * h';
             CREATE FUNCTION area(r numeric) RETURNS numeric LANGUAGE sql AS 'SELECT 3 * r * r';
             CREATE PROCEDURE put(v int) LANGUAGE sql AS $$ INSERT INTO t VALUES (v) $$;
             CREATE FUNCTION logit() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
             CREATE TRIGGER \"Audit\" BEFORE INSERT ON \"Log ON t\" FOR EACH ROW EXECUTE FUNCTION logit();
             CREATE VIEW v AS SELECT n FROM t;
             CREATE MATERIALIZED VIEW mv AS SELECT n FROM t;
             INSERT INTO t SELECT g FROM generate_series(1, 3000) g; ANALYZE t"
        );
        let r = b.run(None, &setup).await.unwrap();
        assert!(r.iter().all(|r| r.error.is_none()), "{r:?}");
        let index = b.index(false).await.unwrap();
        let of = |kind: Kind| index.iter().filter(|n| n.database == s && n.kind == kind).map(|n| n.name.clone()).collect::<Vec<_>>();
        assert_eq!(of(Kind::Function), ["area(r numeric)", "area(w numeric, h numeric)", "logit()"]);
        assert!(of(Kind::Procedure).len() == 1 && of(Kind::Procedure)[0].starts_with("put(") && of(Kind::Procedure)[0].contains("v integer"), "{:?}", of(Kind::Procedure));
        assert_eq!(of(Kind::Trigger), ["Audit ON Log ON t"]);

        // every script runs again as it is
        for (kind, name) in [(Kind::Function, "area(r numeric)".to_string()), (Kind::Procedure, of(Kind::Procedure)[0].clone()), (Kind::Trigger, "Audit ON Log ON t".into()), (Kind::View, "v".into()), (Kind::View, "mv".into())] {
            let script = object_script(&b, kind, &s, &name).await.unwrap();
            // as the app runs it: with the object's schema first in the search path
            let r = b.run(Some(&s), &script).await.unwrap();
            assert!(r.iter().all(|r| r.error.is_none()), "{name}: {script}\n{r:?}");
        }
        assert!(object_script(&b, Kind::Function, &s, "nope()").await.is_err());
        assert!(drop_object_sql(&b, Kind::Function, &s, "area(r numeric); DROP TABLE t").await.is_err(), "only a name the server knows is used");
        for (kind, name) in [(Kind::Trigger, "Audit ON Log ON t".to_string()), (Kind::Function, "area(r numeric)".into()), (Kind::Procedure, of(Kind::Procedure)[0].clone()), (Kind::View, "v".into()), (Kind::View, "mv".into())] {
            let sql = drop_object_sql(&b, kind, &s, &name).await.unwrap();
            assert!(b.run(None, &sql).await.unwrap()[0].error.is_none(), "{sql}");
        }
        let left = b.index(false).await.unwrap();
        assert_eq!(left.iter().filter(|n| n.database == s && matches!(n.kind, Kind::Function)).count(), 2);

        let plan = explain(&b, Some(&s), "SELECT * FROM t WHERE n = 5", false).await.unwrap();
        assert!(plan.json.as_ref().unwrap().contains("\"Seq Scan\"") && plan.plan.rows[0][1].as_deref() == Some("t"));
        assert!(plan.hints.iter().any(|h| h.message.contains("Sequential scan")), "{:?}", plan.hints);
        assert!(plan.plan.rows[0][4].is_none(), "no measurements without Analyze");
        let measured = explain(&b, Some(&s), "SELECT count(*) FROM t", true).await.unwrap();
        assert!(measured.plan.rows[0][4].is_some() && measured.plan.rows[0][6].is_some());
        // explaining a change shows its plan and changes nothing; measuring one is refused
        assert!(explain(&b, Some(&s), "DELETE FROM t", false).await.is_ok());
        assert!(explain(&b, Some(&s), "DELETE FROM t", true).await.is_err());
        assert!(explain(&b, Some(&s), "WITH d AS (DELETE FROM t RETURNING *) SELECT * FROM d", true).await.is_err());
        assert!(explain(&b, Some(&s), "SELECT 1; DELETE FROM t", false).await.is_err());
        assert!(explain(&PgBackend::new(ConnConfig { read_only: true, ..cfg }), Some(&s), "SELECT 1", true).await.is_ok());
        let r = b.run(Some(&s), "SELECT count(*) FROM t").await.unwrap();
        assert_eq!(r[0].sets[0].rows[0][0].as_deref(), Some("3000"));
    })
    .await;
}

#[tokio::test]
async fn sequences_types_extensions_and_refreshing_a_view() {
    with_schema("kinds", |_cfg, b, s| async move {
        let setup = format!(
            "SET search_path TO {s};
             CREATE TABLE t (id serial PRIMARY KEY, auto int GENERATED ALWAYS AS IDENTITY, n int);
             CREATE SEQUENCE \"Odd seq\" AS integer INCREMENT BY -5 MINVALUE -100 MAXVALUE 50 START WITH 50 CACHE 3 CYCLE;
             SELECT nextval('\"Odd seq\"');
             CREATE TYPE mood AS ENUM ('it''s ok', 'sad', 'b\\s');
             ALTER TYPE mood ADD VALUE 'fine' BEFORE 'sad';
             CREATE DOMAIN \"Short\" AS varchar(5) COLLATE \"C\" DEFAULT 'a' NOT NULL CONSTRAINT filled CHECK (VALUE <> '') CHECK (VALUE <> 'x');
             CREATE TYPE pair AS (\"First one\" numeric(8,2), note text COLLATE \"C\");
             CREATE TYPE span AS RANGE (SUBTYPE = float8, SUBTYPE_DIFF = float8mi);
             INSERT INTO t (n) VALUES (1), (2);
             CREATE MATERIALIZED VIEW mv AS SELECT id, n FROM t WITH NO DATA;
             CREATE VIEW v AS SELECT 1 AS a"
        );
        let r = b.run(None, &setup).await.unwrap();
        assert!(r.iter().all(|r| r.error.is_none()), "{r:?}");
        let index = b.index(false).await.unwrap();
        let of = |kind: Kind| index.iter().filter(|n| n.database == s && n.kind == kind).map(|n| (n.name.clone(), n.parent.clone())).collect::<Vec<_>>();
        let mut sequences = of(Kind::Sequence);
        sequences.sort();
        assert_eq!(sequences, [("Odd seq".to_string(), None), ("t_id_seq".to_string(), Some("t".to_string()))], "the identity column's own sequence is not listed");
        let mut types: Vec<String> = of(Kind::Type).into_iter().map(|t| t.0).collect();
        types.sort();
        assert_eq!(types, ["Short", "mood", "pair", "span"], "no row types, array types or multiranges");
        assert!(index.iter().all(|n| n.kind != Kind::Extension || n.name != "plpgsql"), "what lives in pg_catalog is hidden");
        assert!(b.index(true).await.unwrap().iter().any(|n| n.kind == Kind::Extension && n.name == "plpgsql"));

        // dropped and made again from its script, each comes back the same
        for (kind, name) in [(Kind::Sequence, "Odd seq"), (Kind::Type, "mood"), (Kind::Type, "Short"), (Kind::Type, "pair"), (Kind::Type, "span")] {
            let script = object_script(&b, kind, &s, name).await.unwrap();
            let drop = drop_object_sql(&b, kind, &s, name).await.unwrap();
            assert_eq!(drop.starts_with("DROP DOMAIN"), name == "Short", "{drop}");
            for sql in [&drop, &script] {
                let r = b.run(Some(&s), sql).await.unwrap();
                assert!(r.iter().all(|r| r.error.is_none()), "{sql}\n{r:?}");
            }
            let again = object_script(&b, kind, &s, name).await.unwrap();
            let sql_of = |t: &str| t.lines().filter(|l| !l.starts_with("--")).collect::<Vec<_>>().join("\n");
            assert_eq!(sql_of(&again), sql_of(&script));
            if name == "Odd seq" {
                assert!(script.contains("-- Last number given out: ") && script.contains("AS integer INCREMENT BY -5 MINVALUE -100 MAXVALUE 50 START WITH 50 CACHE 3 CYCLE"), "{script}");
            }
            if name == "mood" {
                assert!(script.find("'fine'") < script.find("'sad'") && script.contains("'it''s ok'"), "{script}");
            }
            if name == "Short" {
                assert!(script.contains("COLLATE") && script.contains("NOT NULL") && script.matches("CHECK").count() >= 2, "{script}");
            }
        }
        let serial = object_script(&b, Kind::Sequence, &s, "t_id_seq").await.unwrap();
        assert!(serial.contains(&format!("OWNED BY {s}.t.id;")), "{serial}");
        let ext = object_script(&b, Kind::Extension, "pg_catalog", "plpgsql").await.unwrap();
        assert!(ext.contains("CREATE EXTENSION IF NOT EXISTS \"plpgsql\" WITH SCHEMA \"pg_catalog\" VERSION '"), "{ext}");
        assert_eq!(drop_object_sql(&b, Kind::Extension, "pg_catalog", "plpgsql").await.unwrap(), "DROP EXTENSION \"plpgsql\"");
        assert!(object_script(&b, Kind::Type, &s, "t").await.is_err(), "a table's row type is not a type of its own");
        // a sequence that a column uses is refused by the server, not dropped with the column's default
        let sql = drop_object_sql(&b, Kind::Sequence, &s, "t_id_seq").await.unwrap();
        assert!(b.run(None, &sql).await.unwrap()[0].error.is_some());

        // an empty view is filled with the plain statement; with a unique index the next refresh keeps it readable
        let refresh = refresh_view_sql(&b, &s, "mv").await.unwrap();
        assert!(!refresh.contains("CONCURRENTLY"));
        let r = b.run(None, &format!("{refresh}; CREATE UNIQUE INDEX ON {s}.mv (id); INSERT INTO {s}.t (n) VALUES (3)")).await.unwrap();
        assert!(r.iter().all(|r| r.error.is_none()), "{r:?}");
        let refresh = refresh_view_sql(&b, &s, "mv").await.unwrap();
        assert!(refresh.contains("CONCURRENTLY"), "{refresh}");
        let r = b.run(None, &format!("BEGIN; {refresh}; COMMIT; SELECT count(*) FROM {s}.mv")).await.unwrap();
        assert!(r.iter().all(|r| r.error.is_none()), "{r:?}");
        assert_eq!(r[3].sets[0].rows[0][0].as_deref(), Some("3"));
        assert!(refresh_view_sql(&b, &s, "v").await.is_err(), "a plain view has nothing to refresh");
        assert_eq!(materialized_views(&b, &s, &["v".into(), "mv".into()]).await.unwrap(), ["mv"]);
        let drop = myq_postgres::plan::drop_tables(&s, &[("v".into(), true), ("mv".into(), true)], &["mv".into()]).unwrap().join("\n");
        assert!(b.run(None, &drop).await.unwrap().iter().all(|r| r.error.is_none()), "{drop}");
    })
    .await;
}

#[tokio::test]
async fn what_uses_a_table_and_how_many_rows_a_change_touches() {
    with_schema("usages", |cfg, b, s| async move {
        let setup = format!(
            "SET search_path TO {s};
             CREATE TABLE orders (id int PRIMARY KEY, total numeric CHECK (total >= 0), note text, tax numeric GENERATED ALWAYS AS (total / 10) STORED);
             CREATE INDEX orders_note ON orders (lower(note));
             CREATE TABLE items (order_id int CONSTRAINT items_order REFERENCES orders (id), n int);
             CREATE VIEW big AS SELECT id, total FROM orders WHERE total > 100;
             CREATE VIEW bigger AS SELECT id FROM big;
             CREATE MATERIALIZED VIEW notes AS SELECT note FROM orders;
             CREATE FUNCTION sum_it() RETURNS numeric LANGUAGE sql AS 'SELECT sum(total) FROM orders';
             CREATE FUNCTION orders_named() RETURNS int LANGUAGE sql AS 'SELECT 1';
             CREATE FUNCTION old_orders_text() RETURNS text LANGUAGE sql AS $$ SELECT 'reorders_x'::text $$;
             CREATE FUNCTION of_row(o orders) RETURNS int LANGUAGE sql AS 'SELECT 1';
             CREATE FUNCTION stamp() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.note := 'x'; RETURN NEW; END $$;
             CREATE TRIGGER stamp_it BEFORE UPDATE OF total ON orders FOR EACH ROW EXECUTE FUNCTION stamp();
             CREATE POLICY mine ON orders USING (note = current_user);
             CREATE TABLE logs (id int, at int) PARTITION BY RANGE (id);
             CREATE TABLE logs_a PARTITION OF logs FOR VALUES FROM (0) TO (600);
             CREATE TABLE logs_b PARTITION OF logs FOR VALUES FROM (600) TO (2000);
             INSERT INTO orders SELECT g, g, 'n' FROM generate_series(1, 2000) g;
             INSERT INTO logs SELECT g, 1 FROM generate_series(1, 1000) g;
             ANALYZE orders; ANALYZE logs"
        );
        let r = b.run(None, &setup).await.unwrap();
        assert!(r.iter().all(|r| r.error.is_none()), "{r:?}");
        let names = |u: Vec<myq_admin::Usage>| u.into_iter().map(|u| format!("{}: {}", u.kind, u.name)).collect::<Vec<_>>();

        let all = names(find_usages(&b, &s, "orders", None).await.unwrap());
        assert_eq!(all, ["foreign key (points here): items.items_order", "materialized view: notes", "view: big", "trigger: stamp_it", "policy: orders.mine", &format!("function: of_row(o {s}.orders)"), "function: sum_it()"], "a view of a view, a name that only resembles it and a function named after it are not uses");
        let total = find_usages(&b, &s, "orders", Some("total")).await.unwrap();
        assert!(total.iter().any(|u| u.kind == "view" && u.detail.contains("total")), "{total:?}");
        assert_eq!(names(total), ["view: big", "trigger: stamp_it", "check constraint: orders_total_check", "generated column: orders.tax", "function: sum_it()"]);
        let note = find_usages(&b, &s, "orders", Some("note")).await.unwrap();
        assert!(note.iter().any(|u| u.kind == "trigger" && u.detail.starts_with("stamp: ") && u.detail.contains("NEW.note")), "{note:?}");
        assert_eq!(names(note), ["materialized view: notes", "trigger: stamp_it", "index: orders_note", "policy: orders.mine"]);
        assert_eq!(names(find_usages(&b, &s, "items", None).await.unwrap()), ["foreign key (from here): items.items_order"]);
        assert_eq!(names(find_usages(&b, &s, "big", None).await.unwrap()), ["view: bigger"]);
        assert_eq!(names(find_usages(&b, &s, "logs", None).await.unwrap()), ["partition: logs_a", "partition: logs_b"]);
        assert!(find_usages(&b, &s, "orders", Some("nope")).await.is_err() && find_usages(&b, &s, "nope", None).await.is_err());

        // the estimate comes from the plan, and nothing is changed by asking
        let near = |n: Option<u64>, want: u64| n.is_some_and(|n| n.abs_diff(want) <= want / 5 + 1);
        for (sql, want) in [("DELETE FROM orders", 2000), ("UPDATE orders SET note = 'y' WHERE id <= 500", 500), ("DELETE FROM logs", 1000), ("WITH gone AS (DELETE FROM orders WHERE id <= 100 RETURNING *) SELECT count(*) FROM gone", 100), ("DELETE FROM orders WHERE id <= 100 AND id IN (SELECT order_id FROM items)", 1)] {
            let n = estimate_rows(&b, Some(&s), sql).await;
            assert!(near(n, want) || want == 1 && n.is_some_and(|n| n <= 100), "{sql}: {n:?}");
        }
        for sql in ["SELECT * FROM orders", "DELETE FROM nope", "TRUNCATE orders", "EXPLAIN ANALYZE DELETE FROM orders", "DELETE FROM orders; DELETE FROM items", "INSERT INTO items VALUES (1, 1)"] {
            assert_eq!(estimate_rows(&b, Some(&s), sql).await, None, "{sql}");
        }
        assert!(near(estimate_rows(&PgBackend::new(ConnConfig { read_only: true, ..cfg.clone() }), Some(&s), "DELETE FROM orders").await, 2000));
        // a table that is locked does not hold the warning up
        let other = PgBackend::new(cfg);
        let holding = other.clone();
        let lock = format!("BEGIN; LOCK TABLE {s}.orders IN ACCESS EXCLUSIVE MODE; SELECT pg_sleep(2); ROLLBACK");
        let held = tokio::spawn(async move { holding.run(None, &lock).await });
        tokio::time::sleep(Duration::from_millis(500)).await;
        let started = Instant::now();
        assert_eq!(estimate_rows(&b, Some(&s), "DELETE FROM orders").await, None);
        assert!(started.elapsed() < Duration::from_millis(1200), "{:?}", started.elapsed());
        held.await.unwrap().unwrap();
        let r = b.run(None, &format!("SELECT count(*) FROM {s}.orders")).await.unwrap();
        assert_eq!(r[0].sets[0].rows[0][0].as_deref(), Some("2000"));
    })
    .await;
}

#[tokio::test]
async fn the_index_advisor_finds_what_can_go_and_what_is_missing() {
    with_schema("advice", |_cfg, b, s| async move {
        let setup = format!(
            "SET search_path TO {s};
             CREATE TABLE customers (id int PRIMARY KEY, email text CONSTRAINT one_email UNIQUE, a int, b int);
             CREATE INDEX email_again ON customers (email);
             CREATE INDEX email_pattern ON customers (email text_pattern_ops);
             CREATE INDEX email_lower ON customers (lower(email));
             CREATE INDEX email_lower_a ON customers (lower(email), a);
             CREATE INDEX a_only ON customers (a);
             CREATE INDEX a_desc ON customers (a DESC NULLS LAST);
             CREATE INDEX a_b ON customers (a, b);
             CREATE INDEX a_some ON customers (a) WHERE b > 0;
             CREATE TABLE orders (id int PRIMARY KEY, customer int CONSTRAINT to_customer REFERENCES customers, x int, y int);
             CREATE TABLE pairs (x int, y int, PRIMARY KEY (x, y));
             ALTER TABLE orders ADD CONSTRAINT to_pair FOREIGN KEY (x, y) REFERENCES pairs;
             CREATE INDEX pair_turned ON orders (y, x);
             CREATE TABLE parts (id int, v int) PARTITION BY RANGE (id);
             CREATE TABLE parts_a PARTITION OF parts FOR VALUES FROM (0) TO (10);
             CREATE INDEX parts_v ON parts (v);
             CREATE INDEX parts_v_id ON parts (v, id);
             CREATE TABLE dup (n int); INSERT INTO dup VALUES (1), (1)"
        );
        let r = b.run(None, &setup).await.unwrap();
        assert!(r.iter().all(|r| r.error.is_none()), "{r:?}");
        // a build that fails leaves its index behind
        assert!(b.run(None, &format!("CREATE UNIQUE INDEX CONCURRENTLY broken ON {s}.dup (n)")).await.unwrap()[0].error.is_some());
        let advice = index_advice(&b, &s).await.unwrap();
        let mut found: Vec<String> = advice.findings.iter().map(|f| format!("{:?} {}", f.kind, f.index)).collect();
        found.sort();
        assert_eq!(found, ["Duplicate email_again", "Invalid broken", "MissingForeignKeyIndex to_customer", "Redundant a_only", "Redundant email_lower", "Redundant parts_v"], "{:?}", advice.findings);
        assert_eq!(advice.tables, 5);
        assert!(advice.unused.iter().any(|u| u.1 == "a_b") && !advice.unused.iter().any(|u| u.1 == "one_email" || u.1.ends_with("_pkey")), "{:?}", advice.unused);
        let fix: String = advice.findings.iter().map(|f| format!("{};\n", f.sql)).collect();
        let r = b.run(None, &format!("BEGIN; {fix} COMMIT")).await.unwrap();
        assert!(r.iter().all(|r| r.error.is_none()), "{r:?}");
        assert!(index_advice(&b, &s).await.unwrap().findings.is_empty(), "nothing is left to say");
    })
    .await;
}

#[tokio::test]
async fn the_log_is_read_and_replication_is_described() {
    with_schema("logs", |_cfg, b, s| async move {
        let on: bool = b.run(None, "SHOW logging_collector").await.unwrap()[0].sets[0].rows[0][0].as_deref() == Some("on");
        if on {
            let marker = format!("no_such_{s}");
            let _ = b.run(None, &format!("SELECT\n  * FROM \"{marker}\"")).await.unwrap();
            let r = b.run(None, &format!("SET log_min_duration_statement = 0; SELECT '{marker} slow',\n  pg_sleep(0.05); RESET log_min_duration_statement")).await.unwrap();
            assert!(r.iter().all(|r| r.error.is_none()), "{r:?}");
            tokio::time::sleep(Duration::from_millis(400)).await;
            let lines = error_log(&b, 50, &["Error".into()], &marker).await.unwrap();
            assert_eq!(lines.len(), 1, "{lines:?}");
            assert!(lines[0].level == "ERROR" && lines[0].time.starts_with("20") && lines[0].text.contains("does not exist") && lines[0].text.contains("STATEMENT: SELECT\n  * FROM"), "{lines:?}");
            let slow = slow_log(&b, 50, &format!("{marker} slow")).await.unwrap();
            assert!(slow.iter().any(|q| q.sql_text.contains("pg_sleep") && q.query_time.starts_with("0.0")), "{slow:?}");
        } else {
            let e = error_log(&b, 10, &[], "").await.unwrap_err().0;
            assert!(e.contains("logging_collector"), "{e}");
        }
        let r = b.run(None, &format!("CREATE TABLE {s}.t (id int); CREATE PUBLICATION {s}_pub FOR TABLE {s}.t")).await.unwrap();
        assert!(r.iter().all(|r| r.error.is_none()), "{r:?}");
        let parts = replication(&b).await.unwrap();
        b.run(None, &format!("DROP PUBLICATION {s}_pub")).await.unwrap();
        assert!(parts.iter().all(|p| !p.note.starts_with("Not available")), "{parts:?}");
        assert_eq!(parts[0].grid.rows[0][0].as_deref(), Some("primary"));
        let published = parts.iter().find(|p| p.title.starts_with("Publications")).unwrap();
        assert!(published.grid.rows.iter().any(|r| r[0].as_deref() == Some(&format!("{s}_pub")) && r[2].as_deref() == Some("1") && r[3].as_deref() == Some("insert, update, delete, truncate")), "{published:?}");
    })
    .await;
}

/// Needs pg_dump, pg_restore and psql at least as new as the server (MYLODB_PG_BIN names their folder if they are elsewhere).
#[tokio::test]
async fn a_backup_restores_into_an_empty_database() {
    with_schema("dump", |cfg, b, s| async move {
        let setup = format!(
            "CREATE TABLE {s}.\"Odd table\" (id serial PRIMARY KEY, note text, raw bytea);
             INSERT INTO {s}.\"Odd table\" (note, raw) VALUES ('é \\ ''x''', '\\x00ff'), (NULL, NULL);
             CREATE VIEW {s}.v AS SELECT id FROM {s}.\"Odd table\";
             CREATE FUNCTION {s}.two() RETURNS int LANGUAGE sql AS 'SELECT 2'"
        );
        assert!(b.run(None, &setup).await.unwrap().iter().all(|r| r.error.is_none()));
        let copy = format!("mylodb_itest_restore_{}", std::process::id());
        let dir = std::env::temp_dir().join(format!("mylodb_pgdump_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let cancel = AtomicBool::new(false);
        for (format, file) in [(DumpFormat::Sql, "d.sql"), (DumpFormat::Custom, "d.dump")] {
            let target = dir.join(file);
            let mut lines = 0;
            let made = dump(&b, &DumpOptions { schemas: vec![s.clone()], format, no_owner: true, ..Default::default() }, &target, &cancel, &mut |_| lines += 1).await;
            let made = match made {
                Err(e) if e.contains("not found on this computer") || e.contains("older than the server") => return eprintln!("SKIP: {e}"),
                other => other.unwrap(),
            };
            assert!(made.bytes > 0 && lines > 0 && !target.with_extension("partial").exists());
            assert_eq!(is_archive(&target).unwrap(), format == DumpFormat::Custom);
            assert!(dump(&b, &DumpOptions::default(), &target, &cancel, &mut |_| {}).await.is_err(), "never over an existing file");

            // a database of its own, dropped again below
            assert!(b.run(None, &format!("CREATE DATABASE {copy}")).await.unwrap()[0].error.is_none());
            let into = PgBackend::new(ConnConfig { database: Some(copy.clone()), ..cfg.clone() });
            let restored = restore(&into, &target, &RestoreOptions { single_transaction: true, no_owner: true, ..Default::default() }, &cancel, &mut |_| {}).await;
            let r = into.run(None, &format!("SELECT note, raw, {s}.two() FROM {s}.v JOIN {s}.\"Odd table\" USING (id) ORDER BY id")).await.unwrap();
            // restoring on top fails and says why; as one transaction nothing is half done
            let again = restore(&into, &target, &RestoreOptions { single_transaction: true, ..Default::default() }, &cancel, &mut |_| {}).await;
            let ro = PgBackend::new(ConnConfig { database: Some(copy.clone()), read_only: true, ..cfg.clone() });
            let refused = restore(&ro, &target, &RestoreOptions::default(), &cancel, &mut |_| {}).await;
            drop((into, ro));
            let dropped = b.run(None, &format!("DROP DATABASE {copy} WITH (FORCE)")).await.unwrap();
            assert!(dropped[0].error.is_none(), "{dropped:?}");
            restored.unwrap();
            assert_eq!(r[0].sets[0].rows[0], vec![Some("é \\ 'x'".to_string()), Some("00FF".into()), Some("2".into())], "{r:?}");
            let e = again.unwrap_err();
            assert!(e.contains("already exists"), "{e}");
            assert!(refused.unwrap_err().contains("read-only"));
        }
        let stopped = AtomicBool::new(true);
        let target = dir.join("c.sql");
        assert_eq!(dump(&b, &DumpOptions::default(), &target, &stopped, &mut |_| {}).await.unwrap_err(), "cancelled");
        assert!(!target.exists() && !target.with_extension("partial").exists());
        let _ = std::fs::remove_dir_all(&dir);
    })
    .await;
}

#[tokio::test]
async fn a_csv_file_loads_in_one_transaction() {
    with_schema("import", |_cfg, b, s| async move {
        let setup = format!(
            "CREATE TABLE {s}.p (id int PRIMARY KEY, name text, born date, score numeric(6,2), note varchar(5), raw bytea, tags text[]);
             INSERT INTO {s}.p (id, name) VALUES (1, 'old')"
        );
        assert!(b.run(None, &setup).await.unwrap().iter().all(|r| r.error.is_none()));
        let dir = std::env::temp_dir().join(format!("mylodb_pgimport_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = |name: &str, body: &str| {
            let p = dir.join(name);
            std::fs::write(&p, body).unwrap();
            p
        };
        let fmt = myq_transfer::CsvFormat::default();
        let plan = |mode: myq_transfer::ImportMode, stop: bool| myq_transfer::ImportPlan {
            database: s.clone(),
            table: "p".into(),
            mapping: vec![Some("id".into()), Some("name".into()), Some("born".into()), Some("score".into()), Some("note".into()), Some("raw".into()), Some("tags".into())],
            mode,
            batch_rows: 2,
            stop_on_error: stop,
            truncate_first: false,
            empty_as_null: true,
            disable_fk_checks: false,
            delete_first: false,
        };
        let cancel = AtomicBool::new(false);
        let mut ignore = |_p: myq_transfer::Progress| {};
        let good = file("good.csv", "id,name,born,score,note,raw,tags\n2,Ann,2020-01-02,3.50,ok,0xCAFE,\"{a,b}\"\n3,\"Bo, jr\",,,,,\n4,Cy,2021-05-06,1,x,,\n");
        let r = myq_postgres::import_csv(&b, &good, &fmt, &plan(myq_transfer::ImportMode::Insert, true), &mut ignore, &cancel).await.unwrap();
        assert_eq!((r.rows_read, r.affected_rows, r.aborted), (3, 3, false), "{:?}", r.errors);
        let got = b.run(None, &format!("SELECT name, born::text, score::text, encode(raw,'hex'), tags::text FROM {s}.p WHERE id IN (2,3) ORDER BY id")).await.unwrap();
        let rows = &got[0].sets[0].rows;
        assert_eq!(rows[0][0].as_deref(), Some("Ann"));
        assert_eq!(rows[0][3].as_deref(), Some("cafe"));
        assert_eq!(rows[0][4].as_deref(), Some("{a,b}"));
        assert_eq!(rows[1][0].as_deref(), Some("Bo, jr"));
        assert_eq!(rows[1][1], None); // an empty date is NULL

        // a bad row (value too long) stops the import and undoes the whole file
        let bad = file("bad.csv", "id,name,born,score,note,raw,tags\n10,A,,,ok,,\n11,B,,,toolongvalue,,\n12,C,,,ok,,\n");
        let r = myq_postgres::import_csv(&b, &bad, &fmt, &plan(myq_transfer::ImportMode::Insert, true), &mut ignore, &cancel).await.unwrap();
        assert!(r.aborted && r.rolled_back, "{r:?}");
        assert!(r.errors[0].message.contains("line 3"), "{:?}", r.errors);
        let n = b.run(None, &format!("SELECT count(*) FROM {s}.p")).await.unwrap();
        assert_eq!(n[0].sets[0].rows[0][0].as_deref(), Some("4"));

        // continue on error: the good rows load, the bad one is listed
        let r = myq_postgres::import_csv(&b, &bad, &fmt, &plan(myq_transfer::ImportMode::Insert, false), &mut ignore, &cancel).await.unwrap();
        assert!(!r.aborted && r.affected_rows == 2 && r.errors.len() == 1 && r.errors[0].line == 3, "{r:?}");

        // duplicates: skip, or update the existing row
        let dup = file("dup.csv", "id,name,born,score,note,raw,tags\n1,new,,,,,\n20,fresh,,,,,\n");
        let r = myq_postgres::import_csv(&b, &dup, &fmt, &plan(myq_transfer::ImportMode::Ignore, true), &mut ignore, &cancel).await.unwrap();
        assert_eq!(r.affected_rows, 1);
        let r = myq_postgres::import_csv(&b, &dup, &fmt, &plan(myq_transfer::ImportMode::Update, true), &mut ignore, &cancel).await.unwrap();
        assert_eq!(r.affected_rows, 2);
        let n = b.run(None, &format!("SELECT name FROM {s}.p WHERE id = 1")).await.unwrap();
        assert_eq!(n[0].sets[0].rows[0][0].as_deref(), Some("new"));
        let r = myq_postgres::import_csv(&b, &dup, &fmt, &plan(myq_transfer::ImportMode::Replace, true), &mut ignore, &cancel).await;
        assert!(r.is_err());

        // a new table from inferred columns
        let cols = vec![
            myq_transfer::InferredColumn { name: "a".into(), column_type: "int".into() },
            myq_transfer::InferredColumn { name: "b".into(), column_type: "decimal(8,2)".into() },
            myq_transfer::InferredColumn { name: "c".into(), column_type: "datetime".into() },
        ];
        myq_postgres::create_table_for_import(&b, &s, "fresh", &cols).await.unwrap();
        let t = b.columns(&s, "fresh").await.unwrap();
        assert_eq!(t.iter().map(|c| c.column_type.as_str()).collect::<Vec<_>>(), ["integer", "numeric(8,2)", "timestamp without time zone"]);
        let _ = std::fs::remove_dir_all(&dir);
    })
    .await
}

#[tokio::test]
async fn server_tools_read_the_statistics_views() {
    with_schema("admin", |cfg, b, s| async move {
        let info = server_info(&b).await.unwrap();
        assert!(!info.version.is_empty() && info.max_connections > 0 && info.port as u16 == cfg.port, "{}", info.version);
        assert!(!info.hostname.contains('/'), "an address, not a network: {}", info.hostname);
        let home = server_home(&b).await.unwrap();
        assert!(!home.account.is_empty() && home.schemas >= 1);

        // a second session that sits idle in a transaction can be listed and ended
        let (client, connection) = tokio_postgres::connect(
            &format!("host={} port={} user={} dbname=postgres application_name=itest_victim {}", cfg.host, cfg.port, cfg.user, cfg.password.as_deref().map(|p| format!("password={p}")).unwrap_or_default()),
            tokio_postgres::NoTls,
        )
        .await
        .unwrap();
        tokio::spawn(connection);
        client.batch_execute("BEGIN; SELECT 1").await.unwrap();
        let pid: i32 = client.query_one("SELECT pg_backend_pid()", &[]).await.unwrap().get(0);
        let list = process_list(&b).await.unwrap();
        assert!(list.self_id > 0);
        assert!(list.processes.iter().any(|p| p.id == pid as u64 && p.command == "idle in transaction"), "{:?}", list.processes.iter().map(|p| (p.id, &p.command)).collect::<Vec<_>>());
        assert!(list.processes.iter().all(|p| !p.host.contains('/')));
        assert!(kill(&b, list.self_id, myq_admin::KillKind::Connection).await.is_err());
        kill(&b, pid as u64, myq_admin::KillKind::Connection).await.unwrap();
        assert!(client.simple_query("SELECT 1").await.is_err());

        let all = settings(&b).await.unwrap();
        assert!(all.iter().any(|v| v.name == "work_mem" && v.value.ends_with("B")));
        assert!(set_setting(&b, "no such; setting", "1").await.is_err());
        assert!(set_setting(&b, "no_such_setting", "1").await.unwrap_err().0.contains("no setting"));
        assert!(set_setting(&b, "server_version_num", "1").await.is_err());

        let st = status(&b).await.unwrap();
        let get = |k: &str| st.iter().find(|(n, _)| n == k).map(|(_, v)| v.parse::<i64>().unwrap()).unwrap();
        assert!(get("connections") >= 1 && get("xact_total") == get("xact_commit") + get("xact_rollback") && get("database_size_bytes") > 0);

        b.run(None, &format!("CREATE TABLE {s}.m (a int); INSERT INTO {s}.m VALUES (1)")).await.unwrap();
        let rows = maintain(&b, &s, &["m".into()], myq_admin::Maintenance::Analyze).await.unwrap();
        assert_eq!((rows[0].msg_type.as_str(), rows[0].msg_text.as_str()), ("status", "OK"));
        let rows = maintain(&b, &s, &["m".into()], myq_admin::Maintenance::Optimize).await.unwrap();
        assert_eq!(rows[0].msg_type, "status", "{rows:?}");
        let rows = maintain(&b, &s, &["nope".into()], myq_admin::Maintenance::Analyze).await.unwrap();
        assert_eq!(rows[0].msg_type, "error");
        assert!(maintain(&b, &s, &["m".into()], myq_admin::Maintenance::Check { option: None }).await.is_err());

        // pg_stat_statements is an extension most servers do not load: the answer says what to do
        if let Err(e) = top_statements(&b, "total", 10, "").await {
            assert!(e.0.contains("pg_stat_statements"), "{e:?}");
        }
    })
    .await
}

#[tokio::test]
async fn roles_are_created_granted_and_dropped() {
    with_schema("roles", |_cfg, b, s| async move {
        let name = format!("itest_role_{}", std::process::id());
        let group = format!("{name}_group");
        b.run(None, &format!("CREATE ROLE {group}; CREATE TABLE {s}.t (a int); CREATE TABLE {s}.u (a int)")).await.unwrap();
        let ann = Role { name: name.clone(), login: true, inherit: true, connection_limit: 3, member_of: vec![group.clone()], ..Default::default() };
        let mut st = role_statements(None, &ann, Some("pw'1"), false).unwrap();
        let wanted = vec![
            Grant { kind: "schema".into(), schema: s.clone(), name: String::new(), privileges: vec!["USAGE".into()] },
            Grant { kind: "table".into(), schema: s.clone(), name: "t".into(), privileges: vec!["SELECT".into(), "INSERT".into()] },
        ];
        st.extend(grant_statements(&name, &[], &wanted).unwrap());
        apply_role(&b, &st).await.unwrap();

        let roles = list_roles(&b).await.unwrap();
        let got = roles.iter().find(|r| r.name == name).unwrap();
        assert!(got.login && !got.superuser && got.connection_limit == 3 && got.member_of == vec![group.clone()]);
        let have = grants_of(&b, &name).await.unwrap();
        assert_eq!(have.len(), 2, "{have:?}");
        assert!(have.iter().any(|g| g.kind == "table" && g.name == "t" && g.privileges == ["INSERT", "SELECT"]));

        // change: another attribute, leave the group, trade one table privilege for another
        let mut changed = got.clone();
        changed.createdb = true;
        changed.member_of.clear();
        let mut st = role_statements(Some(got), &changed, None, false).unwrap();
        let mut want2 = wanted.clone();
        want2[1].privileges = vec!["SELECT".into(), "UPDATE".into()];
        st.extend(grant_statements(&name, &have, &want2).unwrap());
        apply_role(&b, &st).await.unwrap();
        let roles = list_roles(&b).await.unwrap();
        let got = roles.iter().find(|r| r.name == name).unwrap();
        assert!(got.createdb && got.member_of.is_empty());
        let have = grants_of(&b, &name).await.unwrap();
        assert!(have.iter().any(|g| g.name == "t" && g.privileges == ["SELECT", "UPDATE"]));

        // one bad statement undoes the lot
        let st = vec![format!("ALTER ROLE {} NOCREATEDB;", name), "GRANT SELECT ON TABLE nowhere.nothing TO nobody_here;".into()];
        assert!(apply_role(&b, &st).await.is_err());
        assert!(list_roles(&b).await.unwrap().iter().find(|r| r.name == name).unwrap().createdb);

        // a role that owns or holds things cannot be dropped silently
        let err = apply_role(&b, &[drop_role_sql(&name)]).await.unwrap_err();
        assert!(err.0.contains("depend"), "{err:?}");
        apply_role(&b, &[format!("REVOKE ALL ON ALL TABLES IN SCHEMA {s} FROM {name};"), format!("REVOKE ALL ON SCHEMA {s} FROM {name};"), drop_role_sql(&name), drop_role_sql(&group)]).await.unwrap();
        assert!(!list_roles(&b).await.unwrap().iter().any(|r| r.name == name));
    })
    .await
}

#[tokio::test]
async fn keyset_paging_follows_the_primary_key() {
    with_schema("keyset", |_cfg, b, s| async move {
        let setup = format!(
            "CREATE TABLE {s}.k (id int PRIMARY KEY, v text);
             INSERT INTO {s}.k SELECT g, 'v' || g FROM generate_series(1, 25) g;
             CREATE TABLE {s}.c (a int, b text, PRIMARY KEY (a, b));
             INSERT INTO {s}.c SELECT g / 3, 'x' || (g % 3), FROM generate_series(0, 8) g"
        )
        .replace(", FROM", " FROM");
        assert!(b.run(None, &setup).await.unwrap().iter().all(|r| r.error.is_none()));
        let m = table_meta(&b, &s, "k").await.unwrap();
        let spec = |cursor| PageSpec { limit: 10, cursor, ..Default::default() };
        let ids = |p: &myq_data::Page| p.rows.iter().map(|r| r[0].clone().unwrap()).collect::<Vec<_>>().join(",");

        let first = fetch_page(&b, &m, &spec(None)).await.unwrap();
        assert!(first.keyset && first.has_more && !first.has_prev);
        assert_eq!((first.first_key.clone(), first.last_key.clone()), (Some(vec!["1".into()]), Some(vec!["10".into()])));
        let second = fetch_page(&b, &m, &spec(Some(myq_data::Cursor::After(first.last_key.unwrap())))).await.unwrap();
        assert_eq!(ids(&second), "11,12,13,14,15,16,17,18,19,20");
        assert!(second.has_more && second.has_prev);
        let third = fetch_page(&b, &m, &spec(Some(myq_data::Cursor::After(second.last_key.clone().unwrap())))).await.unwrap();
        assert_eq!(ids(&third), "21,22,23,24,25");
        assert!(!third.has_more && third.has_prev);
        let back = fetch_page(&b, &m, &spec(Some(myq_data::Cursor::Before(third.first_key.unwrap())))).await.unwrap();
        assert_eq!(ids(&back), "11,12,13,14,15,16,17,18,19,20");
        let end = fetch_page(&b, &m, &spec(Some(myq_data::Cursor::End))).await.unwrap();
        assert_eq!(ids(&end), "16,17,18,19,20,21,22,23,24,25");
        assert!(!end.has_more && end.has_prev);

        // a filter and a cursor together; a user sort turns keyset paging off
        let filtered = PageSpec { limit: 5, filters: vec![filter("id", Op::Gt, &["12"])], cursor: Some(myq_data::Cursor::After(vec!["15".into()])), ..Default::default() };
        assert_eq!(ids(&fetch_page(&b, &m, &filtered).await.unwrap()), "16,17,18,19,20");
        let sorted = PageSpec { limit: 5, sort: vec![Sort { column: "v".into(), desc: false }], ..Default::default() };
        assert!(!fetch_page(&b, &m, &sorted).await.unwrap().keyset);
        assert!(fetch_page(&b, &m, &PageSpec { cursor: Some(myq_data::Cursor::End), ..sorted }).await.is_err());

        // a composite key compares as a row
        let mc = table_meta(&b, &s, "c").await.unwrap();
        let p = fetch_page(&b, &mc, &PageSpec { limit: 4, ..Default::default() }).await.unwrap();
        assert!(p.keyset);
        let next = fetch_page(&b, &mc, &PageSpec { limit: 4, cursor: Some(myq_data::Cursor::After(p.last_key.clone().unwrap())), ..Default::default() }).await.unwrap();
        let seen = p.rows.iter().chain(next.rows.iter()).map(|r| format!("{}{}", r[0].clone().unwrap(), r[1].clone().unwrap())).collect::<Vec<_>>();
        assert_eq!(seen, ["0x0", "0x1", "0x2", "1x0", "1x1", "1x2", "2x0", "2x1"]);
    })
    .await
}

/// Every kind of column a cast could quietly shorten.
#[tokio::test]
async fn an_import_never_shortens_a_value() {
    with_schema("widths", |_cfg, b, s| async move {
        b.run(None, &format!("CREATE TABLE {s}.w (c char(5), v varchar(5), b bit(3), vb bit varying(5), n numeric(6,2), ca char(3)[])")).await.unwrap();
        let path = std::env::temp_dir().join(format!("mylodb_widths_{}.csv", std::process::id()));
        std::fs::write(&path, "c,v,b,vb,n,ca\nabc,abcde,101,10101,1234.56,\"{abc,de}\"\n").unwrap();
        let mut plan = myq_transfer::ImportPlan {
            database: s.clone(), table: "w".into(), mapping: ["c", "v", "b", "vb", "n", "ca"].iter().map(|c| Some(c.to_string())).collect(), mode: myq_transfer::ImportMode::Insert,
            batch_rows: 10, stop_on_error: true, truncate_first: false, empty_as_null: true, disable_fk_checks: false, delete_first: false,
        };
        let (fmt, stop) = (myq_transfer::CsvFormat::default(), AtomicBool::new(false));
        let r = myq_postgres::import_csv(&b, &path, &fmt, &plan, &mut |_| {}, &stop).await.unwrap();
        assert!(!r.aborted, "{r:?}");
        let got = b.run(None, &format!("SELECT c::text, v, b::text, vb::text, n::text, ca[1]::text FROM {s}.w")).await.unwrap();
        let row: Vec<_> = got[0].sets[0].rows[0].iter().map(|c| c.clone().unwrap()).collect();
        assert_eq!(row, ["abc", "abcde", "101", "10101", "1234.56", "abc"]);
        for (column, value) in [("c", "abcdef"), ("v", "abcdef"), ("b", "1011"), ("vb", "101011")] {
            std::fs::write(&path, format!("{column}\n{value}\n")).unwrap();
            plan.mapping = vec![Some(column.into())];
            let r = myq_postgres::import_csv(&b, &path, &fmt, &plan, &mut |_| {}, &stop).await.unwrap();
            assert!(r.aborted, "{column} took {value}");
        }
        let _ = std::fs::remove_file(&path);
    })
    .await
}

#[tokio::test]
async fn copies_keep_generated_and_identity_columns() {
    with_schema("copies", |_cfg, b, s| async move {
        b.run(None, &format!("CREATE TABLE {s}.a (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, x int, twice int GENERATED ALWAYS AS (x * 2) STORED); INSERT INTO {s}.a (x) VALUES (5), (6); CREATE TABLE {s}.e (id int GENERATED BY DEFAULT AS IDENTITY, x int)")).await.unwrap();
        let copies = myq_postgres::copies_of(&b, &s, &[("a".into(), "a2".into()), ("e".into(), "e2".into())]).await.unwrap();
        let sql = myq_postgres::plan::copy_tables(&s, &copies, true).unwrap().join("\n");
        let r = b.run(None, &format!("{sql} INSERT INTO {s}.a2 (x) VALUES (7); INSERT INTO {s}.e2 (x) VALUES (1); SELECT string_agg(id || ':' || twice, ',' ORDER BY id) FROM {s}.a2; SELECT id FROM {s}.e2")).await.unwrap();
        assert!(r.iter().all(|r| r.error.is_none()), "{r:?}");
        assert_eq!(r[r.len() - 2].sets[0].rows[0][0].as_deref(), Some("1:10,2:12,3:14"));
        assert_eq!(r[r.len() - 1].sets[0].rows[0][0].as_deref(), Some("1"));
    })
    .await
}

/// Hosted servers give an account that manages roles but is no superuser.
#[tokio::test]
async fn an_administrator_who_is_no_superuser_can_manage_roles() {
    with_schema("admins", |cfg, b, s| async move {
        let (admin, made) = (format!("itest_admin_{}", std::process::id()), format!("itest_made_{}", std::process::id()));
        b.run(None, &format!("DROP ROLE IF EXISTS {made}; DROP ROLE IF EXISTS {admin}; CREATE ROLE {admin} LOGIN CREATEROLE PASSWORD 'pw'")).await.unwrap();
        let limited = PgBackend::new(ConnConfig { user: admin.clone(), password: Some("pw".into()), ..cfg });
        let role = Role { name: made.clone(), login: true, inherit: true, connection_limit: -1, ..Default::default() };
        let created = apply_role(&limited, &role_statements(None, &role, Some("x"), false).unwrap()).await;
        let changed = Role { connection_limit: 4, ..role.clone() };
        let altered = apply_role(&limited, &role_statements(Some(&role), &changed, None, false).unwrap()).await;
        // GRANT ALL brings MAINTAIN from PostgreSQL 17 on; it must not stop the role from being edited
        b.run(None, &format!("CREATE TABLE {s}.t (a int); GRANT ALL ON {s}.t TO {made}")).await.unwrap();
        let have = grants_of(&b, &made).await.unwrap();
        let revoked = apply_role(&b, &grant_statements(&made, &have, &[]).unwrap()).await;
        let left = grants_of(&b, &made).await.unwrap();
        b.run(None, &format!("DROP OWNED BY {made}; DROP ROLE {made}; DROP ROLE {admin}")).await.unwrap();
        created.unwrap();
        altered.unwrap();
        revoked.unwrap();
        assert!(left.is_empty(), "{left:?}");
    })
    .await
}

/// ALTER SYSTEM changes the whole server, so this runs only where MYLODB_TEST_PG_ALTER_SYSTEM says the server is disposable.
#[tokio::test]
async fn a_setting_can_be_changed_and_reset() {
    if std::env::var("MYLODB_TEST_PG_ALTER_SYSTEM").is_err() {
        return eprintln!("not run: set MYLODB_TEST_PG_ALTER_SYSTEM on a disposable server");
    }
    let Some(cfg) = cfg() else { return };
    let b = PgBackend::new(cfg);
    let set = set_setting(&b, "log_min_duration_statement", "7s").await;
    let listed = set_setting(&b, "search_path", "\"$user\", public").await;
    let restart = set_setting(&b, "max_connections", "101").await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let now = settings(&PgBackend::new(self::cfg().unwrap())).await.unwrap();
    for name in ["log_min_duration_statement", "search_path", "max_connections"] {
        b.run(None, &format!("ALTER SYSTEM RESET {name}")).await.unwrap();
    }
    b.run(None, "SELECT pg_reload_conf()").await.unwrap();
    assert!(set.unwrap().is_empty());
    listed.unwrap();
    assert!(restart.unwrap()[0].contains("restart"));
    let value = |n: &str| now.iter().find(|v| v.name == n).unwrap().value.clone();
    assert_eq!(value("log_min_duration_statement"), "7s");
    assert_eq!(value("search_path"), "\"$user\", public");
    assert!(value("shared_buffers").ends_with("MB"), "{}", value("shared_buffers"));
}

/// Run a script and stop at its first error.
async fn must(b: &PgBackend, sql: &str) -> Vec<Vec<Option<String>>> {
    let r = b.run(None, sql).await.unwrap();
    for x in &r {
        assert!(x.error.is_none(), "{:?} in {}", x.error, x.sql);
    }
    r.last().and_then(|r| r.sets.first()).map(|s| s.rows.clone()).unwrap_or_default()
}

/// The statements as the app runs a plan: in one transaction.
async fn run_plan(b: &PgBackend, statements: &[String]) {
    must(b, &format!("BEGIN; {}; COMMIT", statements.iter().map(|s| s.trim_end_matches(';')).collect::<Vec<_>>().join("; "))).await;
}

#[tokio::test]
async fn data_search_finds_text_in_any_table() {
    with_schema("search", |_cfg, b, s| async move {
        must(&b, &format!(
            "CREATE TYPE {s}.mood AS ENUM ('sad', 'Needle');
             CREATE TABLE {s}.\"Odd name\" (id int, \"a\"\"b\" text, m {s}.mood, j jsonb, raw bytea);
             INSERT INTO {s}.\"Odd name\" VALUES (1, 'a needle 5%', 'Needle', '{{\"k\": \"NEEDLE\"}}', '\\x00'), (2, 'none', 'sad', NULL, NULL), (55, NULL, NULL, NULL, NULL);
             CREATE TABLE {s}.nums (n int); INSERT INTO {s}.nums VALUES (55);
             CREATE TABLE {s}.part (id int, t text) PARTITION BY RANGE (id); CREATE TABLE {s}.part_1 PARTITION OF {s}.part FOR VALUES FROM (0) TO (10); INSERT INTO {s}.part VALUES (1, 'needle')"
        )).await;
        let find = |needle: &str, exact: bool, all: bool| {
            let (b, s, req) = (b.clone(), s.clone(), myq_data::SearchRequest { needle: needle.into(), exact, all_columns: all, tables: None });
            async move { myq_postgres::search_schema(&b, &s, &req, &CancelToken::new(), &mut |_, _| {}).await.unwrap() }
        };
        let r = find("needle", false, false).await;
        let hit = |t: &str| r.hits.iter().find(|h| h.table == t).unwrap();
        assert_eq!((hit("Odd name").rows, hit("Odd name").columns.clone()), (1, vec![("a\"b".into(), 1), ("m".into(), 1), ("j".into(), 1)]));
        assert_eq!(hit("part").rows, 1);
        assert_eq!((r.hits.len(), r.tables_total, r.skipped.len()), (2, 3, 1), "a partition is not a table of its own: {r:?}");
        assert_eq!(find("5%", false, false).await.hits.len(), 1, "% is taken literally");
        assert!(find("needle", true, false).await.hits.iter().all(|h| h.table == "part"), "whole values, with their case");
        assert_eq!(find("55", true, true).await.hits.len(), 2, "numbers too when asked");
        let token = CancelToken::new();
        token.cancel().await.unwrap();
        let req = myq_data::SearchRequest { needle: "x".into(), exact: false, all_columns: false, tables: None };
        assert!(myq_postgres::search_schema(&b, &s, &req, &token, &mut |_, _| {}).await.unwrap().cancelled);
    })
    .await
}

#[tokio::test]
async fn the_diagram_has_every_table_and_key() {
    with_schema("er", |_cfg, b, s| async move {
        must(&b, &format!(
            "CREATE TABLE {s}.p (a int, b varchar(5), PRIMARY KEY (a, b));
             CREATE TABLE {s}.c (id int PRIMARY KEY, pb varchar(5), pa int, CONSTRAINT \"to p\" FOREIGN KEY (pa, pb) REFERENCES {s}.p (a, b) ON DELETE CASCADE)"
        )).await;
        let m = myq_postgres::er_model(&b, &s).await.unwrap();
        assert_eq!(m.tables.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(), ["c", "p"]);
        assert!(m.tables[1].columns.iter().all(|c| c.primary && !c.nullable) && m.tables[1].columns[1].column_type == "character varying(5)");
        let r = &m.relations[0];
        assert_eq!((r.name.as_str(), r.columns.clone(), r.ref_columns.clone()), ("to p", vec!["pa".to_string(), "pb".into()], vec!["a".to_string(), "b".into()]));
        assert_eq!((r.ref_schema.as_str(), r.on_delete.as_str(), r.on_update.as_str()), (s.as_str(), "CASCADE", "NO ACTION"));
    })
    .await
}

#[tokio::test]
async fn mistakes_are_found_without_running_anything() {
    with_schema("check", |_cfg, b, s| async move {
        must(&b, &format!("CREATE TABLE {s}.t (id int, name text)")).await;
        let check = |sql: &str| {
            let (b, s, sql) = (b.clone(), s.clone(), sql.to_string());
            async move {
                let found = myq_postgres::diagnose(&b, Some(&s), &sql).await.unwrap();
                let units: Vec<u16> = sql.encode_utf16().collect();
                found.iter().map(|d| (String::from_utf16(&units[d.from..d.to]).unwrap(), d.message.clone())).collect::<Vec<_>>()
            }
        };
        assert!(check("SELECT name::text || $$x;y$$ FROM t WHERE id = 1; INSERT INTO t VALUES (1, 'a') ON CONFLICT DO NOTHING; VACUUM t").await.is_empty());
        let found = check("SELECT '😀 é'; SELECT nme FROM t; SELECT * FROM missing; SELEC 1; SELECT nope(1)").await;
        assert_eq!(found.iter().map(|f| f.0.as_str()).collect::<Vec<_>>(), ["nme", "missing", "SELEC", "nope"], "{found:?}");
        assert!(check("SELECT * FROM").await.is_empty(), "still being typed");
        assert!(check("CREATE TABLE fresh (a int); SELECT a FROM fresh").await.is_empty(), "made by the script itself");
        assert_eq!(check("CREATE TABLE fresh (a int); SELEC a").await.len(), 1, "syntax is still checked");
        check("DELETE FROM t; DROP TABLE t; INSERT INTO t VALUES (9)").await;
        assert_eq!(must(&b, &format!("SELECT count(*) FROM {s}.t")).await[0][0].as_deref(), Some("0"), "nothing ran");
    })
    .await
}

#[tokio::test]
async fn a_profile_adds_up() {
    with_schema("profile", |_cfg, b, s| async move {
        must(&b, &format!("CREATE TABLE {s}.t AS SELECT g AS id, repeat('x', 50) AS pad FROM generate_series(1, 20000) g")).await;
        let r = myq_postgres::profile(&b, Some(&s), "WITH w AS MATERIALIZED (SELECT id FROM t WHERE id % 2 = 0) SELECT a.id FROM w a JOIN w b USING (id) ORDER BY 1 DESC").await.unwrap();
        assert_eq!(r.rows_returned, 10_000);
        let total: f64 = r.stages.iter().map(|x| x.ms).sum();
        assert!(r.stages[0].name == "Planning" && total <= r.elapsed_ms as f64 * 1.1 + 2.0, "{total} ms of {} in {:?}", r.elapsed_ms, r.stages);
        assert!(r.counters.iter().any(|c| c.name == "Rows read by sequential scans" && c.value == 20_000), "{:?}", r.counters);
        for refused in ["DELETE FROM t", "WITH d AS (DELETE FROM t RETURNING 1) SELECT * FROM d", "SELECT 1; SELECT 2"] {
            assert!(myq_postgres::profile(&b, Some(&s), refused).await.is_err(), "{refused}");
        }
    })
    .await
}

#[tokio::test]
async fn a_schema_is_made_like_another() {
    with_schema("cmp", |_cfg, b, s| async move {
        let t = format!("{s}_target");
        must(&b, &format!(
            "DROP SCHEMA IF EXISTS {t} CASCADE; CREATE SCHEMA {t}; CREATE TYPE {s}.mood AS ENUM ('ok'); CREATE TYPE {t}.mood AS ENUM ('ok');
             CREATE TABLE {s}.same (id serial PRIMARY KEY, m {s}.mood DEFAULT 'ok'); CREATE TABLE {t}.same (id serial PRIMARY KEY, m {t}.mood DEFAULT 'ok');
             CREATE TABLE {s}.z_parent (id int PRIMARY KEY, label varchar(20) NOT NULL DEFAULT 'x', CHECK (id > 0)); CREATE INDEX lbl ON {s}.z_parent (label);
             CREATE TABLE {s}.a_child (id int GENERATED ALWAYS AS IDENTITY PRIMARY KEY, m {s}.mood NOT NULL DEFAULT 'ok', parent int REFERENCES {s}.z_parent ON DELETE CASCADE)"
        )).await;
        must(&b, &format!("CREATE TABLE {t}.z_parent (id int PRIMARY KEY, label varchar(5), old int); INSERT INTO {t}.z_parent VALUES (1, 'keep', 2);
             CREATE TABLE {t}.gone_a (id int PRIMARY KEY); CREATE TABLE {t}.gone_b (id int REFERENCES {t}.gone_a)")).await;
        let (d, warnings) = myq_postgres::compare_schemas(&b, &s, &b, &t).await.unwrap();
        assert_eq!(d.identical, 1, "{:#?}", d.changes);
        assert_eq!(d.changes.iter().map(|c| c.table.as_str()).collect::<Vec<_>>(), ["a_child", "z_parent", "gone_b", "gone_a", "z_parent.z_parent_id_check"]);
        assert!(warnings.is_empty(), "{warnings:?}");
        run_plan(&b, &d.script(&d.changes.iter().map(|c| c.table.clone()).collect::<Vec<_>>())).await;
        let (again, _) = myq_postgres::compare_schemas(&b, &s, &b, &t).await.unwrap();
        assert!(again.changes.is_empty(), "{:#?}", again.changes);
        assert_eq!(must(&b, &format!("SELECT label FROM {t}.z_parent")).await[0][0].as_deref(), Some("keep"));
        // the new table uses the target's own type and parent
        must(&b, &format!("INSERT INTO {t}.a_child (m, parent) VALUES ('ok'::{t}.mood, 1); DROP TABLE {t}.a_child, {t}.same; DROP TYPE {t}.mood")).await;
        let (d, _) = myq_postgres::compare_schemas(&b, &s, &b, &t).await.unwrap();
        assert_eq!(d.script(&["mood".into()]).len(), 2, "{:#?}", d.changes);
        run_plan(&b, &d.script(&d.changes.iter().map(|c| c.table.clone()).collect::<Vec<_>>())).await;
        must(&b, &format!("DROP SCHEMA {t} CASCADE")).await;
    })
    .await
}

#[tokio::test]
async fn views_functions_types_checks_and_triggers_are_compared() {
    with_schema("cmpo", |_cfg, b, s| async move {
        let t = format!("{s}_target");
        must(&b, &format!("DROP SCHEMA IF EXISTS {t} CASCADE; CREATE SCHEMA {t}")).await;
        must(&b, &format!(
            "SET search_path TO {s};
             CREATE TYPE mood AS ENUM ('a{{}}', 'ok', 'z'); CREATE DOMAIN pos AS int CHECK (VALUE > 0); CREATE TYPE pair AS (m mood, n pos);
             CREATE FUNCTION twice(n int) RETURNS int LANGUAGE sql IMMUTABLE AS $$ SELECT n * 2 $$;
             CREATE TABLE item (id int PRIMARY KEY, m mood, p pos, price int, dbl int GENERATED ALWAYS AS (twice(price)) STORED, CONSTRAINT dear CHECK (price > 5));
             CREATE TABLE fresh (id int PRIMARY KEY, item int REFERENCES item, CONSTRAINT fresh_ok CHECK (twice(id) > 0));
             CREATE FUNCTION one(i item) RETURNS int LANGUAGE sql AS $$ SELECT i.id $$;
             CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.price := NEW.price + 0; RETURN NEW; END $$;
             CREATE PROCEDURE fill(a int, b text DEFAULT 'x{{}}') LANGUAGE sql AS $$ INSERT INTO item (id, price) VALUES (a, 10) $$;
             CREATE FUNCTION answer() RETURNS bigint LANGUAGE sql AS $$ SELECT 42::bigint $$;
             CREATE VIEW z_base AS SELECT id, price, m FROM item; CREATE VIEW a_top AS SELECT id FROM z_base; CREATE VIEW wide AS SELECT id, price FROM item;
             CREATE MATERIALIZED VIEW sums AS SELECT count(*) AS n FROM z_base; CREATE UNIQUE INDEX sums_n ON sums (n);
             CREATE TRIGGER t_touch BEFORE INSERT ON item FOR EACH ROW EXECUTE FUNCTION touch(); ALTER TABLE item DISABLE TRIGGER t_touch;
             RESET search_path"
        )).await;
        // the target has an older version of some, and things of its own that stand on each other
        must(&b, &format!(
            "SET search_path TO {t};
             CREATE TYPE mood AS ENUM ('ok');
             CREATE TABLE item (id int PRIMARY KEY, m mood, price int, CONSTRAINT dear CHECK (price > 1), CONSTRAINT extra CHECK (id > 0)); INSERT INTO item VALUES (1, 'ok', 9);
             CREATE FUNCTION answer() RETURNS int LANGUAGE sql AS $$ SELECT 41 $$;
             CREATE VIEW z_base AS SELECT price, id FROM item; CREATE VIEW a_top AS SELECT id FROM z_base; CREATE VIEW wide AS SELECT id FROM item;
             CREATE TABLE gone (id int); CREATE VIEW gone_1 AS SELECT * FROM gone; CREATE VIEW gone_0 AS SELECT * FROM gone_1;
             CREATE FUNCTION old() RETURNS int LANGUAGE sql AS $$ SELECT 1 $$; CREATE TYPE spare AS ENUM ('x');
             RESET search_path"
        )).await;
        let all = |d: &myq_schema::compare::SchemaDiff| d.changes.iter().map(|c| c.table.clone()).collect::<Vec<_>>();
        let (d, notes) = myq_postgres::compare_schemas(&b, &s, &b, &t).await.unwrap();
        assert!(notes.len() == 1 && notes[0].contains("new labels"), "{notes:?}");
        let find = |name: &str, object: &str| d.changes.iter().find(|c| c.table == name && c.object.as_deref() == Some(object)).unwrap_or_else(|| panic!("{object} {name}: {:#?}", d.changes));
        assert!(find("wide", "view").before.is_empty(), "a view that gains a column at the end is replaced");
        assert_eq!(find("z_base", "view").before.len(), 2);
        assert_eq!(find("a_top", "view").before.len(), 2, "it reads a view that is made again");
        assert!(d.changes.iter().filter(|c| c.destructive).all(|c| ["gone", "gone_0", "gone_1", "old()", "spare"].contains(&c.table.as_str())), "{:#?}", d.changes);
        run_plan(&b, &d.script(&all(&d))).await;
        let (again, notes) = myq_postgres::compare_schemas(&b, &s, &b, &t).await.unwrap();
        assert!(again.changes.is_empty() && notes.is_empty(), "{:#?} {notes:?}", again.changes);
        assert!(again.identical == 2 && again.identical_objects >= 15, "{} {}", again.identical, again.identical_objects);
        // the target's objects use the target, and its row is still there
        must(&b, &format!("DROP SCHEMA {s} CASCADE; CREATE SCHEMA {s}")).await;
        let row = must(&b, &format!("SET search_path TO {t}; CALL fill(2); REFRESH MATERIALIZED VIEW sums; SELECT (SELECT n FROM sums), (SELECT dbl FROM item WHERE id = 1), answer()")).await;
        assert_eq!(row[0].iter().map(|v| v.as_deref()).collect::<Vec<_>>(), [Some("2"), Some("18"), Some("42")]);
        must(&b, &format!("DROP SCHEMA {t} CASCADE")).await;
    })
    .await
}

#[tokio::test]
async fn a_table_is_made_to_hold_the_same_rows() {
    with_schema("sync", |_cfg, b, s| async move {
        for t in ["a", "b"] {
            must(&b, &format!("CREATE TABLE {s}.{t} (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, r real, n numeric(10,2), ts timestamptz, raw bytea, tags text[], j jsonb, ch char(4), twice bigint GENERATED ALWAYS AS (id * 2) STORED)")).await;
        }
        must(&b, &format!(
            "INSERT INTO {s}.a (r, n, ts, raw, tags, j, ch) VALUES (1.1, 'NaN', '2026-01-02 03:04:05.678+06', '\\x00ff5c', '{{a,\"b c\",NULL}}', '{{\"k\": \"it''s \\\\\\\\ x\"}}', 'ab'), (NULL, 5, NULL, '\\x', NULL, 'null', ''), (2.5, 1, NULL, NULL, '{{}}', NULL, NULL);
             INSERT INTO {s}.b (r, n) VALUES (9, 9); INSERT INTO {s}.b (id, n) OVERRIDING SYSTEM VALUE VALUES (77, 1)"
        )).await;
        let key = myq_postgres::primary_key(&b, &s, "a").await.unwrap();
        assert_eq!(key, ["id"]);
        let diff = || async {
            let (x, y) = (myq_postgres::read_table(&b, &s, "a", None).await.unwrap(), myq_postgres::read_table(&b, &s, "b", None).await.unwrap());
            assert!(x.cols.iter().all(|c| c.name != "twice"));
            myq_transfer::diff_tables(&x, &y, &key).unwrap()
        };
        let d = diff().await;
        assert_eq!((d.changed.len(), d.only_source.len(), d.only_target.len()), (1, 2, 1));
        let mut statements = myq_transfer::sync_statements(&d, &format!("\"{s}\".\"b\""), myq_transfer::SyncOptions { delete_extra: true, postgres: true, ..Default::default() });
        statements.extend(myq_postgres::continue_numbering(&b, &s, "b").await.unwrap());
        // a failure undoes all of it
        let mut bad = statements.clone();
        bad.push("SELECT 1/0".into());
        assert!(myq_postgres::apply_sync(&b, &bad, false).await.unwrap_err().contains("nothing was changed"));
        assert_eq!(diff().await.only_source.len(), 2);
        myq_postgres::apply_sync(&b, &statements, false).await.unwrap();
        let d = diff().await;
        assert_eq!((d.same, d.changed.len(), d.only_source.len(), d.only_target.len()), (3, 0, 0, 0));
        must(&b, &format!("INSERT INTO {s}.b (n) VALUES (4)")).await; // its number is free
        assert!(myq_postgres::read_table(&b, &s, "a", Some("id = 1 -- one")).await.unwrap().rows.len() == 1);
        assert!(myq_postgres::read_table(&b, &s, "a", Some("true); COMMIT; DROP TABLE a; SELECT (1")).await.is_err());
    })
    .await
}

#[tokio::test]
async fn a_schema_is_copied_under_another_name() {
    with_schema("copy", |cfg, b, s| async move {
        let t = format!("{s}_Two");
        let q = format!("\"{t}\"");
        must(&b, &format!(
            "DROP SCHEMA IF EXISTS {q} CASCADE; CREATE TYPE {s}.mood AS ENUM ('ok');
             CREATE TABLE {s}.p (id serial PRIMARY KEY, m {s}.mood, note text); CREATE TABLE {s}.c (id int PRIMARY KEY, p int REFERENCES {s}.p);
             INSERT INTO {s}.p (m, note) VALUES ('ok', E'CREATE SCHEMA x;\\nCOPY y FROM stdin;'), ('ok', NULL); INSERT INTO {s}.c VALUES (1, 2);
             CREATE VIEW {s}.v AS SELECT p.id FROM {s}.p JOIN {s}.c ON c.p = p.id;
             CREATE FUNCTION {s}.f() RETURNS bigint LANGUAGE sql AS 'SELECT count(*) FROM {s}.p'"
        )).await;
        let dir = std::env::temp_dir().join(format!("mylodb_copytest_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let stop = AtomicBool::new(false);
        let run = |target: String, into: PgBackend| {
            let (b, s, dir, stop) = (&b, &s, &dir, &stop);
            async move { myq_postgres::copy_schema(b, s, &into, &target, true, dir, stop, &mut |_| {}).await }
        };
        let done = match run(t.clone(), b.clone()).await {
            Err(e) if e.contains("not found on this computer") || e.contains("older than the server") => return eprintln!("SKIP: {e}"),
            r => r.unwrap(),
        };
        assert_eq!((done.tables, done.rows), (2, 3));
        assert!(done.warnings.iter().any(|w| w.contains(" f.")), "{:?}", done.warnings);
        // the copy stands on its own: its view, key, type and numbering are not the original's
        must(&b, &format!("DELETE FROM {s}.c; INSERT INTO {q}.p (m) VALUES ('ok')")).await;
        let row = must(&b, &format!("SELECT (SELECT count(*) FROM {q}.v), (SELECT count(*) FROM {s}.v), (SELECT max(id) FROM {q}.p), (SELECT count(*) FROM {s}.p), (SELECT note FROM {q}.p WHERE id = 1), (SELECT count(*) FROM pg_namespace WHERE nspname LIKE 'mylodb_aside%')")).await.remove(0);
        assert_eq!(row.iter().map(|c| c.as_deref().unwrap()).collect::<Vec<_>>(), ["1", "0", "3", "2", "CREATE SCHEMA x;\nCOPY y FROM stdin;", "0"]);
        assert!(run(t.clone(), b.clone()).await.unwrap_err().contains("not empty"));
        assert!(run(format!("{s}_ro"), PgBackend::new(ConnConfig { read_only: true, ..cfg.clone() })).await.is_err());

        // into another database, where an empty schema of that name waits
        let other = format!("mylodb_itest_copydb_{}", std::process::id());
        must(&b, &format!("DROP DATABASE IF EXISTS {other}")).await;
        must(&b, &format!("CREATE DATABASE {other}")).await;
        let far = PgBackend::new(ConnConfig { database: Some(other.clone()), ..cfg.clone() });
        must(&far, &format!("CREATE SCHEMA {q}")).await;
        let there = run(t.clone(), far.clone()).await;
        let same = run(s.clone(), far.clone()).await;
        let count = b_count(&far, &format!("SELECT (SELECT count(*) FROM {q}.p) + (SELECT count(*) FROM {s}.p)")).await;
        // an error undoes the whole copy: a table that needs a type of another schema
        must(&b, &format!("CREATE TYPE public.mylodb_itest_far AS ENUM ('a'); CREATE TABLE {s}.needs (x public.mylodb_itest_far)")).await;
        let failed = run("broken".into(), far.clone()).await;
        must(&b, &format!("DROP TABLE {s}.needs; DROP TYPE public.mylodb_itest_far")).await;
        let left = b_count(&far, &format!("SELECT count(*) FROM pg_namespace WHERE nspname IN ('broken', '{s}')")).await;
        drop(far);
        must(&b, &format!("DROP DATABASE {other} WITH (FORCE)")).await;
        must(&b, &format!("DROP SCHEMA {q} CASCADE")).await;
        std::fs::remove_dir_all(&dir).unwrap();
        there.unwrap();
        same.unwrap();
        assert_eq!(count, "4");
        assert!(failed.is_err());
        assert_eq!(left, "1", "the schema that was there is back under its name, and nothing of the failed copy stays");
    })
    .await
}

async fn b_count(b: &PgBackend, sql: &str) -> String {
    must(b, sql).await[0][0].clone().unwrap()
}

#[tokio::test]
async fn a_script_runs_in_the_chosen_schema_or_not_at_all() {
    with_schema("script", |_cfg, b, s| async move {
        let path = std::env::temp_dir().join(format!("mylodb_script_{}.sql", std::process::id()));
        let options = RestoreOptions { single_transaction: true, schema: Some(s.clone()), ..Default::default() };
        let stop = AtomicBool::new(false);
        std::fs::write(&path, "CREATE TABLE made (a int); INSERT INTO made VALUES (1);").unwrap();
        match restore(&b, &path, &options, &stop, &mut |_| {}).await {
            Err(e) if e.contains("not found on this computer") || e.contains("older than the server") => return eprintln!("SKIP: {e}"),
            r => r.unwrap(),
        };
        std::fs::write(&path, "INSERT INTO made VALUES (2); INSERT INTO made VALUES ('x');").unwrap();
        assert!(restore(&b, &path, &options, &stop, &mut |_| {}).await.is_err());
        let _ = std::fs::remove_file(&path);
        assert_eq!(must(&b, &format!("SELECT count(*) FROM {s}.made")).await[0][0].as_deref(), Some("1"));
    })
    .await
}

#[tokio::test]
async fn a_tables_properties_and_a_script_that_makes_it_again() {
    with_schema("overview", |_, b, s| async move {
        let other = format!("{s}_x");
        let run = |sql: String| { let b = b.clone(); async move { let r = b.run(None, &sql).await.unwrap(); assert!(r.iter().all(|r| r.error.is_none()), "{:?}", r.iter().filter_map(|r| r.error.clone()).collect::<Vec<_>>()); } };
        run(format!(
            "SET search_path TO {s};
             CREATE TYPE mood AS ENUM ('ok', 'sad');
             CREATE TABLE \"Main\" (id bigint GENERATED ALWAYS AS IDENTITY PRIMARY KEY, n serial, code varchar(8) COLLATE \"C\" UNIQUE, \"m d\" mood DEFAULT 'ok', price numeric(8,2) NOT NULL DEFAULT 1.5 CHECK (price > 0),
                twice numeric GENERATED ALWAYS AS (price * 2) STORED, up bigint REFERENCES \"Main\"(id) ON DELETE SET NULL) WITH (fillfactor = 80);
             CREATE INDEX main_low ON \"Main\" (lower(code)) INCLUDE (n) WHERE price > 2;
             COMMENT ON TABLE \"Main\" IS 'it''s \\ main'; COMMENT ON COLUMN \"Main\".\"m d\" IS 'how';
             CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
             CREATE TRIGGER t1 BEFORE INSERT OR UPDATE ON \"Main\" FOR EACH ROW EXECUTE FUNCTION trg();
             CREATE TABLE part (id bigint, day date NOT NULL, main bigint REFERENCES \"Main\"(id) ON UPDATE CASCADE, PRIMARY KEY (id, day)) PARTITION BY RANGE (day);
             CREATE INDEX part_main ON part (main);
             CREATE TRIGGER t2 AFTER INSERT ON part FOR EACH ROW EXECUTE FUNCTION trg();
             CREATE TABLE part_a PARTITION OF part FOR VALUES FROM ('2026-01-01') TO ('2027-01-01');
             CREATE TABLE part_b PARTITION OF part DEFAULT;
             CREATE TABLE child (part_id bigint, part_day date, FOREIGN KEY (part_id, part_day) REFERENCES part (id, day));
             CREATE TABLE empty ();
             INSERT INTO \"Main\" (code) SELECT 'c' || i FROM generate_series(1, 50) i; INSERT INTO part SELECT i, date '2026-05-01', 1 FROM generate_series(1, 30) i;
             CREATE VIEW v AS SELECT id, code FROM \"Main\"; CREATE MATERIALIZED VIEW mv AS SELECT id FROM \"Main\"; CREATE UNIQUE INDEX mv_id ON mv (id);
             ANALYZE \"Main\"; ANALYZE part"
        ))
        .await;
        let get = |t: &'static str| { let (b, s) = (b.clone(), s.clone()); async move { myq_postgres::table_overview(&b, &s, t).await.unwrap() } };

        let o = get("Main").await;
        assert_eq!((o.info.kind.as_deref(), o.info.rows, o.info.comment.as_str()), (Some("table"), Some(50), "it's \\ main"));
        assert!(o.info.owner.is_some() && o.info.data_length > Some(0) && o.info.index_length > Some(0), "{:?}", o.info);
        assert!(o.info.facts.iter().any(|(k, v)| k == "Storage options" && v == "fillfactor=80"));
        let extra = |n: &str| o.columns.iter().find(|c| c.name == n).unwrap().extra.clone();
        assert_eq!((extra("id"), extra("n"), extra("twice")), ("identity, always".into(), "auto_increment".into(), "generated, stored".into()));
        assert_eq!(o.columns.iter().map(|c| c.key.as_str()).collect::<Vec<_>>(), ["PRI", "", "UNI", "", "", "", ""]);
        let low = o.indexes.iter().find(|i| i.name == "main_low").unwrap();
        assert!(low.columns[0].starts_with("lower(") && low.kind.contains("includes n") && low.kind.contains("where price > "), "{low:?}");
        assert!(o.constraints.iter().any(|c| c.kind == "CHECK" && c.columns == ["price"] && c.definition.as_deref().is_some_and(|d| d.contains("price >"))));
        assert_eq!((o.outgoing.len(), o.outgoing[0].on_delete.as_str()), (1, "SET NULL"), "the table points at itself");
        // the key of the partitioned table counts once, not once per partition
        assert_eq!(o.incoming.iter().map(|f| f.table.as_str()).collect::<Vec<_>>(), ["Main", "part"]);
        assert_eq!((o.triggers[0].timing.as_str(), o.triggers[0].event.as_str()), ("BEFORE", "INSERT, UPDATE"));

        let p = get("part").await;
        assert_eq!((p.info.kind.as_deref(), p.info.partitioned, p.info.rows, p.partitions.len()), (Some("partitioned table"), true, Some(30), 2));
        assert!(p.info.data_length > Some(0), "the partitions' sizes are added up");
        assert_eq!((p.outgoing.len(), p.incoming.len()), (1, 1));
        let c = get("child").await;
        assert_eq!((c.outgoing.len(), c.outgoing[0].columns.clone()), (1, vec!["part_id".to_string(), "part_day".into()]));
        assert_eq!(get("part_a").await.info.kind.as_deref(), Some("partition"));
        assert_eq!(get("v").await.info.kind.as_deref(), Some("view"));
        assert!(get("nope").await.columns.is_empty());

        // the scripts, run in another schema, make tables with the same properties
        let mut script = String::new();
        for t in ["Main", "part", "part_a", "part_b", "child", "empty", "v", "mv"] {
            script += &format!("{};\n", get(t).await.ddl.unwrap());
        }
        run(format!("DROP SCHEMA IF EXISTS {other} CASCADE; CREATE SCHEMA {other}; CREATE TYPE {other}.mood AS ENUM ('ok', 'sad'); CREATE FUNCTION {other}.trg() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$")).await;
        run(script.replace(&s, &other)).await;
        for t in ["Main", "part", "part_a", "part_b", "child", "empty", "v", "mv"] {
            let (a, z) = (get(t).await, myq_postgres::table_overview(&b, &other, t).await.unwrap());
            assert_eq!(z.ddl.unwrap().replace(&other, &s), a.ddl.unwrap(), "{t}");
            assert_eq!((z.constraints.len(), z.triggers.len(), z.indexes), (a.constraints.len(), a.triggers.len(), a.indexes), "{t}");
        }
        run(format!("DROP SCHEMA {other} CASCADE")).await;
    })
    .await;
}
