//! Schema compare: the tables of two schemas, which may be in different databases, and the statements that make one match the other.

use crate::backend::{explain, PgBackend};
use crate::designer::{ddl_statements, foreign_key_sql, read_def};
use crate::grid::q;
use myq_schema::compare::{compare_with, ChangeKind, SchemaDiff, TableSql};
use myq_schema::ddl::{ForeignKeyDef, TableDef};

struct Tables<'a>(&'a str);

impl TableSql for Tables<'_> {
    fn create(&self, table: &TableDef) -> Result<Vec<String>, String> {
        ddl_statements(self.0, None, table).map_err(|e| e.join("; "))
    }

    fn add_foreign_key(&self, table: &str, key: &ForeignKeyDef) -> String {
        format!("ALTER TABLE {}.{} ADD {}", q(self.0), q(table), foreign_key_sql(self.0, key))
    }

    fn alter(&self, current: &TableDef, wanted: &TableDef) -> Result<Vec<String>, String> {
        ddl_statements(self.0, Some(current), wanted).map_err(|e| e.join("; "))
    }

    fn drop(&self, table: &str) -> String {
        format!("DROP TABLE {}.{}", q(self.0), q(table))
    }
}

struct Side {
    tables: Vec<TableDef>,
    warnings: Vec<String>,
    /// Types made in this schema, and those of them that its tables use.
    types: Vec<String>,
    used: Vec<String>,
}

async fn read(b: &PgBackend, schema: &str) -> Result<Side, String> {
    // with the schema first in the search path the server writes names of its own objects without it, so that they compare equal
    let c = b.with_schema(schema).reading().await.map_err(|e| e.0)?;
    let out = async {
        let rows = c
            .query(
                "SELECT c.relname::text, (SELECT count(*) FROM pg_catalog.pg_constraint k WHERE k.conrelid = c.oid AND k.contype = 'c'), c.relkind = 'p'
                 FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                 WHERE n.nspname = $1 AND c.relkind IN ('r', 'p') AND NOT c.relispartition ORDER BY 1",
                &[&schema],
            )
            .await
            .map_err(|e| explain(e).0)?;
        let (mut tables, mut warnings) = (Vec::new(), Vec::new());
        for r in &rows {
            let (name, checks, partitioned): (String, i64, bool) = (r.get(0), r.get(1), r.get(2));
            let (def, notes) = read_def(&c, schema, &name).await?;
            warnings.extend(notes.into_iter().filter(|_| !partitioned).map(|w| format!("{schema}.{name}: {w}")));
            if partitioned {
                warnings.push(format!("{schema}.{name}: how it is partitioned, and its partitions, are not compared"));
            }
            if checks > 0 {
                warnings.push(format!("{schema}.{name}: its {checks} check constraint(s) are not compared"));
            }
            tables.push(def);
        }
        let rows = c
            .query(
                "SELECT t.typname::text, EXISTS (SELECT 1 FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_class r ON r.oid = a.attrelid
                        WHERE r.relnamespace = n.oid AND r.relkind IN ('r', 'p') AND a.attnum > 0 AND NOT a.attisdropped AND a.atttypid IN (t.oid, t.typarray))
                 FROM pg_catalog.pg_type t JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace
                 WHERE n.nspname = $1 AND t.typcategory <> 'A' AND (t.typrelid = 0 OR EXISTS (SELECT 1 FROM pg_catalog.pg_class k WHERE k.oid = t.typrelid AND k.relkind = 'c'))",
                &[&schema],
            )
            .await
            .map_err(|e| explain(e).0)?;
        let types = rows.iter().map(|r| r.get(0)).collect();
        let used = rows.iter().filter(|r| r.get(1)).map(|r| r.get(0)).collect();
        Ok(Side { tables, warnings, types, used })
    }
    .await;
    b.give_back(c).await;
    out
}

/// What has to change in `target_schema` for its tables to match `source_schema`, and what could not be compared.
pub async fn compare_schemas(source: &PgBackend, source_schema: &str, target: &PgBackend, target_schema: &str) -> Result<(SchemaDiff, Vec<String>), String> {
    let (s, t) = (read(source, source_schema).await?, read(target, target_schema).await?);
    let mut diff = compare_with(&s.tables, source_schema, &t.tables, target_schema, &Tables(target_schema))?;
    for c in diff.changes.iter_mut().filter(|c| c.kind != ChangeKind::Removed) {
        // types and functions are written without their schema: they are looked up in the target's
        c.statements.insert(0, format!("SET LOCAL search_path TO {}, public", q(target_schema)));
    }
    let mut warnings: Vec<String> = s.used.iter().filter(|u| !t.types.contains(u)).map(|u| format!("the type {} is not in {target_schema}: create it there before you apply changes that use it", q(u))).collect();
    let mut notes = [s.warnings, t.warnings].concat();
    notes.sort();
    notes.dedup();
    warnings.extend(notes);
    Ok((diff, warnings))
}
