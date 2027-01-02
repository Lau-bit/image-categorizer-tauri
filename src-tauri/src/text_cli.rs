//! `icat` — the agent-facing door to the image library: what every picture shows (`find`, `image`)
//! and the extracted-text layer (everything else).
//!
//! This exists because the GUI cannot be the interface. Synthetic input to a WebView2 window can
//! only be delivered to the foreground, so any agent driving the UI steals the focus of whoever is
//! actually using the machine. A CLI over the same index the panel reads costs one process, takes
//! no focus, and — the part that matters most — **works with the app closed**.
//!
//! What it may and may not do, as settled with the user:
//!
//! - It builds the index itself when one is missing or stale. That is a derived artifact.
//! - It never runs OCR extraction implicitly. `icat extract` is the explicit update run, because an
//!   accidental one is thousands of OCR calls nobody asked for.
//! - It writes sidecars (categories, folder scope) under the same [`SidecarLock`] the app takes, so
//!   a concurrent GUI or a second agent cannot interleave a read-modify-write.
//! - It never touches an original image. Nothing here opens an image file for writing.
//!
//! Every text-bearing output is redacted (see [`crate::redact`]) unless `--raw` is passed. An image that
//! shows banking, passwords or identity papers is left out of lists and its text held back (see
//! [`crate::private_info`]) unless `--private` is passed. That is a default, not a lock: it keeps such pages from
//! turning up where nobody asked for them.

use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use crate::redact;
use crate::text_index::{self, QueryOptions, TextIndex};
use crate::{
    apply_idle_ttl, build_text_index_for, check_readable, commit_extraction_results, history, indexed_categories, kpop,
    learn_from_hand_sorting, load_library_config, now_iso, pending_text_extraction, plural, read_app_settings,
    save_library_config, scan_and_reconcile, text_coverage, text_dir_path, TextCoverage, text_index_staleness, vision_api_key, vision_endpoint,
    vision_model, topics, find_images, records, search, search_sources, vision, AppSettings, LibraryConfig, SidecarLock,
};

const USAGE: &str = r#"icat — find images in the Image Categorizer library, and read what is on them

USAGE
  icat <command> [options]

COMMANDS
  find <query>                WHICH IMAGE: ranked over title, description, tags, app,
                              place, filename and on-screen text. Start here.
  image <hash|path>           everything known about one image: rating, description,
                              tags, title, place, on-screen text
  status                      index vintage, coverage, folder scope
  search <query>              WHAT WAS ON SCREEN: rank extracted text only; quoted
                              "phrases" supported
  timeline                    images and keywords per time bucket
  show <hash|path>            one document's full text
  categorize --to <category>  assign a category to hits or hashes
  extract                     run OCR extraction over images that have none
  topics                      name what each time bucket was about (local LLM)
  index                       build or rebuild the search index
  folders                     list source folders / change what is indexed

PRIVATE IMAGES
  Images that show banking, passwords or identity papers are left out of find and search,
  which say how many. image and show answer [withheld: ...] for them.
  --private           include them. For when the user asks about such things, never to be
                      thorough, and not to bring them up unasked. Keys and account
                      numbers stay redacted.

COMMON OPTIONS
  --root <path>       library root (default: $ICAT_ROOT, else the app's last root)
  --json              machine-readable output
  --raw               no redaction, private images included (local reading only: never when
                      what you read goes to a server)
  --no-build          fail instead of building a missing or stale index

FIND QUERY
  beach sunset                every word, in any form; beginnings of words count
  car|automobile snow|winter  any one of the words joined by |, once per idea. Words are
                              matched, not meanings: name the synonyms yourself.
  "cat"|"cats"                whole words only (cat alone also finds Caterpillar)
  "os error 5"                that exact phrase
  -night                      without that word
  title: tag: place: app: text: name: description:   only there, e.g. tag:beach
  rating:nudity               safe | suggestive | nudity | explicit | unsure | refused
                              (only images the local model has rated so far)
  If no image has every word, images with some of them are listed, and it says so.

FIND OPTIONS
  --rating / --category / --folder <name>   repeatable
  --from / --to, -k <n> (default 20), --budget <chars> (default 6000)
  --full              the whole description instead of the matching excerpt

SEARCH / TIMELINE OPTIONS
  --from <when>       2026-08-03 | 2026-08-03T14:00 | 7d | today | yesterday
  --to <when>         a bare date means end of that day
  --budget <chars>    cap total output text (default 6000; 0 = unlimited)
  -k, --limit <n>     cap the number of hits (default 20; 0 = unlimited)
  --snippet <chars>   per-hit snippet width (default 300)
  --bucket <hours>    timeline bucket width (default 48)
  --folder <name>     restrict to a source folder (repeatable)
  --category <name>   restrict to a category (repeatable)
  --min-chars <n>     ignore documents shorter than this
  --all               require every query term rather than scoring a union
  --dupes             include exact duplicates, which are collapsed by default
  --full              print whole documents instead of snippets

TOPICS OPTIONS
  --bucket <hours>    width to name buckets at (default 48; stored per width)
  --from / --to       which buckets to name; a bucket only half in range is still
                      named as the whole bucket it is
  --force             re-run buckets that already have topics
  --limit <n>         stop after n buckets
  --vocabulary        print the topic/name vocabulary instead of generating

CATEGORIZE OPTIONS
  --to <category>     required; must already exist, so a typo cannot fork the taxonomy
  --hash <h>          repeatable, or comma-separated
  --query <q>         categorize everything the query matches — ALL of it, not a page, exact
                      duplicates included. Several words go in quotes. Pass -k <n> to cap it
                      deliberately.
  --from / --until    bound the query by time. The upper bound is `--until` here,
                      because `--to` already names the category.

EXAMPLES
  icat find "woman beach sunset" --from 30d
  icat find "car|automobile|truck snow|snowy|winter road|highway"
  icat find "tag:landscape norway" -k 5 --full --json
  icat image a3f9c2b1d4e5f607
  icat search "webview2 cdp" --from 7d
  icat search "\"os error 5\"" --budget 3000 --json
  icat timeline --from 2026-08-01 --bucket 24
  icat show a3f9c2b1d4e5f607 --group
  icat topics --bucket 168
  icat topics --vocabulary
  icat history                              versions, runs and what they take in space
  icat history a3f9c2b1d4e5f607             everything one image has been labelled
  icat history --back 2026-12-23T03:00Z     what going back would change (time in UTC); --apply does it
  icat history --newest                     let the rules decide again after going back
  icat sort -k 100                          title, type, topic, place and people from the stored text
  icat sort --status                        what sorting has come to so far; --use puts it in force
  icat sort --merge "old topic=new topic"   one topic by one name, everywhere; can be taken back
  icat types                                the list of types and the changes made to it
  icat types --rename "Maps=Maps & Globes"  also --merge "Maps=Places & Nature"; --undo takes the last change back
  icat types --add "Shooters" --covers "a first-person shooter" --from "Gaming" --try
                                            what a new type would take; without --try it is added, and
                                            `icat sort` then moves the images
  icat private                              look for passwords, banking and identity papers in the text (local model)
  icat private --list                       which images have them, and which show the user's own money
  icat blank                                find images with nothing in them, mark them and list them
  icat faces                                measure the biggest face in every image (processor only)
"#;

/// Entry point for the `icat` binary. Returns the process exit code.
pub fn run() -> i32 {
    let argv: Vec<String> = std::env::args().skip(1).collect();
    // After a command as well: `icat sort --help` must not start sorting.
    if argv.is_empty() || argv[0] == "help" || argv.iter().any(|word| word == "--help" || word == "-h") {
        print!("{USAGE}");
        return 0;
    }

    end_quietly_when_nobody_reads();
    let args = match Args::parse(&argv).and_then(|args| args.check().map(|()| args)) {
        Ok(args) => args,
        Err(error) => {
            eprintln!("icat: {error}");
            return 2;
        }
    };

    let result = match args.command.as_str() {
        "status" => cmd_status(&args),
        "find" => cmd_find(&args),
        "image" => cmd_image(&args),
        "search" => cmd_search(&args),
        "timeline" => cmd_timeline(&args),
        "show" => cmd_show(&args),
        "categorize" => cmd_categorize(&args),
        "extract" => cmd_extract(&args),
        "topics" => cmd_topics(&args),
        "index" => cmd_index(&args),
        "folders" => cmd_folders(&args),
        "history" => cmd_history(&args),
        "sort" => cmd_sort(&args),
        "types" => cmd_types(&args),
        "faces" => cmd_faces(&args),
        "blank" => cmd_blank(&args),
        "private" => cmd_private(&args),
        other => Err(format!("unknown command `{other}`. Run `icat --help`.")),
    };

    match result {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("icat: {error}");
            1
        }
    }
}

/// `icat … | head` closes the pipe while there is more to print, and `println!` panics on that.
fn end_quietly_when_nobody_reads() {
    let usual = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |panic| {
        if panic.payload().downcast_ref::<String>().is_some_and(|message| message.starts_with("failed printing to stdout")) {
            std::process::exit(0);
        }
        usual(panic);
    }));
}

// ---------------------------------------------------------------------------------------------
// Argument parsing
// ---------------------------------------------------------------------------------------------

/// Flags that are switches, never value-takers. Listed explicitly because the alternative — "a flag
/// swallows the next token unless that token starts with `--`" — cannot tell a switch from a value
/// flag when a bare word follows, and silently eats it: `icat search --full tauri webview2` searched
/// for `webview2` alone and dropped `tauri` without a word, returning a confident wrong answer.
/// Any other flag takes a value and is an error without one.
const SWITCHES: &[&str] = &[
    "json", "raw", "no-build", "all", "dupes", "full", "force", "group", "hashes", "vocabulary",
    "all-categories", "help", "apply", "allow-milder", "newest", "status", "use", "undo", "try", "list", "private",
];

/// Flags every command takes.
const COMMON: &[&str] = &["root", "json", "raw", "no-build", "private"];

/// What may stand after a command besides flags.
#[derive(Clone, Copy, PartialEq)]
enum Words {
    Nothing,
    OneImage,
    Query,
}

/// The flags a command reads, apart from [`COMMON`], and what else it takes. Anything not listed here is an
/// error: an ignored `--dry-run` files images for real, and an ignored `--form 7d` does it to the whole library.
fn accepts(command: &str) -> Option<(&'static [&'static str], Words)> {
    Some(match command {
        "status" | "index" | "faces" | "blank" => (&[], Words::Nothing),
        "find" => (&["rating", "category", "folder", "from", "to", "limit", "budget", "full"], Words::Query),
        "image" => (&[], Words::OneImage),
        "search" | "timeline" => (
            &["from", "to", "budget", "limit", "snippet", "bucket", "folder", "category", "min-chars", "all", "dupes", "full", "hashes"],
            if command == "search" { Words::Query } else { Words::Nothing },
        ),
        "show" => (&["group"], Words::OneImage),
        "categorize" => {
            (&["to", "hash", "query", "from", "until", "limit", "folder", "category", "min-chars", "all", "dupes"], Words::Nothing)
        }
        "extract" => (&["force", "limit", "all-categories"], Words::Nothing),
        "topics" => (&["bucket", "from", "to", "force", "limit", "vocabulary"], Words::Nothing),
        "folders" => (&["add", "exclude", "include"], Words::Nothing),
        "history" => (&["back", "newest", "apply", "allow-milder"], Words::OneImage),
        "sort" => (&["use", "merge", "status", "limit", "begin-with"], Words::Nothing),
        "types" => (&["rename", "merge", "add", "undo", "covers", "from", "topic", "try"], Words::Nothing),
        "private" => (&["list"], Words::Nothing),
        _ => return None,
    })
}

/// Flags that add up when given more than once. Of any other, all but the last would be dropped without a word.
const REPEATABLE: &[&str] = &["rating", "category", "folder", "hash"];

/// Flags that only mean something beside another one: `(command, flags, any of these)`.
const ONLY_WITH: &[(&str, &[&str], &[&str])] = &[
    ("categorize", &["from", "until", "limit", "folder", "category", "min-chars", "all"], &["query"]),
    ("history", &["apply", "allow-milder"], &["back"]),
    ("types", &["try", "from", "topic"], &["add"]),
    ("types", &["covers"], &["add", "rename"]),
];

/// Flags that each say what to do. Of two, one would be dropped without a word.
const ONE_OF: &[(&str, &[&str])] = &[
    ("folders", &["add", "exclude", "include"]),
    ("history", &["back", "newest"]),
    ("sort", &["use", "merge", "status"]),
    ("types", &["rename", "merge", "add", "undo"]),
];

struct Args {
    command: String,
    positional: Vec<String>,
    flags: HashMap<String, Vec<String>>,
}

impl Args {
    fn parse(argv: &[String]) -> Result<Self, String> {
        let mut args = Args {
            command: argv[0].clone(),
            positional: Vec::new(),
            flags: HashMap::new(),
        };
        let mut index = 1usize;
        while index < argv.len() {
            let token = &argv[index];
            if token == "--" {
                // Everything after it is words, whatever it looks like.
                args.positional.extend(argv[index + 1..].iter().cloned());
                break;
            }
            if let Some(rest) = token.strip_prefix("--") {
                let (name, inline) = match rest.split_once('=') {
                    Some((name, value)) => (name.to_string(), Some(value.to_string())),
                    None => (rest.to_string(), None),
                };
                let value = match (inline, SWITCHES.contains(&name.as_str())) {
                    (Some(value), true) => match value.to_lowercase().as_str() {
                        "true" | "yes" | "on" | "1" => "true".to_string(),
                        "false" | "no" | "off" | "0" => "false".to_string(),
                        _ => return Err(format!("--{name} is a switch: true or false, not `{value}`")),
                    },
                    (Some(value), false) => value,
                    // A known switch never consumes what follows it, so a query word after one
                    // stays part of the query.
                    (None, true) => "true".to_string(),
                    // An unknown flag is `check`'s to name; its value does not matter.
                    (None, false) if !args.takes(&name) => String::new(),
                    (None, false) => match argv.get(index + 1) {
                        Some(next) if !next.starts_with("--") && !is_short_flag(next) => {
                            index += 1;
                            next.clone()
                        }
                        _ => return Err(format!("--{name} needs a value")),
                    },
                };
                args.flags.entry(name).or_default().push(value);
            } else if let Some(value) = token.strip_prefix("-k").map(|rest| rest.trim_start_matches('=')).filter(|value| is_number(value)) {
                args.flags.entry("limit".to_string()).or_default().push(value.to_string());
            } else if token == "-k" {
                let value = argv
                    .get(index + 1)
                    .ok_or_else(|| "-k needs a number".to_string())?;
                index += 1;
                args.flags.entry("limit".to_string()).or_default().push(value.clone());
            } else {
                args.positional.push(token.clone());
            }
            index += 1;
        }
        Ok(args)
    }

    /// Whether the command reads this flag. An unknown command is named by `run`.
    fn takes(&self, name: &str) -> bool {
        COMMON.contains(&name) || accepts(&self.command).is_none_or(|(flags, _)| flags.contains(&name))
    }

    /// Refuses what the command would otherwise ignore.
    fn check(&self) -> Result<(), String> {
        let command = self.command.as_str();
        let Some((flags, words)) = accepts(command) else { return Ok(()) };
        let mut unknown: Vec<&String> = self.flags.keys().filter(|name| !self.takes(name)).collect();
        unknown.sort();
        if let Some(name) = unknown.first() {
            let known: Vec<String> = flags.iter().chain(COMMON).map(|name| if *name == "limit" { "-k".to_string() } else { format!("--{name}") }).collect();
            return Err(format!("`icat {command}` has no --{name}. It takes {}.", known.join(", ")));
        }
        let mut twice: Vec<&String> = self
            .flags
            .iter()
            .filter(|(name, values)| values.len() > 1 && !REPEATABLE.contains(&name.as_str()) && !SWITCHES.contains(&name.as_str()))
            .map(|(name, _)| name)
            .collect();
        twice.sort();
        if let Some(name) = twice.first() {
            return Err(format!("--{name} was given more than once, and only one can count."));
        }
        for (_, some, with) in ONLY_WITH.iter().filter(|(of, ..)| *of == command) {
            if let Some(name) = some.iter().find(|name| self.flags.contains_key(**name) && !with.iter().any(|with| self.flags.contains_key(*with))) {
                return Err(format!("--{name} only goes with --{}.", with.join(" or --")));
            }
        }
        for (_, actions) in ONE_OF.iter().filter(|(of, _)| *of == command) {
            let given: Vec<String> = actions.iter().filter(|name| self.flags.contains_key(**name)).map(|name| format!("--{name}")).collect();
            if given.len() > 1 {
                return Err(format!("One at a time, please: {}.", given.join(" or ")));
            }
        }
        if words == Words::Query {
            return Ok(());
        }
        if let Some(option) = self.positional.iter().find(|word| word.starts_with('-')) {
            return Err(format!("`icat {command}` has no option `{option}`."));
        }
        let going_back = command == "history" && ["back", "newest"].iter().any(|name| self.flags.contains_key(*name));
        match (words, self.positional.as_slice()) {
            (_, []) => Ok(()),
            (_, [word, ..]) if going_back => {
                Err(format!("Going back is for the whole library, not for one image (`{word}`)."))
            }
            (Words::OneImage, [_]) => Ok(()),
            (Words::OneImage, several) => {
                Err(format!("`icat {command}` takes one hash or path, not {}. Put a path with spaces in quotes.", several.len()))
            }
            (_, [word, ..]) if flags.contains(&word.as_str()) => Err(format!("Did you mean `icat {command} --{word}`?")),
            (_, [word, ..]) => {
                Err(format!("`icat {command}` does not know what to do with `{word}`. A value of several words goes in quotes."))
            }
        }
    }

    fn flag(&self, name: &str) -> Option<&str> {
        self.flags.get(name).and_then(|values| values.last()).map(String::as_str)
    }

    fn all(&self, name: &str) -> Vec<String> {
        self.flags.get(name).cloned().unwrap_or_default()
    }

    fn is_set(&self, name: &str) -> bool {
        self.flag(name).is_some_and(|value| value != "false")
    }

    fn number(&self, name: &str, default: usize) -> Result<usize, String> {
        match self.flag(name) {
            Some(value) => value
                .parse()
                .map_err(|_| format!("--{name} expects a number, got `{value}`")),
            None => Ok(default),
        }
    }

    fn json(&self) -> bool {
        self.is_set("json")
    }

    fn raw(&self) -> bool {
        self.is_set("raw")
    }
}

fn is_short_flag(token: &str) -> bool {
    token == "-k"
}

fn is_number(text: &str) -> bool {
    !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit())
}

// ---------------------------------------------------------------------------------------------
// Root and settings
// ---------------------------------------------------------------------------------------------

/// Where the app keeps its settings when it is not running to tell us. Mirrors what Tauri's
/// `app_data_dir()` resolves to for this identifier, so the CLI and the GUI agree on "last root"
/// without the GUI having to be up.
fn app_settings_path() -> Option<PathBuf> {
    let appdata = std::env::var("APPDATA").ok()?;
    Some(
        PathBuf::from(appdata)
            .join("com.slaur.image-categorizer")
            .join("settings.json"),
    )
}

fn resolve_root(args: &Args) -> Result<PathBuf, String> {
    let named = args.flag("root").map(str::to_string).or_else(|| std::env::var("ICAT_ROOT").ok());
    let candidate = match named {
        Some(root) => root,
        None => load_cli_settings()?.last_root.ok_or_else(|| {
            "no library root. Pass --root <path>, set ICAT_ROOT, or open a root in the app once."
                .to_string()
        })?,
    };

    // Windows' text recognition takes no path with a forward slash in it, and says it is "too long".
    let path = PathBuf::from(candidate.replace('/', "\\"));
    if !path.is_dir() {
        return Err(format!("library root does not exist: {candidate}"));
    }
    Ok(path)
}

/// The library, or why it cannot be read. An unreadable one must not pass for an empty one: "0 matched" would be
/// a lie, and the search index would be emptied to match.
fn library(root: &Path) -> Result<LibraryConfig, String> {
    let config = load_library_config(root);
    check_readable(root, &config)?;
    Ok(config)
}

/// The image `target` names by its path: the path in the library, the end of one, or an absolute one. A file name
/// that stands in several folders is an error that lists them, not whichever comes first.
fn named_by_path<'a, T: Copy>(images: impl Iterator<Item = (T, &'a str)>, target: &str) -> Result<T, String> {
    let needle = target.replace('\\', "/").to_lowercase();
    let mut inside: Option<(T, usize)> = None;
    let mut ending: Vec<(T, &str)> = Vec::new();
    for (image, path) in images {
        let lower = path.replace('\\', "/").to_lowercase();
        if lower.is_empty() {
            continue;
        }
        if lower == needle {
            return Ok(image);
        }
        if lower.ends_with(&format!("/{needle}")) {
            ending.push((image, path));
        } else if needle.ends_with(&format!("/{lower}")) && inside.is_none_or(|(_, longest)| lower.len() > longest) {
            inside = Some((image, lower.len()));
        }
    }
    match (inside, ending.as_mut_slice()) {
        (Some((image, _)), _) => Ok(image),
        (None, []) => Err(format!("no image matches `{target}`")),
        (None, [(image, _)]) => Ok(*image),
        (None, several) => {
            several.sort_by_key(|(_, path)| *path);
            let paths: Vec<&str> = several.iter().take(5).map(|(_, path)| *path).collect();
            Err(format!("`{target}` is the name of {} images. Give the path or the hash: {}", several.len(), paths.join(", ")))
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Index building and staleness
// ---------------------------------------------------------------------------------------------

/// Loads the index, building it when it is missing or stale. Building is allowed without asking —
/// it is derived from files already on disk. Running OCR is not, and never happens here.
fn load_or_build(root: &Path, args: &Args) -> Result<TextIndex, String> {
    let existing = text_index::load(root);

    let reason = match &existing {
        None => Some("no index yet".to_string()),
        Some(index) => text_index_staleness(root, index),
    };

    let Some(reason) = reason else {
        return Ok(existing.expect("checked above"));
    };

    if args.is_set("no-build") {
        return match existing {
            Some(index) => {
                eprintln!("icat: index is stale ({reason}); --no-build, using it as is");
                Ok(index)
            }
            None => Err(format!("no index and --no-build was passed ({reason})")),
        };
    }

    eprintln!("icat: building index ({reason})…");
    let index = build_text_index_for(root)?;
    text_index::save(root, &index)?;
    eprintln!(
        "icat: indexed {} documents, {} terms, {} ms",
        index.report.docs, index.report.terms, index.report.elapsed_ms
    );
    Ok(index)
}

// ---------------------------------------------------------------------------------------------
// Time parsing
// ---------------------------------------------------------------------------------------------

/// Local wall-clock now, as the same naive-local seconds the index stores. Read from the OS rather
/// than derived from a UTC clock because there is no offset stored anywhere else in this app.
fn local_now() -> i64 {
    use windows::Win32::System::SystemInformation::GetLocalTime;
    let time = unsafe { GetLocalTime() };
    text_index::civil_to_secs(
        time.wYear as i64,
        time.wMonth as u32,
        time.wDay as u32,
        time.wHour as u32,
        time.wMinute as u32,
        time.wSecond as u32,
    )
}

/// Parses `--from` / `--to`. `end_of_day` makes a bare date inclusive on the `--to` side, so
/// `--from 2026-08-03 --to 2026-08-03` is that whole day rather than its first instant.
fn parse_when(value: &str, end_of_day: bool) -> Result<i64, String> {
    let value = value.trim();
    let now = local_now();

    match value {
        "now" => return Ok(now),
        "today" => {
            let midnight = now.div_euclid(86_400) * 86_400;
            return Ok(if end_of_day { midnight + 86_399 } else { midnight });
        }
        "yesterday" => {
            let midnight = now.div_euclid(86_400) * 86_400 - 86_400;
            return Ok(if end_of_day { midnight + 86_399 } else { midnight });
        }
        _ => {}
    }

    // Relative windows: `7d`, `36h`, `90m` all mean "that long ago".
    if let Some(rest) = value.strip_suffix(['d', 'h', 'm']) {
        if let Ok(count) = rest.parse::<u32>() {
            let seconds = match value.chars().last() {
                Some('d') => 86_400,
                Some('h') => 3_600,
                _ => 60,
            };
            return Ok(now - i64::from(count) * seconds);
        }
    }

    let (date, time) = date_and_time(value).ok_or_else(|| {
        format!(
            "cannot read `{value}` as a time. Use 2026-08-03, 2026-08-03T14:00 (local time, no Z), 7d, today or \
             yesterday."
        )
    })?;
    Ok(match time {
        Some(time) => date + time.seconds,
        None if end_of_day => date + 86_399,
        None => date,
    })
}

/// A time of day as typed.
struct Clock {
    seconds: i64,
    /// `HH:MM`, or `HH:MM:SS` with its fraction when it was given one.
    text: String,
}

/// `2026-08-03`, with or without `T14:00` or ` 14:00:30.5` after it: the day's first second and the time. `None`
/// for anything else, a 31st of February and a 14:60 included.
fn date_and_time(value: &str) -> Option<(i64, Option<Clock>)> {
    let (date, time) = match value.split_once(['T', ' ']) {
        Some((date, time)) => (date, Some(time)),
        None => (value, None),
    };
    let [year, month, day] = date.split('-').collect::<Vec<_>>()[..] else { return None };
    if ![year, month, day].into_iter().all(is_number) || year.len() != 4 {
        return None;
    }
    let (year, month, day) = (year.parse().ok()?, month.parse().ok()?, day.parse().ok()?);
    if !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    let date = text_index::civil_to_secs(year, month, day, 0, 0, 0);
    // A day the month does not have comes back as one of the next.
    if text_index::format_date(date) != format!("{year:04}-{month:02}-{day:02}") {
        return None;
    }
    time.map_or(Some((date, None)), |time| Some((date, Some(clock(time)?))))
}

fn clock(time: &str) -> Option<Clock> {
    let (whole, fraction) = match time.split_once('.') {
        Some((whole, fraction)) if is_number(fraction) => (whole, format!(".{fraction}")),
        Some(_) => return None,
        None => (time, String::new()),
    };
    let parts: Vec<&str> = whole.split(':').collect();
    if parts.len() > 3 || !parts.iter().all(|part| is_number(part) && part.len() <= 2) || (parts.len() < 3 && !fraction.is_empty()) {
        return None;
    }
    let part = |at: usize| parts.get(at).map_or(Some(0), |part| part.parse::<i64>().ok());
    let (hour, minute, second) = (part(0)?, part(1)?, part(2)?);
    if hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let mut text = format!("{hour:02}:{minute:02}");
    if parts.len() == 3 {
        text.push_str(&format!(":{second:02}{fraction}"));
    }
    Some(Clock { seconds: hour * 3600 + minute * 60 + second, text })
}

/// `--back`'s moment, in the form the history is written in: UTC, and compared letter by letter. A time given to
/// the minute takes that whole minute in; a bare date is the start of it.
fn utc_moment(value: &str) -> Result<String, String> {
    let value = value.trim();
    let (date, time) = date_and_time(value.strip_suffix('Z').unwrap_or(value)).ok_or_else(|| {
        format!("cannot read `{value}` as a moment to go back to. Use 2026-12-23 or 2026-12-23T03:00Z, in UTC, as `icat history` lists them.")
    })?;
    let date = text_index::format_date(date);
    Ok(time.map_or(date.clone(), |time| format!("{date}T{}Z", time.text)))
}

fn query_options(args: &Args, query: String) -> Result<QueryOptions, String> {
    query_options_for(args, query, "to")
}

/// `upper_bound_flag` exists because **`--to` means two different things**. In `search` and
/// `timeline` it is the end of the time range; in `categorize` it is the destination category. They
/// collided: `categorize --query tauri --to Archive` fed `Archive` to the time parser and died with
/// *"cannot read `Archive` as a time"*, so the `--query` form of categorize could never run at all.
/// Categorize therefore bounds its upper end with `--until`, and `--to` stays the category there.
fn query_options_for(args: &Args, query: String, upper_bound_flag: &str) -> Result<QueryOptions, String> {
    Ok(QueryOptions {
        query,
        from: match args.flag("from") {
            Some(value) => Some(parse_when(value, false)?),
            None => None,
        },
        to: match args.flag(upper_bound_flag) {
            Some(value) => Some(parse_when(value, true)?),
            None => None,
        },
        folders: args.all("folder"),
        categories: args.all("category"),
        min_chars: args.number("min-chars", 0)? as u32,
        include_dupes: args.is_set("dupes"),
        require_all: args.is_set("all"),
        limit: args.number("limit", 20)?,
    })
}

/// How many hits a **write** may act on. Reads page — 20 is a sensible screenful of search results
/// — but a write inheriting that default silently filed the top 20 of a 1,471-match query and then
/// reported "20" as if that had been the whole match set. A bulk edit takes everything it matched
/// unless the caller caps it on purpose.
fn write_limit(args: &Args) -> Result<usize, String> {
    match args.flag("limit") {
        Some(_) => args.number("limit", 0),
        None => Ok(0),
    }
}

fn words(list: &[String], raw: bool) -> Vec<String> {
    if raw {
        list.to_vec()
    } else {
        redact::plain_words(list)
    }
}

/// The keywords of one image whose cleaned text is at hand. A short password looks like a word, and only the text
/// says what it was.
fn keywords(terms: &[String], clean_text: &str, raw: bool) -> Vec<String> {
    if raw {
        terms.to_vec()
    } else {
        redact::plain_words_in(terms, clean_text)
    }
}

fn maybe_redact(text: &str, raw: bool) -> String {
    if raw {
        text.to_string()
    } else {
        redact::redact_text(text)
    }
}

// ---------------------------------------------------------------------------------------------
// Commands
// ---------------------------------------------------------------------------------------------

fn cmd_status(args: &Args) -> Result<(), String> {
    let root = resolve_root(args)?;
    let config = library(&root)?;
    let categories = indexed_categories(&config);

    // Coverage is counted off the records, which is exact and needs no scan.
    let TextCoverage { in_scope, extracted, reachable_pending, .. } = text_coverage(&root, &config);
    let pending = in_scope.saturating_sub(extracted);

    let index = text_index::load(&root);
    let stale = index.as_ref().and_then(|index| text_index_staleness(&root, index));

    if args.json() {
        let payload = serde_json::json!({
            "root": root.to_string_lossy(),
            "categories": categories,
            "inScope": in_scope,
            "extracted": extracted,
            "pendingExtraction": pending,
            "pendingLeftOutOfAnalysis": pending - reachable_pending,
            "index": index.as_ref().map(|index| serde_json::json!({
                "builtAt": index.built_at,
                "docs": index.report.docs,
                "terms": index.report.terms,
                "groups": index.report.groups,
                "exactDupes": index.report.exact_dupes,
                "nearDupes": index.report.near_dupes,
                "totalChars": index.total_chars,
                "span": index.span().map(|(first, last)| serde_json::json!({
                    "from": text_index::format_date(first),
                    "to": text_index::format_date(last),
                })),
            })),
            "stale": stale,
            "excludedFolders": config.text_index_excluded_folders,
        });
        println!("{}", serde_json::to_string_pretty(&payload).unwrap_or_default());
        return Ok(());
    }

    println!("Root      {}", root.to_string_lossy());
    println!("Scope     {} ({in_scope} images)", categories.join(", "));
    match &index {
        Some(index) => {
            println!(
                "Index     {} docs · {} terms · {} chars · built {}",
                index.report.docs,
                index.report.terms,
                human_count(index.total_chars),
                index.built_at
            );
            println!(
                "Groups    {} ({} exact hidden, {} near demoted)",
                index.report.groups, index.report.exact_dupes, index.report.near_dupes
            );
            if let Some((first, last)) = index.span() {
                println!(
                    "Span      {} .. {}",
                    text_index::format_date(first),
                    text_index::format_date(last)
                );
            }
            match &stale {
                Some(reason) => println!("Vintage   stale — {reason} (any query rebuilds it)"),
                None => println!("Vintage   current"),
            }
        }
        None => println!("Index     none yet — any query builds one"),
    }
    println!("Coverage  {extracted}/{in_scope} extracted{}", pending_text(pending, reachable_pending));
    if !config.text_index_excluded_folders.is_empty() {
        println!("Excluded  {}", config.text_index_excluded_folders.join(", "));
    }
    Ok(())
}

/// What is not read yet, and how much of it `icat extract` would do. hermes-tools reads the number before "pending":
/// how many images a text search cannot see.
fn pending_text(pending: usize, reachable: usize) -> String {
    match (pending, pending - reachable) {
        (0, _) => String::new(),
        (_, 0) => format!(" · {pending} pending — `icat extract` when you want them"),
        (_, left_out) if left_out == pending => {
            format!(" · {pending} pending, all in folders or categories left out of analysis, which `icat extract` skips")
        }
        (_, left_out) => format!(
            " · {pending} pending — `icat extract` does {reachable}; {left_out} are in folders or categories left out of analysis"
        ),
    }
}

fn cmd_index(args: &Args) -> Result<(), String> {
    let root = resolve_root(args)?;
    let index = build_text_index_for(&root)?;
    text_index::save(&root, &index)?;

    if args.json() {
        println!(
            "{}",
            serde_json::to_string_pretty(&index.report).unwrap_or_default()
        );
    } else {
        println!(
            "Indexed {} documents · {} terms · {} groups ({} exact, {} near) · {} ms",
            index.report.docs,
            index.report.terms,
            index.report.groups,
            index.report.exact_dupes,
            index.report.near_dupes,
            index.report.elapsed_ms
        );
        if index.report.skipped_missing > 0 {
            println!(
                "{} in-scope images had no extracted text yet — `icat extract` to add them",
                index.report.skipped_missing
            );
        }
        // Separate line, because `icat extract` cannot move this number: OCR ran and found no text.
        if index.report.skipped_empty > 0 {
            println!(
                "{} had text extracted but it was empty — nothing to index, and re-running \
                 extraction will not change that",
                index.report.skipped_empty
            );
        }
    }
    Ok(())
}

/// Brings the image search index up to date, saying so when it takes a while. Unlike OCR or the model
/// this only reads files already on disk, so it never needs asking for. `as_of` is [`search::stamp`] from before
/// `config` was loaded.
fn ensure_search_index(root: &Path, as_of: &str, config: &LibraryConfig, args: &Args) -> Result<(), String> {
    if search::is_current(root) {
        return Ok(());
    }
    if args.is_set("no-build") {
        return Err("the search index is missing or out of date, and --no-build was given".to_string());
    }
    let mut said = false;
    search::sync(root, as_of, &search_sources(config), |done, total| {
        if total > 2000 && (!said || done == total) {
            said = true;
            eprintln!("indexing images: {done} of {total}");
        }
    })?;
    Ok(())
}

/// Holds back what an image says when it shows something risky, unless `--private` or `--raw` asks for it.
struct Privacy {
    guard: crate::private_info::Guard,
    include: bool,
    raw: bool,
}

impl Privacy {
    fn load(root: &Path, args: &Args) -> Result<Self, String> {
        Ok(Self { guard: crate::private_info::Guard::load(root)?, include: args.raw() || args.is_set("private"), raw: args.raw() })
    }

    fn reason(&self, root: &Path, hash: &str) -> Option<String> {
        if self.include {
            return None;
        }
        self.guard.reason(root, hash)
    }

    /// Asked for or not, a password is not handed out: a screen known to show one is cleaned strictly.
    fn clean(&self, hash: &str, text: String) -> String {
        if !self.raw && self.guard.shows_credentials(hash) {
            redact::redact_strictly(&text)
        } else {
            text
        }
    }
}

/// The line that says what a list left out.
fn say_left_out(count: usize) {
    if count > 0 {
        println!("{count} private images left out (--private includes them, if the user asked about such things)");
    }
}

fn withheld(reason: &str) -> String {
    format!("[withheld: {reason}]")
}

/// Replaces everything in `entry` that repeats what the picture says.
fn withhold(entry: &mut serde_json::Value, reason: &str) {
    for key in ["title", "text", "description", "excerpt"] {
        if entry.get(key).is_some() {
            entry[key] = serde_json::json!(withheld(reason));
        }
    }
    for key in ["tags", "keywords", "novelLines"] {
        if entry.get(key).is_some() {
            entry[key] = serde_json::json!([]);
        }
    }
    for key in ["app", "location", "visible"] {
        if entry.get(key).is_some() {
            entry[key] = serde_json::Value::Null;
        }
    }
    entry["private"] = serde_json::json!(reason);
}

fn image_json(hash: &str, image: &crate::ImageRecord, record: Option<&records::Record>, rating: Option<records::Rating>, raw: bool) -> serde_json::Value {
    let at = image_time(image);
    serde_json::json!({
        "hash": hash,
        "path": image.last_known_path,
        "at": at.map(text_index::format_datetime),
        "category": image.category,
        "rating": rating.map(records::Rating::key),
        "title": record.map(|r| maybe_redact(&r.title, raw)),
        "tags": record.map(|r| words(&r.tags, raw)),
        "app": record.map(|r| maybe_redact(&r.app_or_site, raw)),
        "location": record.map(|r| r.location.clone()),
    })
}

/// When the picture was taken: from its filename (already local time), else the file's own time.
fn image_time(image: &crate::ImageRecord) -> Option<i64> {
    let name = image.last_known_path.rsplit('/').next().unwrap_or(&image.last_known_path);
    text_index::timestamp_from_name(name).or_else(|| image.modified_ms.map(|ms| (ms / 1000) as i64))
}

fn cmd_find(args: &Args) -> Result<(), String> {
    let mut query = args.positional.join(" ");
    for rating in args.all("rating") {
        query.push_str(&format!(" rating:{rating}"));
    }
    if search::Query::parse(&query).is_empty() {
        return Err("find needs something to look for. `icat find \"beach sunset\"`".to_string());
    }
    let root = resolve_root(args)?;
    let as_of = search::stamp(&root);
    let config = library(&root)?;
    ensure_search_index(&root, &as_of, &config, args)?;

    let limit = match args.number("limit", 20)? {
        0 => usize::MAX,
        limit => limit,
    };
    let from = args.flag("from").map(|value| parse_when(value, false)).transpose()?;
    let to = args.flag("to").map(|value| parse_when(value, true)).transpose()?;
    let (categories, folders) = (args.all("category"), args.all("folder"));
    let any_of = |wanted: &[String], value: &str| wanted.is_empty() || wanted.iter().any(|name| name.eq_ignore_ascii_case(value));

    // No excerpts yet: thousands may match, and the filters below decide which few are shown.
    let found = find_images(&root, &query, 0)?;
    let loose = found.loose;
    let hits: Vec<(search::Hit, &crate::ImageRecord)> = found
        .hits
        .into_iter()
        .filter_map(|hit| config.images.get(&hit.hash).map(|image| (hit, image)))
        .filter(|(_, image)| any_of(&categories, image.category.as_deref().unwrap_or("")))
        .filter(|(_, image)| any_of(&folders, crate::record_source_folder(&image.last_known_path)))
        .filter(|(_, image)| {
            (from.is_none() && to.is_none())
                || image_time(image).is_some_and(|at| from.map_or(true, |from| at >= from) && to.map_or(true, |to| at <= to))
        })
        .collect();

    let matched = hits.len();
    let privacy = Privacy::load(&root, args)?;
    let mut left_out = 0;
    let mut page = Vec::new();
    for hit in hits {
        if page.len() >= limit {
            break;
        }
        if privacy.reason(&root, &hit.0.hash).is_some() {
            left_out += 1;
        } else {
            page.push(hit);
        }
    }
    if !args.is_set("full") {
        search::excerpts(&root, &search::Query::parse(&query), loose, page.iter_mut().map(|(hit, _)| hit))?;
    }
    let known = records::by_hash(&root, page.iter().map(|(hit, _)| hit.hash.as_str()));
    let ratings = records::shared(&root);
    let descriptions = root.join(crate::VISION_DESC_DIR_NAME);
    let (budget, raw, full) = (args.number("budget", 6000)?, args.raw(), args.is_set("full"));
    let mut used = 0;
    let mut shown = Vec::new();
    for (hit, image) in &page {
        let body = if full {
            known.get(&hit.hash).map(|record| record.description.clone()).unwrap_or_else(|| {
                fs::read_to_string(descriptions.join(format!("{}.txt", hit.hash))).unwrap_or_default()
            })
        } else {
            hit.snippet.clone().unwrap_or_default()
        };
        let body = if raw || full {
            maybe_redact(&body, raw)
        } else {
            let mut whole = fs::read_to_string(text_index::text_file_path(&text_dir_path(&root), &hit.hash)).unwrap_or_default();
            if let Some(record) = known.get(&hit.hash) {
                // The tags as the search index has them, or every word before a comma is one the whole does not hold.
                whole = format!("{}\n{}\n{}\n{}\n{whole}\n{}", record.title, record.app_or_site, record.location, record.description, record.tags.join(", "));
            } else {
                whole.push_str(&fs::read_to_string(descriptions.join(format!("{}.txt", hit.hash))).unwrap_or_default());
            }
            whole.push_str(&image.last_known_path);
            redact::redact_part(&body, &whole)
        };
        let body = privacy.clean(&hit.hash, body);
        let chars = body.chars().count();
        if budget > 0 && used + chars > budget && !shown.is_empty() {
            break;
        }
        used += chars;
        shown.push((hit, image, body));
    }
    let rating_of = |hash: &str| ratings.get(hash).map(|rated| rated.rating);

    if args.json() {
        let listed: Vec<_> = shown
            .iter()
            .map(|(hit, image, body)| {
                let mut entry = image_json(&hit.hash, image, known.get(&hit.hash), rating_of(&hit.hash), raw);
                entry["absolutePath"] = serde_json::json!(root.join(&image.last_known_path).to_string_lossy());
                entry[if full { "description" } else { "excerpt" }] = serde_json::json!(body);
                entry
            })
            .collect();
        let payload = serde_json::json!({
            "query": query, "matched": matched, "shown": shown.len(), "privateLeftOut": left_out, "someWordsOnly": loose,
            "redacted": !raw, "images": listed,
        });
        println!("{}", serde_json::to_string_pretty(&payload).unwrap_or_default());
        return Ok(());
    }
    println!("{} matched · {} shown{}", matched, shown.len(), if raw { " · RAW" } else { "" });
    if loose {
        println!("no image has every word — these have some of them");
    }
    say_left_out(left_out);
    println!();
    for (position, (hit, image, body)) in shown.iter().enumerate() {
        println!(
            "[{}] {} · {} · {}{}",
            position + 1,
            image_time(image).map(text_index::format_datetime).unwrap_or_default(),
            hit.hash,
            image.category.as_deref().unwrap_or("Unclassified"),
            rating_of(&hit.hash).map(|rating| format!(" · rated {}", rating.key())).unwrap_or_default()
        );
        println!("     {}", image.last_known_path);
        if let Some(record) = known.get(&hit.hash) {
            if !record.title.is_empty() {
                println!("     title: {}", maybe_redact(&record.title, raw));
            }
            if !record.tags.is_empty() {
                println!("     tags: {}", words(&record.tags, raw).join(", "));
            }
        }
        println!("     {body}\n");
    }
    Ok(())
}

fn cmd_image(args: &Args) -> Result<(), String> {
    let target = args.positional.first().ok_or_else(|| "image needs a hash or a path".to_string())?;
    let root = resolve_root(args)?;
    let config = library(&root)?;
    let (hash, image) = match config.images.get_key_value(target.as_str()) {
        Some(found) => found,
        None => named_by_path(config.images.iter().map(|(hash, image)| ((hash, image), image.last_known_path.as_str())), target)?,
    };
    let raw = args.raw();
    let record = records::by_hash(&root, [hash.as_str()]).remove(hash);
    let rating = records::shared(&root).get(hash).map(|rated| rated.rating);
    let description = record.as_ref().map(|record| record.description.clone()).or_else(|| {
        fs::read_to_string(root.join(crate::VISION_DESC_DIR_NAME).join(format!("{hash}.txt"))).ok()
    });
    let description = maybe_redact(&description.unwrap_or_default(), raw);
    let text = fs::read_to_string(text_index::text_file_path(&text_dir_path(&root), hash)).unwrap_or_default();
    let text = maybe_redact(&text, raw);
    let privacy = Privacy::load(&root, args)?;
    let private = privacy.reason(&root, hash);
    let (text, description) = (privacy.clean(hash, text), privacy.clean(hash, description));

    if args.json() {
        let mut entry = image_json(hash, image, record.as_ref(), rating, raw);
        entry["absolutePath"] = serde_json::json!(root.join(&image.last_known_path).to_string_lossy());
        entry["description"] = serde_json::json!(description);
        entry["text"] = serde_json::json!(text);
        entry["visible"] = serde_json::json!(record.as_ref().map(|record| &record.facts));
        if let Some(reason) = &private {
            withhold(&mut entry, reason);
        }
        println!("{}", serde_json::to_string_pretty(&entry).unwrap_or_default());
        return Ok(());
    }
    println!("{hash}  {}", image_time(image).map(text_index::format_datetime).unwrap_or_default());
    println!("{}", root.join(&image.last_known_path).display());
    println!("category: {}", image.category.as_deref().unwrap_or("Unclassified"));
    println!("rating: {}", rating.map_or("not rated yet", records::Rating::key));
    if let Some(reason) = &private {
        println!("private: {reason}\n\n{}", withheld(reason));
        return Ok(());
    }
    if let Some(record) = &record {
        for (label, value) in [("title", &record.title), ("app", &record.app_or_site), ("location", &record.location)] {
            if !value.is_empty() {
                println!("{label}: {}", maybe_redact(value, raw));
            }
        }
        println!("tags: {}", words(&record.tags, raw).join(", "));
    }
    println!("\n{}", if description.is_empty() { "(not described yet)" } else { &description });
    if !text.trim().is_empty() {
        println!("\n--- on screen ---\n{text}");
    }
    Ok(())
}

fn cmd_search(args: &Args) -> Result<(), String> {
    let query = args.positional.join(" ");
    if query.trim().is_empty() {
        return Err("search needs a query. `icat search \"webview2 cdp\"`".to_string());
    }
    let root = resolve_root(args)?;
    let index = load_or_build(&root, args)?;
    let mut options = query_options(args, query.clone())?;
    let texts = text_dir_path(&root);
    // Private hits are dropped after ranking, so everything is ranked and the list is filled from what is left.
    let limit = if options.limit == 0 { usize::MAX } else { options.limit };
    options.limit = 0;
    let mut outcome = text_index::search(&index, &options, Some(&texts));
    let privacy = Privacy::load(&root, args)?;
    let (mut kept, mut left_out) = (0, 0);
    outcome.hits.retain(|hit| {
        if kept >= limit {
            return false;
        }
        let private = privacy.reason(&root, &hit.hash).is_some();
        if private {
            left_out += 1;
        } else {
            kept += 1;
        }
        !private
    });

    let budget = args.number("budget", 6000)?;
    let snippet_width = args.number("snippet", 300)?;
    let full = args.is_set("full");
    let raw = args.raw();

    let mut used = 0usize;
    let mut shown = 0usize;
    let mut rendered: Vec<(usize, String, Vec<String>)> = Vec::new();

    for (position, hit) in outcome.hits.iter().enumerate() {
        let text = fs::read_to_string(text_index::text_file_path(&texts, &hit.hash)).unwrap_or_default();
        // The whole is cleaned before it is cut: an excerpt can lose the "password:" that a rule goes by.
        let text = privacy.clean(&hit.hash, maybe_redact(&text, raw));
        let keywords = keywords(&hit.terms, &text, raw);
        let body = if full { text } else { text_index::snippet(&text, &collect_terms(&options.query), snippet_width) };
        if budget > 0 && used + body.chars().count() > budget && shown > 0 {
            break;
        }
        used += body.chars().count();
        shown += 1;
        rendered.push((position, body, keywords));
    }

    let dropped = outcome.hits.len() - shown;

    if args.json() {
        let hits: Vec<serde_json::Value> = rendered
            .iter()
            .map(|(position, body, keywords)| {
                let hit = &outcome.hits[*position];
                serde_json::json!({
                    "hash": hit.hash,
                    "path": hit.path,
                    "at": text_index::format_datetime(hit.ts),
                    "score": hit.score,
                    "chars": hit.chars,
                    "rank": rank_name(hit.rank),
                    "keywords": keywords,
                    "exactDupes": hit.exact_dupes,
                    "nearDupes": hit.near_dupes,
                    "text": body,
                })
            })
            .collect();
        let payload = serde_json::json!({
            "query": query,
            "matched": outcome.matched,
            "shown": shown,
            "droppedForBudget": dropped,
            "privateLeftOut": left_out,
            "budget": budget,
            "charsUsed": used,
            "unknownTerms": outcome.unknown_terms,
            "phraseChecked": outcome.phrase_checked,
            "phraseCapped": outcome.phrase_capped,
            "redacted": !raw,
            "hits": hits,
        });
        println!("{}", serde_json::to_string_pretty(&payload).unwrap_or_default());
        return Ok(());
    }

    println!(
        "{} matched · {shown} shown{} · {used} chars{}",
        outcome.matched,
        if dropped > 0 {
            format!(" · {dropped} held back by --budget {budget}")
        } else {
            String::new()
        },
        if raw { " · RAW" } else { "" }
    );
    if outcome.no_searchable_terms {
        println!(
            "nothing was searched for: every word in that query is a stopword or shorter than {} \
             characters, so none of them are in the index. This is not the same as finding nothing.",
            text_index::MIN_TOKEN_LEN
        );
    }
    say_left_out(left_out);
    if !outcome.unknown_terms.is_empty() {
        println!("never on screen: {}", outcome.unknown_terms.join(", "));
    }
    if outcome.phrase_capped {
        println!(
            "phrase verified against the top {} candidates only",
            outcome.phrase_checked
        );
    }
    println!();

    for (position, body, keywords) in rendered {
        let hit = &outcome.hits[position];
        let mut badges = Vec::new();
        if hit.rank == text_index::RANK_NEAR_DUPE {
            badges.push("near-dupe".to_string());
        }
        if hit.exact_dupes > 0 {
            badges.push(format!("+{} identical", hit.exact_dupes));
        }
        if hit.near_dupes > 0 {
            badges.push(format!("+{} near", hit.near_dupes));
        }
        println!(
            "[{}] {} · {} · {:.1}{}",
            position + 1,
            text_index::format_datetime(hit.ts),
            hit.hash,
            hit.score,
            if badges.is_empty() {
                String::new()
            } else {
                format!(" · {}", badges.join(", "))
            }
        );
        println!("     {}", hit.path);
        if !keywords.is_empty() {
            println!("     kw: {}", keywords.join(", "));
        }
        println!("     {body}");
        println!();
    }

    Ok(())
}

fn collect_terms(query: &str) -> Vec<String> {
    text_index::split_query(query).0
}

fn rank_name(rank: u8) -> &'static str {
    match rank {
        text_index::RANK_EXACT_DUPE => "exact-dupe",
        text_index::RANK_NEAR_DUPE => "near-dupe",
        _ => "representative",
    }
}

fn cmd_timeline(args: &Args) -> Result<(), String> {
    let root = resolve_root(args)?;
    let index = load_or_build(&root, args)?;
    let options = query_options(args, String::new())?;
    let width = args.number("bucket", text_index::DEFAULT_BUCKET_HOURS as usize)? as u32;
    let topics_file = topics::load(&root);
    let mut buckets = topics::timeline_with_topics(&index, &options, width, &topics_file);
    if !args.raw() {
        for bucket in buckets.iter_mut() {
            for list in [&mut bucket.terms, &mut bucket.notable, &mut bucket.topics] {
                *list = redact::plain_words(list);
            }
        }
    }
    if !args.is_set("hashes") {
        for bucket in buckets.iter_mut() {
            bucket.hashes.clear();
        }
    }

    if args.json() {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "bucketHours": width,
                "buckets": buckets,
            }))
            .unwrap_or_default()
        );
        return Ok(());
    }

    if buckets.is_empty() {
        println!("No documents in range.");
        return Ok(());
    }

    let named = buckets.iter().filter(|bucket| !bucket.topics.is_empty()).count();
    println!(
        "{} buckets at {}h{}\n",
        buckets.len(),
        width,
        if named > 0 {
            format!(" · {named} named")
        } else {
            String::new()
        }
    );
    for bucket in &buckets {
        println!(
            "{:<22} {:>5} img{} ({} rep, {} exact, {} near) · {} chars",
            bucket.id,
            bucket.images,
            // Said plainly, because the topics printed underneath describe the WHOLE bucket while
            // these counts describe only the part your range let through.
            if bucket.partial {
                format!(" of {}", bucket.members)
            } else {
                String::new()
            },
            bucket.representatives,
            bucket.exact_dupes,
            bucket.near_dupes,
            human_count(bucket.chars)
        );
        // Topics first when they exist: they are the answer to "what was this about", and the
        // statistical terms are the raw material they were made from. Both are printed, because the
        // terms carry exact spellings (identifiers, error strings) that a topic phrase smooths away.
        if !bucket.topics.is_empty() {
            println!(
                "{:<22} {}{}",
                "",
                bucket.topics.join(" · "),
                if bucket.topics_stale { "   (stale — bucket changed)" } else { "" }
            );
        }
        if !bucket.notable.is_empty() {
            println!("{:<22} {}", "", bucket.notable.join(", "));
        }
        if !bucket.terms.is_empty() {
            println!("{:<22} kw: {}", "", bucket.terms.join(", "));
        }
    }
    Ok(())
}

/// Names each time bucket with the local model. One call per bucket — see `topics.rs` for why this
/// is per bucket and not per image.
fn cmd_topics(args: &Args) -> Result<(), String> {
    let root = resolve_root(args)?;
    let width = args.number("bucket", text_index::DEFAULT_BUCKET_HOURS as usize)? as u32;
    let file = topics::load(&root);

    if args.is_set("vocabulary") {
        let (topic_list, notable) = topics::vocabulary(&file, width);
        let clean = |names: Vec<(String, usize)>| -> Vec<(String, usize)> {
            names.into_iter().filter_map(|(name, count)| Some((words(&[name], args.raw()).pop()?, count))).collect()
        };
        let (topic_list, notable) = (clean(topic_list), clean(notable));
        if args.json() {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "bucketHours": width,
                    "topics": topic_list,
                    "notable": notable,
                }))
                .unwrap_or_default()
            );
            return Ok(());
        }
        if topic_list.is_empty() {
            println!("No topics at {width}h yet. Run `icat topics --bucket {width}`.");
            return Ok(());
        }
        println!("Topics ({} distinct, by buckets using them)", topic_list.len());
        for (name, count) in topic_list.iter().take(40) {
            println!("  {count:>3}  {name}");
        }
        println!("\nNamed things ({} distinct)", notable.len());
        for (name, count) in notable.iter().take(40) {
            println!("  {count:>3}  {name}");
        }
        return Ok(());
    }

    let index = load_or_build(&root, args)?;
    if index.docs.is_empty() {
        return Err("nothing is indexed yet".to_string());
    }
    let texts = text_dir_path(&root);
    // `--from`/`--to` choose WHICH buckets get named; they never narrow what a bucket is about.
    // `timeline` fills membership from the whole corpus, so a bucket only half inside the range is
    // still described — and fingerprinted — as the whole bucket it is. Ignoring these flags here
    // meant `icat topics --from 7d` quietly queued every bucket in the library, at a model call
    // and ~12s each.
    let options = query_options(args, String::new())?;
    let buckets = text_index::timeline(&index, &options, width, true);
    let mut pending: Vec<text_index::Bucket> = topics::pending(&buckets, &file, width, args.is_set("force"))
        .into_iter()
        .cloned()
        .collect();

    let limit = args.number("limit", 0)?;
    let total_pending = pending.len();
    if limit > 0 {
        pending.truncate(limit);
    }

    // With `--json` the answer is all there is on stdout, and how it is getting on goes beside it.
    let say = |line: String| if args.json() { eprintln!("{line}") } else { println!("{line}") };
    let report = |named: usize, failed: usize, left: usize| {
        if args.json() {
            let counts = serde_json::json!({ "bucketHours": width, "named": named, "failed": failed, "stillPending": left });
            println!("{}", serde_json::to_string_pretty(&counts).unwrap_or_default());
        }
    };
    if pending.is_empty() {
        say(format!("Every bucket at {width}h already has topics."));
        report(0, 0, 0);
        return Ok(());
    }
    if file.unreadable.is_some() {
        // Refused, and says why — before a model call is spent on an answer that could not be saved.
        topics::save(&root, &file)?;
    }

    // Settings are read the same way the GUI reads them, so the CLI cannot end up talking to a
    // different endpoint or model than the panel does.
    let settings = load_cli_settings()?;
    let endpoint = vision_endpoint(&settings);
    let model = vision_model(&settings);
    let api_key = vision_api_key(&settings);
    // Part one of the idle lease — the `ttl` stamped on every request, which only ever shortens a
    // load THIS process caused. The ownership tracking and keep-alive halves are GUI concerns (they
    // need an app handle and a live window); a CLI run is short-lived and wants exactly this.
    apply_idle_ttl(&settings);

    say(format!("Naming {} of {total_pending} buckets at {width}h with {model}…", pending.len()));

    let agent = vision::build_agent();
    let total = pending.len();
    let mut failures = 0usize;

    for (position, bucket) in pending.iter().enumerate() {
        let (prompt, sampled) = topics::prepare(
            bucket,
            |hash| fs::read_to_string(text_index::text_file_path(&texts, hash)).ok(),
            |hash| index.doc_by_hash(hash).map(|(_, doc)| doc.terms.clone()).unwrap_or_default(),
            |hash| {
                index
                    .doc_by_hash(hash)
                    .map(|(_, doc)| text_index::format_datetime(doc.ts))
                    .unwrap_or_default()
            },
            topics::DEFAULT_PROMPT_BUDGET,
        );
        if sampled == 0 {
            failures += 1;
            eprintln!("  [{}/{total}] {} — no readable text", position + 1, bucket.id);
            continue;
        }

        match topics::ask(&agent, &endpoint, &model, api_key.as_deref(), &prompt) {
            Ok((topic_list, notable)) => {
                let line = format!("  [{}/{total}] {}  {}", position + 1, bucket.id, words(&topic_list, args.raw()).join(" · "));
                // Per bucket, not at the end: each one cost a model call, and a run interrupted at
                // forty should keep forty. Before the line is printed, which is where a closed pipe ends it.
                topics::keep(&root, width, bucket, topic_list, notable, sampled, &model, &now_iso())?;
                say(line);
            }
            Err(error) => {
                failures += 1;
                eprintln!("  [{}/{total}] {} — {error}", position + 1, bucket.id);
            }
        }
    }

    say(format!(
        "Named {} of {total}{}.",
        total - failures,
        if failures > 0 { format!(", {failures} failed") } else { String::new() }
    ));
    if limit > 0 && total_pending > total {
        say(format!("{} buckets still pending — run again to continue.", total_pending - total));
    }
    report(total - failures, failures, total_pending - total + failures);
    if failures == total { Err("No bucket was named.".to_string()) } else { Ok(()) }
}

/// The app's settings, read from disk. The GUI gets these through Tauri's app handle; with the
/// window closed there is no handle, and this is the same file it would have read.
fn load_cli_settings() -> Result<AppSettings, String> {
    let Some(path) = app_settings_path() else { return Ok(AppSettings::default()) };
    let settings = read_app_settings(&path);
    match &settings.unreadable {
        Some(error) => Err(format!("the app's settings cannot be read: {} ({error})", path.display())),
        None => Ok(settings),
    }
}

fn cmd_show(args: &Args) -> Result<(), String> {
    let target = args
        .positional
        .first()
        .ok_or_else(|| "show needs a hash or a path".to_string())?;
    let root = resolve_root(args)?;
    let index = load_or_build(&root, args)?;
    let texts = text_dir_path(&root);

    let (doc_index, doc) = match index.doc_by_hash(target) {
        Some(found) => found,
        None => named_by_path(index.docs.iter().enumerate().map(|(at, doc)| ((at, doc), doc.path.as_str())), target)
            .map_err(|error| format!("{error} (among the images with extracted text)"))?,
    };

    let raw = args.raw();
    let text = fs::read_to_string(text_index::text_file_path(&texts, &doc.hash))
        .map_err(|error| format!("no extracted text for {}: {error}", doc.hash))?;
    let privacy = Privacy::load(&root, args)?;
    let private = privacy.reason(&root, &doc.hash);
    // Whole, before anything is cut out of it: a value on the line under "Password:" is only one beside it.
    let clean = |hash: &str, text: &str| privacy.clean(hash, maybe_redact(text, raw));
    let body = private.as_deref().map_or_else(|| clean(&doc.hash, &text), withheld);
    let keywords = if private.is_some() { Vec::new() } else { keywords(&doc.terms, &body, raw) };

    let members = index.group_members(doc_index);
    let mut deltas: Vec<(String, Vec<String>)> = Vec::new();
    if args.is_set("group") {
        let read = |hash: &str| fs::read_to_string(text_index::text_file_path(&texts, hash)).unwrap_or_default();
        let first = &index.docs[members[0]].hash;
        let representative = clean(first, &read(first));
        for member in members.iter().skip(1) {
            let member_doc = &index.docs[*member];
            if privacy.reason(&root, &member_doc.hash).is_some() {
                continue;
            }
            let novel = text_index::novel_lines(&representative, &clean(&member_doc.hash, &read(&member_doc.hash)));
            if !novel.is_empty() {
                deltas.push((member_doc.hash.clone(), novel));
            }
        }
    }

    if args.json() {
        let mut payload = serde_json::json!({
            "hash": doc.hash,
            "path": doc.path,
            "at": text_index::format_datetime(doc.ts),
            "category": doc.category,
            "folder": doc.folder,
            "chars": doc.chars,
            "rank": rank_name(doc.rank),
            "keywords": keywords,
            "groupSize": members.len(),
            "redacted": !raw,
            "text": body,
            "novelLines": deltas.iter().map(|(hash, lines)| serde_json::json!({
                "hash": hash,
                "lines": lines,
            })).collect::<Vec<_>>(),
        });
        if let Some(reason) = &private {
            withhold(&mut payload, reason);
        }
        println!("{}", serde_json::to_string_pretty(&payload).unwrap_or_default());
        return Ok(());
    }

    println!("{}  {}", doc.hash, text_index::format_datetime(doc.ts));
    println!("{}", doc.path);
    println!(
        "{} · {} chars · {}{}",
        doc.category,
        doc.chars,
        rank_name(doc.rank),
        if members.len() > 1 {
            format!(" · group of {}", members.len())
        } else {
            String::new()
        }
    );
    if !keywords.is_empty() {
        println!("kw: {}", keywords.join(", "));
    }
    println!("{}", "-".repeat(72));
    println!("{body}");

    if args.is_set("group") {
        if deltas.is_empty() && members.len() > 1 {
            println!("\n(no group member added any line this one does not have)");
        }
        for (hash, lines) in deltas {
            println!("\n+ {hash} added:");
            for line in lines {
                println!("    {line}");
            }
        }
    }
    Ok(())
}

fn cmd_categorize(args: &Args) -> Result<(), String> {
    let category = args
        .flag("to")
        .ok_or_else(|| "categorize needs --to <category>".to_string())?
        .to_string();
    let root = resolve_root(args)?;

    let mut hashes: Vec<String> = args
        .all("hash")
        .iter()
        .flat_map(|value| value.split(',').map(str::trim).map(str::to_string))
        .filter(|value| !value.is_empty())
        .collect();

    let (mut matched, mut taken) = (0usize, 0usize);
    if let Some(query) = args.flag("query") {
        let index = load_or_build(&root, args)?;
        let mut options = query_options_for(args, query.to_string(), "until")?;
        options.limit = write_limit(args)?;
        // A copy left behind in the old category is not "everything the query matches".
        options.include_dupes = true;
        let outcome = text_index::search_all(&index, &options, Some(&text_dir_path(&root)));
        (matched, taken) = (outcome.matched, outcome.hits.len());
        hashes.extend(outcome.hits.iter().map(|hit| hit.hash.clone()));
    }

    hashes.sort();
    hashes.dedup();
    if hashes.is_empty() {
        return Err("nothing to categorize. Pass --hash <h> or --query <q>.".to_string());
    }

    // Cross-process: the GUI and image-viewer-tauri write this same sidecar. Held across the whole
    // read-modify-write, exactly as `assign_category` does.
    let _lock = SidecarLock::acquire(&root);
    let mut config = library(&root)?;
    if !config.categories.iter().any(|item| item == &category) {
        return Err(format!(
            "category `{category}` does not exist. Create it in the app first — the CLI does not \
             invent categories, so a typo cannot silently fork your taxonomy."
        ));
    }

    let stamp = now_iso();
    let mut changed = 0usize;
    let mut missing = 0usize;
    for hash in &hashes {
        match config.images.get_mut(hash) {
            Some(record) => {
                if record.category.as_deref() == Some(category.as_str()) {
                    continue;
                }
                record.category = Some(category.clone());
                // The one mark the rules leave alone: any other is decided again at the next scan.
                record.classified_by = Some(history::BY_HAND.to_string());
                record.classified_at = Some(stamp.clone());
                changed += 1;
            }
            None => missing += 1,
        }
    }
    if missing == hashes.len() {
        return Err(format!("none of the {missing} hashes is in this library"));
    }
    // As the app does: a frame filed under K-pop teaches its title, and the rest of that video follows.
    let (learned, joined) =
        if category == kpop::KPOP_CATEGORY { learn_from_hand_sorting(&root, &mut config)? } else { Default::default() };
    save_library_config(&root, &config)?;

    if args.json() {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "category": category,
                "queryMatched": matched,
                "queryTaken": taken,
                "requested": hashes.len(),
                "changed": changed,
                "unchanged": hashes.len() - changed - missing,
                "unknownHashes": missing,
                "learnedTitles": learned,
                "joinedKpop": joined,
            }))
            .unwrap_or_default()
        );
    } else {
        if matched > taken {
            println!("`--query` matched {matched} images; the best {taken} were taken.");
        } else if matched > 0 {
            println!("`--query` matched {matched} images; all of them were taken.");
        }
        println!(
            "{changed} of {} images set to `{category}`{}",
            hashes.len(),
            if missing > 0 {
                format!(" · {missing} hashes are not in this library")
            } else {
                String::new()
            }
        );
        if !learned.is_empty() {
            println!(
                "Learned {} from them, and {} followed into `{category}`: {}",
                plural(learned.len(), "title", "titles"),
                plural(joined.len(), "more image", "more images"),
                learned.join(" · ")
            );
        }
        println!("The index now describes the previous categories — rerun `icat index` to refresh it.");
    }
    Ok(())
}

fn cmd_extract(args: &Args) -> Result<(), String> {
    let root = resolve_root(args)?;
    let force = args.is_set("force");
    let limit = args.number("limit", 0)?;

    // With `--json` the answer is all there is on stdout, and how it is getting on goes beside it.
    let say = |line: String| if args.json() { eprintln!("{line}") } else { println!("{line}") };
    let report = |extracted: usize, failed: usize, documents: Option<usize>| {
        if args.json() {
            let counts = serde_json::json!({ "extracted": extracted, "failed": failed, "indexed": documents });
            println!("{}", serde_json::to_string_pretty(&counts).unwrap_or_default());
        }
    };

    let view = scan_and_reconcile(&root)?;
    let config = library(&root)?;
    let texts = text_dir_path(&root);
    fs::create_dir_all(&texts).map_err(|error| format!("Failed to create text folder: {error}"))?;

    let categories = indexed_categories(&config);
    let mut pending: Vec<(String, String, String)> = pending_text_extraction(&view, &config, force)
        .into_iter()
        // The extraction pass itself is category-blind, but a run fired from here is about the
        // search corpus, so it follows the same scope the index does.
        .filter(|image| {
            args.is_set("all-categories")
                || image
                    .category
                    .as_ref()
                    .map(|category| categories.contains(category))
                    .unwrap_or(false)
        })
        .map(|image| (image.hash.clone(), image.path.clone(), image.name.clone()))
        .collect();
    drop(config);

    if limit > 0 {
        pending.truncate(limit);
    }

    if pending.is_empty() {
        say("Nothing to extract.".to_string());
        report(0, 0, None);
        return Ok(());
    }

    say(format!("Extracting text from {}…", plural(pending.len(), "image", "images")));
    let total = pending.len();
    let mut results: Vec<(String, u32)> = Vec::new();
    let mut failures = 0usize;

    for (position, (hash, path, name)) in pending.iter().enumerate() {
        match crate::ocr::extract_image_text(Path::new(path)) {
            Ok(text) => {
                let target = text_index::text_file_path(&texts, hash);
                match fs::write(&target, &text) {
                    Ok(()) => results.push((hash.clone(), text.chars().count() as u32)),
                    Err(error) => {
                        failures += 1;
                        eprintln!("  {name}: failed to save text ({error})");
                    }
                }
            }
            Err(error) => {
                failures += 1;
                eprintln!("  {name}: {error}");
            }
        }
        if results.len() >= 250 {
            commit_extraction_results(&root, &mut results)?;
        }
        if (position + 1) % 100 == 0 || position + 1 == total {
            eprintln!("  {}/{}", position + 1, total);
        }
    }
    commit_extraction_results(&root, &mut results)?;

    say(format!(
        "Extracted {} of {total}{}.",
        total - failures,
        if failures > 0 { format!(", {failures} failed") } else { String::new() }
    ));
    if failures == total {
        report(0, failures, None);
        return Err("No text was extracted.".to_string());
    }

    // The new text makes the index stale by construction; rebuilding here rather than on the next
    // query keeps the cost inside the run that caused it.
    let index = build_text_index_for(&root)?;
    text_index::save(&root, &index)?;
    say(format!("Index rebuilt: {} documents.", index.report.docs));
    report(total - failures, failures, Some(index.report.docs));
    Ok(())
}

/// Says how a long pass is getting on, at most every few seconds.
fn reporter(what: &'static str) -> impl Fn(usize, usize) + Sync {
    let started = std::time::Instant::now();
    let said = std::sync::Mutex::new(std::time::Instant::now());
    move |done, total| {
        let Ok(mut said) = said.lock() else { return };
        if said.elapsed().as_secs() < 10 && done < total {
            return;
        }
        *said = std::time::Instant::now();
        let minutes = started.elapsed().as_secs_f64() / 60.0;
        // Not `println!`: a run of hours does not end because nobody reads how it is getting on.
        let _ = writeln!(std::io::stdout(), "{} {what} {done}/{total}  {:.0}/min", now_iso(), done as f64 / minutes.max(0.001));
    }
}

/// `icat sort`: the second step of analysis, over everything Describe has written.
fn cmd_sort(args: &Args) -> Result<(), String> {
    let root = resolve_root(args)?;
    let images = crate::images_by_age(&library(&root)?);
    if args.is_set("use") {
        // Text amount, levels, marks and where each image is come from the library's own file.
        crate::note_history(&root, &library(&root)?)?;
        println!("{} labels changed.", crate::sorting::use_answers(&root)?);
        return Ok(());
    }
    if let Some(merge) = args.flag("merge") {
        let (from, into) = merge.split_once('=').ok_or("--merge \"old topic=new topic\" (nothing after = drops it, the same name takes a merge back)")?;
        crate::type_edits::apply(&root, &crate::type_edits::Edit::Topic { name: from.trim().to_string(), becomes: into.trim().to_string() })?;
        println!("{} -> {}", from.trim(), into.trim());
        return Ok(());
    }
    if args.is_set("status") {
        let overview = crate::sorting::overview(&root, &images)?;
        println!("{} sorted, {} waiting, {} faces measured, in use: {}", overview.sorted, overview.waiting, overview.faces, overview.in_use);
        for (name, hashes) in &overview.types {
            println!("  {:>6}  {name}", hashes.len());
        }
        let people: Vec<String> = overview.people.iter().map(|(name, hashes)| format!("{name} {}", hashes.len())).collect();
        println!(
            "People: {}. Streamers: {}. With a place: {}. Without a topic: {}.",
            people.join(", "), overview.streamers.len(), overview.with_place, overview.without_topic
        );
        let top: Vec<String> = overview.topics.iter().take(60).map(|(name, hashes)| format!("{name} {}", hashes.len())).collect();
        println!("{} topics: {}", overview.topics.len(), top.join(", "));
        return Ok(());
    }
    let settings = load_cli_settings()?;
    apply_idle_ttl(&settings);
    let server = crate::sorting::Server { endpoint: vision_endpoint(&settings), model: vision_model(&settings), api_key: vision_api_key(&settings) };
    let begin_with = match args.flag("begin-with") {
        Some(path) => serde_json::from_str(&fs::read_to_string(path).map_err(|e| format!("{path}: {e}"))?).map_err(|e| format!("{path}: {e}"))?,
        None => HashMap::new(),
    };
    let outcome = crate::sorting::run(&root, &images, &server, args.number("limit", 0)?, &begin_with, &|| false, &reporter("sorted"))?;
    println!("{} sorted, {} without an answer, {} were waiting.", outcome.sorted, outcome.failed, outcome.waiting);
    outcome.stopped.map_or(Ok(()), Err)
}

/// `icat types`: the list of types, and changing it.
fn cmd_types(args: &Args) -> Result<(), String> {
    use crate::type_edits::{self, Edit};
    let root = resolve_root(args)?;
    let types = crate::sorting::types(&crate::sorting::open(&root)?)?;
    let key = |name: &str| {
        let wanted = name.trim().to_lowercase();
        types.iter().find(|kind| kind.name.to_lowercase() == wanted).map(|kind| kind.key.clone()).ok_or(format!("There is no type \"{}\".", name.trim()))
    };
    let two = |text: &str| text.split_once('=').map(|(a, b)| (a.trim().to_string(), b.trim().to_string())).ok_or(format!("\"{text}\": write it as \"old=new\"."));
    let edit = if let Some(rename) = args.flag("rename") {
        let (old, name) = two(rename)?;
        Edit::Rename { key: key(&old)?, name, covers: args.flag("covers").unwrap_or_default().to_string() }
    } else if let Some(merge) = args.flag("merge") {
        let (old, into) = two(merge)?;
        Edit::Merge { key: key(&old)?, into: key(&into)? }
    } else if let Some(name) = args.flag("add") {
        let from = args.flag("from").unwrap_or_default().split(',').filter(|name| !name.trim().is_empty()).map(key).collect::<Result<Vec<_>, _>>()?;
        let (covers, topic) = (args.flag("covers").unwrap_or_default(), args.flag("topic").unwrap_or_default());
        if args.is_set("try") {
            let settings = load_cli_settings()?;
            apply_idle_ttl(&settings);
            let server = crate::sorting::Server { endpoint: vision_endpoint(&settings), model: vision_model(&settings), api_key: vision_api_key(&settings) };
            let tried = type_edits::try_type(&root, &server, name, covers, topic, &from)?;
            let share = tried.moved.len() as f64 / tried.asked.max(1) as f64;
            println!("{} of {} asked would move: about {:.0} of {}.", tried.moved.len(), tried.asked, share * tried.of as f64, tried.of);
            println!("{}", tried.moved.join("\n"));
            return Ok(());
        }
        Edit::Add { name: name.to_string(), covers: covers.to_string(), topic: topic.to_string(), from }
    } else if args.is_set("undo") {
        println!("Undone: {}", type_edits::undo(&root)?);
        return Ok(());
    } else {
        for kind in &types {
            println!("  {}: {}", kind.name, kind.covers);
        }
        for made in type_edits::made(&crate::sorting::open(&root)?)? {
            println!("{}  {}{}{}", made.at, made.says, if made.undone { " (undone)" } else { "" }, if made.asking > 0 { format!(", {} images still to ask about", made.asking) } else { String::new() });
        }
        return Ok(());
    };
    println!("{}.", type_edits::apply(&root, &edit)?);
    Ok(())
}

/// `icat faces`: how big the biggest face in each image is.
fn cmd_faces(args: &Args) -> Result<(), String> {
    let root = resolve_root(args)?;
    let model = app_settings_path().and_then(|path| Some(path.parent()?.join("320n.onnx"))).filter(|path| path.exists());
    let model = model.ok_or("The NudeNet model is not downloaded (Settings in the app).")?;
    let mut images: Vec<(String, PathBuf)> =
        library(&root)?.images.iter().map(|(hash, record)| (hash.clone(), root.join(&record.last_known_path))).collect();
    images.sort();
    let (measured, unreadable) = crate::sorting::measure_faces(&root, &images, &model, &|| false, &reporter("faces"))?;
    println!("{measured} measured, {unreadable} could not be read.");
    Ok(())
}

/// `icat blank`: marks the images with nothing in them, as every scan does, and lists all that are marked.
fn cmd_blank(args: &Args) -> Result<(), String> {
    let root = resolve_root(args)?;
    let config = library(&root)?;
    let thumbnails = root.join(crate::THUMBNAIL_DIR_NAME);
    let pictures: Vec<crate::blank::Picture> = config
        .images
        .iter()
        .map(|(hash, record)| crate::blank::Picture {
            hash: hash.clone(),
            thumbnail: thumbnails.join(format!("{hash}.jpg")),
            original: root.join(&record.last_known_path),
        })
        .collect();
    let (measured, marked) = crate::blank::mark_blank(&root, &pictures)?;
    let marks = crate::history::marked(&root)?;
    let mut paths: Vec<&str> = config
        .images
        .iter()
        .filter(|(hash, _)| marks.get(*hash).is_some_and(|mark| mark == crate::blank::MARK))
        .map(|(_, record)| record.last_known_path.as_str())
        .collect();
    paths.sort_unstable();
    for path in &paths {
        println!("{path}");
    }
    println!("{measured} new images looked at, {marked} newly marked blank, {} in all.", paths.len());
    Ok(())
}

/// `icat private`: looks through what is new, or lists what was found. Prints no text of any screen.
fn cmd_private(args: &Args) -> Result<(), String> {
    use crate::private_info;
    let root = resolve_root(args)?;
    let trouble = if args.is_set("list") {
        None
    } else {
        let settings = load_cli_settings()?;
        apply_idle_ttl(&settings);
        let server = crate::sorting::Server { endpoint: vision_endpoint(&settings), model: vision_model(&settings), api_key: vision_api_key(&settings) };
        let outcome = private_info::run(&root, &server, &|| false, &reporter("asked"))?;
        println!(
            "{} images looked through, {} judged by the model, {} still waiting, {} labels changed.",
            outcome.looked, outcome.asked, outcome.waiting, outcome.changed
        );
        outcome.stopped
    };
    let config = load_library_config(&root);
    for field in [private_info::FIELD, private_info::MONEY] {
        let found = private_info::found(&root, field)?;
        let mut counts: std::collections::BTreeMap<&str, usize> = Default::default();
        for (value, hash) in &found {
            *counts.entry(value).or_insert(0) += 1;
            if args.is_set("list") {
                println!("{field}: {value}  {hash}  {}", config.images.get(hash).map_or("", |image| image.last_known_path.as_str()));
            }
        }
        for (value, count) in counts {
            println!("{count:>6}  {field}: {value}");
        }
    }
    trouble.map_or(Ok(()), Err)
}

/// `icat history`: the overview, one image's past, or going back.
fn cmd_history(args: &Args) -> Result<(), String> {
    let root = resolve_root(args)?;
    let print = |value: serde_json::Value| println!("{}", serde_json::to_string_pretty(&value).unwrap_or_default());
    let to_json = |error: serde_json::Error| error.to_string();
    if args.is_set("newest") {
        println!("{} labels are decided by the rules again.", crate::return_to_newest(&root)?);
        return Ok(());
    }
    if let Some(at) = args.flag("back") {
        let at = utc_moment(at)?;
        let plan = crate::go_back_to(&root, &at, args.is_set("allow-milder"), args.is_set("apply"))?;
        if args.json() {
            print(serde_json::to_value(&plan).map_err(to_json)?);
            return Ok(());
        }
        println!("{} {} labels to {at}:", if plan.applied { "Put back" } else { "Would put back" }, plan.changed);
        for change in &plan.moves {
            let name = |label: &Option<String>| label.clone().unwrap_or_else(|| "nothing".to_string());
            println!("  {:>6}  {} -> {}", change.count, name(&change.from), name(&change.to));
        }
        println!(
            "Left as they are: {} set by hand, {} that would become milder, {} newer than that.",
            plan.kept_by_hand, plan.kept_level, plan.newer
        );
        return Ok(());
    }
    if let Some(hash) = args.positional.first() {
        for change in crate::history::of_image(&root, hash)? {
            let name = |label: &Option<String>| label.clone().unwrap_or_else(|| "-".to_string());
            println!(
                "{}  {:<8}  {} ({}) -> {} ({})",
                change.at, change.field, name(&change.old), name(&change.old_by), name(&change.new), name(&change.new_by)
            );
        }
        return Ok(());
    }
    print(serde_json::to_value(crate::history::overview(&root)?).map_err(to_json)?);
    Ok(())
}

fn cmd_folders(args: &Args) -> Result<(), String> {
    let root = resolve_root(args)?;

    if let Some(path) = args.flag("add") {
        // Adding a source folder changes what the whole app sees, not just this index — so it is
        // announced rather than done quietly, and it goes through the app's own command so the
        // "direct subfolder of the root" rule is enforced in exactly one place.
        let view = crate::add_manual_source_folder(
            root.to_string_lossy().to_string(),
            path.to_string(),
        )?;
        println!("Added source folder `{path}`.");
        println!(
            "The library now has {} source folders and {} images. Run `icat extract` when you want \
             its text, then `icat index`.",
            view.source_folders.len(),
            view.images.len()
        );
        return Ok(());
    }

    if let Some(name) = args.flag("exclude") {
        let _lock = SidecarLock::acquire(&root);
        let mut config = load_library_config(&root);
        if !config.text_index_excluded_folders.iter().any(|item| item == name) {
            config.text_index_excluded_folders.push(name.to_string());
            save_library_config(&root, &config)?;
        }
        println!("`{name}` is now excluded from the text index. Run `icat index` to apply it.");
        return Ok(());
    }

    if let Some(name) = args.flag("include") {
        let _lock = SidecarLock::acquire(&root);
        let mut config = load_library_config(&root);
        config.text_index_excluded_folders.retain(|item| item != name);
        save_library_config(&root, &config)?;
        println!("`{name}` is indexed again. Run `icat index` to apply it.");
        return Ok(());
    }

    let view = scan_and_reconcile(&root)?;
    let config = load_library_config(&root);
    let excluded = &config.text_index_excluded_folders;

    if args.json() {
        let folders: Vec<serde_json::Value> = view
            .source_folders
            .iter()
            .map(|folder| {
                serde_json::json!({
                    "name": folder.name,
                    "images": folder.image_count,
                    "manual": folder.is_manual,
                    "indexed": !excluded.contains(&folder.name),
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({ "folders": folders })).unwrap_or_default()
        );
        return Ok(());
    }

    for folder in &view.source_folders {
        println!(
            "{:<40} {:>7} images  {}{}",
            folder.name,
            folder.image_count,
            if excluded.contains(&folder.name) { "excluded" } else { "indexed " },
            if folder.is_manual { " (manual)" } else { "" }
        );
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------

fn human_count(value: u64) -> String {
    if value >= 1_000_000 {
        format!("{:.1}M", value as f64 / 1_000_000.0)
    } else if value >= 1_000 {
        format!("{:.0}k", value as f64 / 1_000.0)
    } else {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn flags_take_values_but_switches_stay_switches() {
        let argv: Vec<String> = ["search", "webview2", "--from", "7d", "--json", "--limit", "5"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let args = Args::parse(&argv).unwrap();
        assert_eq!(args.command, "search");
        assert_eq!(args.positional, vec!["webview2".to_string()]);
        assert_eq!(args.flag("from"), Some("7d"));
        assert!(args.json());
        assert_eq!(args.number("limit", 20).unwrap(), 5);
    }

    #[test]
    fn inline_values_and_repeated_flags_both_work() {
        let argv: Vec<String> = ["search", "x", "--folder=A", "--folder", "B", "--budget=0"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let args = Args::parse(&argv).unwrap();
        assert_eq!(args.all("folder"), vec!["A".to_string(), "B".to_string()]);
        assert_eq!(args.number("budget", 6000).unwrap(), 0);
    }

    #[test]
    fn a_switch_before_another_switch_is_not_given_its_name_as_a_value() {
        let argv: Vec<String> = ["search", "x", "--dupes", "--json"].iter().map(|s| s.to_string()).collect();
        let args = Args::parse(&argv).unwrap();
        assert!(args.is_set("dupes"));
        assert!(args.json());
        assert_eq!(args.flag("dupes"), Some("true"));
    }

    // `--full` used to swallow `tauri`, leaving a one-word query and a confidently wrong answer.
    // Every switch must leave the words after it alone.
    #[test]
    fn a_switch_never_eats_a_following_query_word() {
        let argv: Vec<String> = ["search", "--full", "tauri", "webview2"].iter().map(|s| s.to_string()).collect();
        let args = Args::parse(&argv).unwrap();
        assert!(args.is_set("full"));
        assert_eq!(
            args.positional,
            vec!["tauri".to_string(), "webview2".to_string()],
            "both query words must survive the switch"
        );

        for switch in ["dupes", "all", "raw", "json", "group", "force", "hashes", "no-build"] {
            let argv: Vec<String> = ["search", &format!("--{switch}"), "needle"]
                .iter()
                .map(|s| s.to_string())
                .collect();
            let args = Args::parse(&argv).unwrap();
            assert_eq!(args.positional, vec!["needle".to_string()], "--{switch} ate the query");
        }
    }

    // A read pages at 20; a write must not. `categorize --query` inheriting the read default meant
    // a 1,471-match query silently edited 20 images and called that the match set.
    #[test]
    fn a_write_takes_every_match_unless_capped_on_purpose() {
        let parse = |tokens: &[&str]| {
            Args::parse(&tokens.iter().map(|s| s.to_string()).collect::<Vec<_>>()).unwrap()
        };

        let uncapped = parse(&["categorize", "--query", "tauri", "--to", "Archive"]);
        assert_eq!(write_limit(&uncapped).unwrap(), 0, "no cap asked for means all of them");
        assert_eq!(
            query_options_for(&uncapped, "tauri".into(), "until").unwrap().limit,
            20,
            "the shared builder still carries the READ default — which is exactly why the write \
             path has to override it rather than inherit it"
        );

        assert_eq!(write_limit(&parse(&["categorize", "-k", "5"])).unwrap(), 5);
        assert_eq!(write_limit(&parse(&["categorize", "--limit", "5"])).unwrap(), 5);
    }

    // `--to` names a CATEGORY in categorize and a TIME in search. Reading the category through the
    // time parser made `categorize --query … --to <Category>` fail outright, every time.
    #[test]
    fn categorize_reads_its_to_as_a_category_not_as_a_time() {
        let argv: Vec<String> = ["categorize", "--query", "tauri", "--to", "Archive", "--from", "7d"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let args = Args::parse(&argv).unwrap();

        let options = query_options_for(&args, "tauri".into(), "until")
            .expect("a category name must not be parsed as a time");
        assert_eq!(args.flag("to"), Some("Archive"), "the category survives untouched");
        assert!(options.from.is_some(), "--from still bounds the query");
        assert!(options.to.is_none(), "and no upper bound was asked for");

        // The upper bound is reachable, just under its own name.
        let argv: Vec<String> = ["categorize", "--query", "x", "--to", "Archive", "--until", "2026-08-03"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let args = Args::parse(&argv).unwrap();
        let options = query_options_for(&args, "x".into(), "until").unwrap();
        assert_eq!(
            text_index::format_datetime(options.to.unwrap()),
            "2026-08-03 23:59",
            "--until is inclusive of its own day, like --to is elsewhere"
        );

        // And the reading commands are unchanged.
        let argv: Vec<String> = ["search", "x", "--to", "2026-08-03"].iter().map(|s| s.to_string()).collect();
        let args = Args::parse(&argv).unwrap();
        assert!(query_options(&args, "x".into()).unwrap().to.is_some());
    }

    #[test]
    fn a_value_flag_still_takes_the_token_after_it() {
        let argv: Vec<String> = ["search", "needle", "--from", "7d", "--budget", "0", "--folder", "Root"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        let args = Args::parse(&argv).unwrap();
        assert_eq!(args.positional, vec!["needle".to_string()]);
        assert_eq!(args.flag("from"), Some("7d"));
        assert_eq!(args.number("budget", 6000).unwrap(), 0);
        assert_eq!(args.all("folder"), vec!["Root".to_string()]);
    }

    #[test]
    fn a_bare_to_date_covers_the_whole_day() {
        let start = parse_when("2026-08-03", false).unwrap();
        let end = parse_when("2026-08-03", true).unwrap();
        assert_eq!(end - start, 86_399, "--to must be inclusive of its own day");
    }

    #[test]
    fn explicit_times_are_read_in_both_separators() {
        let with_t = parse_when("2026-08-03T14:30", false).unwrap();
        let with_space = parse_when("2026-08-03 14:30", false).unwrap();
        assert_eq!(with_t, with_space);
        assert_eq!(text_index::format_datetime(with_t), "2026-08-03 14:30");
    }

    #[test]
    fn relative_windows_are_read_as_offsets_from_now() {
        let now = local_now();
        let day_ago = parse_when("1d", false).unwrap();
        assert!((now - day_ago - 86_400).abs() <= 2, "1d should be a day back");
    }

    #[test]
    fn an_unreadable_time_is_an_error_not_a_silent_zero() {
        assert!(parse_when("last tuesday", false).is_err());
    }

    fn checked(line: &[&str]) -> Result<Args, String> {
        let args = Args::parse(&line.iter().map(|word| word.to_string()).collect::<Vec<_>>())?;
        args.check().map(|()| args)
    }

    /// Everything the help shows has to work, whatever the checks refuse.
    #[test]
    fn every_example_and_option_in_the_help_is_accepted() {
        let mut examples = 0;
        for line in USAGE.lines().map(str::trim).filter(|line| line.starts_with("icat ") && !line.starts_with("icat <") && !line.contains('—')) {
            // As a shell takes it apart. What follows two spaces outside quotes says what the command does.
            let (mut words, mut word, mut quoted, mut escaped, mut spaces) = (Vec::new(), String::new(), false, false, 0);
            for c in line.chars() {
                spaces = if c == ' ' && !quoted { spaces + 1 } else { 0 };
                match c {
                    _ if escaped => {
                        word.push(c);
                        escaped = false;
                    }
                    '\\' => escaped = true,
                    '"' => quoted = !quoted,
                    ' ' if !quoted => {
                        if !word.is_empty() {
                            words.push(std::mem::take(&mut word));
                        }
                    }
                    c => word.push(c),
                }
                if spaces == 2 {
                    break;
                }
            }
            if !word.is_empty() {
                words.push(word);
            }
            let words: Vec<&str> = words[1..].iter().map(String::as_str).collect();
            checked(&words).map(|_| ()).unwrap_or_else(|error| panic!("{line}\n{words:?}: {error}"));
            examples += 1;
        }
        assert!(examples >= 24, "only {examples} examples were found");

        let read = ["--from", "7d", "--to", "today", "--budget", "0", "-k", "5", "--snippet", "80", "--bucket", "24", "--folder", "A", "--folder", "B", "--category", "C", "--min-chars", "9", "--all", "--dupes", "--full"];
        checked(&[&["search", "x"][..], &read].concat()).unwrap();
        checked(&[&["timeline", "--hashes"][..], &read].concat()).unwrap();
        checked(&["topics", "--bucket", "48", "--from", "7d", "--to", "today", "--force", "--limit", "3"]).unwrap();
        checked(&["categorize", "--to", "A", "--query", "x", "--from", "7d", "--until", "today", "-k", "3", "--folder", "F"]).unwrap();
        checked(&["categorize", "--to", "A", "--hash", "1,2", "--hash", "3", "--root", "D:/x", "--json"]).unwrap();
        // As hermes-tools calls it.
        checked(&["find", "-night beach", "--json", "--budget", "0", "-k", "8", "--from", "7d", "--to", "today", "--category", "C", "--rating", "safe", "--private"]).unwrap();
        checked(&["image", "a3f9", "--json", "--private"]).unwrap();
    }

    #[test]
    fn what_a_command_would_ignore_is_refused() {
        for (line, says) in [
            (&["categorize", "--query", "x", "--to", "A", "--dry-run"][..], "--dry-run"),
            (&["categorize", "--query", "x", "--to", "A", "--form", "7d"], "--form"),
            (&["extract", "--folder", "A"], "--folder"),
            (&["search", "x", "--rating", "safe"], "--rating"),
            (&["sort", "status"], "icat sort --status"),
            (&["private", "list"], "icat private --list"),
            (&["sort", "-x"], "-x"),
            (&["categorize", "--query", "foo", "bar", "--to", "A"], "quotes"),
            (&["categorize", "--hash", "a", "--to", "A", "--folder", "F"], "--query"),
            (&["types", "--rename", "A=B", "--try"], "--add"),
            (&["types", "--rename", "A=B", "--merge", "C=D"], "One at a time"),
            (&["history", "a3f9", "--back", "2026-12-23", "--apply"], "whole library"),
            (&["history", "--newest", "a3f9"], "whole library"),
            (&["history", "--apply"], "--back"),
            (&["show", "a", "b"], "one hash or path"),
            (&["categorize", "--query", "--to", "A"], "--query needs a value"),
            (&["search", "x", "--folder"], "--folder needs a value"),
            (&["search", "x", "--json=maybe"], "switch"),
            (&["folders", "--exclude", "A", "--exclude", "B"], "more than once"),
            (&["search", "x", "-k", "5", "--limit", "9"], "more than once"),
        ] {
            let error = checked(line).err().unwrap_or_else(|| panic!("{line:?} was accepted"));
            assert!(error.contains(says), "{line:?}: {error}");
        }
    }

    #[test]
    fn switches_can_be_off_and_words_can_look_like_flags() {
        let args = checked(&["types", "--add", "X", "--try=false", "--json=true"]).unwrap();
        assert!(!args.is_set("try") && args.json());
        assert_eq!(checked(&["search", "--", "--full", "bar"]).unwrap().positional, ["--full", "bar"]);
        for short in [&["sort", "-k100"][..], &["sort", "-k=100"], &["sort", "-k", "100"]] {
            assert_eq!(checked(short).unwrap().number("limit", 0).unwrap(), 100);
        }
        assert_eq!(checked(&["find", "beach", "-kpop"]).unwrap().positional, ["beach", "-kpop"]);
    }

    #[test]
    fn a_time_that_is_not_one_is_an_error() {
        for wrong in ["2026-08-03T1400", "2026-08-03T14:30Z", "2026-08-03T9am", "2026-08-03T24:00", "2026-08-03T10:60", "2026-02-31", "2026-13-01", "2026-00-10", "26-08-03", "2026-08", "-7d", "7w"] {
            assert!(parse_when(wrong, false).is_err(), "{wrong}");
        }
        assert_eq!(text_index::format_datetime(parse_when("2028-02-29T9", false).unwrap()), "2028-02-29 09:00");
    }

    #[test]
    fn going_back_takes_the_form_the_history_is_written_in() {
        for (typed, moment) in [
            ("2026-12-23T03:00Z", "2026-12-23T03:00Z"),
            ("2026-12-23 14:00", "2026-12-23T14:00Z"),
            ("2026-12-23 9:05:07", "2026-12-23T09:05:07Z"),
            ("2026-12-23T03:00:21.250Z", "2026-12-23T03:00:21.250Z"),
            ("2026-12-23", "2026-12-23"),
        ] {
            assert_eq!(utc_moment(typed).unwrap(), moment);
        }
        for wrong in ["yesterday", "7d", "2026-12-32", "2026-12-23T25:00Z", ""] {
            assert!(utc_moment(wrong).is_err(), "{wrong}");
        }
        assert!("2026-12-23T14:00:59.999Z" < utc_moment("2026-12-23 14:00").unwrap().as_str(), "the whole minute counts");
    }

    #[test]
    fn a_name_that_stands_for_several_images_is_not_guessed() {
        let images = [(1, "2026-01/1.png"), (2, "2026-01/11.png"), (3, "2026-02/1.png"), (4, "1.png"), (5, "2026-02/b.png")];
        let find = |target: &str| named_by_path(images.into_iter(), target);
        assert_eq!(find("11.png").unwrap(), 2);
        assert_eq!(find("2026-01\\1.PNG").unwrap(), 1);
        assert_eq!(find("1.png").unwrap(), 4, "that is its whole path");
        assert_eq!(find("D:\\Pictures\\2026-02\\1.png").unwrap(), 3, "not the 1.png in the root");
        assert!(find("nothing.png").unwrap_err().contains("no image matches"));
        let error = named_by_path(images[..3].iter().copied(), "1.png").unwrap_err();
        assert!(error.contains("2 images") && error.contains("2026-02/1.png"), "{error}");
    }

    #[test]
    fn what_extract_would_skip_is_not_offered_as_its_work() {
        assert_eq!(pending_text(0, 0), "");
        assert_eq!(pending_text(5, 5), " · 5 pending — `icat extract` when you want them");
        assert!(pending_text(5, 0).contains("5 pending, all in"));
        let some = pending_text(5, 2);
        assert!(some.contains("5 pending") && some.contains("does 2; 3 are"), "{some}");

        let mut config = LibraryConfig { excluded_analysis_folders: vec!["Old".into()], ..Default::default() };
        for (hash, path, read) in [("a", "New/a.png", Some(9)), ("b", "New/b.png", None), ("c", "Old/c.png", None)] {
            let image = crate::ImageRecord { last_known_path: path.into(), category: Some("High Text".into()), ocr_text_chars: read, ..Default::default() };
            config.images.insert(hash.into(), image);
        }
        let root = std::env::temp_dir().join(format!("icat-cli-coverage-{}", std::process::id()));
        fs::create_dir_all(&root).unwrap();
        let seen = text_coverage(&root, &config);
        assert_eq!((seen.in_scope, seen.extracted, seen.reachable_pending), (3, 1, 1));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_keyword_that_the_cleaned_text_hides_is_not_printed() {
        let terms = ["hunter22".to_string(), "router".to_string()];
        let clean = redact::redact_text("router page\nPassword: hunter22");
        assert_eq!(keywords(&terms, &clean, false), ["router"]);
        assert_eq!(keywords(&terms, &clean, true).len(), 2);
    }

    #[test]
    fn what_is_withheld_does_not_say_where_or_in_what() {
        let mut entry = serde_json::json!({ "title": "t", "app": "Nordea", "location": "Oulu", "visible": { "people": 1 }, "tags": ["bank"], "path": "a.png" });
        withhold(&mut entry, "banking");
        assert!(["app", "location", "visible"].iter().all(|key| entry[key].is_null()), "{entry}");
        assert_eq!((entry["title"].as_str(), entry["path"].as_str()), (Some("[withheld: banking]"), Some("a.png")));
    }

    /// A library with two images of the same video in Low Text, and a third apart.
    fn small_library(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("icat-cli-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        let mut config = LibraryConfig { categories: vec!["Low Text".into(), "Archive".into(), "K-pop".into()], ..Default::default() };
        for (at, title) in ["Poppy Fill The Crown official premiere", "Poppy Fill The Crown official premiere", ""].iter().enumerate() {
            let file = format!("{at}.png");
            image::RgbImage::from_pixel(2, 2 + at as u32, image::Rgb([9u8, 9, 9])).save(root.join(&file)).unwrap();
            config.images.insert(
                format!("h{at}"),
                crate::ImageRecord {
                    last_known_path: file,
                    category: Some("Low Text".into()),
                    classified_by: Some("auto".into()),
                    ocr_word_count: Some(1),
                    ocr_text_area_ratio: Some(0.0),
                    video_title: Some(title.to_string()),
                    ..Default::default()
                },
            );
        }
        save_library_config(&root, &config).unwrap();
        root
    }

    fn category_of(root: &Path, hash: &str) -> String {
        load_library_config(root).images[hash].category.clone().unwrap_or_default()
    }

    #[test]
    fn what_icat_files_stays_filed() {
        let root = small_library("files");
        let run = |hashes: &str, to: &str| cmd_categorize(&checked(&["categorize", "--root", &root.to_string_lossy(), "--hash", hashes, "--to", to]).unwrap());
        run("h2", "Archive").unwrap();
        // What every pass does after its results: the rules decide again for all that is not settled.
        crate::commit_analysis(&root, |_| {}).unwrap();
        assert_eq!(category_of(&root, "h2"), "Archive");

        assert!(run("nope,neither", "Archive").unwrap_err().contains("none of the 2 hashes"));
        assert!(run("h2", "Archve").is_err());

        // A frame filed under K-pop teaches its title, as in the app.
        run("h0", "K-pop").unwrap();
        assert_eq!(category_of(&root, "h1"), "K-pop", "the other frame of the same video");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_library_that_cannot_be_read_does_not_pass_for_an_empty_one() {
        let root = small_library("unreadable");
        fs::write(crate::sidecar_path(&root), "{ \"images\": ").unwrap();
        let args = |line: &[&str]| checked(&[line, &["--root", &root.to_string_lossy()]].concat()).unwrap();
        assert!(cmd_find(&args(&["find", "beach"])).unwrap_err().contains("cannot be read"));
        assert!(cmd_status(&args(&["status"])).is_err());
        assert!(cmd_index(&args(&["index"])).is_err());
        let _ = fs::remove_dir_all(&root);
    }
}
