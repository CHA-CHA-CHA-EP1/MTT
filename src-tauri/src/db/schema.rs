pub const CREATE_TABLES: &str = "
PRAGMA journal_mode=WAL;
PRAGMA foreign_keys=ON;

CREATE TABLE IF NOT EXISTS projects (
    id         TEXT    PRIMARY KEY,
    name       TEXT    NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS jobs (
    id               TEXT    PRIMARY KEY,
    project_id       TEXT    NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    file_path        TEXT    NOT NULL,
    status           TEXT    NOT NULL DEFAULT 'pending',
    whisper_model    TEXT    NOT NULL,
    created_at       INTEGER NOT NULL,
    recording_window TEXT,
    summary          TEXT,
    error_message    TEXT,
    space_id         TEXT,
    folder_id        TEXT,
    title            TEXT,
    notes            TEXT
);

CREATE TABLE IF NOT EXISTS spaces (
    id         TEXT    PRIMARY KEY,
    name       TEXT    NOT NULL,
    created_at INTEGER NOT NULL,
    pinned     INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE IF NOT EXISTS folders (
    id         TEXT    PRIMARY KEY,
    space_id   TEXT    NOT NULL REFERENCES spaces(id) ON DELETE CASCADE,
    name       TEXT    NOT NULL,
    created_at INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS recording_chunks (
    id        INTEGER PRIMARY KEY AUTOINCREMENT,
    job_id    TEXT    NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    chunk_idx INTEGER NOT NULL,
    file_path TEXT    NOT NULL,
    transcribed INTEGER NOT NULL DEFAULT 0
);

-- Results of a refine pass wait here and are swapped into `segments` in one transaction,
-- so the live draft stays visible until the better transcript is complete.
CREATE TABLE IF NOT EXISTS refine_segments (
    id      INTEGER PRIMARY KEY AUTOINCREMENT,
    job_id  TEXT    NOT NULL,
    start   REAL    NOT NULL,
    end     REAL    NOT NULL,
    text    TEXT    NOT NULL,
    suspect INTEGER NOT NULL DEFAULT 0
);

-- Speaker turns from diarization of the captured audio. Kept apart from `segments` so labels
-- can be (re)applied whenever the transcript changes (live draft, refine, retranscribe).
CREATE TABLE IF NOT EXISTS speaker_turns (
    id      INTEGER PRIMARY KEY AUTOINCREMENT,
    job_id  TEXT    NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    start   REAL    NOT NULL,
    end     REAL    NOT NULL,
    speaker INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS segments (
    id             INTEGER PRIMARY KEY AUTOINCREMENT,
    job_id         TEXT    NOT NULL REFERENCES jobs(id) ON DELETE CASCADE,
    idx            INTEGER NOT NULL,
    start          REAL    NOT NULL,
    end            REAL    NOT NULL,
    text           TEXT    NOT NULL,
    corrected_text TEXT,
    corrected_by   TEXT,
    suspect        INTEGER NOT NULL DEFAULT 0,
    speaker        TEXT
);

CREATE VIRTUAL TABLE IF NOT EXISTS segments_fts USING fts5(
    text,
    corrected_text,
    content='segments',
    content_rowid='id'
);

CREATE TRIGGER IF NOT EXISTS segments_ai AFTER INSERT ON segments BEGIN
    INSERT INTO segments_fts(rowid, text, corrected_text)
    VALUES (new.id, new.text, new.corrected_text);
END;

CREATE TRIGGER IF NOT EXISTS segments_au AFTER UPDATE ON segments BEGIN
    INSERT INTO segments_fts(segments_fts, rowid, text, corrected_text)
    VALUES ('delete', old.id, old.text, old.corrected_text);
    INSERT INTO segments_fts(rowid, text, corrected_text)
    VALUES (new.id, new.text, new.corrected_text);
END;

CREATE TRIGGER IF NOT EXISTS segments_ad AFTER DELETE ON segments BEGIN
    INSERT INTO segments_fts(segments_fts, rowid, text, corrected_text)
    VALUES ('delete', old.id, old.text, old.corrected_text);
END;

";
