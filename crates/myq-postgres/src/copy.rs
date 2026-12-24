//! Copy a schema into another database, or under another name: `pg_dump` writes it and `psql` runs it, in one transaction.
//!
//! A dump names its schema in every statement, and rewriting names in SQL text is guesswork. Instead the dump runs as it is, and the
//! server renames the schema afterwards, inside the same transaction. A schema of the original name that is already there steps aside
//! for that moment; nobody else sees any of it, and any error undoes everything.

use crate::backend::PgBackend;
use crate::dump::{dump, run_scripts, DumpContent, DumpOptions};
use crate::grid::q;
use std::io::{BufRead, Write};
use std::path::Path;
use std::sync::atomic::AtomicBool;

#[derive(Debug)]
pub struct CopiedSchema {
    pub tables: u64,
    pub rows: u64,
    pub warnings: Vec<String>,
}

/// Copy a plain dump without its `CREATE SCHEMA` (the schema is made separately), counting what is in it.
fn prepare(from: &Path, to: &Path) -> std::io::Result<(u64, u64)> {
    let mut input = std::io::BufReader::with_capacity(1 << 20, std::fs::File::open(from)?);
    let mut out = std::io::BufWriter::with_capacity(1 << 20, std::fs::File::create(to)?);
    let (mut tables, mut rows, mut in_rows, mut in_objects) = (0, 0, false, false);
    let mut line = Vec::new();
    while input.read_until(b'\n', &mut line)? > 0 {
        if in_rows {
            if line.starts_with(b"\\.") {
                in_rows = false;
            } else {
                rows += 1;
            }
        } else if line.starts_with(b"COPY ") && line.trim_ascii_end().ends_with(b"FROM stdin;") {
            in_rows = true;
        } else if line.starts_with(b"CREATE SCHEMA ") && !in_objects {
            // only the dump's own, which comes before every object
            in_objects = true;
            line.clear();
            continue;
        } else if line.starts_with(b"CREATE ") {
            in_objects = true;
            tables += u64::from(line.starts_with(b"CREATE TABLE ") || line.starts_with(b"CREATE UNLOGGED TABLE "));
        }
        out.write_all(&line)?;
        line.clear();
    }
    out.flush()?;
    Ok((tables, rows))
}

/// What a schema holds that does not belong to an extension; `None` when there is no such schema.
async fn contents(b: &PgBackend, schema: &str) -> Result<Option<i64>, String> {
    let rows = b
        .query(
            "SELECT (SELECT count(*) FROM (
                SELECT 'pg_class'::regclass::oid AS class, oid FROM pg_catalog.pg_class WHERE relnamespace = n.oid
                UNION ALL SELECT 'pg_proc'::regclass::oid, oid FROM pg_catalog.pg_proc WHERE pronamespace = n.oid
                UNION ALL SELECT 'pg_type'::regclass::oid, oid FROM pg_catalog.pg_type WHERE typnamespace = n.oid AND typrelid = 0 AND typcategory <> 'A') o
             WHERE NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid = o.class AND d.objid = o.oid AND d.deptype = 'e'))
             FROM pg_catalog.pg_namespace n WHERE n.nspname = $1",
            &[&schema],
        )
        .await
        .map_err(|e| e.0)?;
    Ok(rows.first().map(|r| r.get(0)))
}

/// Copy `source` of one connection to `target` of another (or the same). The target must not exist, or be empty. `work` is an empty
/// folder for the dump; the caller removes it.
#[allow(clippy::too_many_arguments)]
pub async fn copy_schema(from: &PgBackend, source: &str, into: &PgBackend, target: &str, with_data: bool, work: &Path, cancel: &AtomicBool, line: &mut (dyn FnMut(&str) + Send)) -> Result<CopiedSchema, String> {
    if into.read_only() {
        return Err("the target connection is read-only".into());
    }
    if target.starts_with("pg_") || target == "information_schema" {
        return Err(format!("{target} is a name PostgreSQL keeps for itself"));
    }
    if contents(from, source).await?.is_none() {
        return Err(format!("the schema {source} does not exist"));
    }
    let there = contents(into, target).await?;
    if there.is_some_and(|n| n > 0) {
        return Err(format!("The schema {target} already exists there and is not empty. Choose another name, or drop it first on the Schemas page."));
    }
    let options = DumpOptions { schemas: vec![source.into()], content: if with_data { DumpContent::All } else { DumpContent::Structure }, no_owner: true, ..Default::default() };
    let raw = work.join("dump.sql");
    dump(from, &options, &raw, cancel, line).await?;
    let body = work.join("schema.sql");
    let (tables, rows) = {
        let (raw, body) = (raw.clone(), body.clone());
        tokio::task::spawn_blocking(move || {
            let counted = prepare(&raw, &body);
            let _ = std::fs::remove_file(&raw);
            counted
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| format!("the dump could not be read: {e}"))?
    };

    let renamed = source != target;
    let aside = format!("mylodb_aside_{}", std::process::id());
    let steps_aside = renamed && contents(into, source).await?.is_some();
    let rename = |a: &str, b: &str| format!("ALTER SCHEMA {} RENAME TO {};\n", q(a), q(b));
    let (mut before, mut after) = (String::new(), String::new());
    if steps_aside {
        before.push_str(&rename(source, &aside));
    }
    match there {
        None => before.push_str(&format!("CREATE SCHEMA {};\n", q(source))),
        Some(_) if renamed => before.push_str(&rename(target, source)),
        Some(_) => {}
    }
    if renamed {
        after.push_str(&rename(source, target));
    }
    if steps_aside {
        after.push_str(&rename(&aside, source));
    }
    let (first, last) = (work.join("before.sql"), work.join("after.sql"));
    std::fs::write(&first, before).and_then(|_| std::fs::write(&last, after)).map_err(|e| e.to_string())?;
    let mut warnings = run_scripts(into, &[&first, &body, &last], cancel, line).await?;
    if renamed {
        let named = into
            .query("SELECT p.proname::text FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname = $1 AND strpos(p.prosrc, $2) > 0 ORDER BY 1", &[&target, &format!("{source}.")])
            .await
            .map_err(|e| e.0)?;
        if !named.is_empty() {
            let names: Vec<String> = named.iter().map(|r| r.get(0)).collect();
            warnings.push(format!("These functions name the schema {source} in their text and still use it: {}.", names.join(", ")));
        }
    }
    Ok(CopiedSchema { tables, rows, warnings })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_dumps_own_create_schema_is_left_out() {
        let dir = std::env::temp_dir().join(format!("mylodb_prepare_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (a, b) = (dir.join("a.sql"), dir.join("b.sql"));
        std::fs::write(&a, "SET x = 1;\nCREATE SCHEMA shop;\nCREATE TABLE shop.t (a text);\nCOPY shop.t (a) FROM stdin;\nCREATE SCHEMA shop;\nCREATE TABLE no\n\\.\nSELECT 1;\n").unwrap();
        assert_eq!(prepare(&a, &b).unwrap(), (1, 2));
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "SET x = 1;\nCREATE TABLE shop.t (a text);\nCOPY shop.t (a) FROM stdin;\nCREATE SCHEMA shop;\nCREATE TABLE no\n\\.\nSELECT 1;\n");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
