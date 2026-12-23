//! Roles: the attributes, the roles a role belongs to, and the privileges on schemas, tables and the database. Every change is a plain
//! statement list that the user reads first and that runs in one transaction.

use crate::backend::{explain, PgBackend};
use myq_core::{BackendError, BackendResult, Dialect, Postgres};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

fn bad(e: impl std::fmt::Display) -> BackendError {
    BackendError(e.to_string())
}

fn qi(s: &str) -> String {
    Postgres.quote_ident(s)
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Role {
    pub name: String,
    pub login: bool,
    pub superuser: bool,
    pub createdb: bool,
    pub createrole: bool,
    pub replication: bool,
    pub inherit: bool,
    /// -1 means no limit.
    pub connection_limit: i32,
    pub valid_until: Option<String>,
    /// The roles this one is a member of.
    pub member_of: Vec<String>,
    /// A role PostgreSQL itself provides (`pg_*`): listed, not edited.
    #[serde(default)]
    pub system: bool,
}

/// What a role may do with one object.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct Grant {
    /// `table` (tables and views), `schema` or `database`.
    pub kind: String,
    /// The schema of a table, or the schema itself. Empty for a database.
    pub schema: String,
    /// The table, or the database name. Empty for a schema.
    pub name: String,
    pub privileges: Vec<String>,
}

/// MAINTAIN is new in PostgreSQL 17 and part of GRANT ALL there.
const TABLE: [&str; 8] = ["SELECT", "INSERT", "UPDATE", "DELETE", "TRUNCATE", "REFERENCES", "TRIGGER", "MAINTAIN"];
const SCHEMA: [&str; 2] = ["USAGE", "CREATE"];
const DATABASE: [&str; 3] = ["CONNECT", "CREATE", "TEMPORARY"];

fn allowed(kind: &str) -> BackendResult<&'static [&'static str]> {
    match kind {
        "table" => Ok(&TABLE),
        "schema" => Ok(&SCHEMA),
        "database" => Ok(&DATABASE),
        k => Err(bad(format!("unknown kind of object \"{k}\""))),
    }
}

fn object(g: &Grant) -> String {
    match g.kind.as_str() {
        "table" => format!("TABLE {}.{}", qi(&g.schema), qi(&g.name)),
        "schema" => format!("SCHEMA {}", qi(&g.schema)),
        _ => format!("DATABASE {}", qi(&g.name)),
    }
}

fn key(g: &Grant) -> (String, String, String) {
    (g.kind.clone(), g.schema.clone(), g.name.clone())
}

/// GRANT and REVOKE statements that turn what `role` has (`current`) into `desired`.
pub fn grant_statements(role: &str, current: &[Grant], desired: &[Grant]) -> BackendResult<Vec<String>> {
    let mut keys: BTreeSet<(String, String, String)> = current.iter().map(key).collect();
    keys.extend(desired.iter().map(key));
    let mut out = Vec::new();
    for k in keys {
        let find = |list: &[Grant]| list.iter().find(|g| key(g) == k).cloned();
        let (cur, des) = (find(current), find(desired));
        let valid = allowed(&k.0)?;
        let set = |g: &Option<Grant>| -> BackendResult<BTreeSet<String>> {
            let mut s = BTreeSet::new();
            for p in g.iter().flat_map(|g| g.privileges.iter()) {
                let p = p.to_ascii_uppercase();
                if !valid.contains(&p.as_str()) {
                    return Err(bad(format!("\"{p}\" is not a privilege on a {}", k.0)));
                }
                s.insert(p);
            }
            Ok(s)
        };
        let (have, want) = (set(&cur)?, set(&des)?);
        let target = object(des.as_ref().or(cur.as_ref()).unwrap());
        let add: Vec<&String> = want.difference(&have).collect();
        let drop: Vec<&String> = have.difference(&want).collect();
        if !drop.is_empty() {
            out.push(format!("REVOKE {} ON {target} FROM {};", drop.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "), qi(role)));
        }
        if !add.is_empty() {
            out.push(format!("GRANT {} ON {target} TO {};", add.iter().map(|s| s.as_str()).collect::<Vec<_>>().join(", "), qi(role)));
        }
    }
    Ok(out)
}

/// Only what differs from `from`: naming an attribute at all needs the right to change it, so `NOSUPERUSER` would be refused to an
/// administrator who is not a superuser (every hosted PostgreSQL).
fn attributes(from: &Role, r: &Role) -> Vec<String> {
    let mut parts = Vec::new();
    for (was, on, word) in [
        (from.login, r.login, "LOGIN"),
        (from.superuser, r.superuser, "SUPERUSER"),
        (from.createdb, r.createdb, "CREATEDB"),
        (from.createrole, r.createrole, "CREATEROLE"),
        (from.replication, r.replication, "REPLICATION"),
        (from.inherit, r.inherit, "INHERIT"),
    ] {
        if was != on {
            parts.push(format!("{}{word}", if on { "" } else { "NO" }));
        }
    }
    if from.connection_limit.max(-1) != r.connection_limit.max(-1) {
        parts.push(format!("CONNECTION LIMIT {}", r.connection_limit.max(-1)));
    }
    let until = |r: &Role| r.valid_until.as_deref().map(str::trim).filter(|s| !s.is_empty()).map(str::to_string);
    if until(from) != until(r) {
        parts.push(format!("VALID UNTIL '{}'", until(r).unwrap_or_else(|| "infinity".into()).replace('\'', "''")));
    }
    parts
}

/// The statements for creating (`original` is `None`) or changing a role, without its privileges. A new password is written as `'••••'` when
/// `mask` is set (what the preview shows); the real text runs.
pub fn role_statements(original: Option<&Role>, desired: &Role, password: Option<&str>, mask: bool) -> BackendResult<Vec<String>> {
    if desired.name.trim().is_empty() {
        return Err(bad("a role needs a name"));
    }
    if desired.name.starts_with("pg_") {
        return Err(bad("names starting with pg_ are reserved for PostgreSQL's own roles"));
    }
    let pw = password.filter(|p| !p.is_empty()).map(|p| if mask { "'••••••••'".to_string() } else { format!("'{}'", p.replace('\'', "''")) });
    let mut out = Vec::new();
    let target = qi(&desired.name);
    // what CREATE ROLE gives when nothing is said
    let plain = Role { inherit: true, connection_limit: -1, ..Default::default() };
    let mut parts = attributes(original.unwrap_or(&plain), desired);
    parts.extend(pw.map(|p| format!("PASSWORD {p}")));
    let with = if parts.is_empty() { String::new() } else { format!(" WITH {}", parts.join(" ")) };
    match original {
        None => out.push(format!("CREATE ROLE {target}{with};")),
        Some(o) => {
            if o.name != desired.name {
                out.push(format!("ALTER ROLE {} RENAME TO {target};", qi(&o.name)));
            }
            if !parts.is_empty() {
                out.push(format!("ALTER ROLE {target}{with};"));
            }
        }
    }
    let have: BTreeSet<&String> = original.map(|o| o.member_of.iter().collect()).unwrap_or_default();
    let want: BTreeSet<&String> = desired.member_of.iter().collect();
    for g in want.difference(&have) {
        out.push(format!("GRANT {} TO {target};", qi(g)));
    }
    for g in have.difference(&want) {
        out.push(format!("REVOKE {} FROM {target};", qi(g)));
    }
    Ok(out)
}

pub fn drop_role_sql(name: &str) -> String {
    format!("DROP ROLE {};", qi(name))
}

pub async fn list_roles(b: &PgBackend) -> BackendResult<Vec<Role>> {
    let rows = b
        .query(
            "SELECT r.rolname, r.rolcanlogin, r.rolsuper, r.rolcreatedb, r.rolcreaterole, r.rolreplication, r.rolinherit, r.rolconnlimit, \
                    CASE WHEN r.rolvaliduntil IS NULL OR r.rolvaliduntil = 'infinity' THEN NULL ELSE r.rolvaliduntil::text END, \
                    COALESCE((SELECT array_agg(DISTINCT g.rolname::text ORDER BY g.rolname::text) FROM pg_auth_members m JOIN pg_roles g ON g.oid = m.roleid WHERE m.member = r.oid), '{}') \
             FROM pg_roles r ORDER BY r.rolname",
            &[],
        )
        .await?;
    Ok(rows
        .iter()
        .map(|r| {
            let name: String = r.get(0);
            Role {
                system: name.starts_with("pg_"),
                name,
                login: r.get(1),
                superuser: r.get(2),
                createdb: r.get(3),
                createrole: r.get(4),
                replication: r.get(5),
                inherit: r.get(6),
                connection_limit: r.get(7),
                valid_until: r.get(8),
                member_of: r.get(9),
            }
        })
        .collect())
}

/// The privileges `role` was granted directly on schemas, tables (and views) and this database.
pub async fn grants_of(b: &PgBackend, role: &str) -> BackendResult<Vec<Grant>> {
    let rows = b
        .query(
            "SELECT 'table', n.nspname, c.relname, array_agg(DISTINCT a.privilege_type ORDER BY a.privilege_type) \
               FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace, aclexplode(c.relacl) a \
              WHERE a.grantee = (SELECT oid FROM pg_roles WHERE rolname = $1) AND c.relkind IN ('r','v','m','p','f') \
                AND NOT (n.nspname LIKE 'pg\\_%' OR n.nspname = 'information_schema') GROUP BY n.nspname, c.relname \
             UNION ALL \
             SELECT 'schema', n.nspname, '', array_agg(DISTINCT a.privilege_type ORDER BY a.privilege_type) \
               FROM pg_namespace n, aclexplode(n.nspacl) a WHERE a.grantee = (SELECT oid FROM pg_roles WHERE rolname = $1) GROUP BY n.nspname \
             UNION ALL \
             SELECT 'database', '', d.datname, array_agg(DISTINCT a.privilege_type ORDER BY a.privilege_type) \
               FROM pg_database d, aclexplode(d.datacl) a WHERE d.datname = current_database() AND a.grantee = (SELECT oid FROM pg_roles WHERE rolname = $1) GROUP BY d.datname \
             ORDER BY 1, 2, 3",
            &[&role],
        )
        .await?;
    Ok(rows.iter().map(|r| Grant { kind: r.get(0), schema: r.get(1), name: r.get(2), privileges: r.get(3) }).collect())
}

/// Run the statements in one transaction.
pub async fn apply_role(b: &PgBackend, statements: &[String]) -> BackendResult<()> {
    let c = b.checkout().await?;
    let sql = format!("BEGIN; {} COMMIT;", statements.join("\n"));
    let r = c.batch_execute(&sql).await.map_err(explain);
    if r.is_err() {
        let _ = c.batch_execute("ROLLBACK").await;
    }
    b.give_back(c).await;
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    fn g(kind: &str, schema: &str, name: &str, p: &[&str]) -> Grant {
        Grant { kind: kind.into(), schema: schema.into(), name: name.into(), privileges: p.iter().map(|s| s.to_string()).collect() }
    }

    #[test]
    fn grants_are_diffed_per_object() {
        let cur = [g("table", "s", "t", &["SELECT", "INSERT"]), g("schema", "s", "", &["USAGE"])];
        let des = [g("table", "s", "t", &["SELECT", "UPDATE"]), g("database", "", "db", &["CONNECT"])];
        assert_eq!(
            grant_statements("ann", &cur, &des).unwrap(),
            [
                "GRANT CONNECT ON DATABASE \"db\" TO \"ann\";",
                "REVOKE USAGE ON SCHEMA \"s\" FROM \"ann\";",
                "REVOKE INSERT ON TABLE \"s\".\"t\" FROM \"ann\";",
                "GRANT UPDATE ON TABLE \"s\".\"t\" TO \"ann\";"
            ]
        );
        assert!(grant_statements("ann", &[], &[g("table", "s", "t", &["USAGE"])]).is_err());
        assert!(grant_statements("ann", &[], &[g("table", "s", "t", &["SELECT"])]).unwrap().len() == 1);
    }

    #[test]
    fn roles_are_created_and_altered_with_every_attribute_named() {
        let r = Role { name: "ann".into(), login: true, inherit: true, connection_limit: -1, member_of: vec!["staff".into()], ..Default::default() };
        let s = role_statements(None, &r, Some("it's"), false).unwrap();
        assert_eq!(s[0], "CREATE ROLE \"ann\" WITH LOGIN PASSWORD 'it''s';");
        assert_eq!(s[1], "GRANT \"staff\" TO \"ann\";");
        assert!(role_statements(None, &r, Some("secret"), true).unwrap()[0].contains("PASSWORD '••••••••'"));
        let mut changed = r.clone();
        changed.createdb = true;
        changed.member_of.clear();
        let s = role_statements(Some(&r), &changed, None, false).unwrap();
        assert_eq!(s[0], "ALTER ROLE \"ann\" WITH CREATEDB;");
        assert_eq!(s[1], "REVOKE \"staff\" FROM \"ann\";");
        assert!(role_statements(Some(&r), &r, None, false).unwrap().is_empty());
        assert!(role_statements(None, &Role { name: "pg_x".into(), ..Default::default() }, None, false).is_err());
    }
}
