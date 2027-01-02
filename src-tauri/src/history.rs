//! What every image is labelled now, what it was labelled before, and which run said so.
//!
//! `.image-categorizer-labels.db` beside the library holds
//! - `labels`: the label in force, one row per image and field. This is the table other apps read.
//! - `changes`: every label change, with the old and the new value, so any earlier state can be worked
//!   out by undoing them. Nothing here is ever edited.
//! - `runs`: one row per analysis run: model, instructions, settings, when, how many.
//! - `old_answers`: a model answer copied here BEFORE another one replaces it. If the copy fails, the
//!   replacement does not happen.
//! - `held`: a lower NSFW level the rules came to, waiting for the user. A level the model gave is raised by
//!   the rules alone, never lowered.
//!
//! **Kept for good, but small.** At the start of each month the finished months move into
//! `.image-categorizer-history\`, one sealed file each: JSON lines inside standard Zstandard, readable
//! without this app. Only what cannot be made again is kept: thumbnails, search indexes and the like are not.
//!
//! **Backups are for when a file is damaged; history is for going back.** Restoring a backup also undoes
//! everything done by hand since. A packed copy of the label file is written weekly and of the answers
//! monthly, each opened and compared after writing, with a second copy on another disk.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rusqlite::{params, Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior};
use serde::Serialize;

pub const DB_FILE_NAME: &str = ".image-categorizer-labels.db";
pub const DIR_NAME: &str = ".image-categorizer-history";
pub const CATEGORY: &str = "category";
pub const LEVEL: &str = "level";
/// `by` of a label put back from an earlier version. The rules leave it alone, like one set by hand.
pub const BY_RESTORED: &str = "restored";
pub const BY_HAND: &str = "manual";
/// `by` of a label the user set in a viewer, straight in this store. Nothing else changes it.
pub const BY_USER: &str = "hand";
/// Goes up whenever a label changes, so a viewer can ask for one number instead of reading them all.
const LABELS_VERSION: &str = "labels-version";

const SIDECAR: &str = ".image-categorizer.json";
const WEEK: Duration = Duration::from_secs(7 * 86_400);
const MONTH: Duration = Duration::from_secs(30 * 86_400);
const PACK_LEVEL: i32 = 9;
/// A day on which at least this many images that already had a label got another one is offered as a version.
/// Days that only brought new images are not: going back past them changes nothing.
const VERSION_MIN_CHANGES: i64 = 25;

const README: &str = "History of the labels in this image library, written by image-categorizer-tauri.

labels-YYYY-MM.jsonl.zst    every label change of that month: when, image, field, old and new value,
                            and what decided each (\"manual\" is by hand).
answers-YYYY-MM.jsonl.zst   model answers that were replaced that month, whole, with the model that gave them.
backups\\                    packed copies of the label file (weekly) and of the answers database (monthly).

Everything is standard Zstandard compression around plain text, one JSON object per line. An image's id is
its content hash. The newest month is still in ..\\.image-categorizer-labels.db. Files here are never
changed after they are written, and nothing deletes them.
";

/// A label: its value and what decided it.
pub type Label = (Option<String>, Option<String>);

fn failed(error: impl std::fmt::Display) -> String {
    format!("Label history: {error}")
}

pub fn db_path(root: &Path) -> PathBuf {
    root.join(DB_FILE_NAME)
}

pub fn dir(root: &Path) -> PathBuf {
    root.join(DIR_NAME)
}

pub fn open(root: &Path) -> Result<Connection, String> {
    let connection = Connection::open(db_path(root)).map_err(failed)?;
    connection.busy_timeout(Duration::from_secs(15)).map_err(failed)?;
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS labels (
                hash TEXT NOT NULL, field TEXT NOT NULL, value TEXT, decided_by TEXT, at TEXT NOT NULL,
                PRIMARY KEY (hash, field)
             ) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS changes (
                id INTEGER PRIMARY KEY, at TEXT NOT NULL, source TEXT NOT NULL, hash TEXT NOT NULL, field TEXT NOT NULL,
                old TEXT, old_by TEXT, new TEXT, new_by TEXT
             );
             CREATE INDEX IF NOT EXISTS changes_by_hash ON changes (hash);
             CREATE TABLE IF NOT EXISTS runs (
                id INTEGER PRIMARY KEY, kind TEXT NOT NULL, started_at TEXT NOT NULL, ended_at TEXT, model TEXT NOT NULL,
                prompt_version INTEGER NOT NULL, items INTEGER NOT NULL DEFAULT 0, meta TEXT NOT NULL DEFAULT '{}'
             );
             CREATE TABLE IF NOT EXISTS old_answers (
                id INTEGER PRIMARY KEY, replaced_at TEXT NOT NULL, hash TEXT NOT NULL, answer TEXT NOT NULL
             );
             CREATE INDEX IF NOT EXISTS old_answers_by_hash ON old_answers (hash);
             CREATE TABLE IF NOT EXISTS held (
                hash TEXT NOT NULL, field TEXT NOT NULL, value TEXT, decided_by TEXT, at TEXT NOT NULL,
                PRIMARY KEY (hash, field)
             ) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS sealed (
                file TEXT PRIMARY KEY, kind TEXT NOT NULL, first_at TEXT NOT NULL, last_at TEXT NOT NULL,
                items INTEGER NOT NULL, bytes INTEGER NOT NULL
             );
             CREATE TABLE IF NOT EXISTS files (hash TEXT PRIMARY KEY, path TEXT NOT NULL) WITHOUT ROWID;
             CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID;",
        )
        .map_err(failed)?;
    Ok(connection)
}

/// A transaction that is there to write, in turn with the other programs. One that starts by reading cannot wait
/// when it comes to write: SQLite answers "database is locked" at once, busy timeout or not.
pub fn write(db: &mut Connection) -> Result<Transaction<'_>, String> {
    db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(failed)
}

fn meta(db: &Connection, key: &str) -> Option<String> {
    db.query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| row.get(0)).optional().ok().flatten()
}

fn set_meta(db: &Connection, key: &str, value: &str) -> Result<(), String> {
    db.execute("INSERT INTO meta VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value", params![key, value])
        .map(|_| ())
        .map_err(failed)
}

fn iso(time: SystemTime) -> String {
    crate::iso_of(time)
}

/// How revealing a level is, for the one rule that must not get it wrong. `None` = not a level at all.
pub fn strength(value: Option<&str>) -> u8 {
    match value.map(str::to_ascii_lowercase).as_deref() {
        Some("explicit") => 3,
        Some("nudity") => 2,
        Some("suggestive") => 1,
        _ => 0,
    }
}

// -------------------------------------------------------------------------------------------
// Taking note
// -------------------------------------------------------------------------------------------

/// Brings `labels` up to `now` for one field, and writes down every difference. `now` is the whole library,
/// so an edit another app made to the label file is caught by the next save here. An image that is gone from
/// `now` keeps its label and its history.
///
/// `at` of a change is the time the label itself carries, if that is later than the last look.
pub fn note<'a>(
    db: &mut Connection,
    field: &str,
    source: &str,
    now: impl IntoIterator<Item = (&'a str, Label, Option<&'a str>)>,
) -> Result<usize, String> {
    // Before the labels are read, so that none set by hand meanwhile is written over.
    let transaction = write(db)?;
    let known: HashMap<String, Label> = {
        let mut statement = transaction.prepare("SELECT hash, value, decided_by FROM labels WHERE field = ?1").map_err(failed)?;
        let rows = statement.query_map([field], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?)))).map_err(failed)?;
        rows.collect::<Result<_, _>>().map_err(failed)?
    };
    let looked = format!("looked:{field}");
    let since = meta(&transaction, &looked).unwrap_or_default();
    let stamp = crate::now_iso();
    let mut changed = 0;
    {
        let mut write = transaction
            .prepare(
                "INSERT INTO labels VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(hash, field) DO UPDATE SET
                    value = excluded.value, decided_by = excluded.decided_by, at = excluded.at",
            )
            .map_err(failed)?;
        let mut log = transaction
            .prepare("INSERT INTO changes (at, source, hash, field, old, old_by, new, new_by) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)")
            .map_err(failed)?;
        let mut hold = transaction
            .prepare(
                "INSERT INTO held VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(hash, field) DO UPDATE SET
                    value = excluded.value, decided_by = excluded.decided_by, at = excluded.at",
            )
            .map_err(failed)?;
        let mut release = transaction.prepare("DELETE FROM held WHERE hash = ?1 AND field = ?2").map_err(failed)?;
        let holding: HashSet<String> = {
            let mut statement = transaction.prepare("SELECT hash FROM held WHERE field = ?1").map_err(failed)?;
            let rows = statement.query_map([field], |row| row.get(0)).map_err(failed)?;
            rows.collect::<Result<_, _>>().map_err(failed)?
        };
        for (hash, (value, by), own_time) in now {
            let old = known.get(hash);
            let same = old.is_some_and(|(old_value, old_by)| *old_value == value && *old_by == by);
            if old.is_some_and(|(_, old_by)| old_by.as_deref() == Some(BY_USER)) {
                continue;
            }
            if !same {
                if let Some((old_value, old_by)) = old {
                    let lower = strength(value.as_deref()) < strength(old_value.as_deref());
                    if field == LEVEL && lower && old_by.as_deref() == Some("rating") && by.as_deref() != Some(BY_HAND) {
                        hold.execute(params![hash, field, value, by, stamp]).map_err(failed)?;
                        continue;
                    }
                }
                let at = own_time.filter(|time| *time > since.as_str() && *time < stamp.as_str()).unwrap_or(&stamp);
                let (old_value, old_by) = old.cloned().unwrap_or_default();
                write.execute(params![hash, field, value, by, at]).map_err(failed)?;
                log.execute(params![at, source, hash, field, old_value, old_by, value, by]).map_err(failed)?;
                changed += 1;
            }
            if holding.contains(hash) {
                release.execute(params![hash, field]).map_err(failed)?;
            }
        }
    }
    transaction
        .execute(
            "INSERT INTO meta VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![looked, stamp],
        )
        .map_err(failed)?;
    if changed > 0 {
        labels_changed(&transaction)?;
    }
    transaction.commit().map_err(failed)?;
    Ok(changed)
}

/// Writes down where each image is, for the viewers: they list a picture that is new to the library by it. No
/// label, so no history.
pub fn note_paths<'a>(db: &mut Connection, paths: impl IntoIterator<Item = (&'a str, &'a str)>) -> Result<usize, String> {
    let known: HashMap<String, String> = {
        let mut statement = db.prepare("SELECT hash, path FROM files").map_err(failed)?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?))).map_err(failed)?;
        rows.collect::<Result<_, _>>().map_err(failed)?
    };
    let transaction = db.transaction().map_err(failed)?;
    let mut changed = 0;
    for (hash, path) in paths {
        if !path.is_empty() && known.get(hash).map(String::as_str) != Some(path) {
            transaction.execute("INSERT OR REPLACE INTO files VALUES (?1, ?2)", params![hash, path]).map_err(failed)?;
            changed += 1;
        }
    }
    transaction.commit().map_err(failed)?;
    Ok(changed)
}

/// What decided a label that a person set in one of the apps. Nothing but another such choice changes it.
pub const BY_PERSON: &str = "hand";

/// The labels in force that the app lists images by.
#[derive(Debug, Clone, Default)]
pub struct InForce {
    pub kind: Option<String>,
    pub level: Option<String>,
    pub title: Option<String>,
    /// "low quality", "blank" or "previously pinned".
    pub mark: Option<String>,
    /// What could be used against the user, and the kind of page of their own money (`private_info`).
    pub private: Option<String>,
    pub money: Option<String>,
}

/// The marks that came with an older category, as against those set as a mark or found by a detector.
pub fn marks_from_categories(db: &Connection) -> Result<Vec<(String, String)>, String> {
    let mut statement = db
        .prepare("SELECT hash, value FROM labels WHERE field = 'mark' AND value IS NOT NULL AND decided_by IN (?1, ?2)")
        .map_err(failed)?;
    let rows = statement.query_map([BY_HAND, BY_RESTORED], |row| Ok((row.get(0)?, row.get(1)?))).map_err(failed)?;
    rows.collect::<Result<_, _>>().map_err(failed)
}

/// The images that carry a mark. Set in a viewer or here, or taken over from the older categories.
pub fn marked(root: &Path) -> Result<HashMap<String, String>, String> {
    let db = open(root)?;
    let mut statement = db.prepare("SELECT hash, value FROM labels WHERE field = 'mark' AND value IS NOT NULL").map_err(failed)?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?))).map_err(failed)?;
    rows.collect::<Result<_, _>>().map_err(failed)
}

pub fn in_force(root: &Path) -> Result<HashMap<String, InForce>, String> {
    let db = open(root)?;
    let mut statement =
        db.prepare("SELECT hash, field, value FROM labels WHERE field IN ('type', 'level', 'title', 'mark', 'private', 'money') AND value IS NOT NULL").map_err(failed)?;
    let mut rows = statement.query([]).map_err(failed)?;
    let mut labels: HashMap<String, InForce> = HashMap::new();
    while let Some(row) = rows.next().map_err(failed)? {
        let label = labels.entry(row.get(0).map_err(failed)?).or_default();
        let value = Some(row.get(2).map_err(failed)?);
        match row.get_ref(1).map_err(failed)?.as_str().map_err(failed)? {
            "type" => label.kind = value,
            "level" => label.level = value,
            "mark" => label.mark = value,
            "private" => label.private = value,
            "money" => label.money = value,
            _ => label.title = value,
        }
    }
    Ok(labels)
}

/// Every label one image has now, by field.
pub fn labels_of(root: &Path, hash: &str) -> Result<HashMap<String, String>, String> {
    let db = open(root)?;
    let mut statement = db.prepare("SELECT field, value FROM labels WHERE hash = ?1 AND value IS NOT NULL").map_err(failed)?;
    let rows = statement.query_map([hash], |row| Ok((row.get(0)?, row.get(1)?))).map_err(failed)?;
    rows.collect::<Result<_, _>>().map_err(failed)
}

/// Sets a label by a person's hand on these images. Returns how many changed.
pub fn set_by_person(db: &mut Connection, field: &str, value: &str, hashes: &[String]) -> Result<usize, String> {
    let at = crate::now_iso();
    let transaction = write(db)?;
    let mut changed = 0;
    for hash in hashes {
        let before: Option<Label> = transaction
            .query_row("SELECT value, decided_by FROM labels WHERE hash = ?1 AND field = ?2", params![hash, field], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()
            .map_err(failed)?;
        let (old, old_by) = before.unwrap_or_default();
        if old.as_deref() == Some(value) && old_by.as_deref() == Some(BY_PERSON) {
            continue;
        }
        transaction
            .execute(
                "INSERT INTO labels VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(hash, field) DO UPDATE SET
                    value = excluded.value, decided_by = excluded.decided_by, at = excluded.at",
                params![hash, field, value, BY_PERSON, at],
            )
            .map_err(failed)?;
        transaction
            .execute(
                "INSERT INTO changes (at, source, hash, field, old, old_by, new, new_by) VALUES (?1, 'image-categorizer', ?2, ?3, ?4, ?5, ?6, ?7)",
                params![at, hash, field, old, old_by, value, BY_PERSON],
            )
            .map_err(failed)?;
        transaction.execute("DELETE FROM held WHERE hash = ?1 AND field = ?2", params![hash, field]).map_err(failed)?;
        changed += 1;
    }
    if changed > 0 {
        labels_changed(&transaction)?;
    }
    transaction.commit().map_err(failed)?;
    Ok(changed)
}

/// Tells the viewers that something about the labels changed.
pub fn labels_changed(db: &Connection) -> Result<(), String> {
    db.execute(
        "INSERT INTO meta VALUES (?1, '1') ON CONFLICT(key) DO UPDATE SET value = CAST(value AS INTEGER) + 1",
        [LABELS_VERSION],
    )
    .map(|_| ())
    .map_err(failed)
}

/// Copies the good answer `hash` has now, before another replaces it.
pub fn keep_answer(root: &Path, hash: &str, answer: &serde_json::Value) -> Result<(), String> {
    open(root)?
        .execute(
            "INSERT INTO old_answers (replaced_at, hash, answer) VALUES (?1, ?2, ?3)",
            params![crate::now_iso(), hash, answer.to_string()],
        )
        .map(|_| ())
        .map_err(failed)
}

/// Writes down an analysis run when it starts, and how it ended when this is dropped, whichever way the run
/// ends. A run that crashed keeps no end time.
pub struct RunNote {
    root: PathBuf,
    id: Option<i64>,
    started: String,
    items: Option<usize>,
}

impl RunNote {
    pub fn start(root: &Path, kind: &str, model: &str, prompt_version: u32, meta: serde_json::Value) -> Self {
        let started = crate::now_iso();
        let id = open(root)
            .and_then(|db| {
                db.execute(
                    "INSERT INTO runs (kind, started_at, model, prompt_version, meta) VALUES (?1, ?2, ?3, ?4, ?5)",
                    params![kind, started, model, prompt_version, meta.to_string()],
                )
                .map_err(failed)?;
                Ok(db.last_insert_rowid())
            })
            .map_err(|error| eprintln!("{error}"))
            .ok();
        Self { root: root.to_path_buf(), id, started, items: None }
    }

    /// Ends a run whose answers are not in the records database, saying how many there were.
    pub fn finish(mut self, items: usize) {
        self.items = Some(items);
    }
}

impl Drop for RunNote {
    fn drop(&mut self) {
        let Some(id) = self.id else { return };
        let items = self.items.unwrap_or_else(|| crate::records::count_since(&self.root, &self.started));
        let ended = open(&self.root).and_then(|db| {
            // A run that stood down before its first answer is not a version of anything.
            if items == 0 {
                return db.execute("DELETE FROM runs WHERE id = ?1", [id]).map_err(failed);
            }
            db.execute("UPDATE runs SET ended_at = ?1, items = ?2 WHERE id = ?3", params![crate::now_iso(), items as i64, id])
                .map_err(failed)
        });
        if let Err(error) = ended {
            eprintln!("{error}");
        }
    }
}

// -------------------------------------------------------------------------------------------
// The versions from before this file existed
// -------------------------------------------------------------------------------------------

/// The first save with a history: takes in what was there before it. Asked by a mark in the database, not by
/// whether the file exists, because only looking at the history creates the file.
pub fn begin(root: &Path, db: &mut Connection) -> Result<(), String> {
    if meta(db, "begun").is_some() {
        return Ok(());
    }
    import_backups(root, db)?;
    note_first_run(root, db)?;
    set_meta(db, "begun", &crate::now_iso())
}

/// Reads the `.image-categorizer.json.bak…` copies beside the library, oldest first, as the first versions.
/// Only for a history that has nothing in it yet. The copies themselves are left alone.
fn import_backups(root: &Path, db: &mut Connection) -> Result<usize, String> {
    let empty = db.query_row("SELECT NOT EXISTS (SELECT 1 FROM changes) AND NOT EXISTS (SELECT 1 FROM sealed)", [], |row| row.get(0));
    if !empty.map_err(failed)? {
        return Ok(0);
    }
    let mut copies: Vec<(SystemTime, PathBuf, String)> = fs::read_dir(root)
        .map_err(failed)?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let name = entry.file_name().to_string_lossy().into_owned();
            let kind = name.strip_prefix(SIDECAR)?.strip_prefix('.')?;
            let label = kind.strip_prefix("bak-").or_else(|| kind.strip_prefix("backup-"))?.replace('-', " ");
            Some((entry.metadata().ok()?.modified().ok()?, entry.path(), label))
        })
        .collect();
    copies.sort();
    let mut read = 0;
    for (modified, path, label) in copies {
        let parsed = fs::read_to_string(&path).map_err(failed).and_then(|text| serde_json::from_str::<serde_json::Value>(&text).map_err(failed));
        let images = match &parsed {
            Ok(value) => value["images"].as_object(),
            Err(error) => {
                eprintln!("{} was not imported: {error}", path.display());
                None
            }
        };
        let Some(images) = images else { continue };
        let text = |value: &serde_json::Value| value.as_str().map(str::to_string);
        let labels = images.iter().map(|(hash, image)| {
            (hash.as_str(), (text(&image["category"]), text(&image["classifiedBy"])), image["classifiedAt"].as_str())
        });
        let source = format!("backup: {label}");
        note_as_of(db, &source, labels, &iso(modified))?;
        read += 1;
    }
    Ok(read)
}

/// [`note`] for a copy of the label file made at `made`.
fn note_as_of<'a>(
    db: &mut Connection,
    source: &str,
    labels: impl IntoIterator<Item = (&'a str, Label, Option<&'a str>)>,
    made: &str,
) -> Result<(), String> {
    let from = db.query_row("SELECT COALESCE(MAX(id), 0) FROM changes", [], |row| row.get::<_, i64>(0)).map_err(failed)?;
    note(db, CATEGORY, source, labels)?;
    // A change with no time of its own, or one from after the copy was made, happened by the time it was made.
    db.execute("UPDATE changes SET at = ?1 WHERE id > ?2 AND at > ?1", params![made, from]).map_err(failed)?;
    db.execute("UPDATE labels SET at = ?1 WHERE field = ?2 AND at > ?1", params![made, CATEGORY]).map_err(failed)?;
    set_meta(db, &format!("looked:{CATEGORY}"), made)
}

// -------------------------------------------------------------------------------------------
// Sealing and backups
// -------------------------------------------------------------------------------------------

/// Writes `bytes` packed, reads the file back, and only then gives it its name.
fn write_packed(path: &Path, bytes: &[u8]) -> Result<u64, String> {
    let packed = zstd::encode_all(bytes, PACK_LEVEL).map_err(failed)?;
    let temporary = path.with_extension("tmp");
    fs::write(&temporary, &packed).map_err(failed)?;
    let back = fs::read(&temporary).map_err(failed).and_then(|packed| zstd::decode_all(packed.as_slice()).map_err(failed));
    if back.as_deref() != Ok(bytes) {
        let _ = fs::remove_file(&temporary);
        return Err(failed(format!("{} did not read back the same, so it was not kept", path.display())));
    }
    fs::rename(&temporary, path).map_err(failed)?;
    Ok(packed.len() as u64)
}

pub fn read_packed(path: &Path) -> Result<Vec<u8>, String> {
    zstd::decode_all(fs::File::open(path).map_err(failed)?).map_err(failed)
}

/// A name in `folder` that is not taken: files here are never written over.
fn free_name(folder: &Path, stem: &str, end: &str) -> PathBuf {
    let first = folder.join(format!("{stem}{end}"));
    if !first.exists() {
        return first;
    }
    (2..).map(|n| folder.join(format!("{stem}-{n}{end}"))).find(|path| !path.exists()).unwrap_or(first)
}

/// Moves every month before the one of `now` out of the database into its own sealed file.
fn seal(root: &Path, db: &mut Connection, now: &str) -> Result<usize, String> {
    let this_month = now.get(..7).unwrap_or(now).to_string();
    let kinds = [
        ("labels", "changes", "at", "json_object('at',at,'source',source,'id',hash,'field',field,'old',old,'oldBy',old_by,'new',new,'newBy',new_by)"),
        ("answers", "old_answers", "replaced_at", "json_object('replacedAt',replaced_at,'id',hash,'answer',json(answer))"),
    ];
    let mut written = 0;
    for (kind, table, time, line) in kinds {
        let months: Vec<String> = {
            let mut statement = db
                .prepare(&format!("SELECT DISTINCT substr({time}, 1, 7) FROM {table} WHERE {time} < ?1 ORDER BY 1"))
                .map_err(failed)?;
            let rows = statement.query_map([&this_month], |row| row.get(0)).map_err(failed)?;
            rows.collect::<Result<_, _>>().map_err(failed)?
        };
        for month in months {
            let folder = dir(root);
            fs::create_dir_all(&folder).map_err(failed)?;
            fs::write(folder.join("README.txt"), README).map_err(failed)?;
            // One transaction from reading the rows to deleting them, so a row written meanwhile is not lost.
            let transaction = write(db)?;
            let (lines, first, last) = {
                let mut statement = transaction
                    .prepare(&format!("SELECT {line}, {time} FROM {table} WHERE substr({time}, 1, 7) = ?1 ORDER BY id"))
                    .map_err(failed)?;
                let rows = statement.query_map([&month], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))).map_err(failed)?;
                let rows: Vec<(String, String)> = rows.collect::<Result<_, _>>().map_err(failed)?;
                let first = rows.iter().map(|row| row.1.clone()).min().unwrap_or_default();
                let last = rows.iter().map(|row| row.1.clone()).max().unwrap_or_default();
                (rows.into_iter().map(|row| row.0).collect::<Vec<_>>(), first, last)
            };
            let path = free_name(&folder, &format!("{kind}-{month}"), ".jsonl.zst");
            let bytes = write_packed(&path, (lines.join("\n") + "\n").as_bytes())?;
            let name = path.file_name().unwrap_or_default().to_string_lossy().into_owned();
            transaction
                .execute("INSERT INTO sealed VALUES (?1, ?2, ?3, ?4, ?5, ?6)", params![name, kind, first, last, lines.len() as i64, bytes as i64])
                .map_err(failed)?;
            transaction.execute(&format!("DELETE FROM {table} WHERE substr({time}, 1, 7) = ?1"), [&month]).map_err(failed)?;
            transaction.commit().map_err(failed)?;
            written += 1;
        }
    }
    if written > 0 {
        db.execute_batch("VACUUM").map_err(failed)?;
    }
    Ok(written)
}

/// Packs a copy of the label file into the backups folder, and a second one into `elsewhere`.
pub fn back_up_labels(root: &Path, elsewhere: Option<&Path>, why: &str) -> Result<PathBuf, String> {
    let bytes = fs::read(root.join(SIDECAR)).map_err(failed)?;
    // Never keep a copy of a file that is already broken.
    serde_json::from_slice::<serde::de::IgnoredAny>(&bytes).map_err(failed)?;
    back_up(root, elsewhere, &format!("labels-{}{why}", stamp_for_name()), ".json.zst", &bytes)
}

fn back_up_answers(root: &Path, elsewhere: Option<&Path>) -> Result<(), String> {
    let source = crate::records::db_path(root);
    if !source.exists() {
        return Ok(());
    }
    let copy = std::env::temp_dir().join(format!("image-categorizer-records-{}.db", std::process::id()));
    let _ = fs::remove_file(&copy);
    let result = Connection::open_with_flags(&source, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .and_then(|db| db.busy_timeout(Duration::from_secs(15)).and_then(|()| db.execute("VACUUM INTO ?1", [copy.to_string_lossy()])))
        .map_err(failed)
        .and_then(|_| fs::read(&copy).map_err(failed))
        .and_then(|bytes| back_up(root, elsewhere, &format!("answers-{}", stamp_for_name()), ".db.zst", &bytes));
    let _ = fs::remove_file(&copy);
    result.map(|_| ())
}

fn stamp_for_name() -> String {
    crate::now_iso().get(..10).unwrap_or_default().to_string()
}

fn back_up(root: &Path, elsewhere: Option<&Path>, stem: &str, end: &str, bytes: &[u8]) -> Result<PathBuf, String> {
    let folder = dir(root).join("backups");
    fs::create_dir_all(&folder).map_err(failed)?;
    let path = free_name(&folder, stem, end);
    write_packed(&path, bytes)?;
    if let Some(elsewhere) = elsewhere {
        let second = fs::create_dir_all(elsewhere)
            .and_then(|()| fs::copy(&path, elsewhere.join(path.file_name().unwrap_or_default())));
        if let Err(error) = second {
            eprintln!("The second copy of {} could not be written: {error}", path.display());
        }
    }
    Ok(path)
}

/// The jobs that come round: sealing finished months, weekly and monthly backups. Cheap when nothing is due.
pub fn upkeep(root: &Path, elsewhere: Option<&Path>) -> Result<(), String> {
    let mut db = open(root)?;
    let now = crate::now_iso();
    let due = |key: &str, every: Duration, db: &Connection| {
        meta(db, key).is_none_or(|last| last < iso(SystemTime::now() - every))
    };
    if meta(&db, "sealed").is_none_or(|last| last.get(..7) != now.get(..7)) {
        seal(root, &mut db, &now)?;
        set_meta(&db, "sealed", &now)?;
    }
    if due("backed-up-labels", WEEK, &db) {
        back_up_labels(root, elsewhere, "")?;
        set_meta(&db, "backed-up-labels", &now)?;
    }
    if due("backed-up-answers", MONTH, &db) {
        back_up_answers(root, elsewhere)?;
        set_meta(&db, "backed-up-answers", &now)?;
    }
    Ok(())
}

// -------------------------------------------------------------------------------------------
// Looking back
// -------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Serialize, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Change {
    pub at: String,
    pub source: String,
    pub hash: String,
    pub field: String,
    pub old: Option<String>,
    pub old_by: Option<String>,
    pub new: Option<String>,
    pub new_by: Option<String>,
}

/// Every change of `field` after `since`, oldest first: the sealed months it reaches into, then the database.
fn changes_after(root: &Path, db: &Connection, field: Option<&str>, since: &str, only: Option<&str>) -> Result<Vec<Change>, String> {
    let mut found = Vec::new();
    let files: Vec<String> = {
        let mut statement = db
            .prepare("SELECT file FROM sealed WHERE kind = 'labels' AND last_at > ?1 ORDER BY first_at, file")
            .map_err(failed)?;
        let rows = statement.query_map([since], |row| row.get(0)).map_err(failed)?;
        rows.collect::<Result<_, _>>().map_err(failed)?
    };
    let wanted = |change: &Change| {
        change.at.as_str() > since && field.is_none_or(|field| change.field == field) && only.is_none_or(|hash| change.hash == hash)
    };
    for file in files {
        let bytes = read_packed(&dir(root).join(&file)).map_err(|error| format!("{file} is needed for this and cannot be read. {error}"))?;
        for line in String::from_utf8_lossy(&bytes).lines().filter(|line| only.is_none_or(|hash| line.contains(hash))) {
            let value: serde_json::Value = serde_json::from_str(line).map_err(failed)?;
            let text = |key: &str| value[key].as_str().map(str::to_string);
            let change = Change {
                at: text("at").unwrap_or_default(),
                source: text("source").unwrap_or_default(),
                hash: text("id").unwrap_or_default(),
                field: text("field").unwrap_or_default(),
                old: text("old"),
                old_by: text("oldBy"),
                new: text("new"),
                new_by: text("newBy"),
            };
            if wanted(&change) {
                found.push(change);
            }
        }
    }
    let mut statement = db
        .prepare("SELECT at, source, hash, field, old, old_by, new, new_by FROM changes WHERE at > ?1 AND (?2 IS NULL OR hash = ?2) ORDER BY id")
        .map_err(failed)?;
    let rows = statement
        .query_map(params![since, only], |row| {
            Ok(Change {
                at: row.get(0)?,
                source: row.get(1)?,
                hash: row.get(2)?,
                field: row.get(3)?,
                old: row.get(4)?,
                old_by: row.get(5)?,
                new: row.get(6)?,
                new_by: row.get(7)?,
            })
        })
        .map_err(failed)?;
    for row in rows {
        let change = row.map_err(failed)?;
        if wanted(&change) {
            found.push(change);
        }
    }
    Ok(found)
}

/// One image's changes, oldest first.
pub fn of_image(root: &Path, hash: &str) -> Result<Vec<Change>, String> {
    let mut changes = changes_after(root, &open(root)?, None, "", Some(hash))?;
    changes.sort_by(|a, b| a.at.cmp(&b.at));
    Ok(changes)
}

/// What `field` was at `at`, for the images whose label has changed since. `None` = the image was not in the
/// library yet.
pub fn as_of(root: &Path, field: &str, at: &str) -> Result<HashMap<String, Option<Label>>, String> {
    let mut then: HashMap<String, Option<Label>> = HashMap::new();
    for change in changes_after(root, &open(root)?, Some(field), at, None)? {
        // The first change after `at` is the one that says what it was at `at`.
        then.entry(change.hash).or_insert_with(|| {
            (change.old.is_some() || change.old_by.is_some()).then_some((change.old, change.old_by))
        });
    }
    Ok(then)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Version {
    /// Going back to this version means the labels as they were at this moment: before that day's changes.
    pub at: String,
    pub day: String,
    /// How many images were sorted differently that day.
    pub changes: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Run {
    pub kind: String,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub model: String,
    pub prompt_version: i64,
    pub items: i64,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Overview {
    /// Newest first.
    pub versions: Vec<Version>,
    pub runs: Vec<Run>,
    /// Levels in force, and how many images have each.
    pub levels: BTreeMap<String, i64>,
    /// Lower levels waiting for the user.
    pub held: i64,
    /// Images showing a label from an earlier version.
    pub restored: i64,
    pub changes: i64,
    pub old_answers: i64,
    pub history_bytes: u64,
    pub backup_bytes: u64,
    pub backups: usize,
    pub last_backup: Option<String>,
}

fn size_of(folder: &Path) -> (u64, usize) {
    let sizes: Vec<u64> = fs::read_dir(folder)
        .map(|entries| entries.filter_map(Result::ok).filter_map(|entry| entry.metadata().ok()).filter(|meta| meta.is_file()).map(|meta| meta.len()).collect())
        .unwrap_or_default();
    (sizes.iter().sum(), sizes.len())
}

pub fn overview(root: &Path) -> Result<Overview, String> {
    let db = open(root)?;
    let all = changes_after(root, &db, Some(CATEGORY), "", None)?;
    // A version is the state just before a day that re-sorted images: what one would want back.
    let mut days: BTreeMap<String, Version> = BTreeMap::new();
    for change in all.iter().filter(|change| change.old.is_some()) {
        let day = change.at.get(..10).unwrap_or_default().to_string();
        days.entry(day.clone()).or_insert_with(|| Version { at: format!("{day}T00:00:00.000Z"), day, changes: 0 }).changes += 1;
    }
    let mut versions: Vec<Version> = days.into_values().filter(|version| version.changes >= VERSION_MIN_CHANGES).collect();
    versions.reverse();
    let count = |sql: &str| db.query_row(sql, [], |row| row.get::<_, i64>(0)).map_err(failed);
    let mut statement = db
        .prepare("SELECT kind, started_at, ended_at, model, prompt_version, items FROM runs ORDER BY started_at DESC")
        .map_err(failed)?;
    let runs = statement
        .query_map([], |row| {
            Ok(Run {
                kind: row.get(0)?,
                started_at: row.get(1)?,
                ended_at: row.get(2)?,
                model: row.get(3)?,
                prompt_version: row.get(4)?,
                items: row.get(5)?,
            })
        })
        .map_err(failed)?
        .collect::<Result<_, _>>()
        .map_err(failed)?;
    let mut statement =
        db.prepare("SELECT COALESCE(value, 'none'), COUNT(*) FROM labels WHERE field = ?1 GROUP BY 1").map_err(failed)?;
    let levels = statement
        .query_map([LEVEL], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(failed)?
        .collect::<Result<_, _>>()
        .map_err(failed)?;
    let (sealed, _) = size_of(&dir(root));
    let (backup_bytes, backups) = size_of(&dir(root).join("backups"));
    Ok(Overview {
        versions,
        runs,
        levels,
        held: count("SELECT COUNT(*) FROM held")?,
        restored: count("SELECT COUNT(*) FROM labels WHERE field = 'category' AND decided_by = 'restored'")?,
        changes: count("SELECT (SELECT COUNT(*) FROM changes) + (SELECT COALESCE(SUM(items), 0) FROM sealed WHERE kind = 'labels')")?,
        old_answers: count("SELECT (SELECT COUNT(*) FROM old_answers) + (SELECT COALESCE(SUM(items), 0) FROM sealed WHERE kind = 'answers')")?,
        history_bytes: sealed + fs::metadata(db_path(root)).map(|meta| meta.len()).unwrap_or(0),
        backup_bytes,
        backups,
        last_backup: meta(&db, "backed-up-labels"),
    })
}

/// Notes the answers that were already there when the history began, as one run.
fn note_first_run(root: &Path, db: &Connection) -> Result<(), String> {
    for (model, version, items, first, last) in crate::records::runs_so_far(root) {
        let meta = serde_json::json!({
            "note": "Answers from before runs were written down: several runs together.",
            "instructions": (version == crate::records::PROMPT_VERSION as i64).then(crate::records::prompt),
        });
        db.execute(
            "INSERT INTO runs (kind, started_at, ended_at, model, prompt_version, items, meta) VALUES ('describe', ?1, ?2, ?3, ?4, ?5, ?6)",
            params![first, last, model, version, items, meta.to_string()],
        )
        .map_err(failed)?;
    }
    Ok(())
}

/// Lets the lower levels the rules came to take effect, for `hashes` or for all of them.
pub fn accept_held(root: &Path, hashes: Option<&HashSet<String>>) -> Result<usize, String> {
    let mut db = open(root)?;
    let transaction = write(&mut db)?;
    let waiting: Vec<(String, String, Option<String>, Option<String>)> = {
        let mut statement = transaction.prepare("SELECT hash, field, value, decided_by FROM held").map_err(failed)?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))).map_err(failed)?;
        rows.collect::<Result<_, _>>().map_err(failed)?
    };
    let at = crate::now_iso();
    let mut accepted = 0;
    for (hash, field, value, by) in waiting.iter().filter(|row| hashes.is_none_or(|hashes| hashes.contains(&row.0))) {
        transaction
            .execute(
                "INSERT INTO changes (at, source, hash, field, old, old_by, new, new_by)
                 SELECT ?1, 'approved', hash, field, value, decided_by, ?4, ?5 FROM labels WHERE hash = ?2 AND field = ?3",
                params![at, hash, field, value, by],
            )
            .map_err(failed)?;
        transaction
            .execute("UPDATE labels SET value = ?1, decided_by = ?2, at = ?3 WHERE hash = ?4 AND field = ?5", params![value, by, at, hash, field])
            .map_err(failed)?;
        transaction.execute("DELETE FROM held WHERE hash = ?1 AND field = ?2", params![hash, field]).map_err(failed)?;
        accepted += 1;
    }
    if accepted > 0 {
        labels_changed(&transaction)?;
    }
    transaction.commit().map_err(failed)?;
    Ok(accepted)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Another program is in the middle of writing while the label is changed here.
    fn while_another_writes(name: &str, change: impl FnOnce(&Path) -> Result<usize, String>) -> Result<usize, String> {
        let root = std::env::temp_dir().join(format!("icat-history-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let other = open(&root).unwrap();
        other.execute_batch("INSERT INTO labels VALUES ('a', 'level', 'safe', 'rating', ''); INSERT INTO held VALUES ('a', 'level', 'safe', 'rating', ''); BEGIN IMMEDIATE; INSERT INTO meta VALUES ('x', '1')").unwrap();
        let ends = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            other.execute_batch("COMMIT").unwrap();
        });
        let changed = change(&root);
        ends.join().unwrap();
        let _ = fs::remove_dir_all(&root);
        changed
    }

    #[test]
    fn a_label_waits_its_turn_while_another_program_writes() {
        let hash = || ["a".to_string()];
        assert_eq!(while_another_writes("person", |root| set_by_person(&mut open(root)?, LEVEL, "explicit", &hash())), Ok(1));
        let label = || (Some("explicit".to_string()), Some("rating".to_string()));
        assert_eq!(while_another_writes("note", |root| note(&mut open(root)?, LEVEL, "test", [("a", label(), None)])), Ok(1));
        assert_eq!(while_another_writes("held", |root| accept_held(root, None)), Ok(1));
    }

    #[test]
    fn a_label_set_by_hand_while_the_rules_are_noted_is_not_written_over() {
        let root = std::env::temp_dir().join(format!("icat-history-between-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let mut db = open(&root).unwrap();
        // The labels are handed over one by one, so this runs after `note` has read what is there.
        let from_a_viewer = std::iter::once_with(|| {
            let viewer = open(&root).unwrap();
            viewer.busy_timeout(Duration::ZERO).unwrap();
            assert!(viewer.execute_batch("BEGIN IMMEDIATE").is_err(), "it waits until the labels are written");
            ("a", (Some("safe".to_string()), Some("rating".to_string())), None)
        });
        assert_eq!(note(&mut db, LEVEL, "test", from_a_viewer), Ok(1));
        drop(db);
        let _ = fs::remove_dir_all(&root);
    }
}
