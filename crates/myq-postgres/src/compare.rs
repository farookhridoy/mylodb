//! Schema compare: the tables of two schemas and what is built around them, which may be in different databases, and the statements that make one match the other.

use crate::backend::{explain, PgBackend};
use crate::compare_objects::{self, Object};
use crate::designer::{ddl_statements, foreign_key_sql, read_def};
use crate::grid::q;
use myq_schema::compare::{compare_with, ChangeKind, SchemaDiff, TableSql};
use myq_schema::ddl::{ForeignKeyDef, TableDef};
use std::collections::HashSet;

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
    objects: Vec<Object>,
}

async fn read(b: &PgBackend, schema: &str) -> Result<Side, String> {
    // with the schema first in the search path the server writes names of its own objects without it, so that they compare equal
    let c = b.with_schema(schema).reading().await.map_err(|e| e.0)?;
    let out = async {
        let rows = c
            .query(
                "SELECT c.relname::text, c.relkind = 'p'
                 FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                 WHERE n.nspname = $1 AND c.relkind IN ('r', 'p') AND NOT c.relispartition ORDER BY 1",
                &[&schema],
            )
            .await
            .map_err(|e| explain(e).0)?;
        let (mut tables, mut warnings) = (Vec::new(), Vec::new());
        for r in &rows {
            let (name, partitioned): (String, bool) = (r.get(0), r.get(1));
            let (def, notes) = read_def(&c, schema, &name).await?;
            warnings.extend(notes.into_iter().filter(|_| !partitioned).map(|w| format!("{schema}.{name}: {w}")));
            if partitioned {
                warnings.push(format!("{schema}.{name}: how it is partitioned, and its partitions, are not compared"));
            }
            tables.push(def);
        }
        let (objects, notes) = compare_objects::read(&c, schema).await?;
        warnings.extend(notes);
        Ok(Side { tables, warnings, objects })
    }
    .await;
    b.give_back(c).await;
    out
}

/// What has to change in `target_schema` for its tables and the objects around them to match `source_schema`, and what could not be compared.
pub async fn compare_schemas(source: &PgBackend, source_schema: &str, target: &PgBackend, target_schema: &str) -> Result<(SchemaDiff, Vec<String>), String> {
    let (s, t) = (read(source, source_schema).await?, read(target, target_schema).await?);
    let mut diff = compare_with(&s.tables, source_schema, &t.tables, target_schema, &Tables(target_schema))?;
    for c in diff.changes.iter_mut().filter(|c| c.kind != ChangeKind::Removed) {
        // types and functions are written without their schema: they are looked up in the target's
        c.statements.insert(0, format!("SET LOCAL search_path TO {}, public", q(target_schema)));
    }
    let names = |kind| diff.changes.iter().filter(|c| c.kind == kind).map(|c| c.table.clone()).collect::<HashSet<String>>();
    let (new, gone) = (names(ChangeKind::Added), names(ChangeKind::Removed));
    let (objects, same, mut warnings) = compare_objects::compare(&s.objects, &t.objects, target_schema, &gone);
    diff.identical_objects = same;
    for mut o in objects {
        // the check constraints of a new table are part of making it
        let home = o.table.split('.').next().unwrap_or("").to_string();
        if o.object.as_deref() == Some("check constraint") && o.kind == ChangeKind::Added && new.contains(&home) {
            if let Some(t) = diff.changes.iter_mut().find(|c| c.object.is_none() && c.table == home) {
                t.deferred.append(&mut o.statements);
                continue;
            }
        }
        diff.changes.push(o);
    }
    let mut notes = [s.warnings, t.warnings].concat();
    notes.sort();
    notes.dedup();
    warnings.extend(notes);
    Ok((diff, warnings))
}
