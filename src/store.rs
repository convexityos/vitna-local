//! Crash-safe WAL-journaled SQLite crawl job persistence for `vitna-local serve --db`.
//!
//! When `--db <path>` is omitted, `serve` stays strictly in-memory with zero disk
//! writes. When `--db <path>` is provided, jobs, crawled pages, errors, robots
//! exclusions, and timestamps are persisted to SQLite in WAL mode so jobs remain
//! readable across process restarts.

use std::path::Path;
use std::sync::Mutex;

use chrono::Utc;
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct StoredJobSlice {
    pub id: String,
    pub url: String,
    pub status: String,
    pub created_at: String,
    pub updated_at: String,
    pub pages: Vec<Value>,
    pub total_pages: usize,
    pub errors: Vec<Value>,
    pub robots_blocked: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct StoredJobCancel {
    pub id: String,
    pub status: String,
    pub pages: Vec<Value>,
    pub errors: Vec<Value>,
}

pub struct JobStore {
    conn: Mutex<Connection>,
}

fn validate_db_path(path: &Path) -> Result<(), String> {
    let raw = path
        .to_str()
        .ok_or_else(|| "database path must be valid UTF-8".to_string())?;
    if raw.trim().is_empty() {
        return Err("database path must not be empty".into());
    }
    if raw.chars().any(|c| c.is_control()) {
        return Err("database path must not contain control characters".into());
    }
    Ok(())
}

impl JobStore {
    /// Open or create a WAL-journaled SQLite database at `path` and initialize schema.
    pub fn open(path: &Path) -> Result<Self, String> {
        validate_db_path(path)?;
        let is_memory = path.as_os_str() == ":memory:";
        if !is_memory {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent).map_err(|e| {
                        format!(
                            "failed creating parent directory for database {}: {e}",
                            path.display()
                        )
                    })?;
                }
            }
        }

        let conn = if is_memory {
            Connection::open_in_memory()
        } else {
            Connection::open(path)
        }
        .map_err(|e| format!("failed opening SQLite database {}: {e}", path.display()))?;

        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA busy_timeout = 5000;

             CREATE TABLE IF NOT EXISTS crawl_jobs (
                 id TEXT PRIMARY KEY,
                 url TEXT NOT NULL,
                 status TEXT NOT NULL,
                 created_at TEXT NOT NULL,
                 updated_at TEXT NOT NULL,
                 errors_json TEXT NOT NULL DEFAULT '[]',
                 robots_blocked_json TEXT NOT NULL DEFAULT '[]'
             );

             CREATE TABLE IF NOT EXISTS crawl_pages (
                 job_id TEXT NOT NULL,
                 seq INTEGER NOT NULL,
                 url TEXT NOT NULL,
                 doc_json TEXT NOT NULL,
                 created_at TEXT NOT NULL,
                 PRIMARY KEY (job_id, seq),
                 FOREIGN KEY (job_id) REFERENCES crawl_jobs(id) ON DELETE CASCADE
             );

             CREATE INDEX IF NOT EXISTS idx_crawl_pages_job_seq
                 ON crawl_pages(job_id, seq);",
        )
        .map_err(|e| format!("failed initializing SQLite schema: {e}"))?;

        // Any job left in `running` state from a prior process no longer has an active worker.
        let now_iso = Utc::now().to_rfc3339();
        conn.execute(
            "UPDATE crawl_jobs SET status = 'interrupted', updated_at = ?1 WHERE status = 'running'",
            params![now_iso],
        )
        .map_err(|e| format!("failed reconciling prior running jobs: {e}"))?;

        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    pub fn insert_job(
        &self,
        id: &str,
        url: &str,
        status: &str,
        created_at: &str,
        updated_at: &str,
    ) -> Result<(), String> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| "database lock poisoned".to_string())?;
        conn.execute(
            "INSERT INTO crawl_jobs (id, url, status, created_at, updated_at, errors_json, robots_blocked_json)
             VALUES (?1, ?2, ?3, ?4, ?5, '[]', '[]')",
            params![id, url, status, created_at, updated_at],
        )
        .map_err(|e| format!("failed inserting crawl job: {e}"))?;
        Ok(())
    }

    pub fn append_page(
        &self,
        job_id: &str,
        seq: usize,
        doc: &Value,
        updated_at: &str,
    ) -> Result<(), String> {
        let doc_json =
            serde_json::to_string(doc).map_err(|e| format!("failed serializing crawl page: {e}"))?;
        let page_url = doc
            .get("url")
            .and_then(Value::as_str)
            .unwrap_or("");
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| "database lock poisoned".to_string())?;
        let tx = conn
            .transaction()
            .map_err(|e| format!("failed starting SQLite transaction: {e}"))?;
        tx.execute(
            "INSERT OR REPLACE INTO crawl_pages (job_id, seq, url, doc_json, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![job_id, seq as i64, page_url, doc_json, updated_at],
        )
        .map_err(|e| format!("failed inserting crawl page: {e}"))?;
        tx.execute(
            "UPDATE crawl_jobs SET updated_at = ?1 WHERE id = ?2",
            params![updated_at, job_id],
        )
        .map_err(|e| format!("failed updating crawl job timestamp: {e}"))?;
        tx.commit()
            .map_err(|e| format!("failed committing crawl page: {e}"))?;
        Ok(())
    }

    pub fn finish_job(
        &self,
        job_id: &str,
        status: &str,
        errors: &[Value],
        robots_blocked: &[String],
        updated_at: &str,
    ) -> Result<(), String> {
        let errors_json = serde_json::to_string(errors)
            .map_err(|e| format!("failed serializing crawl errors: {e}"))?;
        let robots_json = serde_json::to_string(robots_blocked)
            .map_err(|e| format!("failed serializing robots exclusions: {e}"))?;
        let conn = self
            .conn
            .lock()
            .map_err(|_| "database lock poisoned".to_string())?;
        conn.execute(
            "UPDATE crawl_jobs
             SET status = ?1, errors_json = ?2, robots_blocked_json = ?3, updated_at = ?4
             WHERE id = ?5 AND status != 'cancelled'",
            params![status, errors_json, robots_json, updated_at, job_id],
        )
        .map_err(|e| format!("failed finalizing crawl job: {e}"))?;
        Ok(())
    }

    pub fn cancel_job(
        &self,
        job_id: &str,
        updated_at: &str,
    ) -> Result<Option<StoredJobCancel>, String> {
        let mut conn = self
            .conn
            .lock()
            .map_err(|_| "database lock poisoned".to_string())?;
        let tx = conn
            .transaction()
            .map_err(|e| format!("failed starting cancel transaction: {e}"))?;

        let row: Option<(String, String)> = tx
            .query_row(
                "SELECT status, errors_json FROM crawl_jobs WHERE id = ?1",
                params![job_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| format!("failed loading crawl job for cancel: {e}"))?;

        let Some((mut status, errors_json)) = row else {
            return Ok(None);
        };

        if status == "running" {
            status = "cancelled".to_string();
            tx.execute(
                "UPDATE crawl_jobs SET status = 'cancelled', updated_at = ?1 WHERE id = ?2",
                params![updated_at, job_id],
            )
            .map_err(|e| format!("failed updating cancelled status: {e}"))?;
        }

        let mut pages = Vec::new();
        {
            let mut stmt = tx
                .prepare("SELECT doc_json FROM crawl_pages WHERE job_id = ?1 ORDER BY seq ASC")
                .map_err(|e| format!("failed preparing cancel pages query: {e}"))?;
            let rows = stmt
                .query_map(params![job_id], |r| r.get::<_, String>(0))
                .map_err(|e| format!("failed querying cancel pages: {e}"))?;
            for item in rows {
                let raw = item.map_err(|e| format!("failed reading page json: {e}"))?;
                let val: Value = serde_json::from_str(&raw)
                    .map_err(|e| format!("corrupt page json in SQLite: {e}"))?;
                pages.push(val);
            }
        }

        tx.commit()
            .map_err(|e| format!("failed committing cancel transaction: {e}"))?;

        let errors: Vec<Value> = serde_json::from_str(&errors_json).unwrap_or_default();
        Ok(Some(StoredJobCancel {
            id: job_id.to_string(),
            status,
            pages,
            errors,
        }))
    }

    pub fn get_job_slice(
        &self,
        job_id: &str,
        offset: usize,
        limit: usize,
    ) -> Result<Option<StoredJobSlice>, String> {
        let conn = self
            .conn
            .lock()
            .map_err(|_| "database lock poisoned".to_string())?;

        let row: Option<(String, String, String, String, String, String)> = conn
            .query_row(
                "SELECT url, status, created_at, updated_at, errors_json, robots_blocked_json
                 FROM crawl_jobs WHERE id = ?1",
                params![job_id],
                |r| {
                    Ok((
                        r.get(0)?,
                        r.get(1)?,
                        r.get(2)?,
                        r.get(3)?,
                        r.get(4)?,
                        r.get(5)?,
                    ))
                },
            )
            .optional()
            .map_err(|e| format!("failed querying crawl job: {e}"))?;

        let Some((url, status, created_at, updated_at, errors_json, robots_json)) = row else {
            return Ok(None);
        };

        let total_pages: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM crawl_pages WHERE job_id = ?1",
                params![job_id],
                |r| r.get(0),
            )
            .map_err(|e| format!("failed counting crawl pages: {e}"))?;
        let total_pages = total_pages.max(0) as usize;
        let clamped_offset = offset.min(total_pages);

        let mut pages = Vec::new();
        {
            let mut stmt = conn
                .prepare(
                    "SELECT doc_json FROM crawl_pages
                     WHERE job_id = ?1 ORDER BY seq ASC LIMIT ?2 OFFSET ?3",
                )
                .map_err(|e| format!("failed preparing page slice query: {e}"))?;
            let rows = stmt
                .query_map(
                    params![job_id, limit as i64, clamped_offset as i64],
                    |r| r.get::<_, String>(0),
                )
                .map_err(|e| format!("failed querying crawl page slice: {e}"))?;
            for item in rows {
                let raw = item.map_err(|e| format!("failed reading page json: {e}"))?;
                let val: Value = serde_json::from_str(&raw)
                    .map_err(|e| format!("corrupt page json in SQLite: {e}"))?;
                pages.push(val);
            }
        }

        let errors: Vec<Value> = serde_json::from_str(&errors_json).unwrap_or_default();
        let robots_blocked: Vec<String> = serde_json::from_str(&robots_json).unwrap_or_default();

        Ok(Some(StoredJobSlice {
            id: job_id.to_string(),
            url,
            status,
            created_at,
            updated_at,
            pages,
            total_pages,
            errors,
            robots_blocked,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn temp_db_path(label: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "vitna-local-store-{label}-{}.sqlite3",
            uuid::Uuid::new_v4()
        ))
    }

    fn cleanup_db(path: &Path) {
        let _ = std::fs::remove_file(path);
        let wal = std::path::PathBuf::from(format!("{}-wal", path.display()));
        let shm = std::path::PathBuf::from(format!("{}-shm", path.display()));
        let _ = std::fs::remove_file(wal);
        let _ = std::fs::remove_file(shm);
    }

    #[test]
    fn persists_jobs_and_pages_across_reopen() {
        let path = temp_db_path("reopen");
        {
            let store = JobStore::open(&path).unwrap();
            store
                .insert_job(
                    "job-1",
                    "https://example.com/",
                    "running",
                    "2026-12-03T00:00:00Z",
                    "2026-12-03T00:00:00Z",
                )
                .unwrap();
            for i in 0..3 {
                store
                    .append_page(
                        "job-1",
                        i,
                        &json!({
                            "url": format!("https://example.com/p{i}"),
                            "markdown": format!("# Page {i}"),
                        }),
                        "2026-12-03T00:00:01Z",
                    )
                    .unwrap();
            }
            store
                .finish_job(
                    "job-1",
                    "completed",
                    &[json!({ "url": "https://example.com/err", "code": "target_http_error" })],
                    &["https://example.com/secret".to_string()],
                    "2026-12-03T00:00:02Z",
                )
                .unwrap();
        }

        // Reopen fresh handle simulating process restart.
        let reopened = JobStore::open(&path).unwrap();
        let slice = reopened.get_job_slice("job-1", 1, 2).unwrap().unwrap();
        assert_eq!(slice.id, "job-1");
        assert_eq!(slice.status, "completed");
        assert_eq!(slice.url, "https://example.com/");
        assert_eq!(slice.created_at, "2026-12-03T00:00:00Z");
        assert_eq!(slice.updated_at, "2026-12-03T00:00:02Z");
        assert_eq!(slice.total_pages, 3);
        assert_eq!(slice.pages.len(), 2);
        assert_eq!(slice.pages[0]["url"], "https://example.com/p1");
        assert_eq!(slice.pages[1]["url"], "https://example.com/p2");
        assert_eq!(slice.errors.len(), 1);
        assert_eq!(slice.robots_blocked, vec!["https://example.com/secret"]);

        drop(reopened);
        cleanup_db(&path);
    }

    #[test]
    fn marks_stale_running_jobs_interrupted_on_reopen() {
        let path = temp_db_path("interrupted");
        {
            let store = JobStore::open(&path).unwrap();
            store
                .insert_job(
                    "job-crash",
                    "https://example.com/",
                    "running",
                    "2026-12-03T00:00:00Z",
                    "2026-12-03T00:00:00Z",
                )
                .unwrap();
            store
                .append_page(
                    "job-crash",
                    0,
                    &json!({ "url": "https://example.com/", "markdown": "# Home" }),
                    "2026-12-03T00:00:01Z",
                )
                .unwrap();
        }

        let reopened = JobStore::open(&path).unwrap();
        let slice = reopened.get_job_slice("job-crash", 0, 10).unwrap().unwrap();
        assert_eq!(slice.status, "interrupted");
        assert_eq!(slice.total_pages, 1);
        assert_eq!(slice.pages[0]["markdown"], "# Home");

        drop(reopened);
        cleanup_db(&path);
    }

    #[test]
    fn cancel_preserves_status_against_late_finish() {
        let store = JobStore::open(Path::new(":memory:")).unwrap();
        store
            .insert_job(
                "job-cancel",
                "https://example.com/",
                "running",
                "2026-12-03T00:00:00Z",
                "2026-12-03T00:00:00Z",
            )
            .unwrap();
        let cancelled = store
            .cancel_job("job-cancel", "2026-12-03T00:00:01Z")
            .unwrap()
            .unwrap();
        assert_eq!(cancelled.status, "cancelled");

        // Late finish must not overwrite cancelled state.
        store
            .finish_job("job-cancel", "completed", &[], &[], "2026-12-03T00:00:02Z")
            .unwrap();
        let after = store.get_job_slice("job-cancel", 0, 10).unwrap().unwrap();
        assert_eq!(after.status, "cancelled");
    }

    #[test]
    fn rejects_empty_and_control_char_db_paths() {
        assert!(JobStore::open(Path::new("")).is_err());
        assert!(JobStore::open(Path::new("   ")).is_err());
        assert!(JobStore::open(Path::new("bad\npath.db")).is_err());
    }
}
