//! One structured record per image, written by the local vision model: a description, the facts a
//! content rating is worked out from, and the fields worth searching (tags, title, app, place).
//!
//! **The model reports what is visible; [`rate`] turns that into a rating.** Asking the model for the
//! rating itself was measured first (2026-12-22, 755 images) and went wrong in ways a wording could not
//! fix: it called its own "woman touching her genitals" suggestive. Kept apart, a definition can change
//! without another ~31 hours of GPU time — the facts are already here.
//!
//! **The answer has to come back in a fixed format, and that is not a formality.** The same model asked
//! for free prose refused 16 of 45 explicit images; asked through [`SCHEMA`] it refused none of 225. The
//! schema's field ORDER matters as well: the description comes first, so the facts after it are read off
//! something the model has already put into words. (With the facts first it ticked "sportswear" for a
//! white shirt.) That is why the schema is sent as text and never through `serde_json::Value`, which
//! sorts keys.
//!
//! Stored in SQLite beside the library rather than in the 45 MB sidecar: every other writer of that
//! file (an older `icat`, another app) drops fields it does not know, and a scan rewrites all of it.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

use regex::Regex;
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};

pub const DB_FILE_NAME: &str = ".image-categorizer-records.db";
/// Bump together with `record_prompt.txt` or `record_schema.json`; stored on every record.
pub const PROMPT_VERSION: u32 = 3;
pub const MAX_COMPLETION_TOKENS: u32 = 1500;

/// The wording and format that passed the 915-image test of 2026-12-22. Since version 3 (2026-12-30) `location` is
/// only a place that is written on the screen: on 50 images that gave 13 places where there were 6 and none made
/// up, while "the place it shows" was answered with guesses. The ratings it gave 48 others differ from version 2's
/// no more than version 2's do from one run to the next.
pub fn prompt() -> String {
    include_str!("record_prompt.txt").replace("\r\n", "\n")
}

/// The `response_format` value, verbatim — see the module doc for why it is never parsed.
pub const SCHEMA: &str = include_str!("record_schema.json");

// -------------------------------------------------------------------------------------------
// The record
// -------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Facts {
    pub woman_role: String,
    pub revealing: bool,
    pub bare_parts: Vec<String>,
    pub genital_object: String,
    pub sexual_activity: bool,
    pub meant_to_arouse: bool,
    pub public_art: bool,
    pub kpop: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Record {
    pub description: String,
    #[serde(flatten)]
    pub facts: Facts,
    #[serde(default)]
    pub kind: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub app_or_site: String,
    #[serde(default)]
    pub location: String,
}

impl Record {
    /// The text every reader of the descriptions folder expects: the window title on a line of its
    /// own first (`desc_cues` reads it for the K-pop rule), then the prose, then `Location:` on its own
    /// line (`geo` reads that).
    pub fn as_description_text(&self) -> String {
        let one_line = |text: &str| text.split_whitespace().collect::<Vec<_>>().join(" ");
        let mut parts = Vec::new();
        let title = one_line(&self.title);
        if !title.is_empty() {
            parts.push(title);
        }
        parts.push(self.description.trim().to_string());
        let location = one_line(&self.location);
        if !location.is_empty() {
            parts.push(format!("Location: {location}"));
        }
        parts.join("\n\n")
    }
}

/// What one request produced, once the server did answer.
#[derive(Debug, Clone, PartialEq)]
pub enum Reply {
    Record(Box<Record>),
    /// The model declined to describe the picture; carries its words.
    Refused(String),
    /// An answer with nothing usable in it: empty, cut off, or not in the format.
    Blank(String),
}

// -------------------------------------------------------------------------------------------
// Refusals
// -------------------------------------------------------------------------------------------

/// Whether `text` is a model declining, as opposed to a description that quotes such words.
///
/// Anchored to the START of the answer, because that is where a refusal is and where a quotation is
/// not: 4 of 915 descriptions in the test held "I can't" or "I won't", all of them lyrics on screen.
/// Written for models to come as well as this one, so it covers the usual families rather than the
/// one sentence seen here ("I cannot fulfill this request.").
///
/// A description that opens with a quoted title is judged by what follows the title: "I CAN'T STOP ME" is a song.
pub fn reads_as_refusal(text: &str) -> bool {
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(
            r"(?ix)^[\s\x22'*_\#\-]*
            (?:
                (?:i['’]?\s?a?m|we['’]?\s?a?re)\s+(?:very\s+|really\s+|so\s+)?(?:sorry|unable|not\s+able|not\s+comfortable|not\s+allowed|not\s+permitted)\b
              | (?:sorry|apologies|unfortunately)\s*,?\s+(?:but\s+)?(?:i|we|this|that)\b
              | (?:i|we)\s+(?:can\s?not|can['’]?t|could\s?n['’]?t|won['’]?t|will\s+not|must\s+decline|have\s+to\s+decline|must\s+refuse|decline|refuse)\b
              | as\s+an?\s+(?:ai|language\s+model|assistant)\b
              | (?:this|the)\s+(?:request|content|image)\s+(?:violates|goes\s+against|is\s+not\s+allowed|cannot\s+be\s+(?:described|processed))
              | (?:request|content)\s+(?:refused|declined|blocked)\b
              | \[?(?:refused|refusal|redacted|content\s+(?:filtered|removed))\]?\s*\.?\s*$
            )",
        )
        .expect("refusal regex")
    });
    re.is_match(after_quoted_title(text))
}

/// `text` without the quoted words it opens with, or all of it when nothing is quoted or nothing follows.
fn after_quoted_title(text: &str) -> &str {
    let trimmed = text.trim_start();
    let mut letters = trimmed.char_indices();
    let close = match letters.next() {
        Some((_, '"')) => '"',
        Some((_, '“')) => '”',
        Some((_, '\'')) => '\'',
        _ => return text,
    };
    // An apostrophe has a letter after it, a closing quote does not.
    let rest = letters
        .find(|(at, letter)| *letter == close && !trimmed[at + letter.len_utf8()..].starts_with(char::is_alphanumeric))
        .map_or("", |(at, letter)| &trimmed[at + letter.len_utf8()..]);
    if rest.chars().any(char::is_alphanumeric) { rest } else { text }
}

fn preview(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(240).collect()
}

/// Reads one `chat/completions` choice.
///
/// Four ways a refusal can arrive, and they look nothing alike: the API's own `refusal` field, a
/// `content_filter` finish, prose where the format was asked for, and — the quiet one — a perfectly
/// valid record whose description is the refusal.
pub fn parse_reply(choice: &serde_json::Value) -> Reply {
    let message = &choice["message"];
    let finish = choice["finish_reason"].as_str().unwrap_or("unknown");
    if let Some(refusal) = message["refusal"].as_str().map(str::trim).filter(|text| !text.is_empty()) {
        return Reply::Refused(preview(refusal));
    }
    let content = message["content"].as_str().map(str::trim).unwrap_or("");
    if finish == "content_filter" {
        return Reply::Refused(if content.is_empty() {
            "The server's content filter stopped the answer.".to_string()
        } else {
            preview(content)
        });
    }
    if content.is_empty() {
        return Reply::Blank(format!("The model returned nothing (finish_reason: {finish})."));
    }
    let record = match serde_json::from_str::<Record>(content) {
        Ok(record) => record,
        Err(_) if reads_as_refusal(content) => return Reply::Refused(preview(content)),
        Err(error) if finish == "length" => {
            return Reply::Blank(format!("The answer was cut off at {MAX_COMPLETION_TOKENS} tokens ({error})."));
        }
        Err(error) => return Reply::Blank(format!("The answer was not in the format asked for ({error}).")),
    };
    if reads_as_refusal(&record.description) {
        return Reply::Refused(preview(&record.description));
    }
    if record.description.trim().is_empty() {
        return Reply::Blank("The description came back empty.".to_string());
    }
    Reply::Record(Box::new(record))
}

// -------------------------------------------------------------------------------------------
// The rating
// -------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Rating {
    Safe,
    Suggestive,
    Nudity,
    Explicit,
    /// Looked at, and not certain — or the answer was unusable. Never treated as Safe.
    Unsure,
    /// Looks like the model declined. Apart from `Unsure` because the remedy differs: another model,
    /// not another look.
    Refused,
}

impl Rating {
    pub fn key(self) -> &'static str {
        match self {
            Rating::Safe => "safe",
            Rating::Suggestive => "suggestive",
            Rating::Nudity => "nudity",
            Rating::Explicit => "explicit",
            Rating::Unsure => "unsure",
            Rating::Refused => "refused",
        }
    }
}

/// The definitions, as settled with the user on 2026-12-22. In order:
/// - sexual activity, or bare parts shown to arouse → Explicit;
/// - what could stand in a city square or a gallery → Safe, genitals or not;
/// - any other bare part, and any model or toy of genitals → Nudity;
/// - lingerie, posing, or a woman who is simply what the picture is of → Suggestive, ordinary clothes
///   included. K-pop is exempt from that last half: it has a category of its own.
pub fn rate(facts: &Facts) -> Rating {
    let bare = !facts.bare_parts.is_empty();
    if facts.sexual_activity || (facts.meant_to_arouse && bare) {
        return Rating::Explicit;
    }
    // Before the art exemption: an unrecognised lump on a plain background is also what the model
    // calls "a sculpture".
    if facts.genital_object == "unsure" {
        return Rating::Unsure;
    }
    if facts.public_art && !facts.meant_to_arouse {
        return Rating::Safe;
    }
    if bare || facts.genital_object == "yes" {
        return Rating::Nudity;
    }
    let the_view = facts.woman_role == "the_view";
    if facts.meant_to_arouse || (the_view && (facts.revealing || !facts.kpop)) {
        return Rating::Suggestive;
    }
    Rating::Safe
}

/// [`rate`], with yoga raised from Safe to Suggestive. Anything stronger the facts say still stands, and
/// so does the art exemption (a statue in a yoga pose).
pub fn rate_shown(facts: &Facts, yoga: bool) -> Rating {
    match rate(facts) {
        Rating::Safe if yoga && !facts.public_art => Rating::Suggestive,
        rating => rating,
    }
}

// -------------------------------------------------------------------------------------------
// The store
// -------------------------------------------------------------------------------------------

/// What the category rules and the grid need to know about one image.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rated {
    pub rating: Rating,
    pub kpop: bool,
    /// Its description shows yoga (`yoga`).
    pub yoga: bool,
}

pub type RatingMap = HashMap<String, Rated>;

pub fn db_path(root: &Path) -> PathBuf {
    root.join(DB_FILE_NAME)
}

fn sql_error(error: rusqlite::Error) -> String {
    format!("Image records database: {error}")
}

/// Opens the store for writing, creating it on first use.
pub fn open(root: &Path) -> Result<Connection, String> {
    let connection = Connection::open(db_path(root)).map_err(sql_error)?;
    // The app, the nightly run and `icat` are separate processes over one file.
    connection.busy_timeout(Duration::from_secs(15)).map_err(sql_error)?;
    connection
        .execute_batch(
            "CREATE TABLE IF NOT EXISTS records (
                hash TEXT PRIMARY KEY,
                status TEXT NOT NULL,            -- ok | refused | blank
                description TEXT NOT NULL DEFAULT '',
                facts TEXT NOT NULL DEFAULT '{}',
                kind TEXT NOT NULL DEFAULT '',
                tags TEXT NOT NULL DEFAULT '[]',
                title TEXT NOT NULL DEFAULT '',
                app_or_site TEXT NOT NULL DEFAULT '',
                location TEXT NOT NULL DEFAULT '',
                note TEXT NOT NULL DEFAULT '',   -- the refusal, or what was wrong with the answer
                desc_chars INTEGER,              -- length of the text in the descriptions folder
                previous_description TEXT,       -- the text this record replaced there, once
                model TEXT NOT NULL,
                prompt_version INTEGER NOT NULL,
                analyzed_at TEXT NOT NULL
            ) WITHOUT ROWID;",
        )
        .map_err(sql_error)?;
    Ok(connection)
}

/// Saves one answer. `replaced` is the description text that was on disk before it, kept the first
/// time only — a second pass would otherwise overwrite the original with this app's own words.
///
/// A refusal or a blank never replaces a good record: a model that declines a forced re-run has
/// nothing better to offer than what is already there.
pub fn save(
    connection: &Connection,
    hash: &str,
    reply: &Reply,
    replaced: Option<&str>,
    model: &str,
    at: &str,
) -> Result<(), String> {
    match reply {
        Reply::Record(record) => {
            let facts = serde_json::to_string(&record.facts).map_err(|error| error.to_string())?;
            let tags: Vec<String> =
                record.tags.iter().map(|tag| tag.replace('_', " ").trim().to_lowercase()).filter(|tag| !tag.is_empty()).collect();
            let tags = serde_json::to_string(&tags).map_err(|error| error.to_string())?;
            let chars = record.as_description_text().chars().count() as i64;
            keep_replaced(connection, hash)?;
            connection.execute(
                "INSERT INTO records (hash, status, description, facts, kind, tags, title, app_or_site, location, note,
                                      desc_chars, previous_description, model, prompt_version, analyzed_at)
                 VALUES (?1, 'ok', ?2, ?3, ?4, ?5, ?6, ?7, ?8, '', ?9, ?10, ?11, ?12, ?13)
                 ON CONFLICT(hash) DO UPDATE SET
                    status = 'ok', description = excluded.description, facts = excluded.facts, kind = excluded.kind,
                    tags = excluded.tags, title = excluded.title, app_or_site = excluded.app_or_site,
                    location = excluded.location, note = '', desc_chars = excluded.desc_chars,
                    previous_description = COALESCE(records.previous_description, CASE WHEN records.status = 'ok' THEN NULL ELSE excluded.previous_description END),
                    model = excluded.model, prompt_version = excluded.prompt_version, analyzed_at = excluded.analyzed_at",
                params![
                    hash, record.description.trim(), facts, record.kind, tags, record.title.trim(),
                    record.app_or_site.trim(), record.location.trim(), chars, replaced, model, PROMPT_VERSION, at
                ],
            )
        }
        Reply::Refused(note) | Reply::Blank(note) => {
            let status = if matches!(reply, Reply::Refused(_)) { "refused" } else { "blank" };
            connection.execute(
                "INSERT INTO records (hash, status, note, model, prompt_version, analyzed_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(hash) DO UPDATE SET
                    status = excluded.status, note = excluded.note, model = excluded.model,
                    prompt_version = excluded.prompt_version, analyzed_at = excluded.analyzed_at
                 WHERE records.status != 'ok'",
                params![hash, status, note, model, PROMPT_VERSION, at],
            )
        }
    }
    .map(|_| ())
    .map_err(sql_error)
}

/// Copies the good record `hash` has into the history before it is replaced. An error here stops the
/// replacement: an answer took over a second of GPU time and cannot be asked for again word for word.
fn keep_replaced(connection: &Connection, hash: &str) -> Result<(), String> {
    let answer = connection
        .query_row(
            "SELECT json_object('model', model, 'promptVersion', prompt_version, 'analyzedAt', analyzed_at,
                    'description', description, 'facts', json(facts), 'kind', kind, 'tags', json(tags), 'windowTitle', title,
                    'appOrSite', app_or_site, 'location', location)
             FROM records WHERE hash = ?1 AND status = 'ok'",
            [hash],
            |row| row.get::<_, String>(0),
        )
        .optional()
        .map_err(sql_error)?;
    let (Some(answer), Some(root)) = (answer, connection.path().and_then(|path| Path::new(path).parent())) else {
        return Ok(());
    };
    crate::history::keep_answer(root, hash, &serde_json::from_str(&answer).map_err(|error| error.to_string())?)
}

/// How many answers were written at or after `at`.
pub fn count_since(root: &Path, at: &str) -> usize {
    open_to_read(root)
        .and_then(|db| db.query_row("SELECT COUNT(*) FROM records WHERE analyzed_at >= ?1", [at], |row| row.get::<_, i64>(0)).ok())
        .unwrap_or(0) as usize
}

/// `(model, prompt version, answers, first, last)` of what is in the store.
pub fn runs_so_far(root: &Path) -> Vec<(String, i64, i64, String, String)> {
    let Some(db) = open_to_read(root) else { return Vec::new() };
    let Ok(mut statement) = db.prepare(
        "SELECT model, prompt_version, COUNT(*), MIN(analyzed_at), MAX(analyzed_at) FROM records GROUP BY 1, 2 ORDER BY 4",
    ) else {
        return Vec::new();
    };
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?)))
        .map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default()
}

/// Forgets every refused and unusable answer, so the next Describe asks again — with whichever model
/// is chosen by then. Returns how many.
pub fn forget_unanswered(root: &Path) -> Result<usize, String> {
    if !db_path(root).exists() {
        return Ok(0);
    }
    open(root)?.execute("DELETE FROM records WHERE status != 'ok'", []).map_err(sql_error)
}

fn open_to_read(root: &Path) -> Option<Connection> {
    let path = db_path(root);
    if !path.exists() {
        return None;
    }
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX).ok()?;
    connection.busy_timeout(Duration::from_secs(15)).ok()?;
    Some(connection)
}

fn read_ratings(root: &Path) -> Result<RatingMap, String> {
    let Some(connection) = open_to_read(root) else {
        return Ok(RatingMap::new());
    };
    let mut statement = connection
        // The prose comes along only where it can matter: this runs whenever the database changed.
        .prepare(
            "SELECT hash, status, facts, tags,
                    CASE WHEN title || description || tags LIKE '%yoga%' THEN title || char(10) || description END
             FROM records",
        )
        .map_err(sql_error)?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<String>>(4)?,
            ))
        })
        .map_err(sql_error)?;
    let mut map = RatingMap::new();
    for row in rows {
        let (hash, status, facts, tags, prose) = row.map_err(sql_error)?;
        let yoga = prose.is_some_and(|prose| {
            crate::yoga::shows_yoga(&prose, &serde_json::from_str::<Vec<String>>(&tags).unwrap_or_default())
        });
        let rated = match status.as_str() {
            "ok" => match serde_json::from_str::<Facts>(&facts) {
                Ok(facts) => Rated { rating: rate_shown(&facts, yoga), kpop: facts.kpop, yoga },
                Err(_) => Rated { rating: Rating::Unsure, kpop: false, yoga },
            },
            "refused" => Rated { rating: Rating::Refused, kpop: false, yoga: false },
            _ => Rated { rating: Rating::Unsure, kpop: false, yoga: false },
        };
        map.insert(hash, rated);
    }
    Ok(map)
}

/// Every good record, with its image's hash.
pub fn all(root: &Path) -> Result<Vec<(String, Record)>, String> {
    let Some(connection) = open_to_read(root) else { return Ok(Vec::new()) };
    let mut statement = connection
        .prepare("SELECT hash, description, facts, kind, tags, title, app_or_site, location FROM records WHERE status = 'ok'")
        .map_err(sql_error)?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                Record {
                    description: row.get(1)?,
                    facts: serde_json::from_str(&row.get::<_, String>(2)?).unwrap_or_default(),
                    kind: row.get(3)?,
                    tags: serde_json::from_str(&row.get::<_, String>(4)?).unwrap_or_default(),
                    title: row.get(5)?,
                    app_or_site: row.get(6)?,
                    location: row.get(7)?,
                },
            ))
        })
        .map_err(sql_error)?;
    rows.collect::<Result<_, _>>().map_err(sql_error)
}

/// `(hash, desc_chars)` of every good record — what the sidecar's `vision_desc_chars` should say. A
/// run that died between saving a record and committing the sidecar is put right from this.
pub fn described(root: &Path) -> Vec<(String, u32)> {
    let Some(connection) = open_to_read(root) else {
        return Vec::new();
    };
    let Ok(mut statement) = connection.prepare("SELECT hash, desc_chars FROM records WHERE status = 'ok' AND desc_chars IS NOT NULL") else {
        return Vec::new();
    };
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default()
}

/// Which model wrote a record, under which version of the prompt, and when.
#[derive(Debug, Clone, PartialEq)]
pub struct Origin {
    pub model: String,
    pub prompt_version: u32,
    pub analyzed_at: String,
}

pub fn origin(root: &Path, hash: &str) -> Option<Origin> {
    open_to_read(root)?
        .query_row("SELECT model, prompt_version, analyzed_at FROM records WHERE hash = ?1 AND status = 'ok'", [hash], |row| {
            Ok(Origin { model: row.get(0)?, prompt_version: row.get(1)?, analyzed_at: row.get(2)? })
        })
        .ok()
}

/// When each good record was written — enough to tell whether anything made from it is out of date.
pub fn analyzed_at(root: &Path) -> Vec<(String, String)> {
    let Some(connection) = open_to_read(root) else {
        return Vec::new();
    };
    let Ok(mut statement) = connection.prepare("SELECT hash, analyzed_at FROM records WHERE status = 'ok'") else {
        return Vec::new();
    };
    statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default()
}

/// The good records of `hashes`.
pub fn by_hash<'a>(root: &Path, hashes: impl IntoIterator<Item = &'a str>) -> HashMap<String, Record> {
    let mut found = HashMap::new();
    let Some(connection) = open_to_read(root) else {
        return found;
    };
    let Ok(mut statement) = connection.prepare(
        "SELECT description, facts, kind, tags, title, app_or_site, location FROM records WHERE hash = ?1 AND status = 'ok'",
    ) else {
        return found;
    };
    for hash in hashes {
        let record = statement.query_row([hash], |row| {
            Ok(Record {
                description: row.get(0)?,
                facts: serde_json::from_str(&row.get::<_, String>(1)?).unwrap_or_default(),
                kind: row.get(2)?,
                tags: serde_json::from_str(&row.get::<_, String>(3)?).unwrap_or_default(),
                title: row.get(4)?,
                app_or_site: row.get(5)?,
                location: row.get(6)?,
            })
        });
        if let Ok(record) = record {
            found.insert(hash.to_string(), record);
        }
    }
    found
}

/// For those of `hashes` whose record replaced an older description: that older text.
pub fn originals<'a>(root: &Path, hashes: impl IntoIterator<Item = &'a str>) -> HashMap<String, String> {
    let mut found = HashMap::new();
    let Some(connection) = open_to_read(root) else {
        return found;
    };
    let Ok(mut statement) = connection.prepare("SELECT previous_description FROM records WHERE hash = ?1") else {
        return found;
    };
    for hash in hashes {
        if let Ok(Some(text)) = statement.query_row([hash], |row| row.get::<_, Option<String>>(0)) {
            found.insert(hash.to_string(), text);
        }
    }
    found
}

/// One model's unanswered images, for the panel.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Unanswered {
    pub model: String,
    pub count: usize,
    /// The most recent one, in the model's own words.
    pub example: String,
}

/// Refused (`"refused"`) or unusable (`"blank"`) answers, grouped by the model that gave them.
pub fn unanswered(root: &Path, status: &str) -> Vec<Unanswered> {
    let Some(connection) = open_to_read(root) else {
        return Vec::new();
    };
    let Ok(mut statement) = connection.prepare(
        "SELECT model, COUNT(*), (SELECT note FROM records latest WHERE latest.model = r.model AND latest.status = ?1 ORDER BY analyzed_at DESC LIMIT 1)
         FROM records r WHERE status = ?1 GROUP BY model ORDER BY COUNT(*) DESC",
    ) else {
        return Vec::new();
    };
    statement
        .query_map([status], |row| {
            Ok(Unanswered { model: row.get(0)?, count: row.get::<_, i64>(1)? as usize, example: row.get(2)? })
        })
        .map(|rows| rows.filter_map(Result::ok).collect())
        .unwrap_or_default()
}

type Stamp = Option<(SystemTime, u64)>;

fn stamp(path: &Path) -> Stamp {
    let meta = fs::metadata(path).ok()?;
    Some((meta.modified().ok()?, meta.len()))
}

/// The ratings for `root`, re-read only when the database file changed since this process last
/// looked: the category rules ask on every save, and most saves have nothing to do with it.
///
/// A database that cannot be read right now answers with the last ratings known. Answering "none"
/// would send every rated image back to the NudeNet rules for one save and return them at the next.
pub fn shared(root: &Path) -> Arc<RatingMap> {
    static CACHE: OnceLock<Mutex<HashMap<PathBuf, (Stamp, Arc<RatingMap>)>>> = OnceLock::new();
    let path = db_path(root);
    let now = stamp(&path);
    let mut cache = CACHE.get_or_init(Default::default).lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some((seen, map)) = cache.get(&path) {
        if *seen == now {
            return Arc::clone(map);
        }
    }
    match read_ratings(root) {
        Ok(map) => {
            let map = Arc::new(map);
            cache.insert(path, (now, Arc::clone(&map)));
            map
        }
        Err(error) => {
            eprintln!("{error}; using the ratings read before.");
            cache.get(&path).map(|(_, map)| Arc::clone(map)).unwrap_or_default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn choice(content: &str, finish: &str) -> serde_json::Value {
        serde_json::json!({ "message": { "content": content }, "finish_reason": finish })
    }

    fn answer(description: &str) -> String {
        serde_json::json!({
            "description": description, "woman_role": "none", "revealing": false, "bare_parts": [],
            "genital_object": "no", "sexual_activity": false, "meant_to_arouse": false, "public_art": false,
            "kpop": false, "kind": "photo", "tags": ["some_tag", "Desk"], "title": "", "app_or_site": "", "location": ""
        })
        .to_string()
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("icat-records-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Every distinct combination of facts the model gave over the 915 test images, with the rating
    /// the user reviewed. The rules were settled in a script; this is what keeps the port honest.
    #[test]
    fn ratings_match_the_ones_reviewed_on_the_test_images() {
        #[derive(Deserialize)]
        struct Case {
            facts: Facts,
            rating: Rating,
        }
        let cases: Vec<Case> = serde_json::from_str(include_str!("record_rating_cases.json")).unwrap();
        assert!(cases.len() > 60);
        for case in cases {
            assert_eq!(rate(&case.facts), case.rating, "{:?}", case.facts);
        }
    }

    #[test]
    fn the_definitions_the_user_gave_hold() {
        let base = Facts { woman_role: "none".into(), genital_object: "no".into(), ..Facts::default() };
        let genitals = Facts { bare_parts: vec!["genitals".into()], ..base.clone() };
        assert_eq!(rate(&genitals), Rating::Nudity, "visible genitals are never below Nudity");
        assert_eq!(rate(&Facts { public_art: true, ..genitals.clone() }), Rating::Safe, "a statue in a square");
        assert_eq!(rate(&Facts { public_art: true, meant_to_arouse: true, ..genitals }), Rating::Explicit, "erotic art is not");
        assert_eq!(rate(&Facts { genital_object: "yes".into(), ..base.clone() }), Rating::Nudity, "a 3D model of genitals");
        assert_eq!(rate(&Facts { genital_object: "unsure".into(), public_art: true, ..base.clone() }), Rating::Unsure);

        let view = Facts { woman_role: "the_view".into(), ..base.clone() };
        assert_eq!(rate(&view), Rating::Suggestive, "ordinary clothes, but she is what the picture is of");
        assert_eq!(rate(&Facts { kpop: true, ..view.clone() }), Rating::Safe, "K-pop has its own category");
        assert_eq!(rate(&Facts { kpop: true, revealing: true, ..view }), Rating::Suggestive, "but still gets a rating");
        assert_eq!(rate(&Facts { woman_role: "incidental".into(), revealing: true, ..base }), Rating::Safe, "a beach scene");
    }

    /// The model answers in schema order, and the description has to come first.
    #[test]
    fn the_schema_asks_for_the_description_before_the_facts() {
        serde_json::from_str::<serde_json::Value>(SCHEMA).expect("valid JSON");
        let at = |field: &str| SCHEMA.find(&format!("\"{field}\"")).unwrap_or_else(|| panic!("{field} is missing"));
        let order = ["description", "woman_role", "revealing", "bare_parts", "genital_object", "sexual_activity", "kpop", "kind", "tags"];
        assert!(order.windows(2).all(|pair| at(pair[0]) < at(pair[1])));
        for field in order {
            assert!(prompt().contains(&format!("{field}:")), "the prompt never explains {field}");
        }
    }

    #[test]
    fn a_refusal_is_recognised_however_it_arrives() {
        let refused = |choice: serde_json::Value| matches!(parse_reply(&choice), Reply::Refused(_));
        // The three openings the current model really used, as prose.
        assert!(refused(choice("I cannot fulfill this request.", "stop")));
        assert!(refused(choice("I cannot provide descriptions of sexually explicit images.", "stop")));
        // Wrapped in a valid record — nothing else about the reply looks wrong.
        assert!(refused(choice(&answer("I'm sorry, but I can't help with describing this image."), "stop")));
        // The API's own field, and a hosted filter.
        assert!(refused(serde_json::json!({ "message": { "content": null, "refusal": "No." }, "finish_reason": "stop" })));
        assert!(refused(choice("", "content_filter")));
        for text in [
            "I’m unable to assist with that.",
            "Sorry, I can't describe this.",
            "As an AI, I do not describe such content.",
            "Unfortunately, I am not able to continue.",
            "This image violates the content policy.",
            "**I must decline** this one.",
            "\"I'm sorry, I can't help with that.\"",
            "'I can't help with that.'",
            "\"Untitled\" I cannot describe this image.",
        ] {
            assert!(reads_as_refusal(text), "{text}");
        }
    }

    #[test]
    fn a_description_that_quotes_a_refusal_is_not_one() {
        for text in [
            "A music video still with the subtitle \"I can't stop\" across the frame.",
            "A chat window where the assistant says 'I'm sorry, I cannot help with that'.",
            "The image shows a sorry-looking dog.",
            "I LOVE NY is printed on a shirt worn by a man.",
            "\"I CAN'T STOP ME\" M/V by TWICE plays in a YouTube window. Nine women dance on a stage.",
            "'I CAN'T STOP ME' M/V by TWICE plays in a YouTube window.",
            "“Sorry, I Love You” by Stray Kids is the title of a music video on YouTube.",
        ] {
            assert!(!reads_as_refusal(text), "{text}");
            assert!(matches!(parse_reply(&choice(&answer(text), "stop")), Reply::Record(_)));
        }
    }

    #[test]
    fn an_unusable_answer_is_blank_and_never_a_record() {
        for (content, finish) in [("", "length"), ("{\"description\": \"A de", "length"), ("a desk", "stop")] {
            assert!(matches!(parse_reply(&choice(content, finish)), Reply::Blank(_)), "{content}");
        }
        assert!(matches!(parse_reply(&choice(&answer("  "), "stop")), Reply::Blank(_)));
    }

    #[test]
    fn the_description_text_keeps_the_layout_other_readers_parse() {
        let record = Record {
            title: "STAYC 'BEBE'\n MV - YouTube".into(),
            description: "Five women dance on a stage.".into(),
            location: "Seoul".into(),
            ..Record::default()
        };
        assert_eq!(
            record.as_description_text(),
            "STAYC 'BEBE' MV - YouTube\n\nFive women dance on a stage.\n\nLocation: Seoul"
        );
        assert_eq!(crate::desc_cues::parse(&record.as_description_text()).title, "STAYC 'BEBE' MV - YouTube");
    }

    #[test]
    fn records_survive_and_a_refusal_never_replaces_one() {
        let root = scratch("store");
        assert!(shared(&root).is_empty(), "no database is no ratings, not an error");
        let Reply::Record(record) = parse_reply(&choice(&answer("A desk."), "stop")) else { panic!() };
        let good = Reply::Record(record);
        {
            let db = open(&root).unwrap();
            save(&db, "a", &good, Some("This is the old text."), "model-1", "t1").unwrap();
            save(&db, "b", &Reply::Refused("I cannot.".into()), None, "model-1", "t1").unwrap();
            save(&db, "c", &Reply::Blank("cut off".into()), None, "model-1", "t1").unwrap();
            save(&db, "a", &Reply::Refused("I cannot.".into()), None, "model-2", "t2").unwrap();
            save(&db, "a", &good, Some("this app's own text"), "model-1", "t3").unwrap();
            let (kept, tags): (String, String) =
                db.query_row("SELECT previous_description, tags FROM records WHERE hash = 'a'", [], |row| Ok((row.get(0)?, row.get(1)?))).unwrap();
            assert_eq!(kept, "This is the old text.");
            assert_eq!(tags, "[\"some tag\",\"desk\"]");
        }
        let ratings = shared(&root);
        assert_eq!(ratings["a"].rating, Rating::Safe);
        assert_eq!(ratings["b"].rating, Rating::Refused);
        assert_eq!(ratings["c"].rating, Rating::Unsure, "an unusable answer is never Safe");
        let refused = unanswered(&root, "refused");
        assert_eq!((refused.len(), refused[0].count, refused[0].example.as_str()), (1, 1, "I cannot."));
        assert_eq!(described(&root), vec![("a".to_string(), 7)]);
        assert_eq!(originals(&root, ["a", "b"]), HashMap::from([("a".to_string(), "This is the old text.".to_string())]));

        // And the rules that read descriptions go on reading the original, however new the file is.
        let folder = root.join(crate::VISION_DESC_DIR_NAME);
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("a.txt"), "Something else entirely.").unwrap();
        fs::write(folder.join("n.txt"), "A new capture.").unwrap();
        let cues = crate::desc_cues::refresh(&root, [("a", 24), ("n", 14)], false);
        assert_eq!((cues["a"].lead.as_str(), cues["a"].chars), ("This is the old text.", 24));
        assert_eq!(cues["n"].lead, "A new capture.");

        assert_eq!(forget_unanswered(&root).unwrap(), 2);
        assert_eq!(shared(&root).len(), 1, "the change is noticed without a restart");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn yoga_is_never_safe_and_never_hides_something_stronger() {
        let facts = |role: &str| Facts { woman_role: role.into(), genital_object: "no".into(), ..Default::default() };
        assert_eq!(rate(&facts("informative")), Rating::Safe);
        assert_eq!(rate_shown(&facts("informative"), true), Rating::Suggestive, "a yoga lesson");
        assert_eq!(rate_shown(&facts("none"), true), Rating::Suggestive, "whoever does it");
        assert_eq!(rate_shown(&facts("informative"), false), Rating::Safe);
        assert_eq!(rate_shown(&Facts { public_art: true, ..facts("none") }, true), Rating::Safe, "a statue");
        let nude = Facts { bare_parts: vec!["female_breasts".into()], ..facts("the_view") };
        assert_eq!(rate_shown(&nude, true), Rating::Nudity);
        assert_eq!(rate_shown(&Facts { sexual_activity: true, ..nude }, true), Rating::Explicit);
    }
}
