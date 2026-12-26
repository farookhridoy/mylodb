//! Views, functions, procedures, triggers, sequences, types and extensions: their entries in the browser, the script that recreates one, and how to drop it.
//! A function is listed with its argument types (`area(numeric, numeric)`), because several may share a name; a trigger with its table
//! (`audit ON orders`), because its name is unique only there.

use crate::backend::{explain, PgBackend, SYSTEM};
use crate::grid::q;
use myq_core::{BackendError, BackendResult, Kind, Node};

/// `name(argument types)` of the function `p`.
const SIGNATURE: &str = "p.proname::text || '(' || pg_catalog.pg_get_function_identity_arguments(p.oid) || ')'";

pub(crate) async fn nodes(b: &PgBackend, include_system: bool) -> BackendResult<Vec<Node>> {
    // functions that belong to an extension are the extension's business
    let routines = b
        .query(
            &format!("SELECT n.nspname::text, {SIGNATURE}, p.prokind = 'p' FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace WHERE p.prokind IN ('f','p') AND ($1 OR NOT {SYSTEM}) AND pg_catalog.has_schema_privilege(n.oid, 'USAGE') AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid = 'pg_catalog.pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e') ORDER BY 1, 2"),
            &[&include_system],
        )
        .await?;
    // no name: the function was dropped by someone else while the list was read
    let mut out: Vec<Node> = routines.iter().filter_map(|r| Some(Node { database: r.get(0), kind: if r.get(2) { Kind::Procedure } else { Kind::Function }, name: r.get::<_, Option<String>>(1)?, parent: None })).collect();
    let triggers = b
        .query(
            &format!("SELECT n.nspname::text, t.tgname::text, c.relname::text FROM pg_catalog.pg_trigger t JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE NOT t.tgisinternal AND ($1 OR NOT {SYSTEM}) AND pg_catalog.has_schema_privilege(n.oid, 'USAGE') ORDER BY 1, 2, 3"),
            &[&include_system],
        )
        .await?;
    out.extend(triggers.iter().map(|r| {
        let (name, table): (String, String) = (r.get(1), r.get(2));
        Node { database: r.get(0), kind: Kind::Trigger, name: format!("{name} ON {table}"), parent: Some(table) }
    }));
    // the sequence behind an identity column is part of the column; one made by `serial` is shown with the table it numbers
    let others = b
        .query(
            &format!("SELECT n.nspname::text, 's', c.relname::text, (SELECT t.relname::text FROM pg_catalog.pg_depend d JOIN pg_catalog.pg_class t ON t.oid = d.refobjid WHERE d.classid = 'pg_catalog.pg_class'::regclass AND d.objid = c.oid AND d.refclassid = 'pg_catalog.pg_class'::regclass AND d.deptype = 'a' LIMIT 1)
                 FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
                 WHERE c.relkind = 'S' AND ($1 OR NOT {SYSTEM}) AND pg_catalog.has_schema_privilege(n.oid, 'USAGE') AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid = 'pg_catalog.pg_class'::regclass AND d.objid = c.oid AND d.deptype IN ('e','i'))
                 UNION ALL
                 SELECT n.nspname::text, 't', t.typname::text, NULL FROM pg_catalog.pg_type t JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace
                 WHERE {OWN_TYPE} AND ($1 OR NOT {SYSTEM}) AND pg_catalog.has_schema_privilege(n.oid, 'USAGE') AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid = 'pg_catalog.pg_type'::regclass AND d.objid = t.oid AND d.deptype = 'e')
                 UNION ALL
                 SELECT n.nspname::text, 'x', e.extname::text, NULL FROM pg_catalog.pg_extension e JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace
                 WHERE ($1 OR NOT {SYSTEM}) AND pg_catalog.has_schema_privilege(n.oid, 'USAGE')
                 ORDER BY 1, 2, 3"),
            &[&include_system],
        )
        .await?;
    out.extend(others.iter().map(|r| {
        let kind = match r.get::<_, String>(1).as_str() {
            "s" => Kind::Sequence,
            "t" => Kind::Type,
            _ => Kind::Extension,
        };
        Node { database: r.get(0), kind, name: r.get(2), parent: r.get(3) }
    }));
    Ok(out)
}

/// Types people define: enums, domains, ranges and composite types (not the row type every table has).
const OWN_TYPE: &str = "(t.typtype IN ('e','d','r') OR (t.typtype = 'c' AND EXISTS (SELECT 1 FROM pg_catalog.pg_class k WHERE k.oid = t.typrelid AND k.relkind = 'c')))";

/// The trigger an entry stands for: (trigger, table). The whole label is matched on the server, because either name may itself
/// contain ` ON `.
async fn trigger(b: &PgBackend, schema: &str, label: &str) -> BackendResult<(u32, String, String)> {
    let rows = b
        .query("SELECT t.oid, t.tgname::text, c.relname::text FROM pg_catalog.pg_trigger t JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = $1 AND t.tgname::text || ' ON ' || c.relname::text = $2 AND NOT t.tgisinternal", &[&schema, &label])
        .await?;
    match rows.as_slice() {
        [r] => Ok((r.get(0), r.get(1), r.get(2))),
        [] => Err(missing(schema, label)),
        _ => Err(BackendError(format!("two triggers read as `{label}`; change this one with SQL"))),
    }
}

fn missing(schema: &str, name: &str) -> BackendError {
    BackendError(format!("{schema}.{name} was not found (it may have been changed or dropped; press Refresh)"))
}

/// A script that puts the object back as it is now.
pub async fn object_script(b: &PgBackend, kind: Kind, schema: &str, name: &str) -> BackendResult<String> {
    match kind {
        Kind::Function | Kind::Procedure => {
            let rows = b
                .query(&format!("SELECT pg_catalog.pg_get_functiondef(p.oid) FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname = $1 AND {SIGNATURE} = $2 AND p.prokind IN ('f','p')"), &[&schema, &name])
                .await?;
            let def: String = rows.first().ok_or_else(|| missing(schema, name))?.get(0);
            Ok(format!("{};\n", def.trim_end()))
        }
        Kind::Trigger => {
            let (oid, trigger, table) = trigger(b, schema, name).await?;
            let rows = b.query("SELECT pg_catalog.pg_get_triggerdef($1, true)", &[&oid]).await?;
            let def: String = rows.first().ok_or_else(|| missing(schema, name))?.get(0);
            Ok(format!("DROP TRIGGER IF EXISTS {} ON {}.{};\n{def};\n", q(&trigger), q(schema), q(&table)))
        }
        Kind::View => {
            let rows = b
                .query("SELECT c.relkind = 'm', pg_catalog.pg_get_viewdef(c.oid, true) FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind IN ('v','m')", &[&schema, &name])
                .await?;
            let row = rows.first().ok_or_else(|| missing(schema, name))?;
            let (materialized, body): (bool, String) = (row.get(0), row.get(1));
            let target = format!("{}.{}", q(schema), q(name));
            Ok(if materialized {
                format!("DROP MATERIALIZED VIEW IF EXISTS {target};\nCREATE MATERIALIZED VIEW {target} AS\n{}\n", body.trim_end())
            } else {
                format!("CREATE OR REPLACE VIEW {target} AS\n{}\n", body.trim_end())
            })
        }
        Kind::Sequence => sequence_script(b, schema, name).await,
        Kind::Type => type_script(b, schema, name).await,
        Kind::Extension => {
            let rows = b
                .query("SELECT e.extversion::text, a.default_version::text, COALESCE(a.comment, '') FROM pg_catalog.pg_extension e JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace LEFT JOIN pg_catalog.pg_available_extensions a ON a.name = e.extname WHERE n.nspname = $1 AND e.extname = $2", &[&schema, &name])
                .await?;
            let row = rows.first().ok_or_else(|| missing(schema, name))?;
            let (version, newest, about): (String, Option<String>, String) = (row.get(0), row.get(1), row.get(2));
            let mut out = if about.is_empty() { String::new() } else { format!("-- {}\n", one_line(&about)) };
            out += &format!("CREATE EXTENSION IF NOT EXISTS {} WITH SCHEMA {} VERSION {};\n", q(name), q(schema), lit(&version));
            if let Some(v) = newest.filter(|v| *v != version) {
                out += &format!("\n-- The server has version {}:\n-- ALTER EXTENSION {} UPDATE;\n", one_line(&v), one_line(&q(name)));
            }
            Ok(out)
        }
        other => Err(BackendError(format!("there is no script for a {other:?} here"))),
    }
}

/// The statement that drops a view, function, procedure or trigger. Nothing is dropped along with it (no CASCADE).
pub async fn drop_object_sql(b: &PgBackend, kind: Kind, schema: &str, name: &str) -> BackendResult<String> {
    Ok(match kind {
        // only a name the server itself reports is pasted into the statement
        Kind::Function | Kind::Procedure => {
            let rows = b
                .query(&format!("SELECT p.proname::text, pg_catalog.pg_get_function_identity_arguments(p.oid), p.prokind = 'p' FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace WHERE n.nspname = $1 AND {SIGNATURE} = $2 AND p.prokind IN ('f','p')"), &[&schema, &name])
                .await?;
            let row = rows.first().ok_or_else(|| missing(schema, name))?;
            let (function, arguments, procedure): (String, String, bool) = (row.get(0), row.get(1), row.get(2));
            format!("DROP {} {}.{}({arguments})", if procedure { "PROCEDURE" } else { "FUNCTION" }, q(schema), q(&function))
        }
        Kind::Trigger => {
            let (_, trigger, table) = trigger(b, schema, name).await?;
            format!("DROP TRIGGER {} ON {}.{}", q(&trigger), q(schema), q(&table))
        }
        Kind::View => {
            let rows = b.query("SELECT c.relkind = 'm' FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind IN ('v','m')", &[&schema, &name]).await?;
            let materialized: bool = rows.first().ok_or_else(|| missing(schema, name))?.get(0);
            format!("DROP {}VIEW {}.{}", if materialized { "MATERIALIZED " } else { "" }, q(schema), q(name))
        }
        Kind::Sequence | Kind::Type | Kind::Extension => {
            let (word, sql) = match kind {
                Kind::Sequence => ("SEQUENCE", "SELECT 'S' FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind = 'S'"),
                Kind::Type => ("TYPE", "SELECT t.typtype::text FROM pg_catalog.pg_type t JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace WHERE n.nspname = $1 AND t.typname = $2"),
                _ => ("EXTENSION", "SELECT 'x' FROM pg_catalog.pg_extension e JOIN pg_catalog.pg_namespace n ON n.oid = e.extnamespace WHERE n.nspname = $1 AND e.extname = $2"),
            };
            let rows = b.query(sql, &[&schema, &name]).await?;
            let found: String = rows.first().ok_or_else(|| missing(schema, name))?.get(0);
            match (word, found.as_str()) {
                ("EXTENSION", _) => format!("DROP EXTENSION {}", q(name)), // an extension's name has no schema
                ("TYPE", "d") => format!("DROP DOMAIN {}.{}", q(schema), q(name)),
                _ => format!("DROP {word} {}.{}", q(schema), q(name)),
            }
        }
        other => return Err(BackendError(format!("a {other:?} cannot be dropped here"))),
    })
}

fn lit(s: &str) -> String {
    use myq_core::Dialect;
    myq_core::Postgres.quote_string(s)
}

/// Text from the server inside a `--` comment: a line break in it would turn the rest into SQL.
fn one_line(s: &str) -> String {
    s.split(['\n', '\r']).collect::<Vec<_>>().join(" ")
}

async fn sequence_script(b: &PgBackend, schema: &str, name: &str) -> BackendResult<String> {
    let rows = b
        .query(
            "SELECT pg_catalog.format_type(s.seqtypid, NULL), s.seqincrement, s.seqmin, s.seqmax, s.seqstart, s.seqcache, s.seqcycle,
                CASE WHEN pg_catalog.has_sequence_privilege(c.oid, 'USAGE, SELECT') THEN pg_catalog.pg_sequence_last_value(c.oid) END,
                (SELECT pg_catalog.quote_ident(tn.nspname) || '.' || pg_catalog.quote_ident(t.relname) || '.' || pg_catalog.quote_ident(a.attname)
                 FROM pg_catalog.pg_depend d JOIN pg_catalog.pg_class t ON t.oid = d.refobjid JOIN pg_catalog.pg_namespace tn ON tn.oid = t.relnamespace
                 JOIN pg_catalog.pg_attribute a ON a.attrelid = t.oid AND a.attnum = d.refobjsubid
                 WHERE d.classid = 'pg_catalog.pg_class'::regclass AND d.objid = c.oid AND d.refclassid = 'pg_catalog.pg_class'::regclass AND d.deptype IN ('a','i') LIMIT 1)
             FROM pg_catalog.pg_sequence s JOIN pg_catalog.pg_class c ON c.oid = s.seqrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = $1 AND c.relname = $2",
            &[&schema, &name],
        )
        .await?;
    let r = rows.first().ok_or_else(|| missing(schema, name))?;
    let target = format!("{}.{}", q(schema), q(name));
    let (increment, min, max, start, cache, cycle): (i64, i64, i64, i64, i64, bool) = (r.get(1), r.get(2), r.get(3), r.get(4), r.get(5), r.get(6));
    let options = format!("AS {} INCREMENT BY {increment} MINVALUE {min} MAXVALUE {max} START WITH {start} CACHE {cache} {}CYCLE", r.get::<_, String>(0), if cycle { "" } else { "NO " });
    let mut out = format!("CREATE SEQUENCE IF NOT EXISTS {target}\n  {options};\n");
    if let Some(owner) = r.get::<_, Option<String>>(8) {
        out += &format!("ALTER SEQUENCE {target} OWNED BY {owner};\n");
    }
    // left as a comment: run later, it would hand out numbers that are already in use
    let next = match r.get::<_, Option<i64>>(7) {
        Some(last) => format!("-- Last number given out: {last}.\n"),
        None => String::new(),
    };
    out += &format!("\n{next}-- To change it:\n-- ALTER SEQUENCE {0} INCREMENT BY {increment};\n-- ALTER SEQUENCE {0} RESTART WITH {start};\n", one_line(&target));
    Ok(out)
}

async fn type_script(b: &PgBackend, schema: &str, name: &str) -> BackendResult<String> {
    let c = b.checkout().await?;
    let out = type_script_with(&c, schema, name).await;
    b.give_back(c).await;
    out
}

pub(crate) async fn type_script_with(c: &tokio_postgres::Client, schema: &str, name: &str) -> BackendResult<String> {
    let rows = c
        .query(&format!("SELECT t.oid, t.typtype::text, t.typrelid FROM pg_catalog.pg_type t JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace WHERE n.nspname = $1 AND t.typname = $2 AND {OWN_TYPE}"), &[&schema, &name])
        .await.map_err(explain)?;
    let r = rows.first().ok_or_else(|| missing(schema, name))?;
    let (oid, kind, relation): (u32, String, u32) = (r.get(0), r.get(1), r.get(2));
    let target = format!("{}.{}", q(schema), q(name));
    let comment = one_line(&target);
    let (create, change) = match kind.as_str() {
        "e" => {
            let rows = c.query("SELECT enumlabel::text FROM pg_catalog.pg_enum WHERE enumtypid = $1 ORDER BY enumsortorder", &[&oid]).await.map_err(explain)?;
            let labels: Vec<String> = rows.iter().map(|r| format!("  {}", lit(&r.get::<_, String>(0)))).collect();
            (format!("CREATE TYPE {target} AS ENUM (\n{}\n);", labels.join(",\n")), vec![format!("ALTER TYPE {comment} ADD VALUE 'new value';"), format!("ALTER TYPE {comment} RENAME VALUE 'old' TO 'new';")])
        }
        "d" => {
            let rows = c
                .query(
                    "SELECT pg_catalog.format_type(t.typbasetype, t.typtypmod), t.typnotnull, t.typdefault,
                        CASE WHEN t.typcollation <> 0 AND t.typcollation <> bt.typcollation THEN pg_catalog.quote_ident(cn.nspname) || '.' || pg_catalog.quote_ident(co.collname) END,
                        ARRAY(SELECT 'CONSTRAINT ' || pg_catalog.quote_ident(k.conname) || ' ' || pg_catalog.pg_get_constraintdef(k.oid) FROM pg_catalog.pg_constraint k WHERE k.contypid = t.oid AND k.contype = 'c' ORDER BY k.conname)
                     FROM pg_catalog.pg_type t JOIN pg_catalog.pg_type bt ON bt.oid = t.typbasetype LEFT JOIN pg_catalog.pg_collation co ON co.oid = t.typcollation LEFT JOIN pg_catalog.pg_namespace cn ON cn.oid = co.collnamespace WHERE t.oid = $1",
                    &[&oid],
                )
                .await.map_err(explain)?;
            let r = rows.first().ok_or_else(|| missing(schema, name))?;
            let mut out = format!("CREATE DOMAIN {target} AS {}", r.get::<_, String>(0));
            if let Some(c) = r.get::<_, Option<String>>(3) {
                out += &format!(" COLLATE {c}");
            }
            if let Some(d) = r.get::<_, Option<String>>(2) {
                out += &format!("\n  DEFAULT {d}");
            }
            if r.get(1) {
                out += "\n  NOT NULL";
            }
            for check in r.get::<_, Vec<String>>(4) {
                out += &format!("\n  {check}");
            }
            (out + ";", vec![format!("ALTER DOMAIN {comment} ADD CHECK (VALUE IS NOT NULL);")])
        }
        "c" => {
            let rows = c
                .query("SELECT a.attname::text, pg_catalog.format_type(a.atttypid, a.atttypmod), CASE WHEN a.attcollation <> 0 AND a.attcollation <> t.typcollation THEN pg_catalog.quote_ident(cn.nspname) || '.' || pg_catalog.quote_ident(co.collname) END FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_type t ON t.oid = a.atttypid LEFT JOIN pg_catalog.pg_collation co ON co.oid = a.attcollation LEFT JOIN pg_catalog.pg_namespace cn ON cn.oid = co.collnamespace WHERE a.attrelid = $1 AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum", &[&relation])
                .await.map_err(explain)?;
            let fields: Vec<String> = rows.iter().map(|r| format!("  {} {}{}", q(r.get(0)), r.get::<_, String>(1), r.get::<_, Option<String>>(2).map(|c| format!(" COLLATE {c}")).unwrap_or_default())).collect();
            (format!("CREATE TYPE {target} AS (\n{}\n);", fields.join(",\n")), vec![format!("ALTER TYPE {comment} ADD ATTRIBUTE new_field text;")])
        }
        _ => {
            let rows = c
                .query(
                    "SELECT pg_catalog.format_type(r.rngsubtype, NULL),
                        CASE WHEN NOT o.opcdefault THEN pg_catalog.quote_ident(opn.nspname) || '.' || pg_catalog.quote_ident(o.opcname) END,
                        CASE WHEN r.rngcollation <> 0 AND r.rngcollation <> st.typcollation THEN pg_catalog.quote_ident(cn.nspname) || '.' || pg_catalog.quote_ident(co.collname) END,
                        CASE WHEN r.rngsubdiff <> 0 THEN r.rngsubdiff::regproc::text END, CASE WHEN r.rngcanonical <> 0 THEN r.rngcanonical::regproc::text END
                     FROM pg_catalog.pg_range r JOIN pg_catalog.pg_type st ON st.oid = r.rngsubtype JOIN pg_catalog.pg_opclass o ON o.oid = r.rngsubopc JOIN pg_catalog.pg_namespace opn ON opn.oid = o.opcnamespace
                     LEFT JOIN pg_catalog.pg_collation co ON co.oid = r.rngcollation LEFT JOIN pg_catalog.pg_namespace cn ON cn.oid = co.collnamespace WHERE r.rngtypid = $1",
                    &[&oid],
                )
                .await.map_err(explain)?;
            let r = rows.first().ok_or_else(|| missing(schema, name))?;
            let mut options = vec![format!("SUBTYPE = {}", r.get::<_, String>(0))];
            for (i, word) in [(1, "SUBTYPE_OPCLASS"), (2, "COLLATION"), (3, "SUBTYPE_DIFF")] {
                options.extend(r.get::<_, Option<String>>(i).map(|v| format!("{word} = {v}")));
            }
            let mut out = format!("CREATE TYPE {target} AS RANGE (\n  {}\n);", options.join(",\n  "));
            if let Some(f) = r.get::<_, Option<String>>(4) {
                out += &format!("\n-- It also has the canonical function {}, which can only be written once the type exists.", one_line(&f));
            }
            (out, vec![])
        }
    };
    let change = if change.is_empty() { String::new() } else { format!("\n-- To change it:\n{}", change.iter().map(|c| format!("-- {c}\n")).collect::<String>()) };
    Ok(format!("{create}\n{change}"))
}

/// The statement that fills a materialized view again. With a unique index over whole columns people can go on reading the old rows
/// meanwhile (`CONCURRENTLY`); without one the view is locked until it is done.
pub async fn refresh_view_sql(b: &PgBackend, schema: &str, name: &str) -> BackendResult<String> {
    let rows = b
        .query("SELECT c.relispopulated AND EXISTS (SELECT 1 FROM pg_catalog.pg_index i WHERE i.indrelid = c.oid AND i.indisunique AND i.indisvalid AND i.indimmediate AND i.indpred IS NULL AND i.indexprs IS NULL) FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind = 'm'", &[&schema, &name])
        .await?;
    let concurrently: bool = rows.first().ok_or_else(|| missing(schema, name))?.get(0);
    Ok(format!("REFRESH MATERIALIZED VIEW {}{}.{}", if concurrently { "CONCURRENTLY " } else { "" }, q(schema), q(name)))
}

/// Which of `names` are materialized views: they are dropped with a statement of their own.
pub async fn materialized_views(b: &PgBackend, schema: &str, names: &[String]) -> BackendResult<Vec<String>> {
    let rows = b.query("SELECT c.relname::text FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = $1 AND c.relname = ANY($2) AND c.relkind = 'm'", &[&schema, &names]).await?;
    Ok(rows.iter().map(|r| r.get(0)).collect())
}
