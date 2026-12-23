//! Load a CSV file into a PostgreSQL table. Values travel as text and the server converts them (`$1::text::integer`), so every type
//! PostgreSQL can read from text works, including enums, arrays, `jsonb` and `bytea` (`0x…` hex).

use crate::backend::{explain, PgBackend};
use myq_core::{BackendError, BackendResult, Dialect, Postgres};
use myq_transfer::{clean_cell, open_csv, CsvFormat, ImportMode, ImportPlan, ImportResult, InferredColumn, Progress, ProgressFn, RowError};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;
use tokio_postgres::types::ToSql;
use tokio_postgres::Client;

struct Col {
    name: String,
    /// `format_type(type, -1)`: no length or precision, and `bpchar` for char(n), where a NULL modifier would give `character`, one letter long (`character varying`, `integer`, `public.mood`): an explicit cast to `varchar(5)` would cut a
    /// long value silently, while the assignment into the column rejects it.
    ty: String,
    /// Text and bytea keep an empty cell as an empty value.
    text_like: bool,
    bytea: bool,
    key: bool,
}

fn qi(s: &str) -> String {
    Postgres.quote_ident(s)
}

fn bad(e: impl std::fmt::Display) -> BackendError {
    BackendError(e.to_string())
}

async fn columns(c: &Client, schema: &str, table: &str, wanted: &[String]) -> BackendResult<Vec<Col>> {
    let rows = c
        .query(
            "SELECT a.attname, format_type(a.atttypid, -1), t.typcategory::text, a.attgenerated::text, a.attidentity::text, \
                    COALESCE((SELECT true FROM pg_index i WHERE i.indrelid = a.attrelid AND i.indisprimary AND a.attnum = ANY(i.indkey)), false) \
             FROM pg_attribute a JOIN pg_class r ON r.oid = a.attrelid JOIN pg_namespace n ON n.oid = r.relnamespace JOIN pg_type t ON t.oid = a.atttypid \
             WHERE n.nspname = $1 AND r.relname = $2 AND a.attnum > 0 AND NOT a.attisdropped",
            &[&schema, &table],
        )
        .await
        .map_err(explain)?;
    if rows.is_empty() {
        return Err(bad(format!("table \"{schema}\".\"{table}\" does not exist")));
    }
    let mut out = Vec::new();
    for w in wanted {
        let r = rows.iter().find(|r| r.get::<_, String>(0).eq_ignore_ascii_case(w)).ok_or_else(|| bad(format!("column \"{w}\" does not exist in \"{table}\"")))?;
        let (generated, identity): (String, String) = (r.get(3), r.get(4));
        if !generated.is_empty() {
            return Err(bad(format!("column \"{w}\" is generated and cannot be loaded")));
        }
        if identity == "a" {
            return Err(bad(format!("column \"{w}\" is GENERATED ALWAYS AS IDENTITY and cannot be loaded; skip it")));
        }
        let ty: String = r.get(1);
        let cat: String = r.get(2);
        out.push(Col { name: r.get(0), bytea: ty == "bytea", text_like: cat == "S" || ty == "bytea" || ty == "\"char\"", ty, key: r.get(5) });
    }
    Ok(out)
}

fn hex_to_pg(s: &str) -> Option<String> {
    let h = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X"))?;
    (h.len() % 2 == 0 && h.chars().all(|c| c.is_ascii_hexdigit())).then(|| format!("\\x{h}"))
}

fn to_value(cell: Option<&str>, col: &Col, plan: &ImportPlan, fmt: &CsvFormat) -> Option<String> {
    let v = clean_cell(cell?, fmt);
    if fmt.null_text.as_deref() == Some(v.as_str()) || (plan.empty_as_null && v.is_empty() && !col.text_like) {
        return None;
    }
    if col.bytea {
        if let Some(h) = hex_to_pg(&v) {
            return Some(h);
        }
    }
    Some(v)
}

fn insert_sql(schema: &str, table: &str, cols: &[Col], mode: ImportMode, rows: usize) -> BackendResult<String> {
    let names = cols.iter().map(|c| qi(&c.name)).collect::<Vec<_>>().join(", ");
    let mut n = 0;
    let values = (0..rows)
        .map(|_| {
            let one = cols
                .iter()
                .map(|c| {
                    n += 1;
                    format!("${n}::text::{}", c.ty)
                })
                .collect::<Vec<_>>()
                .join(", ");
            format!("({one})")
        })
        .collect::<Vec<_>>()
        .join(", ");
    let mut sql = format!("INSERT INTO {}.{} ({names}) VALUES {values}", qi(schema), qi(table));
    match mode {
        ImportMode::Insert => {}
        ImportMode::Ignore => sql.push_str(" ON CONFLICT DO NOTHING"),
        ImportMode::Replace => return Err(bad("\"Replace the existing row\" does not exist in PostgreSQL; choose \"Update the existing row\"")),
        ImportMode::Update => {
            let keys: Vec<&Col> = cols.iter().filter(|c| c.key).collect();
            if keys.is_empty() {
                return Err(bad("updating existing rows needs the primary key among the mapped columns"));
            }
            let target = keys.iter().map(|c| qi(&c.name)).collect::<Vec<_>>().join(", ");
            let set = cols.iter().filter(|c| !c.key).map(|c| format!("{0} = EXCLUDED.{0}", qi(&c.name))).collect::<Vec<_>>().join(", ");
            if set.is_empty() {
                sql.push_str(&format!(" ON CONFLICT ({target}) DO NOTHING"));
            } else {
                sql.push_str(&format!(" ON CONFLICT ({target}) DO UPDATE SET {set}"));
            }
        }
    }
    Ok(sql)
}

fn params(rows: &[Vec<Option<String>>]) -> Vec<&(dyn ToSql + Sync)> {
    rows.iter().flatten().map(|v| v as &(dyn ToSql + Sync)).collect()
}

/// Create the table for "import into a new table" from the inferred (MySQL-style) types.
pub async fn create_table_for_import(b: &PgBackend, schema: &str, table: &str, columns: &[InferredColumn]) -> BackendResult<String> {
    let defs = columns.iter().map(|c| format!("{} {}", qi(&c.name), pg_type(&c.column_type))).collect::<Vec<_>>().join(", ");
    let sql = format!("CREATE TABLE {}.{} ({defs})", qi(schema), qi(table));
    let c = b.checkout().await?;
    let r = c.batch_execute(&sql).await.map_err(explain);
    b.give_back(c).await;
    r.map(|_| sql)
}

/// The PostgreSQL type for a type the CSV inference chose.
fn pg_type(t: &str) -> String {
    let lower = t.to_lowercase();
    let (base, rest) = match lower.find('(') {
        Some(i) => (lower[..i].trim().to_string(), lower[i..].to_string()),
        None => (lower.trim().to_string(), String::new()),
    };
    match base.as_str() {
        "tinyint" | "smallint" => "smallint".into(),
        "int" | "integer" | "mediumint" => "integer".into(),
        "bigint" => "bigint".into(),
        "decimal" | "numeric" => format!("numeric{rest}"),
        "float" => "real".into(),
        "double" => "double precision".into(),
        "datetime" | "timestamp" => "timestamp".into(),
        "date" | "time" | "text" | "boolean" | "json" | "uuid" => if base == "json" { "jsonb".into() } else { base },
        "varchar" | "char" => format!("{base}{rest}"),
        "longtext" | "mediumtext" | "tinytext" => "text".into(),
        _ => t.to_string(),
    }
}

async fn flush(c: &Client, plan: &ImportPlan, schema: &str, cols: &[Col], rows: &mut Vec<Vec<Option<String>>>, lines: &mut Vec<u64>, res: &mut ImportResult) -> BackendResult<Result<(), String>> {
    if rows.is_empty() {
        return Ok(Ok(()));
    }
    // a savepoint lets a failed batch be undone without ending the import's transaction
    c.batch_execute("SAVEPOINT batch").await.map_err(explain)?;
    let sql = insert_sql(schema, &plan.table, cols, plan.mode, rows.len())?;
    match c.execute(&sql, &params(rows)).await {
        Ok(n) => {
            res.affected_rows += n;
            c.batch_execute("RELEASE SAVEPOINT batch").await.map_err(explain)?;
        }
        Err(e) if e.as_db_error().is_some() && plan.stop_on_error => {
            // find the row that failed, so the message names its line and not the batch's first line
            let (mut line, mut message) = (lines.first().copied().unwrap_or(0), explain(e).0);
            c.batch_execute("ROLLBACK TO SAVEPOINT batch").await.map_err(explain)?;
            let one = insert_sql(schema, &plan.table, cols, plan.mode, 1)?;
            for (row, l) in rows.iter().zip(lines.iter()) {
                c.batch_execute("SAVEPOINT one").await.map_err(explain)?;
                if let Err(e) = c.execute(&one, &params(std::slice::from_ref(row))).await {
                    if e.as_db_error().is_some() {
                        (line, message) = (*l, explain(e).0);
                        break;
                    }
                    return Err(explain(e));
                }
                c.batch_execute("RELEASE SAVEPOINT one").await.map_err(explain)?;
            }
            return Ok(Err(format!("line {line}: {message}")));
        }
        Err(e) if e.as_db_error().is_some() => {
            c.batch_execute("ROLLBACK TO SAVEPOINT batch").await.map_err(explain)?;
            let one = insert_sql(schema, &plan.table, cols, plan.mode, 1)?;
            for (row, line) in rows.iter().zip(lines.iter()) {
                c.batch_execute("SAVEPOINT one").await.map_err(explain)?;
                match c.execute(&one, &params(std::slice::from_ref(row))).await {
                    Ok(n) => {
                        res.affected_rows += n;
                        c.batch_execute("RELEASE SAVEPOINT one").await.map_err(explain)?;
                    }
                    Err(e) if e.as_db_error().is_some() => {
                        c.batch_execute("ROLLBACK TO SAVEPOINT one").await.map_err(explain)?;
                        if res.errors.len() < 100 {
                            res.errors.push(RowError { line: *line, message: explain(e).0 });
                        }
                    }
                    Err(e) => return Err(explain(e)),
                }
            }
            c.batch_execute("RELEASE SAVEPOINT batch").await.map_err(explain)?;
        }
        Err(e) => return Err(explain(e)),
    }
    rows.clear();
    lines.clear();
    Ok(Ok(()))
}

/// Load `path` into `plan.database` (the schema) `.` `plan.table`, in one transaction.
pub async fn import_csv(b: &PgBackend, path: &std::path::Path, fmt: &CsvFormat, plan: &ImportPlan, progress: ProgressFn<'_>, cancel: &AtomicBool) -> BackendResult<ImportResult> {
    let started = Instant::now();
    let schema = plan.database.as_str();
    let mapped: Vec<(usize, String)> = plan.mapping.iter().enumerate().filter_map(|(i, m)| m.clone().map(|m| (i, m))).collect();
    if mapped.is_empty() {
        return Err(bad("map at least one CSV column to a table column"));
    }
    let mut seen = std::collections::HashSet::new();
    if let Some((_, dup)) = mapped.iter().find(|(_, n)| !seen.insert(n.to_lowercase())) {
        return Err(bad(format!("table column \"{dup}\" is mapped twice")));
    }
    let names: Vec<String> = mapped.iter().map(|(_, n)| n.clone()).collect();
    let c = b.checkout().await?;
    let out = run(&c, path, fmt, plan, schema, &mapped, &names, progress, cancel).await;
    if out.is_err() {
        let _ = c.batch_execute("ROLLBACK").await;
    }
    b.give_back(c).await;
    let mut res = out?;
    res.elapsed_ms = started.elapsed().as_millis() as u64;
    Ok(res)
}

#[allow(clippy::too_many_arguments)]
async fn run(c: &Client, path: &std::path::Path, fmt: &CsvFormat, plan: &ImportPlan, schema: &str, mapped: &[(usize, String)], names: &[String], progress: ProgressFn<'_>, cancel: &AtomicBool) -> BackendResult<ImportResult> {
    let cols = columns(c, schema, &plan.table, names).await?;
    let per_batch = plan.batch_rows.clamp(1, 5000).min(60_000 / cols.len());
    let total = std::fs::metadata(path).map_err(bad)?.len();
    let mut res = ImportResult::default();
    let target = format!("{}.{}", qi(schema), qi(&plan.table));
    if plan.delete_first {
        let refs: i64 = c
            .query_one(
                "SELECT count(*) FROM pg_constraint k JOIN pg_class r ON r.oid = k.confrelid JOIN pg_namespace n ON n.oid = r.relnamespace WHERE k.contype = 'f' AND n.nspname = $1 AND r.relname = $2",
                &[&schema, &plan.table.as_str()],
            )
            .await
            .map_err(explain)?
            .get(0);
        if refs > 0 {
            return Err(bad(format!("the rows of \"{}\" cannot be replaced: foreign keys point at this table, so deleting them could change other tables", plan.table)));
        }
    }
    c.batch_execute("BEGIN").await.map_err(explain)?;
    if plan.disable_fk_checks {
        c.batch_execute("SET LOCAL session_replication_role = replica").await.map_err(explain)?;
    }
    if plan.truncate_first {
        c.batch_execute(&format!("TRUNCATE TABLE {target}")).await.map_err(explain)?;
    }
    if plan.delete_first {
        c.batch_execute(&format!("DELETE FROM {target}")).await.map_err(explain)?;
    }
    let mut rdr = open_csv(path, fmt).map_err(bad)?;
    let (mut rows, mut lines): (Vec<Vec<Option<String>>>, Vec<u64>) = (Vec::new(), Vec::new());
    let mut expected: Option<usize> = None;
    let mut skip_header = fmt.has_header;
    let mut failure: Option<String> = None;
    let mut records = rdr.records();
    while let Some(rec) = records.next() {
        let rec = rec.map_err(bad)?;
        if skip_header {
            skip_header = false;
            expected = Some(rec.len());
            continue;
        }
        if cancel.load(Ordering::Relaxed) {
            return Err(bad("cancelled"));
        }
        let line = rec.position().map_or(0, |p| p.line());
        res.rows_read += 1;
        if rec.len() != *expected.get_or_insert(rec.len()) {
            res.ragged_rows += 1;
        }
        rows.push(mapped.iter().zip(&cols).map(|((i, _), col)| to_value(rec.get(*i), col, plan, fmt)).collect());
        lines.push(line);
        if rows.len() >= per_batch {
            if let Err(m) = flush(c, plan, schema, &cols, &mut rows, &mut lines, &mut res).await? {
                failure = Some(m);
                break;
            }
            let done = records.reader().position().byte().min(total);
            progress(Progress { phase: "Importing".into(), done, total: Some(total), message: format!("{} rows", res.rows_read) });
        }
    }
    if failure.is_none() {
        if let Err(m) = flush(c, plan, schema, &cols, &mut rows, &mut lines, &mut res).await? {
            failure = Some(m);
        }
    }
    if failure.is_none() && plan.delete_first && res.rows_read == 0 {
        failure = Some("the file has no rows, so the table was left as it was".into());
    }
    match failure {
        None => {
            c.batch_execute("COMMIT").await.map_err(explain)?;
            progress(Progress { phase: "Importing".into(), done: total, total: Some(total), message: format!("{} rows", res.rows_read) });
        }
        Some(msg) => {
            c.batch_execute("ROLLBACK").await.map_err(explain)?;
            let line = msg.strip_prefix("line ").and_then(|m| m.split(':').next()).and_then(|l| l.parse().ok()).unwrap_or(0);
            res.errors.push(RowError { line, message: msg });
            res.aborted = true;
            res.rolled_back = true;
            res.affected_rows = 0;
        }
    }
    if res.ragged_rows > 0 {
        res.warnings.push(format!("{} row(s) had a different number of fields than the first row; missing fields were loaded as NULL", res.ragged_rows));
    }
    Ok(res)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn inferred_types_become_postgres_types() {
        for (from, to) in [("int", "integer"), ("decimal(12,2)", "numeric(12,2)"), ("datetime", "timestamp"), ("varchar(255)", "varchar(255)"), ("text", "text"), ("double", "double precision")] {
            assert_eq!(pg_type(from), to);
        }
    }

    #[test]
    fn bytea_hex_is_converted() {
        assert_eq!(hex_to_pg("0xDEADBEEF").as_deref(), Some("\\xDEADBEEF"));
        assert_eq!(hex_to_pg("0xZZ"), None);
        assert_eq!(hex_to_pg("hello"), None);
    }
}
