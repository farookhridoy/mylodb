//! Mistakes in a script, found by asking the server to parse each statement without running it: syntax, and names that do not exist.

use crate::backend::PgBackend;
use crate::split::split;
use myq_sql::{DiagSeverity, Diagnostic};
use std::time::{Duration, Instant};
use tokio_postgres::error::{ErrorPosition, SqlState};

/// What is worth underlining while typing. Anything else (a lock that is taken, a parameter without a type) stays quiet.
const NAMES: [SqlState; 9] = [
    SqlState::UNDEFINED_TABLE,
    SqlState::UNDEFINED_COLUMN,
    SqlState::UNDEFINED_FUNCTION,
    SqlState::UNDEFINED_OBJECT,
    SqlState::AMBIGUOUS_COLUMN,
    SqlState::DUPLICATE_ALIAS,
    SqlState::GROUPING_ERROR,
    SqlState::DATATYPE_MISMATCH,
    SqlState::INVALID_SCHEMA_NAME,
];

/// The bytes to underline from `at`: a word, a quoted name, or one character.
fn token(sql: &str, at: usize) -> usize {
    let rest = &sql[at..];
    let Some(first) = rest.chars().next() else { return at };
    let word = |c: char| c.is_alphanumeric() || c == '_';
    if first == '"' {
        return rest[1..].find('"').map_or(sql.len(), |n| at + n + 2);
    }
    if word(first) {
        return at + rest.find(|c| !word(c) && c != '.').unwrap_or(rest.len());
    }
    at + first.len_utf8()
}

/// After one of these the later statements may use names, or a search path, that do not exist yet.
fn changes_names(sql: &str) -> bool {
    let word = sql.split(|c: char| !c.is_ascii_alphabetic()).next().unwrap_or("").to_ascii_uppercase();
    matches!(word.as_str(), "CREATE" | "ALTER" | "DROP" | "SET" | "RESET" | "DO" | "CALL" | "IMPORT") || (word == "SELECT" && sql.to_ascii_uppercase().contains("INTO"))
}

pub async fn diagnose(b: &PgBackend, schema: Option<&str>, sql: &str) -> Result<Vec<Diagnostic>, String> {
    let b = match schema.filter(|s| !s.is_empty()) {
        Some(s) => b.with_schema(s),
        None => b.clone(),
    };
    let client = b.reading().await.map_err(|e| e.0)?;
    let mut out = Vec::new();
    // parsing takes a brief shared lock on the tables: never wait for one
    if client.batch_execute("SET LOCAL lock_timeout = '300ms'; SET LOCAL statement_timeout = '2s'").await.is_ok() {
        let started = Instant::now();
        let mut names_known = true;
        for s in split(sql) {
            if started.elapsed() > Duration::from_secs(3) || client.batch_execute("SAVEPOINT checked").await.is_err() {
                break;
            }
            if let Err(e) = client.prepare(&s.text).await {
                if let Some(d) = e.as_db_error() {
                    let syntax = *d.code() == SqlState::SYNTAX_ERROR;
                    // an unfinished statement is still being typed
                    let unfinished = syntax && d.message().contains("at end of input");
                    if let (Some(ErrorPosition::Original(p)), true) = (d.position(), !unfinished && (syntax || (names_known && NAMES.contains(d.code())))) {
                        // the position counts characters, from 1
                        let at = s.text.char_indices().nth(*p as usize - 1).map_or(s.text.len(), |(i, _)| i);
                        let (from, to) = (s.start + at, s.start + token(&s.text, at));
                        let utf16 = |byte: usize| sql[..byte].encode_utf16().count();
                        let message = match d.hint() {
                            Some(h) => format!("{} ({h})", d.message()),
                            None => d.message().to_string(),
                        };
                        out.push(Diagnostic { from: utf16(from), to: utf16(to), severity: DiagSeverity::Error, message });
                    }
                }
                if client.batch_execute("ROLLBACK TO SAVEPOINT checked").await.is_err() {
                    break;
                }
            }
            names_known &= !changes_names(&s.text);
        }
    }
    b.give_back(client).await;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_underlined_part_is_a_word_a_quoted_name_or_a_character() {
        let part = |s: &str, at: usize| s[at..token(s, at)].to_string();
        assert_eq!(part("SELECT nme FROM t", 7), "nme");
        assert_eq!(part("SELECT a.b, c", 7), "a.b");
        assert_eq!(part("FROM \"No table\" x", 5), "\"No table\"");
        assert_eq!(part("SELECT )", 7), ")");
        assert_eq!(part("SELECT é", 7), "é");
        assert_eq!(part("SELECT", 6), "");
    }
}
