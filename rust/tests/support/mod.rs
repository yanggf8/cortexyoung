//! Index health rows as cort versions before 2026-12-30 logged them. This version writes none, but
//! still uploads the ones a machine's `usage.db` already holds.

use cort::usage::{record_command_at, CommandRecord, HealthRow};
use rusqlite::{params, Connection};
use std::path::Path;

/// Appends one row to a database whose schema the product itself created.
pub fn insert_health_row(path: &Path, row: &HealthRow) -> rusqlite::Result<i64> {
    if !path.exists() {
        record_command_at(
            path,
            &CommandRecord {
                now_ms: row.ts,
                project_id: None,
                command: "schema".into(),
                args_summary: "{}".into(),
                status: "ok".into(),
                error_code: None,
                read_source: None,
                requested_content_mode: None,
                effective_content_mode: None,
                receipt_hit: None,
                index_stale: None,
                bytes_out: 0,
                saved_bytes: 0,
            },
        );
        Connection::open(path)?.execute("DELETE FROM command_log", [])?;
    }
    let conn = Connection::open(path)?;
    conn.execute(
        "INSERT INTO index_health_log
         (ts, machine_id, machine_source, root, local_project_id, project_id, status,
          error, fresh, chunks, relationships, not_chunked, real_gap, fts)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
        params![
            row.ts,
            row.machine_id,
            row.machine_source,
            row.root,
            row.local_project_id,
            row.project_id,
            row.status,
            row.error,
            row.fresh,
            row.chunks,
            row.relationships,
            row.not_chunked,
            row.real_gap,
            row.fts,
        ],
    )?;
    Ok(conn.last_insert_rowid())
}
