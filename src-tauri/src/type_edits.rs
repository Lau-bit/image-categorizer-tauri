//! Changing the list of types: rename one, merge one into another, add one or split it off another, and take
//! the last change back. The same for topics, which are only merged or renamed.
//!
//! **A type has a fixed key and a name.** The key is what it was first called; the stored answers and the rules
//! in `sorting.rs` go by it, so a rename never breaks a rule. Labels, viewers and the model see the name.
//!
//! **No answer is rewritten by a rename or a merge**: a merged type points at the one it went into. A new type
//! is different, because only the model can say which images belong to it. The images of the types it is taken
//! from wait in `asked_again`, and `sorting::run` asks of each whether it belongs there. It moves or keeps the
//! whole answer it had, so splitting one type does not stir up the rest of the library.
//!
//! Every change writes down what it needs to be undone, and they are undone newest first.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::history;
use crate::sorting::{self, Server, Sorted, Type};

/// Where images go that fit nothing. The model needs it, so it cannot be merged away.
pub const UNSORTED: &str = "Unsorted";
/// What the viewers call images without a type.
const NO_TYPE: &str = "Not sorted yet";
const NAME_CHARS: usize = 40;
/// What a preview of a new type asks about.
const SAMPLE: usize = 64;

fn failed(error: impl std::fmt::Display) -> String {
    format!("Types: {error}")
}

/// Adds what this module needs to a store, once.
pub fn prepare(db: &Connection) -> Result<(), String> {
    let has_keys: bool =
        db.query_row("SELECT EXISTS (SELECT 1 FROM pragma_table_info('types') WHERE name = 'goes_before')", [], |row| row.get(0)).map_err(failed)?;
    if !has_keys {
        // Another program may be doing the same right now; the columns being there is all that matters.
        let _ = db.execute("ALTER TABLE types ADD COLUMN key TEXT", []);
        let _ = db.execute("ALTER TABLE types ADD COLUMN came_from TEXT", []);
        let _ = db.execute("ALTER TABLE types ADD COLUMN goes_before TEXT", []);
    }
    db.execute_batch(
        "UPDATE types SET key = name WHERE key IS NULL;
         CREATE TABLE IF NOT EXISTS type_names (name TEXT PRIMARY KEY, becomes TEXT NOT NULL) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS type_edits (
            id INTEGER PRIMARY KEY, at TEXT NOT NULL, says TEXT NOT NULL, undo TEXT NOT NULL, undone_at TEXT
         );
         CREATE TABLE IF NOT EXISTS asked_again (edit INTEGER NOT NULL, hash TEXT NOT NULL, PRIMARY KEY (edit, hash)) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS types_before (
            edit INTEGER NOT NULL, hash TEXT NOT NULL, type TEXT NOT NULL, topic TEXT NOT NULL, PRIMARY KEY (edit, hash)
         ) WITHOUT ROWID;",
    )
    .map_err(failed)
}

fn pairs(db: &Connection, sql: &str) -> Result<Vec<(String, String)>, String> {
    let mut statement = db.prepare(sql).map_err(failed)?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?))).map_err(failed)?;
    rows.collect::<Result<_, _>>().map_err(failed)
}

/// Merged types by key, and what they went into.
pub fn merged(db: &Connection) -> Result<HashMap<String, String>, String> {
    Ok(pairs(db, "SELECT name, becomes FROM type_names")?.into_iter().collect())
}

/// The images that wait to be asked whether they belong in a type that was added: change, key, images.
pub fn waiting(db: &Connection) -> Result<Vec<(i64, String, Vec<String>)>, String> {
    let mut statement =
        db.prepare("SELECT a.edit, a.hash, e.undo FROM asked_again a JOIN type_edits e ON e.id = a.edit ORDER BY a.edit, a.hash").map_err(failed)?;
    let mut rows = statement.query([]).map_err(failed)?;
    let mut waiting: Vec<(i64, String, Vec<String>)> = Vec::new();
    while let Some(row) = rows.next().map_err(failed)? {
        let (edit, hash): (i64, String) = (row.get(0).map_err(failed)?, row.get(1).map_err(failed)?);
        if waiting.last().map(|(last, ..)| *last) != Some(edit) {
            let undo: Undo = serde_json::from_str(&row.get::<_, String>(2).map_err(failed)?).map_err(failed)?;
            waiting.push((edit, undo.added.unwrap_or_default(), Vec::new()));
        }
        waiting.last_mut().expect("just added").2.push(hash);
    }
    Ok(waiting)
}

pub fn remember(db: &Connection, edit: i64, hash: &str, before: &Sorted) -> Result<(), String> {
    db.execute("INSERT OR IGNORE INTO types_before VALUES (?1, ?2, ?3, ?4)", params![edit, hash, before.kind, before.topic]).map(|_| ()).map_err(failed)
}

pub fn answered(db: &mut Connection, edit: i64, hashes: &[String]) -> Result<(), String> {
    let transaction = db.transaction().map_err(failed)?;
    for hash in hashes {
        transaction.execute("DELETE FROM asked_again WHERE edit = ?1 AND hash = ?2", params![edit, hash]).map_err(failed)?;
    }
    transaction.commit().map_err(failed)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Edit {
    Rename { key: String, name: String, covers: String },
    Merge { key: String, into: String },
    /// `from` = the keys of the types whose images are asked about again. None: only for images still to come.
    Add { name: String, covers: String, topic: String, from: Vec<String> },
    /// An empty `becomes` drops the topic.
    Topic { name: String, becomes: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Row {
    #[serde(flatten)]
    kind: Type,
    /// Names its images were listed under before. A viewer that has one of them ticked ticks this type too.
    came_from: Vec<String>,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Undo {
    types: Vec<Row>,
    type_names: Vec<(String, String)>,
    topic_names: Vec<(String, String)>,
    /// Labels set by hand that had to follow: image, name before, what had decided it.
    by_hand: Vec<(String, String, String)>,
    added: Option<String>,
}

fn rows(db: &Connection) -> Result<Vec<Row>, String> {
    let came_from: HashMap<String, String> = pairs(db, "SELECT key, came_from FROM types WHERE came_from IS NOT NULL")?.into_iter().collect();
    Ok(sorting::types(db)?
        .into_iter()
        .map(|kind| Row { came_from: came_from.get(&kind.key).and_then(|list| serde_json::from_str(list).ok()).unwrap_or_default(), kind })
        .collect())
}

fn write_rows(db: &Connection, rows: &[Row]) -> Result<(), String> {
    db.execute("DELETE FROM types", []).map_err(failed)?;
    for (at, Row { kind, came_from }) in rows.iter().enumerate() {
        db.execute(
            "INSERT INTO types (name, covers, topic, place_in_list, key, came_from, goes_before) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                kind.name,
                kind.covers,
                kind.topic,
                at as i64,
                kind.key,
                serde_json::to_string(came_from).map_err(failed)?,
                serde_json::to_string(&kind.before).map_err(failed)?
            ],
        )
        .map_err(failed)?;
    }
    Ok(())
}

fn write_pairs(db: &Connection, table: &str, pairs: &[(String, String)]) -> Result<(), String> {
    db.execute(&format!("DELETE FROM {table}"), []).map_err(failed)?;
    for (name, becomes) in pairs {
        db.execute(&format!("INSERT INTO {table} VALUES (?1, ?2)"), params![name, becomes]).map_err(failed)?;
    }
    Ok(())
}

/// Changes the type in labels a person set: they are left alone otherwise, and would name a type that is gone.
fn relabel(db: &Connection, hash: &str, old: &str, new: &str, by: &str) -> Result<(), String> {
    let at = crate::now_iso();
    db.execute("UPDATE labels SET value = ?1, at = ?2 WHERE hash = ?3 AND field = 'type'", params![new, at, hash]).map_err(failed)?;
    db.execute(
        "INSERT INTO changes (at, source, hash, field, old, old_by, new, new_by) VALUES (?1, 'types', ?2, 'type', ?3, ?4, ?5, ?4)",
        params![at, hash, old, by, new],
    )
    .map(|_| ())
    .map_err(failed)
}

fn relabel_by_hand(db: &Connection, old: &str, new: &str) -> Result<Vec<(String, String, String)>, String> {
    let found: Vec<(String, String, String)> = {
        let mut statement = db
            .prepare("SELECT hash, value, decided_by FROM labels WHERE field = 'type' AND value = ?1 AND decided_by IN ('hand', ?2)")
            .map_err(failed)?;
        let rows = statement.query_map([old, history::BY_HAND], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).map_err(failed)?;
        rows.collect::<Result<_, _>>().map_err(failed)?
    };
    for (hash, old, by) in &found {
        relabel(db, hash, old, new, by)?;
    }
    Ok(found)
}

fn checked_name(name: &str, rows: &[Row], own_key: Option<&str>) -> Result<String, String> {
    let name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    if name.is_empty() {
        return Err("The type needs a name.".to_string());
    }
    if name.chars().count() > NAME_CHARS {
        return Err(format!("A type's name can have {NAME_CHARS} characters."));
    }
    let same = |other: &str| other.to_lowercase() == name.to_lowercase();
    if same(NO_TYPE) || rows.iter().any(|row| same(&row.kind.name) && Some(row.kind.key.as_str()) != own_key) {
        return Err(format!("There is already a type called \"{name}\"."));
    }
    Ok(name)
}

fn position(rows: &[Row], key: &str) -> Result<usize, String> {
    rows.iter().position(|row| row.kind.key == key).ok_or_else(|| "That type is no longer in the list. Refresh the panel.".to_string())
}

fn one_line(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ").trim_end_matches('.').to_string()
}

/// Puts a new type into the list, after the last type it is taken from.
fn insert(rows: &mut Vec<Row>, taken: &HashMap<String, String>, name: &str, covers: &str, topic: &str, from: &[String]) -> Result<String, String> {
    let name = checked_name(name, rows, None)?;
    let covers = one_line(covers);
    if covers.is_empty() {
        return Err("Say what belongs in it: the model goes by that.".to_string());
    }
    let topic = Some(one_line(topic)).filter(|topic| !topic.is_empty()).unwrap_or_else(|| "what it is about, or empty".to_string());
    let places: Vec<usize> = from.iter().map(|key| position(rows, key)).collect::<Result<_, _>>()?;
    let mut key = name.clone();
    let mut number = 2;
    while taken.contains_key(&key) || rows.iter().any(|row| row.kind.key == key) {
        key = format!("{name} ({number})");
        number += 1;
    }
    let came_from = places.iter().map(|&at| rows[at].kind.name.clone()).collect();
    let last = rows.iter().position(|row| row.kind.key == UNSORTED).unwrap_or(rows.len());
    let at = if places.len() == 1 { places[0] + 1 } else { last }.min(last);
    rows.insert(at, Row { kind: Type { key: key.clone(), name, covers, topic, before: from.to_vec() }, came_from });
    Ok(key)
}

/// The images now listed under these types, but not the ones a person put there.
fn images_of(root: &Path, db: &Connection, rows: &[Row], keys: &[String]) -> Result<Vec<String>, String> {
    let names: HashSet<&str> = rows.iter().filter(|row| keys.contains(&row.kind.key)).map(|row| row.kind.name.as_str()).collect();
    let by_hand: HashSet<String> = {
        let mut statement = db.prepare("SELECT hash FROM labels WHERE field = 'type' AND decided_by IN ('hand', ?1)").map_err(failed)?;
        let rows = statement.query_map([history::BY_HAND], |row| row.get(0)).map_err(failed)?;
        rows.collect::<Result<_, _>>().map_err(failed)?
    };
    let settled = sorting::settled(root)?;
    let mut hashes: Vec<String> = settled
        .answers
        .into_iter()
        .filter(|(hash, answer)| names.contains(answer.kind.as_str()) && !by_hand.contains(hash) && !settled.typed_by_hand.contains(hash))
        .map(|(hash, _)| hash)
        .collect();
    hashes.sort();
    Ok(hashes)
}

/// Makes a change, and brings the labels up to date with it where they are in use. Returns what it did.
pub fn apply(root: &Path, edit: &Edit) -> Result<String, String> {
    let mut db = sorting::open(root)?;
    // Before the transaction: it opens the store once more, which would wait for this one.
    let to_ask = match edit {
        Edit::Add { from, .. } => images_of(root, &db, &rows(&db)?, from)?,
        _ => Vec::new(),
    };
    let transaction = history::write(&mut db)?;
    let before = rows(&transaction)?;
    let mut now = before.clone();
    let mut undo = Undo {
        types: before.clone(),
        type_names: pairs(&transaction, "SELECT name, becomes FROM type_names")?,
        topic_names: pairs(&transaction, "SELECT name, becomes FROM topic_names")?,
        ..Undo::default()
    };
    let says = match edit {
        Edit::Rename { key, name, covers } => {
            let at = position(&now, key)?;
            let name = checked_name(name, &now, Some(key))?;
            let covers = one_line(covers);
            let old = now[at].kind.name.clone();
            if name == old && (covers.is_empty() || covers == now[at].kind.covers) {
                return Err("Nothing was changed.".to_string());
            }
            if !covers.is_empty() {
                now[at].kind.covers = covers;
            }
            if name == old {
                format!("Changed what belongs in {name}")
            } else {
                now[at].kind.name = name.clone();
                now[at].came_from.push(old.clone());
                undo.by_hand = relabel_by_hand(&transaction, &old, &name)?;
                format!("Renamed {old} to {name}")
            }
        }
        Edit::Merge { key, into } => {
            if key == into {
                return Err("A type cannot be merged into itself.".to_string());
            }
            if key == UNSORTED {
                return Err("This is where images go that fit nothing, so it has to stay. You can rename it.".to_string());
            }
            let gone = now.remove(position(&now, key)?);
            let at = position(&now, into)?;
            if into != UNSORTED {
                now[at].kind.covers = format!("{}; {}", now[at].kind.covers, gone.kind.covers);
            }
            for row in &mut now {
                for other in &mut row.kind.before {
                    if other == key {
                        other.clone_from(into);
                    }
                }
                let own = row.kind.key.clone();
                row.kind.before.retain(|other| *other != own);
            }
            let target = now[at].kind.name.clone();
            transaction.execute("INSERT OR REPLACE INTO type_names VALUES (?1, ?2)", params![key, into]).map_err(failed)?;
            undo.by_hand = relabel_by_hand(&transaction, &gone.kind.name, &target)?;
            format!("Merged {} into {target}", gone.kind.name)
        }
        Edit::Add { name, covers, topic, from } => {
            let taken = undo.type_names.iter().cloned().collect();
            let key = insert(&mut now, &taken, name, covers, topic, from)?;
            let names: Vec<&str> = before.iter().filter(|row| from.contains(&row.kind.key)).map(|row| row.kind.name.as_str()).collect();
            let name = &now[position(&now, &key)?].kind.name;
            undo.added = Some(key.clone());
            match names.len() {
                0 => format!("Added {name}, for new images"),
                1..=3 => format!("Added {name}, taken from {}", names.join(", ")),
                many => format!("Added {name}, taken from {many} types"),
            }
        }
        Edit::Topic { name, becomes } => {
            let becomes = becomes.trim().to_lowercase();
            sorting::rename_topic(&transaction, name, &becomes)?;
            if becomes.is_empty() { format!("Dropped the topic {name}") } else { format!("Topic {name} is now {becomes}") }
        }
    };
    if now != before {
        write_rows(&transaction, &now)?;
    }
    transaction
        .execute("INSERT INTO type_edits (at, says, undo) VALUES (?1, ?2, ?3)", params![crate::now_iso(), says, serde_json::to_string(&undo).map_err(failed)?])
        .map_err(failed)?;
    let id = transaction.last_insert_rowid();
    for hash in &to_ask {
        transaction.execute("INSERT OR IGNORE INTO asked_again VALUES (?1, ?2)", params![id, hash]).map_err(failed)?;
    }
    finish(root, transaction)?;
    Ok(says)
}

/// Takes back the newest change that still holds. Returns what it was.
pub fn undo(root: &Path) -> Result<String, String> {
    let mut db = sorting::open(root)?;
    let transaction = history::write(&mut db)?;
    let last: Option<(i64, String, String)> = transaction
        .query_row("SELECT id, says, undo FROM type_edits WHERE undone_at IS NULL ORDER BY id DESC LIMIT 1", [], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))
        .optional()
        .map_err(failed)?;
    let (id, says, undo) = last.ok_or("There is nothing to undo.")?;
    let undo: Undo = serde_json::from_str(&undo).map_err(failed)?;
    let now = rows(&transaction)?;
    let mut back = undo.types.clone();
    // A viewer that has seen the list as it is now finds a name it does not know: it follows the name the
    // images are under at the moment.
    let merged: HashMap<String, String> = merged(&transaction)?;
    for row in &mut back {
        let key = merged.get(&row.kind.key).unwrap_or(&row.kind.key);
        if let Some(name) = now.iter().find(|other| other.kind.key == *key).map(|other| &other.kind.name) {
            if *name != row.kind.name && !row.came_from.contains(name) {
                row.came_from.push(name.clone());
            }
        }
    }
    write_rows(&transaction, &back)?;
    write_pairs(&transaction, "type_names", &undo.type_names)?;
    write_pairs(&transaction, "topic_names", &undo.topic_names)?;
    for (hash, name, by) in &undo.by_hand {
        let current: Option<(Option<String>, Option<String>)> = transaction
            .query_row("SELECT value, decided_by FROM labels WHERE hash = ?1 AND field = 'type'", [hash], |row| Ok((row.get(0)?, row.get(1)?)))
            .optional()
            .map_err(failed)?;
        // One the user has set to another type since then stays.
        let listed_now = |name: &str| now.iter().any(|row| row.kind.name == name) && back.iter().all(|row| row.kind.name != name);
        if let Some((Some(current), _)) = current {
            let merged_into = merged.iter().any(|(gone, into)| {
                undo.types.iter().any(|row| row.kind.key == *gone && row.kind.name == *name) && now.iter().any(|row| row.kind.key == *into && row.kind.name == current)
            });
            if listed_now(&current) || merged_into {
                relabel(&transaction, hash, &current, name, by)?;
            }
        }
    }
    // The ones above had the type when it was renamed. Whatever got the new name by hand since then follows too.
    for (renamed, before) in now.iter().filter_map(|row| Some((row, back.iter().find(|other| other.kind.key == row.kind.key)?))) {
        if renamed.kind.name != before.kind.name {
            relabel_by_hand(&transaction, &renamed.kind.name, &before.kind.name)?;
        }
    }
    if let Some(key) = &undo.added {
        transaction.execute("DELETE FROM asked_again WHERE edit = ?1", [id]).map_err(failed)?;
        transaction
            .execute(
                "UPDATE sorted SET (type, topic) = (SELECT b.type, b.topic FROM types_before b WHERE b.edit = ?1 AND b.hash = sorted.hash)
                 WHERE type = ?2 AND hash IN (SELECT hash FROM types_before WHERE edit = ?1)",
                params![id, key],
            )
            .map_err(failed)?;
        // Images that were new when they got the type have no earlier one: they are sorted from the start.
        transaction.execute("UPDATE sorted SET type = ?1, version = 0 WHERE type = ?2", params![UNSORTED, key]).map_err(failed)?;
        // One the user put there by hand has no type to go back to.
        let name = now.iter().find(|row| row.kind.key == *key).map(|row| row.kind.name.clone()).unwrap_or_default();
        let set_by_hand: Vec<(String, String)> = {
            let mut statement = transaction
                .prepare("SELECT hash, decided_by FROM labels WHERE field = 'type' AND value = ?1 AND decided_by IN ('hand', ?2)")
                .map_err(failed)?;
            let rows = statement.query_map([name.as_str(), history::BY_HAND], |row| Ok((row.get(0)?, row.get(1)?))).map_err(failed)?;
            rows.collect::<Result<_, _>>().map_err(failed)?
        };
        let unsorted = back.iter().find(|row| row.kind.key == UNSORTED).map_or_else(|| UNSORTED.to_string(), |row| row.kind.name.clone());
        for (hash, by) in set_by_hand {
            relabel(&transaction, &hash, &name, &unsorted, &by)?;
            transaction.execute("UPDATE labels SET decided_by = 'sort' WHERE hash = ?1 AND field = 'type'", [&hash]).map_err(failed)?;
        }
    }
    transaction.execute("UPDATE type_edits SET undone_at = ?1 WHERE id = ?2", params![crate::now_iso(), id]).map_err(failed)?;
    finish(root, transaction)?;
    Ok(says)
}

/// Commits, counts the change for the viewers, and brings the labels up to date.
fn finish(root: &Path, transaction: rusqlite::Transaction) -> Result<(), String> {
    history::labels_changed(&transaction)?;
    let in_use = sorting::in_use(&transaction);
    transaction.commit().map_err(failed)?;
    if in_use {
        sorting::use_answers(root)?;
    }
    Ok(())
}

/// One change as the panel lists it.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Made {
    pub at: String,
    pub says: String,
    pub undone: bool,
    /// Images it still has to ask about.
    pub asking: i64,
    /// Images it moved.
    pub moved: i64,
}

/// The newest changes, newest first.
pub fn made(db: &Connection) -> Result<Vec<Made>, String> {
    let mut statement = db
        .prepare(
            "SELECT at, says, undone_at IS NOT NULL, (SELECT COUNT(*) FROM asked_again WHERE edit = id),
                (SELECT COUNT(*) FROM types_before WHERE edit = id) FROM type_edits ORDER BY id DESC LIMIT 12",
        )
        .map_err(failed)?;
    let rows = statement
        .query_map([], |row| Ok(Made { at: row.get(0)?, says: row.get(1)?, undone: row.get(2)?, asking: row.get(3)?, moved: row.get(4)? }))
        .map_err(failed)?;
    rows.collect::<Result<_, _>>().map_err(failed)
}

/// What a new type would take, judged on some of the images.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Tried {
    pub asked: usize,
    pub of: usize,
    pub moved: Vec<String>,
}

/// Asks the model about a few of the images as if the type were there. Changes nothing. The same images every
/// time, so that two wordings can be compared.
pub fn try_type(root: &Path, server: &Server, name: &str, covers: &str, topic: &str, from: &[String]) -> Result<Tried, String> {
    if from.is_empty() {
        return Err("Pick at least one type to take images from.".to_string());
    }
    let db = sorting::open(root)?;
    let before = rows(&db)?;
    let mut now = before.clone();
    let key = insert(&mut now, &merged(&db)?, name, covers, topic, from)?;
    let all = images_of(root, &db, &before, from)?;
    let step = (all.len() as f64 / SAMPLE as f64).max(1.0);
    let sample: Vec<String> = (0..SAMPLE.min(all.len())).map(|at| all[(at as f64 * step) as usize].clone()).collect();
    let kind = now.into_iter().map(|row| row.kind).find(|kind| kind.key == key).ok_or("The type was not added.")?;
    let answers = Mutex::new(Vec::new());
    sorting::ask_whether(server, &kind, &sorting::questions(root, &db, &sample)?, &|| false, &|found| {
        answers.lock().map_err(failed)?.extend_from_slice(found);
        Ok(())
    })?;
    let answers = answers.into_inner().map_err(failed)?;
    Ok(Tried { asked: answers.len(), of: all.len(), moved: answers.into_iter().filter(|(_, fits)| *fits).map(|(hash, _)| hash).collect() })
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Library(std::path::PathBuf);

    impl Library {
        /// Images a and b are Gaming, c is Maps, d is Maps by the user's own hand.
        fn new(name: &str) -> Self {
            let root = std::env::temp_dir().join(format!("icat-types-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&root);
            std::fs::create_dir_all(&root).unwrap();
            let mut db = sorting::open(&root).unwrap();
            let answer = |kind: &str, topic: &str| Sorted { title: "T".into(), people: "none".into(), place: String::new(), kind: kind.into(), topic: topic.into() };
            let answers = [("a", "Gaming", "halo 3"), ("b", "Gaming", "gta 6"), ("c", "Maps", "borders"), ("d", "Gaming", "")];
            sorting::save(&mut db, "m", &answers.map(|(hash, kind, topic)| (hash.to_string(), answer(kind, topic)))).unwrap();
            history::note(&mut db, "type", "viewer", [("d", (Some("Maps".to_string()), Some("hand".to_string())), None)]).unwrap();
            sorting::use_answers(&root).unwrap();
            Self(root)
        }

        fn label(&self, hash: &str) -> String {
            let db = sorting::open(&self.0).unwrap();
            db.query_row("SELECT value FROM labels WHERE hash = ?1 AND field = 'type'", [hash], |row| row.get(0)).unwrap()
        }

        fn labels(&self) -> [String; 4] {
            ["a", "b", "c", "d"].map(|hash| self.label(hash))
        }

        fn names(&self) -> Vec<String> {
            sorting::types(&sorting::open(&self.0).unwrap()).unwrap().into_iter().map(|kind| kind.name).collect()
        }

        fn version(&self) -> i64 {
            let db = sorting::open(&self.0).unwrap();
            db.query_row("SELECT CAST(value AS INTEGER) FROM meta WHERE key = 'labels-version'", [], |row| row.get(0)).unwrap()
        }
    }

    impl Drop for Library {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn rename(key: &str, name: &str) -> Edit {
        Edit::Rename { key: key.into(), name: name.into(), covers: String::new() }
    }

    fn merge(key: &str, into: &str) -> Edit {
        Edit::Merge { key: key.into(), into: into.into() }
    }

    #[test]
    fn a_rename_reaches_every_label_and_is_undone() {
        let library = Library::new("rename");
        let (names, version) = (library.names(), library.version());
        apply(&library.0, &rename("Maps", "Maps & Globes")).unwrap();
        assert_eq!(library.labels(), ["Gaming", "Gaming", "Maps & Globes", "Maps & Globes"], "the one set by hand follows");
        assert!(library.version() > version);
        // The key stays, so it is renamed again by it, and the rules that name it go on working.
        apply(&library.0, &rename("Maps", "Cartography")).unwrap();
        assert_eq!(library.label("c"), "Cartography");
        assert_eq!(undo(&library.0).unwrap(), "Renamed Maps & Globes to Cartography");
        assert_eq!(library.label("d"), "Maps & Globes");
        undo(&library.0).unwrap();
        assert_eq!((library.labels(), library.names()), (["Gaming", "Gaming", "Maps", "Maps"].map(String::from), names));
        assert!(undo(&library.0).is_err());
    }

    #[test]
    fn a_label_set_by_hand_after_a_rename_follows_when_it_is_undone() {
        let library = Library::new("rename-then-hand");
        apply(&library.0, &rename("Maps", "Atlas")).unwrap();
        history::set_by_person(&mut sorting::open(&library.0).unwrap(), "type", "Atlas", &["a".to_string()]).unwrap();
        undo(&library.0).unwrap();
        assert_eq!(library.labels(), ["Maps", "Gaming", "Maps", "Maps"]);
        let by: String = sorting::open(&library.0).unwrap().query_row("SELECT decided_by FROM labels WHERE hash = 'a' AND field = 'type'", [], |row| row.get(0)).unwrap();
        assert_eq!(by, "hand");
    }

    #[test]
    fn a_name_is_used_once_and_never_empty() {
        let library = Library::new("names");
        for name in ["", "  ", "gaming", "Not sorted yet", &"x".repeat(41)] {
            assert!(apply(&library.0, &rename("Maps", name)).is_err(), "{name}");
        }
        assert!(apply(&library.0, &rename("Maps", "maps")).is_ok(), "its own name in other letters");
    }

    #[test]
    fn a_merge_moves_the_images_keeps_the_answers_and_is_undone() {
        let library = Library::new("merge");
        assert!(apply(&library.0, &merge(UNSORTED, "Maps")).is_err());
        assert!(apply(&library.0, &merge("Maps", "Maps")).is_err());
        apply(&library.0, &merge("Maps", "Gaming")).unwrap();
        assert_eq!(library.labels(), ["Gaming"; 4]);
        assert!(!library.names().contains(&"Maps".to_string()));
        assert_eq!(sorting::of(&library.0, &["c".to_string()]).unwrap()["c"].kind, "Maps");
        // The model is told that the type now covers both.
        let covers = |library: &Library| sorting::types(&sorting::open(&library.0).unwrap()).unwrap().into_iter().find(|kind| kind.key == "Gaming").unwrap().covers;
        assert!(covers(&library).contains("; "));
        undo(&library.0).unwrap();
        assert_eq!(library.labels(), ["Gaming", "Gaming", "Maps", "Maps"]);
        assert!(!covers(&library).contains("; "));
    }

    #[test]
    fn a_new_type_asks_about_the_images_it_is_taken_from_and_is_undone() {
        let library = Library::new("add");
        let shooters = Edit::Add { name: "Shooters".into(), covers: "a first-person shooter".into(), topic: String::new(), from: vec!["Gaming".into()] };
        apply(&library.0, &shooters).unwrap();
        let at = |name: &str| library.names().iter().position(|other| other == name).unwrap();
        assert_eq!(at("Shooters"), at("Gaming") + 1);
        let mut db = sorting::open(&library.0).unwrap();
        // The user's own choice is not asked about.
        let (edit, key, hashes) = waiting(&db).unwrap().remove(0);
        assert_eq!((key.as_str(), hashes), ("Shooters", vec!["a".to_string(), "b".to_string()]));
        let before = sorting::of(&library.0, &["a".to_string()]).unwrap()["a"].clone();
        remember(&db, edit, "a", &before).unwrap();
        let answer = Sorted { kind: key, ..before };
        sorting::save(&mut db, "m", &[("a".to_string(), answer.clone()), ("new".to_string(), answer)]).unwrap();
        answered(&mut db, edit, &["a".to_string()]).unwrap();
        sorting::use_answers(&library.0).unwrap();
        assert_eq!((library.label("a").as_str(), library.label("new").as_str()), ("Shooters", "Shooters"));
        assert_eq!((made(&db).unwrap()[0].asking, made(&db).unwrap()[0].moved), (1, 1));
        undo(&library.0).unwrap();
        assert_eq!(library.labels(), ["Gaming", "Gaming", "Maps", "Maps"]);
        assert_eq!(library.label("new"), UNSORTED);
        assert!(waiting(&db).unwrap().is_empty() && !library.names().contains(&"Shooters".to_string()));
    }

    #[test]
    fn the_model_is_told_that_a_split_off_type_goes_first() {
        let library = Library::new("first");
        let told = |library: &Library| sorting::instructions(&sorting::types(&sorting::open(&library.0).unwrap()).unwrap());
        apply(&library.0, &Edit::Add { name: "Shooters".into(), covers: "a shooter".into(), topic: String::new(), from: vec!["Gaming".into()] }).unwrap();
        assert!(told(&library).contains("goes here, not under Gaming") && told(&library).contains("Never for what fits Shooters"));
        apply(&library.0, &rename("Gaming", "Games")).unwrap();
        assert!(told(&library).contains("goes here, not under Games"));
        apply(&library.0, &merge("Shooters", "Gaming")).unwrap();
        assert!(!told(&library).contains("Never for what fits"));
    }

    #[test]
    fn a_viewer_can_follow_a_type_under_its_new_name() {
        let library = Library::new("follow");
        let came_from = |library: &Library, key: &str| rows(&sorting::open(&library.0).unwrap()).unwrap().into_iter().find(|row| row.kind.key == key).unwrap().came_from;
        apply(&library.0, &rename("Maps", "Atlas")).unwrap();
        assert_eq!(came_from(&library, "Maps"), ["Maps"]);
        undo(&library.0).unwrap();
        assert_eq!(came_from(&library, "Maps"), ["Atlas"]);
        apply(&library.0, &merge("Maps", "Gaming")).unwrap();
        undo(&library.0).unwrap();
        assert!(came_from(&library, "Maps").contains(&"Gaming".to_string()));
    }

    #[test]
    fn a_topic_is_renamed_and_put_back() {
        let library = Library::new("topic");
        let topic = || sorting::settled(&library.0).unwrap().answers["a"].topic.clone();
        apply(&library.0, &Edit::Topic { name: "halo 3".into(), becomes: "Halo".into() }).unwrap();
        assert_eq!(topic(), "halo");
        undo(&library.0).unwrap();
        assert_eq!(topic(), "halo 3");
    }
}
