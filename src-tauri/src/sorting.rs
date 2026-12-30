//! The second step of analysis: a title, a type, a topic, a place and the part people play, worked out by the
//! language model from the text the first step (Describe) stored. No picture is looked at, so a new type or a
//! better wording costs hours for the whole library instead of days.
//!
//! **It never decides an NSFW level.** Measured 2026-12-25: from text alone the model called 5 of 40 explicit
//! images safe. Levels come from Describe.
//!
//! - *Type* is one of a fixed list (`types` table, first filled from `sort_types.json`).
//! - *Topic* is open, but reused: each image is shown the closest topics already in use. Without that, 1,500
//!   images got 701 topics; with it, 600 got 62. A topic that only repeats its type is dropped.
//! - All screenshots of one video share the topic most of them got.
//!
//! Answers are kept in `sorted`, beside the labels but not in force, until the user says to use them. A
//! replaced answer goes to `old_answers` like any other.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::nsfw::Face;
use crate::{history, type_edits};

/// Raised when the wording or the rules change enough that every image should be asked again.
pub const VERSION: u32 = 1;
const PROMPT: &str = include_str!("sort_prompt.txt");
const FIRST_TYPES: &str = include_str!("sort_types.json");
const BATCH: usize = 8;
/// LM Studio answers four requests side by side.
const WORKERS: usize = 4;
const DESCRIPTION_CHARS: usize = 1300;
const CLOSEST_TOPICS: usize = 8;
const PEOPLE: [&str; 4] = ["none", "background", "active", "in_focus"];
pub const FIELDS: [&str; 5] = ["type", "topic", "title", "place", "people"];
/// The face of the most prominent person, as a share of the picture's height in percent.
pub const FACE: &str = "face";
/// "yes" where a commentator is shown in a small frame of their own.
pub const STREAMER: &str = "streamer";

fn failed(error: impl std::fmt::Display) -> String {
    format!("Sorting: {error}")
}

// -------------------------------------------------------------------------------------------
// The store
// -------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Type {
    /// What it was first called: the stored answers and the rules here go by it (see `type_edits`).
    #[serde(default)]
    pub key: String,
    /// What it is called now: in labels, in viewers and for the model.
    #[serde(default)]
    pub name: String,
    pub covers: String,
    /// What a topic says for an image of this type.
    pub topic: String,
    /// Keys of the types it was split off. What fits both belongs here: without that said, the model gave
    /// half of the Battlefield pictures to either (2026-12-25).
    #[serde(default)]
    pub before: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Sorted {
    pub title: String,
    pub people: String,
    pub place: String,
    #[serde(rename = "type")]
    pub kind: String,
    pub topic: String,
}

pub fn open(root: &Path) -> Result<Connection, String> {
    let db = history::open(root)?;
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS types (
            name TEXT PRIMARY KEY, covers TEXT NOT NULL, topic TEXT NOT NULL, place_in_list INTEGER NOT NULL
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS sorted (
            hash TEXT PRIMARY KEY, version INTEGER NOT NULL, model TEXT NOT NULL, at TEXT NOT NULL,
            title TEXT NOT NULL, people TEXT NOT NULL, place TEXT NOT NULL, type TEXT NOT NULL, topic TEXT NOT NULL
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS faces (hash TEXT PRIMARY KEY, height REAL NOT NULL, x REAL, y REAL, w REAL, h REAL, sure REAL) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS all_faces (hash TEXT PRIMARY KEY, faces TEXT NOT NULL) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS closer_faces (hash TEXT PRIMARY KEY, faces TEXT NOT NULL) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS topic_names (name TEXT PRIMARY KEY, becomes TEXT NOT NULL) WITHOUT ROWID;",
    )
    .map_err(failed)?;
    if db.query_row("SELECT NOT EXISTS (SELECT 1 FROM types)", [], |row| row.get(0)).map_err(failed)? {
        for (at, kind) in first_types().into_iter().enumerate() {
            db.execute(
                "INSERT INTO types (name, covers, topic, place_in_list) VALUES (?1, ?2, ?3, ?4)",
                params![kind.name, kind.covers, kind.topic, at as i64],
            )
            .map_err(failed)?;
        }
    }
    type_edits::prepare(&db)?;
    Ok(db)
}

/// The list this app starts a library with, in its order (`serde_json` would sort it).
fn first_types() -> Vec<Type> {
    let all: HashMap<String, Type> = serde_json::from_str(FIRST_TYPES).expect("sort_types.json");
    let mut types: Vec<Type> = all.into_iter().map(|(name, kind)| Type { key: name.clone(), name, ..kind }).collect();
    types.sort_by_key(|kind| FIRST_TYPES.find(&format!("\"{}\"", kind.name)));
    types
}

pub fn types(db: &Connection) -> Result<Vec<Type>, String> {
    let mut statement = db.prepare("SELECT key, name, covers, topic, goes_before FROM types ORDER BY place_in_list, name").map_err(failed)?;
    let rows = statement
        .query_map([], |row| {
            let before = row.get::<_, Option<String>>(4)?.and_then(|list| serde_json::from_str(&list).ok()).unwrap_or_default();
            Ok(Type { key: row.get(0)?, name: row.get(1)?, covers: row.get(2)?, topic: row.get(3)?, before })
        })
        .map_err(failed)?;
    rows.collect::<Result<_, _>>().map_err(failed)
}

fn all_sorted(db: &Connection) -> Result<HashMap<String, Sorted>, String> {
    let mut statement = db.prepare("SELECT hash, title, people, place, type, topic FROM sorted").map_err(failed)?;
    let rows = statement
        .query_map([], |row| {
            Ok((
                row.get(0)?,
                Sorted { title: row.get(1)?, people: row.get(2)?, place: row.get(3)?, kind: row.get(4)?, topic: row.get(5)? },
            ))
        })
        .map_err(failed)?;
    rows.collect::<Result<_, _>>().map_err(failed)
}

/// The answers of these images, as they were given.
pub fn of(root: &Path, hashes: &[String]) -> Result<HashMap<String, Sorted>, String> {
    answers_of(&open(root)?, hashes)
}

fn answers_of(db: &Connection, hashes: &[String]) -> Result<HashMap<String, Sorted>, String> {
    let mut statement = db.prepare("SELECT title, people, place, type, topic FROM sorted WHERE hash = ?1").map_err(failed)?;
    let mut found = HashMap::new();
    for hash in hashes {
        let answer = statement
            .query_row([hash], |row| Ok(Sorted { title: row.get(0)?, people: row.get(1)?, place: row.get(2)?, kind: row.get(3)?, topic: row.get(4)? }))
            .optional()
            .map_err(failed)?;
        if let Some(answer) = answer {
            found.insert(hash.clone(), answer);
        }
    }
    Ok(found)
}

fn topic_names(db: &Connection) -> Result<HashMap<String, String>, String> {
    let mut statement = db.prepare("SELECT name, becomes FROM topic_names").map_err(failed)?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?))).map_err(failed)?;
    rows.collect::<Result<_, _>>().map_err(failed)
}

/// Saves answers, copying each one they replace into the history first.
pub fn save(db: &mut Connection, model: &str, answers: &[(String, Sorted)]) -> Result<(), String> {
    let at = crate::now_iso();
    let transaction = db.transaction().map_err(failed)?;
    for (hash, answer) in answers {
        transaction
            .execute(
                "INSERT INTO old_answers (replaced_at, hash, answer)
                 SELECT ?1, hash, json_object('step', 'sort', 'model', model, 'version', version, 'at', at, 'title', title,
                    'people', people, 'place', place, 'type', type, 'topic', topic) FROM sorted WHERE hash = ?2",
                params![at, hash],
            )
            .map_err(failed)?;
        transaction
            .execute(
                "INSERT OR REPLACE INTO sorted VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
                params![hash, VERSION, model, at, answer.title, answer.people, answer.place, answer.kind, answer.topic],
            )
            .map_err(failed)?;
    }
    transaction.commit().map_err(failed)
}

// -------------------------------------------------------------------------------------------
// Topics in use
// -------------------------------------------------------------------------------------------

const COMMON: &[&str] = &[
    "the", "and", "with", "for", "from", "that", "this", "are", "was", "her", "his", "its", "into", "over", "under", "youtube", "video",
    "screenshot", "image", "window", "browser", "shows", "showing", "displayed", "visible", "text", "title", "page", "left", "right", "top",
    "bottom", "background", "dark", "mode", "player", "premium",
];

fn words(text: &str) -> impl Iterator<Item = String> + '_ {
    text.split(|c: char| !(c.is_alphanumeric() || c == '\'' || c == '-' || c == '_'))
        .filter(|word| word.chars().count() > 2 && word.chars().next().is_some_and(char::is_alphabetic))
        .map(str::to_lowercase)
        .filter(|word| !COMMON.contains(&word.as_str()))
}

/// What the text of one image says, for finding the topics closest to it.
struct Source {
    text: String,
    words: HashMap<String, u32>,
}

#[derive(Default)]
struct Topics {
    words: HashMap<String, (u32, HashMap<String, u32>)>,
    /// How many topics use a word.
    spread: HashMap<String, u32>,
}

impl Topics {
    fn add(&mut self, topic: &str, source: &Source) {
        let (count, bag) = self.words.entry(topic.to_string()).or_default();
        *count += 1;
        for word in source.words.keys().cloned().chain(words(topic)).collect::<HashSet<_>>() {
            let seen = bag.entry(word.clone()).or_insert(0);
            if *seen == 0 {
                *self.spread.entry(word).or_insert(0) += 1;
            }
            *seen += 1;
        }
    }

    fn closest(&self, source: &Source) -> Vec<String> {
        let total = self.words.len() as f64 + 1.0;
        let mut scored: Vec<(f64, &str)> = self
            .words
            .iter()
            .map(|(topic, (count, bag))| {
                let shared: f64 = source
                    .words
                    .iter()
                    .filter_map(|(word, times)| {
                        let seen = *bag.get(word)? as f64;
                        let rare = (total / self.spread[word] as f64).ln();
                        Some((*times).min(3) as f64 * (seen / *count as f64 * 2.0).min(1.0) * rare * rare)
                    })
                    .sum();
                let named = words(topic).filter(|word| source.words.contains_key(word)).count() as f64 * 6.0;
                ((shared + named) / (3.0 + (bag.len() as f64).sqrt()).sqrt(), topic.as_str())
            })
            .filter(|(score, _)| *score > 0.0)
            .collect();
        scored.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(b.1)));
        scored.into_iter().take(CLOSEST_TOPICS).map(|(_, topic)| topic.to_string()).collect()
    }
}

// -------------------------------------------------------------------------------------------
// Rules over the answers
// -------------------------------------------------------------------------------------------

fn plain(text: &str) -> String {
    text.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// Topics that say no more than the type they are under.
fn repeats(kind: &str, topic: &str) -> bool {
    let same: &[&str] = match kind {
        "AI Chats" => &["ai chat", "chatgpt", "chatbot", "artificial intelligence", "ai", "ai conversation"],
        "K-pop" => &["kpop", "music", "music video", "music videos", "korean pop"],
        "Gaming" => &["video games", "video game", "games", "gameplay"],
        "Music" => &["music video", "music videos", "concert", "concerts"],
        "Film & TV" => &["film", "films", "movie", "movies", "tv"],
        "Driving & Rail" => &["driving", "car drive", "road trip", "road trips", "driving videos"],
        "Places & Nature" => &["travel", "nature", "places"],
        "Machines & Construction" => &["heavy machinery", "machines", "construction"],
        "Military" => &["soldiers"],
        "Video Feeds" => &["mixed feed", "youtube", "youtube homepage", "video feed", "video recommendations"],
        "Maps" => &["google maps", "street view", "satellite view", "map"],
        "People" => &["person", "portrait"],
        "3D & Art" => &["3d models", "3d model", "art", "animation"],
        "Software & Coding" => &["software", "desktop", "coding"],
        "Web & Search" => &["web page", "google search"],
        "News & Talks" => &["news", "podcast", "interview"],
        _ => &[],
    };
    let topic = plain(topic);
    topic == plain(kind) || same.iter().any(|same| plain(same) == topic) || matches!(topic.as_str(), "empty" | "none" | "unknown" | "adultcontent" | "nsfw")
}

/// Follows a topic through the merges to the name it goes by now.
fn current_name(topic: &str, names: &HashMap<String, String>) -> String {
    let mut topic = topic.to_string();
    // As many steps as there are names at most, so two that point at each other end somewhere.
    for _ in 0..names.len() {
        match names.get(&topic) {
            Some(better) if *better != topic => topic = better.clone(),
            _ => break,
        }
    }
    topic
}

/// Lets `from` go by the name `into` everywhere, from now on and in what is already sorted. An empty `into`
/// drops the topic; `into` = `from` takes a merge back. The answers themselves are never rewritten.
pub fn rename_topic(db: &Connection, from: &str, into: &str) -> Result<(), String> {
    let (from, into) = (from.trim().to_lowercase(), into.trim().to_lowercase());
    if from.is_empty() {
        return Err("Which topic?".to_string());
    }
    if from == into {
        return db.execute("DELETE FROM topic_names WHERE name = ?1", [from]).map(|_| ()).map_err(failed);
    }
    // Anywhere on the way, not only at its end: `from` may go by another name itself.
    let names = topic_names(db)?;
    let mut next = Some(&into);
    for _ in 0..=names.len() {
        if next == Some(&from) {
            return Err(format!("\"{into}\" already goes by \"{from}\"."));
        }
        next = next.and_then(|name| names.get(name));
    }
    db.execute("INSERT OR REPLACE INTO topic_names VALUES (?1, ?2)", params![from, into]).map(|_| ()).map_err(failed)
}

/// Cleans one answer: known names for a topic, nothing that repeats the type or is a place.
fn tidy(mut answer: Sorted, names: &HashMap<String, String>, countries: &HashSet<String>) -> Sorted {
    let topic = current_name(&answer.topic.trim().trim_matches('"').to_lowercase(), names);
    // North Korea and the like are subjects as well as places, but only where somebody discusses them.
    let is_place = countries.contains(&plain(&topic)) && !matches!(answer.kind.as_str(), "News & Talks" | "AI Chats" | "Social & Comments");
    answer.topic = if repeats(&answer.kind, &topic) || is_place { String::new() } else { topic };
    answer.title = answer.title.trim().trim_end_matches('.').to_string();
    answer.place = answer.place.trim().to_string();
    if matches!(plain(&answer.place).as_str(), "empty" | "none" | "unknown" | "na") {
        answer.place.clear();
    }
    answer
}

/// Gives every frame of a video the topic most of its frames have, where one clearly leads.
fn share_by_video(answers: &mut HashMap<String, Sorted>, video_of: &HashMap<String, String>) -> usize {
    let mut votes: HashMap<&str, BTreeMap<&str, usize>> = HashMap::new();
    for (hash, video) in video_of {
        if let Some(answer) = answers.get(hash) {
            *votes.entry(video).or_default().entry(&answer.topic).or_insert(0) += 1;
        }
    }
    let leading: HashMap<String, String> = votes
        .into_iter()
        .filter_map(|(video, topics)| {
            let total: usize = topics.values().sum();
            let (topic, count) = topics.into_iter().max_by_key(|(topic, count)| (*count, !topic.is_empty()))?;
            (total >= 3 && count * 2 > total).then(|| (video.to_string(), topic.to_string()))
        })
        .collect();
    let mut changed = 0;
    for (hash, video) in video_of {
        if let (Some(answer), Some(topic)) = (answers.get_mut(hash), leading.get(video)) {
            if answer.topic != *topic && !repeats(&answer.kind, topic) {
                answer.topic = topic.clone();
                changed += 1;
            }
        }
    }
    changed
}

// -------------------------------------------------------------------------------------------
// Asking
// -------------------------------------------------------------------------------------------

pub fn instructions(types: &[Type]) -> String {
    let split_off = |kind: &Type| -> Vec<&str> { types.iter().filter(|other| kind.before.contains(&other.key)).map(|other| other.name.as_str()).collect() };
    let list: Vec<String> = types
        .iter()
        .map(|kind| {
            let better: Vec<&str> = types.iter().filter(|other| other.before.contains(&kind.key)).map(|other| other.name.as_str()).collect();
            let not_here = if better.is_empty() { String::new() } else { format!(". Never for what fits {}: use that instead", better.join(" or ")) };
            let first = match split_off(kind).as_slice() {
                [] => String::new(),
                names => format!(". Whatever fits here goes here, not under {}", names.join(" or ")),
            };
            format!(" - {}: {}{first}{not_here}. Topic: {}", kind.name, kind.covers, kind.topic)
        })
        .collect();
    PROMPT.replace("\r\n", "\n").trim().replace("@types@", &list.join("\n"))
}

/// The answer's format as text: the model answers in schema order, and `serde_json` would sort the fields.
fn answer_format(types: &[Type], count: usize) -> String {
    let names = serde_json::to_string(&types.iter().map(|kind| kind.name.as_str()).collect::<Vec<_>>()).unwrap_or_default();
    let people = serde_json::to_string(&PEOPLE).unwrap_or_default();
    format!(
        r#"{{"type":"json_schema","json_schema":{{"name":"sorted","strict":true,"schema":{{"type":"object","properties":{{"items":{{"type":"array","minItems":{count},"maxItems":{count},"items":{{"type":"object","properties":{{"n":{{"type":"integer"}},"title":{{"type":"string"}},"people":{{"type":"string","enum":{people}}},"place":{{"type":"string"}},"type":{{"type":"string","enum":{names}}},"topic":{{"type":"string"}}}},"required":["n","title","people","place","type","topic"],"additionalProperties":false}}}}}},"required":["items"],"additionalProperties":false}}}}}}"#
    )
}

pub struct Server {
    pub endpoint: String,
    pub model: String,
    pub api_key: Option<String>,
}

fn ask(agent: &ureq::Agent, server: &Server, instructions: &str, types: &[Type], items: &[(&str, Vec<String>)]) -> Result<Vec<Option<Sorted>>, String> {
    #[derive(Deserialize)]
    struct Item {
        n: usize,
        #[serde(flatten)]
        answer: Sorted,
    }
    #[derive(Deserialize)]
    struct Answer {
        items: Vec<Item>,
    }
    let question: Vec<String> = items
        .iter()
        .enumerate()
        .map(|(at, (text, topics))| {
            format!("{}. {text}\nTopics in use: {}", at + 1, if topics.is_empty() { "-".to_string() } else { topics.join(", ") })
        })
        .collect();
    let content = crate::vision::chat_json(
        agent,
        &server.endpoint,
        &server.model,
        server.api_key.as_deref(),
        instructions,
        &question.join("\n\n"),
        &answer_format(types, items.len()),
        180 * items.len() as u32 + 200,
    )?;
    let answer: Answer = serde_json::from_str(&content).map_err(failed)?;
    let mut found: Vec<Option<Sorted>> = vec![None; items.len()];
    for mut item in answer.items {
        item.answer.kind = types.iter().find(|kind| kind.name == item.answer.kind).map_or(type_edits::UNSORTED, |kind| &kind.key).to_string();
        if item.n >= 1 && item.n <= items.len() && !item.answer.title.trim().is_empty() {
            found[item.n - 1] = Some(item.answer);
        }
    }
    Ok(found)
}

#[derive(Debug, Default, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Outcome {
    pub waiting: usize,
    pub sorted: usize,
    pub failed: usize,
    pub stopped: Option<String>,
}

/// Images with a description and no answer of this version, newest pictures first. `wanted` is the library.
fn sources(root: &Path, db: &Connection, wanted: &HashMap<String, u64>) -> Result<(HashMap<String, Source>, Vec<String>), String> {
    let done: HashSet<String> = {
        let mut statement = db.prepare("SELECT hash FROM sorted WHERE version >= ?1").map_err(failed)?;
        let rows = statement.query_map([VERSION], |row| row.get(0)).map_err(failed)?;
        rows.collect::<Result<_, _>>().map_err(failed)?
    };
    let mut sources = HashMap::new();
    for (hash, record) in crate::records::all(root)? {
        if !wanted.contains_key(&hash) {
            continue;
        }
        let or_dash = |text: &str| if text.trim().is_empty() { "-".to_string() } else { text.trim().to_string() };
        let short: String = record.description.chars().take(DESCRIPTION_CHARS).collect();
        let mut bag: HashMap<String, u32> = HashMap::new();
        let opening: String = record.description.chars().take(900).collect();
        for word in words(&record.title).chain(words(&record.title)).chain(words(&record.tags.join(" "))).chain(words(&opening)) {
            *bag.entry(word).or_insert(0) += 1;
        }
        let text = format!("Window title: {}. Site: {}. {short}", or_dash(&record.title), or_dash(&record.app_or_site));
        sources.insert(hash, Source { text, words: bag });
    }
    let mut waiting: Vec<String> = sources.keys().filter(|hash| !done.contains(*hash)).cloned().collect();
    waiting.sort_by(|a, b| wanted[b].cmp(&wanted[a]).then_with(|| a.cmp(b)));
    Ok((sources, waiting))
}

/// What a question about one image says: what it was given before, then its description.
fn question(before: Option<&Sorted>, source: &Source) -> String {
    let known = before.map_or_else(String::new, |answer| {
        let topic = if answer.topic.is_empty() { "-" } else { &answer.topic };
        format!("Title: {}. Topic: {topic}. ", answer.title)
    });
    format!("{known}{}", source.text)
}

/// The images among `hashes` that have a description, each with the question about it.
pub fn questions(root: &Path, db: &Connection, hashes: &[String]) -> Result<Vec<(String, String)>, String> {
    let wanted = hashes.iter().map(|hash| (hash.clone(), 0)).collect();
    let (sources, _) = sources(root, db, &wanted)?;
    let answers = all_sorted(db)?;
    Ok(hashes.iter().filter_map(|hash| Some((hash.clone(), question(answers.get(hash), sources.get(hash)?)))).collect())
}

/// Asks of each image whether it belongs in one type. A narrow question: shown the whole list of types again,
/// the model left half of the Battlefield pictures in "Gaming", which fits them as well (2026-12-25).
fn fits(agent: &ureq::Agent, server: &Server, kind: &Type, items: &[(String, String)]) -> Result<Vec<(String, bool)>, String> {
    #[derive(Deserialize)]
    struct Item {
        n: usize,
        fits: bool,
    }
    #[derive(Deserialize)]
    struct Answer {
        items: Vec<Item>,
    }
    let instructions = format!(
        "Each numbered item describes one screenshot: its title, its topic, the window title and a description. Someone is making a \
         new group for their screenshots and wants every one in it that belongs there.\n\nThe group \"{}\": {}.\n\n\
         For each item say whether it belongs in the group (fits: true or false). It is true whenever the screenshot mainly shows \
         something the group is for, also when it would fit elsewhere as well. Go by what you know about the names in the title and \
         topic. False when it is about something else, or only mentions it in passing.",
        kind.name, kind.covers
    );
    let count = items.len();
    let format = format!(
        r#"{{"type":"json_schema","json_schema":{{"name":"fits","strict":true,"schema":{{"type":"object","properties":{{"items":{{"type":"array","minItems":{count},"maxItems":{count},"items":{{"type":"object","properties":{{"n":{{"type":"integer"}},"fits":{{"type":"boolean"}}}},"required":["n","fits"],"additionalProperties":false}}}}}},"required":["items"],"additionalProperties":false}}}}}}"#
    );
    let asked: Vec<String> = items.iter().enumerate().map(|(at, (_, text))| format!("{}. {text}", at + 1)).collect();
    let content = crate::vision::chat_json(
        agent,
        &server.endpoint,
        &server.model,
        server.api_key.as_deref(),
        &instructions,
        &asked.join("\n\n"),
        &format,
        20 * count as u32 + 100,
    )?;
    let answer: Answer = serde_json::from_str(&content).map_err(failed)?;
    let found: HashMap<usize, bool> = answer.items.into_iter().map(|item| (item.n, item.fits)).collect();
    Ok(items.iter().enumerate().filter_map(|(at, (hash, _))| Some((hash.clone(), *found.get(&(at + 1))?))).collect())
}

/// Asks about all of them, four requests at a time, and hands over each answer as it comes.
pub fn ask_whether(
    server: &Server,
    kind: &Type,
    items: &[(String, String)],
    cancelled: &(dyn Fn() -> bool + Sync),
    answered: &(dyn Fn(&[(String, bool)]) -> Result<(), String> + Sync),
) -> Result<(), String> {
    if items.is_empty() {
        return Ok(());
    }
    if let Some(held) = crate::llm_brake::held() {
        if let crate::llm_brake::Waited::Held(held) = crate::llm_brake::wait_out(held, &|| cancelled(), &|_| {}) {
            return Err(held.message);
        }
    }
    let agent = crate::vision::build_agent();
    crate::vision::warm_model(&agent, &server.endpoint, &server.model, server.api_key.as_deref())?;
    let batches: Vec<&[(String, String)]> = items.chunks(BATCH).collect();
    let next = AtomicUsize::new(0);
    let trouble: Mutex<Option<String>> = Mutex::new(None);
    std::thread::scope(|scope| {
        for _ in 0..WORKERS {
            scope.spawn(|| {
                while !cancelled() && trouble.lock().is_ok_and(|trouble| trouble.is_none()) {
                    if let Some(held) = crate::llm_brake::held() {
                        if let crate::llm_brake::Waited::Held(held) = crate::llm_brake::wait_out(held, &|| cancelled(), &|_| {}) {
                            if let Ok(mut trouble) = trouble.lock() {
                                *trouble = Some(held.message);
                            }
                            return;
                        }
                    }
                    let Some(batch) = batches.get(next.fetch_add(1, Ordering::SeqCst)) else { return };
                    let answer = fits(&agent, server, kind, batch).or_else(|_| {
                        std::thread::sleep(std::time::Duration::from_secs(2));
                        fits(&agent, server, kind, batch)
                    });
                    if let Err(error) = answer.and_then(|answers| answered(&answers)) {
                        if let Ok(mut trouble) = trouble.lock() {
                            *trouble = Some(error);
                        }
                    }
                }
            });
        }
    });
    trouble.into_inner().map_err(failed)?.map_or(Ok(()), Err)
}

/// Moves the images that belong in the new type `key`, and notes what each was for undoing it. That is read here,
/// not taken from when the run began: another new type may have got the image since.
fn take(db: &mut Connection, model: &str, edit: i64, key: &str, answers: &[(String, bool)]) -> Result<(), String> {
    let fitting: Vec<String> = answers.iter().filter(|(_, fits)| *fits).map(|(hash, _)| hash.clone()).collect();
    let mut moving = Vec::new();
    for (hash, before) in answers_of(db, &fitting)?.into_iter().filter(|(_, answer)| answer.kind != key) {
        type_edits::remember(db, edit, &hash, &before)?;
        moving.push((hash, Sorted { kind: key.to_string(), ..before }));
    }
    save(db, model, &moving)?;
    type_edits::answered(db, edit, &answers.iter().map(|(hash, _)| hash.clone()).collect::<Vec<_>>())
}

/// Goes through the images that wait for a new type: each moves there or keeps the answer it had. Returns how
/// many were asked about.
fn ask_again(
    db: &Mutex<Connection>,
    server: &Server,
    types: &[Type],
    sources: &HashMap<String, Source>,
    cancelled: &(dyn Fn() -> bool + Sync),
    progress: &(dyn Fn(usize) + Sync),
) -> Result<usize, String> {
    let locked = || db.lock().map_err(failed);
    let (waiting, before) = {
        let db = locked()?;
        (type_edits::waiting(&db)?, all_sorted(&db)?)
    };
    let done = AtomicUsize::new(0);
    for (edit, key, hashes) in waiting {
        let kind = types.iter().find(|kind| kind.key == key);
        let (ask, skip): (Vec<String>, Vec<String>) =
            hashes.into_iter().partition(|hash| kind.is_some() && sources.contains_key(hash) && before.get(hash).is_some_and(|answer| answer.kind != key));
        type_edits::answered(&mut *locked()?, edit, &skip)?;
        let Some(kind) = kind else { continue };
        let items: Vec<(String, String)> = ask.into_iter().map(|hash| (question(before.get(&hash), &sources[&hash]), hash)).map(|(text, hash)| (hash, text)).collect();
        ask_whether(server, kind, &items, cancelled, &|answers| {
            take(&mut *locked()?, &server.model, edit, &key, answers)?;
            progress(done.fetch_add(answers.len(), Ordering::SeqCst) + answers.len());
            Ok(())
        })?;
    }
    Ok(done.into_inner())
}

/// How many images `run` would sort. Cheap: no text is read.
pub fn waiting(root: &Path, wanted: &HashMap<String, u64>) -> Result<usize, String> {
    let db = open(root)?;
    let mut statement = db.prepare("SELECT hash FROM sorted WHERE version >= ?1").map_err(failed)?;
    let rows = statement.query_map([VERSION], |row| row.get(0)).map_err(failed)?;
    let done: HashSet<String> = rows.collect::<Result<_, _>>().map_err(failed)?;
    let again: HashSet<String> = type_edits::waiting(&db)?.into_iter().flat_map(|(_, _, hashes)| hashes).collect();
    Ok(crate::records::described(root).iter().filter(|(hash, _)| wanted.contains_key(hash) && (!done.contains(hash) || again.contains(hash))).count())
}

/// Sorts what is waiting, `limit` images at most (0 = all). Each request is saved as it comes back, so a run
/// that is stopped goes on where it was.
pub fn run(
    root: &Path,
    wanted: &HashMap<String, u64>,
    server: &Server,
    limit: usize,
    // Topics to begin with, by an image that has each: names a person has looked at beat the first the model
    // happens to choose.
    begin_with: &HashMap<String, String>,
    cancelled: &(dyn Fn() -> bool + Sync),
    progress: &(dyn Fn(usize, usize) + Sync),
) -> Result<Outcome, String> {
    let db = open(root)?;
    let types = types(&db)?;
    let names = topic_names(&db)?;
    let countries: HashSet<String> = crate::geo::country_names().map(plain).collect();
    let (sources, mut waiting) = sources(root, &db, wanted)?;
    let again: usize = type_edits::waiting(&db)?.iter().map(|(_, _, hashes)| hashes.len()).sum();
    let mut outcome = Outcome { waiting: again + waiting.len(), ..Outcome::default() };
    if limit > 0 {
        waiting.truncate(limit);
    }
    // Somebody has just made a type for these and wants to see it.
    let db = Mutex::new(db);
    if again > 0 {
        let total = again + waiting.len();
        outcome.sorted = ask_again(&db, server, &types, &sources, cancelled, &|done| progress(done, total))?;
    }
    if waiting.is_empty() || cancelled() {
        outcome.stopped = cancelled().then(|| "Stopped.".to_string());
        return Ok(outcome);
    }
    let db = db.into_inner().map_err(failed)?;
    let again = outcome.sorted;
    let mut topics = Topics::default();
    for (hash, answer) in all_sorted(&db)? {
        let topic = current_name(&answer.topic, &names);
        if let (false, Some(source)) = (topic.is_empty(), sources.get(&hash)) {
            topics.add(&topic, source);
        }
    }
    for (hash, topic) in begin_with {
        if let Some(source) = sources.get(hash) {
            topics.add(topic, source);
        }
    }
    let instructions = instructions(&types);
    let agent = crate::vision::build_agent();
    // Four requests at once to a model that is still loading: one is served and the others fail.
    crate::vision::warm_model(&agent, &server.endpoint, &server.model, server.api_key.as_deref())?;
    let note = history::RunNote::start(root, "sort", &server.model, VERSION, serde_json::json!({ "instructions": instructions, "from": "stored text" }));

    let topics = Mutex::new(topics);
    let db = Mutex::new(db);
    let next = AtomicUsize::new(0);
    let (sorted, lost, bounced) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0));
    let stopped: Mutex<Option<String>> = Mutex::new(None);
    std::thread::scope(|scope| {
        for _ in 0..WORKERS {
            scope.spawn(|| loop {
                if cancelled() || stopped.lock().is_ok_and(|reason| reason.is_some()) {
                    return;
                }
                if let Some(held) = crate::llm_brake::held() {
                    if let crate::llm_brake::Waited::Held(held) = crate::llm_brake::wait_out(held, &|| cancelled(), &|_| {}) {
                        if let Ok(mut reason) = stopped.lock() {
                            *reason = Some(held.message);
                        }
                        return;
                    }
                }
                let from = next.fetch_add(BATCH, Ordering::SeqCst);
                let Some(batch) = waiting.get(from..waiting.len().min(from + BATCH)).filter(|batch| !batch.is_empty()) else {
                    return;
                };
                let items: Vec<(&str, Vec<String>)> = {
                    let Ok(topics) = topics.lock() else { return };
                    batch.iter().map(|hash| (sources[hash].text.as_str(), topics.closest(&sources[hash]))).collect()
                };
                let mut answers = ask(&agent, server, &instructions, &types, &items);
                if answers.is_err() {
                    std::thread::sleep(std::time::Duration::from_secs(2));
                    answers = ask(&agent, server, &instructions, &types, &items);
                }
                let answers: Vec<(String, Sorted)> = match answers {
                    Ok(answers) => {
                        bounced.store(0, Ordering::SeqCst);
                        batch.iter().zip(answers).filter_map(|(hash, answer)| Some((hash.clone(), tidy(answer?, &names, &countries)))).collect()
                    }
                    Err(error) => {
                        eprintln!("{error}");
                        // A server that is gone would fail everything that is left.
                        if bounced.fetch_add(1, Ordering::SeqCst) >= 5 {
                            if let Ok(mut reason) = stopped.lock() {
                                *reason = Some(error);
                            }
                        }
                        Vec::new()
                    }
                };
                lost.fetch_add(batch.len() - answers.len(), Ordering::SeqCst);
                let saved = db.lock().map_err(failed).and_then(|mut db| save(&mut db, &server.model, &answers));
                match saved {
                    Ok(()) => {
                        if let Ok(mut topics) = topics.lock() {
                            for (hash, answer) in answers.iter().filter(|(_, answer)| !answer.topic.is_empty()) {
                                topics.add(&answer.topic, &sources[hash]);
                            }
                        }
                        let so_far = sorted.fetch_add(answers.len(), Ordering::SeqCst) + answers.len();
                        progress(again + so_far + lost.load(Ordering::SeqCst), again + waiting.len());
                    }
                    Err(error) => {
                        if let Ok(mut reason) = stopped.lock() {
                            *reason = Some(error);
                        }
                    }
                }
            });
        }
    });
    outcome.sorted += sorted.load(Ordering::SeqCst);
    outcome.failed = lost.load(Ordering::SeqCst);
    outcome.stopped = stopped.into_inner().ok().flatten().or_else(|| cancelled().then(|| "Stopped.".to_string()));
    note.finish(outcome.sorted - again);
    Ok(outcome)
}

// -------------------------------------------------------------------------------------------
// Looking at the result, and using it
// -------------------------------------------------------------------------------------------

/// A commentator in a small frame of their own, going by the words of the description. 22 of 27 it found were
/// (2026-12-25); asking for a face of the right size as well drops most of the others. It misses some.
fn tells_of_streamer(description: &str) -> bool {
    static WORDS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    WORDS
        .get_or_init(|| {
            let person = "(man|woman|person|host|commentator|presenter|speaker|streamer|narrator)";
            regex::Regex::new(&format!(
                r"(?i)picture-in-picture|\binset\b|webcam|face ?cam|(smaller|small|overlaid|overlay|separate) (video )?(window|frame|box|video|feed|panel)[^.]{{0,60}}\b{person}|{person}\b[^.]{{0,80}}\b(in|at|on) (the |a |an )?(small |smaller |separate |overlaid )?(upper|lower|top|bottom|corner|overlay|inset|window|right-hand|left-hand)[^.]{{0,20}}(corner|right|left|inset|window|overlay|box)|\b(in|at) the (upper|lower|top|bottom)[- ](right|left)( corner)?,? [^.]{{0,40}}\b{person}\b"
            ))
            .expect("streamer words")
        })
        .is_match(description)
}

/// Face heights an inset has. A bigger one is a person who fills the picture.
const INSET_FACE: std::ops::Range<f64> = 5.0..25.0;
/// From this height on, a face beside the streamer's can be what the model meant by a person in focus.
const FACE_IN_FOCUS: f32 = 8.0;

/// The tallest face that is not the streamer's, 0 if there is none. The streamer's is the one furthest into a
/// corner, or a small one at the side; without such a face, every face counts. `closer` are the faces a closer
/// look found: only one the look at the whole picture did not have adds anything, and the streamer is picked
/// among them only if the whole picture shows none.
fn face_beside_streamer(faces: &[Face], closer: &[Face]) -> f32 {
    let from_edges = |face: &Face| {
        let (x, y) = (face.x + face.w / 2.0, face.y + face.h / 2.0);
        (x.min(100.0 - x), y.min(100.0 - y))
    };
    let could_be_inset = |face: &Face| {
        let (side, end) = from_edges(face);
        INSET_FACE.contains(&f64::from(face.h)) && ((side <= 28.0 && end <= 36.0) || (side <= 20.0 && face.h < 17.5))
    };
    let into_corner = |face: &Face| {
        let (side, end) = from_edges(face);
        side + end
    };
    let added: Vec<Face> = closer.iter().filter(|face| !faces.iter().any(|known| face.is_same(known))).copied().collect();
    let furthest_in = |faces: &[Face]| {
        faces.iter().copied().filter(|face| could_be_inset(face)).min_by(|a, b| into_corner(a).total_cmp(&into_corner(b)))
    };
    let streamer = furthest_in(faces).or_else(|| furthest_in(&added));
    faces.iter().chain(&added).filter(|face| Some(**face) != streamer).map(|face| face.h).fold(0.0, f32::max)
}

const KPOP: &str = "K-pop";
/// What decided the type of an image that only the older categories say something about.
const EARLIER: &str = "earlier sorting";

/// What the text alone cannot know. `filed` is the image's category in the old list and what decided it.
/// Returns whether the type is the user's own word.
fn correct_type(answer: &mut Sorted, filed: Option<&(String, String)>, facts: &crate::records::Facts) -> bool {
    let filed_kpop = filed.is_some_and(|(category, _)| category == KPOP);
    let by_hand = filed_kpop && filed.is_some_and(|(_, by)| by == history::BY_HAND);
    // A portrait that names nobody: the K-pop rules also go by the pictures taken around it and by what the
    // model saw.
    let nameless = matches!(answer.kind.as_str(), "People" | "Unsorted" | "Film & TV") && (filed_kpop || facts.kpop);
    if (by_hand || nameless) && answer.kind != KPOP {
        if nameless {
            answer.topic.clear();
        }
        answer.kind = KPOP.to_string();
        if repeats(KPOP, &answer.topic) {
            answer.topic.clear();
        }
    }
    // The model is told that a picture being adult decides no type, and then finds none for it.
    if answer.kind == "Unsorted" && crate::is_strong(crate::records::rate(facts)) {
        let object = facts.genital_object == "yes" && facts.bare_parts.is_empty() && !facts.sexual_activity;
        answer.kind = if object { "3D & Art" } else { "People" }.to_string();
    }
    by_hand
}

#[derive(Debug, Default)]
pub struct Settled {
    pub answers: HashMap<String, Sorted>,
    /// Images whose type the user decided.
    pub typed_by_hand: HashSet<String>,
    /// Images with a streamer in a small frame → the tallest face besides the streamer's. The streamer is not what
    /// the picture shows, so they do not count as a person in focus there; they have a switch of their own.
    /// Whoever else is in the picture does count. None = the faces beside the streamer are not measured yet.
    pub streamers: HashMap<String, Option<f32>>,
    /// Images no answer covers yet whose older category says what type they are, and whether it was a person
    /// who filed them there.
    pub earlier: Vec<(String, String, bool)>,
}

/// The answers as they would be used: a video's frames share one topic, streamers are told apart, and every
/// type has the name it goes by now.
pub fn settled(root: &Path) -> Result<Settled, String> {
    let db = open(root)?;
    let mut answers = all_sorted(&db)?;
    let faces = face_heights(&db)?;
    let every_face = all_faces(&db, "all_faces")?;
    let closer_faces = all_faces(&db, "closer_faces")?;
    let names = topic_names(&db)?;
    for answer in answers.values_mut() {
        answer.topic = current_name(&answer.topic, &names);
    }
    let mut video_of: HashMap<String, String> = HashMap::new();
    let mut streamers = HashMap::new();
    let mut typed_by_hand = HashSet::new();
    let filed: HashMap<String, (String, String)> = {
        let mut statement = db
            .prepare("SELECT hash, value, COALESCE(decided_by, '') FROM labels WHERE field = ?1 AND value IS NOT NULL")
            .map_err(failed)?;
        let rows = statement.query_map([history::CATEGORY], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?)))).map_err(failed)?;
        rows.collect::<Result<_, _>>().map_err(failed)?
    };
    for (hash, record) in crate::records::all(root)? {
        if let Some(title) = crate::chunker::clean_title(&record.title) {
            let key = crate::chunker::group_key(&title);
            if key.chars().count() > 6 {
                video_of.insert(hash.clone(), key);
            }
        }
        if let Some(answer) = answers.get_mut(&hash) {
            if correct_type(answer, filed.get(&hash), &record.facts) {
                typed_by_hand.insert(hash.clone());
            }
        }
        if shows_streamer(&faces, &hash, &record.description) {
            let closer = closer_faces.get(&hash).map_or(&[][..], Vec::as_slice);
            let beside = every_face.get(&hash).map(|faces| face_beside_streamer(faces, closer));
            if let Some(answer) = answers.get_mut(&hash) {
                let streamer_only = answer.people == "in_focus" && beside.is_some_and(|height| height < FACE_IN_FOCUS);
                if streamer_only || answer.people == "none" {
                    answer.people = "background".to_string();
                }
            }
            streamers.insert(hash, beside);
        }
    }
    share_by_video(&mut answers, &video_of);
    streamers.retain(|hash, _| answers.contains_key(hash));
    let merged = type_edits::merged(&db)?;
    let shown: HashMap<String, String> = types(&db)?.into_iter().map(|kind| (kind.key, kind.name)).collect();
    let name_of = |key: &str| {
        let key = current_name(key, &merged);
        let key = if shown.contains_key(&key) { key } else { type_edits::UNSORTED.to_string() };
        let name = shown.get(&key).unwrap_or(&key).clone();
        (key, name)
    };
    for answer in answers.values_mut() {
        let (key, name) = name_of(&answer.kind);
        if repeats(&key, &answer.topic) || plain(&name) == plain(&answer.topic) {
            answer.topic.clear();
        }
        answer.kind = name;
    }
    let earlier = filed
        .iter()
        .filter(|(hash, _)| !answers.contains_key(*hash))
        .filter_map(|(hash, (category, by))| {
            let key = match category.as_str() {
                KPOP => KPOP,
                crate::mosaic::MOSAIC_CATEGORY => "Video Feeds",
                _ => return None,
            };
            Some((hash.clone(), name_of(key).1, by == history::BY_HAND))
        })
        .collect();
    Ok(Settled { answers, typed_by_hand, streamers, earlier })
}

fn shows_streamer(faces: &HashMap<String, f64>, hash: &str, description: &str) -> bool {
    faces.get(hash).is_some_and(|height| INSET_FACE.contains(height)) && tells_of_streamer(description)
}

/// `table`: `all_faces`, from a look at each picture as a whole, or `closer_faces`, from one part by part.
fn all_faces(db: &Connection, table: &str) -> Result<HashMap<String, Vec<Face>>, String> {
    let mut statement = db.prepare(&format!("SELECT hash, faces FROM {table}")).map_err(failed)?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get::<_, String>(1)?))).map_err(failed)?;
    let mut all = HashMap::new();
    for row in rows {
        let (hash, faces) = row.map_err(failed)?;
        all.insert(hash, serde_json::from_str(&faces).map_err(|error| error.to_string())?);
    }
    Ok(all)
}

fn face_heights(db: &Connection) -> Result<HashMap<String, f64>, String> {
    let mut statement = db.prepare("SELECT hash, height FROM faces").map_err(failed)?;
    let rows = statement.query_map([], |row| Ok((row.get(0)?, row.get(1)?))).map_err(failed)?;
    rows.collect::<Result<_, _>>().map_err(failed)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Overview {
    pub in_use: bool,
    pub sorted: usize,
    pub waiting: usize,
    pub faces: i64,
    /// Type → the images it has, biggest first, in the order of the list for equal ones.
    pub types: Vec<(String, Vec<String>)>,
    pub topics: Vec<(String, Vec<String>)>,
    pub without_topic: usize,
    pub with_place: usize,
    /// What part people play → the images.
    pub people: BTreeMap<String, Vec<String>>,
    pub streamers: Vec<String>,
    /// The list of types as it is, for changing it, and the changes made to it.
    pub list: Vec<Type>,
    pub edits: Vec<type_edits::Made>,
}

pub fn overview(root: &Path, wanted: &HashMap<String, u64>) -> Result<Overview, String> {
    let Settled { answers, streamers, .. } = settled(root)?;
    let db = open(root)?;
    let mut by_type: BTreeMap<&str, Vec<String>> = BTreeMap::new();
    let mut topics: HashMap<&str, Vec<String>> = HashMap::new();
    let mut people: BTreeMap<String, Vec<String>> = BTreeMap::new();
    let (mut without_topic, mut with_place, mut sorted) = (0, 0, 0);
    for (hash, answer) in answers.iter().filter(|(hash, _)| wanted.contains_key(*hash)) {
        sorted += 1;
        by_type.entry(&answer.kind).or_default().push(hash.clone());
        people.entry(answer.people.clone()).or_default().push(hash.clone());
        with_place += usize::from(!answer.place.is_empty());
        if answer.topic.is_empty() {
            without_topic += 1;
        } else {
            topics.entry(&answer.topic).or_default().push(hash.clone());
        }
    }
    let mut types: Vec<(String, Vec<String>)> = by_type.into_iter().map(|(name, hashes)| (name.to_string(), hashes)).collect();
    types.sort_by(|a, b| b.1.len().cmp(&a.1.len()));
    let mut topics: Vec<(String, Vec<String>)> = topics.into_iter().map(|(name, hashes)| (name.to_string(), hashes)).collect();
    topics.sort_by(|a, b| b.1.len().cmp(&a.1.len()).then_with(|| a.0.cmp(&b.0)));
    Ok(Overview {
        in_use: in_use(&db),
        sorted,
        waiting: self::waiting(root, wanted)?,
        faces: db.query_row("SELECT COUNT(*) FROM faces", [], |row| row.get(0)).map_err(failed)?,
        types,
        topics,
        without_topic,
        with_place,
        people,
        streamers: streamers.into_keys().filter(|hash| wanted.contains_key(hash)).collect(),
        list: self::types(&db)?,
        edits: type_edits::made(&db)?,
    })
}

pub fn in_use(db: &Connection) -> bool {
    db.query_row("SELECT value = 'yes' FROM meta WHERE key = 'sorting-in-use'", [], |row| row.get(0)).optional().ok().flatten().unwrap_or(false)
}

/// Puts the answers in force as labels (or, once they are, brings the labels up to date). A label set by hand
/// stays as it is, except that a type which only follows the older category goes when the category does.
pub fn use_answers(root: &Path) -> Result<usize, String> {
    let Settled { answers, typed_by_hand, streamers, earlier } = settled(root)?;
    let mut db = open(root)?;
    let mut changed = 0;
    for field in FIELDS {
        let decided_by = |by: &str| -> Result<HashSet<String>, String> {
            let mut statement = db.prepare("SELECT hash FROM labels WHERE field = ?1 AND decided_by = ?2 AND value IS NOT NULL").map_err(failed)?;
            let rows = statement.query_map(params![field, by], |row| row.get(0)).map_err(failed)?;
            rows.collect::<Result<_, _>>().map_err(failed)
        };
        // A type "by hand" is written here, from a hand-filed K-pop image. The user's own choice of a type is
        // `BY_USER`, which `note` never touches.
        let mut by_hand = HashSet::new();
        let mut no_longer_filed = HashSet::new();
        if field == "type" {
            no_longer_filed.extend(decided_by(history::BY_HAND)?);
            no_longer_filed.extend(decided_by(EARLIER)?);
            no_longer_filed.retain(|hash| !answers.contains_key(hash) && !earlier.iter().any(|(filed, ..)| filed == hash));
        } else {
            by_hand = decided_by(history::BY_HAND)?;
        }
        let labels = answers.iter().filter(|(hash, _)| !by_hand.contains(*hash)).map(|(hash, answer)| {
            let value = match field {
                "type" => &answer.kind,
                "topic" => &answer.topic,
                "title" => &answer.title,
                "place" => &answer.place,
                _ => &answer.people,
            };
            let by = if field == "type" && typed_by_hand.contains(hash) { history::BY_HAND } else { "sort" };
            (hash.as_str(), ((!value.is_empty()).then(|| value.clone()), Some(by.to_string())), None)
        });
        let filed = earlier.iter().filter(|_| field == "type").map(|(hash, kind, by_hand)| {
            (hash.as_str(), (Some(kind.clone()), Some(if *by_hand { history::BY_HAND } else { EARLIER }.to_string())), None)
        });
        let released = no_longer_filed.iter().map(|hash| (hash.as_str(), (None, Some(EARLIER.to_string())), None));
        changed += history::note(&mut db, field, "sort", labels.chain(filed).chain(released))?;
    }
    let labels = answers.keys().map(|hash| {
        let value = if streamers.contains_key(hash) { "yes" } else { "no" };
        (hash.as_str(), (Some(value.to_string()), Some("words".to_string())), None)
    });
    changed += history::note(&mut db, STREAMER, "sort", labels)?;
    let faces = face_heights(&db)?;
    let labels = faces.iter().map(|(hash, height)| {
        let height = streamers.get(hash).copied().flatten().map_or(*height, f64::from);
        (hash.as_str(), (Some(format!("{height:.1}")), Some("detector".to_string())), None)
    });
    changed += history::note(&mut db, FACE, "sort", labels)?;
    db.execute("INSERT INTO meta VALUES ('sorting-in-use', 'yes') ON CONFLICT(key) DO UPDATE SET value = 'yes'", []).map_err(failed)?;
    Ok(changed)
}

// -------------------------------------------------------------------------------------------
// Faces
// -------------------------------------------------------------------------------------------

/// Measures the faces in every image that has not been measured, and again where a streamer turned up in one
/// that was measured before every face was kept. The detector is the one Explicit
/// uses; it runs on the processor. Pictures with a streamer then get a closer look for who else is in them.
pub fn measure_faces(
    root: &Path,
    images: &[(String, std::path::PathBuf)],
    model: &Path,
    cancelled: &(dyn Fn() -> bool + Sync),
    progress: &(dyn Fn(usize, usize) + Sync),
) -> Result<(usize, usize), String> {
    let db = open(root)?;
    let done = face_heights(&db)?;
    let every_face = all_faces(&db, "all_faces")?;
    let streamers: HashSet<String> = crate::records::all(root)?
        .into_iter()
        .filter(|(hash, record)| !every_face.contains_key(hash) && shows_streamer(&done, hash, &record.description))
        .map(|(hash, _)| hash)
        .collect();
    let waiting: Vec<&(String, std::path::PathBuf)> =
        images.iter().filter(|(hash, _)| !done.contains_key(hash) || streamers.contains(hash)).collect();
    let db = Mutex::new(db);
    let next = AtomicUsize::new(0);
    let (measured, unreadable) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let trouble: Mutex<Option<String>> = Mutex::new(None);
    std::thread::scope(|scope| {
        for _ in 0..WORKERS {
            scope.spawn(|| {
                let mut session = match crate::nsfw::create_session(model) {
                    Ok(session) => session,
                    Err(error) => {
                        if let Ok(mut trouble) = trouble.lock() {
                            *trouble = Some(error);
                        }
                        return;
                    }
                };
                loop {
                    let from = next.fetch_add(100, Ordering::SeqCst);
                    let Some(batch) = waiting.get(from..waiting.len().min(from + 100)).filter(|batch| !batch.is_empty()) else { return };
                    let mut found = Vec::with_capacity(batch.len());
                    for (hash, path) in batch {
                        if cancelled() {
                            break;
                        }
                        match crate::nsfw::find_faces(&mut session, path) {
                            Ok(faces) => found.push((hash, faces)),
                            Err(_) => {
                                unreadable.fetch_add(1, Ordering::SeqCst);
                            }
                        }
                    }
                    let saved = db.lock().map_err(failed).and_then(|mut db| {
                        let transaction = db.transaction().map_err(failed)?;
                        for (hash, faces) in found.iter() {
                            let face = crate::nsfw::biggest_face(faces);
                            let height = face.map_or(0.0, |face| face.h);
                            let every = serde_json::to_string(&crate::nsfw::distinct_faces(faces.clone())).map_err(|error| error.to_string())?;
                            transaction
                                .execute("INSERT OR REPLACE INTO all_faces VALUES (?1, ?2)", params![hash, every])
                                .map_err(failed)?;
                            transaction
                                .execute(
                                    "INSERT OR REPLACE INTO faces VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                                    params![hash, height, face.map(|f| f.x), face.map(|f| f.y), face.map(|f| f.w), face.map(|f| f.h), face.map(|f| f.sure)],
                                )
                                .map_err(failed)?;
                        }
                        transaction.commit().map_err(failed)
                    });
                    if let Err(error) = saved {
                        if let Ok(mut trouble) = trouble.lock() {
                            *trouble = Some(error);
                        }
                        return;
                    }
                    let so_far = measured.fetch_add(found.len(), Ordering::SeqCst) + found.len();
                    progress(so_far, waiting.len());
                    if cancelled() {
                        return;
                    }
                }
            });
        }
    });
    if let Some(error) = trouble.into_inner().ok().flatten() {
        return Err(error);
    }
    let looked = if cancelled() { 0 } else { look_closer(root, images, model, cancelled, progress)? };
    Ok((measured.load(Ordering::SeqCst) + looked, unreadable.load(Ordering::SeqCst)))
}

/// Looks part by part at the pictures with a streamer that have not been looked at that way: there a missed face
/// turns "in focus" into "background" (a soldier with a hand before the face, 2026-12-26). Returns how many.
fn look_closer(
    root: &Path,
    images: &[(String, std::path::PathBuf)],
    model: &Path,
    cancelled: &(dyn Fn() -> bool + Sync),
    progress: &(dyn Fn(usize, usize) + Sync),
) -> Result<usize, String> {
    let db = open(root)?;
    let heights = face_heights(&db)?;
    let done = all_faces(&db, "closer_faces")?;
    let streamers: HashSet<String> = crate::records::all(root)?
        .into_iter()
        .filter(|(hash, record)| !done.contains_key(hash) && shows_streamer(&heights, hash, &record.description))
        .map(|(hash, _)| hash)
        .collect();
    let waiting: Vec<&(String, std::path::PathBuf)> = images.iter().filter(|(hash, _)| streamers.contains(hash)).collect();
    if waiting.is_empty() {
        return Ok(0);
    }
    let db = Mutex::new(db);
    let (next, looked) = (AtomicUsize::new(0), AtomicUsize::new(0));
    let work = || -> Result<(), String> {
        let mut session = crate::nsfw::create_session(model)?;
        while !cancelled() {
            let Some((hash, path)) = waiting.get(next.fetch_add(1, Ordering::SeqCst)) else { break };
            // An unreadable file was counted as such already.
            let Ok(faces) = crate::nsfw::find_faces_closer(&mut session, path) else { continue };
            let faces = serde_json::to_string(&faces).map_err(|error| error.to_string())?;
            db.lock()
                .map_err(failed)?
                .execute("INSERT OR REPLACE INTO closer_faces VALUES (?1, ?2)", params![hash, faces])
                .map_err(failed)?;
            progress(looked.fetch_add(1, Ordering::SeqCst) + 1, waiting.len());
        }
        Ok(())
    };
    std::thread::scope(|scope| {
        let workers: Vec<_> = (0..WORKERS).map(|_| scope.spawn(work)).collect();
        workers.into_iter().try_for_each(|worker| worker.join().unwrap_or_else(|_| Err("Looking for faces failed.".to_string())))
    })?;
    Ok(looked.load(Ordering::SeqCst))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(kind: &str, topic: &str) -> Sorted {
        Sorted { title: "A title.".into(), people: "none".into(), place: String::new(), kind: kind.into(), topic: topic.into() }
    }

    fn described(description: &str) -> crate::records::Reply {
        crate::records::Reply::Record(Box::new(crate::records::Record { description: description.into(), ..Default::default() }))
    }

    fn source(text: &str) -> Source {
        Source { text: text.into(), words: words(text).map(|word| (word, 1)).collect() }
    }

    #[test]
    fn a_topic_that_only_repeats_its_type_or_names_a_country_is_dropped() {
        let names = HashMap::from([("lesserafim".to_string(), "le sserafim".to_string())]);
        let countries = HashSet::from(["serbia".to_string(), "northkorea".to_string()]);
        let topic = |kind: &str, topic: &str| tidy(answer(kind, topic), &names, &countries).topic;
        assert_eq!(topic("K-pop", "K-Pop"), "");
        assert_eq!(topic("Gaming", "video games"), "");
        assert_eq!(topic("Gaming", "Halo 3"), "halo 3");
        assert_eq!(topic("K-pop", "lesserafim"), "le sserafim");
        assert_eq!(topic("Driving & Rail", "serbia"), "");
        assert_eq!(topic("News & Talks", "north korea"), "north korea");
        assert_eq!(tidy(answer("Maps", ""), &names, &countries).title, "A title");
    }

    #[test]
    fn topics_are_merged_and_taken_apart_again_without_touching_the_answers() {
        let root = std::env::temp_dir().join(format!("icat-topics-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        save(&mut open(&root).unwrap(), "m", &[("a".to_string(), answer("Software & Coding", "aikodaas"))]).unwrap();
        let topic = || settled(&root).unwrap().answers["a"].topic.clone();
        rename_topic(&open(&root).unwrap(), "aikodaas", "My apps").unwrap();
        rename_topic(&open(&root).unwrap(), "my apps", "own apps").unwrap();
        assert_eq!(topic(), "own apps");
        assert!(rename_topic(&open(&root).unwrap(), "own apps", "aikodaas").is_err(), "no going round in circles");
        rename_topic(&open(&root).unwrap(), "aikodaas", "aikodaas").unwrap();
        assert_eq!(topic(), "aikodaas");
        rename_topic(&open(&root).unwrap(), "aikodaas", "").unwrap();
        assert_eq!(topic(), "");
        // The way round may lead over other names.
        rename_topic(&open(&root).unwrap(), "b", "a").unwrap();
        rename_topic(&open(&root).unwrap(), "a", "c").unwrap();
        assert!(rename_topic(&open(&root).unwrap(), "a", "b").is_err(), "b goes by a already, and a by c");
        rename_topic(&open(&root).unwrap(), "a", "d").unwrap();
        assert_eq!(current_name("b", &topic_names(&open(&root).unwrap()).unwrap()), "d");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_type_that_follows_the_older_category_goes_with_it() {
        let root = std::env::temp_dir().join(format!("icat-filed-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        crate::records::save(&crate::records::open(&root).unwrap(), "a", &described("A road."), None, "m", "t").unwrap();
        let mut db = open(&root).unwrap();
        save(&mut db, "m", &[("a".to_string(), answer("Gaming", "halo 3"))]).unwrap();
        // "b" has no description, so only the older category says what it is.
        let mut file = |hash: &str, category: &str, by: &str| {
            history::note(&mut db, history::CATEGORY, "library", [(hash, (Some(category.to_string()), Some(by.to_string())), None)]).unwrap();
        };
        let kinds = || {
            use_answers(&root).unwrap();
            let labels = history::in_force(&root).unwrap();
            ["a", "b", "c"].map(|hash| labels.get(hash).and_then(|label| label.kind.clone()))
        };
        let some = |name: &str| Some(name.to_string());
        for (hash, by) in [("a", "manual"), ("b", "manual"), ("c", "auto-kpop")] {
            file(hash, KPOP, by);
        }
        assert_eq!(kinds(), [some(KPOP), some(KPOP), some(KPOP)]);
        for hash in ["a", "b", "c"] {
            file(hash, "Low Text", "manual");
        }
        assert_eq!(kinds(), [some("Gaming"), None, None]);
        drop(db);
        history::set_by_person(&mut open(&root).unwrap(), "type", "Maps", &["a".to_string()]).unwrap();
        assert_eq!(kinds(), [some("Maps"), None, None], "the user's own choice stays");
        let _ = std::fs::remove_dir_all(&root);
    }

    /// Two types are split off Gaming before anything is asked, and the image fits both.
    #[test]
    fn a_second_new_type_remembers_what_the_first_one_made_of_an_image() {
        let root = std::env::temp_dir().join(format!("icat-two-types-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        crate::records::save(&crate::records::open(&root).unwrap(), "a", &described("A car with a gun on it."), None, "m", "t").unwrap();
        save(&mut open(&root).unwrap(), "m", &[("a".to_string(), answer("Gaming", "halo 3"))]).unwrap();
        for name in ["Shooters", "Racing"] {
            let add = type_edits::Edit::Add { name: name.into(), covers: "x".into(), topic: String::new(), from: vec!["Gaming".into()] };
            type_edits::apply(&root, &add).unwrap();
        }
        let mut db = open(&root).unwrap();
        for (edit, key, hashes) in type_edits::waiting(&db).unwrap() {
            let answers: Vec<(String, bool)> = hashes.into_iter().map(|hash| (hash, true)).collect();
            take(&mut db, "m", edit, &key, &answers).unwrap();
        }
        assert!(type_edits::waiting(&db).unwrap().is_empty());
        let kind = || of(&root, &["a".to_string()]).unwrap()["a"].kind.clone();
        assert_eq!(kind(), "Racing");
        type_edits::undo(&root).unwrap();
        assert_eq!(kind(), "Shooters");
        type_edits::undo(&root).unwrap();
        assert_eq!(kind(), "Gaming");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn images_to_be_asked_about_again_count_as_waiting() {
        let root = std::env::temp_dir().join(format!("icat-waiting-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        crate::records::save(&crate::records::open(&root).unwrap(), "a", &described("A shooter."), None, "m", "t").unwrap();
        save(&mut open(&root).unwrap(), "m", &[("a".to_string(), answer("Gaming", "halo 3"))]).unwrap();
        let waits = || overview(&root, &HashMap::from([("a".to_string(), 0)])).unwrap().waiting;
        assert_eq!(waits(), 0);
        let add = type_edits::Edit::Add { name: "Shooters".into(), covers: "x".into(), topic: String::new(), from: vec!["Gaming".into()] };
        type_edits::apply(&root, &add).unwrap();
        assert_eq!(waits(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn frames_of_one_video_share_the_topic_most_of_them_have() {
        let mut answers: HashMap<String, Sorted> = [("a", "ukraine war"), ("b", "ukraine war"), ("c", "russia"), ("d", "russia"), ("e", "logging")]
            .iter()
            .map(|(hash, topic)| (hash.to_string(), answer("News & Talks", topic)))
            .collect();
        let videos = [("a", "v"), ("b", "v"), ("c", "v"), ("d", "w"), ("e", "w")].iter().map(|(a, b)| (a.to_string(), b.to_string())).collect();
        assert_eq!(share_by_video(&mut answers, &videos), 1);
        assert_eq!(answers["c"].topic, "ukraine war");
        assert_eq!((answers["d"].topic.as_str(), answers["e"].topic.as_str()), ("russia", "logging"), "two frames settle nothing");
    }

    #[test]
    fn kpop_the_text_cannot_name_stays_kpop_and_adult_pictures_are_people() {
        let facts = |kpop: bool, bare: bool| crate::records::Facts {
            kpop,
            meant_to_arouse: bare,
            bare_parts: if bare { vec!["buttocks".to_string()] } else { Vec::new() },
            ..Default::default()
        };
        let filed = |by: &str| Some(("K-pop".to_string(), by.to_string()));
        let kind = |kind: &str, filed: Option<(String, String)>, facts: &crate::records::Facts| {
            let mut answer = answer(kind, "fashion");
            let by_hand = correct_type(&mut answer, filed.as_ref(), facts);
            (answer.kind, answer.topic, by_hand)
        };
        assert_eq!(kind("People", filed("auto-kpop"), &facts(false, false)), ("K-pop".into(), String::new(), false));
        assert_eq!(kind("News & Talks", filed("auto-kpop"), &facts(false, false)).0, "News & Talks");
        assert_eq!(kind("News & Talks", filed("manual"), &facts(false, false)), ("K-pop".into(), "fashion".into(), true));
        assert_eq!(kind("Unsorted", None, &facts(false, true)).0, "People");
        assert_eq!(kind("Unsorted", None, &facts(false, false)).0, "Unsorted");
    }

    #[test]
    fn whoever_is_beside_a_streamer_counts() {
        let face = |x: f32, y: f32, w: f32, h: f32| Face { x, y, w, h, sure: 0.5 };
        let beside = face_beside_streamer;
        let whole = |faces: &[Face]| face_beside_streamer(faces, &[]);
        let streamer = face(78.6, 79.2, 7.6, 13.9);
        // The three pictures the user pointed out (2026-12-26).
        assert_eq!(whole(&[streamer, face(36.4, 32.7, 7.9, 14.2)]), 14.2);
        assert_eq!(whole(&[face(77.8, 21.4, 9.7, 16.1), face(39.9, 34.5, 11.0, 18.3)]), 18.3);
        assert_eq!(whole(&[face(22.7, 33.3, 11.4, 20.3), streamer]), 20.3);
        assert_eq!(whole(&[streamer]), 0.0);
        assert_eq!(whole(&[face(77.0, 39.0, 10.0, 17.0)]), 0.0, "a frame halfway up the side");
        assert_eq!(whole(&[face(43.0, 30.0, 10.0, 15.0)]), 15.0, "nobody in a corner");
        assert_eq!(whole(&[]), 0.0);
        // The soldier with a hand before the face, whom only the closer look finds; it finds the streamer again too.
        let again = face(78.7, 81.2, 6.8, 12.8);
        assert_eq!(beside(&[streamer], &[face(32.2, 43.8, 6.0, 10.6), again]), 10.6);
        assert_eq!(beside(&[streamer], &[again]), 0.0);
        assert_eq!(beside(&[face(43.0, 30.0, 10.0, 6.0)], &[streamer]), 6.0, "the streamer found only up close");
        assert_eq!(beside(&[streamer], &[face(90.0, 90.0, 5.0, 9.0)]), 9.0, "a face further into the corner takes no one's place");
    }

    #[test]
    fn a_streamer_is_told_by_the_words_for_a_small_frame() {
        for text in [
            "A drone view of a field. In the top right corner, a man with a microphone speaks to the camera.",
            "A map is shown while a small video window shows a bearded man wearing headphones.",
            "Gameplay of a shooter with a webcam feed.",
        ] {
            assert!(tells_of_streamer(text), "{text}");
        }
        assert!(!tells_of_streamer("A man in a grey shirt speaks into a microphone in front of a bookshelf."));
        assert!(!tells_of_streamer("A road through a forest under a blue sky."));
    }

    #[test]
    fn the_closest_topics_come_first() {
        let mut topics = Topics::default();
        topics.add("logging", &source("harvester felling trees forest timber"));
        topics.add("snow removal", &source("snow plow blower road winter"));
        topics.add("aespa", &source("aespa dancing stage performance"));
        assert_eq!(topics.closest(&source("a forest harvester cutting timber"))[0], "logging");
        assert!(topics.closest(&source("quantum chromodynamics lecture")).is_empty());
    }

    #[test]
    fn the_format_is_valid_and_lists_every_type_the_instructions_name() {
        let types = first_types();
        assert_eq!((types[0].name.as_str(), types.last().unwrap().name.as_str(), types.len()), ("AI Chats", "Unsorted", 19));
        let format: serde_json::Value = serde_json::from_str(&answer_format(&types, 8)).unwrap();
        let listed = &format["json_schema"]["schema"]["properties"]["items"]["items"]["properties"]["type"]["enum"];
        assert_eq!(listed.as_array().unwrap().len(), types.len());
        let text = instructions(&types);
        assert!(types.iter().all(|kind| text.contains(&format!(" - {}: ", kind.name))) && !text.contains("@types@"));
    }

    #[test]
    fn answers_wait_until_they_are_used_and_a_replaced_one_is_kept() {
        let root = std::env::temp_dir().join(format!("icat-sorting-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut db = open(&root).unwrap();
        let labels = |db: &Connection| db.query_row("SELECT COUNT(*) FROM labels", [], |row| row.get::<_, i64>(0)).unwrap();
        save(&mut db, "m", &[("a".to_string(), answer("Gaming", "halo 3"))]).unwrap();
        save(&mut db, "m", &[("a".to_string(), answer("Gaming", "gta 6"))]).unwrap();
        assert_eq!(labels(&db), 0);
        let old: String = db.query_row("SELECT answer FROM old_answers", [], |row| row.get(0)).unwrap();
        assert!(old.contains("halo 3"));
        // A title the user wrote stays.
        history::note(&mut db, "title", "app", [("a", (Some("Mine".to_string()), Some(history::BY_HAND.to_string())), None)]).unwrap();
        use_answers(&root).unwrap();
        let value = |field: &str| db.query_row("SELECT value FROM labels WHERE hash = 'a' AND field = ?1", [field], |row| row.get::<_, Option<String>>(0)).unwrap();
        assert_eq!((value("type").as_deref(), value("topic").as_deref(), value("title").as_deref(), value("place")), (Some("Gaming"), Some("gta 6"), Some("Mine"), None));
        assert!(in_use(&db));
        drop(db);
        let _ = std::fs::remove_dir_all(&root);
    }
}
