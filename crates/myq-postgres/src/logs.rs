//! The server's log, read through SQL. PostgreSQL has no log table: the file it is writing now is read from its end, in whichever format
//! the server uses (JSON, CSV or plain text). It needs the logging collector and the right to read files on the server.

use crate::backend::PgBackend;
use myq_admin::{LogLine, SlowQuery};
use myq_core::{BackendError, BackendResult};

/// How much of the end of the file is read.
const TAIL: i64 = 4 * 1024 * 1024;

#[derive(Debug, Default, Clone, PartialEq)]
struct Entry {
    time: String,
    severity: String,
    /// User, database and process, or whatever the text format puts before the message.
    source: String,
    message: String,
    /// The statement an error came from, and its details.
    more: Vec<String>,
}

const SEVERITIES: [&str; 13] = ["LOG", "ERROR", "FATAL", "PANIC", "WARNING", "NOTICE", "INFO", "DEBUG", "DEBUG1", "DEBUG2", "DEBUG3", "DEBUG4", "DEBUG5"];
const ADDITIONS: [&str; 6] = ["DETAIL", "HINT", "QUERY", "CONTEXT", "STATEMENT", "LOCATION"];

fn level(severity: &str) -> &'static str {
    match severity {
        "ERROR" | "FATAL" | "PANIC" => "Error",
        "WARNING" => "Warning",
        _ => "Log",
    }
}

fn source(user: &str, db: &str, pid: &str) -> String {
    let who = match (user, db) {
        ("", "") => String::new(),
        (u, d) => format!("{u}@{d}"),
    };
    [who, if pid.is_empty() { String::new() } else { format!("[{pid}]") }].into_iter().filter(|s| !s.is_empty()).collect::<Vec<_>>().join(" ")
}

fn additions(parts: [(&str, &str); 4]) -> Vec<String> {
    parts.iter().filter(|p| !p.1.is_empty()).map(|(k, v)| format!("{k}: {v}")).collect()
}

fn parse_json(text: &str) -> Vec<Entry> {
    text.lines()
        .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
        .map(|v| {
            let t = |k: &str| v.get(k).map(|x| x.as_str().map_or_else(|| x.to_string(), str::to_string)).unwrap_or_default();
            Entry { time: t("timestamp"), severity: t("error_severity"), source: source(&t("user"), &t("dbname"), &t("pid")), message: t("message"), more: additions([("DETAIL", &t("detail")), ("HINT", &t("hint")), ("CONTEXT", &t("context")), ("STATEMENT", &t("statement"))]) }
        })
        .collect()
}

fn parse_csv(text: &str) -> Vec<Entry> {
    csv::ReaderBuilder::new()
        .has_headers(false)
        .flexible(true)
        .from_reader(text.as_bytes())
        .records()
        .filter_map(|r| r.ok())
        // the first piece may start inside a quoted value: only whole records have a known severity in its place
        .filter(|r| r.len() >= 20 && SEVERITIES.contains(&&r[11]))
        .map(|r| Entry { time: r[0].into(), severity: r[11].into(), source: source(&r[1], &r[2], &r[3]), message: r[13].into(), more: additions([("DETAIL", &r[14]), ("HINT", &r[15]), ("CONTEXT", &r[18]), ("STATEMENT", &r[19])]) })
        .collect()
}

/// The word before `:  ` where a message starts, and what stands on both sides of it.
fn split_line(line: &str) -> Option<(&str, &str, &str)> {
    let mut from = 0;
    while let Some(i) = line[from..].find(":  ") {
        let at = from + i;
        let start = line[..at].rfind(|c: char| !c.is_ascii_alphanumeric()).map_or(0, |p| p + 1);
        let word = &line[start..at];
        if SEVERITIES.contains(&word) || ADDITIONS.contains(&word) {
            return Some((&line[..start], word, &line[at + 3..]));
        }
        from = at + 3;
    }
    None
}

fn parse_text(text: &str) -> Vec<Entry> {
    let mut out: Vec<Entry> = Vec::new();
    // lines that go on start with a tab; `addition` says whether they belong to the message or to what follows it
    let mut addition = false;
    for line in text.lines() {
        if let Some(rest) = line.strip_prefix('\t') {
            if let Some(e) = out.last_mut() {
                let to = if addition { e.more.last_mut().unwrap_or(&mut e.message) } else { &mut e.message };
                to.push('\n');
                to.push_str(rest);
            }
            continue;
        }
        match split_line(line) {
            Some((prefix, word, message)) if SEVERITIES.contains(&word) => {
                addition = false;
                // the usual prefix starts with a time: 2026-12-26 09:15:01.123 CET [4711]
                let dated = prefix.len() >= 19 && prefix.is_char_boundary(19) && prefix.as_bytes()[..4].iter().all(u8::is_ascii_digit) && prefix.as_bytes()[4] == b'-' && prefix.as_bytes()[13] == b':';
                let end = if dated { prefix[19..].find([' ', '[']).map_or(prefix.len(), |i| 19 + i) } else { 0 };
                let end = if dated && prefix[end..].starts_with(' ') { prefix[end + 1..].find([' ', '[']).map_or(prefix.len(), |i| end + 1 + i) } else { end };
                out.push(Entry { time: prefix[..end].trim().into(), severity: word.into(), source: prefix[end..].trim().into(), message: message.into(), more: vec![] });
            }
            Some((_, word, message)) => {
                if let Some(e) = out.last_mut() {
                    e.more.push(format!("{word}: {message}"));
                    addition = true;
                }
            }
            None => {}
        }
    }
    out
}

/// The entries at the end of the current log file, newest first.
async fn entries(b: &PgBackend) -> BackendResult<Vec<Entry>> {
    let collector = b.query("SELECT pg_catalog.current_setting('logging_collector') = 'on', pg_catalog.current_setting('log_destination')", &[]).await?;
    let (on, destination): (bool, String) = (collector[0].get(0), collector[0].get(1));
    if !on {
        return Err(BackendError(format!("this server does not write its own log files (logging_collector is off, log_destination is {destination}): its messages go to the program that started it, such as Docker, systemd or a file named there. To read them here, switch logging_collector on in Settings and restart the server.")));
    }
    let denied = |e: BackendError| BackendError(format!("the log could not be read: {}. Reading it needs a superuser, or a role with pg_monitor and pg_read_server_files and the right to run pg_read_binary_file", e.0));
    for (format, parse) in [("jsonlog", parse_json as fn(&str) -> Vec<Entry>), ("csvlog", parse_csv), ("stderr", parse_text)] {
        if !destination.split(',').any(|d| d.trim() == format) {
            continue;
        }
        let file = b.query("SELECT pg_catalog.pg_current_logfile($1)", &[&format]).await.map_err(denied)?;
        let Some(file) = file[0].get::<_, Option<String>>(0) else { continue };
        let rows = b
            .query("SELECT pg_catalog.pg_read_binary_file($1, greatest(s.size - $2, 0), $2), s.size > $2 FROM pg_catalog.pg_stat_file($1) s", &[&file, &TAIL])
            .await
            .map_err(denied)?;
        let (bytes, cut): (Vec<u8>, bool) = (rows[0].get(0), rows[0].get(1));
        let text = String::from_utf8_lossy(&bytes);
        // a piece from the middle starts with half a line
        let text = if cut { text.split_once('\n').map_or("", |t| t.1) } else { &text };
        let mut out = parse(text);
        out.reverse();
        return Ok(out);
    }
    Err(BackendError(format!("the server has no log file open (log_destination is {destination})")))
}

pub async fn error_log(b: &PgBackend, limit: u32, levels: &[String], search: &str) -> BackendResult<Vec<LogLine>> {
    let needle = search.to_lowercase();
    Ok(entries(b)
        .await?
        .into_iter()
        .filter(|e| levels.is_empty() || levels.iter().any(|l| l == level(&e.severity)))
        .map(|e| LogLine { text: std::iter::once(e.message).chain(e.more).collect::<Vec<_>>().join("\n"), level: e.severity, time: e.time, source: e.source })
        .filter(|l| needle.is_empty() || l.text.to_lowercase().contains(&needle) || l.source.to_lowercase().contains(&needle))
        .take(limit.clamp(1, 2000) as usize)
        .collect())
}

/// `duration: 1234.5 ms  statement: SELECT …`, as `log_min_duration_statement` writes it: the milliseconds and the SQL.
fn slow_statement(message: &str) -> Option<(f64, &str)> {
    let (ms, rest) = message.strip_prefix("duration: ")?.split_once(" ms")?;
    let (what, sql) = rest.trim_start().split_once(": ")?;
    let kind = what.split(' ').next().unwrap_or("");
    // parse and bind are steps of the same statement; its running is what counts
    matches!(kind, "statement" | "execute" | "fastpath").then_some((ms.parse().ok()?, sql))
}

pub async fn slow_log(b: &PgBackend, limit: u32, search: &str) -> BackendResult<Vec<SlowQuery>> {
    let needle = search.to_lowercase();
    let out: Vec<SlowQuery> = entries(b)
        .await?
        .iter()
        .filter_map(|e| slow_statement(&e.message).map(|(ms, sql)| (e, ms, sql)))
        .filter(|(_, _, sql)| needle.is_empty() || sql.to_lowercase().contains(&needle))
        .take(limit.clamp(1, 1000) as usize)
        .map(|(e, ms, sql)| SlowQuery { start_time: e.time.clone(), user_host: e.source.clone(), query_time: format!("{:.3} s", ms / 1000.0), lock_time: String::new(), rows_sent: 0, rows_examined: 0, db: String::new(), sql_text: sql.to_string() })
        .collect();
    if out.is_empty() && search.is_empty() {
        let r = b.query("SELECT pg_catalog.current_setting('log_min_duration_statement')", &[]).await?;
        if r[0].get::<_, String>(0) == "-1" {
            return Err(BackendError("slow statements are not written to the log (log_min_duration_statement is -1). Set it in Settings to the time from which a statement counts as slow, such as 1s".into()));
        }
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_text_format_keeps_a_message_together() {
        let e = parse_text(
            "half a line\n2026-12-26 09:15:01.123 CET [4711] LOG:  database system is ready\n2026-12-26 09:15:02.000 CET [12] ann@shop ERROR:  relation \"x\" does not exist at character 15\n2026-12-26 09:15:02.000 CET [12] ann@shop STATEMENT:  SELECT *\n\tFROM x\n2026-12-26 09:15:03.000 CET [12] LOG:  duration: 1500.250 ms  statement: SELECT 1,\n\t  2\nno prefix WARNING:  careful\n",
        );
        assert_eq!(e.len(), 4, "{e:?}");
        assert_eq!((e[0].time.as_str(), e[0].source.as_str(), e[0].message.as_str()), ("2026-12-26 09:15:01.123 CET", "[4711]", "database system is ready"));
        assert_eq!((e[1].severity.as_str(), e[1].source.as_str(), e[1].more.join("|").as_str()), ("ERROR", "[12] ann@shop", "STATEMENT: SELECT *\nFROM x"));
        assert_eq!(slow_statement(&e[2].message), Some((1500.25, "SELECT 1,\n  2")));
        assert_eq!((e[3].time.as_str(), e[3].source.as_str(), level(&e[3].severity)), ("", "no prefix", "Warning"));
        // a message that looks like a severity further on stays one message
        assert_eq!(parse_text("2026-12-26 09:15:01 UTC [1] LOG:  said ERROR:  x")[0].message, "said ERROR:  x");
    }

    #[test]
    fn csv_and_json_are_read_and_a_cut_first_record_is_left_out() {
        let record = |sev: &str, msg: &str| format!("2026-12-26 09:15:01.123 CET,\"ann\",\"shop\",42,\"[local]\",s.1,3,\"SELECT\",2026-12-26 09:00:00 CET,3/1,0,{sev},42P01,\"{msg}\",\"more\",,,,,\"SELECT \"\"a\"\"\nFROM x\",8,,\"psql\",\"client backend\",,0\n");
        let e = parse_csv(&format!("rest of a value\",8,,\n{}{}", record("ERROR", "no \"\"x\"\""), record("LOG", "duration: 12.5 ms  execute s1: SELECT 1")));
        assert_eq!(e.len(), 2, "{e:?}");
        assert_eq!((e[0].message.as_str(), e[0].source.as_str(), e[0].more[1].as_str()), ("no \"x\"", "ann@shop [42]", "STATEMENT: SELECT \"a\"\nFROM x"));
        assert_eq!(slow_statement(&e[1].message), Some((12.5, "SELECT 1")));
        assert_eq!(slow_statement("duration: 3.1 ms"), None);
        assert_eq!(slow_statement("duration: 3.1 ms  bind s1: SELECT 1"), None);
        let e = parse_json("half\"}\n{\"timestamp\":\"t\",\"user\":\"ann\",\"dbname\":\"shop\",\"pid\":7,\"error_severity\":\"FATAL\",\"message\":\"bye\",\"hint\":\"h\"}\n");
        assert_eq!(e, [Entry { time: "t".into(), severity: "FATAL".into(), source: "ann@shop [7]".into(), message: "bye".into(), more: vec!["HINT: h".into()] }]);
    }
}
