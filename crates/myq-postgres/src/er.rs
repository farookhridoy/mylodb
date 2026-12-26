//! The tables and foreign keys of a schema, for the ER diagram and the query builder's joins.

use crate::backend::PgBackend;
use myq_driver::{ErColumn, ErModel, ErRelation, ErTable};

pub async fn er_model(b: &PgBackend, schema: &str) -> Result<ErModel, String> {
    let rows = b
        .query(
            "SELECT c.relname::text, a.attname::text, pg_catalog.format_type(a.atttypid, a.atttypmod), a.attnotnull,
                EXISTS (SELECT 1 FROM pg_catalog.pg_index i WHERE i.indrelid = c.oid AND i.indisprimary AND a.attnum = ANY(i.indkey))
             FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace JOIN pg_catalog.pg_attribute a ON a.attrelid = c.oid
             WHERE n.nspname = $1 AND c.relkind IN ('r', 'p') AND NOT c.relispartition AND a.attnum > 0 AND NOT a.attisdropped ORDER BY c.relname, a.attnum",
            &[&schema],
        )
        .await
        .map_err(|e| e.0)?;
    let mut tables: Vec<ErTable> = Vec::new();
    for r in &rows {
        let table: String = r.get(0);
        let column = ErColumn { name: r.get(1), column_type: r.get(2), nullable: !r.get::<_, bool>(3), primary: r.get(4) };
        match tables.last_mut() {
            Some(last) if last.name == table => last.columns.push(column),
            _ => tables.push(ErTable { name: table, columns: vec![column] }),
        }
    }
    let rows = b
        .query(
            "SELECT k.conname::text, c.relname::text, rn.nspname::text, r.relname::text,
                ARRAY(SELECT a.attname::text FROM unnest(k.conkey) WITH ORDINALITY u(num, ord) JOIN pg_catalog.pg_attribute a ON a.attrelid = k.conrelid AND a.attnum = u.num ORDER BY u.ord),
                ARRAY(SELECT a.attname::text FROM unnest(k.confkey) WITH ORDINALITY u(num, ord) JOIN pg_catalog.pg_attribute a ON a.attrelid = k.confrelid AND a.attnum = u.num ORDER BY u.ord),
                k.confdeltype::text, k.confupdtype::text
             FROM pg_catalog.pg_constraint k JOIN pg_catalog.pg_class c ON c.oid = k.conrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
             JOIN pg_catalog.pg_class r ON r.oid = k.confrelid JOIN pg_catalog.pg_namespace rn ON rn.oid = r.relnamespace
             WHERE k.contype = 'f' AND n.nspname = $1 AND NOT c.relispartition AND NOT r.relispartition ORDER BY c.relname, k.conname",
            &[&schema],
        )
        .await
        .map_err(|e| e.0)?;
    let rule = |code: String| crate::designer::action(&code).sql().to_string();
    let relations = rows
        .iter()
        .map(|r| ErRelation { name: r.get(0), table: r.get(1), ref_schema: r.get(2), ref_table: r.get(3), columns: r.get(4), ref_columns: r.get(5), on_delete: rule(r.get(6)), on_update: rule(r.get(7)) })
        .collect();
    Ok(ErModel { tables, relations })
}
