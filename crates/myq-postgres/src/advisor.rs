//! Index advisor for a schema: indexes that another one makes unnecessary, foreign keys without an index, indexes that were never
//! finished, and indexes no query has used. Read from the catalog, so expressions, partial indexes and operator classes count.

use crate::backend::PgBackend;
use crate::grid::q;
use myq_core::BackendResult;
use myq_schema::advisor::{Finding, FindingKind};

struct Index {
    table: String,
    name: String,
    unique: bool,
    /// It carries a constraint, or replication relies on it: never dropped here.
    fixed: bool,
    valid: bool,
    method: String,
    /// One text per key column: the column or expression with its operator class, collation and direction.
    keys: Vec<String>,
    /// What people read: the columns alone.
    shown: Vec<String>,
    /// Attribute numbers of the plain key columns and of the included ones.
    columns: Vec<i32>,
    included: Vec<i32>,
    predicate: String,
}

/// Does `long` serve every lookup that `short` does?
fn covers(long: &Index, short: &Index) -> bool {
    let starts = long.keys.starts_with(&short.keys) && (long.keys.len() == short.keys.len() || long.method == "btree");
    starts && long.valid && long.table == short.table && long.method == short.method && long.predicate == short.predicate && short.included.iter().all(|c| long.columns.contains(c) || long.included.contains(c))
}

fn analyze(schema: &str, indexes: &[Index]) -> Vec<Finding> {
    let mut out = Vec::new();
    let finding = |i: &Index, kind, detail| Finding { table: i.table.clone(), kind, index: i.name.clone(), detail, sql: format!("DROP INDEX {}.{}", q(schema), q(&i.name)) };
    for (n, i) in indexes.iter().enumerate().filter(|(_, i)| !i.fixed) {
        if !i.valid {
            out.push(finding(i, FindingKind::Invalid, "it is not used by queries, but still slows down writes: a CREATE INDEX CONCURRENTLY failed, or is still running (check the processes first)".into()));
            continue;
        }
        let by = indexes.iter().enumerate().filter(|(m, j)| *m != n && covers(j, i)).find(|(m, j)| {
            let same = j.keys.len() == i.keys.len();
            if i.unique && !(j.unique && same) {
                return false; // it enforces something the other one does not
            }
            // of two that serve each other, one stays: the constraint's, else the unique one, else the first
            !same || !covers(i, j) || (j.fixed, j.unique, std::cmp::Reverse(*m)) > (i.fixed, i.unique, std::cmp::Reverse(n))
        });
        if let Some((_, j)) = by {
            let same = j.keys.len() == i.keys.len();
            let detail = if same {
                format!("\"{}\" has the same columns ({}) as {}\"{}\"", i.name, i.shown.join(", "), if j.unique && !i.unique { "the unique index " } else { "" }, j.name)
            } else {
                format!("\"{}\" ({}) is the start of \"{}\" ({}), which serves the same lookups", i.name, i.shown.join(", "), j.name, j.shown.join(", "))
            };
            out.push(finding(i, if same { FindingKind::Duplicate } else { FindingKind::Redundant }, detail));
        }
    }
    out
}

pub struct Advice {
    pub findings: Vec<Finding>,
    /// (table, index)
    pub unused: Vec<(String, String)>,
    pub unused_note: String,
    pub tables: usize,
}

pub async fn index_advice(b: &PgBackend, schema: &str) -> BackendResult<Advice> {
    // a partition's index belongs to the one on the partitioned table and cannot be dropped alone
    let rows = b
        .query(
            "SELECT c.relname::text, x.relname::text, i.indisunique,
                i.indisreplident OR EXISTS (SELECT 1 FROM pg_catalog.pg_constraint k WHERE k.conindid = i.indexrelid) OR EXISTS (SELECT 1 FROM pg_catalog.pg_depend d WHERE d.classid = 'pg_catalog.pg_class'::regclass AND d.objid = i.indexrelid AND d.deptype = 'e'),
                i.indisvalid OR x.relkind = 'I', m.amname::text,
                ARRAY(SELECT concat_ws(' ', pg_catalog.pg_get_indexdef(i.indexrelid, k, false), i.indclass[k - 1]::text, i.indcollation[k - 1]::text, i.indoption[k - 1]::text) FROM generate_series(1, i.indnkeyatts::int) k ORDER BY k),
                ARRAY(SELECT pg_catalog.pg_get_indexdef(i.indexrelid, k, true) FROM generate_series(1, i.indnkeyatts::int) k ORDER BY k),
                ARRAY(SELECT i.indkey[k - 1]::int4 FROM generate_series(1, i.indnkeyatts::int) k WHERE i.indkey[k - 1] <> 0),
                ARRAY(SELECT i.indkey[k - 1]::int4 FROM generate_series(i.indnkeyatts + 1, i.indnatts::int) k),
                COALESCE(pg_catalog.pg_get_expr(i.indpred, i.indrelid), '')
             FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class c ON c.oid = i.indrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace JOIN pg_catalog.pg_class x ON x.oid = i.indexrelid JOIN pg_catalog.pg_am m ON m.oid = x.relam
             WHERE n.nspname = $1 AND c.relkind IN ('r','p','m') AND NOT x.relispartition ORDER BY 1, i.indexrelid",
            &[&schema],
        )
        .await?;
    let indexes: Vec<Index> = rows
        .iter()
        .map(|r| Index { table: r.get(0), name: r.get(1), unique: r.get(2), fixed: r.get(3), valid: r.get(4), method: r.get(5), keys: r.get(6), shown: r.get(7), columns: r.get(8), included: r.get(9), predicate: r.get(10) })
        .collect();
    let mut findings = analyze(schema, &indexes);

    // the order of the key's columns in the index does not matter: all of them are compared with =
    let rows = b
        .query(
            "SELECT c.relname::text, k.conname::text, ARRAY(SELECT a.attname::text FROM unnest(k.conkey) WITH ORDINALITY u(num, ord) JOIN pg_catalog.pg_attribute a ON a.attrelid = k.conrelid AND a.attnum = u.num ORDER BY u.ord)
             FROM pg_catalog.pg_constraint k JOIN pg_catalog.pg_class c ON c.oid = k.conrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace
             WHERE k.contype = 'f' AND k.conparentid = 0 AND n.nspname = $1 AND NOT EXISTS (
                SELECT 1 FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class x ON x.oid = i.indexrelid JOIN pg_catalog.pg_am m ON m.oid = x.relam
                WHERE i.indrelid = k.conrelid AND (i.indisvalid OR x.relkind = 'I') AND i.indpred IS NULL AND i.indnkeyatts >= cardinality(k.conkey) AND (m.amname = 'btree' OR (m.amname = 'hash' AND cardinality(k.conkey) = 1))
                  AND k.conkey::int4[] <@ ARRAY(SELECT i.indkey[g]::int4 FROM generate_series(0, cardinality(k.conkey) - 1) g))
             ORDER BY 1, 2",
            &[&schema],
        )
        .await?;
    for r in &rows {
        let (table, name, columns): (String, String, Vec<String>) = (r.get(0), r.get(1), r.get(2));
        let list = columns.iter().map(|c| q(c)).collect::<Vec<_>>().join(", ");
        findings.push(Finding {
            kind: FindingKind::MissingForeignKeyIndex,
            detail: format!("foreign key \"{name}\" on ({}) has no index that starts with those columns: deleting or changing a row it points at reads the whole table", columns.join(", ")),
            sql: format!("CREATE INDEX ON {}.{} ({list})", q(schema), q(&table)),
            table,
            index: name,
        });
    }
    findings.sort_by(|a, b| a.table.cmp(&b.table));

    let rows = b
        .query(
            "SELECT s.relname::text, s.indexrelname::text FROM pg_catalog.pg_stat_user_indexes s JOIN pg_catalog.pg_index i ON i.indexrelid = s.indexrelid
             WHERE s.schemaname = $1 AND s.idx_scan = 0 AND NOT i.indisunique AND NOT i.indisreplident AND i.indisvalid AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_constraint k WHERE k.conindid = i.indexrelid) ORDER BY pg_catalog.pg_relation_size(s.indexrelid) DESC, 1, 2",
            &[&schema],
        )
        .await?;
    let unused = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
    let info = b
        .query("SELECT (SELECT pg_catalog.to_char(stats_reset, 'YYYY-MM-DD HH24:MI') FROM pg_catalog.pg_stat_database WHERE datname = pg_catalog.current_database()), (SELECT count(*) FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = $1 AND c.relkind IN ('r','p') AND NOT c.relispartition)", &[&schema])
        .await?;
    let since = info[0].get::<_, Option<String>>(0).map_or_else(|| "since the statistics began".to_string(), |t| format!("since {t}, when the statistics were last reset"));
    Ok(Advice {
        findings,
        unused,
        unused_note: format!("Unused means: no query on this server has read the index {since}. A replica counts its own reads, and a rarely used index may serve a monthly report: check both before dropping one. Largest first; unique indexes are not listed."),
        tables: info[0].get::<_, i64>(1) as usize,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ix(name: &str, keys: &[&str]) -> Index {
        let keys: Vec<String> = keys.iter().map(|k| k.to_string()).collect();
        Index { table: "t".into(), name: name.into(), unique: false, fixed: false, valid: true, method: "btree".into(), shown: keys.clone(), columns: keys.iter().map(|k| k.as_bytes()[0] as i32).collect(), keys, included: vec![], predicate: String::new() }
    }
    fn found(list: &[Index]) -> Vec<(String, FindingKind)> {
        analyze("s", list).into_iter().map(|f| (f.index, f.kind)).collect()
    }

    #[test]
    fn exactly_one_of_a_set_of_equal_indexes_stays() {
        assert_eq!(found(&[ix("a", &["x"]), ix("b", &["x"]), ix("c", &["x"])]), [("b".to_string(), FindingKind::Duplicate), ("c".into(), FindingKind::Duplicate)]);
        // the unique one stays wherever it stands, and a constraint's index is never dropped
        assert_eq!(found(&[ix("a", &["x"]), Index { unique: true, ..ix("u", &["x"]) }]), [("a".to_string(), FindingKind::Duplicate)]);
        assert_eq!(found(&[Index { unique: true, ..ix("u", &["x"]) }, Index { unique: true, fixed: true, ..ix("pk", &["x"]) }]), [("u".to_string(), FindingKind::Duplicate)]);
        assert!(found(&[Index { unique: true, fixed: true, ..ix("a", &["x"]) }, Index { unique: true, fixed: true, ..ix("b", &["x"]) }]).is_empty());
    }

    #[test]
    fn only_an_index_that_loses_nothing_is_redundant() {
        assert_eq!(found(&[ix("a", &["x"]), ix("ab", &["x", "y"]), ix("abc", &["x", "y", "z"])]), [("a".to_string(), FindingKind::Redundant), ("ab".into(), FindingKind::Redundant)]);
        assert!(found(&[Index { unique: true, ..ix("u", &["x"]) }, ix("ab", &["x", "y"])]).is_empty(), "a unique index enforces something");
        assert!(found(&[ix("a", &["x"]), Index { predicate: "y > 1".into(), ..ix("ab", &["x", "y"]) }]).is_empty(), "a partial index does not have every row");
        assert!(found(&[ix("a", &["x"]), Index { method: "gin".into(), ..ix("g", &["x", "y"]) }]).is_empty());
        assert!(found(&[ix("a", &["x 1"]), ix("ab", &["x 2", "y"])]).is_empty(), "another operator class or direction");
        // included columns are only kept if the other index has them too
        let including = || Index { included: vec![b'y' as i32], ..ix("i", &["x"]) };
        assert_eq!(found(&[including(), ix("a", &["x"])]), [("a".to_string(), FindingKind::Duplicate)]);
        assert_eq!(found(&[including(), ix("xy", &["x", "y"])]), [("i".to_string(), FindingKind::Redundant)]);
        assert!(found(&[including(), ix("xz", &["x", "z"])]).is_empty());
        // an unfinished index covers nothing
        assert_eq!(found(&[ix("a", &["x"]), Index { valid: false, ..ix("b", &["x"]) }]), [("b".to_string(), FindingKind::Invalid)]);
    }
}
