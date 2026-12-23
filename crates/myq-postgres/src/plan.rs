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

pub fn drop_tables(schema: &str, objects: &[(String, bool)]) -> PlanResult {
    nonempty(&objects.iter().map(|o| o.0.clone()).collect::<Vec<_>>(), "table")?;
    let list = |view: bool| objects.iter().filter(|o| o.1 == view).map(|o| qualified(schema, &o.0)).collect::<Vec<_>>().join(", ");
    let mut out = Vec::new();
    let (tables, views) = (list(false), list(true));
    if !tables.is_empty() {
        out.push(format!("DROP TABLE {tables};"));
    }
    if !views.is_empty() {
        out.push(format!("DROP VIEW {views};"));
    }
    Ok(out)
}

/// `TRUNCATE` restarts identity columns, as MySQL's resets AUTO_INCREMENT. A table that foreign keys point at is refused by the server.
pub fn empty_tables(schema: &str, objects: &[(String, bool)]) -> PlanResult {
    nonempty(&objects.iter().map(|o| o.0.clone()).collect::<Vec<_>>(), "table")?;
    if let Some(v) = objects.iter().find(|o| o.1) {
        return Err(format!("\"{}\" is a view and cannot be emptied", v.0));
    }
    Ok(vec![format!("TRUNCATE TABLE {} RESTART IDENTITY;", objects.iter().map(|o| qualified(schema, &o.0)).collect::<Vec<_>>().join(", "))])
}

pub fn copy_tables(schema: &str, copies: &[(String, String)], with_data: bool) -> PlanResult {
    nonempty(&copies.iter().map(|c| c.1.clone()).collect::<Vec<_>>(), "new table")?;
    if let Some(c) = copies.iter().find(|c| c.0 == c.1) {
        return Err(format!("\"{}\" cannot be copied onto itself", c.0));
    }
    let mut out = Vec::new();
    for (from, to) in copies {
        out.push(format!("CREATE TABLE {} (LIKE {} INCLUDING ALL);", qualified(schema, to), qualified(schema, from)));
        if with_data {
            out.push(format!("INSERT INTO {} SELECT * FROM {};", qualified(schema, to), qualified(schema, from)));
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

pub fn copy_with_prefix(schema: &str, tables: &[String], prefix: &str, with_data: bool) -> PlanResult {
    nonempty(tables, "table")?;
    if prefix.is_empty() {
        return Err("the prefix is empty".into());
    }
    copy_tables(schema, &tables.iter().map(|t| (t.clone(), format!("{prefix}{t}"))).collect::<Vec<_>>(), with_data)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statements_are_quoted_and_refuse_system_schemas() {
        assert_eq!(create_schema("My Schema").unwrap(), ["CREATE SCHEMA \"My Schema\";"]);
        assert!(create_schema("pg_x").is_err() && drop_schemas(&["public".into(), "information_schema".into()]).is_err());
        assert_eq!(drop_schemas(&["a".into()]).unwrap(), ["DROP SCHEMA \"a\" CASCADE;"]);
        assert_eq!(drop_tables("s", &[("t".into(), false), ("v".into(), true)]).unwrap(), ["DROP TABLE \"s\".\"t\";", "DROP VIEW \"s\".\"v\";"]);
        assert_eq!(empty_tables("s", &[("a".into(), false), ("b".into(), false)]).unwrap(), ["TRUNCATE TABLE \"s\".\"a\", \"s\".\"b\" RESTART IDENTITY;"]);
        assert!(empty_tables("s", &[("v".into(), true)]).is_err());
        assert_eq!(copy_tables("s", &[("a".into(), "b".into())], true).unwrap(), ["CREATE TABLE \"s\".\"b\" (LIKE \"s\".\"a\" INCLUDING ALL);", "INSERT INTO \"s\".\"b\" SELECT * FROM \"s\".\"a\";"]);
        assert_eq!(replace_prefix("s", &["old_a".into(), "other".into()], "old_", "new_").unwrap(), ["ALTER TABLE \"s\".\"old_a\" RENAME TO \"new_a\";"]);
        assert!(add_prefix("s", &["a".into(), "a".into()], "x_").is_err());
    }
}
