//! Data search in a schema: one pass per table, which counts the matching rows and the matches in each column together.

use crate::backend::{explain, CancelToken, PgBackend};
use crate::grid::{like_escape, q};
use myq_data::{SearchRequest, SearchResult, TableHit};

/// Search every table of `schema` that can be read. `token` stops the statement that is running; what was found so far is returned.
pub async fn search_schema(b: &PgBackend, schema: &str, req: &SearchRequest, token: &CancelToken, progress: &mut (dyn FnMut(usize, usize) + Send)) -> Result<SearchResult, String> {
    if req.needle.is_empty() {
        return Err("type something to search for".into());
    }
    // a partition is searched through its parent
    let rows = b
        .query(
            "SELECT c.relname::text, a.attname::text, e.typcategory IN ('S', 'E') OR e.typname IN ('json', 'jsonb', 'xml')
             FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class c ON c.oid = a.attrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
             JOIN pg_catalog.pg_type t ON t.oid = a.atttypid JOIN pg_catalog.pg_type e ON e.oid = CASE WHEN t.typcategory = 'A' AND t.typelem <> 0 THEN t.typelem ELSE t.oid END
             WHERE n.nspname = $1 AND c.relkind IN ('r', 'p') AND NOT c.relispartition AND a.attnum > 0 AND NOT a.attisdropped AND e.typname <> 'bytea'
             ORDER BY c.relname, a.attnum",
            &[&schema],
        )
        .await
        .map_err(|e| e.0)?;
    let mut tables: Vec<(String, Vec<String>)> = Vec::new();
    for r in &rows {
        let (table, column, text): (String, String, bool) = (r.get(0), r.get(1), r.get(2));
        if req.tables.as_ref().is_some_and(|w| !w.contains(&table)) {
            continue;
        }
        if tables.last().is_none_or(|(name, _)| *name != table) {
            tables.push((table, vec![]));
        }
        if text || req.all_columns {
            tables.last_mut().unwrap().1.push(column);
        }
    }
    let mut result = SearchResult { tables_total: tables.len(), ..Default::default() };
    // case does not matter for "contains", as in the grid's filter
    let (needle, compare) = if req.exact { (req.needle.clone(), "=") } else { (format!("%{}%", like_escape(&req.needle)), "ILIKE") };
    for (i, (table, columns)) in tables.iter().enumerate() {
        if token.stopped() {
            result.cancelled = true;
            break;
        }
        if columns.is_empty() {
            result.skipped.push(format!("{table}: no {}column to search", if req.all_columns { "" } else { "text " }));
        } else {
            let tests: Vec<String> = columns.iter().map(|c| format!("{}::text {compare} $1::text", q(c))).collect();
            let each = tests.iter().map(|t| format!("count(*) FILTER (WHERE {t})")).collect::<Vec<_>>().join(", ");
            let sql = format!("SELECT count(*), {each} FROM {}.{} WHERE {}", q(schema), q(table), tests.join(" OR "));
            let client = b.reading().await.map_err(|e| e.0)?;
            token.watch(&client, b.config());
            let found = client.query_one(&sql, &[&needle]).await;
            token.release();
            // a cancel that comes late must not reach whoever uses this connection next
            if !token.stopped() {
                b.give_back(client).await;
            }
            match found {
                Ok(row) if row.get::<_, i64>(0) > 0 => result.hits.push(TableHit {
                    table: table.clone(),
                    rows: row.get::<_, i64>(0) as u64,
                    columns: columns.iter().enumerate().map(|(k, c)| (c.clone(), row.get::<_, i64>(k + 1) as u64)).filter(|(_, n)| *n > 0).collect(),
                }),
                Ok(_) => {}
                Err(_) if token.stopped() => {
                    result.cancelled = true;
                    break;
                }
                Err(e) => result.skipped.push(format!("{table}: {}", explain(e).0)),
            }
        }
        result.tables_scanned += 1;
        progress(i + 1, result.tables_total);
    }
    Ok(result)
}
