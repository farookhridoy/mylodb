//! PostgreSQL behind the engine contract (`myq_core::Backend`): connect, browse, run SQL, page and edit rows, export. A connection is to one database; its
//! **schemas** are what the browser shows where MySQL shows databases.

mod admin;
mod backend;
mod designer;
mod dump;
mod explain;
mod objects;
pub mod plan;
mod edit;
mod export;
mod grid;
mod import;
mod roles;
mod split;
mod tls;

pub use admin::{kill, maintain, process_list, schema_sizes, server_home, server_info, set_setting, settings, status, top_statements, Home};
pub use backend::{probe, CancelToken, PgBackend, Probe, MAX_ROWS};
pub use designer::{apply_ddl, ddl_statements, read_table_def};
pub use dump::{dump, is_archive, restore, DumpContent, DumpFormat, DumpOptions, DumpResult, RestoreOptions, RestoreResult};
pub use explain::explain;
pub use objects::{drop_object_sql, object_script};
pub use edit::{apply_changes, preview_changes};
pub use export::{export_query, export_table};
pub use import::{create_table_for_import, import_csv};
pub use grid::{copies_of, count_rows, estimate_count, fetch_cell, fetch_page, lookup, table_meta, PgMeta};
pub use roles::{apply_role, drop_role_sql, grant_statements, grants_of, list_roles, role_statements, Grant, Role};
pub use split::{split, statement_at, Statement};
