//! Which text-heavy images show something that could be used against the user: a way into an account, their
//! money, or a proof of who they are. The label `private` says which; other programs read it before a picture
//! or its text goes to a server.
//!
//! **This is not about being known.** Opinions, chats, health, habits and preferences are never a reason (the
//! user, 2026-12-26). Nothing is hidden from the user or deleted: it is a label, and `icat` keeps the text back.
//!
//! **The user also wants to find these pages** (same day): `money` says which kind of page of their own money it
//! is, and is listed in the sidebar. It is a label of its own, so clearing one never takes away the other.
//!
//! Two steps. Rules look through the text and the description. A number whose check digits are right, or a key
//! in a known shape, settles it. Words like "saldo" or "password:" only make an image worth asking about, and
//! the local model decides those. **The model is asked only when it runs on this computer**: sending the text
//! away to find out whether it may be sent away would be the leak itself.
//!
//! Measured on 28,457 High Text images (2026-12-26): the words pick out 1,199. Of 137 others that the model was
//! asked about, none turned out to be a miss.

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, OnceLock};

use rayon::prelude::*;
use regex::Regex;
use rusqlite::{params, Connection};
use serde::Deserialize;

use crate::history;
use crate::sorting::Server;

pub const FIELD: &str = "private";
pub const CREDENTIALS: &str = "credentials";
pub const BANKING: &str = "banking";
pub const IDENTITY: &str = "identity";
/// Set by hand only: looked at, nothing risky. Without it a wrong answer could not be taken back for good.
pub const NOTHING: &str = "none";
pub const VALUES: [&str; 4] = [CREDENTIALS, BANKING, IDENTITY, NOTHING];

pub const MONEY: &str = "money";
pub const PAGES: [&str; 6] = ["bank", "payment", "invoice", "tax or salary", "trading", "benefit"];

/// Goes up when the rules or the prompt change; everything is then looked at again.
const VERSION: u32 = 1;
const PROMPT: &str = include_str!("private_prompt.txt");
const BATCH: usize = 4;
/// The model server has four slots.
const WORKERS: usize = 4;
const EXCERPT: usize = 2500;
const DESCRIPTION: usize = 700;
/// Read again and again without an answer, the server is gone.
const MAX_BOUNCES: usize = 5;

fn failed(error: impl std::fmt::Display) -> String {
    format!("Private info: {error}")
}

// -------------------------------------------------------------------------------------------
// Rules
// -------------------------------------------------------------------------------------------

fn regex(cell: &'static OnceLock<Regex>, pattern: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pattern).expect("a pattern of this file"))
}

/// Keys that can be told by their shape alone.
fn keys() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    regex(
        &CELL,
        r"\bsk-[A-Za-z0-9_\-]{20,}|\bgh[pousr]_[A-Za-z0-9]{30,}|\bgithub_pat_[A-Za-z0-9_]{30,}|\bAKIA[0-9A-Z]{16}\b|\bAIza[A-Za-z0-9_\-]{30,}|\bhf_[A-Za-z0-9]{30,}|\bxox[baprs]-[A-Za-z0-9\-]{20,}",
    )
}

/// Words that make an image worth asking about. Finnish and English, because the screens are.
fn hints() -> &'static Regex {
    static CELL: OnceLock<Regex> = OnceLock::new();
    regex(
        &CELL,
        r"(?ix)
        \bsk-[\w\-]{12,} | \bgh[pousr]_\w{16,} | github_pat_ | \bAKIA[0-9A-Z]{12,} | \bAIza[\w\-]{20,} | \bhf_[A-Za-z0-9]{20,}
        | \bxox[baprs]- | \beyJ[\w\-]{8,}\. | \bbearer\s+[\w.\-]{12,} | PRIVATE\ KEY
        | \b(api[_\-\ ]?key | access[_\-\ ]?key | (access|auth|refresh|bot|secret)[_\-\ ]?token | client[_\-\ ]?secret
             | password | passwd | passphrase | salasana\w* | tunnusluku\w*)\b\s*[:=]\s*\S{4,}
        | recovery\ (code|phrase|key) | seed\ phrase | backup\ codes? | palautuskood | verification\ code | vahvistuskood
        | one-time\ (code|password) | kertakäyttö | \bPIN[\ \-]?(code|koodi) | authenticator
        | \bnordea | osuuspank | \bop\.fi | op-mobiili | danske\ ?bank | s-pank | säästöpank | \baktia\b | handelsbanken
        | \brevolut\b | \bpaypal\b | \bmobilepay\b | \bklarna\b | \bn26\b | \bcoinbase\b | \bbinance\b | \bkraken\b | \bnordnet\b
        | metamask | \bstripe\b
        | verkkopank | pankkitunnu | online\ banking | (account|available|current)\ balance | \bsaldo\w* | tilisiirto | tilinumero
        | käyttötili | \biban\b | \bbic\b | (account|routing|card)\ number | viitenumero | tilitapahtum
        | bank\ (account|statement|transfer) | kortin\ numero | \bcv[vc]2?\b | billing\ (address|history) | payment\ method
        | maksutapa | invoice | \blasku[ntj]?\w*\b | \bkuitti | receipt | amount\ due | eräpäivä | transactions?\b
        | palkkalaskelma | payslip | palkkakuitti
        | henkilötunnu | social\ security | passport | driving\ licen[cs]e | ajokort | identity\ card | henkilökortt | suomi\.fi
        | omavero | \bvero\.fi | \bkela\b | omakanta | veropäätös | tax\ return
        | \b[A-Z]{2}\d{2}(\ ?[A-Z0-9]{4}){3,7} | \b\d{4}[\ \-]\d{4}[\ \-]\d{4}[\ \-]\d{4}\b
        | \b[0-3]\d[01]\d{3}[\-+A-FU-Y]\d{3}[0-9A-Y]\b",
    )
}

fn iban_length(country: &str) -> Option<usize> {
    Some(match country {
        "NO" => 15,
        "BE" => 16,
        "FI" | "DK" | "NL" => 18,
        "AT" | "EE" | "LT" => 20,
        "CH" | "LV" => 21,
        "DE" | "GB" | "IE" => 22,
        "ES" | "SE" => 24,
        "PT" => 25,
        "FR" | "IT" => 27,
        "PL" => 28,
        _ => return None,
    })
}

fn iban_checks(compact: &str) -> bool {
    let mut rest = 0u32;
    for letter in compact[4..].chars().chain(compact[..4].chars()) {
        let Some(value) = letter.to_digit(36) else { return false };
        rest = (rest * if value > 9 { 100 } else { 10 } + value) % 97;
    }
    rest == 1
}

fn card_checks(digits: &[u32]) -> bool {
    let sum: u32 = digits
        .iter()
        .rev()
        .enumerate()
        .map(|(at, digit)| match digit * 2 {
            _ if at % 2 == 0 => *digit,
            double if double > 9 => double - 9,
            double => double,
        })
        .sum();
    sum % 10 == 0 && digits.iter().any(|digit| *digit != digits[0])
}

/// Bank account numbers, card numbers and Finnish personal identity codes whose check digits are right, with
/// where they stand. A misread digit makes one fail, which is why the words above ask as well.
pub fn numbers(text: &str) -> Vec<(&'static str, Range<usize>)> {
    static IBAN: OnceLock<Regex> = OnceLock::new();
    static CARD: OnceLock<Regex> = OnceLock::new();
    static CODE: OnceLock<Regex> = OnceLock::new();
    let mut found = Vec::new();
    let mut next = 0;
    while let Some(start) = regex(&IBAN, r"\b([A-Z]{2})\d{2} ?[A-Z0-9]{4}").captures_at(text, next) {
        let from = start.get(0).map_or(0, |whole| whole.start());
        // From the next letter on, not after the match: "AB12 FI21 …" looks like a start and holds the real one.
        next = from + 1;
        let Some(length) = iban_length(&start[1]) else { continue };
        let mut compact = String::new();
        let mut end = from;
        for (at, letter) in text[from..].char_indices() {
            if letter.is_ascii_uppercase() || letter.is_ascii_digit() {
                compact.push(letter);
                end = from + at + 1;
            } else if letter != ' ' {
                break;
            }
            if compact.len() == length {
                break;
            }
        }
        if compact.len() == length && iban_checks(&compact) {
            found.push((BANKING, from..end));
            next = end;
        }
    }
    // Mastercard also has 2221 to 2720, and American Express has 15 digits.
    let cards = r"\b(?:[3-6]\d{3}|2[2-7]\d{2})(?: \d{4} \d{4} |-\d{4}-\d{4}-|\d{8})\d{4}\b|\b3[47]\d{2}(?: \d{6} |-\d{6}-|\d{6})\d{5}\b";
    for card in regex(&CARD, cards).find_iter(text) {
        let digits: Vec<u32> = card.as_str().chars().filter_map(|letter| letter.to_digit(10)).collect();
        if card_checks(&digits) {
            found.push((BANKING, card.range()));
        }
    }
    for code in regex(&CODE, r"\b(\d{2})(\d{2})(\d{2})[\-+A-FU-Y](\d{3})([0-9A-Y])\b").captures_iter(text) {
        let part = |at: usize| code[at].parse::<u32>().unwrap_or(0);
        let number = format!("{}{}{}{}", &code[1], &code[2], &code[3], &code[4]).parse::<usize>().unwrap_or(0);
        let right = b"0123456789ABCDEFHJKLMNPRSTUVWXY"[number % 31] == code[5].as_bytes()[0];
        if (1..=31).contains(&part(1)) && (1..=12).contains(&part(2)) && right {
            found.push((IDENTITY, code.get(0).map_or(0..0, |whole| whole.range())));
        }
    }
    found
}

/// What the rules alone are sure of.
fn certain(text: &str) -> Option<&'static str> {
    if keys().is_match(text) {
        return Some(CREDENTIALS);
    }
    let found = numbers(text);
    [BANKING, IDENTITY].into_iter().find(|kind| found.iter().any(|(other, _)| other == kind))
}

#[derive(Debug, PartialEq)]
enum Seen {
    Clear,
    /// What the rules are sure of, if anything, and the question for the model. A certain one is asked about
    /// as well, for the kind of page; the answer cannot take the certainty back.
    Ask(Option<&'static str>, String),
}

fn boundary(text: &str, mut at: usize) -> usize {
    at = at.min(text.len());
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    at
}

/// The part to show the model: all of a short text, else the surroundings of what drew attention.
fn excerpt(text: &str) -> String {
    if text.len() <= EXCERPT {
        return text.to_string();
    }
    let (mut out, mut end) = (String::new(), 0);
    for hint in hints().find_iter(text) {
        let from = boundary(text, hint.start().saturating_sub(200)).max(end);
        let to = boundary(text, hint.end() + 250);
        if to <= end {
            continue;
        }
        if from > end {
            out.push_str("… ");
        }
        out.push_str(&text[from..to]);
        end = to;
        if out.len() > EXCERPT {
            break;
        }
    }
    out
}

fn look(description: &str, text: &str) -> Seen {
    let sure = certain(text).or_else(|| certain(description));
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    let in_text = hints().is_match(&text);
    if sure.is_none() && !in_text && !hints().is_match(description) {
        return Seen::Clear;
    }
    let shown = if in_text { excerpt(&text) } else { text[..boundary(&text, EXCERPT)].to_string() };
    Seen::Ask(sure, format!("{description}\nText on screen: {shown}"))
}

// -------------------------------------------------------------------------------------------
// The model
// -------------------------------------------------------------------------------------------

/// Whether the server is this very computer.
pub fn runs_here(endpoint: &str) -> bool {
    let Some((_, rest)) = endpoint.trim().split_once("://") else { return false };
    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
    if host.contains('@') {
        return false;
    }
    let name = match host.strip_prefix('[') {
        Some(six) => six.split(']').next().unwrap_or(""),
        None => host.split(':').next().unwrap_or(""),
    };
    name.eq_ignore_ascii_case("localhost") || name.parse::<std::net::IpAddr>().is_ok_and(|address| address.is_loopback())
}

#[derive(Deserialize)]
struct Item {
    n: usize,
    access: String,
    money: String,
    page: String,
    identity: String,
}

impl Item {
    fn kind(&self) -> Option<&'static str> {
        match (self.access.as_str(), self.money.as_str(), self.identity.as_str()) {
            ("readable", _, _) => Some(CREDENTIALS),
            (_, "own", _) => Some(BANKING),
            (_, _, "own") => Some(IDENTITY),
            _ => None,
        }
    }

    fn page(&self) -> Option<&'static str> {
        PAGES.into_iter().find(|page| self.money == "own" && self.page == *page)
    }
}

/// What came out for one image.
#[derive(Debug, Clone)]
struct Answer {
    hash: String,
    kind: Option<&'static str>,
    page: Option<&'static str>,
}

fn ask(agent: &ureq::Agent, server: &Server, items: &[(String, String)]) -> Result<Vec<Answer>, String> {
    #[derive(Deserialize)]
    struct Reply {
        items: Vec<Item>,
    }
    let count = items.len();
    let format = format!(
        r#"{{"type":"json_schema","json_schema":{{"name":"private","strict":true,"schema":{{"type":"object","properties":{{"items":{{"type":"array","minItems":{count},"maxItems":{count},"items":{{"type":"object","properties":{{"n":{{"type":"integer"}},"access":{{"type":"string","enum":["none","mentioned","readable"]}},"money":{{"type":"string","enum":["none","mentioned","own"]}},"page":{{"type":"string","enum":["bank","payment","invoice","tax or salary","trading","benefit","none"]}},"identity":{{"type":"string","enum":["none","mentioned","own"]}}}},"required":["n","access","money","page","identity"],"additionalProperties":false}}}}}},"required":["items"],"additionalProperties":false}}}}}}"#
    );
    let question: Vec<String> = items.iter().enumerate().map(|(at, (_, text))| format!("{}. {text}", at + 1)).collect();
    let content = crate::vision::chat_json(
        agent,
        &server.endpoint,
        &server.model,
        server.api_key.as_deref(),
        PROMPT,
        &question.join("\n\n"),
        &format,
        60 * count as u32 + 100,
    )?;
    // The answer holds no text of the screen, and neither may the error.
    let reply: Reply = serde_json::from_str(&content).map_err(failed)?;
    Ok(reply
        .items
        .iter()
        .filter_map(|item| Some(Answer { hash: items.get(item.n.checked_sub(1)?)?.0.clone(), kind: item.kind(), page: item.page() }))
        .collect())
}

// -------------------------------------------------------------------------------------------
// The library
// -------------------------------------------------------------------------------------------

fn open(root: &Path) -> Result<Connection, String> {
    let db = history::open(root)?;
    // `source` tells whether there is more to read than last time; `value` is NULL when nothing was found.
    db.execute_batch(
        "CREATE TABLE IF NOT EXISTS private_checks (
            hash TEXT PRIMARY KEY, version INTEGER NOT NULL, source TEXT NOT NULL, value TEXT, money TEXT, decided_by TEXT NOT NULL
         ) WITHOUT ROWID",
    )
    .map_err(failed)?;
    Ok(db)
}

fn text_heavy(db: &Connection) -> Result<HashSet<String>, String> {
    let mut statement = db.prepare("SELECT hash FROM labels WHERE field = 'text' AND value = 'high'").map_err(failed)?;
    let rows = statement.query_map([], |row| row.get(0)).map_err(failed)?;
    rows.collect::<Result<_, _>>().map_err(failed)
}

fn save(db: &mut Connection, sources: &HashMap<String, String>, answers: &[Answer], by: &str) -> Result<(), String> {
    let transaction = db.transaction().map_err(failed)?;
    for Answer { hash, kind, page } in answers {
        transaction
            .execute(
                "INSERT OR REPLACE INTO private_checks VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![hash, VERSION, sources.get(hash).map_or("", String::as_str), kind, page, by],
            )
            .map_err(failed)?;
    }
    transaction.commit().map_err(failed)
}

/// Makes the answers the labels in force. One set by hand stays as it is.
fn put_in_force(db: &mut Connection) -> Result<usize, String> {
    let mut changed = 0;
    for (field, column) in [(FIELD, "value"), (MONEY, "money")] {
        let answers: Vec<(String, Option<String>, String)> = {
            let mut statement = db
                .prepare(&format!(
                    "SELECT hash, {column}, decided_by FROM private_checks WHERE {column} IS NOT NULL
                     OR hash IN (SELECT hash FROM labels WHERE field = ?1 AND value IS NOT NULL)"
                ))
                .map_err(failed)?;
            let rows = statement.query_map([field], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?))).map_err(failed)?;
            rows.collect::<Result<_, _>>().map_err(failed)?
        };
        let labels = answers.iter().map(|(hash, value, by)| (hash.as_str(), (value.clone(), Some(by.clone())), None));
        changed += history::note(db, field, "private info", labels)?;
    }
    Ok(changed)
}

#[derive(Debug, Default)]
pub struct Outcome {
    /// Images whose text was read this time.
    pub looked: usize,
    /// Of those, how many the model answered for.
    pub asked: usize,
    /// Worth asking about and not answered yet.
    pub waiting: usize,
    pub changed: usize,
    pub stopped: Option<String>,
}

/// Looks through every text-heavy image that is new or has more to read than last time. Every answer is saved as
/// it comes, so what `cancelled` cuts off goes on the next time.
pub fn run(
    root: &Path,
    server: &Server,
    cancelled: &(dyn Fn() -> bool + Sync),
    progress: &(dyn Fn(usize, usize) + Sync),
) -> Result<Outcome, String> {
    let mut db = open(root)?;
    let known: HashMap<String, String> = {
        let mut statement = db.prepare("SELECT hash, source FROM private_checks WHERE version = ?1").map_err(failed)?;
        let rows = statement.query_map([VERSION], |row| Ok((row.get(0)?, row.get(1)?))).map_err(failed)?;
        rows.collect::<Result<_, _>>().map_err(failed)?
    };
    let mut wanted: Vec<String> = text_heavy(&db)?.into_iter().collect();
    wanted.sort_unstable();
    let descriptions: HashMap<String, String> = crate::records::all(root)?
        .into_iter()
        .map(|(hash, record)| {
            let short: String = record.description.chars().take(DESCRIPTION).collect();
            (hash, format!("Window title: {}. Site: {}. {short}", record.title, record.app_or_site))
        })
        .collect();
    let texts = crate::text_dir_path(root);
    let seen: Vec<(String, String, Seen)> = wanted
        .par_iter()
        .filter(|_| !cancelled())
        .filter_map(|hash| {
            let file = crate::text_index::text_file_path(&texts, hash);
            let size = std::fs::metadata(&file).map_or(0, |about| about.len());
            let description = descriptions.get(hash).map_or("", String::as_str);
            let source = format!("{size}+{}", description.len());
            if (size == 0 && description.is_empty()) || known.get(hash) == Some(&source) {
                return None;
            }
            // Not readable right now is not the same as nothing in it.
            let text = if size == 0 { String::new() } else { String::from_utf8_lossy(&std::fs::read(&file).ok()?).into_owned() };
            Some((hash.clone(), source, look(description, &text)))
        })
        .collect();

    let mut outcome = Outcome { looked: seen.len(), ..Outcome::default() };
    let (mut sources, mut settled, mut open_questions, mut sure) = (HashMap::new(), Vec::new(), Vec::new(), HashMap::new());
    for (hash, source, seen) in seen {
        match seen {
            Seen::Clear => {
                sources.insert(hash.clone(), source);
                settled.push(Answer { hash, kind: None, page: None });
            }
            Seen::Ask(kind, text) => {
                // Saved without its source, so it is asked about again until there is an answer.
                if kind.is_some() {
                    settled.push(Answer { hash: hash.clone(), kind, page: None });
                    sure.insert(hash.clone(), kind);
                }
                open_questions.push((hash.clone(), source, text));
            }
        }
    }
    save(&mut db, &sources, &settled, "rules")?;

    sources.extend(open_questions.iter().map(|(hash, source, _)| (hash.clone(), source.clone())));
    let open_questions: Vec<(String, String)> = open_questions.into_iter().map(|(hash, _, text)| (hash, text)).collect();

    if !open_questions.is_empty() && !cancelled() {
        if runs_here(&server.endpoint) {
            let shared = Mutex::new(db);
            let result = ask_all(root, server, &open_questions, cancelled, progress, &|answers| {
                let (certain, judged): (Vec<Answer>, Vec<Answer>) = answers
                    .iter()
                    .cloned()
                    .map(|answer| Answer { kind: sure.get(&answer.hash).copied().flatten().or(answer.kind), ..answer })
                    .partition(|answer| sure.contains_key(&answer.hash));
                let mut db = shared.lock().map_err(failed)?;
                save(&mut db, &sources, &certain, "rules")?;
                save(&mut db, &sources, &judged, "model")
            });
            db = shared.into_inner().map_err(failed)?;
            let (asked, stopped) = result;
            outcome.asked = asked;
            outcome.stopped = stopped;
        } else {
            outcome.stopped = Some(
                "Private info: the model server is not on this computer, so the text was not sent to it. Only what the rules are sure of is marked."
                    .to_string(),
            );
        }
    }
    outcome.waiting = open_questions.len() - outcome.asked;
    outcome.changed = put_in_force(&mut db)?;
    Ok(outcome)
}

fn ask_all(
    root: &Path,
    server: &Server,
    items: &[(String, String)],
    cancelled: &(dyn Fn() -> bool + Sync),
    progress: &(dyn Fn(usize, usize) + Sync),
    answered: &(dyn Fn(&[Answer]) -> Result<(), String> + Sync),
) -> (usize, Option<String>) {
    let held = || {
        crate::llm_brake::held().and_then(|held| match crate::llm_brake::wait_out(held, &|| cancelled(), &|_| {}) {
            crate::llm_brake::Waited::Held(held) => Some(held.message),
            _ => None,
        })
    };
    if let Some(message) = held() {
        return (0, Some(message));
    }
    let agent = crate::vision::build_agent();
    if let Err(error) = crate::vision::warm_model(&agent, &server.endpoint, &server.model, server.api_key.as_deref()) {
        return (0, Some(error));
    }
    let note = history::RunNote::start(root, "private info", &server.model, VERSION, serde_json::json!({ "instructions": PROMPT }));
    let batches: Vec<&[(String, String)]> = items.chunks(BATCH).collect();
    let (next, done, bounced) = (AtomicUsize::new(0), AtomicUsize::new(0), AtomicUsize::new(0));
    let trouble: Mutex<Option<String>> = Mutex::new(None);
    let stop_with = |message: String| {
        if let Ok(mut trouble) = trouble.lock() {
            trouble.get_or_insert(message);
        }
    };
    std::thread::scope(|scope| {
        for _ in 0..WORKERS {
            scope.spawn(|| {
                while !cancelled() && trouble.lock().is_ok_and(|trouble| trouble.is_none()) {
                    if let Some(message) = held() {
                        return stop_with(message);
                    }
                    let Some(batch) = batches.get(next.fetch_add(1, Ordering::SeqCst)) else { return };
                    let answers = ask(&agent, server, batch).or_else(|_| {
                        std::thread::sleep(std::time::Duration::from_secs(2));
                        ask(&agent, server, batch)
                    });
                    match answers {
                        Ok(answers) => {
                            bounced.store(0, Ordering::SeqCst);
                            if let Err(error) = answered(&answers) {
                                return stop_with(error);
                            }
                            progress(done.fetch_add(answers.len(), Ordering::SeqCst) + answers.len(), items.len());
                        }
                        Err(error) if bounced.fetch_add(1, Ordering::SeqCst) + 1 >= MAX_BOUNCES => return stop_with(error),
                        Err(error) => eprintln!("{error}"),
                    }
                }
            });
        }
    });
    let done = done.into_inner();
    note.finish(done);
    (done, trouble.into_inner().ok().flatten())
}

/// What must not be handed to a program that may pass it on.
pub struct Guard {
    labels: HashMap<String, Option<String>>,
    /// Read from the answers themselves: the labels are only written at the end of a run.
    checked: HashMap<String, (Option<String>, String)>,
    heavy: HashSet<String>,
}

impl Guard {
    pub fn load(root: &Path) -> Result<Self, String> {
        let db = open(root)?;
        let mut statement = db.prepare("SELECT hash, value FROM labels WHERE field = ?1").map_err(failed)?;
        let rows = statement.query_map([FIELD], |row| Ok((row.get(0)?, row.get(1)?))).map_err(failed)?;
        let labels = rows.collect::<Result<_, _>>().map_err(failed)?;
        let mut statement = db.prepare("SELECT hash, value, source FROM private_checks").map_err(failed)?;
        let rows = statement.query_map([], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?)))).map_err(failed)?;
        let checked = rows.collect::<Result<_, _>>().map_err(failed)?;
        Ok(Self { labels, checked, heavy: text_heavy(&db)? })
    }

    /// Whether the image is known to show a password, key or code.
    pub fn shows_credentials(&self, hash: &str) -> bool {
        match self.labels.get(hash) {
            Some(Some(value)) => value == CREDENTIALS,
            _ => self.checked.get(hash).is_some_and(|(value, _)| value.as_deref() == Some(CREDENTIALS)),
        }
    }

    /// Why this image is kept back, or `None`. One that was never checked is judged by the rules on the spot:
    /// a bank page from this morning must not get out because the check runs at night.
    pub fn reason(&self, root: &Path, hash: &str) -> Option<String> {
        match self.labels.get(hash) {
            Some(Some(value)) if value == NOTHING => return None,
            Some(Some(value)) => return Some(value.clone()),
            _ => {}
        }
        let file = crate::text_index::text_file_path(&crate::text_dir_path(root), hash);
        if let Some((value, source)) = self.checked.get(hash) {
            // "Nothing" holds for the text there was: often it is read off the picture only after the description
            // was checked. Going by its size alone spares a look into the records for every image of a list.
            let size = std::fs::metadata(&file).map_or(0, |about| about.len());
            if value.is_some() || source.split('+').next() == Some(size.to_string().as_str()) {
                return value.clone();
            }
        }
        let text = std::fs::read(&file).unwrap_or_default();
        let record = crate::records::by_hash(root, [hash]).remove(hash);
        let description = record.map_or_else(String::new, |record| format!("{} {} {}", record.title, record.app_or_site, record.description));
        match look(&description, &String::from_utf8_lossy(&text)) {
            Seen::Ask(Some(kind), _) => Some(kind.to_string()),
            Seen::Ask(None, _) if self.heavy.contains(hash) => Some("not checked yet".to_string()),
            _ => None,
        }
    }
}

/// The images that carry a label in `field`: value and hash.
pub fn found(root: &Path, field: &str) -> Result<Vec<(String, String)>, String> {
    let db = open(root)?;
    let mut statement =
        db.prepare("SELECT value, hash FROM labels WHERE field = ?1 AND value IS NOT NULL ORDER BY value, hash").map_err(failed)?;
    let rows = statement.query_map([field], |row| Ok((row.get(0)?, row.get(1)?))).map_err(failed)?;
    rows.collect::<Result<_, _>>().map_err(failed)
}

#[cfg(test)]
mod tests {
    use super::*;

    // Every number here is a published example or made up to pass its check digits. Never a real one.
    const IBAN: &str = "FI21 1234 5600 0007 85";
    const CARD: &str = "4111 1111 1111 1111";
    const CODE: &str = "131052-308T";

    #[test]
    fn check_digits_decide_which_numbers_count() {
        let kinds = |text: &str| numbers(text).into_iter().map(|(kind, _)| kind).collect::<Vec<_>>();
        assert_eq!(kinds(&format!("Tili {IBAN} NORDEA")), [BANKING]);
        assert_eq!(kinds("FI2112345600000785"), [BANKING]);
        assert_eq!(kinds("GB82 WEST 1234 5698 7654 32"), [BANKING]);
        assert_eq!(kinds(CARD), [BANKING]);
        assert_eq!(kinds(CODE), [IDENTITY]);
        for wrong in ["FI21 1234 5600 0007 86", "4111 1111 1111 1112", "131052-308U", "991352-308T", "screenshot_20260720_081329_743", "305549d0aaceb3ad"] {
            assert_eq!(kinds(wrong), Vec::<&str>::new(), "{wrong}");
        }
        let text = format!("ä {IBAN} loppu");
        assert_eq!(&text[numbers(&text)[0].1.clone()], IBAN);
    }

    #[test]
    fn a_number_behind_a_false_start_and_every_kind_of_card_count() {
        let text = format!("AB12 {IBAN} loppu");
        assert_eq!(&text[numbers(&text)[0].1.clone()], IBAN);
        assert_eq!(numbers(&format!("{IBAN} {IBAN}")).len(), 2);
        // Published test numbers.
        for card in ["2223 0031 2200 3222", "2223-0031-2200-3222", "3782 822463 10005", "378282246310005"] {
            assert_eq!(numbers(card), [(BANKING, 0..card.len())], "{card}");
        }
        for other in ["2026 1230 1200 0004", "3782 822463 10006", "2223 0031 2200 3223"] {
            assert_eq!(numbers(other), [], "{other}");
        }
    }

    #[test]
    fn nothing_found_holds_only_for_the_text_there_was() {
        let root = std::env::temp_dir().join(format!("icat-private-later-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let texts = crate::text_dir_path(&root);
        std::fs::create_dir_all(&texts).unwrap();
        let record = crate::records::Record { description: "A page with a table.".into(), ..Default::default() };
        crate::records::save(&crate::records::open(&root).unwrap(), "a", &crate::records::Reply::Record(Box::new(record)), None, "m", "t").unwrap();
        open(&root).unwrap().execute("INSERT INTO labels VALUES ('a', 'text', 'high', 'auto', '')", []).unwrap();
        let away = Server { endpoint: "https://example.com/v1".to_string(), model: "m".to_string(), api_key: None };
        run(&root, &away, &|| false, &|_, _| {}).unwrap();
        let reason = || Guard::load(&root).unwrap().reason(&root, "a");
        assert_eq!(reason(), None);
        let file = crate::text_index::text_file_path(&texts, "a");
        std::fs::write(&file, IBAN).unwrap();
        assert_eq!(reason().as_deref(), Some(BANKING));
        std::fs::write(&file, "Verkkopankki").unwrap();
        assert_eq!(reason().as_deref(), Some("not checked yet"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn rules_settle_what_is_certain_and_only_ask_about_the_rest() {
        assert!(matches!(look("", "sk-proj-EXAMPLEEXAMPLEEXAMPLE00"), Seen::Ask(Some(CREDENTIALS), _)));
        assert!(matches!(look("", CODE), Seen::Ask(Some(IDENTITY), _)));
        for ask in ["Käytettävissä oleva saldo", "password: hunter2hunter2", "Verkkopankki", "Your invoice is ready"] {
            assert!(matches!(look("", ask), Seen::Ask(None, _)), "{ask}");
        }
        assert!(matches!(look("A Nordea page", "12,00"), Seen::Ask(None, _)), "the description counts too");
        for personal in ["I am depressed and I voted for them", "my diary: I like K-pop", "blood pressure 120/80", "someone@example.com"] {
            assert_eq!(look("", personal), Seen::Clear, "{personal}");
        }
    }

    #[test]
    fn a_long_text_is_cut_around_what_matters() {
        let text = format!("{}saldo 12,00{}", "ä ".repeat(4000), " ö".repeat(4000));
        let cut = excerpt(&text);
        assert!(cut.contains("saldo 12,00") && cut.len() < 600, "{}", cut.len());
    }

    #[test]
    fn only_a_server_on_this_computer_is_asked() {
        for here in ["http://localhost:1234/v1/chat/completions", "http://127.0.0.1:1234/v1", "http://[::1]:1234/v1"] {
            assert!(runs_here(here), "{here}");
        }
        for away in ["https://api.openai.com/v1", "http://192.168.1.5:1234/v1", "http://localhost.evil.com/v1", "http://localhost:1@evil.com/v1", "http://127.0.0.1.evil.com/", "localhost:1234", ""] {
            assert!(!runs_here(away), "{away}");
        }
    }

    #[test]
    fn an_answer_gives_one_risk_and_the_kind_of_money_page() {
        let item = |access: &str, money: &str, page: &str, identity: &str| {
            let item = Item { n: 1, access: access.into(), money: money.into(), page: page.into(), identity: identity.into() };
            (item.kind(), item.page())
        };
        assert_eq!(item("readable", "own", "bank", "own"), (Some(CREDENTIALS), Some("bank")));
        assert_eq!(item("mentioned", "own", "tax or salary", "own"), (Some(BANKING), Some("tax or salary")));
        assert_eq!(item("mentioned", "mentioned", "bank", "mentioned"), (None, None));
        assert_eq!(item("none", "none", "none", "own"), (Some(IDENTITY), None));
    }

    #[test]
    fn labels_follow_the_checks_and_the_users_choice_stays() {
        let root = std::env::temp_dir().join(format!("icat-private-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let texts = crate::text_dir_path(&root);
        std::fs::create_dir_all(&texts).unwrap();
        let mut db = open(&root).unwrap();
        for (hash, amount, text) in [("bank", "high", IBAN), ("chat", "high", "my secret opinions"), ("maybe", "high", "saldo"), ("low", "low", "saldo"), ("wrong", "high", CARD)] {
            std::fs::write(crate::text_index::text_file_path(&texts, hash), text).unwrap();
            db.execute("INSERT INTO labels VALUES (?1, 'text', ?2, 'auto', '')", [hash, amount]).unwrap();
        }
        let fresh = Guard::load(&root).unwrap();
        assert_eq!(fresh.reason(&root, "bank").as_deref(), Some(BANKING));
        assert_eq!(fresh.reason(&root, "maybe").as_deref(), Some("not checked yet"));
        assert_eq!((fresh.reason(&root, "chat"), fresh.reason(&root, "low")), (None, None));

        // Not on this computer: the rules still count, nothing is asked.
        let away = Server { endpoint: "https://example.com/v1".to_string(), model: "m".to_string(), api_key: None };
        let first = run(&root, &away, &|| false, &|_, _| {}).unwrap();
        assert_eq!((first.looked, first.asked, first.waiting, first.changed), (4, 0, 3, 2));
        assert!(first.stopped.is_some());
        history::set_by_person(&mut db, FIELD, NOTHING, &["wrong".to_string()]).unwrap();
        let second = run(&root, &away, &|| false, &|_, _| {}).unwrap();
        assert_eq!((second.looked, second.waiting, second.changed), (3, 3, 0), "only the unanswered ones again");
        let guard = Guard::load(&root).unwrap();
        assert_eq!((guard.reason(&root, "wrong"), guard.reason(&root, "bank").as_deref()), (None, Some(BANKING)));

        // Answered in a run that has not got to writing its labels.
        save(&mut db, &HashMap::new(), &[Answer { hash: "maybe".to_string(), kind: Some(BANKING), page: Some("bank") }], "model").unwrap();
        assert_eq!(Guard::load(&root).unwrap().reason(&root, "maybe").as_deref(), Some(BANKING));

        // The text was read again and the number is gone.
        std::fs::write(crate::text_index::text_file_path(&texts, "bank"), "nothing here now").unwrap();
        assert_eq!(run(&root, &away, &|| false, &|_, _| {}).unwrap().changed, 3, "bank goes, maybe gets both of its labels");
        assert_eq!(Guard::load(&root).unwrap().reason(&root, "bank"), None);
        drop(db);
        let _ = std::fs::remove_dir_all(&root);
    }
}
