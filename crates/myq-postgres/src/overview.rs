//! What the Properties and Diagram views show about one table or view, and its CREATE script. PostgreSQL has no SHOW CREATE TABLE: the
//! script is put together from the definitions the server itself writes (`pg_get_constraintdef` and the like).

use crate::backend::{explain, PgBackend};
use crate::grid::q;
use myq_driver::{ColumnFull, Constraint, ForeignKey, IndexDetail, PartitionInfo, TableInfo, TableOverview, TriggerInfo};
use tokio_postgres::types::ToSql;
use tokio_postgres::{Client, Row};

async fn rows(c: &Client, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Result<Vec<Row>, String> {
    c.query(sql, params).await.map_err(|e| explain(e).0)
}

/// Everything the views show. A table that is not there comes back without columns.
pub async fn table_overview(b: &PgBackend, schema: &str, table: &str) -> Result<TableOverview, String> {
    let c = b.reading().await.map_err(|e| e.0)?;
    let out = read(&c, schema, table).await;
    b.give_back(c).await;
    out
}

const COLUMNS_OF: &str = "ARRAY(SELECT a.attname::text FROM unnest(k.conkey) WITH ORDINALITY u(num, ord) JOIN pg_catalog.pg_attribute a ON a.attrelid = k.conrelid AND a.attnum = u.num ORDER BY u.ord)";

async fn read(c: &Client, schema: &str, table: &str) -> Result<TableOverview, String> {
    let mut o = TableOverview::default();
    let found = rows(
        c,
        "SELECT c.oid, c.relkind::text, c.relispartition, c.relpersistence::text, COALESCE(pg_catalog.obj_description(c.oid, 'pg_class'), ''), pg_catalog.pg_get_userbyid(c.relowner)::text,
            COALESCE((SELECT t.spcname::text FROM pg_catalog.pg_tablespace t WHERE t.oid = c.reltablespace), 'default'), c.relrowsecurity, c.reloptions
         FROM pg_catalog.pg_class c JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = $1 AND c.relname = $2 AND c.relkind IN ('r', 'p', 'v', 'm', 'f')",
        &[&schema, &table],
    )
    .await?;
    let Some(row) = found.first() else { return Ok(o) };
    let oid: u32 = row.get(0);
    let relkind: String = row.get(1);
    let is_partition: bool = row.get(2);
    let unlogged = row.get::<_, String>(3) == "u";
    let row_security: bool = row.get(7);
    let options: Vec<String> = row.get::<_, Option<Vec<String>>>(8).unwrap_or_default();
    let is_view = matches!(relkind.as_str(), "v" | "m");
    let stored = matches!(relkind.as_str(), "r" | "p" | "m");
    o.info = TableInfo {
        is_view,
        partitioned: relkind == "p",
        comment: row.get(4),
        owner: Some(row.get(5)),
        kind: Some(
            match relkind.as_str() {
                "v" => "view",
                "m" => "materialized view",
                "f" => "foreign table",
                "p" if is_partition => "partition, itself partitioned",
                "p" => "partitioned table",
                _ if is_partition => "partition",
                _ if unlogged => "table, unlogged",
                _ => "table",
            }
            .to_string(),
        ),
        ..Default::default()
    };
    if stored {
        statistics(c, oid, &mut o.info).await?;
        o.info.facts.push(("Tablespace".into(), row.get(6)));
        if !options.is_empty() {
            o.info.facts.push(("Storage options".into(), options.join(", ")));
        }
        if row_security {
            o.info.facts.push(("Row level security".into(), "on".into()));
        }
    }

    let found = rows(
        c,
        "SELECT a.attname::text, a.attnum::int8, pg_catalog.format_type(a.atttypid, a.atttypmod), a.attnotnull,
            CASE WHEN EXISTS (SELECT 1 FROM pg_catalog.pg_index i WHERE i.indrelid = a.attrelid AND i.indisprimary AND a.attnum = ANY(i.indkey)) THEN 'PRI'
                 WHEN EXISTS (SELECT 1 FROM pg_catalog.pg_index i WHERE i.indrelid = a.attrelid AND i.indisunique AND i.indpred IS NULL AND i.indnkeyatts = 1 AND i.indkey[0] = a.attnum) THEN 'UNI'
                 WHEN EXISTS (SELECT 1 FROM pg_catalog.pg_index i WHERE i.indrelid = a.attrelid AND i.indkey[0] = a.attnum) THEN 'MUL' ELSE '' END,
            pg_catalog.pg_get_expr(d.adbin, d.adrelid), a.attidentity::text, a.attgenerated::text, COALESCE(pg_catalog.col_description(a.attrelid, a.attnum), '')
         FROM pg_catalog.pg_attribute a LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
         WHERE a.attrelid = $1 AND a.attnum > 0 AND NOT a.attisdropped ORDER BY a.attnum",
        &[&oid],
    )
    .await?;
    for r in &found {
        let default: Option<String> = r.get(5);
        let extra = match (r.get::<_, String>(6).as_str(), r.get::<_, String>(7).as_str()) {
            ("a", _) => "identity, always",
            ("d", _) => "identity, by default",
            (_, "s") => "generated, stored",
            (_, "v") => "generated, virtual",
            _ if default.as_deref().is_some_and(|d| d.starts_with("nextval(")) => "auto_increment",
            _ => "",
        };
        o.columns.push(ColumnFull {
            name: r.get(0),
            ordinal: r.get::<_, i64>(1) as u64,
            column_type: r.get(2),
            nullable: !r.get::<_, bool>(3),
            key: r.get(4),
            default,
            extra: extra.into(),
            comment: r.get(8),
        });
    }

    let found = rows(
        c,
        "SELECT x.relname::text, i.indisunique, i.indisprimary, m.amname::text,
            ARRAY(SELECT pg_catalog.pg_get_indexdef(i.indexrelid, k, true) FROM generate_series(1, i.indnkeyatts::int) k ORDER BY k),
            ARRAY(SELECT pg_catalog.pg_get_indexdef(i.indexrelid, k, true) FROM generate_series(i.indnkeyatts::int + 1, i.indnatts::int) k ORDER BY k), pg_catalog.pg_get_expr(i.indpred, i.indrelid, true)
         FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class x ON x.oid = i.indexrelid JOIN pg_catalog.pg_am m ON m.oid = x.relam WHERE i.indrelid = $1 ORDER BY NOT i.indisprimary, 1",
        &[&oid],
    )
    .await?;
    for r in &found {
        let mut kind = r.get::<_, String>(3).to_ascii_uppercase();
        let included: Vec<String> = r.get(5);
        if !included.is_empty() {
            kind += &format!(", includes {}", included.join(", "));
        }
        if let Some(only) = r.get::<_, Option<String>>(6) {
            kind += &format!(", where {only}");
        }
        o.indexes.push(IndexDetail { name: if r.get(2) { "PRIMARY".into() } else { r.get(0) }, unique: r.get(1), kind, columns: r.get(4) });
    }

    let found = rows(
        c,
        &format!(
            "SELECT k.conname::text, k.contype::text, COALESCE({COLUMNS_OF}, '{{}}'), pg_catalog.pg_get_constraintdef(k.oid, true)
             FROM pg_catalog.pg_constraint k WHERE k.conrelid = $1 AND k.contype IN ('p', 'u', 'f', 'c', 'x') ORDER BY k.contype <> 'p', 1"
        ),
        &[&oid],
    )
    .await?;
    for r in &found {
        let kind = match r.get::<_, String>(1).as_str() {
            "p" => "PRIMARY KEY",
            "u" => "UNIQUE",
            "f" => "FOREIGN KEY",
            "c" => "CHECK",
            _ => "EXCLUDE",
        };
        o.constraints.push(Constraint { name: r.get(0), kind: kind.into(), columns: r.get(2), definition: Some(r.get(3)) });
    }

    o.outgoing = foreign_keys(c, oid, true).await?;
    o.incoming = foreign_keys(c, oid, false).await?;

    let found = rows(
        c,
        "SELECT t.tgname::text, t.tgtype::int4, pg_catalog.pg_get_triggerdef(t.oid, true), t.tgenabled::text FROM pg_catalog.pg_trigger t WHERE t.tgrelid = $1 AND NOT t.tgisinternal ORDER BY 1",
        &[&oid],
    )
    .await?;
    for r in &found {
        let bits: i32 = r.get(1);
        let timing = if bits & 64 != 0 { "INSTEAD OF" } else if bits & 2 != 0 { "BEFORE" } else { "AFTER" };
        let events: Vec<&str> = [(4, "INSERT"), (16, "UPDATE"), (8, "DELETE"), (32, "TRUNCATE")].into_iter().filter(|(b, _)| bits & b != 0).map(|(_, e)| e).collect();
        let off = if r.get::<_, String>(3) == "D" { " (disabled)" } else { "" };
        o.triggers.push(TriggerInfo { name: r.get(0), timing: format!("{timing}{off}"), event: events.join(", "), statement: r.get(2) });
    }

    let mut partition_key = None;
    if relkind == "p" {
        let key: String = rows(c, "SELECT pg_catalog.pg_get_partkeydef($1)", &[&oid]).await?[0].get(0);
        let found = rows(
            c,
            "SELECT n.nspname::text, c.relname::text, pg_catalog.pg_get_expr(c.relpartbound, c.oid), c.reltuples::float8, pg_catalog.pg_table_size(c.oid)
             FROM pg_catalog.pg_inherits i JOIN pg_catalog.pg_class c ON c.oid = i.inhrelid JOIN pg_catalog.pg_namespace n ON n.oid = c.relnamespace WHERE i.inhparent = $1 ORDER BY 1, 2",
            &[&oid],
        )
        .await?;
        for r in &found {
            let (space, name): (String, String) = (r.get(0), r.get(1));
            o.partitions.push(PartitionInfo {
                name: if space == schema { name } else { format!("{space}.{name}") },
                method: Some(key.clone()),
                expression: r.get(2),
                rows: estimate(r.get(3)),
                data_length: r.get::<_, Option<i64>>(4).map(|n| n.max(0) as u64),
            });
        }
        partition_key = Some(key);
    }

    // the script names everything in full, so that it can run whatever schema comes first
    c.batch_execute("SET LOCAL search_path TO ''").await.map_err(|e| explain(e).0)?;
    o.ddl = match relkind.as_str() {
        "v" | "m" => Some(view_script(c, oid, schema, table, &relkind).await?),
        "r" | "p" => Some(table_script(c, oid, schema, table, &o.info, is_partition, unlogged, &options, partition_key, row_security).await?),
        _ => None,
    };
    Ok(o)
}

/// -1 means the table was never analysed.
fn estimate(n: f64) -> Option<u64> {
    (n >= 0.0).then_some(n as u64)
}

/// Sizes and the server's counters; those of a partitioned table are the sums of its partitions.
async fn statistics(c: &Client, oid: u32, info: &mut TableInfo) -> Result<(), String> {
    let found = rows(
        c,
        "WITH parts AS (SELECT $1::oid AS oid UNION SELECT p.relid::oid FROM pg_catalog.pg_partition_tree($1::oid::regclass) p)
         SELECT (SELECT CASE WHEN min(k.reltuples) >= 0 THEN sum(k.reltuples)::float8 ELSE -1 END FROM parts JOIN pg_catalog.pg_class k USING (oid) WHERE k.relkind <> 'p'),
            (SELECT sum(pg_catalog.pg_table_size(oid))::int8 FROM parts), (SELECT sum(pg_catalog.pg_indexes_size(oid))::int8 FROM parts),
            sum(s.n_dead_tup)::int8, sum(s.seq_scan)::int8, sum(s.idx_scan)::int8, sum(s.n_tup_ins)::int8, sum(s.n_tup_upd)::int8, sum(s.n_tup_del)::int8,
            to_char(max(GREATEST(s.last_vacuum, s.last_autovacuum)), 'YYYY-MM-DD HH24:MI:SS'), to_char(max(GREATEST(s.last_analyze, s.last_autoanalyze)), 'YYYY-MM-DD HH24:MI:SS')
         FROM pg_catalog.pg_stat_all_tables s WHERE s.relid IN (SELECT oid FROM parts)",
        &[&oid],
    )
    .await?;
    let r = &found[0];
    let size = |i: usize| r.get::<_, Option<i64>>(i).map(|n| n.max(0) as u64);
    info.rows = r.get::<_, Option<f64>>(0).and_then(estimate);
    info.data_length = size(1);
    info.index_length = size(2);
    info.avg_row_length = match (info.data_length, info.rows) {
        (Some(bytes), Some(n)) if n > 0 => Some(bytes / n),
        _ => None,
    };
    for (i, label) in [(3, "Dead rows"), (4, "Full scans"), (5, "Index scans"), (6, "Rows inserted"), (7, "Rows updated"), (8, "Rows deleted")] {
        if let Some(n) = size(i) {
            info.facts.push((label.into(), n.to_string()));
        }
    }
    for (i, label) in [(9, "Last vacuum"), (10, "Last analyze")] {
        info.facts.push((label.into(), r.get::<_, Option<String>>(i).unwrap_or_else(|| "never".into())));
    }
    Ok(())
}

/// The foreign keys of the table (`own`), or those that point at it. PostgreSQL keeps extra copies of a key for every partition on either
/// side; a copy whose original already belongs to this table is left out.
async fn foreign_keys(c: &Client, oid: u32, own: bool) -> Result<Vec<ForeignKey>, String> {
    let side = if own { "conrelid" } else { "confrelid" };
    let found = rows(
        c,
        &format!(
            "SELECT k.conname::text, n.nspname::text, t.relname::text, {COLUMNS_OF}, rn.nspname::text, r.relname::text,
                ARRAY(SELECT a.attname::text FROM unnest(k.confkey) WITH ORDINALITY u(num, ord) JOIN pg_catalog.pg_attribute a ON a.attrelid = k.confrelid AND a.attnum = u.num ORDER BY u.ord),
                k.confupdtype::text, k.confdeltype::text
             FROM pg_catalog.pg_constraint k JOIN pg_catalog.pg_class t ON t.oid = k.conrelid JOIN pg_catalog.pg_namespace n ON n.oid = t.relnamespace
             JOIN pg_catalog.pg_class r ON r.oid = k.confrelid JOIN pg_catalog.pg_namespace rn ON rn.oid = r.relnamespace
             WHERE k.contype = 'f' AND k.{side} = $1 AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_constraint p WHERE p.oid = k.conparentid AND p.{side} = k.{side}) ORDER BY 2, 3, 1"
        ),
        &[&oid],
    )
    .await?;
    let rule = |code: String| crate::designer::action(&code).sql().to_string();
    Ok(found
        .iter()
        .map(|r| ForeignKey {
            name: r.get(0),
            schema: r.get(1),
            table: r.get(2),
            columns: r.get(3),
            ref_schema: r.get(4),
            ref_table: r.get(5),
            ref_columns: r.get(6),
            on_update: rule(r.get(7)),
            on_delete: rule(r.get(8)),
        })
        .collect())
}

fn text(s: &str) -> String {
    // written so that it reads the same whatever standard_conforming_strings says
    if s.contains('\\') { format!("E'{}'", s.replace('\\', "\\\\").replace('\'', "''")) } else { format!("'{}'", s.replace('\'', "''")) }
}

async fn view_script(c: &Client, oid: u32, schema: &str, name: &str, relkind: &str) -> Result<String, String> {
    let body: String = rows(c, "SELECT pg_catalog.pg_get_viewdef($1::oid, true)", &[&oid]).await?[0].get(0);
    let mut out = vec![format!("CREATE {}VIEW {}.{} AS\n{}", if relkind == "m" { "MATERIALIZED " } else { "OR REPLACE " }, q(schema), q(name), body.trim_end().trim_end_matches(';'))];
    if relkind == "m" {
        out.extend(index_scripts(c, oid).await?);
    }
    Ok(out.join(";\n\n"))
}

/// The indexes no constraint makes and no parent table hands down.
async fn index_scripts(c: &Client, oid: u32) -> Result<Vec<String>, String> {
    let found = rows(
        c,
        "SELECT pg_catalog.pg_get_indexdef(i.indexrelid) FROM pg_catalog.pg_index i JOIN pg_catalog.pg_class x ON x.oid = i.indexrelid
         WHERE i.indrelid = $1 AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_constraint k WHERE k.conindid = i.indexrelid AND k.contype IN ('p', 'u', 'x'))
           AND NOT EXISTS (SELECT 1 FROM pg_catalog.pg_inherits h WHERE h.inhrelid = i.indexrelid) ORDER BY x.relname",
        &[&oid],
    )
    .await?;
    Ok(found.iter().map(|r| r.get(0)).collect())
}

#[allow(clippy::too_many_arguments)]
async fn table_script(c: &Client, oid: u32, schema: &str, table: &str, info: &TableInfo, is_partition: bool, unlogged: bool, options: &[String], partition_key: Option<String>, row_security: bool) -> Result<String, String> {
    let target = format!("{}.{}", q(schema), q(table));
    let parents = rows(
        c,
        "SELECT i.inhparent::regclass::text, pg_catalog.pg_get_expr(c.relpartbound, c.oid) FROM pg_catalog.pg_inherits i JOIN pg_catalog.pg_class c ON c.oid = i.inhrelid WHERE i.inhrelid = $1 ORDER BY i.inhseqno",
        &[&oid],
    )
    .await?;
    let mut head = format!("CREATE {}TABLE {target}", if unlogged { "UNLOGGED " } else { "" });
    let mut lines: Vec<String> = Vec::new();
    if !is_partition {
        let found = rows(
            c,
            "SELECT a.attname::text, pg_catalog.format_type(a.atttypid, a.atttypmod), a.attnotnull, pg_catalog.pg_get_expr(d.adbin, d.adrelid), a.attidentity::text, a.attgenerated::text,
                CASE WHEN a.attcollation <> t.typcollation THEN (SELECT pg_catalog.quote_ident(n.nspname) || '.' || pg_catalog.quote_ident(l.collname) FROM pg_catalog.pg_collation l JOIN pg_catalog.pg_namespace n ON n.oid = l.collnamespace WHERE l.oid = a.attcollation) END,
                CASE WHEN a.attidentity = '' AND a.atttypid IN (20, 21, 23) AND pg_catalog.pg_get_serial_sequence($2, a.attname) IS NOT NULL
                     THEN pg_catalog.pg_get_expr(d.adbin, d.adrelid) = 'nextval(' || pg_catalog.quote_literal(pg_catalog.pg_get_serial_sequence($2, a.attname)) || '::regclass)' END
             FROM pg_catalog.pg_attribute a JOIN pg_catalog.pg_type t ON t.oid = a.atttypid LEFT JOIN pg_catalog.pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum
             WHERE a.attrelid = $1 AND a.attnum > 0 AND NOT a.attisdropped AND a.attislocal ORDER BY a.attnum",
            &[&oid, &target],
        )
        .await?;
        for r in &found {
            let (name, column_type, not_null, expr): (String, String, bool, Option<String>) = (r.get(0), r.get(1), r.get(2), r.get(3));
            let serial = not_null && r.get::<_, Option<bool>>(7).unwrap_or(false);
            let shown = match column_type.as_str() {
                "bigint" if serial => "bigserial",
                "smallint" if serial => "smallserial",
                _ if serial => "serial",
                other => other,
            };
            let mut line = format!("  {} {shown}", q(&name));
            if let Some(collation) = r.get::<_, Option<String>>(6) {
                line += &format!(" COLLATE {collation}");
            }
            match (r.get::<_, String>(4).as_str(), r.get::<_, String>(5).as_str(), expr) {
                ("a", ..) => line += " GENERATED ALWAYS AS IDENTITY",
                ("d", ..) => line += " GENERATED BY DEFAULT AS IDENTITY",
                (_, "s", Some(e)) => line += &format!(" GENERATED ALWAYS AS ({e}) STORED"),
                (_, "v", Some(e)) => line += &format!(" GENERATED ALWAYS AS ({e}) VIRTUAL"),
                (_, _, Some(e)) if !serial => line += &format!(" DEFAULT {e}"),
                _ => {}
            }
            if not_null && !serial {
                line += " NOT NULL";
            }
            lines.push(line);
        }
    }
    let found = rows(
        c,
        "SELECT pg_catalog.quote_ident(k.conname), pg_catalog.pg_get_constraintdef(k.oid) FROM pg_catalog.pg_constraint k
         WHERE k.conrelid = $1 AND k.contype IN ('p', 'u', 'f', 'c', 'x') AND k.conislocal AND k.conparentid = 0 ORDER BY k.contype <> 'p', k.contype = 'f', k.conname",
        &[&oid],
    )
    .await?;
    lines.extend(found.iter().map(|r| format!("  CONSTRAINT {} {}", r.get::<_, String>(0), r.get::<_, String>(1))));
    if is_partition {
        let (parent, bound): (String, Option<String>) = parents.first().map(|r| (r.get(0), r.get(1))).unwrap_or_default();
        head += &format!(" PARTITION OF {parent}");
        if !lines.is_empty() {
            head += &format!(" (\n{}\n)", lines.join(",\n"));
        }
        head += &format!(" {}", bound.unwrap_or_else(|| "DEFAULT".into()));
    } else {
        head += &if lines.is_empty() { " ()".to_string() } else { format!(" (\n{}\n)", lines.join(",\n")) };
        if !parents.is_empty() {
            head += &format!(" INHERITS ({})", parents.iter().map(|r| r.get::<_, String>(0)).collect::<Vec<_>>().join(", "));
        }
    }
    if let Some(key) = partition_key {
        head += &format!(" PARTITION BY {key}");
    }
    if !options.is_empty() {
        head += &format!(" WITH ({})", options.join(", "));
    }
    let mut out = vec![head];
    out.extend(index_scripts(c, oid).await?);
    if !info.comment.is_empty() {
        out.push(format!("COMMENT ON TABLE {target} IS {}", text(&info.comment)));
    }
    let found = rows(
        c,
        "SELECT a.attname::text, pg_catalog.col_description(a.attrelid, a.attnum) FROM pg_catalog.pg_attribute a WHERE a.attrelid = $1 AND a.attnum > 0 AND NOT a.attisdropped AND pg_catalog.col_description(a.attrelid, a.attnum) IS NOT NULL ORDER BY a.attnum",
        &[&oid],
    )
    .await?;
    out.extend(found.iter().map(|r| format!("COMMENT ON COLUMN {target}.{} IS {}", q(&r.get::<_, String>(0)), text(&r.get::<_, String>(1)))));
    // a trigger a partitioned table hands down comes with the partition (tgisinternal says so up to PostgreSQL 14, tgparentid after)
    let found = rows(
        c,
        "SELECT pg_catalog.pg_get_triggerdef(t.oid) FROM pg_catalog.pg_trigger t WHERE t.tgrelid = $1 AND NOT t.tgisinternal AND t.tgparentid = 0 ORDER BY t.tgname",
        &[&oid],
    )
    .await?;
    out.extend(found.iter().map(|r| r.get::<_, String>(0)));
    if row_security {
        out.push(format!("-- the policies are not part of this script\nALTER TABLE {target} ENABLE ROW LEVEL SECURITY"));
    }
    Ok(out.join(";\n\n"))
}
