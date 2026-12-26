//! Schema compare beyond tables: types, functions, procedures, check constraints, views and triggers. Each is compared by the definition
//! the server writes with the object's own schema first in the search path, where names of that schema carry no prefix.

use crate::backend::explain;
use crate::grid::q;
use myq_schema::compare::{ChangeKind, TableChange};
use std::collections::{HashMap, HashSet};
use tokio_postgres::{Client, Row};

/// When a kind is made. Tables are at 3; what is dropped goes the other way round.
const TYPES: u8 = 1;
const EARLY_FUNCTIONS: u8 = 2;
const TABLES: u8 = 3;
const CHECKS: u8 = 4;
const FUNCTIONS: u8 = 5;
const VIEWS: u8 = 6;
const TRIGGERS: u8 = 7;

#[derive(Clone, Debug)]
pub(crate) struct Object {
    kind: &'static str,
    /// `area(numeric)` for a function, `orders.positive` for a check constraint or trigger.
    name: String,
    stage: u8,
    /// What two objects must share to be equal, without the schema.
    definition: String,
    /// Makes it; the character `\u{1}` stands where the schema and a dot go.
    create: Vec<String>,
    drop: String,
    /// What decides whether it can be replaced in place: a function's result, a view's columns.
    shape: Vec<String>,
    replaceable: bool,
    /// Labels of an enum, in order.
    labels: Option<Vec<String>>,
    /// The table of a check constraint or trigger.
    table: Option<String>,
    /// The views of this schema that a view reads.
    needs: Vec<String>,
}

fn text(r: &Row, i: usize) -> String {
    r.get::<_, Option<String>>(i).unwrap_or_default()
}

async fn rows(c: &Client, sql: &str, schema: &str) -> Result<Vec<Row>, String> {
    c.query(sql, &[&schema]).await.map_err(|e| explain(e).0)
}

/// Everything in `schema` that is compared, in an order in which it can be made, and notes about what is not.
pub(crate) async fn read(c: &Client, schema: &str) -> Result<(Vec<Object>, Vec<String>), String> {
    let (mut out, mut notes) = (Vec::new(), Vec::new());

    // enums first: the other types may be built on them; then in the order they were made
    let types = rows(c, "SELECT t.typname::text, t.typtype::text, ARRAY(SELECT e.enumlabel::text FROM pg_catalog.pg_enum e WHERE e.enumtypid = t.oid ORDER BY e.enumsortorder)
        FROM pg_catalog.pg_type t JOIN pg_catalog.pg_namespace n ON n.oid = t.typnamespace
        WHERE n.nspname = $1 AND (t.typtype IN ('e','d','r') OR (t.typtype = 'c' AND EXISTS (SELECT 1 FROM pg_catalog.pg_class k WHERE k.oid = t.typrelid AND k.relkind = 'c')))
          AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid = 'pg_catalog.pg_type'::regclass AND d.objid = t.oid AND d.deptype = 'e') ORDER BY t.typtype <> 'e', t.oid", schema).await?;
    for r in &types {
        let (name, kind, labels): (String, String, Vec<String>) = (r.get(0), r.get(1), r.get(2));
        let script = crate::objects::type_script_with(c, schema, &name).await.map_err(|e| e.0)?;
        // the statements that change it follow as comments
        let create = script.rsplit_once("\n\n-- To change it:\n").map_or(script.as_str(), |(s, _)| s).trim_end().trim_end_matches(';');
        let create = create.replacen(&format!("{}.", q(schema)), "\u{1}", 1);
        out.push(Object { kind: "type", drop: format!("DROP {} \u{1}{}", if kind == "d" { "DOMAIN" } else { "TYPE" }, q(&name)), name, stage: TYPES, definition: create.clone(), create: vec![create], shape: vec![], replaceable: false, labels: (kind == "e").then_some(labels), table: None, needs: vec![] });
    }

    let functions = rows(c, "SELECT p.proname::text, pg_catalog.pg_get_function_identity_arguments(p.oid), p.prokind::text, CASE WHEN p.prokind IN ('f','p') THEN pg_catalog.pg_get_functiondef(p.oid) END, pg_catalog.pg_get_function_result(p.oid), pg_catalog.quote_ident(n.nspname) || '.',
            EXISTS (SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid = 'pg_catalog.pg_proc'::regclass AND d.objid = p.oid AND (d.refclassid = 'pg_catalog.pg_class'::regclass
                OR (d.refclassid = 'pg_catalog.pg_type'::regclass AND EXISTS (SELECT 1 FROM pg_catalog.pg_type t LEFT JOIN pg_catalog.pg_type e ON e.oid = t.typelem JOIN pg_catalog.pg_class k ON k.oid IN (t.typrelid, e.typrelid) WHERE t.oid = d.refobjid AND k.relkind <> 'c'))
                OR d.refclassid = 'pg_catalog.pg_proc'::regclass)), p.prosrc
        FROM pg_catalog.pg_proc p JOIN pg_catalog.pg_namespace n ON n.oid = p.pronamespace
        WHERE n.nspname = $1 AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid = 'pg_catalog.pg_proc'::regclass AND d.objid = p.oid AND d.deptype IN ('e','i')) ORDER BY p.oid", schema).await?;
    for r in &functions {
        let (name, arguments, prokind, written) = (text(r, 0), text(r, 1), text(r, 2), text(r, 3));
        let shown = format!("{name}({arguments})");
        if !matches!(prokind.as_str(), "f" | "p") {
            notes.push(format!("{schema}.{shown}: aggregates and window functions are not compared"));
            continue;
        }
        let (kind, word) = if prokind == "p" { ("procedure", "PROCEDURE") } else { ("function", "FUNCTION") };
        // only the name in its header carries the schema
        let create = written.trim_end().replacen(&format!("CREATE OR REPLACE {word} {}", text(r, 5)), &format!("CREATE OR REPLACE {word} \u{1}"), 1);
        if myq_admin::mentions(&text(r, 7), schema) && schema != "public" {
            notes.push(format!("{schema}.{shown}: its body names the schema {schema}, which is copied as it is"));
        }
        // a function that needs a table, or another function, to exist comes after the tables
        let stage = if r.get(6) { FUNCTIONS } else { EARLY_FUNCTIONS };
        out.push(Object { kind, drop: format!("DROP {word} \u{1}{}({arguments})", q(&name)), name: shown, stage, definition: create.clone(), create: vec!["SET LOCAL check_function_bodies = off".into(), create], shape: vec![text(r, 4)], replaceable: true, labels: None, table: None, needs: vec![] });
    }

    let checks = rows(c, "SELECT c.relname::text, k.conname::text, pg_catalog.pg_get_constraintdef(k.oid) FROM pg_catalog.pg_constraint k JOIN pg_catalog.pg_class c ON c.oid = k.conrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = $1 AND k.contype = 'c' AND k.conislocal AND c.relkind IN ('r','p') AND NOT c.relispartition ORDER BY 1, 2", schema).await?;
    for r in &checks {
        let (table, name, definition) = (text(r, 0), text(r, 1), text(r, 2));
        out.push(Object { kind: "check constraint", name: format!("{table}.{name}"), stage: CHECKS, create: vec![format!("ALTER TABLE \u{1}{} ADD CONSTRAINT {} {definition}", q(&table), q(&name))], definition, drop: format!("ALTER TABLE \u{1}{} DROP CONSTRAINT IF EXISTS {}", q(&table), q(&name)), shape: vec![], replaceable: false, labels: None, table: Some(table), needs: vec![] });
    }

    let views = rows(c, "SELECT c.relname::text, c.relkind = 'm', pg_catalog.pg_get_viewdef(c.oid, true), COALESCE(array_to_string(c.reloptions, ', '), ''),
            ARRAY(SELECT a.attname::text || ' ' || pg_catalog.format_type(a.atttypid, a.atttypmod) FROM pg_catalog.pg_attribute a WHERE a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum),
            ARRAY(SELECT i.indisunique::text || '|' || pg_catalog.quote_ident(x.relname) || '|' || pg_catalog.pg_get_indexdef(i.indexrelid) FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class x ON x.oid = i.indexrelid WHERE i.indrelid = c.oid ORDER BY x.relname),
            ARRAY(SELECT DISTINCT v.relname::text FROM pg_catalog.pg_rewrite w JOIN pg_catalog.pg_depend d ON d.classid = 'pg_catalog.pg_rewrite'::regclass AND d.objid = w.oid AND d.refclassid = 'pg_catalog.pg_class'::regclass JOIN pg_catalog.pg_class v ON v.oid = d.refobjid
                  WHERE w.ev_class = c.oid AND v.oid <> c.oid AND v.relnamespace = c.relnamespace AND v.relkind IN ('v','m'))
        FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = $1 AND c.relkind IN ('v','m') AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid = 'pg_catalog.pg_class'::regclass AND d.objid = c.oid AND d.deptype = 'e') ORDER BY c.oid", schema).await?;
    let mut waiting: Vec<Object> = Vec::new();
    for r in &views {
        let (name, materialized, body, options): (String, bool, String, String) = (r.get(0), r.get(1), r.get(2), r.get(3));
        let with = if options.is_empty() { String::new() } else { format!(" WITH ({options})") };
        let target = format!("\u{1}{}", q(&name));
        let word = if materialized { "MATERIALIZED VIEW" } else { "VIEW" };
        let mut create = vec![format!("CREATE {}{word} {target}{with} AS\n{}", if materialized { "" } else { "OR REPLACE " }, body.trim_end().trim_end_matches(';'))];
        for i in r.get::<_, Vec<String>>(5) {
            // CREATE UNIQUE INDEX name ON [schema.]view USING …
            let mut parts = i.splitn(3, '|');
            let (unique, index, def) = (parts.next() == Some("true"), parts.next().unwrap_or(""), parts.next().unwrap_or(""));
            if let Some((_, using)) = def.split_once(" USING ") {
                create.push(format!("CREATE {}INDEX {index} ON {target} USING {using}", if unique { "UNIQUE " } else { "" }));
            }
        }
        waiting.push(Object { kind: if materialized { "materialized view" } else { "view" }, drop: format!("DROP {word} {target}"), stage: VIEWS, definition: create.join("\n"), create, shape: r.get(4), replaceable: !materialized, labels: None, table: None, needs: r.get(6), name });
    }
    // a view comes after the views it reads
    while !waiting.is_empty() {
        let left: HashSet<String> = waiting.iter().map(|w| w.name.clone()).collect();
        let at = waiting.iter().position(|w| !w.needs.iter().any(|n| left.contains(n))).unwrap_or(0);
        out.push(waiting.remove(at));
    }

    let triggers = rows(c, "SELECT c.relname::text, t.tgname::text, pg_catalog.pg_get_triggerdef(t.oid, true), t.tgenabled::text FROM pg_catalog.pg_trigger t JOIN pg_catalog.pg_class c ON c.oid = t.tgrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = $1 AND NOT t.tgisinternal AND NOT c.relispartition ORDER BY 1, 2", schema).await?;
    for r in &triggers {
        let (table, name, written, enabled) = (text(r, 0), text(r, 1), text(r, 2), text(r, 3));
        let mut create = vec![written];
        let state = match enabled.as_str() {
            "D" => Some("DISABLE"),
            "A" => Some("ENABLE ALWAYS"),
            "R" => Some("ENABLE REPLICA"),
            _ => None,
        };
        create.extend(state.map(|s| format!("ALTER TABLE \u{1}{} {s} TRIGGER {}", q(&table), q(&name))));
        out.push(Object { kind: "trigger", name: format!("{table}.{name}"), stage: TRIGGERS, definition: create.join("\n"), create, drop: format!("DROP TRIGGER {} ON \u{1}{}", q(&name), q(&table)), shape: vec![], replaceable: false, labels: None, table: Some(table), needs: vec![] });
    }

    let policies = rows(c, "SELECT c.relname::text, count(*) FROM pg_catalog.pg_policy p JOIN pg_catalog.pg_class c ON c.oid = p.polrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = $1 GROUP BY 1 ORDER BY 1", schema).await?;
    notes.extend(policies.iter().map(|r| format!("{schema}.{}: its {} row security polic{} not compared", text(r, 0), r.get::<_, i64>(1), if r.get::<_, i64>(1) == 1 { "y is" } else { "ies are" })));
    Ok((out, notes))
}

/// The statements that bring the labels of an enum in line, when only new ones have to be added.
fn new_labels(name: &str, from: &[String], to: &[String]) -> Option<Vec<String>> {
    use myq_core::Dialect;
    let lit = |s: &str| myq_core::Postgres.quote_string(s);
    let mut kept = to.iter().filter(|l| from.contains(l));
    if !from.iter().all(|f| kept.next() == Some(f)) {
        return None;
    }
    let mut out = Vec::new();
    for (i, label) in to.iter().enumerate().filter(|(_, l)| !from.contains(l)) {
        // the labels before it are all there by now
        let place = match i {
            0 => format!(" BEFORE {}", lit(from.first()?)),
            _ => format!(" AFTER {}", lit(&to[i - 1])),
        };
        out.push(format!("ALTER TYPE \u{1}{} ADD VALUE {}{place}", q(name), lit(label)));
    }
    Some(out)
}

/// What has to change for `target` to hold what `source` holds, how many are equal, and notes. What belongs to a table that is dropped
/// goes with it.
pub(crate) fn compare(source: &[Object], target: &[Object], target_schema: &str, gone_tables: &HashSet<String>) -> (Vec<TableChange>, usize, Vec<String>) {
    let (mut changes, mut same, mut notes) = (Vec::new(), 0, Vec::new());
    // every group of statements says where names are looked up: the user may choose any of them
    let run = |statements: &[String]| -> Vec<String> {
        let put = statements.iter().map(|s| s.replacen('\u{1}', &format!("{}.", q(target_schema)), 1));
        std::iter::once(format!("SET LOCAL search_path TO {}, public", q(target_schema))).chain(put).collect()
    };
    let there: HashMap<(&str, &str), &Object> = target.iter().map(|o| ((o.kind, o.name.as_str()), o)).collect();
    let change = |o: &Object, kind, before, statements, destructive| TableChange { table: o.name.clone(), kind, statements, deferred: vec![], destructive, object: Some(o.kind.into()), stage: o.stage, before };
    // views that are dropped to be made again take the views that read them along
    let mut remade: HashSet<&str> = HashSet::new();
    for o in source {
        let Some(t) = there.get(&(o.kind, o.name.as_str())) else {
            changes.push(change(o, ChangeKind::Added, vec![], run(&o.create), false));
            continue;
        };
        let reads_remade = o.stage == VIEWS && t.needs.iter().any(|n| remade.contains(n.as_str()));
        if t.definition == o.definition && !reads_remade {
            same += 1;
        } else if let (Some(from), Some(to)) = (&t.labels, &o.labels) {
            match new_labels(&o.name, from, to) {
                Some(add) => {
                    // a rule of the server: ADD VALUE and the first use of the label need two transactions
                    notes.push(format!("the type {} gets new labels, which cannot be used in the transaction that adds them: if a default, check or view needs one, apply the type on its own first", q(&o.name)));
                    changes.push(change(o, ChangeKind::Changed, vec![], run(&add), false));
                }
                None => notes.push(format!("the type {} differs in a way that cannot be changed in place (labels removed, renamed or moved): change it with SQL", q(&o.name))),
            }
        } else if o.stage == TYPES {
            notes.push(format!("the type {} differs: tables may use it, so change it yourself with ALTER TYPE or ALTER DOMAIN", q(&o.name)));
        } else {
            // new columns at the end of a view, or a function with the same result, go in place; the rest is made again
            let in_place = !reads_remade && o.replaceable && o.shape.starts_with(&t.shape) && (o.stage == VIEWS || o.shape == t.shape);
            if !in_place && o.stage == VIEWS {
                remade.insert(&o.name);
            }
            changes.push(change(o, ChangeKind::Changed, if in_place { vec![] } else { run(std::slice::from_ref(&t.drop)) }, run(&o.create), false));
        }
    }
    let here: HashSet<(&str, &str)> = source.iter().map(|o| (o.kind, o.name.as_str())).collect();
    let gone = |o: &&Object| !here.contains(&(o.kind, o.name.as_str())) && !o.table.as_ref().is_some_and(|t| gone_tables.contains(t));
    // what stands on tables goes before them (the script runs these backwards), the rest after them
    for o in target.iter().filter(|o| o.stage > TABLES).filter(gone) {
        changes.push(change(o, ChangeKind::Removed, run(std::slice::from_ref(&o.drop)), vec![], o.kind != "check constraint"));
    }
    for o in target.iter().rev().filter(|o| o.stage < TABLES).filter(gone) {
        changes.push(change(o, ChangeKind::Removed, vec![], run(std::slice::from_ref(&o.drop)), true));
    }
    (changes, same, notes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_are_only_ever_added_to_an_enum() {
        let l = |s: &str| s.split(' ').filter(|x| !x.is_empty()).map(String::from).collect::<Vec<_>>();
        assert_eq!(new_labels("m", &l("b d"), &l("a b c d e")).unwrap(), ["ALTER TYPE \u{1}\"m\" ADD VALUE 'a' BEFORE 'b'", "ALTER TYPE \u{1}\"m\" ADD VALUE 'c' AFTER 'b'", "ALTER TYPE \u{1}\"m\" ADD VALUE 'e' AFTER 'd'"]);
        assert_eq!(new_labels("m", &l("b"), &l("x y b")).unwrap()[1], "ALTER TYPE \u{1}\"m\" ADD VALUE 'y' AFTER 'x'");
        assert!(new_labels("m", &l("a b"), &l("b a")).is_none() && new_labels("m", &l("a b"), &l("a")).is_none());
    }
}
