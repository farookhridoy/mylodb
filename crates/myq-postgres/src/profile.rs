//! Profile: where the time of a SELECT went. PostgreSQL has no stage list, so the measured plan is used: each step's own time (its
//! total without the steps below it), and the blocks and rows the statement went through.

use crate::backend::PgBackend;
use crate::explain::measured_plan;
use myq_profile::{Counter, ProfileResult, Stage};
use serde_json::Value;
use std::collections::HashMap;

fn number(node: &Value, key: &str) -> f64 {
    node.get(key).and_then(Value::as_f64).unwrap_or(0.0)
}

fn text<'a>(node: &'a Value, key: &str) -> Option<&'a str> {
    node.get(key).and_then(Value::as_str)
}

fn children(node: &Value) -> impl Iterator<Item = &Value> {
    node.get("Plans").and_then(Value::as_array).into_iter().flatten()
}

/// Wall-clock time of a step and everything below it. The server reports the average of one loop, and the workers of a parallel step
/// (`processes`) each count as loops although they ran side by side.
fn total(node: &Value, processes: f64) -> f64 {
    number(node, "Actual Total Time") * number(node, "Actual Loops") / processes
}

/// The name of the `WITH` query a node computes, if it does.
fn cte(node: &Value) -> Option<&str> {
    text(node, "Subplan Name")?.strip_prefix("CTE ")
}

#[derive(Default)]
struct Walk {
    stages: Vec<Stage>,
    /// Time of each `WITH` query: the server counts it in the step that reads the query first, not in the step it hangs on.
    ctes: HashMap<String, f64>,
    removed: f64,
    scanned: f64,
    disk_sorts: i64,
    workers: i64,
}

impl Walk {
    fn step(&mut self, node: &Value, processes: f64) {
        let kind = text(node, "Node Type").unwrap_or("Step");
        let launched = number(node, "Workers Launched");
        self.workers += launched as i64;
        let below = if kind.starts_with("Gather") { processes * (launched + 1.0) } else { processes };
        for c in children(node) {
            if let Some(name) = cte(c) {
                self.ctes.insert(name.to_string(), total(c, below));
            }
        }
        let loops = number(node, "Actual Loops");
        if loops > 0.0 {
            let mut own = total(node, processes) - children(node).filter(|c| cte(c).is_none()).map(|c| total(c, below)).sum::<f64>();
            if let Some(t) = text(node, "CTE Name").and_then(|n| self.ctes.remove(n)) {
                own -= t;
            }
            let mut name = kind.to_string();
            if let Some(i) = text(node, "Index Name") {
                name.push_str(&format!(" using {i}"));
            }
            if let Some(t) = text(node, "Relation Name").or_else(|| text(node, "CTE Name")) {
                name.push_str(&format!(" on {t}"));
            }
            self.stages.push(Stage { name, ms: own.max(0.0) });
            let removed = (number(node, "Rows Removed by Filter") + number(node, "Rows Removed by Join Filter") + number(node, "Rows Removed by Index Recheck")) * loops;
            self.removed += removed;
            if kind == "Seq Scan" {
                self.scanned += number(node, "Actual Rows") * loops + removed;
            }
            if text(node, "Sort Space Type") == Some("Disk") {
                self.disk_sorts += 1;
            }
        }
        for c in children(node) {
            self.step(c, below);
        }
    }
}

fn read(doc: &Value) -> ProfileResult {
    let doc = doc.get(0).unwrap_or(doc);
    let empty = Value::Null;
    let plan = doc.get("Plan").unwrap_or(&empty);
    let planning = number(doc, "Planning Time");
    let mut w = Walk::default();
    w.step(plan, 1.0);
    let mut stages = vec![Stage { name: "Planning".into(), ms: planning }];
    stages.append(&mut w.stages);
    let block = |k: &str| number(plan, k) as i64;
    let counters = [
        ("Blocks found in memory", block("Shared Hit Blocks")),
        ("Blocks read from disk", block("Shared Read Blocks")),
        ("Blocks changed", block("Shared Dirtied Blocks")),
        ("Temporary blocks read", block("Temp Read Blocks")),
        ("Temporary blocks written", block("Temp Written Blocks")),
        ("Rows read by sequential scans", w.scanned.round() as i64),
        ("Rows read and thrown away", w.removed.round() as i64),
        ("Sorts that used the disk", w.disk_sorts),
        ("Parallel workers", w.workers),
    ];
    ProfileResult {
        elapsed_ms: (planning + number(doc, "Execution Time")).round() as u64,
        rows_returned: (number(plan, "Actual Rows") * number(plan, "Actual Loops")).round() as u64,
        stages,
        stages_note: None,
        counters: counters.into_iter().filter(|(_, v)| *v > 0).map(|(name, value)| Counter { name: name.into(), value }).collect(),
    }
}

/// Run a SELECT in a read-only transaction and report where its time went.
pub async fn profile(b: &PgBackend, schema: Option<&str>, sql: &str) -> Result<ProfileResult, String> {
    Ok(read(&measured_plan(b, schema, sql).await?))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ms(r: &ProfileResult, name: &str) -> f64 {
        r.stages.iter().find(|s| s.name == name).unwrap_or_else(|| panic!("{name} in {:?}", r.stages)).ms
    }

    #[test]
    fn a_step_shows_its_own_time_and_workers_run_side_by_side() {
        let r = read(&json!([{ "Planning Time": 1.0, "Execution Time": 101.0, "Plan": {
            "Node Type": "Gather", "Actual Total Time": 100.0, "Actual Loops": 1, "Actual Rows": 10, "Workers Launched": 1, "Shared Hit Blocks": 7,
            "Plans": [{ "Node Type": "Seq Scan", "Relation Name": "big", "Actual Total Time": 90.0, "Actual Loops": 2, "Actual Rows": 5, "Rows Removed by Filter": 45 }] } }]));
        assert_eq!((r.elapsed_ms, r.rows_returned), (102, 10));
        assert_eq!((ms(&r, "Planning"), ms(&r, "Gather"), ms(&r, "Seq Scan on big")), (1.0, 10.0, 90.0));
        let counter = |n: &str| r.counters.iter().find(|c| c.name == n).map(|c| c.value);
        assert_eq!((counter("Rows read by sequential scans"), counter("Rows read and thrown away"), counter("Parallel workers"), counter("Blocks found in memory"), counter("Blocks read from disk")), (Some(100), Some(90), Some(1), Some(7), None));
    }

    #[test]
    fn a_with_query_is_counted_once() {
        let r = read(&json!([{ "Planning Time": 0.0, "Execution Time": 50.0, "Plan": {
            "Node Type": "Aggregate", "Actual Total Time": 50.0, "Actual Loops": 1, "Actual Rows": 1, "Plans": [
                { "Node Type": "Seq Scan", "Subplan Name": "CTE recent", "Relation Name": "log", "Actual Total Time": 30.0, "Actual Loops": 1, "Actual Rows": 9 },
                { "Node Type": "CTE Scan", "CTE Name": "recent", "Actual Total Time": 45.0, "Actual Loops": 1, "Actual Rows": 9 }] } }]));
        assert_eq!((ms(&r, "Aggregate"), ms(&r, "CTE Scan on recent"), ms(&r, "Seq Scan on log")), (5.0, 15.0, 30.0));
    }
}
