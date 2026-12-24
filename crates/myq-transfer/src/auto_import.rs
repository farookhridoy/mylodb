//! Importing a file with nobody to answer questions (a scheduled import): CSV, TSV, JSON or JSON Lines into an existing table, the
//! columns matched to the file's header by name. It stops at the first bad row and undoes everything.

use crate::{import_csv, json_to_csv, preview_csv, sniff_delimiter, CsvFormat, Error, ImportMode, ImportPlan, ImportResult, ProgressFn, Result, NULL_TEXT};
use myq_driver::mysql_async::prelude::Queryable;
use myq_driver::Conn;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

/// For each header, the table column with that name (case and surrounding spaces ignored), or `None` when there is none.
pub fn map_by_header(headers: &[String], columns: &[String]) -> Vec<Option<String>> {
    headers.iter().map(|h| columns.iter().find(|c| c.eq_ignore_ascii_case(h.trim())).cloned()).collect()
}

/// The result of the import, and the names in the file's header that no column of the table has (they were not loaded).
pub struct AutoImport {
    pub result: ImportResult,
    pub skipped: Vec<String>,
}

/// A file ready to be loaded as CSV. A JSON file is converted into a temporary one, which is removed with this value.
pub struct ReadyFile {
    path: PathBuf,
    temporary: bool,
    pub format: CsvFormat,
    headers: Vec<String>,
}

impl Drop for ReadyFile {
    fn drop(&mut self) {
        if self.temporary {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

impl ReadyFile {
    pub fn open(path: &Path) -> Result<ReadyFile> {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        let mut file = ReadyFile { path: path.to_path_buf(), temporary: false, format: CsvFormat::default(), headers: vec![] };
        if matches!(ext.as_str(), "json" | "jsonl" | "ndjson") {
            file.path = std::env::temp_dir().join(format!("mylodb_auto_{}_{}.csv", std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)));
            file.temporary = true;
            json_to_csv(path, &file.path)?;
            file.format.null_text = Some(NULL_TEXT.into());
        } else {
            file.format.delimiter = sniff_delimiter(path)?;
        }
        file.headers = preview_csv(&file.path, &file.format, 1)?.headers;
        Ok(file)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The import into a table with these columns, and the names in the header that none of them has.
    pub fn plan(&self, database: &str, table: &str, columns: &[String], mode: ImportMode, replace_all: bool) -> Result<(ImportPlan, Vec<String>)> {
        if columns.is_empty() {
            return Err(Error::Invalid(format!("table `{database}`.`{table}` does not exist")));
        }
        let mapping = map_by_header(&self.headers, columns);
        if mapping.iter().all(Option::is_none) {
            return Err(Error::Invalid(format!("no name in the file's first row matches a column of `{table}`")));
        }
        let skipped = self.headers.iter().zip(&mapping).filter(|(_, m)| m.is_none()).map(|(h, _)| h.clone()).collect();
        Ok((ImportPlan { database: database.into(), table: table.into(), mapping, mode, batch_rows: 500, stop_on_error: true, truncate_first: false, empty_as_null: true, disable_fk_checks: false, delete_first: replace_all }, skipped))
    }
}

#[allow(clippy::too_many_arguments)]
pub async fn import_file(conn: &mut Conn, path: &Path, database: &str, table: &str, mode: ImportMode, replace_all: bool, progress: ProgressFn<'_>, cancel: &AtomicBool) -> Result<AutoImport> {
    let file = ReadyFile::open(path)?;
    let columns: Vec<String> = conn
        .exec("SELECT COLUMN_NAME FROM information_schema.COLUMNS WHERE TABLE_SCHEMA=? AND TABLE_NAME=? AND EXTRA NOT IN ('VIRTUAL GENERATED','STORED GENERATED') ORDER BY ORDINAL_POSITION", (database, table))
        .await?;
    let (plan, skipped) = file.plan(database, table, &columns, mode, replace_all)?;
    let result = import_csv(conn, file.path(), &file.format, &plan, progress, cancel).await?;
    Ok(AutoImport { result, skipped })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn headers_find_columns_by_name() {
        let cols = vec!["id".to_string(), "Total".to_string()];
        let m = map_by_header(&[" ID ".into(), "total".into(), "extra".into()], &cols);
        assert_eq!(m, vec![Some("id".into()), Some("Total".into()), None]);
    }
}
