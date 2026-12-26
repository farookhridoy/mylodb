//! "Where is this used?": what refers to a table, a view or one of its columns. PostgreSQL records most of it, so views, keys, triggers,
//! policies and indexes come from its own dependency list. The body of a function is only text to the server: it is searched by name.

use crate::backend::{PgBackend, SYSTEM};
use myq_admin::{filter_definitions, first_mention, Usage};
use myq_core::{BackendError, BackendResult};

/// The line of a definition that names what was asked for, or its first line.
fn line_of(text: &str, table: &str, column: Option<&str>) -> String {
    column
        .and_then(|c| first_mention(text, c))
        .or_else(|| first_mention(text, table))
        .unwrap_or_else(|| text.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").chars().take(140).collect())
}

pub async fn find_usages(b: &PgBackend, schema: &str, table: &str, column: Option<&str>) -> BackendResult<Vec<Usage>> {
    let found = b
        .query(
            "SELECT c.oid, c.reltype, COALESCE((SELECT a.attnum FROM pg_catalog.pg_attribute a WHERE a.attrelid = c.oid AND a.attname = $3 AND NOT a.attisdropped), 0)::int4
             FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind IN ('r','p','f','v','m')",
            &[&schema, &table, &column.unwrap_or("")],
        )
        .await?;
    let Some(r) = found.first() else { return Err(BackendError(format!("{schema}.{table} was not found (press Refresh)"))) };
    // 0 stands for the whole table
    let (oid, row_type, col): (u32, u32, i32) = (r.get(0), r.get(1), r.get(2));
    if column.is_some() && col == 0 {
        return Err(BackendError(format!("{table} has no column {} (press Refresh)", column.unwrap_or(""))));
    }
    let mut out: Vec<Usage> = Vec::new();

    let keys = b
        .query(
            "SELECT k.confrelid = $1, n.nspname::text, c.relname::text, k.conname::text, r.relname::text,
                ARRAY(SELECT a.attname::text FROM unnest(k.conkey) WITH ORDINALITY u(num, ord) JOIN pg_catalog.pg_attribute a ON a.attrelid = k.conrelid AND a.attnum = u.num ORDER BY u.ord),
                ARRAY(SELECT a.attname::text FROM unnest(k.confkey) WITH ORDINALITY u(num, ord) JOIN pg_catalog.pg_attribute a ON a.attrelid = k.confrelid AND a.attnum = u.num ORDER BY u.ord)
             FROM pg_catalog.pg_constraint k JOIN pg_catalog.pg_class c ON c.oid = k.conrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace JOIN pg_catalog.pg_class r ON r.oid = k.confrelid
             WHERE k.contype = 'f' AND k.conparentid = 0 AND ((k.confrelid = $1 AND ($2 = 0 OR $2 = ANY(k.confkey::int4[]))) OR (k.conrelid = $1 AND ($2 = 0 OR $2 = ANY(k.conkey::int4[]))))
             ORDER BY 1 DESC, 2, 3, 4",
            &[&oid, &col],
        )
        .await?;
    for r in &keys {
        let (points_here, from, to): (bool, String, String) = (r.get(0), r.get(2), r.get(4));
        let list = |i: usize| r.get::<_, Vec<String>>(i).join(", ");
        out.push(Usage {
            kind: if points_here { "foreign key (points here)" } else { "foreign key (from here)" }.into(),
            db: r.get(1),
            name: format!("{from}.{}", r.get::<_, String>(3)),
            detail: format!("{from}.{} → {to}.{}", list(5), list(6)),
        });
    }

    // the rest comes as (kind, schema, name, definition)
    let views = b
        .query(
            "SELECT DISTINCT CASE c.relkind WHEN 'v' THEN 'view' WHEN 'm' THEN 'materialized view' ELSE 'rule' END, n.nspname::text, CASE WHEN c.relkind IN ('v','m') THEN c.relname::text ELSE c.relname::text || '.' || w.rulename::text END,
                CASE WHEN c.relkind IN ('v','m') THEN pg_catalog.pg_get_viewdef(c.oid, true) ELSE pg_catalog.pg_get_ruledef(w.oid, true) END
             FROM pg_catalog.pg_depend d JOIN pg_catalog.pg_rewrite w ON w.oid = d.objid JOIN pg_catalog.pg_class c ON c.oid = w.ev_class JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
             WHERE d.classid = 'pg_catalog.pg_rewrite'::regclass AND d.refclassid = 'pg_catalog.pg_class'::regclass AND d.refobjid = $1 AND ($2 = 0 OR d.refobjsubid = $2) AND (c.oid <> $1 OR c.relkind NOT IN ('v','m'))
             ORDER BY 1, 2, 3",
            &[&oid, &col],
        )
        .await?;
    // on the table itself; with a column, those that name it, or whose function does (NEW.column)
    let triggers = b
        .query(
            "SELECT 'trigger', n.nspname::text, t.tgname::text, pg_catalog.pg_get_triggerdef(t.oid, true), COALESCE(p.prosrc, ''), p.proname::text,
                ($2 = 0 OR $2 = ANY(t.tgattr::int2[]::int4[]) OR EXISTS (SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid = 'pg_catalog.pg_trigger'::regclass AND d.objid = t.oid AND d.refclassid = 'pg_catalog.pg_class'::regclass AND d.refobjid = $1 AND d.refobjsubid = $2))
             FROM pg_catalog.pg_trigger t JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace JOIN pg_catalog.pg_proc p ON p.oid = t.tgfoid
             WHERE t.tgrelid = $1 AND NOT t.tgisinternal ORDER BY 3",
            &[&oid, &col],
        )
        .await?;
    let others = b
        .query(
            "SELECT DISTINCT 'policy', n.nspname::text, c.relname::text || '.' || p.polname::text, concat_ws(' ', 'USING (' || pg_catalog.pg_get_expr(p.polqual, p.polrelid) || ')', 'WITH CHECK (' || pg_catalog.pg_get_expr(p.polwithcheck, p.polrelid) || ')')
             FROM pg_catalog.pg_policy p JOIN pg_catalog.pg_class c ON c.oid = p.polrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
             WHERE ($2 = 0 AND p.polrelid = $1) OR EXISTS (SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid = 'pg_catalog.pg_policy'::regclass AND d.objid = p.oid AND d.refclassid = 'pg_catalog.pg_class'::regclass AND d.refobjid = $1 AND ($2 = 0 OR d.refobjsubid = $2))
             UNION ALL
             SELECT CASE WHEN c.relispartition THEN 'partition' ELSE 'child table' END, n.nspname::text, c.relname::text, COALESCE(pg_catalog.pg_get_expr(c.relpartbound, c.oid), 'inherits its columns')
             FROM pg_catalog.pg_inherits i JOIN pg_catalog.pg_class c ON c.oid = i.inhrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE i.inhparent = $1 AND $2 = 0
             UNION ALL
             SELECT 'index', n.nspname::text, x.relname::text, pg_catalog.pg_get_indexdef(i.indexrelid)
             FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class x ON x.oid = i.indexrelid JOIN pg_catalog.pg_namespace n ON n.oid = x.relnamespace
             WHERE i.indrelid = $1 AND $2 <> 0 AND ($2 = ANY(i.indkey::int2[]::int4[]) OR EXISTS (SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid = 'pg_catalog.pg_class'::regclass AND d.objid = i.indexrelid AND d.refobjid = $1 AND d.refobjsubid = $2))
             UNION ALL
             SELECT 'check constraint', n.nspname::text, k.conname::text, pg_catalog.pg_get_constraintdef(k.oid)
             FROM pg_catalog.pg_constraint k JOIN pg_catalog.pg_namespace n ON n.oid = k.connamespace WHERE k.conrelid = $1 AND k.contype = 'c' AND $2 <> 0 AND $2 = ANY(k.conkey::int4[])
             UNION ALL
             SELECT DISTINCT 'generated column', n.nspname::text, c.relname::text || '.' || a.attname::text, pg_catalog.pg_get_expr(f.adbin, f.adrelid)
             FROM pg_catalog.pg_depend d JOIN pg_catalog.pg_attrdef f ON (d.classid = 'pg_catalog.pg_attrdef'::regclass AND f.oid = d.objid)
                OR (d.classid = 'pg_catalog.pg_class'::regclass AND f.adrelid = d.objid AND f.adnum = d.objsubid) -- as recorded before version 15
             JOIN pg_catalog.pg_class c ON c.oid = f.adrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace JOIN pg_catalog.pg_attribute a ON a.attrelid = f.adrelid AND a.attnum = f.adnum
             WHERE d.refclassid = 'pg_catalog.pg_class'::regclass AND d.refobjid = $1 AND $2 <> 0 AND d.refobjsubid = $2 AND f.adnum <> $2 AND a.attgenerated <> ''
             ORDER BY 1, 2, 3",
            &[&oid, &col],
        )
        .await?;
    let named = |r: &tokio_postgres::Row| Usage { kind: r.get(0), db: r.get(1), name: r.get(2), detail: line_of(&r.get::<_, Option<String>>(3).unwrap_or_default(), table, column) };
    out.extend(views.iter().map(named));
    for r in &triggers {
        let (body, function, direct): (String, String, bool) = (r.get(4), r.get(5), r.get(6));
        let usage = named(r);
        if direct {
            out.push(usage);
        } else if let Some(line) = column.and_then(|c| first_mention(&body, c)) {
            out.push(Usage { detail: format!("{function}: {line}"), ..usage });
        }
    }
    out.extend(others.iter().map(named));

    // functions: `known` when the server itself has recorded the use (a body in standard SQL, or the table's row type as an argument)
    let functions = b
        .query(
            &format!(
                "SELECT CASE p.prokind WHEN 'p' THEN 'procedure' ELSE 'function' END, n.nspname::text, p.proname::text || '(' || pg_catalog.pg_get_function_identity_arguments(p.oid) || ')', pg_catalog.pg_get_functiondef(p.oid), known.yes, p.prosrc
                 FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
                 CROSS JOIN LATERAL (SELECT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid = 'pg_catalog.pg_proc'::regclass AND d.objid = p.oid
                     AND ((d.refclassid = 'pg_catalog.pg_class'::regclass AND d.refobjid = $1 AND ($2 = 0 OR d.refobjsubid = $2)) OR ($2 = 0 AND d.refclassid = 'pg_catalog.pg_type'::regclass AND d.refobjid = $3))) AS yes) known
                 WHERE p.prokind IN ('f','p') AND NOT {SYSTEM} AND (known.yes OR pg_catalog.strpos(pg_catalog.lower(p.prosrc), pg_catalog.lower($4)) > 0)
                   AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid = 'pg_catalog.pg_proc'::regclass AND d.objid = p.oid AND d.deptype = 'e')
                 ORDER BY 1, 2, 3 LIMIT 500"
            ),
            &[&oid, &col, &row_type, &table],
        )
        .await?;
    for r in &functions {
        // no text: dropped by someone else meanwhile
        let (Some(name), Some(text)) = (r.get::<_, Option<String>>(2), r.get::<_, Option<String>>(3)) else { continue };
        let (kind, home): (String, String) = (r.get(0), r.get(1));
        if r.get(4) {
            out.push(Usage { kind, db: home, name, detail: line_of(&text, table, column) });
        } else {
            // without the header: a function is not a user of the table because it is named after it
            // a function of another schema counts when it names this one
            out.extend(filter_definitions(vec![(kind, home, name, r.get(5))], schema, table, column));
        }
    }
    Ok(out)
}
