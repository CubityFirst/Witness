//! SQLite storage (rusqlite, WAL, external-content FTS5). All queries live
//! here; the rest of the app passes plain data types in and out.

use anyhow::{Context, Result};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;

/// Match markers used in FTS snippets; the frontend converts them to <mark>
/// elements. Control characters so transcript text can never contain them.
pub const SNIPPET_OPEN: &str = "\u{1}";
pub const SNIPPET_CLOSE: &str = "\u{2}";

#[derive(Debug, Clone, Default, Serialize)]
pub struct Meeting {
    pub id: i64,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub title: String,
    pub audio_path: Option<String>,
    pub duration_ms: Option<i64>,
    pub status: String,
    pub engine: Option<String>,
    pub trigger: String,
    pub notes: String,
    /// Who set `title` (see [`TitleSource`]): automation may only replace
    /// an automatic title, never one the user typed.
    pub title_source: String,
    /// AI-written notes (Markdown), '' when none.
    pub ai_summary: String,
    /// When `ai_summary` was written (RFC 3339).
    pub ai_summary_at: Option<String>,
    /// The meeting was retranscribed after `ai_summary` was written: the
    /// summary describes the previous transcript.
    pub ai_summary_stale: bool,
    /// Bumped by every `replace_transcript`: an AI summary is written only
    /// if the transcript it was made from is still the current one.
    pub transcript_rev: i64,
    /// The user skipped this meeting on Review speakers ("Skip meeting"):
    /// none of its speakers count as needing review.
    pub review_skipped: bool,
}

/// An automatic title change, applied only while the meeting still is what
/// the caller read: same row (`started_at` — ids are reused after a purge),
/// same title and same `title_source`.
#[derive(Debug, Clone, Copy)]
pub struct AutoTitle<'a> {
    pub started_at: &'a str,
    pub title: &'a str,
    pub source: &'a str,
    pub expected_title: &'a str,
    pub expected_source: &'a str,
}

/// `meetings.title_source` values.
pub struct TitleSource;

impl TitleSource {
    /// The "Meeting YYYY-MM-DD HH:MM" timestamp a recording starts with.
    pub const AUTO: &'static str = "auto";
    /// Read from the Teams call window (meeting_title.rs).
    pub const TEAMS: &'static str = "teams";
    /// Written by the AI assistant.
    pub const AI: &'static str = "ai";
    /// Typed by the user — and every pre-v6 title that was not a timestamp,
    /// since a v5 database cannot tell a Teams name from a rename.
    pub const USER: &'static str = "user";

    /// Titles the AI assistant may replace on its own.
    pub fn is_automatic(source: &str) -> bool {
        source == Self::AUTO || source == Self::TEAMS
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Bookmark {
    pub id: i64,
    pub meeting_id: i64,
    pub at_ms: i64,
    pub note: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct Speaker {
    pub id: i64,
    pub meeting_id: i64,
    pub label: String,
    pub display_name: String,
    /// Enrolled person this speaker was linked to (auto-match or rename).
    pub person_id: Option<i64>,
    /// True when display_name came from voice matching, not the user.
    pub auto_labeled: bool,
    /// The user doesn't know who this (unnamed) speaker is: not asked again.
    pub review_dismissed: bool,
}

#[derive(Debug, Clone, Serialize)]
pub struct Person {
    pub id: i64,
    pub name: String,
    /// Seconds of explicit, currently linked speech represented by this print.
    pub sample_seconds: f64,
    pub created_at: String,
    #[serde(skip)]
    pub embedding: Vec<f32>,
}

#[derive(Debug, Clone, Serialize)]
pub struct PersonMeetingStat {
    pub person_id: Option<i64>, // None = the local user ("Me")
    pub person_name: String,
    pub meeting_id: i64,
    pub meeting_title: String,
    pub started_at: String,
    pub duration_ms: i64,
    pub talk_ms: i64,
    pub words: i64,
    pub segments: i64,
}

/// One transcript line as the Stats page reads it (`Db::for_each_stats_segment`).
#[derive(Debug, Clone)]
pub struct StatsSegmentRow {
    pub meeting_id: i64,
    pub meeting_title: String,
    /// "mic" (Me) or "loopback".
    pub track: String,
    pub speaker_id: Option<i64>,
    pub speaker_name: Option<String>,
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
}

/// A speaker row ready for insertion alongside a new transcript.
#[derive(Debug, Clone)]
pub struct NewSpeaker {
    pub label: String,
    pub display_name: String,
    /// L2-normalized voice print of this speaker's speech in this meeting.
    pub embedding: Option<Vec<f32>>,
    /// Seconds of speech the embedding was computed from.
    pub emb_seconds: f64,
    pub person_id: Option<i64>,
    pub auto_labeled: bool,
}

#[cfg(test)]
pub type SpeakerEmbeddingRecord = (String, Option<Vec<f32>>, f64);

fn embedding_to_blob(e: &[f32]) -> Vec<u8> {
    e.iter().flat_map(|v| v.to_le_bytes()).collect()
}

fn blob_to_embedding(b: &[u8]) -> Vec<f32> {
    b.chunks_exact(4)
        .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
        .collect()
}

fn default_speaker_name(label: &str) -> String {
    if label == "me" {
        "Me".into()
    } else {
        label
            .strip_prefix('S')
            .map(|number| format!("Speaker {number}"))
            .unwrap_or_else(|| label.to_string())
    }
}

/// Rebuild a person's voice print from the explicit speaker links that still
/// exist outside the recycle bin. The people row is a cache of these source
/// rows, never an independently accumulated value.
fn recompute_person(tx: &rusqlite::Transaction<'_>, person_id: i64) -> Result<()> {
    let mut stmt = tx.prepare(
        "SELECT sp.embedding, sp.emb_seconds
         FROM speakers sp
         JOIN meetings m ON m.id = sp.meeting_id
         WHERE sp.person_id = ?1
           AND sp.auto_labeled = 0
           AND sp.label != 'me'
           AND sp.embedding IS NOT NULL
           AND sp.emb_seconds > 0
           AND m.deleted_at IS NULL",
    )?;
    let rows = stmt
        .query_map(params![person_id], |row| {
            Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, f64>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    drop(stmt);

    let mut weighted = Vec::<f64>::new();
    let mut total_seconds = 0.0f64;
    for (blob, seconds) in rows {
        let embedding = blob_to_embedding(&blob);
        if embedding.is_empty() {
            continue;
        }
        if weighted.is_empty() {
            weighted.resize(embedding.len(), 0.0);
        }
        anyhow::ensure!(
            weighted.len() == embedding.len(),
            "speaker embeddings for person {person_id} have inconsistent dimensions"
        );
        for (sum, value) in weighted.iter_mut().zip(embedding) {
            *sum += f64::from(value) * seconds;
        }
        total_seconds += seconds;
    }

    let mut embedding: Vec<f32> = weighted.into_iter().map(|value| value as f32).collect();
    let norm = embedding
        .iter()
        .map(|value| value * value)
        .sum::<f32>()
        .sqrt();
    if norm > 0.0 {
        for value in &mut embedding {
            *value /= norm;
        }
    }
    tx.execute(
        "UPDATE people SET embedding = ?2, sample_seconds = ?3 WHERE id = ?1",
        params![person_id, embedding_to_blob(&embedding), total_seconds],
    )?;
    Ok(())
}

fn meeting_person_ids(tx: &rusqlite::Transaction<'_>, meeting_id: i64) -> Result<HashSet<i64>> {
    let mut stmt = tx.prepare(
        "SELECT DISTINCT person_id FROM speakers
         WHERE meeting_id = ?1 AND person_id IS NOT NULL AND auto_labeled = 0",
    )?;
    let person_ids = stmt
        .query_map(params![meeting_id], |row| row.get(0))?
        .collect::<rusqlite::Result<HashSet<_>>>()?;
    Ok(person_ids)
}

#[derive(Debug, Clone, Serialize)]
pub struct Segment {
    pub id: i64,
    pub meeting_id: i64,
    pub speaker_id: Option<i64>,
    pub track: String,
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchHit {
    pub meeting_id: i64,
    pub meeting_title: String,
    pub started_at: String,
    pub segment_id: i64,
    pub start_ms: i64,
    pub speaker_name: Option<String>,
    pub snippet: String,
}

/// Remote speakers with less speech than this in a meeting are never asked
/// about: a second or two is usually a diarization stray, and too little
/// to recognise anyway.
pub const REVIEW_MIN_TALK_MS: i64 = 2_000;

/// Clips offered per speaker under review (their longest lines).
pub const REVIEW_CLIPS: i64 = 3;

/// Speakers the review queue lists, over `speakers sp JOIN meetings m`: a
/// remote speaker in a live meeting the user didn't skip, that was either
/// never named (still "Speaker N", no person) or named only by voice
/// matching (≈). Includes the unnamed ones the user set aside ("Don't
/// know"), which the queue shows apart. The talk minimum is applied by the
/// callers.
const ASKABLE: &str = "m.deleted_at IS NULL AND m.review_skipped = 0 AND sp.label != 'me'
     AND (sp.auto_labeled = 1
          OR (sp.person_id IS NULL
              AND sp.display_name = CASE WHEN substr(sp.label, 1, 1) = 'S'
                                         THEN 'Speaker ' || substr(sp.label, 2)
                                         ELSE sp.label END))";

/// The "still needs the user" rule: [`ASKABLE`] minus the unnamed speakers
/// set aside. (A guess made later about a set-aside voice is new, so it
/// asks again.)
const NEEDS_REVIEW: &str = "m.deleted_at IS NULL AND m.review_skipped = 0 AND sp.label != 'me'
     AND (sp.auto_labeled = 1
          OR (sp.person_id IS NULL AND sp.review_dismissed = 0
              AND sp.display_name = CASE WHEN substr(sp.label, 1, 1) = 'S'
                                         THEN 'Speaker ' || substr(sp.label, 2)
                                         ELSE sp.label END))";

/// Talk time of `speakers sp` (NULL without segments), for the review
/// queries: answered from `idx_segments_speaker` alone, and only for the
/// speakers the rest of the WHERE clause kept.
const TALK_MS: &str = "(SELECT SUM(t.end_ms - t.start_ms) FROM segments t
     WHERE t.speaker_id = sp.id)";

/// A remote speaker waiting for the user ([`NEEDS_REVIEW`]).
#[derive(Debug, Clone, Serialize)]
pub struct ReviewSpeaker {
    pub speaker_id: i64,
    pub meeting_id: i64,
    pub meeting_title: String,
    pub started_at: String,
    pub label: String,
    pub display_name: String,
    /// The person a ≈ guess points at (None for an unnamed speaker).
    pub person_id: Option<i64>,
    /// A voice-matching guess (≈) rather than an unnamed speaker.
    pub auto_labeled: bool,
    pub talk_ms: i64,
    /// The meeting has an archived recording (clips can play).
    pub has_audio: bool,
    /// An unnamed speaker the user set aside ("Don't know").
    pub dismissed: bool,
    /// Their longest lines (at most [`REVIEW_CLIPS`]), in time order.
    pub clips: Vec<SpeakerClip>,
}

/// One line of a speaker under review, to listen to.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SpeakerClip {
    pub segment_id: i64,
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
}

/// How many of a meeting's speakers still need the user.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct ReviewCount {
    /// Never named ("Speaker N").
    pub unnamed: i64,
    /// Named by voice matching only (≈).
    pub guessed: i64,
}

impl ReviewCount {
    pub fn total(self) -> i64 {
        self.unnamed + self.guessed
    }
}

/// A segment ready for insertion (no id yet); speaker is referenced by label.
#[derive(Debug, Clone)]
pub struct NewSegment {
    pub speaker_label: Option<String>,
    pub track: String,
    pub start_ms: i64,
    pub end_ms: i64,
    pub text: String,
}

#[derive(Debug, Clone)]
pub struct PersistedPipelineJob {
    pub meeting_id: i64,
    pub transcribe: bool,
    pub engine: Option<String>,
    pub revision: i64,
}

pub struct Db {
    conn: Mutex<Connection>,
}

const SCHEMA_VERSION: i32 = 7;

impl Db {
    pub fn open(path: &Path) -> Result<Db> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).ok();
        }
        let conn = Connection::open(path)
            .with_context(|| format!("opening database {}", path.display()))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        let db = Db {
            conn: Mutex::new(conn),
        };
        db.migrate()?;
        Ok(db)
    }

    /// Create a transactionally consistent, standalone SQLite snapshot using
    /// SQLite's online backup API. The destination must not already exist.
    pub fn backup_to(&self, destination: &Path) -> Result<()> {
        use rusqlite::backup::Backup;
        use rusqlite::OpenFlags;
        use std::time::Duration;

        anyhow::ensure!(
            !destination.exists(),
            "backup destination already exists: {}",
            destination.display()
        );
        let mut snapshot = Connection::open_with_flags(
            destination,
            OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .with_context(|| format!("creating database snapshot {}", destination.display()))?;
        {
            // Everything else waits for this lock, so copy in one step (the
            // pause between smaller ones would be slept while holding it) and
            // check the copy after letting go.
            let source = self.conn.lock().unwrap();
            let backup = Backup::new(&source, &mut snapshot)?;
            backup.run_to_completion(i32::MAX, Duration::from_millis(5), None)?;
        }
        let integrity: String = snapshot.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
        anyhow::ensure!(
            integrity == "ok",
            "database snapshot failed its integrity check: {integrity}"
        );
        Ok(())
    }

    fn migrate(&self) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let version: i32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        anyhow::ensure!(
            version <= SCHEMA_VERSION,
            "database schema version {version} is newer than this Witness build supports ({SCHEMA_VERSION})"
        );
        if version < 1 {
            conn.execute_batch(
                r#"
                BEGIN;
                CREATE TABLE meetings (
                  id INTEGER PRIMARY KEY,
                  started_at TEXT NOT NULL,
                  ended_at TEXT,
                  title TEXT NOT NULL,
                  audio_path TEXT,
                  duration_ms INTEGER,
                  status TEXT NOT NULL DEFAULT 'recording',
                  engine TEXT,
                  trigger TEXT NOT NULL DEFAULT 'auto'
                );
                CREATE TABLE speakers (
                  id INTEGER PRIMARY KEY,
                  meeting_id INTEGER NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
                  label TEXT NOT NULL,
                  display_name TEXT NOT NULL,
                  UNIQUE(meeting_id, label)
                );
                CREATE TABLE segments (
                  id INTEGER PRIMARY KEY,
                  meeting_id INTEGER NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
                  speaker_id INTEGER REFERENCES speakers(id),
                  track TEXT NOT NULL,
                  start_ms INTEGER NOT NULL,
                  end_ms INTEGER NOT NULL,
                  text TEXT NOT NULL
                );
                CREATE INDEX idx_segments_meeting ON segments(meeting_id, start_ms);
                CREATE VIRTUAL TABLE segments_fts USING fts5(
                  text,
                  content='segments',
                  content_rowid='id',
                  tokenize='porter unicode61 remove_diacritics 2'
                );
                CREATE TRIGGER segments_ai AFTER INSERT ON segments BEGIN
                  INSERT INTO segments_fts(rowid, text) VALUES (new.id, new.text);
                END;
                CREATE TRIGGER segments_ad AFTER DELETE ON segments BEGIN
                  INSERT INTO segments_fts(segments_fts, rowid, text) VALUES ('delete', old.id, old.text);
                END;
                CREATE TRIGGER segments_au AFTER UPDATE ON segments BEGIN
                  INSERT INTO segments_fts(segments_fts, rowid, text) VALUES ('delete', old.id, old.text);
                  INSERT INTO segments_fts(rowid, text) VALUES (new.id, new.text);
                END;
                PRAGMA user_version = 1;
                COMMIT;
                "#,
            )?;
        }
        if version < 2 {
            conn.execute_batch(
                r#"
                BEGIN;
                CREATE TABLE IF NOT EXISTS people (
                  id INTEGER PRIMARY KEY,
                  name TEXT NOT NULL UNIQUE,
                  embedding BLOB NOT NULL,        -- f32 LE, L2-normalized
                  sample_seconds REAL NOT NULL DEFAULT 0,
                  created_at TEXT NOT NULL
                );
                ALTER TABLE speakers ADD COLUMN person_id INTEGER REFERENCES people(id) ON DELETE SET NULL;
                ALTER TABLE speakers ADD COLUMN auto_labeled INTEGER NOT NULL DEFAULT 0;
                ALTER TABLE speakers ADD COLUMN embedding BLOB;
                ALTER TABLE speakers ADD COLUMN emb_seconds REAL NOT NULL DEFAULT 0;
                PRAGMA user_version = 2;
                COMMIT;
                "#,
            )?;
        }
        if version < 3 {
            conn.execute_batch(
                r#"
                BEGIN;
                ALTER TABLE meetings ADD COLUMN deleted_at TEXT;
                PRAGMA user_version = 3;
                COMMIT;
                "#,
            )?;
        }
        if version < 4 {
            conn.execute_batch(
                r#"
                BEGIN;
                ALTER TABLE meetings ADD COLUMN notes TEXT NOT NULL DEFAULT '';
                CREATE TABLE bookmarks (
                  id INTEGER PRIMARY KEY,
                  meeting_id INTEGER NOT NULL REFERENCES meetings(id) ON DELETE CASCADE,
                  at_ms INTEGER NOT NULL,
                  note TEXT NOT NULL DEFAULT ''
                );
                CREATE INDEX idx_bookmarks_meeting ON bookmarks(meeting_id, at_ms);
                CREATE VIRTUAL TABLE meetings_notes_fts USING fts5(
                  notes,
                  content='meetings',
                  content_rowid='id',
                  tokenize='porter unicode61 remove_diacritics 2'
                );
                INSERT INTO meetings_notes_fts(rowid, notes) SELECT id, notes FROM meetings;
                CREATE TRIGGER meetings_notes_ai AFTER INSERT ON meetings BEGIN
                  INSERT INTO meetings_notes_fts(rowid, notes) VALUES (new.id, new.notes);
                END;
                CREATE TRIGGER meetings_notes_ad AFTER DELETE ON meetings BEGIN
                  INSERT INTO meetings_notes_fts(meetings_notes_fts, rowid, notes) VALUES ('delete', old.id, old.notes);
                END;
                CREATE TRIGGER meetings_notes_au AFTER UPDATE OF notes ON meetings BEGIN
                  INSERT INTO meetings_notes_fts(meetings_notes_fts, rowid, notes) VALUES ('delete', old.id, old.notes);
                  INSERT INTO meetings_notes_fts(rowid, notes) VALUES (new.id, new.notes);
                END;
                PRAGMA user_version = 4;
                COMMIT;
                "#,
            )?;
        }
        if version < 5 {
            conn.execute_batch(
                r#"
                BEGIN;
                CREATE TABLE pipeline_jobs (
                  meeting_id INTEGER PRIMARY KEY REFERENCES meetings(id) ON DELETE CASCADE,
                  transcribe INTEGER NOT NULL,
                  engine TEXT,
                  queued_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
                  attempts INTEGER NOT NULL DEFAULT 0,
                  last_error TEXT,
                  revision INTEGER NOT NULL DEFAULT 1
                );
                PRAGMA user_version = 5;
                COMMIT;
                "#,
            )?;
        }
        if version < 6 {
            // Additive only. `title_source` defaults to 'user' (protected);
            // only exact recording timestamps are marked automatic, so a
            // title a v5 install got from Teams or the user stays put.
            conn.execute_batch(
                r#"
                BEGIN;
                ALTER TABLE meetings ADD COLUMN title_source TEXT NOT NULL DEFAULT 'user';
                ALTER TABLE meetings ADD COLUMN ai_summary TEXT NOT NULL DEFAULT '';
                ALTER TABLE meetings ADD COLUMN ai_summary_at TEXT;
                ALTER TABLE meetings ADD COLUMN ai_summary_stale INTEGER NOT NULL DEFAULT 0;
                ALTER TABLE meetings ADD COLUMN transcript_rev INTEGER NOT NULL DEFAULT 0;
                UPDATE meetings SET title_source = 'auto'
                  WHERE title GLOB 'Meeting [0-9][0-9][0-9][0-9]-[0-9][0-9]-[0-9][0-9] [0-9][0-9]:[0-9][0-9]';
                PRAGMA user_version = 6;
                COMMIT;
                "#,
            )?;
        }
        if version < 7 {
            // Additive only (older 0.3.x builds name every column they read
            // and the cascades keep the new table consistent under their
            // writes): the review queue's answers that must outlive a
            // session. `review_dismissed`: the user doesn't know who an
            // unnamed speaker is. `speaker_rejections`: "not this person"
            // for a voice guess, so re-matching never guesses them again
            // for that speaker. Both go with the speaker row, so a
            // retranscription asks afresh. `review_skipped`: a whole
            // meeting the user doesn't want to be asked about (a webinar, a
            // video); it outlives retranscription.
            conn.execute_batch(
                r#"
                BEGIN;
                ALTER TABLE speakers ADD COLUMN review_dismissed INTEGER NOT NULL DEFAULT 0;
                ALTER TABLE meetings ADD COLUMN review_skipped INTEGER NOT NULL DEFAULT 0;
                CREATE TABLE speaker_rejections (
                  speaker_id INTEGER NOT NULL REFERENCES speakers(id) ON DELETE CASCADE,
                  person_id INTEGER NOT NULL REFERENCES people(id) ON DELETE CASCADE,
                  PRIMARY KEY (speaker_id, person_id)
                ) WITHOUT ROWID;
                PRAGMA user_version = 7;
                COMMIT;
                "#,
            )?;
        }
        // Pre-release v6 databases (dev builds before `transcript_rev`
        // joined the v6 step) lack that column: add it if missing. Additive
        // and idempotent; never needed for a database a release migrated.
        let has_rev: bool = conn
            .prepare("SELECT 1 FROM pragma_table_info('meetings') WHERE name = 'transcript_rev'")?
            .exists([])?;
        if !has_rev {
            conn.execute_batch(
                "ALTER TABLE meetings ADD COLUMN transcript_rev INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        // Likewise pre-release v7 databases (dev builds before
        // `review_skipped` joined the v7 step).
        let has_skipped: bool = conn
            .prepare("SELECT 1 FROM pragma_table_info('meetings') WHERE name = 'review_skipped'")?
            .exists([])?;
        if !has_skipped {
            conn.execute_batch(
                "ALTER TABLE meetings ADD COLUMN review_skipped INTEGER NOT NULL DEFAULT 0;",
            )?;
        }
        // Unversioned on purpose: an index changes no result, and older
        // schema-7 builds open and maintain it. Without it, deleting a
        // speaker scans every segment for its foreign key.
        conn.execute_batch(
            "CREATE INDEX IF NOT EXISTS idx_segments_speaker
             ON segments(speaker_id, start_ms, end_ms);",
        )?;
        Ok(())
    }

    // ---------- meetings ----------

    /// A new recording; its timestamp title is automatic.
    pub fn create_meeting(&self, title: &str, started_at: &str, trigger: &str) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO meetings (started_at, title, status, trigger, title_source)
             VALUES (?1, ?2, 'recording', ?3, 'auto')",
            params![started_at, title, trigger],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn finish_recording(&self, id: i64, ended_at: &str, duration_ms: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE meetings SET ended_at = ?2, duration_ms = ?3, status = 'recorded' WHERE id = ?1",
            params![id, ended_at, duration_ms],
        )?;
        Ok(())
    }

    pub fn set_status(&self, id: i64, status: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE meetings SET status = ?2 WHERE id = ?1",
            params![id, status],
        )?;
        Ok(())
    }

    pub fn set_audio_path(&self, id: i64, audio_path: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE meetings SET audio_path = ?2 WHERE id = ?1",
            params![id, audio_path],
        )?;
        Ok(())
    }

    // ---------- durable processing queue ----------

    pub fn save_pipeline_job(
        &self,
        meeting_id: i64,
        transcribe: bool,
        engine: Option<&str>,
    ) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "INSERT INTO pipeline_jobs (meeting_id, transcribe, engine)
             SELECT ?1, ?2, ?3
             WHERE EXISTS (
               SELECT 1 FROM meetings WHERE id = ?1 AND deleted_at IS NULL
             )
             ON CONFLICT(meeting_id) DO UPDATE SET
               transcribe = MAX(pipeline_jobs.transcribe, excluded.transcribe),
               engine = COALESCE(excluded.engine, pipeline_jobs.engine),
               queued_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now'),
               attempts = 0,
               last_error = NULL,
               revision = pipeline_jobs.revision + 1",
            params![meeting_id, transcribe, engine],
        )?;
        anyhow::ensure!(changed == 1, "meeting {meeting_id} not found or is deleted");
        Ok(())
    }

    #[cfg(test)]
    pub fn list_pipeline_jobs(&self) -> Result<Vec<PersistedPipelineJob>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT meeting_id, transcribe, engine, revision
             FROM pipeline_jobs ORDER BY queued_at, meeting_id",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(PersistedPipelineJob {
                meeting_id: row.get(0)?,
                transcribe: row.get(1)?,
                engine: row.get(2)?,
                revision: row.get(3)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn next_pipeline_job(&self) -> Result<Option<PersistedPipelineJob>> {
        let conn = self.conn.lock().unwrap();
        Ok(conn
            .query_row(
                "SELECT meeting_id, transcribe, engine, revision
                 FROM pipeline_jobs
                 WHERE attempts = 0
                 ORDER BY queued_at, meeting_id LIMIT 1",
                [],
                |row| {
                    Ok(PersistedPipelineJob {
                        meeting_id: row.get(0)?,
                        transcribe: row.get(1)?,
                        engine: row.get(2)?,
                        revision: row.get(3)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn pipeline_job_count(&self) -> Result<usize> {
        let conn = self.conn.lock().unwrap();
        let count: i64 = conn.query_row(
            "SELECT COUNT(*) FROM pipeline_jobs WHERE attempts = 0",
            [],
            |row| row.get(0),
        )?;
        Ok(count as usize)
    }

    pub fn cancel_pipeline_job(&self, meeting_id: i64) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute(
            "DELETE FROM pipeline_jobs WHERE meeting_id = ?1",
            params![meeting_id],
        )? > 0)
    }

    pub fn mark_pipeline_transcription_complete(
        &self,
        meeting_id: i64,
        revision: i64,
    ) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute(
            "UPDATE pipeline_jobs SET transcribe = 0
             WHERE meeting_id = ?1 AND revision = ?2",
            params![meeting_id, revision],
        )? > 0)
    }

    pub fn complete_pipeline_job(&self, meeting_id: i64, revision: i64) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute(
            "DELETE FROM pipeline_jobs WHERE meeting_id = ?1 AND revision = ?2",
            params![meeting_id, revision],
        )? > 0)
    }

    pub fn fail_pipeline_job(&self, meeting_id: i64, revision: i64, error: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute(
            "UPDATE pipeline_jobs
             SET attempts = attempts + 1, last_error = ?2
             WHERE meeting_id = ?1 AND revision = ?3",
            params![meeting_id, error, revision],
        )? > 0)
    }

    /// Why the meeting's most recent pipeline job failed (None when there is
    /// no job or it hasn't failed; successful jobs delete their row).
    pub fn pipeline_job_error(&self, meeting_id: i64) -> Result<Option<String>> {
        let conn = self.conn.lock().unwrap();
        Ok(conn
            .query_row(
                "SELECT last_error FROM pipeline_jobs WHERE meeting_id = ?1",
                params![meeting_id],
                |row| row.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten())
    }

    /// Whether this meeting has a runnable pipeline job waiting in the
    /// durable queue. Failed jobs stay in the table for diagnostics but are
    /// not described as queued until an explicit retry resets `attempts`.
    pub fn pipeline_job_queued(&self, meeting_id: i64) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.query_row(
            "SELECT EXISTS(
               SELECT 1 FROM pipeline_jobs WHERE meeting_id = ?1 AND attempts = 0
             )",
            params![meeting_id],
            |row| row.get(0),
        )?)
    }

    /// A user rename: the title becomes `user`-owned, so no automation
    /// (Teams naming, the AI assistant) touches it again.
    pub fn rename_meeting(&self, id: i64, title: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE meetings SET title = ?2, title_source = 'user' WHERE id = ?1",
            params![id, title],
        )?;
        Ok(())
    }

    /// An automatic rename (Teams window, AI) as compare-and-swap: applied
    /// only while the row is the same meeting (`started_at`), its title and
    /// title source are still what the caller read, and it is not in the
    /// bin. A user rename in between changes the source to `user`, so it
    /// always wins. Returns whether it applied.
    pub fn replace_title_if(&self, id: i64, change: &AutoTitle<'_>) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute(
            "UPDATE meetings SET title = ?2, title_source = ?3
             WHERE id = ?1 AND started_at = ?4 AND title = ?5 AND title_source = ?6
               AND deleted_at IS NULL",
            params![
                id,
                change.title,
                change.source,
                change.started_at,
                change.expected_title,
                change.expected_source
            ],
        )? == 1)
    }

    /// Store AI notes (fresh: clears the stale flag) — only into the same
    /// meeting (`started_at`; ids are reused after a purge), not in the bin,
    /// and only while its transcript is still revision `transcript_rev` (the
    /// one the notes were written from). Returns whether it applied.
    pub fn set_ai_summary(
        &self,
        id: i64,
        started_at: &str,
        transcript_rev: i64,
        summary: &str,
        at: &str,
    ) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.execute(
            "UPDATE meetings SET ai_summary = ?4, ai_summary_at = ?5, ai_summary_stale = 0
             WHERE id = ?1 AND started_at = ?2 AND transcript_rev = ?3 AND deleted_at IS NULL",
            params![id, started_at, transcript_rev, summary, at],
        )? == 1)
    }

    /// The row `id` is still the meeting that started at `started_at` and
    /// is not in the recycle bin.
    pub fn is_same_live_meeting(&self, id: i64, started_at: &str) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        Ok(conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM meetings
               WHERE id = ?1 AND started_at = ?2 AND deleted_at IS NULL)",
            params![id, started_at],
            |row| row.get(0),
        )?)
    }

    pub fn delete_meeting(&self, id: i64) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let affected = meeting_person_ids(&tx, id)?;
        tx.execute("DELETE FROM meetings WHERE id = ?1", params![id])?;
        for person_id in affected {
            recompute_person(&tx, person_id)?;
        }
        tx.commit()?;
        Ok(())
    }

    fn row_to_meeting(row: &rusqlite::Row<'_>) -> rusqlite::Result<Meeting> {
        Ok(Meeting {
            id: row.get(0)?,
            started_at: row.get(1)?,
            ended_at: row.get(2)?,
            title: row.get(3)?,
            audio_path: row.get(4)?,
            duration_ms: row.get(5)?,
            status: row.get(6)?,
            engine: row.get(7)?,
            trigger: row.get(8)?,
            notes: row.get(9)?,
            title_source: row.get(10)?,
            ai_summary: row.get(11)?,
            ai_summary_at: row.get(12)?,
            ai_summary_stale: row.get::<_, i64>(13)? != 0,
            transcript_rev: row.get(14)?,
            review_skipped: row.get::<_, i64>(15)? != 0,
        })
    }

    /// `MEETING_COLS` count: the next column index after them.
    const MEETING_COL_COUNT: usize = 16;

    const MEETING_COLS: &'static str =
        "id, started_at, ended_at, title, audio_path, duration_ms, status, engine, trigger, notes,
         title_source, ai_summary, ai_summary_at, ai_summary_stale, transcript_rev,
         review_skipped";

    pub fn list_meetings(&self, offset: i64, limit: i64) -> Result<Vec<Meeting>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {} FROM meetings WHERE deleted_at IS NULL
             ORDER BY started_at DESC LIMIT ?1 OFFSET ?2",
            Self::MEETING_COLS
        ))?;
        let rows = stmt
            .query_map(params![limit, offset], Self::row_to_meeting)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Live (not binned) meetings that started at or after `from`, newest
    /// first. `from` is compared as text against the stored RFC 3339
    /// `started_at`, so a bare `YYYY-MM-DD` date works as an inclusive day
    /// bound. Backs the People weekly trend without paging every meeting.
    pub fn list_meetings_started_since(&self, from: &str) -> Result<Vec<Meeting>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {} FROM meetings WHERE deleted_at IS NULL AND started_at >= ?1
             ORDER BY started_at DESC",
            Self::MEETING_COLS
        ))?;
        let rows = stmt
            .query_map(params![from], Self::row_to_meeting)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Recycle-bin contents: (meeting, deleted_at), newest first.
    pub fn list_deleted_meetings(&self) -> Result<Vec<(Meeting, String)>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {}, deleted_at FROM meetings WHERE deleted_at IS NOT NULL
             ORDER BY deleted_at DESC",
            Self::MEETING_COLS
        ))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((
                    Self::row_to_meeting(row)?,
                    row.get::<_, String>(Self::MEETING_COL_COUNT)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn set_notes(&self, meeting_id: i64, notes: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE meetings SET notes = ?2 WHERE id = ?1",
            params![meeting_id, notes],
        )?;
        Ok(())
    }

    // ---------- bookmarks ----------

    pub fn add_bookmark(&self, meeting_id: i64, at_ms: i64, note: &str) -> Result<i64> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "INSERT INTO bookmarks (meeting_id, at_ms, note) VALUES (?1, ?2, ?3)",
            params![meeting_id, at_ms, note],
        )?;
        Ok(conn.last_insert_rowid())
    }

    pub fn list_bookmarks(&self, meeting_id: i64) -> Result<Vec<Bookmark>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, meeting_id, at_ms, note FROM bookmarks WHERE meeting_id = ?1 ORDER BY at_ms",
        )?;
        let rows = stmt
            .query_map(params![meeting_id], |row| {
                Ok(Bookmark {
                    id: row.get(0)?,
                    meeting_id: row.get(1)?,
                    at_ms: row.get(2)?,
                    note: row.get(3)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn set_bookmark_note(&self, bookmark_id: i64, note: &str) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute(
            "UPDATE bookmarks SET note = ?2 WHERE id = ?1",
            params![bookmark_id, note],
        )?;
        Ok(())
    }

    pub fn delete_bookmark(&self, bookmark_id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM bookmarks WHERE id = ?1", params![bookmark_id])?;
        Ok(())
    }

    pub fn soft_delete_meeting(&self, id: i64) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let affected = meeting_person_ids(&tx, id)?;
        tx.execute(
            "UPDATE meetings SET deleted_at = ?2 WHERE id = ?1",
            params![id, chrono::Local::now().to_rfc3339()],
        )?;
        for person_id in affected {
            recompute_person(&tx, person_id)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn restore_meeting(&self, id: i64) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let affected = meeting_person_ids(&tx, id)?;
        tx.execute(
            "UPDATE meetings SET deleted_at = NULL WHERE id = ?1",
            params![id],
        )?;
        for person_id in affected {
            recompute_person(&tx, person_id)?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn get_meeting(&self, id: i64) -> Result<Option<Meeting>> {
        let conn = self.conn.lock().unwrap();
        let m = conn
            .query_row(
                &format!("SELECT {} FROM meetings WHERE id = ?1", Self::MEETING_COLS),
                params![id],
                Self::row_to_meeting,
            )
            .optional()?;
        Ok(m)
    }

    /// Meetings whose recordings finished but were never transcribed/encoded
    /// (used at startup to re-enqueue orphaned work), oldest first.
    pub fn meetings_with_status(&self, statuses: &[&str]) -> Result<Vec<Meeting>> {
        let conn = self.conn.lock().unwrap();
        let placeholders = statuses.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let mut stmt = conn.prepare(&format!(
            "SELECT {} FROM meetings WHERE status IN ({}) AND deleted_at IS NULL
             ORDER BY started_at ASC",
            Self::MEETING_COLS,
            placeholders
        ))?;
        let rows = stmt
            .query_map(
                rusqlite::params_from_iter(statuses.iter()),
                Self::row_to_meeting,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ---------- speakers & segments ----------

    pub fn get_speakers(&self, meeting_id: i64) -> Result<Vec<Speaker>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, meeting_id, label, display_name, person_id, auto_labeled, review_dismissed
             FROM speakers WHERE meeting_id = ?1 ORDER BY label",
        )?;
        let rows = stmt
            .query_map(params![meeting_id], |row| {
                Ok(Speaker {
                    id: row.get(0)?,
                    meeting_id: row.get(1)?,
                    label: row.get(2)?,
                    display_name: row.get(3)?,
                    person_id: row.get(4)?,
                    auto_labeled: row.get::<_, i64>(5)? != 0,
                    review_dismissed: row.get::<_, i64>(6)? != 0,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Every speaker row that has a stored voice print, for retroactive
    /// re-matching after enrollments change.
    pub fn speakers_with_embeddings(&self) -> Result<Vec<Speaker>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, meeting_id, label, display_name, person_id, auto_labeled, review_dismissed
             FROM speakers WHERE embedding IS NOT NULL AND label != 'me'",
        )?;
        let rows = stmt
            .query_map([], |row| {
                Ok(Speaker {
                    id: row.get(0)?,
                    meeting_id: row.get(1)?,
                    label: row.get(2)?,
                    display_name: row.get(3)?,
                    person_id: row.get(4)?,
                    auto_labeled: row.get::<_, i64>(5)? != 0,
                    review_dismissed: row.get::<_, i64>(6)? != 0,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn get_embedding_only(&self, speaker_id: i64) -> Result<Option<Vec<f32>>> {
        let conn = self.conn.lock().unwrap();
        let blob: Option<Option<Vec<u8>>> = conn
            .query_row(
                "SELECT embedding FROM speakers WHERE id = ?1",
                params![speaker_id],
                |row| row.get(0),
            )
            .optional()?;
        Ok(blob.flatten().map(|b| blob_to_embedding(&b)))
    }

    /// Apply (or clear) an automatic voice-match label. Never touches rows
    /// the user named manually.
    pub fn set_auto_match(
        &self,
        speaker_id: i64,
        display_name: &str,
        person_id: Option<i64>,
    ) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let current = conn
            .query_row(
                "SELECT label, display_name, person_id, auto_labeled
                 FROM speakers WHERE id = ?1",
                params![speaker_id],
                |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, i64>(3)? != 0,
                    ))
                },
            )
            .optional()?;
        let Some((label, current_name, current_person_id, auto_labeled)) = current else {
            return Ok(false);
        };
        // Re-check eligibility while holding the database lock. A background
        // re-match may have read this row just before the user named it.
        if !auto_labeled
            && (current_person_id.is_some() || current_name != default_speaker_name(&label))
        {
            return Ok(false);
        }
        if current_name == display_name
            && current_person_id == person_id
            && auto_labeled == person_id.is_some()
        {
            return Ok(false);
        }
        // The user said this voice is not them.
        if let Some(person_id) = person_id {
            let rejected = conn
                .prepare_cached(
                    "SELECT 1 FROM speaker_rejections WHERE speaker_id = ?1 AND person_id = ?2",
                )?
                .exists(params![speaker_id, person_id])?;
            if rejected {
                return Ok(false);
            }
        }
        let changed = conn.execute(
            "UPDATE speakers SET display_name = ?2, person_id = ?3, auto_labeled = ?4 WHERE id = ?1",
            params![speaker_id, display_name, person_id, person_id.is_some() as i64],
        )?;
        Ok(changed == 1)
    }

    /// One speaker row with its stored voice print.
    #[cfg(test)]
    pub fn get_speaker_embedding(&self, speaker_id: i64) -> Result<Option<SpeakerEmbeddingRecord>> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                "SELECT label, embedding, emb_seconds FROM speakers WHERE id = ?1",
                params![speaker_id],
                |row| {
                    let blob: Option<Vec<u8>> = row.get(1)?;
                    Ok((
                        row.get::<_, String>(0)?,
                        blob.map(|b| blob_to_embedding(&b)),
                        row.get::<_, f64>(2)?,
                    ))
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn get_segments(&self, meeting_id: i64) -> Result<Vec<Segment>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, meeting_id, speaker_id, track, start_ms, end_ms, text
             FROM segments WHERE meeting_id = ?1 ORDER BY start_ms, id",
        )?;
        let rows = stmt
            .query_map(params![meeting_id], |row| {
                Ok(Segment {
                    id: row.get(0)?,
                    meeting_id: row.get(1)?,
                    speaker_id: row.get(2)?,
                    track: row.get(3)?,
                    start_ms: row.get(4)?,
                    end_ms: row.get(5)?,
                    text: row.get(6)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// User-driven rename and enrollment. The speaker link and every affected
    /// person's derived centroid change atomically, so retries are idempotent.
    pub fn rename_speaker(
        &self,
        speaker_id: i64,
        display_name: &str,
        enroll: bool,
    ) -> Result<Option<i64>> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let (label, previous_person_id) = tx
            .query_row(
                "SELECT label, person_id FROM speakers WHERE id = ?1",
                params![speaker_id],
                |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<i64>>(1)?)),
            )
            .optional()?
            .with_context(|| format!("speaker {speaker_id} does not exist"))?;

        let person_id = if enroll && label != "me" {
            let existing = tx
                .query_row(
                    "SELECT id FROM people WHERE name = ?1 COLLATE NOCASE",
                    params![display_name],
                    |row| row.get(0),
                )
                .optional()?;
            Some(match existing {
                Some(id) => id,
                None => {
                    tx.execute(
                        "INSERT INTO people (name, embedding, sample_seconds, created_at)
                         VALUES (?1, ?2, 0, ?3)",
                        params![
                            display_name,
                            embedding_to_blob(&[]),
                            chrono::Local::now().to_rfc3339()
                        ],
                    )?;
                    tx.last_insert_rowid()
                }
            })
        } else {
            None
        };

        tx.execute(
            "UPDATE speakers SET display_name = ?2, person_id = ?3, auto_labeled = 0,
                                 review_dismissed = 0
             WHERE id = ?1",
            params![speaker_id, display_name, person_id],
        )?;

        let mut affected = HashSet::new();
        affected.extend(previous_person_id);
        affected.extend(person_id);
        for affected_person_id in affected {
            recompute_person(&tx, affected_person_id)?;
        }
        tx.commit()?;
        Ok(person_id)
    }

    /// The user confirmed these voice-matching guesses (≈): each keeps its
    /// name and person and becomes an explicit link, so its print joins the
    /// person's. Rows that are no longer guesses (renamed or re-matched
    /// since the user saw them) are left alone. Returns how many changed.
    pub fn confirm_auto_labels(&self, speaker_ids: &[i64]) -> Result<usize> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let mut affected = HashSet::new();
        let mut changed = 0usize;
        for &speaker_id in speaker_ids {
            let person_id: Option<i64> = tx
                .query_row(
                    "SELECT person_id FROM speakers
                     WHERE id = ?1 AND auto_labeled = 1 AND person_id IS NOT NULL",
                    params![speaker_id],
                    |row| row.get(0),
                )
                .optional()?;
            let Some(person_id) = person_id else {
                continue;
            };
            changed += tx.execute(
                "UPDATE speakers SET auto_labeled = 0 WHERE id = ?1",
                params![speaker_id],
            )?;
            affected.insert(person_id);
        }
        for person_id in affected {
            recompute_person(&tx, person_id)?;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Set aside (or bring back) unnamed speakers the user can't name.
    /// Returns how many changed.
    pub fn set_review_dismissed(&self, speaker_ids: &[i64], dismissed: bool) -> Result<usize> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let mut changed = 0;
        for &speaker_id in speaker_ids {
            changed += tx.execute(
                "UPDATE speakers SET review_dismissed = ?2
                 WHERE id = ?1 AND review_dismissed != ?2",
                params![speaker_id, dismissed as i64],
            )?;
        }
        tx.commit()?;
        Ok(changed)
    }

    /// The user said a voice guess (≈) is wrong and doesn't know who it is:
    /// remember "not this person" for the speaker, give it back its
    /// "Speaker N" name and set it aside. Returns the person rejected, or
    /// None when the row is no longer a guess (renamed or re-matched since).
    pub fn reject_auto_label(&self, speaker_id: i64) -> Result<Option<i64>> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let guess: Option<(String, i64)> = tx
            .query_row(
                "SELECT label, person_id FROM speakers
                 WHERE id = ?1 AND auto_labeled = 1 AND person_id IS NOT NULL",
                params![speaker_id],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?;
        let Some((label, person_id)) = guess else {
            return Ok(None);
        };
        tx.execute(
            "INSERT OR IGNORE INTO speaker_rejections (speaker_id, person_id) VALUES (?1, ?2)",
            params![speaker_id, person_id],
        )?;
        tx.execute(
            "UPDATE speakers SET display_name = ?2, person_id = NULL, auto_labeled = 0,
                                 review_dismissed = 1
             WHERE id = ?1",
            params![speaker_id, default_speaker_name(&label)],
        )?;
        tx.commit()?;
        Ok(Some(person_id))
    }

    /// Speaker id → the people the user said it is not.
    pub fn speaker_rejections(&self) -> Result<HashMap<i64, HashSet<i64>>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT speaker_id, person_id FROM speaker_rejections")?;
        let mut map: HashMap<i64, HashSet<i64>> = HashMap::new();
        for row in stmt.query_map([], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?)))? {
            let (speaker_id, person_id) = row?;
            map.entry(speaker_id).or_default().insert(person_id);
        }
        Ok(map)
    }

    /// Every speaker still waiting for the user (see [`ReviewSpeaker`]):
    /// unnamed speakers first, then the ≈ guesses, then the unnamed ones
    /// set aside; newest meeting first within each, then by label.
    pub fn speakers_to_review(&self) -> Result<Vec<ReviewSpeaker>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT sp.id, sp.meeting_id, m.title, m.started_at, sp.label, sp.display_name,
                    sp.person_id, sp.auto_labeled, m.audio_path IS NOT NULL, {TALK_MS} AS talk_ms,
                    sp.auto_labeled = 0 AND sp.review_dismissed = 1 AS dismissed
             FROM speakers sp
             JOIN meetings m ON m.id = sp.meeting_id
             WHERE {ASKABLE} AND talk_ms >= ?1
             ORDER BY dismissed, sp.auto_labeled, m.started_at DESC, sp.label"
        ))?;
        let mut speakers = stmt
            .query_map(params![REVIEW_MIN_TALK_MS], |row| {
                Ok(ReviewSpeaker {
                    speaker_id: row.get(0)?,
                    meeting_id: row.get(1)?,
                    meeting_title: row.get(2)?,
                    started_at: row.get(3)?,
                    label: row.get(4)?,
                    display_name: row.get(5)?,
                    person_id: row.get(6)?,
                    auto_labeled: row.get::<_, i64>(7)? != 0,
                    has_audio: row.get::<_, i64>(8)? != 0,
                    talk_ms: row.get(9)?,
                    dismissed: row.get::<_, i64>(10)? != 0,
                    clips: Vec::new(),
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        drop(stmt);

        // Each one's longest lines. One indexed query per speaker: ranking
        // them all in a window function sorts every line's text.
        let mut stmt = conn.prepare(
            "SELECT id, start_ms, end_ms, text FROM segments WHERE speaker_id = ?1
             ORDER BY end_ms - start_ms DESC, start_ms, id LIMIT ?2",
        )?;
        for speaker in &mut speakers {
            speaker.clips = stmt
                .query_map(params![speaker.speaker_id, REVIEW_CLIPS], |row| {
                    Ok(SpeakerClip {
                        segment_id: row.get(0)?,
                        start_ms: row.get(1)?,
                        end_ms: row.get(2)?,
                        text: row.get(3)?,
                    })
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            speaker.clips.sort_by_key(|clip| clip.start_ms);
        }
        Ok(speakers)
    }

    /// Meeting id → how many of its speakers still need the user (only
    /// meetings that have any).
    pub fn review_counts(&self) -> Result<HashMap<i64, ReviewCount>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT sp.meeting_id, SUM(sp.auto_labeled = 0), SUM(sp.auto_labeled = 1)
             FROM speakers sp
             JOIN meetings m ON m.id = sp.meeting_id
             WHERE {NEEDS_REVIEW} AND {TALK_MS} >= ?1
             GROUP BY sp.meeting_id"
        ))?;
        let rows = stmt
            .query_map(params![REVIEW_MIN_TALK_MS], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    ReviewCount {
                        unnamed: row.get(1)?,
                        guessed: row.get(2)?,
                    },
                ))
            })?
            .collect::<rusqlite::Result<HashMap<_, _>>>()?;
        Ok(rows)
    }

    /// Live meetings with at least one speaker still waiting for the user,
    /// newest first (the Meetings list's "Needs review" filter).
    pub fn meetings_needing_review(&self) -> Result<Vec<Meeting>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {} FROM meetings WHERE id IN (
                 SELECT sp.meeting_id FROM speakers sp
                 JOIN meetings m ON m.id = sp.meeting_id
                 WHERE {NEEDS_REVIEW} AND {TALK_MS} >= ?1)
             ORDER BY started_at DESC",
            Self::MEETING_COLS
        ))?;
        let rows = stmt
            .query_map(params![REVIEW_MIN_TALK_MS], Self::row_to_meeting)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Skip a whole meeting on Review speakers, or bring it back
    /// (`skipped` false). Returns whether it changed.
    pub fn set_review_skipped(&self, meeting_id: i64, skipped: bool) -> Result<bool> {
        let conn = self.conn.lock().unwrap();
        let changed = conn.execute(
            "UPDATE meetings SET review_skipped = ?2 WHERE id = ?1 AND review_skipped != ?2",
            params![meeting_id, skipped as i64],
        )?;
        Ok(changed > 0)
    }

    /// Live meetings the user skipped on Review speakers, newest first.
    pub fn review_skipped_meetings(&self) -> Result<Vec<Meeting>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(&format!(
            "SELECT {} FROM meetings WHERE deleted_at IS NULL AND review_skipped = 1
             ORDER BY started_at DESC",
            Self::MEETING_COLS
        ))?;
        let rows = stmt
            .query_map([], Self::row_to_meeting)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    // ---------- people (enrolled voice prints) ----------

    pub fn list_people(&self) -> Result<Vec<Person>> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT id, name, embedding, sample_seconds, created_at FROM people ORDER BY name",
        )?;
        let rows = stmt
            .query_map([], |row| {
                let blob: Vec<u8> = row.get(2)?;
                Ok(Person {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    embedding: blob_to_embedding(&blob),
                    sample_seconds: row.get(3)?,
                    created_at: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    #[cfg(test)]
    pub fn get_person_by_name(&self, name: &str) -> Result<Option<Person>> {
        let conn = self.conn.lock().unwrap();
        let row = conn
            .query_row(
                "SELECT id, name, embedding, sample_seconds, created_at
                 FROM people WHERE name = ?1 COLLATE NOCASE",
                params![name],
                |row| {
                    let blob: Vec<u8> = row.get(2)?;
                    Ok(Person {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        embedding: blob_to_embedding(&blob),
                        sample_seconds: row.get(3)?,
                        created_at: row.get(4)?,
                    })
                },
            )
            .optional()?;
        Ok(row)
    }

    pub fn delete_person(&self, person_id: i64) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        conn.execute("DELETE FROM people WHERE id = ?1", params![person_id])?;
        Ok(())
    }

    /// Replace a meeting's transcript in one transaction: wipes prior
    /// speakers/segments, inserts the new ones (FTS follows via triggers),
    /// and stamps status + engine.
    pub fn replace_transcript(
        &self,
        meeting_id: i64,
        speakers: &[NewSpeaker],
        segments: &[NewSegment],
        engine: &str,
    ) -> Result<()> {
        let mut conn = self.conn.lock().unwrap();
        let tx = conn.transaction()?;
        let mut affected_people = meeting_person_ids(&tx, meeting_id)?;
        let mut manual_names = HashMap::new();
        {
            let mut stmt = tx.prepare(
                "SELECT label, display_name, person_id
                 FROM speakers WHERE meeting_id = ?1 AND auto_labeled = 0",
            )?;
            let old_speakers = stmt
                .query_map(params![meeting_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                    ))
                })?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for (label, display_name, person_id) in old_speakers {
                if person_id.is_some() || display_name != default_speaker_name(&label) {
                    manual_names.insert(label, (display_name, person_id));
                }
            }
        }
        tx.execute(
            "DELETE FROM segments WHERE meeting_id = ?1",
            params![meeting_id],
        )?;
        tx.execute(
            "DELETE FROM speakers WHERE meeting_id = ?1",
            params![meeting_id],
        )?;
        {
            let mut ins_speaker = tx.prepare(
                "INSERT INTO speakers (meeting_id, label, display_name, person_id, auto_labeled, embedding, emb_seconds)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            )?;
            let mut speaker_ids = std::collections::HashMap::new();
            for sp in speakers {
                let manual = manual_names.get(&sp.label);
                let display_name =
                    manual.map_or(sp.display_name.as_str(), |value| value.0.as_str());
                let person_id = manual.map_or(sp.person_id, |value| value.1);
                let auto_labeled = manual.is_none() && sp.auto_labeled;
                ins_speaker.execute(params![
                    meeting_id,
                    sp.label,
                    display_name,
                    person_id,
                    auto_labeled as i64,
                    sp.embedding.as_deref().map(embedding_to_blob),
                    sp.emb_seconds,
                ])?;
                if !auto_labeled {
                    affected_people.extend(person_id);
                }
                speaker_ids.insert(sp.label.clone(), tx.last_insert_rowid());
            }
            let mut ins_seg = tx.prepare(
                "INSERT INTO segments (meeting_id, speaker_id, track, start_ms, end_ms, text)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            )?;
            for seg in segments {
                let speaker_id = seg
                    .speaker_label
                    .as_ref()
                    .and_then(|l| speaker_ids.get(l))
                    .copied();
                ins_seg.execute(params![
                    meeting_id,
                    speaker_id,
                    seg.track,
                    seg.start_ms,
                    seg.end_ms,
                    seg.text
                ])?;
            }
        }
        // An AI summary is kept across retranscription but flagged as
        // describing the previous transcript (Regenerate refreshes it; the
        // automatic notes feature does so by itself).
        tx.execute(
            "UPDATE meetings SET status = 'transcribed', engine = ?2,
               ai_summary_stale = (ai_summary != ''),
               transcript_rev = transcript_rev + 1
             WHERE id = ?1",
            params![meeting_id, engine],
        )?;
        for person_id in affected_people {
            recompute_person(&tx, person_id)?;
        }
        tx.commit()?;
        Ok(())
    }

    // ---------- stats ----------

    /// One row per (person, meeting) with talk time and (approximate,
    /// space-counted) word totals, plus the same for the local user as a
    /// virtual "Me" person (person_id = None). Ordered newest-first.
    pub fn people_meeting_stats(&self) -> Result<Vec<PersonMeetingStat>> {
        const WORDS: &str =
            "COALESCE(SUM(LENGTH(TRIM(seg.text)) - LENGTH(REPLACE(TRIM(seg.text), ' ', '')) + 1), 0)";
        let conn = self.conn.lock().unwrap();
        let sql = format!(
            "SELECT p.id, p.name, m.id, m.title, m.started_at, COALESCE(m.duration_ms, 0),
                    COALESCE(SUM(seg.end_ms - seg.start_ms), 0), {WORDS}, COUNT(seg.id)
             FROM people p
             JOIN speakers sp ON sp.person_id = p.id
             JOIN meetings m ON m.id = sp.meeting_id
             LEFT JOIN segments seg ON seg.speaker_id = sp.id
             WHERE m.deleted_at IS NULL
             GROUP BY p.id, m.id
             UNION ALL
             SELECT NULL, 'Me', m.id, m.title, m.started_at, COALESCE(m.duration_ms, 0),
                    COALESCE(SUM(seg.end_ms - seg.start_ms), 0), {WORDS}, COUNT(seg.id)
             FROM speakers sp
             JOIN meetings m ON m.id = sp.meeting_id
             LEFT JOIN segments seg ON seg.speaker_id = sp.id
             WHERE sp.label = 'me' AND m.deleted_at IS NULL
             GROUP BY m.id
             ORDER BY 5 DESC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map([], |row| {
                Ok(PersonMeetingStat {
                    person_id: row.get(0)?,
                    person_name: row.get(1)?,
                    meeting_id: row.get(2)?,
                    meeting_title: row.get(3)?,
                    started_at: row.get(4)?,
                    duration_ms: row.get(5)?,
                    talk_ms: row.get(6)?,
                    words: row.get(7)?,
                    segments: row.get(8)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    /// Every transcript line of the meetings not in the recycle bin, in
    /// transcript order (meeting, then start time), handed to `f` one at a
    /// time. The connection stays locked meanwhile, so `f` must be quick
    /// and must not touch the database.
    pub fn for_each_stats_segment(&self, mut f: impl FnMut(&StatsSegmentRow)) -> Result<()> {
        let conn = self.conn.lock().unwrap();
        let mut stmt = conn.prepare(
            "SELECT seg.meeting_id, m.title, seg.track, seg.speaker_id, sp.display_name,
                    seg.start_ms, seg.end_ms, seg.text
             FROM segments seg
             JOIN meetings m ON m.id = seg.meeting_id
             LEFT JOIN speakers sp ON sp.id = seg.speaker_id
             WHERE m.deleted_at IS NULL
             ORDER BY seg.meeting_id, seg.start_ms, seg.id",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            f(&StatsSegmentRow {
                meeting_id: row.get(0)?,
                meeting_title: row.get(1)?,
                track: row.get(2)?,
                speaker_id: row.get(3)?,
                speaker_name: row.get(4)?,
                start_ms: row.get(5)?,
                end_ms: row.get(6)?,
                text: row.get(7)?,
            });
        }
        Ok(())
    }

    // ---------- search ----------

    /// Sanitize a user query into an FTS5 MATCH expression: each token is
    /// quoted; the last gets a `*` for type-ahead. A query that already
    /// parses as valid FTS5 syntax is passed through unchanged.
    fn build_match_expr(conn: &Connection, raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        // Try raw passthrough for power users (phrase quotes, AND/OR/NEAR).
        // Must actually step the query (LIMIT 1, not 0 — LIMIT 0 returns
        // before the FTS5 vtab ever parses the MATCH expression).
        let is_valid = conn
            .prepare("SELECT 1 FROM segments_fts WHERE segments_fts MATCH ?1 LIMIT 1")
            .and_then(|mut s| {
                s.query(params![trimmed])
                    .and_then(|mut rows| rows.next().map(|_| ()))
            })
            .is_ok();
        let has_syntax = trimmed.contains('"')
            || trimmed.contains(" OR ")
            || trimmed.contains(" AND ")
            || trimmed.contains(" NOT ")
            || trimmed.contains("NEAR(");
        if is_valid && has_syntax {
            return Some(trimmed.to_string());
        }
        let tokens: Vec<String> = trimmed
            .split_whitespace()
            .map(|t| t.replace('"', ""))
            // A quoted phrase with zero tokenizable chars ("(" etc.) is an
            // FTS5 syntax error — drop punctuation-only tokens.
            .filter(|t| t.chars().any(|c| c.is_alphanumeric()))
            .collect();
        if tokens.is_empty() {
            return None;
        }
        let last = tokens.len() - 1;
        Some(
            tokens
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    if i == last {
                        format!("\"{}\"*", t)
                    } else {
                        format!("\"{}\"", t)
                    }
                })
                .collect::<Vec<_>>()
                .join(" "),
        )
    }

    /// One page of transcript hits when no filter is set: rank inside the
    /// full-text index and join only the best rows. Joining every match
    /// first costs a common word more than ranking it. None when hits from
    /// binned meetings used up the spare rows, so the caller must join.
    fn search_page_unfiltered(
        conn: &Connection,
        expr: &str,
        offset: i64,
        limit: i64,
    ) -> Result<Option<Vec<SearchHit>>> {
        const SPARE: i64 = 200;
        let wanted = offset.saturating_add(limit);
        let ranked_rows = wanted.saturating_add(SPARE);
        let mut ranked = conn.prepare(
            "SELECT rowid, snippet(segments_fts, 0, ?1, ?2, ' … ', 12)
             FROM segments_fts WHERE segments_fts MATCH ?3
             ORDER BY bm25(segments_fts), rowid LIMIT ?4",
        )?;
        let mut joined = conn.prepare(
            "SELECT m.id, m.title, m.started_at, s.start_ms, sp.display_name
             FROM segments s
             JOIN meetings m ON m.id = s.meeting_id
             LEFT JOIN speakers sp ON sp.id = s.speaker_id
             WHERE s.id = ?1 AND m.deleted_at IS NULL",
        )?;
        let mut rows = ranked.query(params![SNIPPET_OPEN, SNIPPET_CLOSE, expr, ranked_rows])?;
        let (mut seen, mut live) = (0i64, 0i64);
        let mut hits = Vec::new();
        while live < wanted {
            let Some(row) = rows.next()? else {
                // Fewer matches than asked for: this is all of them.
                return Ok((seen < ranked_rows).then_some(hits));
            };
            seen += 1;
            let segment_id: i64 = row.get(0)?;
            let hit = joined
                .query_row(params![segment_id], |joined| {
                    Ok(SearchHit {
                        meeting_id: joined.get(0)?,
                        meeting_title: joined.get(1)?,
                        started_at: joined.get(2)?,
                        segment_id,
                        start_ms: joined.get(3)?,
                        speaker_name: joined.get(4)?,
                        snippet: row.get(1)?,
                    })
                })
                .optional()?;
            if let Some(hit) = hit {
                live += 1;
                if live > offset {
                    hits.push(hit);
                }
            }
        }
        Ok(Some(hits))
    }

    /// One page of transcript hits, joining every match before ranking.
    #[allow(clippy::too_many_arguments)]
    fn search_page_joined(
        conn: &Connection,
        expr: &str,
        offset: i64,
        limit: i64,
        person_id: Option<i64>,
        track: Option<&str>,
        date_from: Option<&str>,
        date_to: Option<&str>,
    ) -> Result<Vec<SearchHit>> {
        let mut sql = String::from(
            "SELECT m.id, m.title, m.started_at, s.id, s.start_ms, sp.display_name,
                    snippet(segments_fts, 0, ?1, ?2, ' … ', 12)
             FROM segments_fts
             JOIN segments s ON s.id = segments_fts.rowid
             JOIN meetings m ON m.id = s.meeting_id
             LEFT JOIN speakers sp ON sp.id = s.speaker_id
             WHERE segments_fts MATCH ?3 AND m.deleted_at IS NULL",
        );
        let mut args: Vec<Box<dyn rusqlite::ToSql>> = vec![
            Box::new(SNIPPET_OPEN),
            Box::new(SNIPPET_CLOSE),
            Box::new(expr.to_string()),
        ];
        if let Some(pid) = person_id {
            // Their lines come from the speaker index, so the matches of
            // everyone else are dropped before any join. The `+` keeps the
            // list a filter: as a rowid lookup it would search once per line.
            sql.push_str(&format!(
                " AND +segments_fts.rowid IN (
                      SELECT ps.id FROM speakers psp JOIN segments ps ON ps.speaker_id = psp.id
                      WHERE psp.person_id = ?{0})
                  AND sp.person_id = ?{0}",
                args.len() + 1
            ));
            args.push(Box::new(pid));
        }
        if let Some(track) = track {
            sql.push_str(&format!(" AND s.track = ?{}", args.len() + 1));
            args.push(Box::new(track.to_string()));
        }
        if let Some(from) = date_from {
            sql.push_str(&format!(" AND m.started_at >= ?{}", args.len() + 1));
            args.push(Box::new(from.to_string()));
        }
        if let Some(to) = date_to {
            // Inclusive day: anything on the 'to' date still matches.
            sql.push_str(&format!(
                " AND substr(m.started_at, 1, 10) <= ?{}",
                args.len() + 1
            ));
            args.push(Box::new(to.to_string()));
        }
        sql.push_str(&format!(
            " ORDER BY bm25(segments_fts), s.id LIMIT ?{} OFFSET ?{}",
            args.len() + 1,
            args.len() + 2
        ));
        args.push(Box::new(limit));
        args.push(Box::new(offset));

        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt
            .query_map(
                rusqlite::params_from_iter(args.iter().map(|a| a.as_ref())),
                |row| {
                    Ok(SearchHit {
                        meeting_id: row.get(0)?,
                        meeting_title: row.get(1)?,
                        started_at: row.get(2)?,
                        segment_id: row.get(3)?,
                        start_ms: row.get(4)?,
                        speaker_name: row.get(5)?,
                        snippet: row.get(6)?,
                    })
                },
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn search(
        &self,
        query: &str,
        offset: i64,
        limit: i64,
        person_id: Option<i64>,
        track: Option<&str>,
        date_from: Option<&str>,
        date_to: Option<&str>,
    ) -> Result<Vec<SearchHit>> {
        let conn = self.conn.lock().unwrap();
        let Some(expr) = Self::build_match_expr(&conn, query) else {
            return Ok(vec![]);
        };
        let unfiltered =
            person_id.is_none() && track.is_none() && date_from.is_none() && date_to.is_none();
        let page = if unfiltered {
            Self::search_page_unfiltered(&conn, &expr, offset, limit)?
        } else {
            None
        };
        let mut rows = match page {
            Some(rows) => rows,
            None => Self::search_page_joined(
                &conn, &expr, offset, limit, person_id, track, date_from, date_to,
            )?,
        };

        // Meeting-notes hits (segment_id = -1 → open the meeting, no seek).
        // Speaker/track filters don't apply to notes, so skip them then;
        // also only on the first page to avoid duplicate appends.
        if person_id.is_none() && track.is_none() && offset == 0 {
            let mut sql = String::from(
                "SELECT m.id, m.title, m.started_at,
                        snippet(meetings_notes_fts, 0, ?1, ?2, ' … ', 12)
                 FROM meetings_notes_fts
                 JOIN meetings m ON m.id = meetings_notes_fts.rowid
                 WHERE meetings_notes_fts MATCH ?3 AND m.deleted_at IS NULL",
            );
            let mut nargs: Vec<Box<dyn rusqlite::ToSql>> = vec![
                Box::new(SNIPPET_OPEN),
                Box::new(SNIPPET_CLOSE),
                Box::new(expr),
            ];
            if let Some(from) = date_from {
                sql.push_str(&format!(" AND m.started_at >= ?{}", nargs.len() + 1));
                nargs.push(Box::new(from.to_string()));
            }
            if let Some(to) = date_to {
                sql.push_str(&format!(
                    " AND substr(m.started_at, 1, 10) <= ?{}",
                    nargs.len() + 1
                ));
                nargs.push(Box::new(to.to_string()));
            }
            sql.push_str(" ORDER BY bm25(meetings_notes_fts) LIMIT 10");
            let mut stmt = conn.prepare(&sql)?;
            let notes_hits = stmt
                .query_map(
                    rusqlite::params_from_iter(nargs.iter().map(|a| a.as_ref())),
                    |row| {
                        Ok(SearchHit {
                            meeting_id: row.get(0)?,
                            meeting_title: row.get(1)?,
                            started_at: row.get(2)?,
                            segment_id: -1,
                            start_ms: 0,
                            speaker_name: Some("Notes".into()),
                            snippet: row.get(3)?,
                        })
                    },
                )?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            rows.extend(notes_hits);
        }
        Ok(rows)
    }
}

#[cfg(test)]
mod tests {
    /// Dev builds before `transcript_rev` joined the v6 step left v6
    /// databases without it; opening one adds the column.
    #[test]
    fn pre_release_v6_without_transcript_rev_is_repaired() {
        let dir = std::env::temp_dir().join(format!("witness-db-v6-repair-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("witness.db");
        let has_rev = |db: &Db| -> bool {
            db.conn
                .lock()
                .unwrap()
                .prepare(
                    "SELECT 1 FROM pragma_table_info('meetings') WHERE name = 'transcript_rev'",
                )
                .unwrap()
                .exists([])
                .unwrap()
        };
        {
            let db = Db::open(&path).unwrap();
            assert!(has_rev(&db));
            db.conn
                .lock()
                .unwrap()
                .execute_batch("ALTER TABLE meetings DROP COLUMN transcript_rev;")
                .unwrap();
            assert!(!has_rev(&db));
        }
        let db = Db::open(&path).unwrap();
        assert!(has_rev(&db));
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    use super::*;

    fn test_db(label: &str) -> (Db, std::path::PathBuf) {
        let unique = chrono::Utc::now().timestamp_nanos_opt().unwrap_or_default();
        let dir = std::env::temp_dir().join(format!(
            "witness-db-{label}-{}-{unique}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        (Db::open(&dir.join("test.db")).unwrap(), dir)
    }

    #[allow(clippy::too_many_arguments)]
    fn add_remote_speaker(
        db: &Db,
        title: &str,
        label: &str,
        display_name: &str,
        embedding: Vec<f32>,
        seconds: f64,
        person_id: Option<i64>,
        auto_labeled: bool,
    ) -> (i64, i64) {
        let meeting_id = db
            .create_meeting(title, "2026-08-01T12:00:00Z", "manual")
            .unwrap();
        db.replace_transcript(
            meeting_id,
            &[NewSpeaker {
                label: label.into(),
                display_name: display_name.into(),
                embedding: Some(embedding),
                emb_seconds: seconds,
                person_id,
                auto_labeled,
            }],
            &[],
            "test",
        )
        .unwrap();
        let speaker_id = db.get_speakers(meeting_id).unwrap()[0].id;
        (meeting_id, speaker_id)
    }

    fn person(db: &Db, name: &str) -> Person {
        db.get_person_by_name(name).unwrap().unwrap()
    }

    fn assert_embedding(actual: &[f32], expected: &[f32]) {
        assert_eq!(actual.len(), expected.len());
        for (actual, expected) in actual.iter().zip(expected) {
            assert!(
                (actual - expected).abs() < 1e-5,
                "expected {expected:?}, got {actual:?}"
            );
        }
    }

    #[test]
    fn repeated_rename_is_idempotent_and_confirming_auto_label_enrolls_once() {
        let (db, dir) = test_db("identity-repeat");
        let (_, first) = add_remote_speaker(
            &db,
            "First",
            "S1",
            "Speaker 1",
            vec![1.0, 0.0],
            10.0,
            None,
            false,
        );
        let alice_id = db.rename_speaker(first, "Alice", true).unwrap().unwrap();
        db.rename_speaker(first, "Alice", true).unwrap();
        let alice = person(&db, "Alice");
        assert_eq!(alice.id, alice_id);
        assert_eq!(alice.sample_seconds, 10.0);
        assert_embedding(&alice.embedding, &[1.0, 0.0]);

        let (second_meeting, auto_match) = add_remote_speaker(
            &db,
            "Second",
            "S1",
            "Alice",
            vec![0.0, 1.0],
            5.0,
            Some(alice_id),
            true,
        );
        assert_eq!(person(&db, "Alice").sample_seconds, 10.0);
        db.rename_speaker(auto_match, "Alice", true).unwrap();
        let alice = person(&db, "Alice");
        assert_eq!(alice.sample_seconds, 15.0);
        assert_embedding(&alice.embedding, &[0.894_427_2, 0.447_213_6]);
        assert!(
            !db.speakers_with_embeddings()
                .unwrap()
                .into_iter()
                .find(|speaker| speaker.id == auto_match)
                .unwrap()
                .auto_labeled
        );
        assert!(!db
            .set_auto_match(auto_match, "Wrong", Some(alice_id))
            .unwrap());
        assert_eq!(
            db.get_speakers(second_meeting)
                .unwrap()
                .into_iter()
                .find(|speaker| speaker.id == auto_match)
                .map(|speaker| speaker.display_name),
            Some("Alice".into())
        );

        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn reassignment_recomputes_both_people_without_double_counting() {
        let (db, dir) = test_db("identity-reassign");
        let (_, first) = add_remote_speaker(
            &db,
            "First",
            "S1",
            "Speaker 1",
            vec![1.0, 0.0],
            6.0,
            None,
            false,
        );
        let (_, second) = add_remote_speaker(
            &db,
            "Second",
            "S1",
            "Speaker 1",
            vec![0.0, 1.0],
            2.0,
            None,
            false,
        );
        db.rename_speaker(first, "Alice", true).unwrap();
        db.rename_speaker(second, "Alice", true).unwrap();
        assert_eq!(person(&db, "Alice").sample_seconds, 8.0);

        let bob_id = db.rename_speaker(second, "Bob", true).unwrap().unwrap();
        db.rename_speaker(second, "Bob", true).unwrap();
        let alice = person(&db, "Alice");
        let bob = person(&db, "Bob");
        assert_eq!(alice.sample_seconds, 6.0);
        assert_embedding(&alice.embedding, &[1.0, 0.0]);
        assert_eq!(bob.id, bob_id);
        assert_eq!(bob.sample_seconds, 2.0);
        assert_embedding(&bob.embedding, &[0.0, 1.0]);

        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unlink_trash_restore_and_delete_are_reflected_in_centroid() {
        let (db, dir) = test_db("identity-delete");
        let (first_meeting, first) = add_remote_speaker(
            &db,
            "First",
            "S1",
            "Speaker 1",
            vec![1.0, 0.0],
            6.0,
            None,
            false,
        );
        let (second_meeting, second) = add_remote_speaker(
            &db,
            "Second",
            "S1",
            "Speaker 1",
            vec![0.0, 1.0],
            2.0,
            None,
            false,
        );
        db.rename_speaker(first, "Alice", true).unwrap();
        db.rename_speaker(second, "Alice", true).unwrap();

        db.rename_speaker(second, "Speaker 1", false).unwrap();
        assert_eq!(person(&db, "Alice").sample_seconds, 6.0);
        db.rename_speaker(second, "Alice", true).unwrap();

        db.soft_delete_meeting(first_meeting).unwrap();
        let alice = person(&db, "Alice");
        assert_eq!(alice.sample_seconds, 2.0);
        assert_embedding(&alice.embedding, &[0.0, 1.0]);

        db.restore_meeting(first_meeting).unwrap();
        let alice = person(&db, "Alice");
        assert_eq!(alice.sample_seconds, 8.0);
        assert_embedding(&alice.embedding, &[0.948_683_3, 0.316_227_76]);

        db.delete_meeting(second_meeting).unwrap();
        let alice = person(&db, "Alice");
        assert_eq!(alice.sample_seconds, 6.0);
        assert_embedding(&alice.embedding, &[1.0, 0.0]);

        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn retranscription_preserves_manual_link_and_replaces_its_evidence() {
        let (db, dir) = test_db("identity-retranscribe");
        let (meeting_id, speaker_id) = add_remote_speaker(
            &db,
            "Meeting",
            "S1",
            "Speaker 1",
            vec![1.0, 0.0],
            10.0,
            None,
            false,
        );
        let alice_id = db
            .rename_speaker(speaker_id, "Alice", true)
            .unwrap()
            .unwrap();
        let replacement = [NewSpeaker {
            label: "S1".into(),
            display_name: "Speaker 1".into(),
            embedding: Some(vec![0.0, 1.0]),
            emb_seconds: 4.0,
            person_id: None,
            auto_labeled: false,
        }];
        db.replace_transcript(meeting_id, &replacement, &[], "test")
            .unwrap();
        db.replace_transcript(meeting_id, &replacement, &[], "test")
            .unwrap();

        let speaker = &db.get_speakers(meeting_id).unwrap()[0];
        assert_eq!(speaker.display_name, "Alice");
        assert_eq!(speaker.person_id, Some(alice_id));
        assert!(!speaker.auto_labeled);
        let alice = person(&db, "Alice");
        assert_eq!(alice.sample_seconds, 4.0);
        assert_embedding(&alice.embedding, &[0.0, 1.0]);

        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn version_four_database_gets_durable_pipeline_queue() {
        let dir = std::env::temp_dir().join(format!("witness-db-v4-test-{}", std::process::id()));
        let path = dir.join("t.db");
        std::fs::create_dir_all(&dir).unwrap();
        drop(Db::open(&path).unwrap());
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "DROP TABLE pipeline_jobs;
                 DROP TABLE speaker_rejections;
                 ALTER TABLE speakers DROP COLUMN review_dismissed;
                 ALTER TABLE meetings DROP COLUMN review_skipped;
                 ALTER TABLE meetings DROP COLUMN title_source;
                 ALTER TABLE meetings DROP COLUMN ai_summary;
                 ALTER TABLE meetings DROP COLUMN ai_summary_at;
                 ALTER TABLE meetings DROP COLUMN ai_summary_stale;
                 ALTER TABLE meetings DROP COLUMN transcript_rev;
                 PRAGMA user_version = 4;",
            )
            .unwrap();
        drop(connection);

        let db = Db::open(&path).unwrap();
        let id = db
            .create_meeting("Migrated", "2026-08-01T12:00:00Z", "manual")
            .unwrap();
        db.save_pipeline_job(id, true, Some("parakeet")).unwrap();
        assert_eq!(db.list_pipeline_jobs().unwrap().len(), 1);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A real v5 layout: today's schema minus the v6 columns, rows written
    /// with v5's SQL, then reopened.
    #[test]
    fn version_five_database_migrates_additively_to_six() {
        let (db, dir) = test_db("v5");
        let path = dir.join("test.db");
        drop(db);
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "DROP TABLE speaker_rejections;
                 ALTER TABLE speakers DROP COLUMN review_dismissed;
                 ALTER TABLE meetings DROP COLUMN review_skipped;
                 ALTER TABLE meetings DROP COLUMN title_source;
                 ALTER TABLE meetings DROP COLUMN ai_summary;
                 ALTER TABLE meetings DROP COLUMN ai_summary_at;
                 ALTER TABLE meetings DROP COLUMN ai_summary_stale;
                 ALTER TABLE meetings DROP COLUMN transcript_rev;
                 PRAGMA user_version = 5;",
            )
            .unwrap();
        for (title, notes) in [
            ("Meeting 2026-08-01 12:00", "budget notes"),
            ("Weekly sync", ""),
            ("Meeting 2nd round", ""),
            ("Meeting 2026-08-01 12:00 (copy)", ""),
        ] {
            connection
                .execute(
                    "INSERT INTO meetings (started_at, title, status, trigger, notes)
                     VALUES ('2026-08-01T12:00:00Z', ?1, 'transcribed', 'auto', ?2)",
                    params![title, notes],
                )
                .unwrap();
        }
        drop(connection);

        let db = Db::open(&path).unwrap();
        {
            let conn = db.conn.lock().unwrap();
            let version: i32 = conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(version, SCHEMA_VERSION);
        }
        let meetings = db.list_meetings(0, 10).unwrap();
        let source = |title: &str| {
            meetings
                .iter()
                .find(|m| m.title == title)
                .map(|m| m.title_source.clone())
                .unwrap()
        };
        assert_eq!(source("Meeting 2026-08-01 12:00"), TitleSource::AUTO);
        // Anything else may be a rename (or a Teams name): protected.
        assert_eq!(source("Weekly sync"), TitleSource::USER);
        assert_eq!(source("Meeting 2nd round"), TitleSource::USER);
        assert_eq!(source("Meeting 2026-08-01 12:00 (copy)"), TitleSource::USER);
        for meeting in &meetings {
            assert_eq!(meeting.ai_summary, "");
            assert_eq!(meeting.ai_summary_at, None);
            assert!(!meeting.ai_summary_stale);
        }
        // Existing data and its FTS survive.
        let hits = db.search("budget", 0, 10, None, None, None, None).unwrap();
        assert_eq!(hits.len(), 1);
        // Opening again is a no-op.
        drop(db);
        let db = Db::open(&path).unwrap();
        assert_eq!(db.list_meetings(0, 10).unwrap().len(), 4);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A real v6 layout (today's minus the v7 review answers) with a
    /// speaker row, reopened: the speaker keeps everything and is not set
    /// aside; the new table works under the old rows.
    #[test]
    fn version_six_database_migrates_additively_to_seven() {
        let (db, dir) = test_db("v6");
        let path = dir.join("test.db");
        drop(db);
        let connection = Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "DROP TABLE speaker_rejections;
                 ALTER TABLE speakers DROP COLUMN review_dismissed;
                 ALTER TABLE meetings DROP COLUMN review_skipped;
                 PRAGMA user_version = 6;
                 INSERT INTO meetings (started_at, title, status, trigger)
                   VALUES ('2026-08-01T12:00:00Z', 'Old', 'transcribed', 'auto');
                 INSERT INTO speakers (meeting_id, label, display_name, auto_labeled)
                   VALUES (1, 'S1', 'Speaker 1', 0);
                 INSERT INTO segments (meeting_id, speaker_id, track, start_ms, end_ms, text)
                   VALUES (1, 1, 'loopback', 0, 5000, 'hello there');",
            )
            .unwrap();
        drop(connection);

        let db = Db::open(&path).unwrap();
        {
            let conn = db.conn.lock().unwrap();
            let version: i32 = conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(version, 7);
        }
        let speaker = &db.get_speakers(1).unwrap()[0];
        assert_eq!(speaker.display_name, "Speaker 1");
        assert!(!speaker.review_dismissed);
        assert_eq!(db.speakers_to_review().unwrap().len(), 1);
        assert!(db.speaker_rejections().unwrap().is_empty());
        drop(db);
        // Opening again is a no-op.
        drop(Db::open(&path).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn set_aside_speakers_leave_the_counts_until_named_or_brought_back() {
        let (db, dir) = test_db("review-dismiss");
        let (meeting, speaker) = add_remote_speaker(
            &db,
            "One",
            "S1",
            "Speaker 1",
            vec![1.0, 0.0],
            5.0,
            None,
            false,
        );
        db.conn
            .lock()
            .unwrap()
            .execute(
                "INSERT INTO segments (meeting_id, speaker_id, track, start_ms, end_ms, text)
                 VALUES (?1, ?2, 'loopback', 0, 5000, 'hi')",
                params![meeting, speaker],
            )
            .unwrap();
        assert_eq!(db.review_counts().unwrap()[&meeting].unnamed, 1);

        assert_eq!(db.set_review_dismissed(&[speaker], true).unwrap(), 1);
        assert_eq!(db.set_review_dismissed(&[speaker], true).unwrap(), 0);
        assert!(db.review_counts().unwrap().is_empty());
        assert!(db.meetings_needing_review().unwrap().is_empty());
        // Still listed, apart, for "Ask again".
        let queue = db.speakers_to_review().unwrap();
        assert_eq!(queue.len(), 1);
        assert!(queue[0].dismissed);
        assert!(db.get_speakers(meeting).unwrap()[0].review_dismissed);

        // Brought back.
        db.set_review_dismissed(&[speaker], false).unwrap();
        assert_eq!(db.review_counts().unwrap()[&meeting].unnamed, 1);
        // Naming clears it too.
        db.set_review_dismissed(&[speaker], true).unwrap();
        db.rename_speaker(speaker, "Speaker 1", false).unwrap();
        assert!(!db.get_speakers(meeting).unwrap()[0].review_dismissed);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn skipped_meetings_leave_the_queue_until_brought_back() {
        let (db, dir) = test_db("review-skip");
        let (meeting, unnamed) = add_remote_speaker(
            &db,
            "Webinar",
            "S1",
            "Speaker 1",
            vec![1.0, 0.0],
            5.0,
            None,
            false,
        );
        let (other, kept) = add_remote_speaker(
            &db,
            "Sync",
            "S1",
            "Speaker 1",
            vec![0.0, 1.0],
            5.0,
            None,
            false,
        );
        for (m, sp) in [(meeting, unnamed), (other, kept)] {
            db.conn
                .lock()
                .unwrap()
                .execute(
                    "INSERT INTO segments (meeting_id, speaker_id, track, start_ms, end_ms, text)
                     VALUES (?1, ?2, 'loopback', 0, 5000, 'hi')",
                    params![m, sp],
                )
                .unwrap();
        }
        assert_eq!(db.speakers_to_review().unwrap().len(), 2);

        assert!(db.set_review_skipped(meeting, true).unwrap());
        assert!(!db.set_review_skipped(meeting, true).unwrap());
        assert!(db.get_meeting(meeting).unwrap().unwrap().review_skipped);
        // Gone everywhere the review rule counts, set-aside list included.
        let queue = db.speakers_to_review().unwrap();
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].meeting_id, other);
        assert!(!db.review_counts().unwrap().contains_key(&meeting));
        let needing: Vec<i64> = db
            .meetings_needing_review()
            .unwrap()
            .iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(needing, vec![other]);
        let skipped = db.review_skipped_meetings().unwrap();
        assert_eq!(skipped.len(), 1);
        assert_eq!(skipped[0].id, meeting);
        // The speakers themselves are untouched.
        assert!(!db.get_speakers(meeting).unwrap()[0].review_dismissed);

        // A binned meeting isn't listed as skipped.
        db.soft_delete_meeting(meeting).unwrap();
        assert!(db.review_skipped_meetings().unwrap().is_empty());
        db.restore_meeting(meeting).unwrap();

        // Brought back.
        assert!(db.set_review_skipped(meeting, false).unwrap());
        assert_eq!(db.speakers_to_review().unwrap().len(), 2);
        assert!(db.review_skipped_meetings().unwrap().is_empty());
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn rejected_guesses_are_never_guessed_again() {
        let (db, dir) = test_db("review-reject");
        let (_, a) = add_remote_speaker(
            &db,
            "A",
            "S1",
            "Speaker 1",
            vec![1.0, 0.0],
            5.0,
            None,
            false,
        );
        let alice = db.rename_speaker(a, "Alice", true).unwrap().unwrap();
        let (_, b) = add_remote_speaker(
            &db,
            "B",
            "S1",
            "Speaker 1",
            vec![0.8, 0.6],
            5.0,
            None,
            false,
        );
        let bob = db.rename_speaker(b, "Bob", true).unwrap().unwrap();
        // Closest to Alice, close enough to Bob too.
        let (meeting, guess) = add_remote_speaker(
            &db,
            "C",
            "S1",
            "Alice",
            vec![0.98, 0.2],
            5.0,
            Some(alice),
            true,
        );

        assert_eq!(db.reject_auto_label(guess).unwrap(), Some(alice));
        // No longer a guess: a second reject does nothing.
        assert_eq!(db.reject_auto_label(guess).unwrap(), None);
        let speaker = db.get_speakers(meeting).unwrap().remove(0);
        assert_eq!(speaker.display_name, "Speaker 1");
        assert_eq!(speaker.person_id, None);
        assert!(!speaker.auto_labeled && speaker.review_dismissed);
        assert_eq!(
            db.speaker_rejections().unwrap()[&guess],
            HashSet::from([alice])
        );
        // A direct attempt to guess Alice again is refused.
        assert!(!db.set_auto_match(guess, "Alice", Some(alice)).unwrap());

        // Re-matching skips Alice and lands on Bob — a new guess, so asked.
        crate::speaker_id::rematch_all(&db, 0.5).unwrap();
        let speaker = db.get_speakers(meeting).unwrap().remove(0);
        assert_eq!(speaker.person_id, Some(bob));
        assert!(speaker.auto_labeled);

        // Forgetting Alice drops the rejection with her.
        db.delete_person(alice).unwrap();
        assert!(db.speaker_rejections().unwrap().is_empty());
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn swap<'a>(
        started_at: &'a str,
        title: &'a str,
        source: &'a str,
        expected_title: &'a str,
        expected_source: &'a str,
    ) -> AutoTitle<'a> {
        AutoTitle {
            started_at,
            title,
            source,
            expected_title,
            expected_source,
        }
    }

    #[test]
    fn automatic_titles_never_replace_a_user_rename() {
        let (db, dir) = test_db("titles");
        let at = "2026-08-01T12:00:00Z";
        let id = db
            .create_meeting("Meeting 2026-08-01 12:00", at, "auto")
            .unwrap();
        let meeting = db.get_meeting(id).unwrap().unwrap();
        assert_eq!(meeting.title_source, TitleSource::AUTO);
        // Teams names it; the AI renames the Teams name.
        let teams = swap(
            at,
            "Q3 planning",
            TitleSource::TEAMS,
            &meeting.title,
            "auto",
        );
        assert!(db.replace_title_if(id, &teams).unwrap());
        let ai = swap(
            at,
            "Q3 budget planning",
            TitleSource::AI,
            "Q3 planning",
            "teams",
        );
        assert!(db.replace_title_if(id, &ai).unwrap());
        // A stale read (the title moved on) does not apply.
        let late = swap(at, "Late", TitleSource::AI, "Q3 planning", "teams");
        assert!(!db.replace_title_if(id, &late).unwrap());
        // The user renames — even to the same text — and wins from then on.
        db.rename_meeting(id, "Q3 budget planning").unwrap();
        let renamed = db.get_meeting(id).unwrap().unwrap();
        assert_eq!(renamed.title_source, TitleSource::USER);
        let again = swap(at, "AI again", TitleSource::AI, "Q3 budget planning", "ai");
        assert!(!db.replace_title_if(id, &again).unwrap());
        assert_eq!(
            db.get_meeting(id).unwrap().unwrap().title,
            "Q3 budget planning"
        );
        assert!(!TitleSource::is_automatic(TitleSource::USER));
        assert!(!TitleSource::is_automatic(TitleSource::AI));
        assert!(TitleSource::is_automatic(TitleSource::TEAMS));
        // Binned meetings take no automatic writes.
        let binned_at = "2026-08-02T09:00:00Z";
        let binned = db
            .create_meeting("Meeting 2026-08-02 09:00", binned_at, "auto")
            .unwrap();
        db.soft_delete_meeting(binned).unwrap();
        let x = swap(
            binned_at,
            "x",
            TitleSource::AI,
            "Meeting 2026-08-02 09:00",
            "auto",
        );
        assert!(!db.replace_title_if(binned, &x).unwrap());
        assert!(!db
            .set_ai_summary(binned, binned_at, 0, "notes", "now")
            .unwrap());
        assert!(!db.is_same_live_meeting(binned, binned_at).unwrap());
        assert!(db.is_same_live_meeting(id, at).unwrap());
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Ids are reused once the newest meeting is purged: a result computed
    /// for the purged meeting must not land on its successor.
    #[test]
    fn results_for_a_purged_meeting_never_land_on_a_reused_id() {
        let (db, dir) = test_db("reuse");
        let old_at = "2026-08-01T12:00:00Z";
        let id = db
            .create_meeting("Meeting 2026-08-01 12:00", old_at, "auto")
            .unwrap();
        db.soft_delete_meeting(id).unwrap();
        db.delete_meeting(id).unwrap();
        let new_at = "2026-08-02T12:00:00Z";
        let reused = db
            .create_meeting("Meeting 2026-08-02 12:00", new_at, "auto")
            .unwrap();
        assert_eq!(reused, id, "SQLite reuses the id");
        let stale = swap(
            old_at,
            "Old AI title",
            TitleSource::AI,
            "Meeting 2026-08-02 12:00",
            "auto",
        );
        assert!(!db.replace_title_if(id, &stale).unwrap());
        assert!(!db.set_ai_summary(id, old_at, 0, "old notes", "t").unwrap());
        assert!(!db.is_same_live_meeting(id, old_at).unwrap());
        let meeting = db.get_meeting(id).unwrap().unwrap();
        assert_eq!(meeting.title, "Meeting 2026-08-02 12:00");
        assert_eq!(meeting.ai_summary, "");
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn retranscription_marks_the_summary_stale_and_purge_removes_it() {
        let (db, dir) = test_db("summary");
        let at = "2026-08-01T12:00:00Z";
        let id = db
            .create_meeting("Meeting 2026-08-01 12:00", at, "manual")
            .unwrap();
        let segment = |text: &str| NewSegment {
            speaker_label: None,
            track: "mic".into(),
            start_ms: 0,
            end_ms: 1000,
            text: text.into(),
        };
        assert_eq!(db.get_meeting(id).unwrap().unwrap().transcript_rev, 0);
        db.replace_transcript(id, &[], &[segment("first")], "parakeet")
            .unwrap();
        let first = db.get_meeting(id).unwrap().unwrap();
        assert!(!first.ai_summary_stale);
        assert_eq!(first.transcript_rev, 1);
        assert!(db
            .set_ai_summary(id, at, 1, "## Summary\nok", "2026-08-01T13:00:00Z")
            .unwrap());
        let fresh = db.get_meeting(id).unwrap().unwrap();
        assert_eq!(fresh.ai_summary, "## Summary\nok");
        assert_eq!(fresh.ai_summary_at.as_deref(), Some("2026-08-01T13:00:00Z"));
        assert!(!fresh.ai_summary_stale);

        db.replace_transcript(id, &[], &[segment("second")], "whisper")
            .unwrap();
        let stale = db.get_meeting(id).unwrap().unwrap();
        assert_eq!(stale.ai_summary, "## Summary\nok", "kept");
        assert!(stale.ai_summary_stale);
        assert_eq!(stale.transcript_rev, 2);
        // Notes written from the first transcript (a request that was in
        // flight during the retranscription) do not clear the flag.
        assert!(!db
            .set_ai_summary(id, at, 1, "## Summary\nlate", "t")
            .unwrap());
        let still = db.get_meeting(id).unwrap().unwrap();
        assert!(still.ai_summary_stale);
        assert_eq!(still.ai_summary, "## Summary\nok");
        assert!(db
            .set_ai_summary(id, at, 2, "## Summary\nnew", "later")
            .unwrap());
        assert!(!db.get_meeting(id).unwrap().unwrap().ai_summary_stale);

        // The bin lists the new columns too; purging removes the row.
        db.soft_delete_meeting(id).unwrap();
        let binned = db.list_deleted_meetings().unwrap();
        assert_eq!(binned[0].0.ai_summary, "## Summary\nnew");
        assert!(!binned[0].1.is_empty(), "deleted_at");
        db.delete_meeting(id).unwrap();
        assert!(db.get_meeting(id).unwrap().is_none());
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn meetings_started_since_filters_bin_and_orders_newest_first() {
        let (db, dir) = test_db("started-since");
        let old = db
            .create_meeting("Old", "2026-07-01T09:00:00+01:00", "manual")
            .unwrap();
        let boundary = db
            .create_meeting("Boundary", "2026-07-10T00:00:00+01:00", "manual")
            .unwrap();
        let newer = db
            .create_meeting("Newer", "2026-07-12T15:30:00+01:00", "auto")
            .unwrap();
        let binned = db
            .create_meeting("Binned", "2026-07-11T10:00:00+01:00", "manual")
            .unwrap();
        db.soft_delete_meeting(binned).unwrap();

        let ids = |from: &str| -> Vec<i64> {
            db.list_meetings_started_since(from)
                .unwrap()
                .into_iter()
                .map(|meeting| meeting.id)
                .collect()
        };
        // A bare date is an inclusive day bound; binned meetings never count.
        assert_eq!(ids("2026-07-10"), vec![newer, boundary]);
        assert_eq!(ids("2026-07-10T00:00:00+01:00"), vec![newer, boundary]);
        assert_eq!(ids("2026-01-01"), vec![newer, boundary, old]);
        assert!(ids("2026-08-01").is_empty());

        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn truncated_search_snippets_use_a_real_ellipsis() {
        let dir =
            std::env::temp_dir().join(format!("witness-db-ellipsis-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("t.db")).unwrap();
        let id = db
            .create_meeting("Long", "2026-07-18T10:00:00+01:00", "manual")
            .unwrap();
        let speakers = vec![NewSpeaker {
            label: "me".into(),
            display_name: "Me".into(),
            embedding: None,
            emb_seconds: 0.0,
            person_id: None,
            auto_labeled: false,
        }];
        let segments = vec![NewSegment {
            speaker_label: Some("me".into()),
            track: "mic".into(),
            start_ms: 0,
            end_ms: 9000,
            text: "one two three four five six seven eight nine ten eleven twelve \
                   thirteen fourteen budget sixteen seventeen eighteen nineteen twenty \
                   twentyone twentytwo twentythree twentyfour"
                .into(),
        }];
        db.replace_transcript(id, &speakers, &segments, "parakeet")
            .unwrap();
        let hits = db.search("budget", 0, 10, None, None, None, None).unwrap();
        assert_eq!(hits.len(), 1);
        let snippet = &hits[0].snippet;
        assert!(snippet.contains(" \u{2026} "), "{snippet:?}");
        assert!(!snippet.contains('\u{e2}'), "mojibake: {snippet:?}");
        drop(db);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn schema_transcript_and_search_roundtrip() {
        let dir = std::env::temp_dir().join(format!("witness-db-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = Db::open(&dir.join("t.db")).unwrap();

        let id = db
            .create_meeting("Test meeting", "2026-07-18T10:00:00+01:00", "manual")
            .unwrap();
        db.finish_recording(id, "2026-07-18T10:30:00+01:00", 1_800_000)
            .unwrap();
        assert_eq!(db.get_meeting(id).unwrap().unwrap().status, "recorded");

        let speakers = vec![
            NewSpeaker {
                label: "me".into(),
                display_name: "Me".into(),
                embedding: None,
                emb_seconds: 0.0,
                person_id: None,
                auto_labeled: false,
            },
            NewSpeaker {
                label: "S1".into(),
                display_name: "Speaker 1".into(),
                embedding: Some(vec![0.6, 0.8]),
                emb_seconds: 12.5,
                person_id: None,
                auto_labeled: false,
            },
        ];
        let segments = vec![
            NewSegment {
                speaker_label: Some("me".into()),
                track: "mic".into(),
                start_ms: 0,
                end_ms: 2000,
                text: "hello budget meeting".into(),
            },
            NewSegment {
                speaker_label: Some("S1".into()),
                track: "loopback".into(),
                start_ms: 2000,
                end_ms: 4000,
                text: "quarterly forecast numbers".into(),
            },
        ];
        db.replace_transcript(id, &speakers, &segments, "parakeet")
            .unwrap();

        let m = db.get_meeting(id).unwrap().unwrap();
        assert_eq!(m.status, "transcribed");
        assert_eq!(m.engine.as_deref(), Some("parakeet"));
        assert_eq!(db.get_speakers(id).unwrap().len(), 2);
        assert_eq!(db.get_segments(id).unwrap().len(), 2);

        // FTS: whole word, prefix (type-ahead), stemming via porter.
        let hits = db
            .search("forecast", 0, 10, None, None, None, None)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert!(hits[0].snippet.contains(SNIPPET_OPEN));
        assert_eq!(hits[0].speaker_name.as_deref(), Some("Speaker 1"));
        assert_eq!(
            db.search("quart", 0, 10, None, None, None, None)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            db.search("meetings", 0, 10, None, None, None, None)
                .unwrap()
                .len(),
            1
        ); // stemmed
        assert!(db
            .search("nonexistentword", 0, 10, None, None, None, None)
            .unwrap()
            .is_empty());
        // Hostile input must not error, just return no rows.
        assert!(db
            .search("\"unbalanced AND ( NEAR", 0, 10, None, None, None, None)
            .unwrap()
            .is_empty());

        // Stored speaker embedding survives the roundtrip.
        let s1 = db
            .get_speakers(id)
            .unwrap()
            .into_iter()
            .find(|s| s.label == "S1")
            .unwrap();
        let (label, emb, secs) = db.get_speaker_embedding(s1.id).unwrap().unwrap();
        assert_eq!(label, "S1");
        assert_eq!(emb.unwrap(), vec![0.6, 0.8]);
        assert!((secs - 12.5).abs() < 1e-9);

        // People: create through enrollment, case-insensitive lookup, delete.
        let alice = db.rename_speaker(s1.id, "Alice", true).unwrap().unwrap();
        assert_eq!(db.get_person_by_name("alice").unwrap().unwrap().id, alice);
        let s1 = db
            .get_speakers(id)
            .unwrap()
            .into_iter()
            .find(|s| s.label == "S1")
            .unwrap();
        assert_eq!(s1.display_name, "Alice");
        assert_eq!(s1.person_id, Some(alice));
        assert!(!s1.auto_labeled);
        assert_eq!(db.list_people().unwrap()[0].embedding, vec![0.6, 0.8]);
        db.delete_person(alice).unwrap();
        assert!(db.list_people().unwrap().is_empty());
        // FK ON DELETE SET NULL cleared the link.
        let s1 = db
            .get_speakers(id)
            .unwrap()
            .into_iter()
            .find(|s| s.label == "S1")
            .unwrap();
        assert_eq!(s1.person_id, None);

        // Notes: FTS-searchable through the same search(), bookmarks CRUD.
        db.set_notes(id, "remember to send the follow-up invoice")
            .unwrap();
        let hits = db.search("invoice", 0, 10, None, None, None, None).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].segment_id, -1);
        assert_eq!(hits[0].speaker_name.as_deref(), Some("Notes"));
        let bm = db.add_bookmark(id, 12_000, "").unwrap();
        db.set_bookmark_note(bm, "key decision").unwrap();
        let bms = db.list_bookmarks(id).unwrap();
        assert_eq!(bms.len(), 1);
        assert_eq!(bms[0].note, "key decision");
        db.delete_bookmark(bm).unwrap();
        assert!(db.list_bookmarks(id).unwrap().is_empty());

        // Recycle bin: soft delete hides, restore brings back.
        db.soft_delete_meeting(id).unwrap();
        assert!(db.list_meetings(0, 10).unwrap().is_empty());
        assert!(db
            .search("budget", 0, 10, None, None, None, None)
            .unwrap()
            .is_empty());
        let binned = db.list_deleted_meetings().unwrap();
        assert_eq!(binned.len(), 1);
        assert_eq!(binned[0].0.id, id);
        assert!(db.save_pipeline_job(id, true, None).is_err());
        db.restore_meeting(id).unwrap();
        assert_eq!(db.list_meetings(0, 10).unwrap().len(), 1);
        assert!(db.list_deleted_meetings().unwrap().is_empty());

        // Processing jobs survive restarts, can be updated for an explicit
        // retry, and are removed only after successful processing.
        db.save_pipeline_job(id, true, Some("whisper")).unwrap();
        assert!(db.pipeline_job_queued(id).unwrap());
        let jobs = db.list_pipeline_jobs().unwrap();
        assert_eq!(jobs.len(), 1);
        assert_eq!(jobs[0].meeting_id, id);
        assert!(jobs[0].transcribe);
        assert_eq!(jobs[0].engine.as_deref(), Some("whisper"));
        let first_revision = jobs[0].revision;
        db.fail_pipeline_job(id, first_revision, "temporary failure")
            .unwrap();
        assert!(!db.pipeline_job_queued(id).unwrap());
        db.save_pipeline_job(id, false, None).unwrap();
        assert!(db.pipeline_job_queued(id).unwrap());
        let jobs = db.list_pipeline_jobs().unwrap();
        assert!(jobs[0].transcribe); // encode-only recovery cannot downgrade it
        assert_eq!(jobs[0].engine.as_deref(), Some("whisper"));
        assert!(jobs[0].revision > first_revision);
        assert!(!db.complete_pipeline_job(id, first_revision).unwrap());
        assert!(db.complete_pipeline_job(id, jobs[0].revision).unwrap());
        assert!(db.list_pipeline_jobs().unwrap().is_empty());

        // Delete cascades through speakers/segments/FTS.
        db.save_pipeline_job(id, false, None).unwrap();
        db.delete_meeting(id).unwrap();
        assert!(db.list_pipeline_jobs().unwrap().is_empty());
        assert!(db
            .search("forecast", 0, 10, None, None, None, None)
            .unwrap()
            .is_empty());
        assert!(db.get_segments(id).unwrap().is_empty());

        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn stats_segments_stream_in_order_and_skip_the_bin() {
        let (db, dir) = test_db("stats-segments");
        let me = NewSpeaker {
            label: "me".into(),
            display_name: "Me".into(),
            embedding: None,
            emb_seconds: 0.0,
            person_id: None,
            auto_labeled: false,
        };
        let line = |label: &str, track: &str, start_ms: i64, text: &str| NewSegment {
            speaker_label: Some(label.into()),
            track: track.into(),
            start_ms,
            end_ms: start_ms + 500,
            text: text.into(),
        };
        let kept = db
            .create_meeting("Kept", "2026-08-01T12:00:00Z", "manual")
            .unwrap();
        let binned = db
            .create_meeting("Binned", "2026-08-02T12:00:00Z", "manual")
            .unwrap();
        for id in [kept, binned] {
            let them = NewSpeaker {
                label: "S1".into(),
                display_name: "Speaker 1".into(),
                ..me.clone()
            };
            db.replace_transcript(
                id,
                &[me.clone(), them],
                &[
                    line("S1", "loopback", 900, "second"),
                    line("me", "mic", 100, "first"),
                ],
                "test",
            )
            .unwrap();
        }
        db.soft_delete_meeting(binned).unwrap();
        let mut rows = Vec::new();
        db.for_each_stats_segment(|row| rows.push(row.clone()))
            .unwrap();
        let got: Vec<_> = rows
            .iter()
            .map(|r| {
                (
                    r.meeting_title.as_str(),
                    r.track.as_str(),
                    r.speaker_name.as_deref(),
                    r.text.as_str(),
                )
            })
            .collect();
        assert_eq!(
            got,
            [
                ("Kept", "mic", Some("Me"), "first"),
                ("Kept", "loopback", Some("Speaker 1"), "second"),
            ]
        );
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn remote_speaker(label: &str, name: &str, person_id: Option<i64>, auto: bool) -> NewSpeaker {
        NewSpeaker {
            label: label.into(),
            display_name: name.into(),
            embedding: Some(vec![1.0, 0.0]),
            emb_seconds: 6.0,
            person_id,
            auto_labeled: auto,
        }
    }

    fn line(label: &str, start_ms: i64, end_ms: i64, text: &str) -> NewSegment {
        NewSegment {
            speaker_label: Some(label.into()),
            track: if label == "me" { "mic" } else { "loopback" }.into(),
            start_ms,
            end_ms,
            text: text.into(),
        }
    }

    #[test]
    fn review_lists_unnamed_speakers_then_guesses() {
        let (db, dir) = test_db("review-queue");
        // A named person, from an explicit rename in an older meeting.
        let named = db
            .create_meeting("Named", "2026-07-30T09:00:00Z", "manual")
            .unwrap();
        db.replace_transcript(
            named,
            &[remote_speaker("S1", "Speaker 1", None, false)],
            &[line("S1", 0, 6_000, "hello")],
            "test",
        )
        .unwrap();
        let alice_speaker = db.get_speakers(named).unwrap()[0].id;
        let alice = db
            .rename_speaker(alice_speaker, "Alice", true)
            .unwrap()
            .unwrap();

        // Older meeting: an unnamed speaker (with four lines), a named one
        // and a stray with too little speech.
        let older = db
            .create_meeting("Older", "2026-08-01T09:00:00Z", "manual")
            .unwrap();
        db.set_audio_path(older, "older.opus").unwrap();
        db.replace_transcript(
            older,
            &[
                remote_speaker("S1", "Speaker 1", None, false),
                remote_speaker("S2", "Bob", None, false),
                remote_speaker("S3", "Speaker 3", None, false),
            ],
            &[
                line("S1", 0, 1_000, "short"),
                line("S1", 2_000, 6_000, "longest"),
                line("S2", 6_000, 9_000, "bob talks"),
                line("S1", 10_000, 12_000, "middle"),
                line("S1", 13_000, 16_000, "second"),
                line("S3", 17_000, 18_000, "stray"),
            ],
            "test",
        )
        .unwrap();
        // Newer meeting: a ≈ guess.
        let newer = db
            .create_meeting("Newer", "2026-08-02T09:00:00Z", "manual")
            .unwrap();
        db.replace_transcript(
            newer,
            &[remote_speaker("S1", "Alice", Some(alice), true)],
            &[line("S1", 0, 5_000, "guess me")],
            "test",
        )
        .unwrap();

        let queue = db.speakers_to_review().unwrap();
        let summary: Vec<(i64, &str, bool)> = queue
            .iter()
            .map(|s| (s.meeting_id, s.label.as_str(), s.auto_labeled))
            .collect();
        assert_eq!(summary, vec![(older, "S1", false), (newer, "S1", true)]);
        let unnamed = &queue[0];
        assert!(unnamed.has_audio);
        assert_eq!(unnamed.talk_ms, 10_000);
        assert_eq!(unnamed.meeting_title, "Older");
        let texts: Vec<&str> = unnamed.clips.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(texts, vec!["longest", "middle", "second"]);
        assert_eq!(queue[1].person_id, Some(alice));
        assert!(!queue[1].has_audio);

        let counts = db.review_counts().unwrap();
        assert_eq!(counts.len(), 2);
        assert_eq!(
            counts[&older],
            ReviewCount {
                unnamed: 1,
                guessed: 0
            }
        );
        assert_eq!(counts[&newer].guessed, 1);
        let ids: Vec<i64> = db
            .meetings_needing_review()
            .unwrap()
            .iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(ids, vec![newer, older]);

        // Binned meetings drop out.
        db.soft_delete_meeting(older).unwrap();
        assert_eq!(db.speakers_to_review().unwrap().len(), 1);
        assert!(!db.review_counts().unwrap().contains_key(&older));
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn confirming_a_guess_links_it_and_teaches_the_print() {
        let (db, dir) = test_db("review-confirm");
        let (_, first) = add_remote_speaker(
            &db,
            "One",
            "S1",
            "Speaker 1",
            vec![1.0, 0.0],
            5.0,
            None,
            false,
        );
        let alice = db.rename_speaker(first, "Alice", true).unwrap().unwrap();
        let (_, guess) = add_remote_speaker(
            &db,
            "Two",
            "S1",
            "Alice",
            vec![0.0, 1.0],
            3.0,
            Some(alice),
            true,
        );
        let (_, unnamed) = add_remote_speaker(
            &db,
            "Three",
            "S1",
            "Speaker 1",
            vec![0.0, 1.0],
            3.0,
            None,
            false,
        );
        assert!((person(&db, "Alice").sample_seconds - 5.0).abs() < 1e-9);

        // Not a guess: untouched.
        assert_eq!(db.confirm_auto_labels(&[unnamed, first]).unwrap(), 0);
        assert_eq!(db.confirm_auto_labels(&[guess]).unwrap(), 1);
        let confirmed = db
            .speakers_with_embeddings()
            .unwrap()
            .into_iter()
            .find(|s| s.id == guess)
            .unwrap();
        assert!(!confirmed.auto_labeled);
        assert_eq!(confirmed.person_id, Some(alice));
        assert_eq!(confirmed.display_name, "Alice");
        let alice_row = person(&db, "Alice");
        assert!((alice_row.sample_seconds - 8.0).abs() < 1e-9);
        // Confirming again changes nothing.
        assert_eq!(db.confirm_auto_labels(&[guess]).unwrap(), 0);
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn plan(conn: &Connection, sql: &str) -> String {
        let mut stmt = conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        let mut rows = stmt.raw_query();
        let mut plan = String::new();
        while let Some(row) = rows.next().unwrap() {
            plan += &row.get::<_, String>(3).unwrap();
            plan.push('\n');
        }
        plan
    }

    /// A database from a build without the speaker index (same
    /// `user_version`) gets it on open.
    #[test]
    fn speaker_index_is_added_to_an_existing_schema_seven_database() {
        let (db, dir) = test_db("speaker-index");
        let lookup = "SELECT 1 FROM segments WHERE speaker_id = 1";
        db.conn
            .lock()
            .unwrap()
            .execute_batch("DROP INDEX idx_segments_speaker;")
            .unwrap();
        assert!(plan(&db.conn.lock().unwrap(), lookup).contains("SCAN segments"));
        drop(db);

        let db = Db::open(&dir.join("test.db")).unwrap();
        {
            let conn = db.conn.lock().unwrap();
            assert!(plan(&conn, lookup).contains("idx_segments_speaker (speaker_id=?)"));
            let version: i32 = conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(version, 7, "0.3.3 must still open the database");
        }
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// xorshift64: reproducible randomness for the equivalence tests.
    struct Rng(u64);
    impl Rng {
        fn below(&mut self, n: u64) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 >> 11) % n
        }
        fn one_in(&mut self, n: u64) -> bool {
            self.below(n) == 0
        }
    }

    /// A small archive in every state the queries tell apart: binned and
    /// skipped meetings; named, guessed, set-aside, odd-labelled and silent
    /// speakers; lines without a speaker, empty lines and equal times.
    fn random_archive(db: &Db, seed: u64) {
        let mut rng = Rng(seed);
        let people: Vec<i64> = {
            let conn = db.conn.lock().unwrap();
            (0..6)
                .map(|i| {
                    conn.execute(
                        "INSERT INTO people (name, embedding, created_at) VALUES (?1, x'', '')",
                        params![format!("Person {i}")],
                    )
                    .unwrap();
                    conn.last_insert_rowid()
                })
                .collect()
        };
        for m in 0..60 {
            let day = 1 + rng.below(20);
            let id = db
                .create_meeting(
                    &format!("M{m}"),
                    &format!("2026-08-{day:02}T09:00:00Z"),
                    "auto",
                )
                .unwrap();
            let mut speakers = vec![remote_speaker("me", "Me", None, false)];
            for label in ["S1", "S2", "S3", "X4"].iter().take(rng.below(5) as usize) {
                let person = people[rng.below(6) as usize];
                let default = default_speaker_name(label);
                speakers.push(match rng.below(5) {
                    0 => remote_speaker(label, &format!("Person {person}"), Some(person), false),
                    1 | 2 => remote_speaker(label, &format!("Person {person}"), Some(person), true),
                    _ => remote_speaker(label, &default, None, false),
                });
            }
            let lines: Vec<NewSegment> = (0..rng.below(30))
                .map(|_| {
                    let who = rng.below(speakers.len() as u64 + 1) as usize;
                    let start = rng.below(20) as i64 * 500;
                    let text: Vec<String> = (0..rng.below(9))
                        .map(|_| match rng.below(12) {
                            0 => String::new(), // a double space
                            n => format!("word{}", n * rng.below(4)),
                        })
                        .collect();
                    NewSegment {
                        speaker_label: speakers.get(who).map(|s| s.label.clone()),
                        track: if who == 0 { "mic" } else { "loopback" }.into(),
                        start_ms: start,
                        end_ms: start + rng.below(6) as i64 * 400,
                        text: text.join(" "),
                    }
                })
                .collect();
            db.replace_transcript(id, &speakers, &lines, "test")
                .unwrap();
            if rng.one_in(3) {
                db.set_notes(id, "word0 word5 notes").unwrap();
            }
            if rng.one_in(3) {
                db.set_audio_path(id, "x.opus").unwrap();
            }
            if rng.one_in(5) {
                db.set_review_skipped(id, true).unwrap();
            }
            let dismissed: Vec<i64> = db
                .get_speakers(id)
                .unwrap()
                .iter()
                .filter(|s| s.label != "me" && rng.one_in(4))
                .map(|s| s.id)
                .collect();
            db.set_review_dismissed(&dismissed, true).unwrap();
            if rng.one_in(5) {
                db.soft_delete_meeting(id).unwrap();
            }
        }
    }

    /// Run a query as 0.3.3 shipped it; rows as debug text, in order.
    fn shipped(db: &Db, sql: &str, args: &[&dyn rusqlite::ToSql]) -> Vec<String> {
        let conn = db.conn.lock().unwrap();
        let mut stmt = conn.prepare(sql).unwrap();
        let columns = stmt.column_count();
        let rows = stmt
            .query_map(args, |row| {
                (0..columns)
                    .map(|i| {
                        row.get::<_, rusqlite::types::Value>(i)
                            .map(|v| format!("{v:?}"))
                    })
                    .collect::<rusqlite::Result<Vec<_>>>()
            })
            .unwrap();
        rows.map(|r| r.unwrap().join("|")).collect()
    }

    /// The values of one expected row, formatted as [`shipped`] does.
    macro_rules! row {
        ($($v:expr),* $(,)?) => {
            [$(format!("{:?}", rusqlite::types::Value::from($v))),*].join("|")
        };
    }

    const SHIPPED_TALK: &str = "WITH talk AS (
         SELECT speaker_id, SUM(end_ms - start_ms) AS ms FROM segments
         WHERE speaker_id IS NOT NULL GROUP BY speaker_id)";

    #[test]
    fn review_queries_match_the_shipped_ones() {
        let mut seen = 0;
        for seed in 1..=8 {
            let (db, dir) = test_db(&format!("review-equal-{seed}"));
            random_archive(&db, seed);

            let expected = shipped(
                &db,
                &format!(
                    "{SHIPPED_TALK}
                     SELECT sp.id, sp.meeting_id, m.title, m.started_at, sp.label, sp.display_name,
                            sp.person_id, sp.auto_labeled, m.audio_path IS NOT NULL, t.ms,
                            sp.auto_labeled = 0 AND sp.review_dismissed = 1 AS dismissed
                     FROM speakers sp
                     JOIN meetings m ON m.id = sp.meeting_id
                     JOIN talk t ON t.speaker_id = sp.id
                     WHERE {ASKABLE} AND t.ms >= ?1
                     ORDER BY dismissed, sp.auto_labeled, m.started_at DESC, sp.label, sp.id"
                ),
                &[&REVIEW_MIN_TALK_MS],
            );
            let got = db.speakers_to_review().unwrap();
            seen += got.len();
            let mut rows: Vec<_> = got.iter().collect();
            // Two meetings can start together; that order was never defined.
            rows.sort_by(|a, b| {
                (a.dismissed, a.auto_labeled)
                    .cmp(&(b.dismissed, b.auto_labeled))
                    .then_with(|| b.started_at.cmp(&a.started_at))
                    .then_with(|| (&a.label, a.speaker_id).cmp(&(&b.label, b.speaker_id)))
            });
            let in_order = |r: &ReviewSpeaker| {
                (
                    r.dismissed,
                    r.auto_labeled,
                    r.started_at.clone(),
                    r.label.clone(),
                )
            };
            assert!(got
                .iter()
                .map(in_order)
                .eq(rows.iter().map(|r| in_order(r))));
            let rows: Vec<String> = rows
                .iter()
                .map(|r| {
                    row![
                        r.speaker_id,
                        r.meeting_id,
                        r.meeting_title.clone(),
                        r.started_at.clone(),
                        r.label.clone(),
                        r.display_name.clone(),
                        r.person_id,
                        i64::from(r.auto_labeled),
                        i64::from(r.has_audio),
                        r.talk_ms,
                        i64::from(r.dismissed),
                    ]
                })
                .collect();
            assert_eq!(rows, expected);

            let expected = shipped(
                &db,
                &format!(
                    "SELECT speaker_id, id, start_ms, end_ms, text FROM (
                         SELECT s.speaker_id, s.id, s.start_ms, s.end_ms, s.text,
                                ROW_NUMBER() OVER (
                                    PARTITION BY s.speaker_id
                                    ORDER BY s.end_ms - s.start_ms DESC, s.start_ms) AS rn
                         FROM segments s
                         WHERE s.speaker_id IN (SELECT sp.id FROM speakers sp
                                                JOIN meetings m ON m.id = sp.meeting_id
                                                WHERE {ASKABLE}))
                     WHERE rn <= ?1
                     ORDER BY speaker_id, start_ms"
                ),
                &[&REVIEW_CLIPS],
            );
            let mut by_speaker: Vec<_> = got.iter().collect();
            by_speaker.sort_by_key(|r| r.speaker_id);
            let clips: Vec<String> = by_speaker
                .iter()
                .flat_map(|r| {
                    r.clips.iter().map(|c| {
                        row![
                            r.speaker_id,
                            c.segment_id,
                            c.start_ms,
                            c.end_ms,
                            c.text.clone()
                        ]
                    })
                })
                .collect();
            // The old query also ranked speakers under the talk minimum.
            let listed: HashSet<String> = got.iter().map(|r| row![r.speaker_id]).collect();
            let expected: Vec<String> = expected
                .into_iter()
                .filter(|r| listed.contains(r.split('|').next().unwrap()))
                .collect();
            assert_eq!(clips, expected);

            let expected = shipped(
                &db,
                &format!(
                    "{SHIPPED_TALK}
                     SELECT sp.meeting_id, SUM(sp.auto_labeled = 0), SUM(sp.auto_labeled = 1)
                     FROM speakers sp
                     JOIN meetings m ON m.id = sp.meeting_id
                     JOIN talk t ON t.speaker_id = sp.id
                     WHERE {NEEDS_REVIEW} AND t.ms >= ?1
                     GROUP BY sp.meeting_id"
                ),
                &[&REVIEW_MIN_TALK_MS],
            );
            let mut counts: Vec<_> = db.review_counts().unwrap().into_iter().collect();
            counts.sort_by_key(|(id, _)| *id);
            let counts: Vec<String> = counts
                .iter()
                .map(|(id, c)| row![*id, c.unnamed, c.guessed])
                .collect();
            assert_eq!(counts, expected);

            let expected = shipped(
                &db,
                &format!(
                    "{SHIPPED_TALK}
                     SELECT id FROM meetings WHERE id IN (
                         SELECT sp.meeting_id FROM speakers sp
                         JOIN meetings m ON m.id = sp.meeting_id
                         JOIN talk t ON t.speaker_id = sp.id
                         WHERE {NEEDS_REVIEW} AND t.ms >= ?1)
                     ORDER BY started_at DESC"
                ),
                &[&REVIEW_MIN_TALK_MS],
            );
            let needing: Vec<String> = db
                .meetings_needing_review()
                .unwrap()
                .iter()
                .map(|m| row![m.id])
                .collect();
            assert_eq!(needing, expected);
            drop(db);
            let _ = std::fs::remove_dir_all(&dir);
        }
        assert!(
            seen > 100,
            "the random archives must have speakers to review"
        );
    }

    /// The review queries' talk time never reads the segments table itself.
    #[test]
    fn review_talk_time_comes_from_the_index() {
        let (db, dir) = test_db("review-plan");
        let plan = plan(
            &db.conn.lock().unwrap(),
            &format!(
                "SELECT sp.id FROM speakers sp JOIN meetings m ON m.id = sp.meeting_id
                 WHERE {NEEDS_REVIEW} AND {TALK_MS} >= 1"
            ),
        );
        assert!(plan.contains("SEARCH t USING COVERING INDEX idx_segments_speaker"));
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn search_matches_the_shipped_query() {
        // Exactly 0.3.3's statement, filters in its order.
        let shipped_search = |db: &Db,
                              query: &str,
                              offset: i64,
                              limit: i64,
                              person: Option<i64>,
                              track: Option<&str>,
                              from: Option<&str>,
                              to: Option<&str>| {
            let expr = Db::build_match_expr(&db.conn.lock().unwrap(), query).unwrap();
            shipped(
                db,
                "SELECT m.id, m.title, m.started_at, s.id, s.start_ms, sp.display_name,
                        snippet(segments_fts, 0, ?1, ?2, ' … ', 12)
                 FROM segments_fts
                 JOIN segments s ON s.id = segments_fts.rowid
                 JOIN meetings m ON m.id = s.meeting_id
                 LEFT JOIN speakers sp ON sp.id = s.speaker_id
                 WHERE segments_fts MATCH ?3 AND m.deleted_at IS NULL
                   AND (?4 IS NULL OR sp.person_id = ?4) AND (?5 IS NULL OR s.track = ?5)
                   AND (?6 IS NULL OR m.started_at >= ?6)
                   AND (?7 IS NULL OR substr(m.started_at, 1, 10) <= ?7)
                 ORDER BY bm25(segments_fts) LIMIT ?8 OFFSET ?9",
                &[
                    &SNIPPET_OPEN,
                    &SNIPPET_CLOSE,
                    &expr,
                    &person,
                    &track,
                    &from,
                    &to,
                    &limit,
                    &offset,
                ],
            )
        };
        let mut found = 0;
        for seed in 1..=4 {
            let (db, dir) = test_db(&format!("search-equal-{seed}"));
            random_archive(&db, seed);
            for query in [
                "word0",
                "word",
                "word5 word0",
                "word0 OR word6",
                "\"word0 word5\"",
                "zz",
            ] {
                for (offset, limit) in [(0, 10), (10, 10), (0, 400), (300, 40), (2_000, 10)] {
                    for (person, track, from, to) in [
                        (None, None, None, None),
                        (Some(2), None, None, None),
                        (None, Some("mic"), None, None),
                        (None, None, Some("2026-08-05"), Some("2026-08-12")),
                        (Some(3), Some("loopback"), Some("2026-08-02"), None),
                    ] {
                        let expected =
                            shipped_search(&db, query, offset, limit, person, track, from, to);
                        let got: Vec<String> = db
                            .search(query, offset, limit, person, track, from, to)
                            .unwrap()
                            .into_iter()
                            .filter(|hit| hit.segment_id != -1) // notes hits: unchanged
                            .map(|h| {
                                row![
                                    h.meeting_id,
                                    h.meeting_title,
                                    h.started_at,
                                    h.segment_id,
                                    h.start_ms,
                                    h.speaker_name,
                                    h.snippet,
                                ]
                            })
                            .collect();
                        assert_eq!(
                            got, expected,
                            "{query} {offset} {limit} {person:?} {track:?}"
                        );
                        found += got.len();
                    }
                }
            }
            drop(db);
            let _ = std::fs::remove_dir_all(&dir);
        }
        assert!(found > 1_000);
    }

    /// The best-ranked hits all sit in the bin: more of them than the
    /// unfiltered page keeps in reserve, so it has to fall back.
    #[test]
    fn search_looks_past_a_bin_full_of_better_hits() {
        let (db, dir) = test_db("search-bin");
        let meeting = |text: &str, lines: i64| {
            let id = db
                .create_meeting("M", "2026-08-01T12:00:00Z", "auto")
                .unwrap();
            let lines: Vec<_> = (0..lines).map(|i| line("S1", i, i + 1, text)).collect();
            db.replace_transcript(id, &[remote_speaker("S1", "A", None, false)], &lines, "t")
                .unwrap();
            id
        };
        let binned = meeting("budget", 500);
        let live = meeting("the budget came up once in a much longer line", 3);
        db.soft_delete_meeting(binned).unwrap();
        let conn = db.conn.lock().unwrap();
        assert!(Db::search_page_unfiltered(&conn, "budget", 0, 40)
            .unwrap()
            .is_none());
        drop(conn);
        let hits = db.search("budget", 0, 40, None, None, None, None).unwrap();
        assert_eq!(hits.len(), 3);
        assert!(hits.iter().all(|h| h.meeting_id == live));
        drop(db);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
