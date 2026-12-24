/// How an engine spells SQL: quoting and paging. Everything that builds SQL text for an engine goes through its dialect.
pub trait Dialect: Send + Sync {
    /// A quoted identifier (a database, table, column or routine name).
    fn quote_ident(&self, ident: &str) -> String;
    /// A quoted string literal that survives a round trip.
    fn quote_string(&self, s: &str) -> String;
    /// The clause that returns `limit` rows starting at `offset` (`LIMIT 10 OFFSET 20`).
    fn limit_offset(&self, limit: u64, offset: u64) -> String;
    /// `column` matches a `LIKE` pattern (already quoted) without regard to case, whatever the column's type.
    fn like(&self, column: &str, pattern: &str) -> String {
        format!("{column} LIKE {pattern}")
    }
}

/// MySQL and MariaDB.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct MySql;

impl Dialect for MySql {
    fn quote_ident(&self, ident: &str) -> String {
        format!("`{}`", ident.replace('`', "``"))
    }

    /// Backslash, quote, NUL and Ctrl-Z are escaped (the last two would otherwise travel as raw control characters).
    fn quote_string(&self, s: &str) -> String {
        let mut out = String::with_capacity(s.len() + 2);
        out.push('\'');
        for c in s.chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                '\'' => out.push_str("''"),
                '\0' => out.push_str("\\0"),
                '\u{1a}' => out.push_str("\\Z"),
                c => out.push(c),
            }
        }
        out.push('\'');
        out
    }

    fn limit_offset(&self, limit: u64, offset: u64) -> String {
        format!("LIMIT {limit} OFFSET {offset}")
    }
}

/// SQLite: identifiers in double quotes, strings in single quotes with no backslash escapes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Sqlite;

impl Dialect for Sqlite {
    fn quote_ident(&self, ident: &str) -> String {
        format!("\"{}\"", ident.replace('"', "\"\""))
    }

    fn quote_string(&self, s: &str) -> String {
        format!("'{}'", s.replace('\'', "''"))
    }

    fn limit_offset(&self, limit: u64, offset: u64) -> String {
        format!("LIMIT {limit} OFFSET {offset}")
    }
}

/// PostgreSQL: identifiers in double quotes, strings in single quotes (`standard_conforming_strings`, the default since 9.1).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Postgres;

impl Dialect for Postgres {
    fn quote_ident(&self, ident: &str) -> String {
        format!("\"{}\"", ident.replace('"', "\"\""))
    }

    /// NUL cannot be stored in a PostgreSQL string at all, so it is dropped.
    fn quote_string(&self, s: &str) -> String {
        format!("'{}'", s.replace('\0', "").replace('\'', "''"))
    }

    /// `LIKE` minds the case here, and works on text only.
    fn like(&self, column: &str, pattern: &str) -> String {
        format!("{column}::text ILIKE {pattern}")
    }

    fn limit_offset(&self, limit: u64, offset: u64) -> String {
        format!("LIMIT {limit} OFFSET {offset}")
    }
}

/// A quoted MySQL identifier.
pub fn q(ident: &str) -> String {
    MySql.quote_ident(ident)
}

/// A quoted MySQL string literal.
pub fn lit(s: &str) -> String {
    MySql.quote_string(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mysql_quoting_is_byte_for_byte_what_the_crates_used_to_write() {
        assert_eq!(q("orders"), "`orders`");
        assert_eq!(q("we`ird"), "`we``ird`");
        assert_eq!(q(""), "``");
        assert_eq!(q("odd name; DROP"), "`odd name; DROP`");
        assert_eq!(lit("plain"), "'plain'");
        assert_eq!(lit("O'Neil"), "'O''Neil'");
        assert_eq!(lit("a\\b"), "'a\\\\b'");
        assert_eq!(lit("日本語 ✓"), "'日本語 ✓'");
    }

    #[test]
    fn control_characters_in_a_literal_are_escaped() {
        assert_eq!(lit("a\0b"), "'a\\0b'");
        assert_eq!(lit("a\u{1a}b"), "'a\\Zb'");
    }

    #[test]
    fn sqlite_quoting() {
        assert_eq!(Sqlite.quote_ident("orders"), "\"orders\"");
        assert_eq!(Sqlite.quote_ident("we\"ird"), "\"we\"\"ird\"");
        assert_eq!(Sqlite.quote_ident("back`tick"), "\"back`tick\"");
        assert_eq!(Sqlite.quote_string("O'Neil"), "'O''Neil'");
        assert_eq!(Sqlite.quote_string("a\\b"), "'a\\b'", "backslash is an ordinary character in SQLite");
    }

    #[test]
    fn postgres_quoting() {
        assert_eq!(Postgres.quote_ident("Odd \"name\""), "\"Odd \"\"name\"\"\"");
        assert_eq!(Postgres.quote_string("O'Neil \\ x"), "'O''Neil \\ x'");
    }

    #[test]
    fn paging_clause() {
        assert_eq!(MySql.limit_offset(501, 0), "LIMIT 501 OFFSET 0");
        assert_eq!(MySql.limit_offset(10, 40), "LIMIT 10 OFFSET 40");
    }
}
