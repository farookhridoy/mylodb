//! Data compare: reading a table as text, and applying the statements that make another one match it.

use crate::backend::{explain, PgBackend};
use crate::grid::q;
use futures_util::StreamExt;
use myq_transfer::{Cells, Col, SyncTable, MAX_COMPARE_ROWS};
use tokio_postgres::SimpleQueryMessage;

type Result<T> = std::result::Result<T, String>;

/// Text that does not depend on the settings of the server or the account, so that two servers can be compared.
const SAME_TEXT: &str = "SET LOCAL TimeZone = 'UTC'; SET LOCAL DateStyle = 'ISO, YMD'; SET LOCAL IntervalStyle = 'postgres'; SET LOCAL extra_float_digits = 3; SET LOCAL bytea_output = 'hex'";

pub async fn primary_key(b: &PgBackend, schema: &str, table: &str) -> Result<Vec<String>> {
    let rows = b
        .query(
            "SELECT a.attname::text FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c ON c.oid = i.indrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
             CROSS JOIN generate_series(0, i.indnkeyatts::int - 1) k JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid AND a.attnum = i.indkey[k]
             WHERE n.nspname = $1 AND c.relname = $2 AND i.indisprimary ORDER BY k",
            &[&schema, &table],
        )
        .await
        .map_err(|e| e.0)?;
    Ok(rows.iter().map(|r| r.get(0)).collect())
}

/// The rows (or those `where_sql` picks) in memory, without generated columns, which the server computes itself.
pub async fn read_table(b: &PgBackend, schema: &str, table: &str, where_sql: Option<&str>) -> Result<SyncTable> {
    let c = b.with_schema(schema).reading().await.map_err(|e| e.0)?;
    let out = async {
        c.batch_execute(SAME_TEXT).await.map_err(|e| explain(e).0)?;
        let rows = c
            .query(
                "SELECT a.attname::text, t.typcategory = 'N' AND t.typname <> 'money' FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c ON c.oid = a.attrelid
                 JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace JOIN pg_catalog.pg_type t ON t.oid = a.atttypid
                 WHERE n.nspname = $1 AND c.relname = $2 AND a.attnum > 0 AND NOT a.attisdropped AND a.attgenerated = '' ORDER BY a.attnum",
                &[&schema, &table],
            )
            .await
            .map_err(|e| explain(e).0)?;
        if rows.is_empty() {
            return Err(format!("table {schema}.{table} does not exist"));
        }
        let cols: Vec<Col> = rows.iter().map(|r| Col { name: r.get(0), numeric: r.get(1), binary: false }).collect();
        let names = cols.iter().map(|c| q(&c.name)).collect::<Vec<_>>().join(", ");
        let filter = where_sql.map(str::trim).filter(|w| !w.is_empty()).map(|w| format!(" WHERE ({w}\n)")).unwrap_or_default();
        let sql = format!("SELECT {names} FROM {}.{}{filter}", q(schema), q(table));
        // preparing refuses a condition that holds a second statement
        c.prepare(&sql).await.map_err(|e| explain(e).0)?;
        let stream = c.simple_query_raw(&sql).await.map_err(|e| explain(e).0)?;
        let mut stream = std::pin::pin!(stream);
        let mut rows: Vec<Cells> = Vec::new();
        while let Some(m) = stream.next().await {
            if let SimpleQueryMessage::Row(r) = m.map_err(|e| explain(e).0)? {
                rows.push((0..cols.len()).map(|i| r.get(i).map(str::to_string)).collect());
                if rows.len() > MAX_COMPARE_ROWS {
                    return Err(format!("{schema}.{table} has more than {MAX_COMPARE_ROWS} rows to compare: narrow it with a WHERE condition"));
                }
            }
        }
        Ok(SyncTable { cols, rows })
    }
    .await;
    match out {
        Ok(t) => {
            b.give_back(c).await;
            Ok(t)
        }
        // a read that stopped half way leaves rows on the way: the connection is closed
        Err(e) => Err(e),
    }
}

/// After rows are copied with their numbers, each column that numbers itself goes on after the highest one (it never goes back).
pub async fn continue_numbering(b: &PgBackend, schema: &str, table: &str) -> Result<Vec<String>> {
    let (def, _) = crate::designer::read_table_def(b, schema, table).await?;
    let name = format!("{}.{}", q(schema), q(table));
    let text = |s: &str| format!("'{}'", s.replace('\'', "''"));
    Ok(def
        .columns
        .iter()
        .filter(|c| c.auto_increment)
        .map(|c| {
            let sequence = format!("pg_catalog.pg_get_serial_sequence({}, {})", text(&name), text(&c.name));
            format!("SELECT pg_catalog.setval({sequence}, GREATEST((SELECT max({}) FROM {name}), pg_catalog.nextval({sequence})))", q(&c.name))
        })
        .collect())
}

/// Run the statements in one transaction: all of them, or none.
pub async fn apply_sync(b: &PgBackend, statements: &[String], disable_fk_checks: bool) -> Result<u64> {
    if b.read_only() {
        return Err("this connection is read-only".into());
    }
    let c = b.checkout().await.map_err(|e| e.0)?;
    let out = async {
        c.batch_execute("BEGIN").await.map_err(|e| explain(e).0)?;
        if disable_fk_checks {
            c.batch_execute("SET LOCAL session_replication_role = replica").await.map_err(|e| format!("nothing was changed: foreign key checks can be switched off by a superuser only ({})", explain(e).0))?;
        }
        for s in statements {
            c.batch_execute(s).await.map_err(|e| format!("nothing was changed: {} (in: {})", explain(e).0, s.lines().next().unwrap_or("")))?;
        }
        c.batch_execute("COMMIT").await.map_err(|e| format!("nothing was changed: {}", explain(e).0))?;
        Ok(statements.len() as u64)
    }
    .await;
    b.give_back_after(c, out.is_ok()).await;
    out
}
