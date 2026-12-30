//! Search over everything known about an image: filename, window title, description, tags, app and
//! place, and the text on screen. One index for the grid's search box and `icat find`.
//!
//! A SQLite FTS5 table in a file of its own, `.image-categorizer-search.db`. It is derived — delete it
//! and it is rebuilt — and kept apart from the records database for that reason, and because the
//! records file's modification time is what tells the category rules to re-read ratings.
//!
//! `text_index` stays what it is: BM25 over extracted text with time buckets, near-duplicates and
//! topics. This answers a different question, "which picture was it", where that text is only one of
//! the clues and the weakest: a word in a title says more about a picture than the same word somewhere
//! in a screenful of text, which is what [`WEIGHTS`] are for.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, UNIX_EPOCH};

use rayon::prelude::*;
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use serde::Serialize;

pub const DB_FILE_NAME: &str = ".image-categorizer-search.db";
/// Bump when a column, the tokenizer or what goes into a column changes: a mismatch rebuilds.
const VERSION: &str = "1";

/// Column order of the index, and bm25 weights in the same order.
const COLUMNS: &str = "name, title, tags, description, place, text";
const WEIGHTS: &str = "2.0, 8.0, 6.0, 4.0, 4.0, 1.0";

/// Images read and written per transaction. Small enough that a search started during the first build
/// waits for nothing, and that a build cut short keeps what it had done.
const BATCH: usize = 1000;

pub fn db_path(root: &Path) -> PathBuf {
    root.join(DB_FILE_NAME)
}

fn sql_error(error: rusqlite::Error) -> String {
    format!("Search index: {error}")
}

/// What the library says about one image — enough to know whether its entry is out of date without
/// opening a file.
#[derive(Debug, Clone)]
pub struct Source {
    pub hash: String,
    pub path: String,
    /// The OCR'd video title, for an image that has no record yet.
    pub video_title: String,
    pub desc_chars: Option<u32>,
    pub ocr_chars: Option<u32>,
}

fn open(root: &Path) -> Result<Connection, String> {
    let connection = Connection::open(db_path(root)).map_err(sql_error)?;
    connection.busy_timeout(Duration::from_secs(20)).map_err(sql_error)?;
    // Readers must not wait for a build, nor a build for them.
    connection.pragma_update(None, "journal_mode", "WAL").map_err(sql_error)?;
    connection.pragma_update(None, "synchronous", "NORMAL").map_err(sql_error)?;
    connection
        .execute_batch("CREATE TABLE IF NOT EXISTS meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);")
        .map_err(sql_error)?;
    if meta(&connection, "version")?.as_deref() != Some(VERSION) {
        connection
            .execute_batch(&format!(
                "BEGIN IMMEDIATE;
                 DROP TABLE IF EXISTS docs; DROP TABLE IF EXISTS fts; DELETE FROM meta;
                 CREATE TABLE docs (id INTEGER PRIMARY KEY, hash TEXT NOT NULL UNIQUE, signature TEXT NOT NULL);
                 CREATE VIRTUAL TABLE fts USING fts5({COLUMNS}, tokenize = 'unicode61 remove_diacritics 2', prefix = '2 3');
                 INSERT INTO meta VALUES ('version', '{VERSION}');
                 COMMIT;"
            ))
            .map_err(sql_error)?;
    }
    Ok(connection)
}

fn meta(connection: &Connection, key: &str) -> Result<Option<String>, String> {
    connection.query_row("SELECT value FROM meta WHERE key = ?1", [key], |row| row.get(0)).optional().map_err(sql_error)
}

/// The two files everything indexed is reachable from, as they are on disk now. For [`sync`]: taken before the
/// library is loaded, so that whatever is saved after that leaves the index out of date.
pub fn stamp(root: &Path) -> String {
    [crate::sidecar_path(root), crate::records::db_path(root)]
        .iter()
        .map(|path| {
            fs::metadata(path)
                .ok()
                .and_then(|meta| Some((meta.modified().ok()?.duration_since(UNIX_EPOCH).ok()?.as_millis(), meta.len())))
                .map_or("-".to_string(), |(at, len)| format!("{at}:{len}"))
        })
        .collect::<Vec<_>>()
        .join("|")
}

/// Whether the index already reflects the library as it is on disk.
pub fn is_current(root: &Path) -> bool {
    db_path(root).exists()
        && open(root).and_then(|db| meta(&db, "library")).ok().flatten().is_some_and(|seen| seen == stamp(root))
}

#[derive(Debug, Clone, Copy, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncReport {
    pub images: usize,
    pub updated: usize,
    pub removed: usize,
}

struct Entry {
    hash: String,
    signature: String,
    columns: [String; 6],
}

/// Brings the index up to date with `sources`: reads only images whose entry is missing or was made
/// from something that has changed since. `as_of` is the [`stamp`] from before `sources` were loaded. `progress`
/// gets (done, total) after every batch.
pub fn sync(root: &Path, as_of: &str, sources: &[Source], mut progress: impl FnMut(usize, usize)) -> Result<SyncReport, String> {
    let mut db = open(root)?;
    let mut known: HashMap<String, String> = {
        let mut statement = db.prepare("SELECT hash, signature FROM docs").map_err(sql_error)?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?))).map_err(sql_error)?;
        rows.collect::<Result<_, _>>().map_err(sql_error)?
    };
    let recorded: HashMap<String, String> = crate::records::analyzed_at(root).into_iter().collect();

    let stale: Vec<(&Source, String)> = sources
        .iter()
        .filter_map(|source| {
            let signature = format!(
                "{}|{}|{:?}|{:?}|{}",
                source.path,
                source.video_title,
                source.desc_chars,
                source.ocr_chars,
                recorded.get(&source.hash).map_or("", String::as_str)
            );
            let fresh = known.remove(&source.hash).is_some_and(|seen| seen == signature);
            (!fresh).then_some((source, signature))
        })
        .collect();
    let present: HashSet<&str> = sources.iter().map(|source| source.hash.as_str()).collect();
    let gone: Vec<String> = known.into_keys().filter(|hash| !present.contains(hash.as_str())).collect();

    let descriptions = root.join(crate::VISION_DESC_DIR_NAME);
    let texts = crate::text_dir_path(root);
    let mut done = 0;
    for batch in stale.chunks(BATCH) {
        let mut records = crate::records::by_hash(root, batch.iter().map(|(source, _)| source.hash.as_str()));
        let work: Vec<_> = batch.iter().map(|(source, signature)| (*source, signature, records.remove(&source.hash))).collect();
        let entries: Vec<Entry> = work
            .into_par_iter()
            .map(|(source, signature, record)| {
                let text = source.ocr_chars.filter(|chars| *chars > 0).and_then(|_| {
                    fs::read_to_string(crate::text_index::text_file_path(&texts, &source.hash)).ok()
                });
                let (title, tags, description, place) = match record {
                    Some(record) => (
                        record.title,
                        record.tags.join(", "),
                        record.description,
                        format!("{} {}", record.app_or_site, record.location).trim().to_string(),
                    ),
                    None => {
                        let old = source.desc_chars.filter(|chars| *chars > 0).and_then(|_| {
                            fs::read_to_string(descriptions.join(format!("{}.txt", source.hash))).ok()
                        });
                        (source.video_title.clone(), String::new(), old.unwrap_or_default(), String::new())
                    }
                };
                // Separators become spaces, or "holiday_2026-07.png" is one word nobody will type.
                let name = source.path.replace(['/', '_', '-', '.'], " ");
                Entry {
                    hash: source.hash.clone(),
                    signature: signature.clone(),
                    columns: [name, title, tags, description, place, text.unwrap_or_default()],
                }
            })
            .collect();
        // Immediate: a transaction that starts by reading and then writes cannot wait its turn — SQLite
        // answers "database is locked" at once, busy timeout or not, when `icat` wrote in between.
        let write = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql_error)?;
        for entry in &entries {
            let id = remove(&write, &entry.hash)?;
            write
                .execute("INSERT INTO docs (id, hash, signature) VALUES (?1, ?2, ?3)", params![id, entry.hash, entry.signature])
                .map_err(sql_error)?;
            let id = write.last_insert_rowid();
            let [name, title, tags, description, place, text] = &entry.columns;
            write
                .execute(
                    &format!("INSERT INTO fts (rowid, {COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)"),
                    params![id, name, title, tags, description, place, text],
                )
                .map_err(sql_error)?;
        }
        write.commit().map_err(sql_error)?;
        done += entries.len();
        progress(done, stale.len());
    }

    let write = db.transaction_with_behavior(TransactionBehavior::Immediate).map_err(sql_error)?;
    for hash in &gone {
        remove(&write, hash)?;
    }
    write.execute("INSERT OR REPLACE INTO meta VALUES ('library', ?1)", [as_of]).map_err(sql_error)?;
    write.commit().map_err(sql_error)?;
    Ok(SyncReport { images: sources.len(), updated: stale.len(), removed: gone.len() })
}

/// Drops one image's entry and returns the id it had.
fn remove(db: &Connection, hash: &str) -> Result<Option<i64>, String> {
    let id: Option<i64> = db.query_row("SELECT id FROM docs WHERE hash = ?1", [hash], |row| row.get(0)).optional().map_err(sql_error)?;
    if let Some(id) = id {
        db.execute("DELETE FROM fts WHERE rowid = ?1", [id]).map_err(sql_error)?;
        db.execute("DELETE FROM docs WHERE id = ?1", [id]).map_err(sql_error)?;
    }
    Ok(id)
}

/// Held for the length of a build, so two triggers in one process make one build.
pub static BUILDING: Mutex<()> = Mutex::new(());

// -------------------------------------------------------------------------------------------
// Queries
// -------------------------------------------------------------------------------------------

/// Words that only glue a phrase together. Dropped so "woman on a beach" does not demand an "on".
const GLUE: &[&str] = &["a", "an", "and", "are", "at", "by", "for", "from", "in", "is", "it", "of", "on", "or", "the", "to", "with"];

/// Plurals no ending gives away. The first pair alone is thousands of descriptions.
const SAME: &[[&str; 2]] = &[["woman", "women"], ["man", "men"], ["person", "people"], ["child", "children"], ["foot", "feet"]];

/// The other forms of an English word: `walking` → walk, walks, walked …; `drive` → driving.
///
/// Worked out here, on the query, rather than by FTS5's `porter` tokenizer. That one stems the index as
/// well, and stems a half-typed word before looking for what begins with it: "stay" became "stai" and
/// stopped finding "STAYC" — and names are most of what gets searched for here.
fn forms(word: &str) -> Vec<String> {
    if word.len() < 4 || !word.bytes().all(|byte| byte.is_ascii_lowercase()) {
        return Vec::new();
    }
    let mut bases = vec![word.to_string()];
    let mut stripped = |stem: &str| {
        if stem.len() < 3 {
            return;
        }
        bases.push(stem.to_string());
        bases.push(format!("{stem}e"));
        let bytes = stem.as_bytes();
        if bytes[bytes.len() - 1] == bytes[bytes.len() - 2] {
            bases.push(stem[..stem.len() - 1].to_string());
        }
    };
    if let Some(stem) = word.strip_suffix("ing").or_else(|| word.strip_suffix("ed")) {
        stripped(stem);
    } else if let Some(stem) = word.strip_suffix("ies") {
        bases.push(format!("{stem}y"));
    } else if let Some(stem) = word.strip_suffix('s').filter(|stem| !stem.ends_with('s')) {
        bases.push(stem.to_string());
        bases.extend(stem.strip_suffix('e').filter(|stem| stem.len() > 2).map(str::to_string));
    }
    let mut all: Vec<String> = Vec::new();
    for base in bases {
        for ending in ["s", "es", "ed", "ing"] {
            all.push(format!("{base}{ending}"));
        }
        if let Some(stem) = base.strip_suffix('e') {
            all.extend([format!("{stem}ing"), format!("{stem}ed")]);
        }
        if let Some(stem) = base.strip_suffix('y') {
            all.push(format!("{stem}ies"));
        }
        all.push(base);
    }
    all.sort();
    all.dedup();
    all
}

/// The words of `text` as the tokenizer will see them, or `None` when it has none.
fn phrase_of(text: &str) -> Option<String> {
    let words: Vec<String> = text.split(|c: char| !c.is_alphanumeric()).filter(|word| !word.is_empty()).map(str::to_lowercase).collect();
    (!words.is_empty()).then(|| words.join(" "))
}

/// The FTS expression for one phrase. Quoting it keeps FTS5's own syntax out of reach.
fn matching(phrase: &str, quoted: bool) -> String {
    // Written both ways everywhere, and one is two words to the tokenizer.
    if phrase == "kpop" || phrase == "k pop" {
        return "(\"kpop\" OR \"k pop\")".to_string();
    }
    if quoted {
        return format!("\"{phrase}\"");
    }
    if let Some([one, many]) = SAME.iter().find(|pair| pair.contains(&phrase)) {
        return format!("(\"{one}\" OR \"{many}\")");
    }
    let mut expression = format!("\"{phrase}\"*");
    if !phrase.contains(' ') {
        for form in forms(phrase) {
            expression.push_str(&format!(" OR \"{form}\""));
        }
        expression = format!("({expression})");
    }
    expression
}

/// A typed query, taken apart.
#[derive(Debug, Default, PartialEq)]
pub struct Query {
    /// One FTS expression per thing that must be found.
    wanted: Vec<String>,
    unwanted: Vec<String>,
    /// `rating:nudity` — answered from the records, not the index.
    pub ratings: Vec<String>,
    /// `-rating:nudity`, answered from there as well.
    pub unwanted_ratings: Vec<String>,
}

impl Query {
    /// `beach sunset` both words, in any form and as beginnings of words · `car|automobile snow` either
    /// of the first two · `"os error 5"` that phrase · `-night` without it · `title:` `tag:` `place:` `app:` `text:` `name:` only there · `rating:safe`.
    pub fn parse(input: &str) -> Query {
        let mut query = Query::default();
        let mut glue = Vec::new();
        for Part { text: raw, quoted, opens_quoted } in split(input) {
            // Inside the quotes a minus and a colon are part of the phrase.
            let (negative, raw) = match raw.strip_prefix('-') {
                Some(rest) if !rest.is_empty() && !opens_quoted => (true, rest.to_string()),
                _ => (false, raw),
            };
            let (column, body) = match raw.split_once(':') {
                Some((field, body)) if !body.is_empty() && !opens_quoted => match field.to_lowercase().as_str() {
                    "rating" => {
                        let ratings = if negative { &mut query.unwanted_ratings } else { &mut query.ratings };
                        ratings.push(body.to_lowercase());
                        continue;
                    }
                    "title" => (Some("title"), body),
                    "tag" | "tags" => (Some("tags"), body),
                    "place" | "app" | "site" | "location" => (Some("place"), body),
                    "text" => (Some("text"), body),
                    "name" | "file" => (Some("name"), body),
                    "description" => (Some("description"), body),
                    _ => (None, raw.as_str()),
                },
                _ => (None, raw.as_str()),
            };
            // `car|automobile`: any of them will do. Nothing here knows two words mean the same, so whoever
            // asks says so — which is how an agent searches by meaning.
            let phrases: Vec<String> = body.split('|').filter_map(phrase_of).collect();
            let mut expression = match phrases.as_slice() {
                [] => continue,
                [phrase] => matching(phrase, quoted),
                several => format!("({})", several.iter().map(|phrase| matching(phrase, quoted)).collect::<Vec<_>>().join(" OR ")),
            };
            if let Some(column) = column {
                expression = format!("{{{column}}} : {expression}");
            }
            if negative {
                query.unwanted.push(expression);
            } else if !quoted && column.is_none() && phrases.iter().all(|phrase| GLUE.contains(&phrase.as_str())) {
                glue.push(expression);
            } else {
                query.wanted.push(expression);
            }
        }
        // Nothing but glue: then it is what was meant.
        if query.wanted.is_empty() && query.ratings.is_empty() {
            query.wanted = glue;
        }
        query
    }

    fn expression(&self, any: bool) -> Option<String> {
        if self.wanted.is_empty() {
            return None;
        }
        let mut expression = format!("({})", self.wanted.join(if any { " OR " } else { " AND " }));
        for unwanted in &self.unwanted {
            expression.push_str(&format!(" NOT {unwanted}"));
        }
        Some(expression)
    }

    pub fn is_empty(&self) -> bool {
        self.wanted.is_empty() && self.ratings.is_empty() && self.unwanted_ratings.is_empty()
    }
}

struct Part {
    text: String,
    quoted: bool,
    /// It begins with the quote, with no minus or field before it.
    opens_quoted: bool,
}

/// Splits on spaces, except inside double quotes. A field may sit in front of the quote.
fn split(input: &str) -> Vec<Part> {
    let mut parts = Vec::new();
    let (mut current, mut inside, mut quoted, mut opens_quoted) = (String::new(), false, false, false);
    for c in input.chars() {
        match c {
            '"' | '“' | '”' => {
                opens_quoted |= current.is_empty() && !quoted;
                inside = !inside;
                quoted = true;
            }
            c if c.is_whitespace() && !inside => {
                if !current.is_empty() {
                    parts.push(Part { text: std::mem::take(&mut current), quoted, opens_quoted });
                }
                (quoted, opens_quoted) = (false, false);
            }
            c => current.push(c),
        }
    }
    if !current.is_empty() {
        parts.push(Part { text: current, quoted, opens_quoted });
    }
    parts
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Hit {
    pub hash: String,
    /// Where it matched, for the first `snippets` hits.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub snippet: Option<String>,
}

#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Found {
    /// Best first.
    pub hits: Vec<Hit>,
    /// No image had every word, so these have some of them.
    pub loose: bool,
}

/// Runs the word part of `query`. `None` when it has none (`rating:nudity` alone), which leaves every
/// image a candidate.
pub fn find(root: &Path, query: &Query, snippets: usize) -> Result<Option<Found>, String> {
    let Some(every) = query.expression(false) else {
        return Ok(None);
    };
    if !db_path(root).exists() {
        return Ok(Some(Found::default()));
    }
    let db = open(root)?;
    let mut hits = matches(&db, &every)?;
    let mut loose = false;
    if hits.is_empty() && query.wanted.len() > 1 {
        hits = matches(&db, &query.expression(true).unwrap_or_default())?;
        loose = !hits.is_empty();
    }
    let mut hits: Vec<Hit> = hits.into_iter().map(|(_, hash)| Hit { hash, snippet: None }).collect();
    let shown = hits.len().min(snippets);
    add_excerpts(&db, query, loose, hits[..shown].iter_mut())?;
    Ok(Some(Found { hits, loose }))
}

/// The images with something in them the query does not want. For when [`find`] has no word to look for and
/// leaves every image a candidate: `rating:nudity -night`.
pub fn unwanted_hits(root: &Path, query: &Query) -> Result<HashSet<String>, String> {
    if query.unwanted.is_empty() || !db_path(root).exists() {
        return Ok(HashSet::new());
    }
    Ok(matches(&open(root)?, &query.unwanted.join(" OR "))?.into_iter().map(|(_, hash)| hash).collect())
}

/// Fills in where each of `hits` matched. Apart from [`find`] because it costs far more per image than
/// ranking does: `icat` filters thousands of hits by date and category first, then asks for its page.
pub fn excerpts<'a>(root: &Path, query: &Query, loose: bool, hits: impl IntoIterator<Item = &'a mut Hit>) -> Result<(), String> {
    if !db_path(root).exists() {
        return Ok(());
    }
    add_excerpts(&open(root)?, query, loose, hits)
}

fn add_excerpts<'a>(db: &Connection, query: &Query, loose: bool, hits: impl IntoIterator<Item = &'a mut Hit>) -> Result<(), String> {
    let Some(expression) = query.expression(loose) else {
        return Ok(());
    };
    let mut excerpt = db
        .prepare(
            "SELECT snippet(fts, -1, '', '', '…', 28) FROM fts
             WHERE fts MATCH ?1 AND rowid = (SELECT id FROM docs WHERE hash = ?2)",
        )
        .map_err(sql_error)?;
    for hit in hits {
        hit.snippet = excerpt
            .query_row(params![expression, hit.hash], |row| row.get::<_, String>(0))
            .ok()
            .map(|text| text.split_whitespace().collect::<Vec<_>>().join(" "));
    }
    Ok(())
}

fn matches(db: &Connection, expression: &str) -> Result<Vec<(i64, String)>, String> {
    let mut statement = db
        .prepare_cached(&format!(
            "SELECT docs.id, docs.hash FROM fts JOIN docs ON docs.id = fts.rowid WHERE fts MATCH ?1 ORDER BY bm25(fts, {WEIGHTS}), docs.id DESC"
        ))
        .map_err(sql_error)?;
    let rows = statement.query_map([expression], |row| Ok((row.get(0)?, row.get(1)?))).map_err(sql_error)?;
    rows.collect::<Result<_, _>>().map_err(sql_error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::records::{self, Record, Reply};

    fn library(name: &str) -> (PathBuf, Vec<Source>) {
        let root = std::env::temp_dir().join(format!("icat-search-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join(crate::VISION_DESC_DIR_NAME)).unwrap();
        fs::create_dir_all(crate::text_dir_path(&root)).unwrap();
        let db = records::open(&root).unwrap();
        let record = |title: &str, description: &str, tags: &[&str], location: &str| {
            Reply::Record(Box::new(Record {
                title: title.into(),
                description: description.into(),
                tags: tags.iter().map(|tag| tag.to_string()).collect(),
                location: location.into(),
                ..Record::default()
            }))
        };
        records::save(&db, "beach", &record("Walking Jeju - YouTube", "Two women walk along a sandy beach at sunset.", &["beach", "travel"], "Jeju, South Korea"), None, "m", "t1").unwrap();
        records::save(&db, "stage", &record("STAYC(스테이씨) 'BEBE' MV", "Five performers dance on a stage.", &["kpop"], ""), None, "m", "t1").unwrap();
        fs::write(root.join(crate::VISION_DESC_DIR_NAME).join("old.txt"), "A K-pop concert seen from the beach bar.").unwrap();
        fs::write(crate::text_index::text_file_path(&crate::text_dir_path(&root), "code"), "error: os error 5 while linking; sunset").unwrap();
        let source = |hash: &str, path: &str, desc: Option<u32>, ocr: Option<u32>| Source {
            hash: hash.into(), path: path.into(), video_title: String::new(), desc_chars: desc, ocr_chars: ocr,
        };
        let sources = vec![
            source("beach", "2026-07/a_1.png", Some(40), None),
            source("stage", "2026-07/b_2.png", Some(40), None),
            source("old", "2026-07/holiday_party.png", Some(40), None),
            source("code", "2026-07/c.png", None, Some(38)),
        ];
        (root, sources)
    }

    fn hashes(root: &Path, query: &str) -> Vec<String> {
        find(root, &Query::parse(query), 10).unwrap().unwrap().hits.into_iter().map(|hit| hit.hash).collect()
    }

    #[test]
    fn finds_an_image_by_anything_known_about_it() {
        let (root, sources) = library("find");
        let report = sync(&root, &stamp(&root), &sources, |_, _| {}).unwrap();
        assert_eq!((report.images, report.updated), (4, 4));

        assert_eq!(hashes(&root, "woman walking on a beach"), ["beach"], "other forms of the words, and no 'on' or 'a'");
        assert_eq!(hashes(&root, "\"os error 5\""), ["code"]);
        assert_eq!(hashes(&root, "holiday"), ["old"], "a filename, split at its underscores");
        assert_eq!(hashes(&root, "스테이씨"), ["stage"], "Hangul inside brackets");
        assert_eq!(hashes(&root, "stay"), ["stage"], "the beginning of a word");
        assert_eq!(hashes(&root, "korea"), ["beach"]);
        assert_eq!(hashes(&root, "walks"), ["beach"]);
        assert_eq!(hashes(&root, "performer dancing"), ["stage"]);
        let mut kpop = hashes(&root, "k-pop");
        kpop.sort();
        assert_eq!(kpop, ["old", "stage"], "written either way");
        assert_eq!(hashes(&root, "kpop").len(), 2);

        // The same word: in the title and description of one, buried in the text of the other.
        assert_eq!(hashes(&root, "sunset"), ["beach", "code"]);
        assert_eq!(hashes(&root, "beach -concert"), ["beach"]);
        assert_eq!(hashes(&root, "text:sunset"), ["code"]);
        assert_eq!(hashes(&root, "tag:beach"), ["beach"]);

        // Any of several words for one thing, which is how "automobile" finds a car.
        assert!(hashes(&root, "shore").is_empty());
        assert_eq!(hashes(&root, "shore|beach|coast women|girls"), ["beach"]);
        assert_eq!(hashes(&root, "tag:zeppelin|travel"), ["beach"]);
        assert_eq!(hashes(&root, "\"walk\"|\"dance\"").len(), 2, "quoted: whole words, still either");
        assert!(hashes(&root, "\"danc\"|\"wal\"").is_empty(), "quoted: not the beginnings of words");
        assert_eq!(hashes(&root, "beach -concert|stage"), ["beach"]);

        let mut late = find(&root, &Query::parse("sunset"), 0).unwrap().unwrap();
        assert!(late.hits.iter().all(|hit| hit.snippet.is_none()));
        excerpts(&root, &Query::parse("sunset"), late.loose, late.hits.iter_mut().skip(1)).unwrap();
        assert!(late.hits[0].snippet.is_none() && late.hits[1].snippet.as_deref().unwrap().contains("sunset"));

        let loose = find(&root, &Query::parse("beach zeppelin"), 10).unwrap().unwrap();
        assert!(loose.loose, "nothing has both, and that is said");
        assert_eq!(loose.hits.len(), 2);
        assert!(hashes(&root, "zeppelin").is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_second_sync_reads_only_what_changed() {
        let (root, mut sources) = library("sync");
        assert!(!is_current(&root));
        sync(&root, &stamp(&root), &sources, |_, _| {}).unwrap();
        assert!(is_current(&root));
        assert_eq!(sync(&root, &stamp(&root), &sources, |_, _| {}).unwrap().updated, 0);

        // "old" gets a record: its entry is replaced, not doubled.
        let reply = Reply::Record(Box::new(Record { description: "A zeppelin.".into(), ..Record::default() }));
        records::save(&records::open(&root).unwrap(), "old", &reply, None, "m", "t2").unwrap();
        assert!(!is_current(&root));
        sources.retain(|source| source.hash != "code");
        let report = sync(&root, &stamp(&root), &sources, |_, _| {}).unwrap();
        assert_eq!((report.updated, report.removed), (1, 1));
        assert_eq!(hashes(&root, "zeppelin"), ["old"]);
        assert!(hashes(&root, "concert").is_empty());
        assert!(hashes(&root, "linking").is_empty(), "an image that left the library leaves the index");
        let _ = fs::remove_dir_all(&root);
    }

    /// Whatever is typed is words, never syntax: the box searches on every keystroke.
    #[test]
    fn half_typed_and_hostile_queries_never_fail() {
        let (root, sources) = library("syntax");
        sync(&root, &stamp(&root), &sources, |_, _| {}).unwrap();
        for query in ["\"", "\"os err", "(", "a AND", "NEAR(", "*", "-", "title:", "^x", "fts MATCH", "';--", "::", "tag:\"", "the", "|", "a|", "|b", "\"|\"", "tag:|", "-|", "||x||"] {
            let parsed = Query::parse(query);
            assert!(find(&root, &parsed, 5).is_ok(), "{query}");
        }
        let query = Query::parse("rating:Nudity beach");
        assert_eq!(query.ratings, ["nudity"]);
        let query = Query::parse("-rating:Nudity beach");
        assert_eq!((query.ratings.len(), query.unwanted_ratings.as_slice()), (0, &["nudity".to_string()][..]));
        assert!(!Query::parse("-rating:nudity").is_empty());
        assert!(find(&root, &Query::parse("rating:safe"), 5).unwrap().is_none(), "no words: every image is a candidate");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_quoted_phrase_may_begin_with_a_minus_or_hold_a_colon() {
        let (root, sources) = library("quoted");
        sync(&root, &stamp(&root), &sources, |_, _| {}).unwrap();
        assert_eq!(hashes(&root, "\"error: os\""), ["code"]);
        assert_eq!(hashes(&root, "\"- os error\""), ["code"]);
        assert_eq!(hashes(&root, "\"text: sunset\""), Vec::<String>::new(), "that phrase is nowhere");
        assert_eq!(hashes(&root, "sunset -\"os error\""), ["beach"], "a minus before the quote still means without");
        assert_eq!(hashes(&root, "text:\"os error\""), ["code"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn what_is_not_wanted_is_found_without_a_word_that_is() {
        let (root, sources) = library("unwanted");
        let query = Query::parse("rating:safe -concert -tag:kpop");
        assert!(unwanted_hits(&root, &query).unwrap().is_empty(), "no index yet");
        sync(&root, &stamp(&root), &sources, |_, _| {}).unwrap();
        assert!(find(&root, &query, 0).unwrap().is_none());
        assert_eq!(unwanted_hits(&root, &query).unwrap(), HashSet::from(["old".to_string(), "stage".to_string()]));
        assert!(unwanted_hits(&root, &Query::parse("rating:safe")).unwrap().is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn what_is_saved_after_the_library_was_loaded_leaves_the_index_out_of_date() {
        let (root, sources) = library("stamp");
        let as_of = stamp(&root);
        fs::write(crate::sidecar_path(&root), "{}").unwrap();
        sync(&root, &as_of, &sources, |_, _| {}).unwrap();
        assert!(!is_current(&root));
        let _ = fs::remove_dir_all(&root);
    }
}
