//! The statements behind the Databases (schemas) and Structure pages, written for PostgreSQL. Pure: nothing here talks to a server.

use myq_core::{Dialect, Postgres};

pub type PlanResult = Result<Vec<String>, String>;

fn qi(s: &str) -> String {
    Postgres.quote_ident(s)
}

fn qualified(schema: &str, table: &str) -> String {
    format!("{}.{}", qi(schema), qi(table))
}

fn nonempty(names: &[String], what: &str) -> Result<(), String> {
    if names.is_empty() {
        return Err(format!("choose at least one {what}"));
    }
    if names.iter().any(|n| n.trim().is_empty()) {
        return Err(format!("a {what} name is empty"));
    }
    let mut seen = std::collections::HashSet::new();
    if let Some(d) = names.iter().find(|n| !seen.insert(n.to_string())) {
        return Err(format!("{what} \"{d}\" is listed twice"));
    }
    Ok(())
}

fn system(name: &str) -> bool {
    name.starts_with("pg_") || name == "information_schema"
}

pub fn create_schema(name: &str) -> PlanResult {
    if name.trim().is_empty() {
        return Err("the schema name is empty".into());
    }
    if system(name) {
        return Err(format!("\"{name}\" is reserved for PostgreSQL itself"));
    }
    Ok(vec![format!("CREATE SCHEMA {};", qi(name))])
}

/// `CASCADE` drops everything inside, as dropping a MySQL database does; the preview shows it before anything runs.
pub fn drop_schemas(names: &[String]) -> PlanResult {
    nonempty(names, "schema")?;
    if let Some(s) = names.iter().find(|n| system(n)) {
        return Err(format!("\"{s}\" is a system schema and cannot be dropped"));
    }
    Ok(names.iter().map(|n| format!("DROP SCHEMA {} CASCADE;", qi(n))).collect())
}

pub fn rename_schema(old: &str, new: &str) -> PlanResult {
    if new.trim().is_empty() {
        return Err("the new schema name is empty".into());
    }
    if system(old) || system(new) {
        return Err("system schemas cannot be renamed".into());
    }
    Ok(vec![format!("ALTER SCHEMA {} RENAME TO {};", qi(old), qi(new))])
}

/// `materialized` names the views among `objects` that are materialized: `DROP VIEW` refuses those.
pub fn drop_tables(schema: &str, objects: &[(String, bool)], materialized: &[String]) -> PlanResult {
    nonempty(&objects.iter().map(|o| o.0.clone()).collect::<Vec<_>>(), "table")?;
    let word = |o: &(String, bool)| if !o.1 { "TABLE" } else if materialized.contains(&o.0) { "MATERIALIZED VIEW" } else { "VIEW" };
    Ok(["TABLE", "VIEW", "MATERIALIZED VIEW"]
        .iter()
        .filter_map(|w| {
            let list: Vec<String> = objects.iter().filter(|o| word(o) == *w).map(|o| qualified(schema, &o.0)).collect();
            (!list.is_empty()).then(|| format!("DROP {w} {};", list.join(", ")))
        })
        .collect())
}

/// `TRUNCATE` restarts identity columns, as MySQL's resets AUTO_INCREMENT. A table that foreign keys point at is refused by the server.
pub fn empty_tables(schema: &str, objects: &[(String, bool)]) -> PlanResult {
    nonempty(&objects.iter().map(|o| o.0.clone()).collect::<Vec<_>>(), "table")?;
    if let Some(v) = objects.iter().find(|o| o.1) {
        return Err(format!("\"{}\" is a view and cannot be emptied", v.0));
    }
    Ok(vec![format!("TRUNCATE TABLE {} RESTART IDENTITY;", objects.iter().map(|o| qualified(schema, &o.0)).collect::<Vec<_>>().join(", "))])
}

/// A table to copy and what copying its rows needs to know about its columns.
pub struct Copy {
    pub from: String,
    pub to: String,
    /// The columns that can be written (all but the generated ones).
    pub columns: Vec<String>,
    /// The identity column, whose numbering must go on after the copied rows.
    pub identity: Option<String>,
}

/// Copy each table within `schema`: structure with indexes, and the rows when `with_data`.
pub fn copy_tables(schema: &str, copies: &[Copy], with_data: bool) -> PlanResult {
    nonempty(&copies.iter().map(|c| c.to.clone()).collect::<Vec<_>>(), "new table")?;
    if let Some(c) = copies.iter().find(|c| c.from == c.to) {
        return Err(format!("\"{}\" cannot be copied onto itself", c.from));
    }
    let mut out = Vec::new();
    for c in copies {
        let (from, to) = (qualified(schema, &c.from), qualified(schema, &c.to));
        out.push(format!("CREATE TABLE {to} (LIKE {from} INCLUDING ALL);"));
        if with_data && !c.columns.is_empty() {
            let list = c.columns.iter().map(|n| qi(n)).collect::<Vec<_>>().join(", ");
            out.push(format!("INSERT INTO {to} ({list}) OVERRIDING SYSTEM VALUE SELECT {list} FROM {from};"));
            if let Some(id) = &c.identity {
                let text = |s: &str| format!("'{}'", s.replace('\'', "''"));
                let col = qi(id);
                out.push(format!("SELECT setval(pg_get_serial_sequence({}, {}), COALESCE(max({col}), 1), max({col}) IS NOT NULL) FROM {to};", text(&to), text(id)));
            }
        }
    }
    Ok(out)
}

pub fn rename_table(schema: &str, from: &str, to: &str) -> PlanResult {
    if to.trim().is_empty() {
        return Err("the new name is empty".into());
    }
    Ok(vec![format!("ALTER TABLE {} RENAME TO {};", qualified(schema, from), qi(to))])
}

fn rename_all(schema: &str, pairs: &[(String, String)]) -> Vec<String> {
    pairs.iter().map(|(a, b)| format!("ALTER TABLE {} RENAME TO {};", qualified(schema, a), qi(b))).collect()
}

pub fn add_prefix(schema: &str, tables: &[String], prefix: &str) -> PlanResult {
    nonempty(tables, "table")?;
    if prefix.is_empty() {
        return Err("the prefix is empty".into());
    }
    Ok(rename_all(schema, &tables.iter().map(|t| (t.clone(), format!("{prefix}{t}"))).collect::<Vec<_>>()))
}

pub fn replace_prefix(schema: &str, tables: &[String], old: &str, new: &str) -> PlanResult {
    nonempty(tables, "table")?;
    if old.is_empty() {
        return Err("the old prefix is empty".into());
    }
    let pairs: Vec<(String, String)> = tables.iter().filter_map(|t| t.strip_prefix(old).map(|rest| (t.clone(), format!("{new}{rest}")))).collect();
    if pairs.is_empty() {
        return Err(format!("none of the chosen tables starts with \"{old}\""));
    }
    Ok(rename_all(schema, &pairs))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statements_are_quoted_and_refuse_system_schemas() {
        assert_eq!(create_schema("My Schema").unwrap(), ["CREATE SCHEMA \"My Schema\";"]);
        assert!(create_schema("pg_x").is_err() && drop_schemas(&["public".into(), "information_schema".into()]).is_err());
        assert_eq!(drop_schemas(&["a".into()]).unwrap(), ["DROP SCHEMA \"a\" CASCADE;"]);
        assert_eq!(drop_tables("s", &[("t".into(), false), ("v".into(), true), ("m".into(), true)], &["m".into()]).unwrap(), ["DROP TABLE \"s\".\"t\";", "DROP VIEW \"s\".\"v\";", "DROP MATERIALIZED VIEW \"s\".\"m\";"]);
        assert_eq!(empty_tables("s", &[("a".into(), false), ("b".into(), false)]).unwrap(), ["TRUNCATE TABLE \"s\".\"a\", \"s\".\"b\" RESTART IDENTITY;"]);
        assert!(empty_tables("s", &[("v".into(), true)]).is_err());
let copy = |identity: Option<&str>| [Copy { from: "a".into(), to: "b".into(), columns: vec!["id".into(), "x".into()], identity: identity.map(Into::into) }];
        assert_eq!(copy_tables("s", &copy(None), false).unwrap(), ["CREATE TABLE \"s\".\"b\" (LIKE \"s\".\"a\" INCLUDING ALL);"]);
        assert_eq!(copy_tables("s", &copy(None), true).unwrap()[1], "INSERT INTO \"s\".\"b\" (\"id\", \"x\") OVERRIDING SYSTEM VALUE SELECT \"id\", \"x\" FROM \"s\".\"a\";");
        assert!(copy_tables("s", &copy(Some("id")), true).unwrap()[2].contains("setval(pg_get_serial_sequence('\"s\".\"b\"', 'id')"));
        assert_eq!(replace_prefix("s", &["old_a".into(), "other".into()], "old_", "new_").unwrap(), ["ALTER TABLE \"s\".\"old_a\" RENAME TO \"new_a\";"]);
        assert!(add_prefix("s", &["a".into(), "a".into()], "x_").is_err());
    }
}
