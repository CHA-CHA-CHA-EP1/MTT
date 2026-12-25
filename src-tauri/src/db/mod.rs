pub mod queries;
pub mod schema;

pub use queries::{Job, Segment};

use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use thiserror::Error;

pub type DbPool = Pool<SqliteConnectionManager>;

#[derive(Error, Debug)]
pub enum DbError {
    #[error("sqlite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("pool error: {0}")]
    Pool(#[from] r2d2::Error),
}

pub fn new_pool(path: &str) -> Result<DbPool, DbError> {
    let manager = SqliteConnectionManager::file(path).with_init(|conn| {
        conn.execute_batch(schema::CREATE_TABLES)?;
        // migrations — ignore errors if column already exists
        conn.execute("ALTER TABLE jobs ADD COLUMN summary TEXT", []).ok();
        conn.execute("ALTER TABLE jobs ADD COLUMN recording_window TEXT", []).ok();
        conn.execute("ALTER TABLE jobs ADD COLUMN error_message TEXT", []).ok();
        // redesign migrations: spaces + folders
        conn.execute("ALTER TABLE jobs ADD COLUMN space_id TEXT", []).ok();
        conn.execute("ALTER TABLE jobs ADD COLUMN folder_id TEXT", []).ok();
        conn.execute("ALTER TABLE jobs ADD COLUMN title TEXT", []).ok();
        conn.execute("ALTER TABLE spaces ADD COLUMN pinned INTEGER NOT NULL DEFAULT 0", []).ok();
        conn.execute("ALTER TABLE jobs ADD COLUMN notes TEXT", []).ok();
        conn.execute("ALTER TABLE recording_chunks ADD COLUMN transcribed INTEGER NOT NULL DEFAULT 0", []).ok();
        conn.execute("ALTER TABLE jobs ADD COLUMN duration_secs REAL", []).ok();
        // provenance of corrected_text: 'user' (manual edit) | 'ai'; NULL = legacy/none
        conn.execute("ALTER TABLE segments ADD COLUMN corrected_by TEXT", []).ok();
        // who spoke: NULL = captured (system) audio, 'me' = local microphone
        conn.execute("ALTER TABLE segments ADD COLUMN speaker TEXT", []).ok();
        // migrate existing projects → spaces (idempotent: INSERT OR IGNORE)
        conn.execute_batch(
            "INSERT OR IGNORE INTO spaces (id, name, created_at)
             SELECT id, name, created_at FROM projects;
             UPDATE jobs SET space_id = project_id WHERE space_id IS NULL;"
        ).ok();
        // ensure all spaces have a matching projects row (jobs.project_id FK requires it)
        conn.execute(
            "INSERT OR IGNORE INTO projects (id, name, created_at) SELECT id, name, created_at FROM spaces",
            [],
        ).ok();
        // indexes run after migrations so space_id etc. are guaranteed to exist
        conn.execute_batch("
            CREATE INDEX IF NOT EXISTS idx_jobs_space_id        ON jobs(space_id);
            CREATE INDEX IF NOT EXISTS idx_jobs_status          ON jobs(status);
            CREATE INDEX IF NOT EXISTS idx_segments_job_id      ON segments(job_id);
            CREATE INDEX IF NOT EXISTS idx_recording_chunks_job ON recording_chunks(job_id);
            CREATE INDEX IF NOT EXISTS idx_folders_space_id     ON folders(space_id);
        ").ok();
        Ok(())
    });
    let pool = Pool::builder().max_size(5).build(manager)?;
    Ok(pool)
}
