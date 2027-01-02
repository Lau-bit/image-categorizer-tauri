mod sidecar_lock;
use sidecar_lock::SidecarLock;

mod auto_run;

// Turns every pass's Stop from "after the current item" into "now" by abandoning the in-flight
// item instead of waiting it out. See the module doc for why the abandoned work is thrown away.
mod cancellable;
use cancellable::Interrupted;

use regex::Regex;
use serde::{Deserialize, Serialize};
use std::{
    collections::{hash_map::DefaultHasher, BTreeMap, HashMap, HashSet},
    fs::{self, File},
    hash::{Hash, Hasher},
    io::{self, Read},
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::atomic::{AtomicBool, Ordering},
    sync::{Arc, Mutex},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use rayon::prelude::*;
use tauri::{
    menu::{MenuBuilder, MenuItemBuilder},
    tray::TrayIconBuilder,
    AppHandle, Emitter, Listener, LogicalPosition, LogicalSize, Manager, Position, Size,
    WebviewWindow,
};
use tauri_plugin_notification::NotificationExt;
use windows::Win32::System::Threading::{GetCurrentProcess, SetPriorityClass, BELOW_NORMAL_PRIORITY_CLASS};

mod nsfw;
use nsfw::{analyze_image_nsfw, create_session};

mod ocr;
use ocr::{analyze_image_text, extract_image_text};

mod blank;
mod private_info;

mod thumbnails;
use thumbnails::{ensure_thumbnail, THUMBNAIL_DIR_NAME};

mod chunker;
use chunker::{build_plan, clean_title, ChunkPlan};

mod kpop;

// The window title as the vision model quoted it, lifted out of each saved description — a second
// reading of the title band for the K-pop rule, at no model cost.
mod desc_cues;

// K-pop titles learned from frames the user sorted into K-pop by hand.
mod kpop_learned;

// Images made of smaller images, read off the same descriptions.
mod mosaic;

// App and web UI screenshots with too few words for High Text, read off the same descriptions.
mod ui_screen;

// How fast each pass runs on this machine, for the Analysis panel's time estimates.
mod pass_timings;

// The structured record the vision model writes per image, and the content rating worked out of it.
mod records;
// What every image is labelled, was labelled before, and which run said so.
mod history;
// Title, type, topic, place and people, worked out from the stored text.
mod sorting;
mod type_edits;
// Which unrated images Describe asks about first.
mod rating_queue;
use records::Rating;

// Search over titles, descriptions, tags, places, filenames and on-screen text.
mod search;

mod vision;
mod yoga;
mod float_window;
use vision::{build_agent, list_models, warm_model};

mod model_lease;

/// Reads `local-llm-control`'s brake, so a pass stops when somebody stops the local model
/// instead of restarting the load it just had aborted, once per remaining image.
mod llm_brake;
/// The time limit of a headless run, when somebody put the PC to work on that widget.
mod work_window;
use model_lease::{IdleLeaseStatus, ModelLease};

// Holds the nightly vision pass back while somebody else is using the GPU. Only the headless job
// consults it — an interactive Describe run is the user asking for the GPU on purpose.
mod gpu_gate;

mod geo;

mod kinds;

mod review;

// Reads screenshot-tool's capture log — how many screenshots were TAKEN, as opposed to how many
// are still in the library. The two are never reconciled; see the module docs.
mod capture_log;

// Public because `src/bin/icat.rs` — the agent-facing CLI — links this crate as a library and needs
// to reach `text_cli::run`. The rest of the app treats them like any other module.
pub mod redact;
pub mod text_cli;
pub mod text_index;
pub mod topics;

const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "gif", "bmp", "webp", "tiff", "tif", "heic", "heif"];
const SIDECAR_FILE_NAME: &str = ".image-categorizer.json";
const MAX_SCAN_DEPTH: usize = 4;
const HASH_SAMPLE_BYTES: usize = 65536;

// How deep `import_images` walks into a dropped folder, and how many per-file copy failures it
// reports back before it stops collecting them (the count still reflects every failure).
const MAX_IMPORT_DEPTH: usize = 8;
const MAX_IMPORT_ERRORS: usize = 5;

// How many analyzed images an in-flight pass buffers before merging them to disk. Small enough that
// a crash costs seconds of work rather than hours; large enough that rewriting the sidecar (~10MB on
// a 20k library) stays a rounding error next to the OCR/NSFW inference it sits between.
const ANALYSIS_CHECKPOINT_EVERY: usize = 250;

// Extracted OCR text is written here, one `<hash>.txt` per image, so the folder stays stable
// across renames/moves and dedupes identical images — same keying scheme as the thumbnail cache.
const OCR_TEXT_DIR_NAME: &str = ".image-categorizer-ocr-text";

// Video-chunking + vision-description feature (all keyed by content hash, same as the caches above).
// The chunk plan is a standalone, hand-editable file so it can be reviewed or discarded by itself
// without touching the main sidecar. Vision descriptions land one `<hash>.json` (+ `<hash>.txt`) per
// image under the descriptions dir, with an `index.json` mapping relative path -> hash so other apps
// can look a description up by the image file they hold.
const CHUNK_PLAN_FILE_NAME: &str = ".image-categorizer-chunks.json";
const VISION_DESC_DIR_NAME: &str = ".image-categorizer-descriptions";
const VISION_INDEX_FILE_NAME: &str = "index.json";
const VISION_DESC_SCHEMA_VERSION: u32 = 2;
/// Images sent to the model side by side. LM Studio runs four slots; measured 2026-12-22, one at a
/// time gives 14 images a minute and four give 39.
const VISION_PARALLEL: usize = 4;
/// The Describe pass's key in the timings file. Not "vision": that holds runs of the older pass — one
/// image at a time, a different model and prompt — and pooled with them the estimate reads 101 hours for
/// about 30.
const VISION_TIMING: &str = "records";
/// How often a running Describe pass commits the sidecar. Each record is already safe in the records
/// database the moment it arrives; the commit rewrites a 45 MB file and re-applies every rule.
const VISION_COMMIT_EVERY: Duration = Duration::from_secs(20);

// Fraction of the frame height OCRed for the title bar, and how many frames per confirmed video the
// chunk plan samples for the vision pass. Fixed defaults for this first version.
const TITLE_STRIP_TOP_FRACTION: f32 = 0.06;
const DEFAULT_SAMPLES_PER_GROUP: u32 = 10;

// How many leading images may fail at the vision endpoint with nothing yet described before the
// Describe pass gives up and reports the endpoint's own error (no model loaded / bad token / down).
const VISION_FAIL_FAST_ATTEMPTS: usize = 3;

// How much of a description the scene classifier sees. Enough to cover the actual scene prose after
// the video title is stripped, without bloating a 20-item batch prompt.
const KIND_SCENE_MAX_CHARS: usize = 700;

const DEFAULT_VISION_ENDPOINT: &str = "http://localhost:1234/v1/chat/completions";
const DEFAULT_VISION_MODEL: &str = "local-model";

const DEFAULT_OCR_WORD_THRESHOLD: u32 = 35;
const DEFAULT_OCR_AREA_THRESHOLD: f32 = 0.05;
const LOW_TEXT_CATEGORY: &str = "Low Text";
const HIGH_TEXT_CATEGORY: &str = "High Text";

const DEFAULT_NSFW_THRESHOLD: f32 = 0.45;
const EXPLICIT_CATEGORY: &str = "Explicit";
// Explicit but milder: covered intimate areas, or an explicit score short of Explicit. 0.50 was
// picked against the live library (64,797 scored, 2026-10-28): 389 images, 183 of them K-pop
// frames — stage outfits are what NudeNet's covered classes see. 0.40 doubles that to 677.
const DEFAULT_SUGGESTIVE_THRESHOLD: f32 = 0.5;
/// NudeNet scores from which an image is rated ahead of the rest. Far below the category thresholds on
/// purpose: these only decide the order, and of the 170 explicit images NudeNet had missed, 81% still
/// scored 0.05 or more.
const RATE_FIRST_EXPLICIT_SCORE: f32 = 0.05;
const RATE_FIRST_COVERED_SCORE: f32 = 0.25;
const SUGGESTIVE_CATEGORY: &str = "Suggestive";
const CLASSIFIED_BY_NSFW: &str = "auto-nsfw";
const CLASSIFIED_BY_SUGGESTIVE: &str = "auto-suggestive";
const NUDITY_CATEGORY: &str = "Nudity";
// Made by hand: every image in it was looked at by a person and found fit for guests.
const GUEST_SAFE_CATEGORY: &str = "Guest safe";
/// Explicit, Nudity or Suggestive, decided by the image's record (`records::rate`) rather than NudeNet.
const CLASSIFIED_BY_RATING: &str = "auto-rating";
const ROOT_SOURCE_FOLDER: &str = "Root";
const NUDENET_MODEL_DOWNLOAD_URL: &str =
    "https://files.pythonhosted.org/packages/1c/ee/1aa02d44ba958cc77e16ff1e41a0aac5e721037db7bf62b9c9d124917f87/nudenet-3.4.2-py3-none-any.whl";
const NUDENET_MODEL_DOWNLOAD_FILENAME: &str = "320n.onnx";
const NUDENET_MODEL_FILENAMES: &[&str] = &["320n.onnx", "nudenet-320n.onnx", "nudenet.onnx"];

// Passed on the command line by the Windows Task Scheduler entry that `set_auto_refresh_settings`
// installs/removes. When present, `run()` skips creating any window entirely (see `run_headless_refresh`)
// so the nightly job never flashes UI or fights the GUI's own startup scan for the sidecar file.
const HEADLESS_REFRESH_ARG: &str = "--headless-refresh";
const AUTO_REFRESH_TASK_NAME: &str = "ImageCategorizerAutoRefresh";
const DEFAULT_AUTO_REFRESH_TIME: &str = "04:00";

/// How long the nightly description pass may hold the GPU before stopping itself and leaving the
/// rest for the next night.
///
/// The pass used to run until the backlog was empty, and the scheduled task sets
/// `ExecutionTimeLimit=PT0S`, so nothing bounded it at all. On this machine that is not a
/// theoretical concern: ~60,000 images still needed describing at roughly 12/minute, which is some
/// 80 hours of continuous GPU time — a "nightly" job that would still be saturating the card in the
/// middle of the next working day. A bounded slice per night converges on the same backlog without
/// ever being the reason the machine is busy.
const DEFAULT_VISION_LIMIT_MINUTES: u32 = 30;

/// How long the nightly title pass may run before leaving the rest for the next night.
///
/// The backlog that motivated it was 22,571 frames, about 5 minutes of reading at the measured
/// 14 ms a frame — but the pass opens with a full scan of the root and the run fires whenever the
/// machine wakes after 04:00, i.e. often while someone is sitting at it. A bound keeps a backlog of
/// any size (a new library, a re-read after an OCR change) from becoming an afternoon of load. An
/// hour since 2026-12-28, the standard length of one run in every app here.
const DEFAULT_TITLE_LIMIT_MINUTES: u32 = 60;

/// Upper bound on the configured limit — a day. Past this the setting is indistinguishable from the
/// unlimited option it already has (`0`), and a typo'd four-digit number should not silently mean
/// "most of a week".
const MAX_VISION_LIMIT_MINUTES: u32 = 24 * 60;
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct AppSettings {
    /// Why the file on disk could not be read, when it exists and could not. Such settings are the defaults,
    /// and `write_app_settings` refuses them: saving would wipe the real ones.
    #[serde(skip)]
    unreadable: Option<String>,
    last_root: Option<String>,
    tile_size: Option<u32>,
    dark_mode: Option<bool>,
    /// Blur thumbnails rated Suggestive or stronger. Off until it is switched on.
    #[serde(default)]
    blur_nsfw: bool,
    /// Hovering a blurred thumbnail reveals it. Off until it is switched on; holding B always works.
    #[serde(default)]
    blur_hover_reveal: bool,
    /// Whether the blur also covers images nobody has rated yet, in All Images. `None` = it does.
    blur_unchecked: Option<bool>,
    #[serde(default)]
    known_roots: Vec<String>,
    #[serde(default)]
    auto_refresh_enabled: bool,
    auto_refresh_time: Option<String>,
    #[serde(default)]
    auto_refresh_roots: Vec<String>,
    auto_refresh_nsfw: Option<bool>,
    auto_refresh_text_analysis: Option<bool>,
    auto_refresh_text_extraction: Option<bool>,
    // The local-LLM description pass. `None` = off: it is the only pass that needs the GPU and a
    // running model server, so unlike the others it is not something to switch on for someone by
    // default. `auto_refresh_gpu_wait` (default on) holds it back while the card is in use.
    auto_refresh_vision: Option<bool>,
    // How long the nightly description pass may hold the GPU, in minutes; `0` = until the backlog
    // is done. See `DEFAULT_VISION_LIMIT_MINUTES` for why this defaults to a limit rather than to
    // the old unbounded behaviour.
    auto_refresh_vision_minutes: Option<u32>,
    // The title-band pass (video grouping + the K-pop category). `None` = on: it is CPU-only Windows
    // OCR of a strip ~65 px tall, and until 2026-10 it never ran unattended at all — 22,571 frames
    // had gone unread since August because nothing but a button started it.
    auto_refresh_titles: Option<bool>,
    // Its time budget per run, in minutes; `0` = until done. Same shape as the vision limit: a
    // backlog is worked down a slice per night instead of in one sitting.
    auto_refresh_titles_minutes: Option<u32>,
    auto_refresh_gpu_wait: Option<bool>,
    auto_refresh_low_priority: Option<bool>,
    auto_refresh_toast: Option<bool>,
    last_auto_refresh_at: Option<String>,
    last_auto_refresh_summary: Option<String>,
    // Whether that last run found nothing to process. Kept as its own flag rather than sniffed out
    // of the summary text, so the Automation panel can render "nothing was due" as the calm,
    // uneventful state it is instead of as a result that has to be read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    last_auto_refresh_no_work: Option<bool>,
    // OpenAI-compatible vision endpoint (LM Studio by default) + the model name to send. Global, so
    // one setting drives the description pass across every library. `vision_api_key` is the bearer
    // token LM Studio requires when its API-token auth is enabled; `None` = send no Authorization.
    vision_endpoint: Option<String>,
    vision_model: Option<String>,
    vision_api_key: Option<String>,
    // Idle lease over the model (see `model_lease`): when this app is the one that loaded the
    // model, let it unload after `vision_idle_minutes` with no LM Studio traffic from anyone and no
    // activity in this window. `None` on both = the defaults (on, 5 minutes).
    vision_idle_unload: Option<bool>,
    vision_idle_minutes: Option<u32>,
    // Where the window opens, saved by hand from Settings rather than tracked on every move: the
    // point is a chosen default, so a stray resize before closing must not overwrite it. `None` =
    // no preference, i.e. the size in tauri.conf.json wherever Windows decides to put it.
    window_bounds: Option<WindowBounds>,
    // Saved while the window was maximized. The bounds are kept alongside it (the size to come back
    // to when it is restored down), which is why this is a flag and not a third variant.
    #[serde(default)]
    window_maximized: bool,
}

/// A saved window rect in LOGICAL pixels. Physical pixels are DPI-dependent, so a rect saved on a
/// 150%-scaled monitor would reopen at the wrong visual size on a 100% one.
#[derive(Debug, Clone, Copy, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct WindowBounds {
    x: i32,
    y: i32,
    width: u32,
    height: u32,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct ImageRecord {
    last_known_path: String,
    category: Option<String>,
    classified_by: Option<String>,
    classified_at: Option<String>,
    ocr_word_count: Option<u32>,
    ocr_text_area_ratio: Option<f32>,
    // Number of characters of OCR text extracted to the sidecar text folder. `Some` (including
    // `Some(0)` for images with no text) marks the image as already extracted; `None` means it
    // still needs an extraction pass — mirrors the "already done" gating of the other scans.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    ocr_text_chars: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nsfw_score: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nsfw_labels: Option<Vec<String>>,
    // Max NudeNet score over the covered intimate classes (`nsfw::SUGGESTIVE_INDICES`). Images
    // scored before it was stored get it read back from `nsfw_labels` at the next save (whole
    // percents, top six classes), so the Suggestive rule never waits for a re-score.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    suggestive_score: Option<f32>,
    // Video-chunking: the title read from this image's top strip. `None` = title strip not scanned
    // yet (so it's pending); `Some("")` = scanned, no video marker found (a normal standalone image);
    // `Some("Driving across…")` = a confirmed video frame with that title. Mirrors the `Some(0)`
    // "done but empty" convention `ocr_text_chars` uses.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    video_title: Option<String>,
    // The same title band read by the KOREAN OCR engine, when that language pack is installed. Same
    // `None` / `Some("")` / `Some(title)` convention as `video_title`. A separate field rather than a
    // replacement: `video_title` is the chunk plan's grouping key, and the default engine reads
    // Hangul as junk ("STAYC(4E/OlAl)") while the Korean one reads it ("STAYC(스테이씨)") — swapping
    // the field would regroup every video already planned. Only `kpop` reads this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    video_title_ko: Option<String>,
    // Vision pass: character count of the saved description. `Some` (including `Some(0)`) marks the
    // image as already described; the prose itself lives in the descriptions sidecar folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vision_desc_chars: Option<u32>,
    // Vision pass: when this image was set aside for taking the model server down twice — once at
    // the normal size and again at the reduced retry size. `pending_vision` leaves it out of every
    // later pass (a forced re-describe still tries it), because an image that kills the server
    // would otherwise do it again every night. Cleared when a description is finally saved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    vision_quarantined_at: Option<String>,
    // Size and mtime of the file at `last_known_path` when its hash was last computed. A scan
    // reuses the stored hash whenever both still match, so unchanged files are never re-read —
    // see `hash_index`. Absent on records written before this cache existed; those re-hash once.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    size: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    modified_ms: Option<u64>,
}

#[derive(Debug, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct LibraryConfig {
    #[serde(default)]
    version: u32,
    source_pattern_preset: Option<String>,
    source_pattern_regex: Option<String>,
    #[serde(default)]
    manual_source_folders: Vec<String>,
    #[serde(default)]
    categories: Vec<String>,
    #[serde(default)]
    images: HashMap<String, ImageRecord>,
    ocr_word_threshold: Option<u32>,
    ocr_area_threshold: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    nsfw_score_threshold: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    suggestive_score_threshold: Option<f32>,
    #[serde(default)]
    excluded_analysis_folders: Vec<String>,
    #[serde(default)]
    excluded_analysis_categories: Vec<String>,
    // Which categories the text index covers. `None` means the default (High Text alone) — the pool
    // the extraction pass is actually aimed at. Stored rather than hardcoded so widening it is a
    // config edit, but left unset by default so the honest default is visible in code.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    text_index_categories: Option<Vec<String>>,
    // Source folders kept OUT of the text index. A denylist rather than an allowlist: everything
    // already in the library is indexed, and opting a folder out is the rare case.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    text_index_excluded_folders: Vec<String>,
    // Whether the content ratings decide categories. Off until the user has seen the preview and said
    // so: every scan re-applies the rules, so without this the first Describe run would start moving
    // images by itself. While off, NudeNet decides exactly as before and ratings only accumulate.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    ratings_in_use: bool,
    // Why the file on disk could not be read, when it exists and could not. Such a config is empty, and
    // `save_library_config` refuses it: saving would replace the whole library with nothing.
    #[serde(skip)]
    unreadable: Option<String>,
    // Extra names for the K-pop rule, one per line in `KPOP_TERMS_FILE_NAME` beside the sidecar.
    // Never serialized: a new debut group is something to type into a small text file, not into a
    // 35 MB JSON document. Filled by `load_library_config`.
    #[serde(skip)]
    kpop_extra_terms: Vec<String>,
    // Titles learned from frames sorted into K-pop by hand (`kpop_learned`). Its own small file for
    // the same reason as the terms above; filled by `load_library_config`.
    #[serde(skip)]
    kpop_learned: Vec<kpop_learned::LearnedTitle>,
    // The library this was loaded from — so the K-pop rule can reach the description cues, which
    // are read only when a reclassify actually runs (a 10 MB cache has no business being parsed by
    // every read-only command that loads the library). `None` for a config built in memory.
    #[serde(skip)]
    root: Option<PathBuf>,
    // Description cues handed in directly, ahead of the ones `root` would load — for tests, and for
    // a caller that has just refreshed them.
    #[serde(skip)]
    desc_cues: Option<Arc<desc_cues::CueMap>>,
    // Content ratings handed in directly, ahead of the ones `root` would load — for tests.
    #[serde(skip)]
    ratings: Option<Arc<records::RatingMap>>,
}

/// Additions to the built-in K-pop name list (`kpop.rs`), one per line, `#` for comments. Read on
/// every library load, so an edit applies at the next scan or pass with no rebuild.
const KPOP_TERMS_FILE_NAME: &str = ".image-categorizer-kpop-terms.txt";

fn load_kpop_terms(root: &Path) -> Vec<String> {
    fs::read_to_string(root.join(KPOP_TERMS_FILE_NAME))
        .map(|text| {
            text.lines()
                .map(str::trim)
                .filter(|line| !line.is_empty() && !line.starts_with('#'))
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AppSettingsView {
    last_root: Option<String>,
    last_root_exists: bool,
    tile_size: u32,
    dark_mode: bool,
    blur_nsfw: bool,
    blur_hover_reveal: bool,
    blur_unchecked: bool,
    known_roots: Vec<KnownRootView>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct KnownRootView {
    path: String,
    exists: bool,
}

/// Both halves of the Settings row: what is stored, and what the window is doing right now — so the
/// panel can say "this is what you would be saving" without the frontend measuring the window
/// itself (the webview knows its own viewport, not the window's outer rect on the desktop).
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct WindowDefaultsView {
    saved: Option<WindowBounds>,
    saved_maximized: bool,
    current: Option<WindowBounds>,
    current_maximized: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AutoRefreshSettingsView {
    enabled: bool,
    time: String,
    roots: Vec<String>,
    run_nsfw: bool,
    run_text_analysis: bool,
    run_text_extraction: bool,
    run_vision: bool,
    vision_minutes: u32,
    run_titles: bool,
    titles_minutes: u32,
    gpu_wait: bool,
    low_priority: bool,
    toast: bool,
    task_installed: bool,
    /// What Windows itself says the next fire time is, verbatim. Not parsed and not reformatted:
    /// schtasks prints it in the machine's own locale, and re-deriving it from `time` would state
    /// this app's opinion of the schedule where the panel is meant to state the OS's.
    task_next_run: Option<String>,
    task_status: Option<String>,
    last_run_at: Option<String>,
    last_run_summary: Option<String>,
    last_run_no_work: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct SourceFolderView {
    name: String,
    relative_path: String,
    is_manual: bool,
    image_count: usize,
    included_in_analysis: bool,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CategoryView {
    name: String,
    count: usize,
    included_in_analysis: bool,
}

/// What `assign_category` stamped on the record, so the frontend can mirror it without a rescan.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AssignResult {
    classified_by: Option<String>,
    classified_at: Option<String>,
    /// Titles this assignment taught the K-pop rule (it put a frame in K-pop by hand whose title
    /// the rules had missed). Empty for every other assignment.
    learned_titles: Vec<String>,
    /// Other images that followed into K-pop because of those titles — patched in place by the
    /// frontend, like the assigned image itself.
    joined_kpop: Vec<String>,
}

/// Puts what a hand assignment to K-pop just taught into effect: learns the titles, re-applies the
/// rules, and reports which other images moved into K-pop. Nothing to do (and nothing re-applied)
/// when the frame taught nothing new.
fn learn_from_hand_sorting(root: &Path, config: &mut LibraryConfig) -> Result<(Vec<String>, Vec<String>), String> {
    let added = learn_kpop_titles(root, config, true)?;
    if added.is_empty() {
        return Ok((Vec::new(), Vec::new()));
    }
    let before: HashSet<String> = config
        .images
        .iter()
        .filter(|(_, record)| record.category.as_deref() == Some(kpop::KPOP_CATEGORY))
        .map(|(hash, _)| hash.clone())
        .collect();
    reclassify_text_categories(config);
    let joined = config
        .images
        .iter()
        .filter(|(hash, record)| record.category.as_deref() == Some(kpop::KPOP_CATEGORY) && !before.contains(*hash))
        .map(|(hash, _)| hash.clone())
        .collect();
    Ok((added.into_iter().map(|entry| entry.title).collect(), joined))
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ImportReport {
    imported: usize,
    skipped: usize,
    target_folder: String,
    errors: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct ImageView {
    hash: String,
    path: String,
    thumbnail_path: Option<String>,
    relative_path: String,
    name: String,
    source_folder: String,
    size: u64,
    modified_ms: u64,
    category: Option<String>,
    classified_by: Option<String>,
    classified_at: Option<String>,
    ocr_word_count: Option<u32>,
    ocr_text_area_ratio: Option<f32>,
    ocr_text_chars: Option<u32>,
    nsfw_score: Option<f32>,
    nsfw_labels: Option<Vec<String>>,
    // Stored or read back from the labels — whichever `suggestive_score` found.
    suggestive_score: Option<f32>,
    // Non-empty when this frame was identified as belonging to a video of this title.
    video_title: Option<String>,
    vision_desc_chars: Option<u32>,
    // What the image's record says (`records::rate`), whether or not ratings decide categories yet.
    rating: Option<Rating>,
    // The labels in force. The type and title only once sorting is in use.
    #[serde(rename = "type")]
    kind: Option<String>,
    level: Option<String>,
    title: Option<String>,
    // "low quality" or "previously pinned", whatever the category says.
    mark: Option<String>,
    private: Option<String>,
    money: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct LibraryView {
    root: String,
    source_pattern_preset: Option<String>,
    source_pattern_regex: Option<String>,
    ocr_word_threshold: u32,
    ocr_area_threshold: f32,
    nsfw_score_threshold: f32,
    suggestive_score_threshold: f32,
    /// Whether content ratings decide Explicit, Nudity and Suggestive.
    ratings_in_use: bool,
    /// The list of types, once sorting is in use; empty while the older categories are what there is.
    types: Vec<sorting::Type>,
    source_folders: Vec<SourceFolderView>,
    categories: Vec<CategoryView>,
    unclassified_count: usize,
    images: Vec<ImageView>,
    /// How much analysis is outstanding, measured off this very scan. It rides along with the view
    /// because the toolbar has to show it *before* anything is started, and re-deriving it on the
    /// frontend would mean a second copy of every "already done" rule in another language.
    pending: PendingAnalysis,
}

/// Bit per pass in `PendingAnalysis::by_pass_mask`, in queue order.
const PASS_BIT_NSFW: usize = 1;
const PASS_BIT_CHUNK: usize = 2;
const PASS_BIT_TEXT: usize = 4;
const PASS_BIT_OCR: usize = 8;
const PASS_BIT_VISION: usize = 16;
const PASS_MASK_COUNT: usize = 32;

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct PendingAnalysis {
    /// How many images each COMBINATION of passes still has work on, indexed by a bitmask of
    /// nsfw=1, chunk=2, text=4, ocr=8, vision=16; index 0 is everything nothing is waiting on.
    ///
    /// A 32-entry table rather than five totals because the question the toolbar answers — "how
    /// many images would the ticked passes touch" — is a *union*, and a union cannot be recovered
    /// from per-pass totals: an image that is new to both Explicit and Text is one image to
    /// analyze, not two. Summing the table over the masks that intersect the selection gives the
    /// exact answer for any of the 31 tick combinations, with no second trip to the backend.
    by_pass_mask: Vec<usize>,
    /// Images inside an included folder AND an included category: the pool the passes draw from.
    eligible_images: usize,
    /// False when the library has source folders and every one of them is switched off — which is
    /// otherwise indistinguishable from a fully analyzed library, since both report zero pending.
    any_folder_included: bool,
    vision_skipped_category: usize,
    /// Set aside for taking the model server down twice — see `ImageRecord::vision_quarantined_at`.
    vision_skipped_quarantined: usize,
}

impl Default for PendingAnalysis {
    fn default() -> Self {
        Self {
            by_pass_mask: vec![0; PASS_MASK_COUNT],
            eligible_images: 0,
            any_folder_included: true,
            vision_skipped_category: 0,
            vision_skipped_quarantined: 0,
        }
    }
}

// `Deserialize` because a headless run reads these back off its own event bus to mirror progress
// into the cross-process run state — see `install_progress_mirror`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TextAnalysisProgress {
    processed: usize,
    total: usize,
    current_name: String,
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TextAnalysisFinished {
    status: String,
    message: Option<String>,
}

#[derive(Default)]
struct AnalysisControl {
    running: AtomicBool,
    cancel: AtomicBool,
}

#[derive(Default)]
struct NsfwControl {
    running: AtomicBool,
    cancel: AtomicBool,
}

#[derive(Default)]
struct OcrTextControl {
    running: AtomicBool,
    cancel: AtomicBool,
}

#[derive(Default)]
struct ChunkControl {
    running: AtomicBool,
    cancel: AtomicBool,
    /// The nightly supervisor stopped the pass at its time budget — through `cancel`, exactly as
    /// `VisionControl::hit_time_limit` does — so the run can tell "left for tomorrow" from "Stop
    /// pressed". Never set by the GUI's button, which runs to the end.
    hit_time_limit: AtomicBool,
}

#[derive(Default)]
struct VisionControl {
    running: AtomicBool,
    cancel: AtomicBool,
    /// Set by the headless supervisor when it stopped the pass at its time limit rather than
    /// because somebody cancelled. It stops the run *through* `cancel` — reusing the one flag the
    /// loop already checks every image, instead of adding a second check to the same hot path — so
    /// this is what tells the two apart afterwards. Never set by the GUI's Describe button, which
    /// is deliberately unlimited.
    hit_time_limit: AtomicBool,
    /// Standing by while a game or Read Aloud has the card. The supervisor moves the time limit
    /// along meanwhile: it counts time on the GPU, and this is not that.
    paused: AtomicBool,
}

#[derive(Default)]
struct TopicControl {
    running: AtomicBool,
    cancel: AtomicBool,
}

#[derive(Default)]
struct KindControl {
    running: AtomicBool,
    cancel: AtomicBool,
}

/// What a pass reports when Stop landed during its opening scan, before it reached a single image.
/// Worth saying out loud: on a large root that scan is minutes long, so "stopped with 0 of 0 done"
/// would otherwise read as a pass that never started.
const STOPPED_DURING_SCAN: &str =
    "It was still scanning, so nothing was analyzed — and the interrupted scan left the library untouched.";

const DEFAULT_TILE_SIZE: u32 = 168;
const MIN_TILE_SIZE: u32 = 96;
const MAX_TILE_SIZE: u32 = 280;

fn settings_path(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(app
        .path()
        .app_data_dir()
        .map_err(|error| format!("Failed to resolve app data directory: {error}"))?
        .join("settings.json"))
}

fn load_app_settings(app: &AppHandle) -> AppSettings {
    settings_path(app).map(|path| read_app_settings(&path)).unwrap_or_default()
}

/// The settings in `path`. No file yet is the defaults; one that is there and cannot be read comes back as the
/// defaults too, but marked `unreadable`.
fn read_app_settings(path: &Path) -> AppSettings {
    match geo::read_sidecar(path) {
        Ok(file) => file.unwrap_or_default(),
        Err(error) => AppSettings { unreadable: Some(error), ..AppSettings::default() },
    }
}

fn write_app_settings(path: &Path, settings: &AppSettings) -> Result<(), String> {
    let data = serde_json::to_string_pretty(settings)
        .map_err(|error| format!("Failed to serialize settings: {error}"))?;
    geo::write_sidecar(path, &data, settings.unreadable.as_ref())
}

/// Changes the settings and returns them as they are now. The one way to write them.
fn change_app_settings(app: &AppHandle, change: impl FnOnce(&mut AppSettings)) -> Result<AppSettings, String> {
    change_settings_file(&settings_path(app)?, change)
}

/// Reads, changes and writes under a lock: the nightly run is another process and writes the same file, and
/// of two that read it before either has written, the later would take the other's change back.
fn change_settings_file(path: &Path, change: impl FnOnce(&mut AppSettings)) -> Result<AppSettings, String> {
    let folder = path.parent().ok_or_else(|| "The settings file has no folder.".to_string())?;
    fs::create_dir_all(folder).map_err(|error| format!("Failed to create settings directory: {error}"))?;
    let _lock = SidecarLock::acquire(folder);
    let mut settings = read_app_settings(path);
    change(&mut settings);
    write_app_settings(path, &settings)?;
    Ok(settings)
}

fn clamp_tile_size(size: u32) -> u32 {
    size.clamp(MIN_TILE_SIZE, MAX_TILE_SIZE)
}

fn app_settings_view(app: &AppHandle) -> AppSettingsView {
    let settings = load_app_settings(app);
    let last_root_exists = settings
        .last_root
        .as_ref()
        .map(|root| Path::new(root).is_dir())
        .unwrap_or(false);
    let known_roots = settings
        .known_roots
        .iter()
        .map(|path| KnownRootView {
            path: path.clone(),
            exists: Path::new(path).is_dir(),
        })
        .collect();
    AppSettingsView {
        last_root: settings.last_root,
        last_root_exists,
        tile_size: clamp_tile_size(settings.tile_size.unwrap_or(DEFAULT_TILE_SIZE)),
        dark_mode: settings.dark_mode.unwrap_or(true),
        blur_nsfw: settings.blur_nsfw,
        blur_hover_reveal: settings.blur_hover_reveal,
        blur_unchecked: settings.blur_unchecked.unwrap_or(true),
        known_roots,
    }
}

// ==============================
// Saved window geometry
//
// Deliberate, not automatic: "Save Current Position & Size" in Settings stamps the window's current
// rect as the one every launch opens at. Nothing writes it on close, so nudging the window around
// during a session — or closing it maximized — can never quietly replace the default that was
// chosen on purpose.
// ==============================

fn window_bounds_of(window: &WebviewWindow) -> Result<WindowBounds, String> {
    let scale = window
        .scale_factor()
        .map_err(|error| format!("Failed to read the window scale factor: {error}"))?;
    let position = window
        .outer_position()
        .map_err(|error| format!("Failed to read the window position: {error}"))?;
    let size = window
        .inner_size()
        .map_err(|error| format!("Failed to read the window size: {error}"))?;
    Ok(WindowBounds {
        x: (f64::from(position.x) / scale).round() as i32,
        y: (f64::from(position.y) / scale).round() as i32,
        width: (f64::from(size.width) / scale).round() as u32,
        height: (f64::from(size.height) / scale).round() as u32,
    })
}

/// Position → size → position. The first move lands the window on its target monitor so the size is
/// resolved at *that* monitor's scale factor; applying the size can then nudge the window, so the
/// position is re-applied afterwards.
fn apply_window_bounds(window: &WebviewWindow, bounds: &WindowBounds) -> Result<(), String> {
    if bounds.width == 0 || bounds.height == 0 {
        return Ok(());
    }
    let position = Position::Logical(LogicalPosition {
        x: f64::from(bounds.x),
        y: f64::from(bounds.y),
    });
    window
        .set_position(position.clone())
        .map_err(|error| format!("Failed to move the window: {error}"))?;
    window
        .set_size(Size::Logical(LogicalSize {
            width: f64::from(bounds.width),
            height: f64::from(bounds.height),
        }))
        .map_err(|error| format!("Failed to size the window: {error}"))?;
    window
        .set_position(position)
        .map_err(|error| format!("Failed to move the window: {error}"))
}

/// A saved rect can point at a monitor that is no longer attached — and this window is unhidden by
/// the frontend, so an off-screen restore would look exactly like a hung app. Measured in PHYSICAL
/// pixels because that is the one coordinate space every monitor shares; a "logical virtual desktop"
/// does not exist on a mixed-DPI desk.
fn window_is_reachable(window: &WebviewWindow) -> bool {
    const MIN_VISIBLE_WIDTH: i32 = 120;
    const MIN_VISIBLE_HEIGHT: i32 = 32;

    let (Ok(position), Ok(size), Ok(monitors)) = (
        window.outer_position(),
        window.outer_size(),
        window.available_monitors(),
    ) else {
        return true; // Can't tell — leave the window where the user asked for it.
    };
    let (left, top) = (position.x, position.y);
    let (right, bottom) = (left + size.width as i32, top + size.height as i32);
    monitors.iter().any(|monitor| {
        let origin = monitor.position();
        let extent = monitor.size();
        let overlap_x = right.min(origin.x + extent.width as i32) - left.max(origin.x);
        let overlap_y = bottom.min(origin.y + extent.height as i32) - top.max(origin.y);
        overlap_x >= MIN_VISIBLE_WIDTH && overlap_y >= MIN_VISIBLE_HEIGHT
    })
}

fn restore_saved_window_bounds(window: &WebviewWindow, settings: &AppSettings) {
    let Some(bounds) = settings.window_bounds else {
        return;
    };
    if apply_window_bounds(window, &bounds).is_err() {
        return;
    }
    if !window_is_reachable(window) {
        let _ = window.center();
    }
    if settings.window_maximized {
        let _ = window.maximize();
    }
}

fn window_defaults_view(app: &AppHandle, window: Option<&WebviewWindow>) -> WindowDefaultsView {
    let settings = load_app_settings(app);
    let current = window.and_then(|window| window_bounds_of(window).ok());
    WindowDefaultsView {
        saved: settings.window_bounds,
        saved_maximized: settings.window_maximized,
        current,
        current_maximized: window
            .and_then(|window| window.is_maximized().ok())
            .unwrap_or(false),
    }
}

#[tauri::command]
fn get_window_defaults(app: AppHandle, window: WebviewWindow) -> WindowDefaultsView {
    window_defaults_view(&app, Some(&window))
}

#[tauri::command]
fn save_window_defaults(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<WindowDefaultsView, String> {
    let maximized = window.is_maximized().unwrap_or(false);
    // A minimized window reports a junk rect, and a maximized one reports the whole screen — neither
    // is the size to come back to, so in both cases the previously saved rect is kept and only the
    // maximized flag moves. With nothing saved yet, the current rect is still better than nothing.
    let usable = !maximized && !window.is_minimized().unwrap_or(false);
    let bounds = window_bounds_of(&window)?;
    change_app_settings(&app, |settings| {
        if (usable || settings.window_bounds.is_none()) && bounds.width > 0 && bounds.height > 0 {
            settings.window_bounds = Some(bounds);
        }
        settings.window_maximized = maximized;
    })?;
    Ok(window_defaults_view(&app, Some(&window)))
}

#[tauri::command]
fn clear_window_defaults(
    app: AppHandle,
    window: WebviewWindow,
) -> Result<WindowDefaultsView, String> {
    change_app_settings(&app, |settings| {
        settings.window_bounds = None;
        settings.window_maximized = false;
    })?;
    Ok(window_defaults_view(&app, Some(&window)))
}

fn remember_known_root(settings: &mut AppSettings, root: &str) {
    settings.known_roots.retain(|item| item != root);
    settings.known_roots.insert(0, root.to_string());
}

fn open_as_last_root(app: &AppHandle, root: &Path) -> Result<(), String> {
    let root = root.to_string_lossy();
    change_app_settings(app, |settings| {
        settings.last_root = Some(root.to_string());
        remember_known_root(settings, &root);
    })?;
    Ok(())
}

fn sidecar_path(root: &Path) -> PathBuf {
    root.join(SIDECAR_FILE_NAME)
}

/// How often, and how far apart, an unreadable sidecar is read again. Another program rewriting it in
/// place leaves it broken for some 25 ms; one that stays broken for a second is broken.
const SIDECAR_READ_ATTEMPTS: u32 = 20;
const SIDECAR_READ_RETRY: Duration = Duration::from_millis(50);
/// How long a save waits for a program that has the file open and does not let it be replaced — a virus
/// scanner, a backup, a script. Well inside the 15 s other writers wait for `SidecarLock`.
const SIDECAR_REPLACE_ATTEMPTS: u32 = 100;

/// Loads the library. No file yet is an empty library; a file that is there and cannot be read is NOT —
/// it comes back empty but marked `unreadable`, which every save refuses. Until 2026-12-22 the two were
/// the same, so one read landing in the middle of another program's write, followed by any save, would
/// have replaced every record, hand-sorted categories included.
fn load_library_config(root: &Path) -> LibraryConfig {
    let path = sidecar_path(root);
    let read = || match fs::read_to_string(&path) {
        Ok(data) => serde_json::from_str::<LibraryConfig>(&data).map_err(|error| error.to_string()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(LibraryConfig::default()),
        Err(error) => Err(error.to_string()),
    };
    let mut loaded = read();
    for _ in 1..SIDECAR_READ_ATTEMPTS {
        if loaded.is_ok() {
            break;
        }
        std::thread::sleep(SIDECAR_READ_RETRY);
        loaded = read();
    }
    let mut config = loaded.unwrap_or_else(|error| {
        eprintln!("{} cannot be read: {error}", path.display());
        LibraryConfig { unreadable: Some(error), ..LibraryConfig::default() }
    });
    config.kpop_extra_terms = load_kpop_terms(root);
    config.kpop_learned = kpop_learned::load(root).titles;
    config.root = Some(root.to_path_buf());
    config
}

/// Every described image's `(hash, vision_desc_chars)` — what `desc_cues::refresh` checks its
/// cache against.
fn described_images(config: &LibraryConfig) -> impl Iterator<Item = (&str, u32)> {
    config
        .images
        .iter()
        .filter_map(|(hash, record)| record.vision_desc_chars.map(|chars| (hash.as_str(), chars)))
}

/// Reads any descriptions written since the cue cache was last brought up to date, and hands the
/// result to the K-pop rule. `persist` as in `desc_cues::refresh`.
fn refresh_desc_cues(root: &Path, config: &mut LibraryConfig, persist: bool) {
    let cues = desc_cues::refresh(root, described_images(config), persist);
    config.desc_cues = Some(cues);
}

/// An error when the library file exists and could not be read. `config` is an empty stand-in then, and nothing
/// may be concluded or saved from it.
fn check_readable(root: &Path, config: &LibraryConfig) -> Result<(), String> {
    config.unreadable.as_ref().map_or(Ok(()), |error| {
        Err(format!("{} exists but cannot be read ({error}). Restore it from a .bak copy beside it.", sidecar_path(root).display()))
    })
}

/// Writes the library through a temporary file and a rename, so a reader sees the old file or the new
/// one and never half of either, and a crash part-way leaves the old one.
fn save_library_config(root: &Path, config: &LibraryConfig) -> Result<(), String> {
    static WRITES: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let path = sidecar_path(root);
    check_readable(root, config)
        .map_err(|error| format!("Nothing was saved: {error} Saving now would replace the whole library with an empty one."))?;
    let data = serde_json::to_string_pretty(config)
        .map_err(|error| format!("Failed to serialize library data: {error}"))?;
    let failed = |error: io::Error| format!("Failed to save library data: {error}");
    let temporary = root.join(format!(
        "{SIDECAR_FILE_NAME}.{}.{}.tmp",
        std::process::id(),
        WRITES.fetch_add(1, Ordering::Relaxed)
    ));
    let written = File::create(&temporary)
        .and_then(|mut file| io::Write::write_all(&mut file, data.as_bytes()).and_then(|()| file.sync_all()));
    // Windows refuses the rename while another program holds the file open without sharing deletes.
    let result = written.and_then(|()| {
        let mut renamed = fs::rename(&temporary, &path);
        for _ in 1..SIDECAR_REPLACE_ATTEMPTS {
            if renamed.is_ok() {
                break;
            }
            std::thread::sleep(SIDECAR_READ_RETRY);
            renamed = fs::rename(&temporary, &path);
        }
        renamed
    });
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result.map_err(failed)?;
    // The library is saved by now, so trouble with its history is reported and does not fail the save.
    if let Err(error) = note_history(root, config) {
        eprintln!("{error}");
    }
    Ok(())
}

/// Brings the label history up to the library just saved, and does its weekly and monthly jobs. The first
/// time, the `.bak` copies beside the library become the first versions.
fn note_history(root: &Path, config: &LibraryConfig) -> Result<(), String> {
    if config.images.is_empty() {
        return Ok(());
    }
    let mut db = history::open(root)?;
    history::begin(root, &mut db)?;
    history::note_paths(&mut db, config.images.iter().map(|(hash, record)| (hash.as_str(), record.last_known_path.as_str())))?;
    let categories = config.images.iter().map(|(hash, record)| {
        (hash.as_str(), (record.category.clone(), record.classified_by.clone()), record.classified_at.as_deref())
    });
    history::note(&mut db, history::CATEGORY, "library", categories)?;
    let levels = content_levels(config);
    history::note(&mut db, history::LEVEL, "library", levels.into_iter().map(|(hash, label)| (hash, label, None)))?;
    history::note(&mut db, "text", "library", text_amounts(config).into_iter().map(|(hash, label)| (hash, label, None)))?;
    let gone = marks_left_behind(config, history::marks_from_categories(&db)?);
    let gone = gone.iter().map(|hash| (hash.as_str(), (None, None), None));
    history::note(&mut db, "mark", "library", marks(config).into_iter().map(|(hash, label)| (hash, label, None)).chain(gone))?;
    drop(db);
    history::upkeep(root, second_backup_folder(root).as_deref())
}

/// Where the second copy of a backup goes: the app's own folder, when that is on another disk than the
/// library.
fn second_backup_folder(root: &Path) -> Option<PathBuf> {
    let drive = |path: &Path| path.components().next().map(|part| part.as_os_str().to_ascii_lowercase());
    let app_data = PathBuf::from(std::env::var_os("APPDATA")?);
    if drive(&app_data) == drive(root) {
        return None;
    }
    let library = root.file_name()?.to_string_lossy().into_owned();
    Some(app_data.join("com.slaur.image-categorizer").join("library-backups").join(library))
}

/// The NSFW level of every image, apart from the category it is filed under: a Suggestive K-pop frame is
/// Suggestive here. "not checked" is an image the full rating has not reached; "quick check" beside it means
/// NudeNet found nothing.
fn content_levels(config: &LibraryConfig) -> Vec<(&str, history::Label)> {
    let rule = ContentRule::of(config);
    let level = |value: &str, by: Option<&str>| (Some(value.to_string()), by.map(str::to_string));
    config
        .images
        .iter()
        .map(|(hash, record)| {
            let by_hand = record.classified_by.as_deref() == Some(history::BY_HAND);
            let label = match record.category.as_deref().filter(|_| by_hand) {
                Some(category @ (EXPLICIT_CATEGORY | NUDITY_CATEGORY | SUGGESTIVE_CATEGORY)) => {
                    level(&category.to_ascii_lowercase(), Some(history::BY_HAND))
                }
                Some(GUEST_SAFE_CATEGORY) => level("guest safe", Some(history::BY_HAND)),
                _ => match (rule.verdict(hash, record), rule.ratings.get(hash).map(|rated| rated.rating)) {
                    (Some((category, CLASSIFIED_BY_RATING)), _) => level(&category.to_ascii_lowercase(), Some("rating")),
                    (Some((category, _)), _) => level(&category.to_ascii_lowercase(), Some("quick check")),
                    (None, Some(Rating::Safe)) => level("safe", Some("rating")),
                    (None, Some(_)) => level("unsure", Some("rating")),
                    (None, None) => level("not checked", record.nsfw_score.map(|_| "quick check")),
                },
            };
            (hash.as_str(), label)
        })
        .collect()
}

/// How much there is to read in each image: "low" or "high", by the rule that splits Low Text from High Text.
/// Apart from the category, so a K-pop frame or a Suggestive one has it too.
fn text_amounts(config: &LibraryConfig) -> Vec<(&str, history::Label)> {
    let (words, area) = ocr_thresholds(config);
    let ui_screens: HashSet<&str> = kpop_cues(config)
        .iter()
        .filter(|(_, cue)| ui_screen::describes_ui(&cue.lead))
        .filter_map(|(hash, _)| config.images.get_key_value(hash).map(|(hash, _)| hash.as_str()))
        .collect();
    config
        .images
        .iter()
        .filter_map(|(hash, record)| {
            let by_hand = record.classified_by.as_deref() == Some(history::BY_HAND);
            let amount = match record.category.as_deref().filter(|_| by_hand) {
                Some(LOW_TEXT_CATEGORY) => ("low", history::BY_HAND),
                Some(HIGH_TEXT_CATEGORY) => ("high", history::BY_HAND),
                _ => {
                    let low = record.ocr_word_count? <= words && record.ocr_text_area_ratio? <= area;
                    (if low && !ui_screens.contains(hash.as_str()) { "low" } else { "high" }, "ocr")
                }
            };
            Some((hash.as_str(), (Some(amount.0.to_string()), Some(amount.1.to_string()))))
        })
        .collect()
}

/// Images that were moved out of the category their mark came from, so the mark goes as well: it is what keeps
/// them out of every analysis pass. Not when the category itself is gone, renamed or deleted — nobody took those
/// images out of it — nor when the image is.
fn marks_left_behind(config: &LibraryConfig, marked: Vec<(String, String)>) -> Vec<String> {
    let moved_out = |(hash, mark): &(String, String)| {
        config.categories.iter().any(|name| is_mark_category(name) && name.eq_ignore_ascii_case(mark))
            // In the other mark category it has that one's mark, which `marks` sees to.
            && config.images.get(hash).is_some_and(|record| !record.category.as_deref().is_some_and(is_mark_category))
    };
    marked.into_iter().filter(moved_out).map(|(hash, _)| hash).collect()
}

fn is_mark_category(name: &str) -> bool {
    matches!(name, "Low quality" | "Previously pinned")
}

/// The categories that say neither what an image shows nor how revealing it is: marks of their own.
fn marks(config: &LibraryConfig) -> Vec<(&str, history::Label)> {
    config
        .images
        .iter()
        .map(|(hash, record)| {
            let mark = record.category.as_deref().filter(|name| is_mark_category(name));
            (hash.as_str(), (mark.map(str::to_ascii_lowercase), mark.and(record.classified_by.clone())))
        })
        .filter(|(_, label)| label.0.is_some())
        .collect()
}

/// A label the rules leave alone: set by hand, or put back from an earlier version.
fn is_settled(record: &ImageRecord) -> bool {
    matches!(record.classified_by.as_deref(), Some(history::BY_HAND | history::BY_RESTORED))
}

fn now_iso() -> String {
    iso_of(SystemTime::now())
}

fn iso_of(time: SystemTime) -> String {
    let duration = time
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let secs = duration.as_secs();
    let millis = duration.subsec_millis();
    let days = secs / 86400;
    let (y, m, d) = civil_from_days(days as i64);
    let rem = secs % 86400;
    format!(
        "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

// Howard Hinnant's days-from-civil algorithm (inverse), public-domain.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn root_path(root: &str) -> Result<PathBuf, String> {
    let path = PathBuf::from(root);
    if !path.is_dir() {
        return Err("Root folder does not exist.".to_string());
    }
    Ok(path)
}

fn path_name(path: &Path) -> String {
    path.file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("Untitled")
        .to_string()
}

fn is_image_path(path: &Path) -> bool {
    path.extension()
        .and_then(|ext| ext.to_str())
        .map(|ext| IMAGE_EXTS.iter().any(|candidate| candidate.eq_ignore_ascii_case(ext)))
        .unwrap_or(false)
}

fn system_time_ms(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or_default()
}

fn has_forbidden_name_char(value: &str) -> bool {
    value
        .chars()
        .any(|ch| matches!(ch, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || ch.is_control())
}

fn validate_child_name(value: &str, kind: &str) -> Result<String, String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(format!("{kind} name cannot be empty."));
    }
    if trimmed == "." || trimmed == ".." || trimmed.ends_with('.') || has_forbidden_name_char(trimmed) {
        return Err(format!("{kind} name contains characters Windows cannot use in filenames."));
    }
    Ok(trimmed.to_string())
}

fn preset_regex(preset: &str) -> Option<&'static str> {
    match preset {
        "YYYY-MM" => Some(r"^\d{4}-\d{2}$"),
        "YYYY_MM" => Some(r"^\d{4}_\d{2}$"),
        "MM-YYYY" => Some(r"^\d{2}-\d{4}$"),
        "Month YYYY" => Some(
            r"^(?i)(January|February|March|April|May|June|July|August|September|October|November|December) \d{4}$",
        ),
        _ => None,
    }
}

fn effective_pattern(config: &LibraryConfig) -> Option<String> {
    if let Some(custom) = config.source_pattern_regex.as_ref().filter(|value| !value.trim().is_empty()) {
        return Some(custom.clone());
    }
    config
        .source_pattern_preset
        .as_deref()
        .and_then(preset_regex)
        .map(|pattern| pattern.to_string())
}

fn detect_source_folders(root: &Path, config: &LibraryConfig) -> Result<Vec<(String, bool)>, String> {
    let pattern = effective_pattern(config);
    let regex = match pattern {
        Some(pattern) => Some(Regex::new(&pattern).map_err(|error| format!("Invalid source pattern: {error}"))?),
        None => None,
    };

    let mut folders: Vec<(String, bool)> = Vec::new();
    let entries = fs::read_dir(root).map_err(|error| format!("Failed to read root folder: {error}"))?;
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let name = path_name(&path);
        if name.starts_with('.') {
            continue;
        }
        let matches_pattern = regex.as_ref().map(|re| re.is_match(&name)).unwrap_or(false);
        let is_manual = config.manual_source_folders.iter().any(|folder| folder == &name);
        if matches_pattern || is_manual {
            folders.push((name, is_manual));
        }
    }

    folders.sort_by(|a, b| a.0.to_lowercase().cmp(&b.0.to_lowercase()));
    Ok(folders)
}

/// The source folder a record belongs to, read back out of its stored relative path. Paths are
/// stored with '/' separators (see `scanned_image`); a path with no separator is a file sitting
/// directly in the root, which `ROOT_SOURCE_FOLDER` represents.
fn record_source_folder(last_known_path: &str) -> &str {
    match last_known_path.split_once('/') {
        Some((folder, _)) => folder,
        None => ROOT_SOURCE_FOLDER,
    }
}

struct ScannedImage {
    relative_path: String,
    absolute_path: PathBuf,
    name: String,
    source_folder: String,
    size: u64,
    modified_ms: u64,
    hash: String,
}

fn hash_file(path: &Path, size: u64) -> Result<String, String> {
    let file = File::open(path).map_err(|error| format!("Failed to open {}: {error}", path.display()))?;

    // `Read::read` is allowed to return fewer bytes than asked for without being at EOF, which a
    // single call would silently treat as the whole sample — yielding a different hash for a file
    // that never changed, orphaning its record and losing that image's category. `read_to_end` on a
    // capped reader keeps reading until the cap or real EOF. It hashes the identical bytes a full
    // single read would have, so hashes already stored in sidecars stay valid.
    let mut buffer = Vec::with_capacity(HASH_SAMPLE_BYTES.min(size as usize));
    file.take(HASH_SAMPLE_BYTES as u64)
        .read_to_end(&mut buffer)
        .map_err(|error| format!("Failed to read {}: {error}", path.display()))?;

    let mut hasher = DefaultHasher::new();
    size.hash(&mut hasher);
    buffer[..].hash(&mut hasher);
    Ok(format!("{:016x}", hasher.finish()))
}

/// Maps a known relative path to the hash last computed for it, plus the size/mtime it had at
/// that moment. Built from the sidecar's existing records — no extra file to keep in sync.
type HashIndex = HashMap<String, (String, u64, u64)>;

fn build_hash_index(config: &LibraryConfig) -> HashIndex {
    config
        .images
        .iter()
        .filter_map(|(hash, record)| match (record.size, record.modified_ms) {
            (Some(size), Some(modified_ms)) => Some((
                record.last_known_path.clone(),
                (hash.clone(), size, modified_ms),
            )),
            _ => None,
        })
        .collect()
}

/// Builds the scan entry for one image file, reusing the cached hash when the file is byte-for-byte
/// the file we hashed last time (same path, size and mtime). Hashing reads 64KB off disk per image,
/// so on a large library skipping it is the difference between a refresh costing a gigabyte of
/// reads and costing a directory listing.
///
/// A file that cannot be read goes into `unread` instead: one of them used to end the whole scan.
fn scan_image(
    root: &Path,
    source_folder: &str,
    path: PathBuf,
    hash_index: &HashIndex,
    images: &mut Vec<ScannedImage>,
    unread: &mut HashSet<String>,
) {
    let name = path_name(&path);
    let relative_path = path
        .strip_prefix(root)
        .map(|value| value.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| name.clone());
    let read = fs::metadata(&path).map_err(|error| format!("Failed to read {}: {error}", path.display())).and_then(|metadata| {
        let size = metadata.len();
        let modified_ms = metadata.modified().map(system_time_ms).unwrap_or_default();
        let cached = hash_index
            .get(&relative_path)
            .filter(|(_, cached_size, cached_modified)| *cached_size == size && *cached_modified == modified_ms)
            .map(|(hash, _, _)| hash.clone());
        Ok((size, modified_ms, cached.map_or_else(|| hash_file(&path, size), Ok)?))
    });
    let (size, modified_ms, hash) = match read {
        Ok(read) => read,
        Err(error) => {
            eprintln!("{error}");
            unread.insert(relative_path);
            return;
        }
    };

    images.push(ScannedImage {
        relative_path,
        absolute_path: path,
        name,
        source_folder: source_folder.to_string(),
        size,
        modified_ms,
        hash,
    });
}

/// Returns `Ok(false)` when `is_cancelled` went true part-way through — the caller throws the
/// half-built image list away, so an interrupted walk records nothing.
#[allow(clippy::too_many_arguments)]
fn collect_images_in_folder(
    root: &Path,
    source_folder: &str,
    folder: &Path,
    depth: usize,
    hash_index: &HashIndex,
    images: &mut Vec<ScannedImage>,
    unread: &mut HashSet<String>,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<bool, String> {
    let entries = fs::read_dir(folder).map_err(|error| format!("Failed to read folder {}: {error}", folder.display()))?;
    for entry in entries.filter_map(Result::ok) {
        // Per entry, not per folder: a single month folder can hold tens of thousands of images,
        // and hashing an uncached one reads 64KB off disk. An atomic load costs nothing next to it.
        if is_cancelled() {
            return Ok(false);
        }
        let path = entry.path();
        let name = path_name(&path);
        if name.starts_with('.') {
            continue;
        }
        if path.is_file() && is_image_path(&path) {
            scan_image(root, source_folder, path, hash_index, images, unread);
        } else if path.is_dir()
            && depth < MAX_SCAN_DEPTH
            && !collect_images_in_folder(root, source_folder, &path, depth + 1, hash_index, images, unread, is_cancelled)?
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn collect_direct_images_in_folder(
    root: &Path,
    source_folder: &str,
    folder: &Path,
    hash_index: &HashIndex,
    images: &mut Vec<ScannedImage>,
    unread: &mut HashSet<String>,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<bool, String> {
    let entries = fs::read_dir(folder).map_err(|error| format!("Failed to read folder {}: {error}", folder.display()))?;
    for entry in entries.filter_map(Result::ok) {
        if is_cancelled() {
            return Ok(false);
        }
        let path = entry.path();
        let name = path_name(&path);
        if name.starts_with('.') || !path.is_file() || !is_image_path(&path) {
            continue;
        }
        scan_image(root, source_folder, path, hash_index, images, unread);
    }
    Ok(true)
}

/// Merges freshly computed analysis results into whatever is on disk *now*, rather than writing back
/// the snapshot the pass started from.
///
/// A pass over ~20k images runs for hours. The old code loaded the config once at the start, mutated
/// that copy throughout, and saved it at the end — so any manual category, import, threshold or
/// folder change the user made during those hours was silently overwritten by the stale copy. The
/// nightly job is a *separate process*, so the in-process `AtomicBool` guards could never fix this.
/// Re-reading immediately before writing narrows the clobber window from hours to microseconds.
fn commit_analysis<F>(root: &Path, apply: F) -> Result<(), String>
where
    F: FnOnce(&mut LibraryConfig),
{
    // Cross-process: image-viewer-tauri writes this same sidecar, and so does
    // a second instance of this app. Held for the whole read-modify-write.
    let _sidecar_lock = SidecarLock::acquire(root);
    let mut config = load_library_config(root);
    apply(&mut config);
    // A Describe run commits after every image; picking up that image's description here is what
    // lets it reach K-pop in the same save. In memory only — see `desc_cues::refresh`.
    refresh_desc_cues(root, &mut config, false);
    reclassify_nsfw_categories(&mut config);
    reclassify_text_categories(&mut config);
    save_library_config(root, &config)
}

fn commit_text_results(root: &Path, results: &mut Vec<(String, u32, f32)>) -> Result<(), String> {
    if results.is_empty() {
        return Ok(());
    }
    commit_analysis(root, |config| {
        for (hash, word_count, area_ratio) in results.iter() {
            if let Some(record) = config.images.get_mut(hash) {
                record.ocr_word_count = Some(*word_count);
                record.ocr_text_area_ratio = Some(*area_ratio);
            }
        }
    })?;
    results.clear();
    Ok(())
}

fn commit_nsfw_results(root: &Path, results: &mut Vec<(String, f32, f32, Vec<String>)>) -> Result<(), String> {
    if results.is_empty() {
        return Ok(());
    }
    commit_analysis(root, |config| {
        for (hash, score, suggestive, labels) in results.iter() {
            if let Some(record) = config.images.get_mut(hash) {
                record.nsfw_score = Some(*score);
                record.suggestive_score = Some(*suggestive);
                record.nsfw_labels = Some(labels.clone());
            }
        }
    })?;
    results.clear();
    Ok(())
}

fn commit_extraction_results(root: &Path, results: &mut Vec<(String, u32)>) -> Result<(), String> {
    if results.is_empty() {
        return Ok(());
    }
    commit_analysis(root, |config| {
        for (hash, chars) in results.iter() {
            if let Some(record) = config.images.get_mut(hash) {
                record.ocr_text_chars = Some(*chars);
            }
        }
    })?;
    results.clear();
    Ok(())
}

/// One frame's title-band readings from a title pass. `None` = not read this time (not owed, or
/// the read failed), which leaves the stored field as it was.
struct TitleReading {
    hash: String,
    english: Option<String>,
    korean: Option<String>,
}

fn commit_chunk_results(root: &Path, results: &mut Vec<TitleReading>) -> Result<(), String> {
    if results.is_empty() {
        return Ok(());
    }
    commit_analysis(root, |config| {
        for reading in results.iter() {
            if let Some(record) = config.images.get_mut(&reading.hash) {
                if let Some(title) = &reading.english {
                    record.video_title = Some(title.clone());
                }
                if let Some(title) = &reading.korean {
                    record.video_title_ko = Some(title.clone());
                }
            }
        }
    })?;
    results.clear();
    Ok(())
}

fn commit_vision_results(root: &Path, results: &mut Vec<(String, u32)>) -> Result<(), String> {
    if results.is_empty() {
        return Ok(());
    }
    commit_analysis(root, |config| {
        for (hash, chars) in results.iter() {
            if let Some(record) = config.images.get_mut(hash) {
                record.vision_desc_chars = Some(*chars);
                // A forced re-describe that finally got through lifts the quarantine it overrode.
                record.vision_quarantined_at = None;
            }
        }
    })?;
    results.clear();
    Ok(())
}

/// Records images the Describe pass set aside for taking the model server down twice. Committed the
/// moment it is decided, like a description, so a Stop straight afterwards cannot lose it and let the
/// next night take the server down on the same picture again.
fn commit_vision_quarantine(root: &Path, hashes: &mut Vec<String>) -> Result<(), String> {
    if hashes.is_empty() {
        return Ok(());
    }
    let at = now_iso();
    commit_analysis(root, |config| {
        for hash in hashes.iter() {
            if let Some(record) = config.images.get_mut(hash) {
                record.vision_quarantined_at = Some(at.clone());
            }
        }
    })?;
    hashes.clear();
    Ok(())
}

fn ocr_thresholds(config: &LibraryConfig) -> (u32, f32) {
    (
        config.ocr_word_threshold.unwrap_or(DEFAULT_OCR_WORD_THRESHOLD),
        config.ocr_area_threshold.unwrap_or(DEFAULT_OCR_AREA_THRESHOLD),
    )
}

fn ensure_category(config: &mut LibraryConfig, name: &str) {
    if !config.categories.iter().any(|item| item == name) {
        config.categories.push(name.to_string());
    }
}

fn ensure_analysis_categories(config: &mut LibraryConfig) {
    if config.images.values().any(|record| record.nsfw_score.is_some()) {
        ensure_category(config, EXPLICIT_CATEGORY);
        ensure_category(config, SUGGESTIVE_CATEGORY);
    }
    if config.images.values().any(|record| record.ocr_word_count.is_some()) {
        ensure_category(config, LOW_TEXT_CATEGORY);
        ensure_category(config, HIGH_TEXT_CATEGORY);
    }
}

/// Re-applies the Explicit → Mosaic → Suggestive → K-pop → Low/High Text order to every record not
/// sorted by hand, and returns why each K-pop frame is K-pop (the Analysis panel's breakdown; every
/// other caller drops it).
fn reclassify_text_categories(config: &mut LibraryConfig) -> HashMap<String, KpopReason> {
    let any_analyzed = config.images.values().any(|record| record.ocr_word_count.is_some());
    if !any_analyzed && !config.ratings_in_use {
        return HashMap::new();
    }

    let leading = LeadingRules::of(config);
    let (word_threshold, area_threshold) = ocr_thresholds(config);
    ensure_category(config, LOW_TEXT_CATEGORY);
    ensure_category(config, HIGH_TEXT_CATEGORY);
    if !leading.mosaics.is_empty() {
        ensure_category(config, mosaic::MOSAIC_CATEGORY);
    }

    let kpop = kpop_frames(config, &leading, word_threshold, area_threshold);
    if !kpop.is_empty() {
        ensure_category(config, kpop::KPOP_CATEGORY);
    }

    for (hash, record) in config.images.iter_mut() {
        if is_settled(record) {
            continue;
        }
        if let Some((category, classified_by)) = leading.verdict(hash, record) {
            if record.category.as_deref() != Some(category) {
                record.category = Some(category.to_string());
                record.classified_by = Some(classified_by.to_string());
                record.classified_at = Some(now_iso());
            }
            // Explicit, Mosaic and Suggestive win over the text categories, and the `continue` below
            // is what enforces that.
            // This used to also null `ocr_word_count`/`ocr_text_area_ratio` here, which threw away
            // real OCR results on every single scan: the card then read "Text: not analyzed" forever,
            // and raising the NSFW threshold later released the image with no text data to classify
            // it by, forcing an expensive re-OCR. Keeping the data costs nothing and changes nothing
            // about which category wins.
            continue;
        }
        // Suggestive, where it comes after K-pop: a K-pop frame goes on to the rules below, which put
        // it in K-pop, or in High Text when it is one to read.
        if let Some((category, classified_by)) =
            leading.suggestive_after_kpop(hash, record).filter(|_| !kpop.contains_key(hash))
        {
            if record.category.as_deref() != Some(category) {
                record.category = Some(category.to_string());
                record.classified_by = Some(classified_by.to_string());
                record.classified_at = Some(now_iso());
            }
            continue;
        }
        let (Some(word_count), Some(area_ratio)) = (record.ocr_word_count, record.ocr_text_area_ratio) else {
            continue;
        };
        let is_low_text = word_count <= word_threshold && area_ratio <= area_threshold;
        // K-pop sits between the leading rules and the text categories, and takes only what would otherwise
        // be Low Text: a High Text frame under a K-pop title (lyrics, a scrolled comment section) is
        // read for its text and stays High Text. An app or web page is High Text however few words
        // it has (`ui_screen`), so it is never K-pop's either.
        let (category, classified_by) = if !is_low_text {
            (HIGH_TEXT_CATEGORY, "auto")
        } else if leading.ui_screens.contains(hash) {
            (HIGH_TEXT_CATEGORY, ui_screen::CLASSIFIED_BY_UI)
        } else if kpop.contains_key(hash) {
            (kpop::KPOP_CATEGORY, kpop::CLASSIFIED_BY_KPOP)
        } else {
            (LOW_TEXT_CATEGORY, "auto")
        };
        if record.category.as_deref() != Some(category) {
            record.category = Some(category.to_string());
            record.classified_by = Some(classified_by.to_string());
            record.classified_at = Some(now_iso());
        }
    }
    kpop
}

/// Why a frame is K-pop. In precedence order: a frame several of these apply to is reported under
/// the first, so the Analysis panel's breakdown adds up to the category's size.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum KpopReason {
    /// The built-in rules, or the terms file, over the title band as OCR read it.
    Title,
    /// A title learned from a frame sorted into K-pop by hand — the index into `kpop_learned`.
    Learned(usize),
    /// The built-in rules over the vision model's quote of the title.
    Described,
    /// A tab strip naming K-pop, on a frame whose description says it shows a music video.
    TabStrip,
    /// The opening of the description names K-pop or a K-pop act.
    Lead,
    /// Not described itself, but the described frames of the same video (same OCR title) were
    /// quoted with a K-pop title. Describe samples ~10 frames per video, so without this the rest
    /// of a video the descriptions identified stayed Low Text.
    SameVideo,
    /// The image's record says it shows K-pop (only once ratings are in use).
    Seen,
    /// No title of its own, captured between two K-pop frames.
    Neighbour,
}

/// The description cues the K-pop rule reads: the ones handed in, else this library's cache.
fn kpop_cues(config: &LibraryConfig) -> Arc<desc_cues::CueMap> {
    config
        .desc_cues
        .clone()
        .or_else(|| config.root.as_deref().map(desc_cues::shared))
        .unwrap_or_default()
}

/// The content ratings: the ones handed in, else this library's database.
fn content_ratings(config: &LibraryConfig) -> Arc<records::RatingMap> {
    config
        .ratings
        .clone()
        .or_else(|| config.root.as_deref().map(records::shared))
        .unwrap_or_default()
}

/// The images that are K-pop and why: by their own title, by what their description says, by a
/// learned title, or filled in from both neighbours (`kpop::fill_from_neighbours`).
///
/// Worked out as a map BEFORE any category is written, so a filled frame is assigned once. Applying
/// the fill as a second write after the text categories would move it K-pop → Low Text → K-pop
/// within one call — and `classified_at` is stamped on every change, so it would read as fresh
/// activity on every single save (the dashboard's activity strip depends on it changing only when
/// the category really does).
///
/// Derived from the titles every time, never stored as a decision: a name added to the terms file
/// takes the old frames of that group at the next save, and one removed releases them.
fn kpop_frames(
    config: &LibraryConfig,
    leading: &LeadingRules,
    word_threshold: u32,
    area_threshold: f32,
) -> HashMap<String, KpopReason> {
    let matcher = kpop::Matcher::new(&config.kpop_extra_terms);
    let learned = kpop_learned::LearnedMatcher::new(&config.kpop_learned);
    let cues = kpop_cues(config);
    // ~3,000 distinct OCR titles across ~40,000 titled frames, and this runs on every checkpoint
    // save, so each title pair is judged once. Same for the descriptions' titles, which repeat per
    // video too.
    let mut ocr_verdicts: HashMap<(&str, &str), Option<KpopReason>> = HashMap::new();
    let mut described_verdicts: HashMap<&str, Option<KpopReason>> = HashMap::new();
    let learned_index = |reading: &str| {
        if learned.is_empty() {
            None
        } else {
            learned.find(&kpop_learned::normalize(reading)).map(KpopReason::Learned)
        }
    };
    let mut matched: HashMap<String, KpopReason> = HashMap::new();
    // What each frame said, kept for the second look below: (timestamp, hash, its video's key,
    // titled, headed for Low Text, quoted with one title by its description).
    let mut facts: Vec<(Option<i64>, &str, Option<String>, bool, bool, bool)> = Vec::new();
    // Per video (normalized OCR title): how many of its frames the description quoted with a single
    // title, and how many of those quotes were K-pop.
    let mut video_votes: HashMap<String, (usize, usize)> = HashMap::new();

    for (hash, record) in &config.images {
        let english = record.video_title.as_deref().unwrap_or("");
        let korean = record.video_title_ko.as_deref().unwrap_or("");
        let titled = !english.is_empty() || !korean.is_empty();
        let by_title = if titled {
            *ocr_verdicts.entry((english, korean)).or_insert_with(|| {
                if matcher.matches_any(&[english, korean]) {
                    Some(KpopReason::Title)
                } else {
                    learned_index(english).or_else(|| learned_index(korean))
                }
            })
        } else {
            None
        };

        // Headed for Low Text — the only frames K-pop can take, and so the only ones whose
        // description is worth reading here.
        let low_text_candidate = record.classified_by.as_deref() != Some("manual")
            && leading.verdict(hash, record).is_none()
            && !leading.ui_screens.contains(hash.as_str())
            && record
                .ocr_word_count
                .zip(record.ocr_text_area_ratio)
                .is_some_and(|(words, area)| words <= word_threshold && area <= area_threshold);
        let cue = if low_text_candidate { cues.get(hash.as_str()) } else { None };
        let reason = by_title.or_else(|| {
            let cue = cue?;
            if !cue.title.is_empty() {
                let by_described = *described_verdicts.entry(cue.title.as_str()).or_insert_with(|| {
                    // Of a tab strip, only the tabs that could be on screen — not an audio
                    // player's, which names the soundtrack (`desc_cues::visible_tabs`).
                    let visible = if cue.tab_strip { desc_cues::visible_tabs(&cue.title) } else { cue.title.clone() };
                    if matcher.matches_any(&[&visible]) {
                        Some(KpopReason::Described)
                    } else {
                        learned_index(&visible)
                    }
                });
                // An ambiguous name in a quoted title, confirmed by the description calling the
                // picture a music video — not memoized: the lead is the frame's own.
                let by_described = by_described.or_else(|| {
                    (!cue.tab_strip && matcher.ambiguous_confirmed_by(&cue.title, &cue.lead)).then_some(KpopReason::Described)
                });
                if let Some(found) = by_described {
                    if !cue.tab_strip {
                        return Some(found);
                    }
                    // A tab strip says what was OPEN. It counts only when the picture itself is
                    // described as a music video.
                    if kpop::describes_music_video(&cue.lead) {
                        return Some(KpopReason::TabStrip);
                    }
                }
            }
            matcher.describes_kpop(&cue.lead).then_some(KpopReason::Lead)
        });
        let reason = reason
            .or_else(|| (low_text_candidate && leading.content.seen_as_kpop(hash)).then_some(KpopReason::Seen));
        if let Some(reason) = reason {
            matched.insert(hash.clone(), reason);
        }

        let described_single = cue.is_some_and(|cue| !cue.title.is_empty() && !cue.tab_strip);
        // Only titles long enough to stand for one video group frames into a video: OCR junk like
        // "I" or "MV" is shared by unrelated videos.
        let video = (titled && low_text_candidate && by_title.is_none())
            .then(|| kpop_learned::normalize(if english.is_empty() { korean } else { english }))
            .filter(|key| kpop_learned::learnable(key));
        if let Some(video) = &video {
            if described_single {
                let votes = video_votes.entry(video.clone()).or_default();
                votes.0 += 1;
                if reason == Some(KpopReason::Described) {
                    votes.1 += 1;
                }
            }
        }
        let name = record.last_known_path.rsplit('/').next().unwrap_or(&record.last_known_path);
        let ts = text_index::timestamp_from_name(name);
        facts.push((ts, hash.as_str(), video, titled, low_text_candidate, described_single));
    }

    // A video takes the K-pop verdict when at least half of its described frames were quoted with a
    // K-pop title — one stray quote among ten does not decide a video.
    let mut frames: Vec<(i64, kpop::Evidence, &str)> = Vec::new();
    for (ts, hash, video, titled, low_text_candidate, described_single) in facts {
        if !matched.contains_key(hash) {
            let voted = video
                .as_ref()
                .and_then(|video| video_votes.get(video))
                .is_some_and(|(described, kpop)| *kpop > 0 && kpop * 2 >= *described);
            if voted {
                matched.insert(hash.to_string(), KpopReason::SameVideo);
            }
        }
        let Some(ts) = ts else { continue };
        let evidence = if matched.contains_key(hash) {
            kpop::Evidence::Kpop
        } else if titled || (low_text_candidate && described_single) {
            // Any titled frame says what the session was showing, whatever its own category — and
            // so does one the description quotes a single other title for.
            kpop::Evidence::Other
        } else if config.images[hash].video_title.is_some() && low_text_candidate {
            // Scanned and untitled (not merely not-yet-scanned), and headed for Low Text.
            kpop::Evidence::Candidate
        } else {
            continue;
        };
        frames.push((ts, evidence, hash));
    }

    for hash in kpop::fill_from_neighbours(frames, kpop::NEIGHBOUR_WINDOW_SECS) {
        matched.insert(hash.to_string(), KpopReason::Neighbour);
    }
    matched
}

/// Teaches the learned-titles list from every frame in K-pop by hand, and returns what it added.
/// Writes the list only when something was added, and only when `persist` (a preview learns in
/// memory). Readings the rules already accept are skipped (`kpop_learned::learn`), as are tab
/// strips: a line of five tab names does not stand for a video.
fn learn_kpop_titles(
    root: &Path,
    config: &mut LibraryConfig,
    persist: bool,
) -> Result<Vec<kpop_learned::LearnedTitle>, String> {
    let hand_sorted: Vec<&str> = config
        .images
        .iter()
        .filter(|(_, record)| {
            record.category.as_deref() == Some(kpop::KPOP_CATEGORY) && record.classified_by.as_deref() == Some("manual")
        })
        .map(|(hash, _)| hash.as_str())
        .collect();
    if hand_sorted.is_empty() {
        return Ok(Vec::new());
    }
    let matcher = kpop::Matcher::new(&config.kpop_extra_terms);
    let cues = kpop_cues(config);
    let mut file = kpop_learned::load(root);
    let frames = hand_sorted.iter().filter_map(|hash| {
        let record = config.images.get(*hash)?;
        let described = cues
            .get(*hash)
            .filter(|cue| !cue.tab_strip)
            .map_or("", |cue| cue.title.as_str());
        Some(kpop_learned::HandSorted {
            hash: *hash,
            path: record.last_known_path.as_str(),
            ocr: [
                record.video_title.as_deref().unwrap_or(""),
                record.video_title_ko.as_deref().unwrap_or(""),
            ],
            described,
        })
    });
    let added = kpop_learned::learn(&mut file, frames, |reading| matcher.matches_any(&[reading]), &now_iso());
    if !added.is_empty() {
        if persist {
            kpop_learned::save(root, &file)?;
        }
        config.kpop_learned = file.titles;
    }
    Ok(added)
}

/// Changes something the library file holds, then looks through the folders again. The lock covers the change
/// alone; the scan takes it for its own save.
fn change_and_rescan(root: &Path, change: impl FnOnce(&mut LibraryConfig) -> Result<(), String>) -> Result<LibraryView, String> {
    change_library(root, change)?;
    scan_and_reconcile(root)
}

/// Cross-process: image-viewer-tauri writes this same sidecar, and so does a second instance of this app. The
/// lock is held for the whole read-modify-write.
fn change_library(root: &Path, change: impl FnOnce(&mut LibraryConfig) -> Result<(), String>) -> Result<(), String> {
    let _sidecar_lock = SidecarLock::acquire(root);
    let mut config = load_library_config(root);
    change(&mut config)?;
    save_library_config(root, &config)
}

fn scan_and_reconcile(root: &Path) -> Result<LibraryView, String> {
    // No cancel source: the sync commands behind this one are short user-driven reads, and the CLI
    // has no Stop button to press. The passes call the cancellable form below instead.
    scan_and_reconcile_cancellable(root, &|| false)?
        .ok_or_else(|| "The library scan was stopped.".to_string())
}

/// `scan_and_reconcile`, but able to give up part-way. Returns `Ok(None)` when `is_cancelled` went
/// true before the scan reached its write.
///
/// A pass's first act is this scan, and on a large root it is *minutes* during which no item-level
/// cancel check is ever reached — the phase where a Stop button most visibly does nothing. Giving
/// up here is clean rather than partial: the sidecar is written in exactly one place, at the end,
/// so an abandoned scan leaves the library file byte-identical and the next run starts over.
fn scan_and_reconcile_cancellable(
    root: &Path,
    is_cancelled: &(dyn Fn() -> bool + Sync),
) -> Result<Option<LibraryView>, String> {
    // Looked through without the lock: on a cold cache this takes minutes, others wait 15 s for the lock and then
    // write without it, and saving this copy afterwards would take their edits back.
    let before = load_library_config(root);
    check_readable(root, &before)?;
    let source_folders = detect_source_folders(root, &before)?;

    let hash_index = build_hash_index(&before);
    let mut all_images: Vec<ScannedImage> = Vec::new();
    // Files there is no opening right now — still being written, say. Not shown this time, and not forgotten.
    let mut unread: HashSet<String> = HashSet::new();
    if !collect_direct_images_in_folder(root, ROOT_SOURCE_FOLDER, root, &hash_index, &mut all_images, &mut unread, is_cancelled)? {
        return Ok(None);
    }
    for (folder_name, _) in &source_folders {
        if !collect_images_in_folder(
            root,
            folder_name,
            &root.join(folder_name),
            0,
            &hash_index,
            &mut all_images,
            &mut unread,
            is_cancelled,
        )? {
            return Ok(None);
        }
    }

    let thumb_dir = root.join(THUMBNAIL_DIR_NAME);
    let _ = fs::create_dir_all(&thumb_dir);
    // The other half of a cold scan's cost. Skipping the remaining tiles the moment Stop lands is
    // safe because each thumbnail is an independent file on disk: the ones already written stay
    // written and are reused, and this map is discarded with the rest of the scan below.
    let thumbnail_paths: HashMap<String, String> = all_images
        .par_iter()
        .filter_map(|image| {
            if is_cancelled() {
                return None;
            }
            ensure_thumbnail(&thumb_dir, &image.hash, &image.absolute_path)
                .map(|path| (image.hash.clone(), path.to_string_lossy().to_string()))
        })
        .collect();
    if is_cancelled() {
        return Ok(None);
    }

    // Cross-process: image-viewer-tauri writes this same sidecar, and so does a second instance of this app.
    // From here to the save, on the library as it is by now.
    let sidecar_lock = SidecarLock::acquire(root);
    let mut config = load_library_config(root);
    // An image another program moved or added since `before`: where it is now is what that program wrote, not
    // what this scan saw or missed.
    let moved_meanwhile: HashSet<String> = config
        .images
        .iter()
        .filter(|(hash, record)| before.images.get(*hash).map(|old| &old.last_known_path) != Some(&record.last_known_path))
        .map(|(hash, _)| hash.clone())
        .collect();
    drop(before);

    let mut seen_hashes = std::collections::HashSet::new();
    for image in &all_images {
        seen_hashes.insert(image.hash.clone());
        if moved_meanwhile.contains(&image.hash) {
            continue;
        }
        let record = config.images.entry(image.hash.clone()).or_default();
        record.last_known_path = image.relative_path.clone();
        record.size = Some(image.size);
        record.modified_ms = Some(image.modified_ms);
    }
    // Only forget an image when we actually looked in the folder it lives in and it wasn't there.
    //
    // This used to be `retain(|hash, _| seen_hashes.contains(hash))`, which could not tell "the file
    // was deleted" apart from "that folder wasn't scanned this time". `detect_source_folders` only
    // walks folders matching the source pattern or listed as manual, so mistyping the pattern in
    // Settings — or dropping a manual folder, or a month folder being temporarily renamed/offline —
    // made every record in the de-matched folders vanish, taking every manual category, NSFW score
    // and OCR result with it. Restoring the pattern brought the files back as blank records; the
    // classifications were gone for good.
    //
    // The cost of this is that records for a folder you delete outright linger in the sidecar,
    // because a folder that isn't there is also a folder we didn't scan. That is the intended trade:
    // a few stale KB beats silently shredding hand-made classifications, and it means re-adding a
    // folder restores its categories.
    let scanned_folders: std::collections::HashSet<&str> = std::iter::once(ROOT_SOURCE_FOLDER)
        .chain(source_folders.iter().map(|(name, _)| name.as_str()))
        .collect();
    config.images.retain(|hash, record| {
        if seen_hashes.contains(hash) || moved_meanwhile.contains(hash) || unread.contains(&record.last_known_path) {
            return true;
        }
        if record.last_known_path.is_empty() {
            return false; // No path at all: not a real image, nothing to protect.
        }
        !scanned_folders.contains(record_source_folder(&record.last_known_path))
    });

    // Both before the reclassify they feed: descriptions written since the last scan (another
    // process's nightly Describe run included), and titles taught by frames hand-sorted into K-pop
    // somewhere this app did not see it happen — Super Image Viewer and `icat` write the same sidecar.
    refresh_desc_cues(root, &mut config, true);
    let _ = learn_kpop_titles(root, &mut config, true);

    reclassify_nsfw_categories(&mut config);
    reclassify_text_categories(&mut config);
    ensure_analysis_categories(&mut config);
    let valid_categories: std::collections::HashSet<String> = config.categories.iter().cloned().collect();
    for record in config.images.values_mut() {
        if let Some(category) = record.category.clone() {
            if !valid_categories.contains(&category) {
                record.category = None;
                record.classified_by = None;
            }
        }
    }

    save_library_config(root, &config)?;
    drop(sidecar_lock);
    // After the save: the history takes in the older copies of the library only while it is still empty.
    let pictures: Vec<blank::Picture> = all_images
        .iter()
        .filter_map(|image| {
            let thumbnail = PathBuf::from(thumbnail_paths.get(&image.hash)?);
            Some(blank::Picture { hash: image.hash.clone(), thumbnail, original: image.absolute_path.clone() })
        })
        .collect();
    if let Err(error) = blank::mark_blank(root, &pictures) {
        eprintln!("{error}");
    }

    let mut category_counts: HashMap<String, usize> = config.categories.iter().map(|name| (name.clone(), 0)).collect();
    let mut unclassified_count = 0usize;
    let mut image_views = Vec::with_capacity(all_images.len());
    let ratings = content_ratings(&config);
    let (types, labels) = labels_in_force(root);

    for image in &all_images {
        let record = config.images.get(&image.hash).cloned().unwrap_or_default();
        if let Some(category) = &record.category {
            *category_counts.entry(category.clone()).or_insert(0) += 1;
        } else {
            unclassified_count += 1;
        }
        let suggestive_score = suggestive_score(&record);
        image_views.push(ImageView {
            hash: image.hash.clone(),
            path: image.absolute_path.to_string_lossy().to_string(),
            thumbnail_path: thumbnail_paths.get(&image.hash).cloned(),
            relative_path: image.relative_path.clone(),
            name: image.name.clone(),
            source_folder: image.source_folder.clone(),
            size: image.size,
            modified_ms: image.modified_ms,
            category: record.category,
            classified_by: record.classified_by,
            classified_at: record.classified_at,
            ocr_word_count: record.ocr_word_count,
            ocr_text_area_ratio: record.ocr_text_area_ratio,
            ocr_text_chars: record.ocr_text_chars,
            nsfw_score: record.nsfw_score,
            nsfw_labels: record.nsfw_labels,
            suggestive_score,
            // Surface the title only when it's a real video (non-empty); `Some("")` just means
            // "title strip scanned, not a video" and should read as blank in the UI.
            video_title: record.video_title.filter(|title| !title.is_empty()),
            vision_desc_chars: record.vision_desc_chars,
            rating: ratings.get(&image.hash).map(|rated| rated.rating),
            kind: labels.get(&image.hash).and_then(|label| label.kind.clone()),
            level: labels.get(&image.hash).and_then(|label| label.level.clone()),
            title: labels.get(&image.hash).and_then(|label| label.title.clone()),
            mark: labels.get(&image.hash).and_then(|label| label.mark.clone()),
            private: labels.get(&image.hash).and_then(|label| label.private.clone()),
            money: labels.get(&image.hash).and_then(|label| label.money.clone()),
        });
    }

    image_views.sort_by(|a, b| b.modified_ms.cmp(&a.modified_ms).then_with(|| a.name.cmp(&b.name)));

    let mut folder_counts: HashMap<String, usize> = HashMap::new();
    for image in &all_images {
        *folder_counts.entry(image.source_folder.clone()).or_insert(0) += 1;
    }

    let mut source_folder_views: Vec<SourceFolderView> = Vec::new();
    if folder_counts.get(ROOT_SOURCE_FOLDER).copied().unwrap_or(0) > 0 {
        source_folder_views.push(SourceFolderView {
            relative_path: ".".to_string(),
            image_count: folder_counts.get(ROOT_SOURCE_FOLDER).copied().unwrap_or(0),
            included_in_analysis: !config
                .excluded_analysis_folders
                .iter()
                .any(|excluded| excluded == ROOT_SOURCE_FOLDER),
            name: ROOT_SOURCE_FOLDER.to_string(),
            is_manual: false,
        });
    }
    source_folder_views.extend(source_folders.into_iter().map(|(name, is_manual)| SourceFolderView {
            relative_path: name.clone(),
            image_count: folder_counts.get(&name).copied().unwrap_or(0),
            included_in_analysis: !config.excluded_analysis_folders.iter().any(|excluded| excluded == &name),
            name,
            is_manual,
        }));

    let mut categories: Vec<CategoryView> = config
        .categories
        .iter()
        .map(|name| CategoryView {
            name: name.clone(),
            count: category_counts.get(name).copied().unwrap_or(0),
            included_in_analysis: !config.excluded_analysis_categories.iter().any(|excluded| excluded == name),
        })
        .collect();
    categories.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));

    let (ocr_word_threshold, ocr_area_threshold) = ocr_thresholds(&config);
    let nsfw_score_threshold = nsfw_threshold(&config);

    let mut view = LibraryView {
        root: root.to_string_lossy().to_string(),
        source_pattern_preset: config.source_pattern_preset.clone(),
        source_pattern_regex: config.source_pattern_regex.clone(),
        ocr_word_threshold,
        ocr_area_threshold,
        nsfw_score_threshold,
        suggestive_score_threshold: suggestive_threshold(&config),
        ratings_in_use: config.ratings_in_use,
        types,
        source_folders: source_folder_views,
        categories,
        unclassified_count,
        images: image_views,
        pending: PendingAnalysis::default(),
    };
    // Measured off the scan that just happened rather than by a check of its own: every path that
    // refreshes the library — first load, Rescan, a threshold or exclusion change, the end of a run
    // — therefore refreshes the outstanding counts too, and they can never be from a different
    // moment than the grid beside them.
    view.pending = pending_analysis(&view, &config, load_chunk_plan(root).as_ref());
    Ok(Some(view))
}

// The Windows directory, for naming a system binary absolutely. `CreateProcess` resolves a bare
// `explorer.exe` against the current directory before `System32`, so a stray executable dropped
// beside a library folder could stand in for it; an absolute path removes that possibility.
#[cfg(target_os = "windows")]
fn windows_dir() -> PathBuf {
    std::env::var_os("SystemRoot")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from(r"C:\Windows"))
}

fn launch_path(path: &Path) -> Result<(), String> {
    // Windows: `explorer.exe <path>` reaches the same default handler `start` would — for a file
    // and for a folder alike — but explorer is not a shell, so it never re-reads the path looking
    // for operators.
    //
    // This must not go back through `cmd /C start`. Rust quotes an argument only when it holds a
    // space or a tab, so any path without one arrived at cmd bare, and cmd read `&` in it as a
    // command separator: opening an image named `cat&whoami&x.jpg` out of a space-free folder ran
    // `whoami`. Filenames carrying `&` are legal and survive any download or archive extraction,
    // which is precisely how images reach this app.
    #[cfg(target_os = "windows")]
    let mut command = {
        // Quoted by hand: `arg` leaves a path without a space bare, and Explorer splits its
        // command line on a comma and opens Documents instead.
        let mut command = Command::new(windows_dir().join("explorer.exe"));
        command.raw_arg(format!("\"{}\"", path.display()).replace('/', "\\"));
        command
    };

    #[cfg(target_os = "macos")]
    let mut command = {
        let mut command = Command::new("open");
        command.arg(path);
        command
    };

    #[cfg(all(unix, not(target_os = "macos")))]
    let mut command = {
        let mut command = Command::new("xdg-open");
        command.arg(path);
        command
    };

    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("Failed to open {}: {error}", path.display()))
}

#[tauri::command]
fn get_app_settings(app: AppHandle) -> AppSettingsView {
    app_settings_view(&app)
}

#[tauri::command]
fn set_tile_size(app: AppHandle, tile_size: u32) -> Result<AppSettingsView, String> {
    change_app_settings(&app, |settings| settings.tile_size = Some(clamp_tile_size(tile_size)))?;
    Ok(app_settings_view(&app))
}

#[tauri::command]
fn set_dark_mode(app: AppHandle, dark_mode: bool) -> Result<AppSettingsView, String> {
    change_app_settings(&app, |settings| settings.dark_mode = Some(dark_mode))?;
    Ok(app_settings_view(&app))
}

#[tauri::command]
fn set_blur_hover_reveal(app: AppHandle, reveal: bool) -> Result<AppSettingsView, String> {
    change_app_settings(&app, |settings| settings.blur_hover_reveal = reveal)?;
    Ok(app_settings_view(&app))
}

#[tauri::command]
fn set_blur_unchecked(app: AppHandle, blur: bool) -> Result<AppSettingsView, String> {
    change_app_settings(&app, |settings| settings.blur_unchecked = Some(blur))?;
    Ok(app_settings_view(&app))
}

#[tauri::command]
fn set_blur_nsfw(app: AppHandle, blur_nsfw: bool) -> Result<AppSettingsView, String> {
    change_app_settings(&app, |settings| settings.blur_nsfw = blur_nsfw)?;
    Ok(app_settings_view(&app))
}

#[tauri::command(async)]
fn choose_root_folder(app: AppHandle, folder_path: String) -> Result<LibraryView, String> {
    let root = root_path(&folder_path)?;
    open_as_last_root(&app, &root)?;
    scan_and_reconcile(&root)
}

#[tauri::command(async)]
fn select_root_folder(app: AppHandle, root: String) -> Result<LibraryView, String> {
    let root_buf = root_path(&root)?;
    open_as_last_root(&app, &root_buf)?;
    scan_and_reconcile(&root_buf)
}

#[tauri::command(async)]
fn scan_library(root: String) -> Result<LibraryView, String> {
    let root = root_path(&root)?;
    scan_and_reconcile(&root)
}

#[tauri::command(async)]
fn set_source_pattern(
    root: String,
    preset: Option<String>,
    regex: Option<String>,
) -> Result<LibraryView, String> {
    let root = root_path(&root)?;
    change_and_rescan(&root, |config| {
        config.source_pattern_preset = preset;
        config.source_pattern_regex = regex.filter(|value| !value.trim().is_empty());
        Ok(())
    })
}

// ==============================
// Analysis selection — what "new" means
// ==============================
//
// `Analyze New` counts the images it is about to work through before it starts one, so the count
// and the pass that follows it MUST select the same images: a rule tightened in one place and not
// the other turns the number on screen into a lie about a run that can take hours. Every pass and
// the pre-count go through the `pending_*` functions below, and nothing else decides eligibility.

/// The folder and category switches, which apply to every pass identically. Built once per call so
/// a pass doesn't rebuild the excluded-name sets per image.
struct AnalysisScope {
    excluded_folders: std::collections::HashSet<String>,
    excluded_categories: std::collections::HashSet<String>,
}

impl AnalysisScope {
    fn new(config: &LibraryConfig) -> Self {
        Self {
            excluded_folders: config.excluded_analysis_folders.iter().cloned().collect(),
            excluded_categories: excluded_analysis_categories(config),
        }
    }

    fn folder_included(&self, image: &ImageView) -> bool {
        !self.excluded_folders.contains(&image.source_folder)
    }

    fn category_included(&self, config: &LibraryConfig, image: &ImageView) -> bool {
        !self.mark_excluded(image) && !category_is_excluded(config, &image.hash, &self.excluded_categories)
    }

    /// A mark counts like the older category of the same name, and has the same switch.
    fn mark_excluded(&self, image: &ImageView) -> bool {
        image.mark.as_deref().is_some_and(|mark| mark_is_excluded(mark, &self.excluded_categories))
    }

    fn includes(&self, config: &LibraryConfig, image: &ImageView) -> bool {
        self.folder_included(image) && self.category_included(config, image)
    }
}

/// A part of the library a pass can be pointed at from the Analysis panel. It only ever NARROWS a
/// pass's own selection: an image the pass would skip anyway (an excluded folder, an omitted
/// category, an explicit image for Describe) stays skipped, so the count the panel shows for a
/// scope is exactly the work a scoped run does.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct RunScope {
    /// A category name; `""` means images with no category.
    #[serde(default)]
    category: Option<String>,
    #[serde(default)]
    folder: Option<String>,
}

impl RunScope {
    fn includes(&self, image: &ImageView) -> bool {
        let category_ok = match self.category.as_deref() {
            None => true,
            Some("") => image.category.is_none(),
            Some(name) => image.category.as_deref() == Some(name),
        };
        category_ok && self.folder.as_deref().map_or(true, |folder| image.source_folder == folder)
    }
}

/// False only when the library has source folders and every one of them is switched off. Worth
/// saying out loud, because otherwise a fully excluded library is indistinguishable from a fully
/// analyzed one: both report zero pending.
fn analysis_has_included_folder(view: &LibraryView, config: &LibraryConfig) -> bool {
    let excluded: std::collections::HashSet<&str> = config
        .excluded_analysis_folders
        .iter()
        .map(String::as_str)
        .collect();
    view.source_folders.is_empty()
        || view
            .source_folders
            .iter()
            .any(|folder| !excluded.contains(folder.name.as_str()))
}

/// Images the OCR word-count pass still has to read. Explicit images are left alone: their score is
/// already the classification, and running OCR over them buys nothing.
fn pending_text<'a>(view: &'a LibraryView, config: &LibraryConfig, force: bool) -> Vec<&'a ImageView> {
    let scope = AnalysisScope::new(config);
    let rule = ContentRule::of(config);
    view.images
        .iter()
        .filter(|image| scope.includes(config, image))
        .filter(|image| !config.images.get(&image.hash).is_some_and(|record| rule.outranks_text(&image.hash, record)))
        .filter(|image| {
            force
                || config
                    .images
                    .get(&image.hash)
                    .map(|record| record.ocr_word_count.is_none())
                    .unwrap_or(true)
        })
        .collect()
}

/// Images whose recognized text has not been written to the OCR text folder yet.
fn pending_text_extraction<'a>(
    view: &'a LibraryView,
    config: &LibraryConfig,
    force: bool,
) -> Vec<&'a ImageView> {
    let scope = AnalysisScope::new(config);
    view.images
        .iter()
        .filter(|image| scope.includes(config, image))
        .filter(|image| {
            force
                || config
                    .images
                    .get(&image.hash)
                    .map(|record| record.ocr_text_chars.is_none())
                    .unwrap_or(true)
        })
        .collect()
}

/// Images with no explicit-content score yet.
fn pending_nsfw<'a>(view: &'a LibraryView, config: &LibraryConfig, force: bool) -> Vec<&'a ImageView> {
    let scope = AnalysisScope::new(config);
    view.images
        .iter()
        .filter(|image| scope.includes(config, image))
        .filter(|image| {
            force
                || config
                    .images
                    .get(&image.hash)
                    .map(|record| record.nsfw_score.is_none())
                    .unwrap_or(true)
        })
        .collect()
}

/// Images whose title strip has not been OCR'd yet. A frame that was scanned and turned out not to
/// be a video carries `Some("")`, so it is not pending either — only a missing field is.
///
/// With the Korean OCR pack installed, a TITLED frame also still owes its Korean reading
/// (`video_title_ko`), so frames titled before the pack existed are backfilled by the same pass
/// rather than by a second one. Only titled frames: the site marker (" - YouTube") is Latin text
/// the default engine reads fine, so a frame where it found none has no title for the Korean
/// engine to improve — that rule cuts the backfill from ~63,000 frames to ~21,000. Without the
/// pack nothing changes.
fn pending_chunk<'a>(view: &'a LibraryView, config: &LibraryConfig, force: bool) -> Vec<&'a ImageView> {
    let scope = AnalysisScope::new(config);
    let korean = ocr::korean_ocr_available();
    view.images
        .iter()
        .filter(|image| scope.includes(config, image))
        .filter(|image| {
            force
                || config
                    .images
                    .get(&image.hash)
                    .map(|record| title_reading_pending(record, korean))
                    .unwrap_or(true)
        })
        .collect()
}

/// The video title in the picture's title bar, or "" when there is none. The band comes first: videos are grouped
/// by its exact reading, and everything read so far came from it.
fn read_title(engine: &windows::Media::Ocr::OcrEngine, path: &Path) -> Result<String, String> {
    if let Some(title) = clean_title(&ocr::extract_title_band_with(engine, path, TITLE_STRIP_TOP_FRACTION)?) {
        return Ok(title);
    }
    Ok(clean_title(&ocr::extract_title_bar_with(engine, path)?).unwrap_or_default())
}

fn title_reading_pending(record: &ImageRecord, korean: bool) -> bool {
    match record.video_title.as_deref() {
        None => true,
        Some(title) => korean && !title.is_empty() && record.video_title_ko.is_none(),
    }
}

/// Why Describe's queue is so much shorter than the others — reported rather than inferred, because
/// "3 images to describe" out of 13,000 reads as a bug until you can see where the rest went.
#[derive(Debug, Clone, Copy, Default)]
struct VisionSkips {
    category: usize,
    /// Set aside after taking the model server down at both sizes (`vision_quarantined_at`).
    quarantined: usize,
}

/// How images clump together, and which clumps have a strong rating in them.
fn rating_clumps(view: &LibraryView, config: &LibraryConfig, plan: Option<&ChunkPlan>) -> rating_queue::Clumps {
    let ratings = content_ratings(config);
    let surplus = surplus_frames(plan);
    let captures: Vec<rating_queue::Capture> = view
        .images
        .iter()
        .map(|image| {
            let rating = ratings.get(&image.hash).map(|rated| rated.rating);
            let category = image.category.as_deref();
            let by_hand = image.classified_by.as_deref() == Some("manual");
            rating_queue::Capture {
                hash: &image.hash,
                taken_ms: image.modified_ms,
                rated: rating.is_some(),
                strong: rating.is_some_and(is_strong)
                    || (by_hand && matches!(category, Some(EXPLICIT_CATEGORY | NUDITY_CATEGORY | SUGGESTIVE_CATEGORY))),
                wanted: rating.is_none() && !by_hand && matches!(category, None | Some(LOW_TEXT_CATEGORY)),
                surplus: surplus.contains(image.hash.as_str()),
            }
        })
        .collect();
    rating_queue::Clumps::of(&captures, plan.map_or(&[], |plan| &plan.groups))
}

fn is_strong(rating: Rating) -> bool {
    matches!(rating, Rating::Suggestive | Rating::Nudity | Rating::Explicit)
}

/// The frames of each video beyond the ones the chunk plan sampled.
fn surplus_frames(plan: Option<&ChunkPlan>) -> HashSet<&str> {
    let mut surplus: HashSet<&str> = HashSet::new();
    for group in plan.iter().flat_map(|plan| &plan.groups) {
        let selected: HashSet<&str> = group.selected_hashes.iter().map(String::as_str).collect();
        surplus.extend(group.member_hashes.iter().map(String::as_str).filter(|hash| !selected.contains(hash)));
    }
    surplus
}

/// Images the vision model still has to look at, most useful first, plus the tally of what was
/// skipped and why.
///
/// "Still has to" means it has no record. A description from before records existed does not count: it
/// says nothing about the content rating. A refused or unusable answer DOES count as looked at — asking
/// the same model the same question every night gets the same answer; the panel's "Ask again" clears
/// those (`records::forget_unanswered`).
///
/// Every image is eligible, explicit ones and all frames of a video included, because every image needs
/// a rating. What used to be skips became an order, so the hours go where they matter first:
/// 1. never described, and not a surplus video frame — in practice, what was captured since last time;
/// 2. NudeNet saw something, or it is a grid of small pictures;
/// 3. Low Text and unsorted images, in the order `rating_queue` works out: beside a strong rating, then two
///    per video or burst, then the untitled, then the titled;
/// 4. everything else already described;
/// 5. the frames of a video beyond the ones the chunk plan sampled.
/// Newest first within each.
fn pending_vision<'a>(
    view: &'a LibraryView,
    config: &LibraryConfig,
    plan: Option<&ChunkPlan>,
    force: bool,
) -> (Vec<&'a ImageView>, VisionSkips) {
    let scope = AnalysisScope::new(config);
    let ratings = content_ratings(config);

    let surplus_frames = surplus_frames(plan);
    let clumps = rating_clumps(view, config, plan);

    let mut skips = VisionSkips::default();
    let mut pending: Vec<(u8, &'a ImageView)> = Vec::new();
    for image in view.images.iter().filter(|image| scope.folder_included(image)) {
        if !force && ratings.contains_key(&image.hash) {
            continue;
        }
        let record = config.images.get(&image.hash);
        // The three content categories are this pass's own output. Leaving one out of analysis has
        // always meant "do not spend OCR on these", and an image filed as Explicit by NudeNet is
        // exactly the one whose rating is wanted.
        let own_output = matches!(
            record.and_then(|record| record.category.as_deref()),
            Some(EXPLICIT_CATEGORY | NUDITY_CATEGORY | SUGGESTIVE_CATEGORY)
        );
        if scope.mark_excluded(image) || (!own_output && !scope.category_included(config, image)) {
            skips.category += 1;
            continue;
        }
        // An image that took the model server down at both sizes is not offered again — least of all
        // the next night, which is exactly when it would do it again. A forced re-describe still
        // tries it: that is a person asking.
        if !force && record.is_some_and(|record| record.vision_quarantined_at.is_some()) {
            skips.quarantined += 1;
            continue;
        }
        let surplus = surplus_frames.contains(image.hash.as_str());
        let hinted = record.is_some_and(|record| {
            record.nsfw_score.is_some_and(|score| score >= RATE_FIRST_EXPLICIT_SCORE)
                || suggestive_score(record).is_some_and(|score| score >= RATE_FIRST_COVERED_SCORE)
                || matches!(record.category.as_deref(), Some(mosaic::MOSAIC_CATEGORY | EXPLICIT_CATEGORY | SUGGESTIVE_CATEGORY))
        });
        let turn = match (hinted, surplus) {
            (_, false) if record.map_or(true, |record| record.vision_desc_chars.is_none()) && !hinted => 0,
            (true, _) => 1,
            _ => match (clumps.lead(&image.hash), surplus) {
                (Some(rating_queue::Lead::Near), _) => 2,
                (_, true) => 7,
                (Some(rating_queue::Lead::Scout), _) => 3,
                (Some(rating_queue::Lead::Untitled), _) => 4,
                (Some(rating_queue::Lead::Titled), _) => 5,
                (None, _) => 6,
            },
        };
        pending.push((turn, image));
    }
    pending.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| b.1.modified_ms.cmp(&a.1.modified_ms)));
    (pending.into_iter().map(|(_, image)| image).collect(), skips)
}

/// Tallies every pass's outstanding work in one walk of the scan that just finished, through the
/// very same selectors the passes themselves use.
///
/// Each image is reduced to the bitmask of passes still waiting on it, which is what makes the
/// toolbar's readout free: the frontend re-answers "how many for THIS tick combination" by summing
/// the table, never by asking again.
fn pending_analysis(view: &LibraryView, config: &LibraryConfig, plan: Option<&ChunkPlan>) -> PendingAnalysis {
    let scope = AnalysisScope::new(config);
    let (vision, skips) = pending_vision(view, config, plan, false);

    // Keyed by relative path, which is one file: duplicates share a hash and each copy is analyzed,
    // so a hash here would quietly merge two images' worth of work into one.
    let sets: [(usize, std::collections::HashSet<&str>); 5] = [
        (PASS_BIT_NSFW, pending_nsfw(view, config, false).iter().map(|i| i.relative_path.as_str()).collect()),
        (PASS_BIT_CHUNK, pending_chunk(view, config, false).iter().map(|i| i.relative_path.as_str()).collect()),
        (PASS_BIT_TEXT, pending_text(view, config, false).iter().map(|i| i.relative_path.as_str()).collect()),
        (PASS_BIT_OCR, pending_text_extraction(view, config, false).iter().map(|i| i.relative_path.as_str()).collect()),
        (PASS_BIT_VISION, vision.iter().map(|i| i.relative_path.as_str()).collect()),
    ];

    let mut by_pass_mask = vec![0usize; PASS_MASK_COUNT];
    for image in &view.images {
        let mut mask = 0usize;
        for (bit, set) in &sets {
            if set.contains(image.relative_path.as_str()) {
                mask |= bit;
            }
        }
        by_pass_mask[mask] += 1;
    }

    PendingAnalysis {
        by_pass_mask,
        eligible_images: view.images.iter().filter(|image| scope.includes(config, image)).count(),
        any_folder_included: analysis_has_included_folder(view, config),
        vision_skipped_category: skips.category,
        vision_skipped_quarantined: skips.quarantined,
    }
}

#[tauri::command]
fn analyze_text(
    app: AppHandle,
    control: tauri::State<'_, AnalysisControl>,
    root: String,
    force: bool,
    scope: Option<RunScope>,
) -> Result<(), String> {
    if control.running.swap(true, Ordering::SeqCst) {
        return Err("Text analysis is already running.".to_string());
    }

    let root_buf = match root_path(&root) {
        Ok(path) => path,
        Err(error) => {
            control.running.store(false, Ordering::SeqCst);
            return Err(error);
        }
    };
    control.cancel.store(false, Ordering::SeqCst);

    let app_handle = main_handle(&app);
    let scope = scope.unwrap_or_default();
    std::thread::spawn(move || {
        run_text_analysis(&app_handle, &root_buf, force, &scope);
    });

    Ok(())
}

#[tauri::command]
fn cancel_text_analysis(control: tauri::State<'_, AnalysisControl>) -> Result<(), String> {
    if !control.running.load(Ordering::SeqCst) {
        return Err("No text analysis is running.".to_string());
    }
    control.cancel.store(true, Ordering::SeqCst);
    Ok(())
}

// Runs on a detached background thread so `analyze_text` returns immediately and the UI stays
// responsive. Only the images present at scan time are ever touched: anything added to the
// library mid-run is picked up by the next scan, never by this one.
/// Returns what went wrong when the pass ended with an error: the nightly run has nobody to hear its event.
fn run_text_analysis(app: &AppHandle, root_buf: &Path, force: bool, scope: &RunScope) -> Option<String> {
    let control = app.state::<AnalysisControl>();
    let is_cancelled = || control.cancel.load(Ordering::SeqCst);

    let result = (|| -> Result<(&'static str, Option<String>), String> {
        let Some(view) = scan_and_reconcile_cancellable(root_buf, &is_cancelled)? else {
            return Ok(("cancelled", Some(STOPPED_DURING_SCAN.to_string())));
        };
        let config = load_library_config(root_buf);

        if !analysis_has_included_folder(&view, &config) {
            return Ok(("completed", Some("No source folders are included in analysis.".to_string())));
        }

        let pending: Vec<(String, String, String)> = pending_text(&view, &config, force)
            .into_iter()
            .filter(|image| scope.includes(image))
            .map(|image| (image.hash.clone(), image.path.clone(), image.name.clone()))
            .collect();
        drop(config);

        let total = pending.len();
        let mut cancelled = false;
        let mut results: Vec<(String, u32, f32)> = Vec::new();
        let started = std::time::Instant::now();
        let mut done = 0usize;

        for (index, (hash, path, name)) in pending.iter().enumerate() {
            if is_cancelled() {
                cancelled = true;
                break;
            }
            done += 1;

            match analyze_image_text(Path::new(path)) {
                Ok(stats) => results.push((hash.clone(), stats.word_count, stats.text_area_ratio)),
                Err(error) => {
                    eprintln!("OCR failed for {path}: {error}");
                }
            }

            // Checkpoint periodically so a crash, a reboot or a cancel part-way through a multi-hour
            // pass keeps the work done so far instead of throwing all of it away.
            if results.len() >= ANALYSIS_CHECKPOINT_EVERY {
                commit_text_results(root_buf, &mut results)?;
            }

            let _ = app.emit(
                "text-analysis-progress",
                TextAnalysisProgress {
                    processed: index + 1,
                    total,
                    current_name: name.clone(),
                },
            );
        }

        commit_text_results(root_buf, &mut results)?;
        pass_timings::record(app, "text", done, started.elapsed());

        let message = if total == 0 { Some("No images needed analysis.".to_string()) } else { None };
        Ok((if cancelled { "cancelled" } else { "completed" }, message))
    })();

    control.running.store(false, Ordering::SeqCst);

    let (status, message) = match result {
        Ok((status, message)) => (status.to_string(), message),
        Err(error) => ("error".to_string(), Some(error)),
    };
    let trouble = (status == "error").then(|| message.clone().unwrap_or_default());
    let _ = app.emit("text-analysis-finished", TextAnalysisFinished { status, message });
    trouble
}

#[tauri::command(async)]
fn set_text_thresholds(root: String, word_threshold: u32, area_threshold: f32) -> Result<LibraryView, String> {
    let root_buf = root_path(&root)?;
    change_and_rescan(&root_buf, |config| {
        config.ocr_word_threshold = Some(word_threshold);
        config.ocr_area_threshold = Some(area_threshold.clamp(0.0, 1.0));
        reclassify_text_categories(config);
        Ok(())
    })
}

#[tauri::command]
fn extract_text(
    app: AppHandle,
    control: tauri::State<'_, OcrTextControl>,
    root: String,
    force: bool,
    indexed_only: bool,
    scope: Option<RunScope>,
) -> Result<(), String> {
    if control.running.swap(true, Ordering::SeqCst) {
        return Err("Text extraction is already running.".to_string());
    }

    let root_buf = match root_path(&root) {
        Ok(path) => path,
        Err(error) => {
            control.running.store(false, Ordering::SeqCst);
            return Err(error);
        }
    };
    control.cancel.store(false, Ordering::SeqCst);

    let app_handle = main_handle(&app);
    let scope = scope.unwrap_or_default();
    std::thread::spawn(move || {
        run_text_extraction(&app_handle, &root_buf, force, indexed_only, &scope);
    });

    Ok(())
}

#[tauri::command]
fn cancel_text_extraction(control: tauri::State<'_, OcrTextControl>) -> Result<(), String> {
    if !control.running.load(Ordering::SeqCst) {
        return Err("No text extraction is running.".to_string());
    }
    control.cancel.store(true, Ordering::SeqCst);
    Ok(())
}

// Runs on a detached background thread, mirroring `run_text_analysis`/`run_nsfw_analysis`: it only
// touches the images present at scan time, skips already-extracted images unless `force`, honours
// excluded folders, and reports progress through the `text-extraction-*` events. Each image's
// recognized text is written to `<root>/.image-categorizer-ocr-text/<hash>.txt`.
//
// `indexed_only` narrows the run to the categories the text index covers. The Analyze row passes
// false — it means "extract everything outstanding" and always has. The Extracted Text panel passes
// true, because the number it offers to act on is a High Text number: running the other 783 images
// as well would do work the panel never mentioned and finish reporting a count nobody asked about.
/// Returns what went wrong when the pass ended with an error: the nightly run has nobody to hear its event.
fn run_text_extraction(app: &AppHandle, root_buf: &Path, force: bool, indexed_only: bool, scope: &RunScope) -> Option<String> {
    let control = app.state::<OcrTextControl>();
    let is_cancelled = || control.cancel.load(Ordering::SeqCst);

    let result = (|| -> Result<(&'static str, Option<String>), String> {
        let Some(view) = scan_and_reconcile_cancellable(root_buf, &is_cancelled)? else {
            return Ok(("cancelled", Some(STOPPED_DURING_SCAN.to_string())));
        };
        let config = load_library_config(root_buf);

        let text_dir = root_buf.join(OCR_TEXT_DIR_NAME);
        fs::create_dir_all(&text_dir)
            .map_err(|error| format!("Failed to create text folder: {error}"))?;

        if !analysis_has_included_folder(&view, &config) {
            return Ok(("completed", Some("No source folders are included in extraction.".to_string())));
        }

        let categories = indexed_categories(&config);
        let pending: Vec<(String, String, String)> = pending_text_extraction(&view, &config, force)
            .into_iter()
            .filter(|image| {
                !indexed_only
                    || image
                        .category
                        .as_ref()
                        .map(|category| categories.contains(category))
                        .unwrap_or(false)
            })
            .filter(|image| scope.includes(image))
            .map(|image| (image.hash.clone(), image.path.clone(), image.name.clone()))
            .collect();
        drop(config);

        let total = pending.len();
        let mut cancelled = false;
        let mut results: Vec<(String, u32)> = Vec::new();
        let started = std::time::Instant::now();
        let mut done = 0usize;

        for (index, (hash, path, name)) in pending.iter().enumerate() {
            if is_cancelled() {
                cancelled = true;
                break;
            }
            done += 1;

            match extract_image_text(Path::new(path)) {
                Ok(text) => {
                    let text_path = text_dir.join(format!("{hash}.txt"));
                    match fs::write(&text_path, &text) {
                        Ok(()) => results.push((hash.clone(), text.chars().count() as u32)),
                        Err(error) => eprintln!("Failed to save OCR text for {path}: {error}"),
                    }
                }
                Err(error) => {
                    eprintln!("Text extraction failed for {path}: {error}");
                }
            }

            if results.len() >= ANALYSIS_CHECKPOINT_EVERY {
                commit_extraction_results(root_buf, &mut results)?;
            }

            let _ = app.emit(
                "text-extraction-progress",
                TextAnalysisProgress {
                    processed: index + 1,
                    total,
                    current_name: name.clone(),
                },
            );
        }

        commit_extraction_results(root_buf, &mut results)?;
        pass_timings::record(app, "ocr", done, started.elapsed());

        let message = if total == 0 { Some("No images needed text extraction.".to_string()) } else { None };
        Ok((if cancelled { "cancelled" } else { "completed" }, message))
    })();

    control.running.store(false, Ordering::SeqCst);

    let (status, message) = match result {
        Ok((status, message)) => (status.to_string(), message),
        Err(error) => ("error".to_string(), Some(error)),
    };
    let trouble = (status == "error").then(|| message.clone().unwrap_or_default());
    let _ = app.emit("text-extraction-finished", TextAnalysisFinished { status, message });
    trouble
}

#[tauri::command(async)]
fn add_manual_source_folder(root: String, folder_path: String) -> Result<LibraryView, String> {
    let root = root_path(&root)?;
    let folder = PathBuf::from(&folder_path);
    if !folder.is_dir() {
        return Err("Selected folder does not exist.".to_string());
    }
    let canonical_root = root.canonicalize().map_err(|error| format!("Failed to resolve root: {error}"))?;
    let canonical_folder = folder.canonicalize().map_err(|error| format!("Failed to resolve folder: {error}"))?;
    let relative = canonical_folder
        .strip_prefix(&canonical_root)
        .map_err(|_| "Folder must be a direct subfolder of the root folder.".to_string())?;
    if relative.components().count() != 1 {
        return Err("Folder must be a direct subfolder of the root folder.".to_string());
    }
    let name = relative.to_string_lossy().to_string();

    change_and_rescan(&root, |config| {
        if !config.manual_source_folders.contains(&name) {
            config.manual_source_folders.push(name);
        }
        Ok(())
    })
}

// ---------------------------------------------------------------------------------------------
// Extracted text: index scope, freshness, and the panel's commands.
//
// The scope rules live here rather than in `text_cli` so the panel and the CLI cannot drift apart
// about what "in the index" means — there is one answer to that question and both callers read it.
// ---------------------------------------------------------------------------------------------

fn text_dir_path(root: &Path) -> PathBuf {
    root.join(OCR_TEXT_DIR_NAME)
}

fn indexed_categories(config: &LibraryConfig) -> Vec<String> {
    // Mosaic rides along by default because it outranks the text rules: YouTube feeds, image
    // searches and app grids would otherwise be High Text, and filing them under Mosaic must not
    // drop them out of search (most mosaics read as High Text). The Low Text ones it brings in are a
    // few hundred captions' worth of noise.
    config
        .text_index_categories
        .clone()
        .filter(|list| !list.is_empty())
        .unwrap_or_else(|| {
            vec![text_index::DEFAULT_TEXT_CATEGORY.to_string(), mosaic::MOSAIC_CATEGORY.to_string()]
        })
}

/// The index's source list, read straight off the stored records rather than a filesystem scan. A
/// search must not pay for a rescan: the records already hold the path, category and mtime the
/// index needs, and a file that moved since the last scan still has its text under the same hash.
fn text_index_sources(config: &LibraryConfig) -> Vec<text_index::SourceDoc> {
    let excluded: Vec<&str> = config
        .text_index_excluded_folders
        .iter()
        .map(String::as_str)
        .collect();

    config
        .images
        .iter()
        .filter_map(|(hash, record)| {
            let relative = record.last_known_path.replace('\\', "/");
            let (folder, name) = match relative.rsplit_once('/') {
                Some((parent, name)) => (
                    parent.split('/').next().unwrap_or(ROOT_SOURCE_FOLDER).to_string(),
                    name.to_string(),
                ),
                None => (ROOT_SOURCE_FOLDER.to_string(), relative.clone()),
            };
            if excluded.contains(&folder.as_str()) {
                return None;
            }
            Some(text_index::SourceDoc {
                hash: hash.clone(),
                relative_path: relative,
                name,
                folder,
                category: record.category.clone().unwrap_or_default(),
                modified_ms: record.modified_ms.unwrap_or_default(),
            })
        })
        .collect()
}

fn file_modified_ms(path: &Path) -> Option<u64> {
    fs::metadata(path)
        .ok()?
        .modified()
        .ok()?
        .duration_since(UNIX_EPOCH)
        .ok()
        .map(|duration| duration.as_millis() as u64)
}

/// Why the index is out of date, or `None` when it is current. Answered from write ORDER — file
/// mtimes — rather than by re-reading the 2.2 MB records file, so it is cheap enough to run on
/// every query and on window focus. Same technique as `geo::status`, and the same trap: the
/// comparison must be strictly greater-than, because a build writes the index moments after
/// reading the sidecar and `>=` would make every build immediately accuse itself of being stale.
fn text_index_staleness(root: &Path, index: &text_index::TextIndex) -> Option<String> {
    if file_modified_ms(&root.join(SIDECAR_FILE_NAME))
        .map(|ms| ms > index.built_at_ms)
        .unwrap_or(false)
    {
        return Some("the library sidecar changed since the index was built".to_string());
    }
    if file_modified_ms(&text_dir_path(root))
        .map(|ms| ms > index.built_at_ms)
        .unwrap_or(false)
    {
        return Some("new text was extracted since the index was built".to_string());
    }
    None
}

fn build_text_index_for(root: &Path) -> Result<text_index::TextIndex, String> {
    // Before the library is loaded: what is saved after that has to leave the index out of date.
    let as_of = system_time_ms(SystemTime::now());
    let config = load_library_config(root);
    check_readable(root, &config)?;
    Ok(text_index::build(
        &text_index_sources(&config),
        &text_dir_path(root),
        &indexed_categories(&config),
        as_of,
        &now_iso(),
    ))
}

/// The parsed index, kept in memory between commands. Reparsing a multi-megabyte postings table on
/// every keystroke in the search box would make the panel feel broken; the cache is keyed by root
/// so switching libraries cannot serve the wrong one.
#[derive(Default)]
struct TextIndexCache {
    inner: std::sync::Mutex<Option<(PathBuf, text_index::TextIndex)>>,
    building: std::sync::Mutex<()>,
}

/// Loads the index, building it when missing or stale. Building is allowed unprompted — it is
/// derived wholly from files already on disk. Running OCR is NOT, and never happens here: an
/// implicit extraction is thousands of model-free but minutes-long OCR calls nobody asked for.
///
/// One at a time: the panel asks for its hits, its timeline and its topics at once, and a build takes 10 s on
/// 30,000 texts. Whoever waited finds it done.
fn text_index_for(root: &Path, cache: &TextIndexCache) -> Result<text_index::TextIndex, String> {
    let _building = cache.building.lock();
    if let Ok(guard) = cache.inner.lock() {
        if let Some((cached_root, index)) = guard.as_ref() {
            if cached_root == root && text_index_staleness(root, index).is_none() {
                return Ok(index.clone());
            }
        }
    }

    let existing = text_index::load(root);
    let fresh = match &existing {
        Some(index) if text_index_staleness(root, index).is_none() => existing.clone(),
        _ => None,
    };

    let index = match fresh {
        Some(index) => index,
        None => {
            let built = build_text_index_for(root)?;
            text_index::save(root, &built)?;
            built
        }
    };

    if let Ok(mut guard) = cache.inner.lock() {
        *guard = Some((root.to_path_buf(), index.clone()));
    }
    Ok(index)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TextStatusView {
    /// Images in an indexed category, and how many of those have had their text extracted. This is
    /// shown quietly: a fragmented screenshot corpus is *meant* to have holes, so coverage is a
    /// fact to have available, not a target to chase.
    in_scope: usize,
    extracted: usize,
    pending: usize,
    /// How many of `pending` an extraction run could actually reach. The analysis scope
    /// (`excludedAnalysisCategories` / `excludedAnalysisFolders`) is a separate axis from what the
    /// index covers, and on a real library they disagree: this one excludes **High Text** from
    /// analysis, which is precisely the category the index is built from. Counting coverage one way
    /// and acting another is how a button offers 5,265 images and then quietly does nothing — so
    /// both numbers are reported and the panel says which is which.
    reachable_pending: usize,
    /// Indexed categories switched off for analysis, and excluded folders holding pending images.
    /// Named rather than counted, because the fix is to name one and turn it back on.
    blocked_categories: Vec<String>,
    blocked_folders: Vec<String>,
    categories: Vec<String>,
    excluded_folders: Vec<String>,
    docs: usize,
    terms: usize,
    groups: usize,
    exact_dupes: usize,
    near_dupes: usize,
    total_chars: u64,
    built_at: Option<String>,
    stale_reason: Option<String>,
    span_from: Option<String>,
    span_to: Option<String>,
}

/// How much of what the text index covers has been read, and how much of the rest a run could reach.
struct TextCoverage {
    in_scope: usize,
    extracted: usize,
    /// Not read yet, and in no folder or category that is left out of analysis.
    reachable_pending: usize,
    blocked_folders: std::collections::BTreeSet<String>,
}

/// Mirrors `AnalysisScope` deliberately, off the stored records rather than a scan — neither the panel nor `icat`
/// should pay for a rescan to answer "how much of this could I actually run".
fn text_coverage(root: &Path, config: &LibraryConfig) -> TextCoverage {
    let categories = indexed_categories(config);
    let excluded_categories = excluded_analysis_categories(config);
    let excluded_folders: std::collections::HashSet<&str> = config
        .excluded_analysis_folders
        .iter()
        .map(String::as_str)
        .collect();

    let mut in_scope = 0usize;
    let mut extracted = 0usize;
    let mut reachable_pending = 0usize;
    let mut blocked_folders: std::collections::BTreeSet<String> = Default::default();

    let marked = marked_images(root);
    for (hash, record) in &config.images {
        let category = record.category.clone().unwrap_or_default();
        if !categories.contains(&category) {
            continue;
        }
        in_scope += 1;
        if record.ocr_text_chars.is_some() {
            extracted += 1;
            continue;
        }

        let relative = record.last_known_path.replace('\\', "/");
        let folder = match relative.rsplit_once('/') {
            Some((parent, _)) => parent.split('/').next().unwrap_or(ROOT_SOURCE_FOLDER).to_string(),
            None => ROOT_SOURCE_FOLDER.to_string(),
        };
        if excluded_categories.contains(category.as_str())
            || marked.get(hash).is_some_and(|mark| mark_is_excluded(mark, &excluded_categories))
        {
            continue;
        }
        if excluded_folders.contains(folder.as_str()) {
            blocked_folders.insert(folder);
            continue;
        }
        reachable_pending += 1;
    }

    TextCoverage { in_scope, extracted, reachable_pending, blocked_folders }
}

#[tauri::command(async)]
fn get_text_status(root: String, cache: tauri::State<'_, TextIndexCache>) -> Result<TextStatusView, String> {
    let root = root_path(&root)?;
    let config = load_library_config(&root);
    let categories = indexed_categories(&config);
    let TextCoverage { in_scope, extracted, reachable_pending, blocked_folders } = text_coverage(&root, &config);
    let excluded_categories = excluded_analysis_categories(&config);

    let blocked_categories: Vec<String> = categories
        .iter()
        .filter(|category| excluded_categories.contains(category.as_str()))
        .cloned()
        .collect();

    // Deliberately does NOT build: opening the panel should never kick off work. The panel shows
    // what exists and offers the button.
    let index = {
        let cached = cache
            .inner
            .lock()
            .ok()
            .and_then(|guard| guard.as_ref().filter(|(path, _)| path == &root).map(|(_, index)| index.clone()));
        cached.or_else(|| text_index::load(&root))
    };
    let stale_reason = index.as_ref().and_then(|index| text_index_staleness(&root, index));
    let span = index.as_ref().and_then(|index| index.span());

    Ok(TextStatusView {
        in_scope,
        extracted,
        pending: in_scope.saturating_sub(extracted),
        reachable_pending,
        blocked_categories,
        blocked_folders: blocked_folders.into_iter().collect(),
        categories,
        excluded_folders: config.text_index_excluded_folders.clone(),
        docs: index.as_ref().map(|index| index.report.docs).unwrap_or(0),
        terms: index.as_ref().map(|index| index.report.terms).unwrap_or(0),
        groups: index.as_ref().map(|index| index.report.groups).unwrap_or(0),
        exact_dupes: index.as_ref().map(|index| index.report.exact_dupes).unwrap_or(0),
        near_dupes: index.as_ref().map(|index| index.report.near_dupes).unwrap_or(0),
        total_chars: index.as_ref().map(|index| index.total_chars).unwrap_or(0),
        built_at: index.as_ref().map(|index| index.built_at.clone()),
        stale_reason,
        span_from: span.map(|(first, _)| text_index::format_date(first)),
        span_to: span.map(|(_, last)| text_index::format_date(last)),
    })
}

#[tauri::command(async)]
fn build_text_index(
    root: String,
    cache: tauri::State<'_, TextIndexCache>,
) -> Result<text_index::BuildReport, String> {
    let root = root_path(&root)?;
    let _building = cache.building.lock();
    let index = build_text_index_for(&root)?;
    text_index::save(&root, &index)?;
    let report = index.report.clone();
    if let Ok(mut guard) = cache.inner.lock() {
        *guard = Some((root, index));
    }
    Ok(report)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TextHitView {
    hash: String,
    path: String,
    name: String,
    at: String,
    ts: i64,
    score: f32,
    chars: u32,
    rank: u8,
    terms: Vec<String>,
    exact_dupes: usize,
    near_dupes: usize,
    snippet: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TextSearchView {
    hits: Vec<TextHitView>,
    matched: usize,
    unknown_terms: Vec<String>,
    phrase_capped: bool,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct TextQueryArgs {
    query: String,
    #[serde(default)]
    from: Option<i64>,
    #[serde(default)]
    to: Option<i64>,
    #[serde(default)]
    folders: Vec<String>,
    #[serde(default)]
    min_chars: u32,
    #[serde(default)]
    include_dupes: bool,
    #[serde(default)]
    require_all: bool,
    #[serde(default)]
    limit: usize,
}

impl TextQueryArgs {
    fn into_options(self) -> text_index::QueryOptions {
        text_index::QueryOptions {
            query: self.query,
            from: self.from,
            to: self.to,
            folders: self.folders,
            categories: Vec::new(),
            min_chars: self.min_chars,
            include_dupes: self.include_dupes,
            require_all: self.require_all,
            limit: self.limit,
        }
    }
}

#[tauri::command(async)]
fn search_text(
    root: String,
    args: TextQueryArgs,
    snippet_width: usize,
    cache: tauri::State<'_, TextIndexCache>,
) -> Result<TextSearchView, String> {
    let root = root_path(&root)?;
    let index = text_index_for(&root, &cache)?;
    let texts = text_dir_path(&root);
    let terms = text_index::split_query(&args.query).0;
    let outcome = text_index::search(&index, &args.into_options(), Some(&texts));

    let width = snippet_width.clamp(80, 4000);
    let hits = outcome
        .hits
        .iter()
        .map(|hit| {
            let text = fs::read_to_string(text_index::text_file_path(&texts, &hit.hash)).unwrap_or_default();
            TextHitView {
                hash: hit.hash.clone(),
                path: hit.path.clone(),
                name: hit.name.clone(),
                at: text_index::format_datetime(hit.ts),
                ts: hit.ts,
                score: hit.score,
                chars: hit.chars,
                rank: hit.rank,
                terms: hit.terms.clone(),
                exact_dupes: hit.exact_dupes,
                near_dupes: hit.near_dupes,
                // The panel is the user reading their own screenshots, which is not an egress
                // event — so no redaction here. Every path that leaves the machine (the CLI, and
                // anything an agent reads) goes through `redact` instead.
                snippet: text_index::snippet(&text, &terms, width),
            }
        })
        .collect();

    Ok(TextSearchView {
        hits,
        matched: outcome.matched,
        unknown_terms: outcome.unknown_terms,
        phrase_capped: outcome.phrase_capped,
    })
}

#[tauri::command(async)]
fn get_text_timeline(
    root: String,
    args: TextQueryArgs,
    bucket_hours: u32,
    cache: tauri::State<'_, TextIndexCache>,
) -> Result<Vec<text_index::Bucket>, String> {
    let root = root_path(&root)?;
    let index = text_index_for(&root, &cache)?;
    let width = bucket_hours.max(1);
    let mut buckets =
        topics::timeline_with_topics(&index, &args.into_options(), width, &topics::load(&root));
    // The hashes were only needed to compare each bucket's membership against the fingerprint its
    // topics were written under. Sending 8,000 of them to the panel afterwards is pure weight.
    for bucket in buckets.iter_mut() {
        bucket.hashes.clear();
    }
    Ok(buckets)
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct TopicRunProgress {
    processed: usize,
    total: usize,
    current_bucket: String,
    topics: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TopicStatusView {
    generated_at: Option<String>,
    model: Option<String>,
    buckets_with_topics: usize,
    buckets_total: usize,
    buckets_stale: usize,
    top_topics: Vec<(String, usize)>,
    top_notable: Vec<(String, usize)>,
}

#[tauri::command(async)]
fn get_topic_status(
    root: String,
    bucket_hours: u32,
    cache: tauri::State<'_, TextIndexCache>,
) -> Result<TopicStatusView, String> {
    let root = root_path(&root)?;
    let width = bucket_hours.max(1);
    let file = topics::load(&root);
    let (top_topics, top_notable) = topics::vocabulary(&file, width);

    // Counted against the CURRENT buckets, not against what the file happens to hold: a stored
    // bucket for a span that no longer has images is not coverage.
    let index = text_index_for(&root, &cache)?;
    let mut buckets = text_index::timeline(&index, &text_index::QueryOptions::default(), width, true);
    topics::apply(&mut buckets, &file, width);

    Ok(TopicStatusView {
        generated_at: (!file.generated_at.is_empty()).then(|| file.generated_at.clone()),
        model: (!file.model.is_empty()).then(|| file.model.clone()),
        buckets_with_topics: buckets.iter().filter(|bucket| !bucket.topics.is_empty()).count(),
        buckets_total: buckets.len(),
        buckets_stale: buckets.iter().filter(|bucket| bucket.topics_stale).count(),
        top_topics: top_topics.into_iter().take(24).collect(),
        top_notable: top_notable.into_iter().take(24).collect(),
    })
}

#[tauri::command]
fn generate_topics(
    app: AppHandle,
    root: String,
    bucket_hours: u32,
    force: bool,
    control: tauri::State<'_, TopicControl>,
) -> Result<(), String> {
    let root_buf = root_path(&root)?;
    if control.running.swap(true, Ordering::SeqCst) {
        return Err("Topics are already being generated.".to_string());
    }
    control.cancel.store(false, Ordering::SeqCst);

    let app_handle = main_handle(&app);
    std::thread::spawn(move || {
        run_topic_generation(&app_handle, &root_buf, bucket_hours.max(1), force);
    });
    Ok(())
}

#[tauri::command]
fn cancel_topics(control: tauri::State<'_, TopicControl>) -> Result<(), String> {
    if !control.running.load(Ordering::SeqCst) {
        return Err("No topic run is in progress.".to_string());
    }
    control.cancel.store(true, Ordering::SeqCst);
    Ok(())
}

/// Names what each time bucket was about, one model call per bucket. Mirrors `run_kind_classification`:
/// detached thread, progress events, cancellable, and it saves what it has on the way out so a
/// stopped run keeps every bucket it already paid for.
fn run_topic_generation(app: &AppHandle, root: &Path, width_hours: u32, force: bool) {
    let control = app.state::<TopicControl>();
    let is_cancelled = || control.cancel.load(Ordering::SeqCst);

    let result = (|| -> Result<(&'static str, Option<String>), String> {
        let settings = load_app_settings(app);
        let endpoint = vision_endpoint(&settings);
        let model = vision_model(&settings);
        let api_key = vision_api_key(&settings);

        let cache = app.state::<TextIndexCache>();
        let index = text_index_for(root, &cache)?;
        if index.docs.is_empty() {
            return Ok(("completed", Some("No extracted text is indexed yet.".to_string())));
        }

        let texts = text_dir_path(root);
        let buckets = text_index::timeline(&index, &text_index::QueryOptions::default(), width_hours, true);
        let file = topics::load(root);
        let pending: Vec<text_index::Bucket> =
            topics::pending(&buckets, &file, width_hours, force).into_iter().cloned().collect();

        if pending.is_empty() {
            return Ok((
                "completed",
                Some("Every bucket already has topics for this width.".to_string()),
            ));
        }

        if file.unreadable.is_some() {
            // Refused, and says why — before a model call is spent on an answer that could not be saved.
            topics::save(root, &file)?;
        }

        let agent = vision::build_agent();
        let total = pending.len();
        let mut processed = 0usize;
        let mut failures = 0usize;

        // One bucket per step of `processed`; an interrupted one is asked again.
        while let Some(bucket) = pending.get(processed) {
            if is_cancelled() {
                return Ok(("cancelled", Some(format!("Stopped after {processed} of {total}."))));
            }
            // One bucket is one model call, so an unheeded brake here is one aborted load per
            // remaining bucket. Same check, same reason, as Describe's loop.
            if let Some(brake) = llm_brake::held() {
                match llm_brake::wait_out(brake, &is_cancelled, &|_| {}) {
                    llm_brake::Waited::Released => {}
                    llm_brake::Waited::Cancelled => continue,
                    llm_brake::Waited::Held(brake) => {
                        return Ok(("cancelled", Some(brake.pass_message(processed, "bucket"))));
                    }
                }
            }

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
                processed += 1;
                continue;
            }

            // Claims the model only when this app is the one loading it, exactly as Describe and
            // Classify do — a run must never shorten the idle life of a load somebody else owns.
            //
            // One bucket is one model call, so this is the whole cost of a Stop unless it can be
            // abandoned. Everything the call needs is cloned into the worker; the bucket is
            // recorded only on the way out of the match below, so an abandoned one stays pending.
            let reply = {
                let (agent, endpoint, model, api_key, prompt, app) = (
                    agent.clone(),
                    endpoint.clone(),
                    model.clone(),
                    api_key.clone(),
                    prompt.clone(),
                    main_handle(&app),
                );
                cancellable::until_cancelled(&is_cancelled, move || {
                    model_lease::with_claim(&app, &model, || {
                        topics::ask(&agent, &endpoint, &model, api_key.as_deref(), &prompt)
                    })
                })
            };
            let reply = match reply {
                Interrupted::Done(reply) => reply,
                Interrupted::Cancelled => {
                    return Ok(("cancelled", Some(format!("Stopped after {processed} of {total}."))));
                }
                Interrupted::Lost => Err(format!("Topic worker for {} ended without a result.", bucket.id)),
            };

            match reply {
                Ok((topic_list, notable)) => {
                    let _ = app.emit(
                        "topics-progress",
                        TopicRunProgress {
                            processed: processed + 1,
                            total,
                            current_bucket: bucket.id.clone(),
                            topics: topic_list.clone(),
                        },
                    );
                    // Kept per bucket rather than at the end. A bucket costs a model call; losing forty of them
                    // to a crash on the forty-first is not a trade worth making for one write of a small file.
                    topics::keep(root, width_hours, bucket, topic_list, notable, sampled, &model, &now_iso())?;
                }
                Err(error) => {
                    // Uncached, for the reason Describe's failure path gives: the likeliest
                    // cause of a model call failing right now is a position taken while it was
                    // in flight, and carrying on would start the next load into the same wall.
                    // The check at the top of the loop decides whether to wait or to end.
                    if llm_brake::held_now().is_some() {
                        continue;
                    }
                    failures += 1;
                    eprintln!("Topic generation failed for {}: {error}", bucket.id);
                    let _ = app.emit(
                        "topics-progress",
                        TopicRunProgress {
                            processed: processed + 1,
                            total,
                            current_bucket: bucket.id.clone(),
                            topics: Vec::new(),
                        },
                    );
                }
            }

            processed += 1;
        }

        let message = if failures > 0 {
            Some(format!("Named {} of {total} buckets; {failures} failed.", total - failures))
        } else {
            Some(format!("Named {total} buckets."))
        };
        Ok(("completed", message))
    })();

    control.running.store(false, Ordering::SeqCst);

    let (status, message) = match result {
        Ok((status, message)) => (status.to_string(), message),
        Err(error) => ("error".to_string(), Some(error)),
    };
    let _ = app.emit("topics-finished", TextAnalysisFinished { status, message });
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TextGroupMemberView {
    hash: String,
    path: String,
    at: String,
    rank: u8,
    novel_lines: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct TextDocumentView {
    hash: String,
    path: String,
    name: String,
    at: String,
    category: String,
    folder: String,
    chars: u32,
    rank: u8,
    terms: Vec<String>,
    text: String,
    members: Vec<TextGroupMemberView>,
}

#[tauri::command(async)]
fn get_image_text(
    root: String,
    hash: String,
    cache: tauri::State<'_, TextIndexCache>,
) -> Result<TextDocumentView, String> {
    let root = root_path(&root)?;
    let index = text_index_for(&root, &cache)?;
    let texts = text_dir_path(&root);
    let (doc_index, doc) = index
        .doc_by_hash(&hash)
        .ok_or_else(|| "That image is not in the text index.".to_string())?;

    let text = fs::read_to_string(text_index::text_file_path(&texts, &doc.hash))
        .map_err(|error| format!("No extracted text for this image: {error}"))?;

    let member_indexes = index.group_members(doc_index);
    let representative = fs::read_to_string(text_index::text_file_path(
        &texts,
        &index.docs[member_indexes[0]].hash,
    ))
    .unwrap_or_default();

    // Only the differences are carried back. A near-duplicate is usually the same screen scrolled
    // a little, and those added lines are the entire reason it was kept — showing the whole thing
    // again would bury them.
    let members = member_indexes
        .iter()
        .skip(1)
        .map(|member| {
            let member_doc = &index.docs[*member];
            let member_text =
                fs::read_to_string(text_index::text_file_path(&texts, &member_doc.hash)).unwrap_or_default();
            TextGroupMemberView {
                hash: member_doc.hash.clone(),
                path: member_doc.path.clone(),
                at: text_index::format_datetime(member_doc.ts),
                rank: member_doc.rank,
                novel_lines: text_index::novel_lines(&representative, &member_text),
            }
        })
        .collect();

    Ok(TextDocumentView {
        hash: doc.hash.clone(),
        path: doc.path.clone(),
        name: doc.name.clone(),
        at: text_index::format_datetime(doc.ts),
        category: doc.category.clone(),
        folder: doc.folder.clone(),
        chars: doc.chars,
        rank: doc.rank,
        terms: doc.terms.clone(),
        text,
        members,
    })
}

/// Assigns a category to every hash given. Separate from `assign_category` because the panel acts
/// on a whole result set, and doing that one IPC call at a time would rewrite the sidecar per image.
#[tauri::command(async)]
fn categorize_images(root: String, hashes: Vec<String>, category: String) -> Result<usize, String> {
    let root = root_path(&root)?;
    // Cross-process: image-viewer-tauri writes this same sidecar, and so does a second instance of
    // this app. Held for the whole read-modify-write.
    let _sidecar_lock = SidecarLock::acquire(&root);
    let mut config = load_library_config(&root);
    if !config.categories.iter().any(|item| item == &category) {
        return Err("Category does not exist.".to_string());
    }

    let stamp = now_iso();
    let mut changed = 0usize;
    for hash in &hashes {
        if let Some(record) = config.images.get_mut(hash) {
            if record.category.as_deref() == Some(category.as_str()) {
                continue;
            }
            record.category = Some(category.clone());
            record.classified_by = Some("manual".to_string());
            record.classified_at = Some(stamp.clone());
            changed += 1;
        }
    }
    if category == kpop::KPOP_CATEGORY {
        learn_from_hand_sorting(&root, &mut config)?;
    }
    save_library_config(&root, &config)?;
    Ok(changed)
}

#[tauri::command(async)]
fn set_text_index_folder_included(root: String, folder_name: String, included: bool) -> Result<(), String> {
    let root = root_path(&root)?;
    let _sidecar_lock = SidecarLock::acquire(&root);
    let mut config = load_library_config(&root);
    if included {
        config.text_index_excluded_folders.retain(|item| item != &folder_name);
    } else if !config.text_index_excluded_folders.iter().any(|item| item == &folder_name) {
        config.text_index_excluded_folders.push(folder_name);
    }
    save_library_config(&root, &config)
}

#[tauri::command(async)]
fn remove_manual_source_folder(root: String, folder_name: String) -> Result<LibraryView, String> {
    let root = root_path(&root)?;
    change_and_rescan(&root, |config| {
        config.manual_source_folders.retain(|item| item != &folder_name);
        Ok(())
    })
}

#[tauri::command(async)]
fn set_folder_analysis_included(root: String, folder_name: String, included: bool) -> Result<LibraryView, String> {
    let root = root_path(&root)?;
    change_and_rescan(&root, |config| {
        config.excluded_analysis_folders.retain(|item| item != &folder_name);
        if !included {
            config.excluded_analysis_folders.push(folder_name);
        }
        Ok(())
    })
}

#[tauri::command(async)]
fn set_category_analysis_included(root: String, category_name: String, included: bool) -> Result<LibraryView, String> {
    let root = root_path(&root)?;
    change_and_rescan(&root, |config| {
        config.excluded_analysis_categories.retain(|item| item != &category_name);
        if !included {
            config.excluded_analysis_categories.push(category_name);
        }
        Ok(())
    })
}

/// The set of categories switched OFF for analysis. Images whose current category is in this set are
/// skipped by every analysis pass — the category analog of `excluded_analysis_folders`. Lets the
/// user stop spending analysis (chiefly vision tokens) on images already well-handled, e.g. "High
/// Text", which OCR already captured, so Describe can focus on low-text images and deduped frames.
fn excluded_analysis_categories(config: &LibraryConfig) -> std::collections::HashSet<String> {
    config.excluded_analysis_categories.iter().cloned().collect()
}

/// A blank image has nothing to analyze, so it has no switch.
fn mark_is_excluded(mark: &str, excluded: &std::collections::HashSet<String>) -> bool {
    mark == blank::MARK || excluded.iter().any(|name| name.eq_ignore_ascii_case(mark))
}

/// The marks by image. Without them nothing is left out, which costs time and loses nothing.
fn marked_images(root: &Path) -> HashMap<String, String> {
    history::marked(root).unwrap_or_else(|error| {
        eprintln!("{error}");
        HashMap::new()
    })
}

/// True when `hash`'s current category is one the user excluded from analysis.
fn category_is_excluded(
    config: &LibraryConfig,
    hash: &str,
    excluded: &std::collections::HashSet<String>,
) -> bool {
    !excluded.is_empty()
        && config
            .images
            .get(hash)
            .and_then(|record| record.category.as_deref())
            .map(|category| excluded.contains(category))
            .unwrap_or(false)
}

#[tauri::command(async)]
fn create_category(root: String, name: String) -> Result<LibraryView, String> {
    let root = root_path(&root)?;
    let name = validate_child_name(&name, "Category")?;
    change_and_rescan(&root, |config| {
        if config.categories.iter().any(|item| item.eq_ignore_ascii_case(&name)) {
            return Err("A category with that name already exists.".to_string());
        }
        config.categories.push(name);
        Ok(())
    })
}

#[tauri::command(async)]
fn rename_category(root: String, old_name: String, new_name: String) -> Result<LibraryView, String> {
    let root = root_path(&root)?;
    let new_name = validate_child_name(&new_name, "Category")?;
    change_and_rescan(&root, |config| rename_category_in(config, &old_name, &new_name))
}

fn rename_category_in(config: &mut LibraryConfig, old_name: &str, new_name: &str) -> Result<(), String> {
    if !config.categories.iter().any(|item| item == old_name) {
        return Err("Category does not exist.".to_string());
    }
    let taken = |item: &String| item != old_name && item.eq_ignore_ascii_case(new_name);
    if config.categories.iter().any(taken) {
        return Err("A category with that name already exists.".to_string());
    }
    // The switches go by name too: a category left out of analysis stays left out under its new name.
    let lists = [&mut config.categories, &mut config.excluded_analysis_categories];
    for item in lists.into_iter().chain(config.text_index_categories.as_mut()).flatten() {
        if item == old_name {
            *item = new_name.to_string();
        }
    }
    for record in config.images.values_mut() {
        if record.category.as_deref() == Some(old_name) {
            record.category = Some(new_name.to_string());
        }
    }
    Ok(())
}

#[tauri::command(async)]
fn delete_category(root: String, name: String) -> Result<LibraryView, String> {
    let root = root_path(&root)?;
    change_and_rescan(&root, |config| {
        config.categories.retain(|item| item != &name);
        for record in config.images.values_mut() {
            if record.category.as_deref() == Some(name.as_str()) {
                record.category = None;
                record.classified_by = None;
            }
        }
        Ok(())
    })
}

/// Records one manual classification and nothing else. Deliberately does NOT return a `LibraryView`:
/// re-scanning to answer a single click meant re-reading every image in the library and shipping the
/// whole thing back over IPC. The caller already knows which image changed and patches its own copy,
/// so this only persists the edit and reports the timestamp it stamped.
#[tauri::command(async)]
fn assign_category(root: String, hash: String, category: Option<String>) -> Result<AssignResult, String> {
    let root = root_path(&root)?;
    // Cross-process: image-viewer-tauri writes this same sidecar, and so does
    // a second instance of this app. Held for the whole read-modify-write.
    let _sidecar_lock = SidecarLock::acquire(&root);
    let mut config = load_library_config(&root);

    if let Some(category) = &category {
        if !config.categories.iter().any(|item| item == category) {
            return Err("Category does not exist.".to_string());
        }
    }

    let assigned = category.is_some();
    let to_kpop = category.as_deref() == Some(kpop::KPOP_CATEGORY);
    let classified_at = assigned.then(now_iso);
    let record = config.images.entry(hash).or_default();
    if assigned {
        record.category = category;
        record.classified_by = Some("manual".to_string());
        record.classified_at = classified_at.clone();
    } else {
        record.category = None;
        record.classified_by = None;
        record.classified_at = None;
    }

    // Sorting a frame into K-pop by hand says the rules missed its title — teach it, so the rest of
    // that video follows without being sorted one by one.
    let (learned_titles, joined_kpop) = if to_kpop {
        learn_from_hand_sorting(&root, &mut config)?
    } else {
        (Vec::new(), Vec::new())
    };

    save_library_config(&root, &config)?;
    Ok(AssignResult {
        classified_by: assigned.then(|| "manual".to_string()),
        classified_at,
        learned_titles,
        joined_kpop,
    })
}

// =================================================================================================
// Analysis panel
//
// What the passes are, which of them are rules and which are models, how much each still has to do
// and how long that would take — for the whole library or a part of it. Counted off the sidecar
// (`library_view_from_records`), not the disk: a scan of 63,000 files takes long enough that a
// screen which waits on one is a screen nobody opens.
// =================================================================================================

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct CategoryMove {
    from: Option<String>,
    to: Option<String>,
    count: usize,
}

/// What re-applying every classification rule would change (or did change), and how long that took.
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct RulesDiff {
    moves: Vec<CategoryMove>,
    changed: usize,
    records: usize,
    millis: u64,
}

/// Re-applies the Explicit, Mosaic, Suggestive, K-pop and Low/High Text rules to `config` in place,
/// and says what moved.
fn apply_rules(config: &mut LibraryConfig) -> (RulesDiff, HashMap<String, KpopReason>) {
    let started = std::time::Instant::now();
    let before: HashMap<String, Option<String>> =
        config.images.iter().map(|(hash, record)| (hash.clone(), record.category.clone())).collect();
    reclassify_nsfw_categories(config);
    let reasons = reclassify_text_categories(config);
    let millis = started.elapsed().as_millis() as u64;

    let mut moves: BTreeMap<(Option<String>, Option<String>), usize> = BTreeMap::new();
    for (hash, record) in &config.images {
        let old = before.get(hash).cloned().flatten();
        if old != record.category {
            *moves.entry((old, record.category.clone())).or_insert(0) += 1;
        }
    }
    let mut moves: Vec<CategoryMove> =
        moves.into_iter().map(|((from, to), count)| CategoryMove { from, to, count }).collect();
    moves.sort_by(|a, b| b.count.cmp(&a.count));
    let diff = RulesDiff {
        changed: moves.iter().map(|change| change.count).sum(),
        moves,
        records: config.images.len(),
        millis,
    };
    (diff, reasons)
}

/// What re-applying the rules right now would change, without saving anything — the answer to
/// "what will the next scan move" after the rules themselves changed (a new build, an edited terms
/// file, a learned title).
// `async` on every heavy command here: a sync command runs on the main thread and holds up every
// other invoke behind it — a Stop pressed while the panel counts would wait for the count.
#[tauri::command(async)]
fn preview_rules(root: String) -> Result<RulesDiff, String> {
    let root = root_path(&root)?;
    let mut config = load_library_config(&root);
    refresh_desc_cues(&root, &mut config, false);
    learn_kpop_titles(&root, &mut config, false)?;
    Ok(apply_rules(&mut config).0)
}

// =================================================================================================
// Versions: the labels as they were (`history`)
// =================================================================================================

/// What going back to an earlier version changes, and what it leaves alone.
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct VersionPlan {
    at: String,
    moves: Vec<CategoryMove>,
    changed: usize,
    /// Set by hand since: stays.
    kept_by_hand: usize,
    /// Would be filed under a milder NSFW category than now: stays, unless that is asked for.
    kept_level: usize,
    /// Not in the library at that time: stays.
    newer: usize,
    applied: bool,
}

/// Works out the categories as they were at `at`, and puts them into `config`. What the plan says it leaves
/// alone is left alone whichever version is asked for.
fn restore_labels(root: &Path, config: &mut LibraryConfig, at: &str, allow_milder: bool) -> Result<VersionPlan, String> {
    let then = history::as_of(root, history::CATEGORY, at)?;
    let mut plan = VersionPlan { at: at.to_string(), ..VersionPlan::default() };
    let mut moves: BTreeMap<(Option<String>, Option<String>), usize> = BTreeMap::new();
    let stamp = now_iso();
    for (hash, label) in then {
        let Some(record) = config.images.get_mut(&hash) else { continue };
        let Some((category, by)) = label else {
            plan.newer += 1;
            continue;
        };
        if record.category == category {
            continue;
        }
        if record.classified_by.as_deref() == Some(history::BY_HAND) {
            plan.kept_by_hand += 1;
            continue;
        }
        if !allow_milder && history::strength(category.as_deref()) < history::strength(record.category.as_deref()) {
            plan.kept_level += 1;
            continue;
        }
        *moves.entry((record.category.clone(), category.clone())).or_insert(0) += 1;
        record.category = category;
        let by_hand = by.as_deref() == Some(history::BY_HAND);
        record.classified_by = Some(if by_hand { history::BY_HAND } else { history::BY_RESTORED }.to_string());
        record.classified_at = Some(stamp.clone());
    }
    for name in moves.keys().filter_map(|(_, to)| to.clone()) {
        ensure_category(config, &name);
    }
    plan.changed = moves.values().sum();
    plan.moves = moves.into_iter().map(|((from, to), count)| CategoryMove { from, to, count }).collect();
    plan.moves.sort_by(|a, b| b.count.cmp(&a.count));
    Ok(plan)
}

/// Goes back to the labels as they were at `at`, or only says what that would change. A packed copy of the
/// library as it is now is written first.
fn go_back_to(root: &Path, at: &str, allow_milder: bool, apply: bool) -> Result<VersionPlan, String> {
    let _sidecar_lock = SidecarLock::acquire(root);
    let mut config = load_library_config(root);
    // An edit another app made since the last save belongs in the history before anything is undone.
    note_history(root, &config)?;
    let mut plan = restore_labels(root, &mut config, at, allow_milder)?;
    if apply && plan.changed > 0 {
        history::back_up_labels(root, second_backup_folder(root).as_deref(), "-before-going-back")?;
        save_library_config(root, &config)?;
        plan.applied = true;
    }
    Ok(plan)
}

/// Ends going back: every label that was put back is decided by the rules again.
fn return_to_newest(root: &Path) -> Result<usize, String> {
    let _sidecar_lock = SidecarLock::acquire(root);
    let mut config = load_library_config(root);
    let mut released = 0;
    for record in config.images.values_mut() {
        if record.classified_by.as_deref() == Some(history::BY_RESTORED) {
            // The category stays until the rules have looked: an image none of them claims keeps it.
            record.classified_by = Some("auto".to_string());
            released += 1;
        }
    }
    if released > 0 {
        refresh_desc_cues(root, &mut config, false);
        apply_rules(&mut config);
        save_library_config(root, &config)?;
    }
    Ok(released)
}

#[tauri::command(async)]
fn get_history_overview(root: String) -> Result<history::Overview, String> {
    history::overview(&root_path(&root)?)
}

/// Everything the analyses wrote about one image, whole. The library view carries only how long the
/// description and the extracted text are: 70,000 of each would not fit in it.
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct ImageDetails {
    description: String,
    window_title: String,
    app_or_site: String,
    location: String,
    tags: Vec<String>,
    /// What the content rating is worked out from. `None` when there is no record.
    facts: Option<records::Facts>,
    /// The text read off the image.
    text: String,
    /// Type, topic, place, people and the rest, by field.
    labels: HashMap<String, String>,
}

#[tauri::command(async)]
fn get_image_details(root: String, hash: String) -> Result<ImageDetails, String> {
    image_details(&root_path(&root)?, &hash)
}

fn image_details(root: &Path, hash: &str) -> Result<ImageDetails, String> {
    let mut details = ImageDetails {
        text: fs::read_to_string(text_index::text_file_path(&text_dir_path(root), hash)).unwrap_or_default(),
        labels: history::labels_of(root, hash)?,
        ..Default::default()
    };
    if let Some(record) = records::by_hash(root, [hash]).remove(hash) {
        details.description = record.description;
        details.window_title = record.title;
        details.app_or_site = record.app_or_site;
        details.location = record.location;
        details.tags = record.tags;
        details.facts = Some(record.facts);
    } else {
        details.description = older_description(root, hash);
    }
    Ok(details)
}

/// Described before there were records: one text file, with the title and place in it.
fn older_description(root: &Path, hash: &str) -> String {
    fs::read_to_string(root.join(VISION_DESC_DIR_NAME).join(format!("{hash}.txt"))).unwrap_or_default()
}

/// What a card in the grid shows in words, and its tooltip whole.
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct CardText {
    description: String,
    app_or_site: String,
    location: String,
    tags: Vec<String>,
}

/// The words for the cards on screen: a few dozen at a time, for the reason `ImageDetails` gives.
#[tauri::command(async)]
fn get_card_texts(root: String, hashes: Vec<String>) -> Result<HashMap<String, CardText>, String> {
    Ok(card_texts(&root_path(&root)?, hashes))
}

fn card_texts(root: &Path, hashes: Vec<String>) -> HashMap<String, CardText> {
    let mut records = records::by_hash(root, hashes.iter().map(String::as_str));
    hashes
        .into_iter()
        .map(|hash| {
            let text = match records.remove(&hash) {
                Some(record) => CardText {
                    description: record.description,
                    app_or_site: record.app_or_site,
                    location: record.location,
                    tags: record.tags,
                },
                None => CardText { description: older_description(root, &hash), ..Default::default() },
            };
            (hash, text)
        })
        .collect()
}

#[tauri::command(async)]
fn get_image_history(root: String, hash: String) -> Result<Vec<history::Change>, String> {
    history::of_image(&root_path(&root)?, &hash)
}

#[tauri::command(async)]
fn go_back(root: String, at: String, allow_milder: bool, apply: bool) -> Result<VersionPlan, String> {
    go_back_to(&root_path(&root)?, &at, allow_milder, apply)
}

#[tauri::command(async)]
fn accept_lower_levels(root: String) -> Result<usize, String> {
    history::accept_held(&root_path(&root)?, None)
}

#[tauri::command(async)]
fn return_to_newest_labels(root: String) -> Result<usize, String> {
    return_to_newest(&root_path(&root)?)
}

#[tauri::command(async)]
fn get_sorting_overview(root: String) -> Result<sorting::Overview, String> {
    let root = root_path(&root)?;
    sorting::overview(&root, &images_by_age(&load_library_config(&root)))
}

/// Puts what sorting came to in force as labels. The old categories are not touched by it.
#[tauri::command(async)]
fn use_sorting(root: String) -> Result<usize, String> {
    let root = root_path(&root)?;
    let _sidecar_lock = SidecarLock::acquire(&root);
    sorting::use_answers(&root)
}

#[derive(Debug, Serialize)]
struct LabelsView {
    types: Vec<sorting::Type>,
    /// Image → type, level, title, mark, private, money.
    labels: HashMap<String, [Option<String>; 6]>,
}

/// The labels in force, for bringing the grid up to date without looking through the folders again.
#[tauri::command(async)]
fn get_labels(root: String) -> Result<LabelsView, String> {
    let (types, labels) = labels_in_force(&root_path(&root)?);
    Ok(LabelsView { types, labels: labels.into_iter().map(|(hash, label)| (hash, [label.kind, label.level, label.title, label.mark, label.private, label.money])).collect() })
}

/// Sets one label of images by hand.
#[tauri::command(async)]
fn set_label(root: String, hashes: Vec<String>, field: String, value: String) -> Result<usize, String> {
    let root = root_path(&root)?;
    let mut db = sorting::open(&root)?;
    let known = match field.as_str() {
        "type" => sorting::types(&db)?.iter().any(|kind| kind.name == value),
        "level" => ["guest safe", "safe", "suggestive", "nudity", "explicit"].contains(&value.as_str()),
        "mark" => ["low quality", blank::MARK, "previously pinned"].contains(&value.as_str()),
        private_info::FIELD => private_info::VALUES.contains(&value.as_str()),
        private_info::MONEY => value == private_info::NOTHING || private_info::PAGES.contains(&value.as_str()),
        _ => false,
    };
    if !known {
        return Err(format!("There is no {field} \"{value}\"."));
    }
    history::set_by_person(&mut db, &field, &value, &hashes)
}

/// Sorting goes by the list of types it started with, so the list stays put while it runs.
fn nothing_is_sorting(app: &AppHandle) -> Result<(), String> {
    if app.state::<VisionControl>().running.load(Ordering::SeqCst) || auto_run::read_live(app).is_some() {
        return Err("Images are being described or sorted right now. Wait until that is done, or stop it.".to_string());
    }
    Ok(())
}

#[tauri::command(async)]
fn edit_types(app: AppHandle, root: String, edit: type_edits::Edit) -> Result<String, String> {
    nothing_is_sorting(&app)?;
    let root = root_path(&root)?;
    let _sidecar_lock = SidecarLock::acquire(&root);
    type_edits::apply(&root, &edit)
}

#[tauri::command(async)]
fn undo_type_edit(app: AppHandle, root: String) -> Result<String, String> {
    nothing_is_sorting(&app)?;
    let root = root_path(&root)?;
    let _sidecar_lock = SidecarLock::acquire(&root);
    type_edits::undo(&root)
}

/// What a new type would take, judged on a sample. Changes nothing.
#[tauri::command(async)]
fn try_type(app: AppHandle, root: String, name: String, covers: String, topic: String, from: Vec<String>) -> Result<type_edits::Tried, String> {
    let root = root_path(&root)?;
    let settings = load_app_settings(&app);
    apply_idle_ttl(&settings);
    let server = sorting::Server { endpoint: vision_endpoint(&settings), model: vision_model(&settings), api_key: vision_api_key(&settings) };
    model_lease::with_claim(&app, &server.model, || type_edits::try_type(&root, &server, &name, &covers, &topic, &from))
}

/// Sorts what is waiting now, without describing anything. Shown and stopped like Describe.
#[tauri::command]
fn sort_waiting(app: AppHandle, control: tauri::State<'_, VisionControl>, root: String) -> Result<(), String> {
    let root = root_path(&root)?;
    nothing_is_sorting(&app)?;
    if control.running.swap(true, Ordering::SeqCst) {
        return Err("Describe is already running.".to_string());
    }
    control.cancel.store(false, Ordering::SeqCst);
    let app = main_handle(&app);
    std::thread::spawn(move || {
        let stopped = || app.state::<VisionControl>().cancel.load(Ordering::SeqCst);
        let (sorted, trouble) = catch_up_sorting(&app, &root, &stopped);
        let message = format!("Went through {}.", plural(sorted, "image", "images"));
        let (status, message) = match trouble {
            Some(trouble) => ("error", format!("{message} {trouble}")),
            None => (if stopped() { "cancelled" } else { "completed" }, message),
        };
        app.state::<VisionControl>().running.store(false, Ordering::SeqCst);
        let _ = app.emit("vision-analysis-finished", TextAnalysisFinished { status: status.to_string(), message: Some(message) });
    });
    Ok(())
}

/// The titles sorting gave these images, for showing under them.
#[tauri::command(async)]
fn get_sorted_titles(root: String, hashes: Vec<String>) -> Result<HashMap<String, sorting::Sorted>, String> {
    sorting::of(&root_path(&root)?, &hashes)
}

/// Every image of the library and when its file was last changed, for the passes that work through `sorting`.
fn images_by_age(config: &LibraryConfig) -> HashMap<String, u64> {
    config.images.iter().map(|(hash, record)| (hash.clone(), record.modified_ms.unwrap_or(0))).collect()
}

/// One image the content ratings would move.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RatedMove {
    hash: String,
    from: Option<String>,
    to: Option<String>,
}

/// The Analysis panel's Content rating card.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RatingOverview {
    in_use: bool,
    images: usize,
    /// Images per rating key, over the images still in the library.
    counts: BTreeMap<&'static str, usize>,
    refused: Vec<records::Unanswered>,
    blank: Vec<records::Unanswered>,
    /// What switching the ratings on would move — or, once they are on, nothing.
    preview: Vec<RatedMove>,
}

#[tauri::command(async)]
fn get_rating_overview(root: String) -> Result<RatingOverview, String> {
    let root = root_path(&root)?;
    let mut config = load_library_config(&root);
    refresh_desc_cues(&root, &mut config, false);
    learn_kpop_titles(&root, &mut config, false)?;
    let ratings = content_ratings(&config);
    let mut counts: BTreeMap<&'static str, usize> = BTreeMap::new();
    for hash in config.images.keys() {
        if let Some(rated) = ratings.get(hash) {
            *counts.entry(rated.rating.key()).or_insert(0) += 1;
        }
    }
    let in_use = config.ratings_in_use;
    let mut preview = Vec::new();
    if !in_use && !ratings.is_empty() {
        // Against today's rules re-applied, not against what is on disk: a move some other rule is
        // about to make anyway is not the ratings' doing.
        apply_rules(&mut config);
        let before: HashMap<String, Option<String>> =
            config.images.iter().map(|(hash, record)| (hash.clone(), record.category.clone())).collect();
        config.ratings_in_use = true;
        apply_rules(&mut config);
        for (hash, record) in &config.images {
            let from = before.get(hash).cloned().flatten();
            if from != record.category {
                preview.push(RatedMove { hash: hash.clone(), from, to: record.category.clone() });
            }
        }
    }
    Ok(RatingOverview {
        in_use,
        images: config.images.len(),
        counts,
        refused: records::unanswered(&root, "refused"),
        blank: records::unanswered(&root, "blank"),
        preview,
    })
}

/// Switches the content ratings on or off as what decides Explicit, Nudity and Suggestive, and
/// re-applies the rules. Reversible either way: neither the ratings nor NudeNet's scores are touched,
/// and images sorted by hand never move.
#[tauri::command(async)]
fn set_ratings_in_use(root: String, in_use: bool) -> Result<RulesDiff, String> {
    let root = root_path(&root)?;
    let _sidecar_lock = SidecarLock::acquire(&root);
    let mut config = load_library_config(&root);
    refresh_desc_cues(&root, &mut config, true);
    learn_kpop_titles(&root, &mut config, true)?;
    config.ratings_in_use = in_use;
    let (diff, _) = apply_rules(&mut config);
    ensure_analysis_categories(&mut config);
    save_library_config(&root, &config)?;
    Ok(diff)
}

/// What the search index covers: every image except those in folders kept out of the text index, a
/// switch that has always meant "do not make this folder searchable".
fn search_sources(config: &LibraryConfig) -> Vec<search::Source> {
    let excluded: HashSet<&str> = config.text_index_excluded_folders.iter().map(String::as_str).collect();
    config
        .images
        .iter()
        .filter(|(_, record)| !record.last_known_path.is_empty())
        .filter(|(_, record)| excluded.is_empty() || !excluded.contains(record_source_folder(&record.last_known_path)))
        .map(|(hash, record)| search::Source {
            hash: hash.clone(),
            path: record.last_known_path.clone(),
            video_title: record.video_title.clone().unwrap_or_default(),
            desc_chars: record.vision_desc_chars,
            ocr_chars: record.ocr_text_chars,
        })
        .collect()
}

#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct SearchIndexProgress {
    done: usize,
    total: usize,
    finished: bool,
    error: Option<String>,
}

/// Brings the search index up to date in the background, unless it is, or somebody already is. Returns
/// whether a build is running. A running Describe pass saves every 20 seconds, so this is asked for on
/// a search rather than on every change.
#[tauri::command(async)]
fn refresh_search_index(app: AppHandle, root: String) -> Result<bool, String> {
    let root = root_path(&root)?;
    if search::BUILDING.try_lock().is_err() {
        return Ok(true);
    }
    if search::is_current(&root) {
        return Ok(false);
    }
    std::thread::spawn(move || {
        let Ok(_building) = search::BUILDING.try_lock() else { return };
        let say = |progress: SearchIndexProgress| {
            let _ = app.emit("search-index-progress", progress);
        };
        let as_of = search::stamp(&root);
        let config = load_library_config(&root);
        // An empty stand-in would empty the index too.
        if let Some(error) = config.unreadable {
            say(SearchIndexProgress { done: 0, total: 0, finished: true, error: Some(error) });
            return;
        }
        let sources = search_sources(&config);
        let result = search::sync(&root, &as_of, &sources, |done, total| {
            say(SearchIndexProgress { done, total, finished: false, error: None });
        });
        say(match result {
            Ok(report) => SearchIndexProgress { done: report.updated, total: report.updated, finished: true, error: None },
            Err(error) => SearchIndexProgress { done: 0, total: 0, finished: true, error: Some(error) },
        });
    });
    Ok(true)
}

/// How many hits carry the text that matched. The grid shows a few dozen cards; the rest are ranked
/// only.
const SEARCH_SNIPPETS: usize = 300;

/// Everything matching `query`, best first. The frontend narrows it to the view on screen.
#[tauri::command(async)]
fn search_images(root: String, query: String) -> Result<search::Found, String> {
    let root = root_path(&root)?;
    find_images(&root, &query, SEARCH_SNIPPETS)
}

fn find_images(root: &Path, query: &str, snippets: usize) -> Result<search::Found, String> {
    let query = search::Query::parse(query);
    if query.is_empty() {
        return Ok(search::Found::default());
    }
    let found = search::find(root, &query, snippets)?;
    if query.ratings.is_empty() && query.unwanted_ratings.is_empty() {
        return Ok(found.unwrap_or_default());
    }
    let ratings = records::shared(root);
    // An image nobody has rated yet has none of the ratings: not found by `rating:`, not left out by `-rating:`.
    let is_one_of = |hash: &str, names: &[String]| {
        ratings.get(hash).is_some_and(|rated| names.iter().any(|name| rated.rating.key().starts_with(name.as_str())))
    };
    let wanted = |hash: &str| {
        (query.ratings.is_empty() || is_one_of(hash, &query.ratings)) && !is_one_of(hash, &query.unwanted_ratings)
    };
    if let Some(mut found) = found {
        found.hits.retain(|hit| wanted(&hit.hash));
        return Ok(found);
    }
    // No word to go by, so every image is a candidate, and the order is the newest first.
    let unwanted = search::unwanted_hits(root, &query)?;
    let config = load_library_config(root);
    let mut hits: Vec<(&String, u64)> = config
        .images
        .iter()
        .filter(|(hash, record)| !record.last_known_path.is_empty() && wanted(hash) && !unwanted.contains(*hash))
        .map(|(hash, record)| (hash, record.modified_ms.unwrap_or(0)))
        .collect();
    hits.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));
    let hits = hits.into_iter().map(|(hash, _)| search::Hit { hash: hash.clone(), snippet: None }).collect();
    Ok(search::Found { hits, loose: false })
}

/// Puts refused and unusable answers back in Describe's queue — after picking another model, say.
#[tauri::command(async)]
fn ask_again_unanswered(root: String) -> Result<usize, String> {
    records::forget_unanswered(&root_path(&root)?)
}

/// Re-applies the rules and saves — exactly what every scan ends with, minus the walk of the disk.
/// The frontend rescans afterwards to repaint the grid.
#[tauri::command(async)]
fn apply_rules_now(root: String) -> Result<RulesDiff, String> {
    let root = root_path(&root)?;
    let _sidecar_lock = SidecarLock::acquire(&root);
    let mut config = load_library_config(&root);
    refresh_desc_cues(&root, &mut config, true);
    learn_kpop_titles(&root, &mut config, true)?;
    let (diff, _) = apply_rules(&mut config);
    ensure_analysis_categories(&mut config);
    save_library_config(&root, &config)?;
    Ok(diff)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct LearnedTitleView {
    #[serde(flatten)]
    entry: kpop_learned::LearnedTitle,
    /// K-pop frames this entry decided — those no earlier rule had already taken.
    frames: usize,
}

/// The K-pop category's own accounting: what put each frame there, and the learned list.
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct KpopOverview {
    total: usize,
    hand_sorted: usize,
    by_title: usize,
    by_learned: usize,
    by_described: usize,
    by_tab_strip: usize,
    by_lead: usize,
    by_same_video: usize,
    by_seen: usize,
    by_neighbour: usize,
    /// Frames with a K-pop reading that stay High Text on purpose: lyrics, comment sections.
    high_text_with_kpop_reading: usize,
    /// Hand-sorted K-pop frames with no title at all to learn from — the band read nothing and the
    /// description quoted none.
    hand_sorted_untitled: usize,
    learned: Vec<LearnedTitleView>,
    dismissed: usize,
    extra_terms: Vec<String>,
    terms_file: String,
    learned_file: String,
    descriptions_read: usize,
    /// Frames whose K-pop membership on disk differs from what the rules say now — what the next
    /// scan, or Apply, would move in or out.
    pending_change: usize,
}

/// Builds the overview from a freshly loaded config: learns from hand-sorted frames (saving any new
/// title — the list is meant to fill itself), then re-applies the rules in memory to count.
fn build_kpop_overview(root: &Path, config: &mut LibraryConfig) -> Result<KpopOverview, String> {
    refresh_desc_cues(root, config, false);
    learn_kpop_titles(root, config, true)?;
    let on_disk: HashSet<String> = config
        .images
        .iter()
        .filter(|(_, record)| record.category.as_deref() == Some(kpop::KPOP_CATEGORY))
        .map(|(hash, _)| hash.clone())
        .collect();
    let reasons = reclassify_text_categories(config);
    let cues = kpop_cues(config);

    let mut overview = KpopOverview {
        extra_terms: config.kpop_extra_terms.clone(),
        terms_file: root.join(KPOP_TERMS_FILE_NAME).to_string_lossy().to_string(),
        learned_file: kpop_learned::learned_path(root).to_string_lossy().to_string(),
        descriptions_read: cues.len(),
        dismissed: kpop_learned::load(root).dismissed.len(),
        ..KpopOverview::default()
    };
    let mut learned_frames = vec![0usize; config.kpop_learned.len()];
    for (hash, record) in &config.images {
        let in_kpop = record.category.as_deref() == Some(kpop::KPOP_CATEGORY);
        if in_kpop != on_disk.contains(hash) {
            overview.pending_change += 1;
        }
        if !in_kpop {
            if record.category.as_deref() == Some(HIGH_TEXT_CATEGORY) && reasons.contains_key(hash) {
                overview.high_text_with_kpop_reading += 1;
            }
            continue;
        }
        overview.total += 1;
        if record.classified_by.as_deref() == Some("manual") {
            overview.hand_sorted += 1;
            let has_title = record.video_title.as_deref().is_some_and(|title| !title.is_empty())
                || record.video_title_ko.as_deref().is_some_and(|title| !title.is_empty())
                || cues.get(hash).is_some_and(|cue| !cue.title.is_empty() && !cue.tab_strip);
            if !has_title {
                overview.hand_sorted_untitled += 1;
            }
            continue;
        }
        match reasons.get(hash) {
            Some(KpopReason::Title) => overview.by_title += 1,
            Some(KpopReason::Learned(index)) => {
                overview.by_learned += 1;
                if let Some(count) = learned_frames.get_mut(*index) {
                    *count += 1;
                }
            }
            Some(KpopReason::Described) => overview.by_described += 1,
            Some(KpopReason::TabStrip) => overview.by_tab_strip += 1,
            Some(KpopReason::Lead) => overview.by_lead += 1,
            Some(KpopReason::SameVideo) => overview.by_same_video += 1,
            Some(KpopReason::Seen) => overview.by_seen += 1,
            Some(KpopReason::Neighbour) => overview.by_neighbour += 1,
            None => {}
        }
    }
    overview.learned = config
        .kpop_learned
        .iter()
        .cloned()
        .zip(learned_frames)
        .map(|(entry, frames)| LearnedTitleView { entry, frames })
        .collect();
    // Newest first: the one just learned is the one being looked for.
    overview.learned.reverse();
    Ok(overview)
}

#[tauri::command(async)]
fn get_kpop_overview(root: String) -> Result<KpopOverview, String> {
    let root = root_path(&root)?;
    let mut config = load_library_config(&root);
    build_kpop_overview(&root, &mut config)
}

/// Writes a change to the learned list and puts it into effect at once: the rules are re-applied
/// and saved, so the frames it takes (or releases) move now rather than at the next scan.
fn change_kpop_learned(
    root: &Path,
    change: impl FnOnce(&mut kpop_learned::LearnedFile) -> Result<(), String>,
) -> Result<KpopOverview, String> {
    let _sidecar_lock = SidecarLock::acquire(root);
    let mut file = kpop_learned::load(root);
    change(&mut file)?;
    kpop_learned::save(root, &file)?;
    let mut config = load_library_config(root);
    refresh_desc_cues(root, &mut config, false);
    reclassify_text_categories(&mut config);
    save_library_config(root, &config)?;
    build_kpop_overview(root, &mut config)
}

/// Adds a name or title typed on the panel. Matches any title containing it, like a line in the
/// terms file — but listed and counted where the learned titles are.
#[tauri::command(async)]
fn add_kpop_title(root: String, text: String) -> Result<KpopOverview, String> {
    let root = root_path(&root)?;
    change_kpop_learned(&root, |file| kpop_learned::add_typed(file, &text, &now_iso()).map(|_| ()))
}

/// Removes a learned or typed entry. A learned one is remembered as dismissed, so the hand-sorted
/// frame that taught it does not teach it again at the next scan.
#[tauri::command(async)]
fn remove_kpop_title(root: String, key: String) -> Result<KpopOverview, String> {
    let root = root_path(&root)?;
    change_kpop_learned(&root, |file| {
        kpop_learned::remove(file, &key)
            .map(|_| ())
            .ok_or_else(|| "That title is no longer on the list.".to_string())
    })
}

/// Opens the K-pop terms file in the default editor, writing it with its explanatory header first
/// if it does not exist yet.
#[tauri::command]
fn open_kpop_terms_file(root: String) -> Result<(), String> {
    let root = root_path(&root)?;
    let path = root.join(KPOP_TERMS_FILE_NAME);
    if !path.exists() {
        fs::write(&path, KPOP_TERMS_TEMPLATE).map_err(|error| format!("Failed to create the terms file: {error}"))?;
    }
    open_image(path.to_string_lossy().to_string())
}

const KPOP_TERMS_TEMPLATE: &str = "# Extra names for Image Categorizer's K-pop category — one per line.\n\
#\n\
# Matched case-insensitively against each screenshot's window title (the OCR reading, and the\n\
# vision description's quote of it). Hangul works too. Takes effect at the next scan.\n";

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PipelineStep {
    key: &'static str,
    label: &'static str,
    /// What does the work, in words.
    method: String,
    /// "rule" · "ocr" · "classifier" · "llm".
    kind: &'static str,
    /// A trained model decides the result.
    ai: bool,
    /// The same input always gives the same result. False only for the LLM, whose wording varies
    /// run to run.
    repeatable: bool,
    hardware: &'static str,
    writes: &'static str,
    feeds: &'static str,
    /// What a re-run of this step over the scope would process.
    in_scope: usize,
    /// What it has not done yet.
    pending: usize,
    secs_per_item: f64,
    rate_measured: bool,
    rate_runs: usize,
    rate_last_at: Option<String>,
    pending_secs: f64,
    all_secs: f64,
    notes: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ScopeOption {
    name: String,
    count: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct PipelineOverview {
    scope: RunScope,
    scope_images: usize,
    library_images: usize,
    steps: Vec<PipelineStep>,
    rules: RulesDiff,
    categories: Vec<ScopeOption>,
    folders: Vec<ScopeOption>,
    /// Switched off for analysis in the sidebar — every step skips these, so it is said once.
    excluded_categories: Vec<String>,
    excluded_folders: Vec<String>,
    /// When the sidecar these counts come from was written.
    counted_at_ms: Option<u64>,
    vision_model: String,
}

#[allow(clippy::too_many_arguments)]
fn pipeline_step(
    app: &AppHandle,
    key: &'static str,
    label: &'static str,
    method: String,
    kind: &'static str,
    hardware: &'static str,
    writes: &'static str,
    feeds: &'static str,
    (pending, in_scope): (usize, usize),
    notes: Vec<String>,
) -> PipelineStep {
    let rate = pass_timings::rate(app, if key == "vision" { VISION_TIMING } else { key });
    PipelineStep {
        key,
        label,
        method,
        kind,
        ai: matches!(kind, "classifier" | "llm"),
        repeatable: kind != "llm",
        hardware,
        writes,
        feeds,
        in_scope,
        pending,
        secs_per_item: rate.secs_per_item,
        rate_measured: rate.measured,
        rate_runs: rate.runs,
        rate_last_at: rate.last_at,
        pending_secs: pending as f64 * rate.secs_per_item,
        all_secs: in_scope as f64 * rate.secs_per_item,
        notes,
    }
}

fn plural(count: usize, one: &str, many: &str) -> String {
    format!("{} {}", count, if count == 1 { one } else { many })
}

#[tauri::command(async)]
fn get_pipeline_overview(app: AppHandle, root: String, scope: Option<RunScope>) -> Result<PipelineOverview, String> {
    let root_buf = root_path(&root)?;
    let scope = scope.unwrap_or_default();
    let mut config = load_library_config(&root_buf);
    refresh_desc_cues(&root_buf, &mut config, false);
    let view = library_view_from_records(&root_buf, &config);
    let plan = load_chunk_plan(&root_buf);

    // The same selectors the passes use, run over the scope's images only — so each figure is the
    // work a scoped run of that pass would really do.
    let scoped = LibraryView {
        root: view.root.clone(),
        source_pattern_preset: None,
        source_pattern_regex: None,
        ocr_word_threshold: view.ocr_word_threshold,
        ocr_area_threshold: view.ocr_area_threshold,
        nsfw_score_threshold: view.nsfw_score_threshold,
        suggestive_score_threshold: view.suggestive_score_threshold,
        ratings_in_use: view.ratings_in_use,
        types: Vec::new(),
        source_folders: Vec::new(),
        categories: Vec::new(),
        unclassified_count: 0,
        images: view.images.iter().filter(|image| scope.includes(image)).cloned().collect(),
        pending: PendingAnalysis::default(),
    };
    let counts = |pending: fn(&LibraryView, &LibraryConfig, bool) -> usize| {
        (pending(&scoped, &config, false), pending(&scoped, &config, true))
    };
    let nsfw = counts(|view, config, force| pending_nsfw(view, config, force).len());
    let titles = counts(|view, config, force| pending_chunk(view, config, force).len());
    let text = counts(|view, config, force| pending_text(view, config, force).len());
    let extract = counts(|view, config, force| pending_text_extraction(view, config, force).len());
    let (vision_pending, skips) = pending_vision(&scoped, &config, plan.as_ref(), false);
    let vision = (vision_pending.len(), pending_vision(&scoped, &config, plan.as_ref(), true).0.len());

    let mut excluded_categories: Vec<String> = excluded_analysis_categories(&config).into_iter().collect();
    excluded_categories.sort();
    let mut excluded_folders = config.excluded_analysis_folders.clone();
    excluded_folders.sort();

    let mut vision_notes = Vec::new();
    vision_notes.push("New captures first, then likely explicit images and grids, then the rest from newest to oldest.".to_string());
    if skips.quarantined > 0 {
        vision_notes.push(format!(
            "{} set aside for crashing the model server; only Redo all tries them.",
            plural(skips.quarantined, "image", "images")
        ));
    }
    let korean = ocr::korean_ocr_available();
    let settings = load_app_settings(&app);
    let model = vision_model(&settings);

    let steps = vec![
        pipeline_step(
            &app,
            "nsfw",
            "Explicit",
            "NudeNet image classifier (ONNX, on the CPU) scores each image".to_string(),
            "classifier",
            "CPU",
            "an explicit and a suggestive score per image",
            "the Explicit and Suggestive categories of images without a content rating, and which images are rated first",
            nsfw,
            Vec::new(),
        ),
        pipeline_step(
            &app,
            "chunk",
            "Video titles",
            format!(
                "Windows OCR reads the title band ({}), then frames are grouped per video",
                if korean { "English + Korean" } else { "English; Korean once that OCR language is installed" }
            ),
            "ocr",
            "CPU",
            "the window title of each frame, and the video plan",
            "K-pop by title, and which frames Describe samples",
            titles,
            Vec::new(),
        ),
        pipeline_step(
            &app,
            "text",
            "Text amount",
            "Windows OCR counts the words and the area text covers".to_string(),
            "ocr",
            "CPU",
            "a word count and a text-area ratio per image",
            "the Low Text / High Text split, at the thresholds in Settings",
            text,
            vec!["Explicit images are skipped: their score already decides them.".to_string()],
        ),
        pipeline_step(
            &app,
            "ocr",
            "Extract text",
            "Windows OCR writes out all the text it reads".to_string(),
            "ocr",
            "CPU",
            "one text file per image",
            "the Extracted Text search index",
            extract,
            Vec::new(),
        ),
        pipeline_step(
            &app,
            "vision",
            "Describe",
            format!("Local vision model “{model}” through LM Studio describes each image and reports what is visible"),
            "llm",
            "GPU",
            "a description, a content rating, tags, title, app and place per image",
            "the content rating below; K-pop by the description's title and opening, Mosaic, Geo, scene kinds",
            vision,
            vision_notes,
        ),
    ];

    // The rules are re-applied in memory to measure them — learning nothing, saving nothing.
    learn_kpop_titles(&root_buf, &mut config, false)?;
    let (rules, _) = apply_rules(&mut config);

    let mut categories: BTreeMap<String, usize> = BTreeMap::new();
    let mut folders: BTreeMap<String, usize> = BTreeMap::new();
    for image in &view.images {
        *categories.entry(image.category.clone().unwrap_or_default()).or_insert(0) += 1;
        *folders.entry(image.source_folder.clone()).or_insert(0) += 1;
    }
    let to_options = |map: BTreeMap<String, usize>| -> Vec<ScopeOption> {
        map.into_iter().map(|(name, count)| ScopeOption { name, count }).collect()
    };

    Ok(PipelineOverview {
        scope_images: scoped.images.len(),
        library_images: view.images.len(),
        scope,
        steps,
        rules,
        categories: to_options(categories),
        folders: to_options(folders),
        excluded_categories,
        excluded_folders,
        counted_at_ms: fs::metadata(sidecar_path(&root_buf))
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|since| since.as_millis() as u64),
        vision_model: model,
    })
}

/// Picks a free filename in `target_dir` for `file_name`, suffixing " (2)", " (3)", … on collision.
fn unique_destination(target_dir: &Path, file_name: &str) -> PathBuf {
    let mut destination = target_dir.join(file_name);
    if !destination.exists() {
        return destination;
    }
    let stem = Path::new(file_name).file_stem().and_then(|s| s.to_str()).unwrap_or("image").to_string();
    let ext = Path::new(file_name).extension().and_then(|s| s.to_str()).unwrap_or("").to_string();
    let mut counter = 2;
    while destination.exists() {
        let candidate_name = if ext.is_empty() {
            format!("{stem} ({counter})")
        } else {
            format!("{stem} ({counter}).{ext}")
        };
        destination = target_dir.join(candidate_name);
        counter += 1;
    }
    destination
}

/// Flattens whatever was dropped or picked into a list of image files: plain files pass through,
/// folders are walked. Unreadable entries are skipped rather than failing the whole import.
fn collect_import_sources(path: &Path, depth: usize, out: &mut Vec<PathBuf>) {
    if path.is_file() {
        if is_image_path(path) {
            out.push(path.to_path_buf());
        }
        return;
    }
    if !path.is_dir() || depth >= MAX_IMPORT_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(path) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        let child = entry.path();
        if path_name(&child).starts_with('.') {
            continue;
        }
        collect_import_sources(&child, depth + 1, out);
    }
}

/// Copies dropped or picked images — and any images inside dropped folders — into `target_folder`
/// under the root, then registers that folder as a source so the imports are visible even when its
/// name doesn't match the library's source pattern.
///
/// Copies rather than moves: the sources belong to something else (a download folder, a phone dump,
/// another tool's output) and emptying them out from under their owner isn't this app's call.
#[tauri::command(async)]
fn import_images(root: String, target_folder: String, paths: Vec<String>) -> Result<ImportReport, String> {
    let root_buf = root_path(&root)?;
    let target_name = validate_child_name(&target_folder, "Folder")?;

    // Work out what there is to copy before creating anything, so a drop that turns out to hold no
    // images doesn't leave an empty folder behind as a souvenir.
    let mut sources: Vec<PathBuf> = Vec::new();
    for path in &paths {
        collect_import_sources(Path::new(path), 0, &mut sources);
    }
    if sources.is_empty() {
        return Err("Nothing to import — no image files were found.".to_string());
    }

    // Anything already under the root is in the library; copying it back in would just duplicate it.
    let (inside, to_copy): (Vec<PathBuf>, Vec<PathBuf>) =
        sources.into_iter().partition(|source| source.starts_with(&root_buf));
    let mut skipped = inside.len();
    if to_copy.is_empty() {
        return Err("Everything you dropped is already in this library.".to_string());
    }

    let target_dir = root_buf.join(&target_name);
    let target_existed = target_dir.is_dir();
    fs::create_dir_all(&target_dir).map_err(|error| format!("Failed to create import folder: {error}"))?;

    let mut imported = 0usize;
    let mut errors: Vec<String> = Vec::new();

    for source in &to_copy {
        let file_name = path_name(source);
        let destination = unique_destination(&target_dir, &file_name);
        match fs::copy(source, &destination) {
            Ok(_) => imported += 1,
            Err(error) => {
                if errors.len() < MAX_IMPORT_ERRORS {
                    errors.push(format!("{file_name}: {error}"));
                }
                skipped += 1;
            }
        }
    }

    // Every copy failed, so the folder we just made is empty and was never wanted. Only clear up
    // after ourselves — `remove_dir` refuses a non-empty directory, but a folder the user already
    // had is not ours to remove even when it happens to be empty.
    if imported == 0 && !target_existed {
        let _ = fs::remove_dir(&target_dir);
    }

    if imported > 0 {
        // Cross-process: image-viewer-tauri writes this same sidecar, and so does
        // a second instance of this app. Held for the whole read-modify-write.
        let _sidecar_lock = SidecarLock::acquire(&root_buf);
        let mut config = load_library_config(&root_buf);
        if !config.manual_source_folders.iter().any(|item| item == &target_name) {
            config.manual_source_folders.push(target_name.clone());
            // The files are already copied. If registering the folder fails, say so but still
            // report the import — propagating here would discard the count and leave the caller
            // thinking nothing happened, when in fact the images are on disk.
            if let Err(error) = save_library_config(&root_buf, &config) {
                errors.push(format!("Copied the images, but failed to register {target_name} as a source folder: {error}"));
            }
        }
    }

    Ok(ImportReport {
        imported,
        skipped,
        target_folder: target_name,
        errors,
    })
}

/// Where an image went, for the window to change that one image: a scan of the whole library takes 15 seconds.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct MovedImage {
    path: String,
    relative_path: String,
    name: String,
    source_folder: String,
}

/// Moves one image file into `target_folder`, which becomes a source folder if it is none: the library shows no
/// image outside those.
///
/// `relative_path` identifies *which file* to move. It can't be derived from the hash: records are
/// keyed by hash, so duplicate files share one record whose `last_known_path` points at whichever
/// copy the last scan happened to visit. Resolving the file from the record therefore moved the
/// wrong copy — click Move on one duplicate and a different one silently moved instead.
#[tauri::command(async)]
fn move_image(
    root: String,
    hash: String,
    relative_path: String,
    target_folder: String,
) -> Result<MovedImage, String> {
    let root_buf = root_path(&root)?;

    // The path comes from the frontend, so confine it to the library before touching the disk.
    let source = root_buf.join(relative_path.replace('/', "\\"));
    let canonical_root = root_buf
        .canonicalize()
        .map_err(|error| format!("Failed to resolve root: {error}"))?;
    let canonical_source = source
        .canonicalize()
        .map_err(|_| "Source file no longer exists at the known path.".to_string())?;
    if !canonical_source.starts_with(&canonical_root) {
        return Err("That image is not inside the library root.".to_string());
    }
    if !canonical_source.is_file() {
        return Err("Source file no longer exists at the known path.".to_string());
    }

    let typed = validate_child_name(&target_folder, "Folder")?;
    if typed.starts_with('.') {
        return Err("A folder that starts with a dot is never shown in the library.".to_string());
    }
    // To Windows "kela" and "Kela" are one folder, and paths are compared with the name it has.
    let existing = fs::read_dir(&root_buf)
        .map_err(|error| format!("Failed to read root folder: {error}"))?
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .map(|entry| entry.file_name().to_string_lossy().to_string())
        .find(|name| name.to_lowercase() == typed.to_lowercase());
    let is_new = existing.is_none();
    let target_name = existing.unwrap_or(typed);
    let target_dir = root_buf.join(&target_name);

    // Before the file moves: a scan that saves between the move and the record's new path would find neither, and
    // forget the image. Cross-process, like every write of the sidecar.
    let _sidecar_lock = SidecarLock::acquire(&root_buf);
    let mut config = load_library_config(&root_buf);
    check_readable(&root_buf, &config)?;
    fs::create_dir_all(&target_dir).map_err(|error| format!("Failed to create target folder: {error}"))?;

    // Both canonical (`\\?\D:\...` on Windows), or a file already sitting in the destination would be "moved"
    // onto itself as a spurious " (2)" copy.
    let canonical_target = target_dir
        .canonicalize()
        .map_err(|error| format!("Failed to resolve target folder: {error}"))?;
    let destination = if canonical_source.parent() == Some(canonical_target.as_path()) {
        source
    } else {
        let candidate = unique_destination(&target_dir, &path_name(&canonical_source));
        if let Err(error) = fs::rename(&canonical_source, &candidate) {
            if is_new {
                let _ = fs::remove_dir(&target_dir);
            }
            return Err(format!("Failed to move file: {error}"));
        }
        candidate
    };
    let name = path_name(&destination);
    let new_relative = format!("{target_name}/{name}");

    if let Some(record) = config.images.get_mut(&hash) {
        // Only re-point the record if it was tracking the file we actually moved; with duplicates it
        // may be tracking a different copy, which is still exactly where it was.
        if record.last_known_path == relative_path {
            record.last_known_path = new_relative.clone();
        }
    }
    if !detect_source_folders(&root_buf, &config)?.iter().any(|(folder, _)| *folder == target_name) {
        config.manual_source_folders.push(target_name.clone());
    }
    save_library_config(&root_buf, &config)
        .map_err(|error| format!("The file is in {target_name} now, but the library could not be saved: {error}"))?;
    Ok(MovedImage { path: destination.to_string_lossy().to_string(), relative_path: new_relative, name, source_folder: target_name })
}

#[tauri::command]
fn open_image(file_path: String) -> Result<(), String> {
    let path = PathBuf::from(file_path);
    if !path.is_file() {
        return Err("File does not exist.".to_string());
    }
    launch_path(&path)
}

/// Explorer's own syntax, `/select,"<path>"`, passed with `raw_arg`. Anything it cannot read it answers by
/// opening Documents, without an error, and two things did that: `arg` escapes the quotes, and
/// `canonicalize` puts `\\?\` in front. A Windows file name cannot hold a quote, so the path cannot end early.
fn explorer_select_arg(path: &Path) -> String {
    format!("/select,\"{}\"", path.to_string_lossy().replace('/', "\\"))
}

#[tauri::command]
fn reveal_image(file_path: String) -> Result<(), String> {
    let path = PathBuf::from(file_path);
    if !path.exists() {
        return Err("File does not exist.".to_string());
    }

    #[cfg(target_os = "windows")]
    {
        // Absolute for the same reason as `launch_path`. Explorer is not a shell, so `&` in the
        // path is inert here and only the binary's identity was ever in question.
        Command::new(windows_dir().join("explorer.exe"))
            .raw_arg(explorer_select_arg(&path))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("Failed to reveal file: {error}"))
    }

    #[cfg(not(target_os = "windows"))]
    {
        let parent = path.parent().unwrap_or_else(|| Path::new("."));
        launch_path(parent)
    }
}

#[tauri::command]
fn open_root_folder(root: String) -> Result<(), String> {
    let path = root_path(&root)?;
    launch_path(&path)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct NsfwModelInfo {
    path: String,
    exists: bool,
    candidates: Vec<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct NsfwModelDownloadReport {
    info: NsfwModelInfo,
    source_url: String,
    downloaded_bytes: u64,
    model_bytes: u64,
    report: Vec<String>,
}

#[tauri::command]
fn get_nsfw_model_info(app: AppHandle) -> Result<NsfwModelInfo, String> {
    nsfw_model_info(&app)
}

#[tauri::command(async)]
fn download_nsfw_model(app: AppHandle) -> Result<NsfwModelDownloadReport, String> {
    if nsfw_model_path(&app).is_some() {
        return Ok(NsfwModelDownloadReport {
            info: nsfw_model_info(&app)?,
            source_url: NUDENET_MODEL_DOWNLOAD_URL.to_string(),
            downloaded_bytes: 0,
            model_bytes: 0,
            report: vec!["Model already exists; no download needed.".to_string()],
        });
    }

    let (downloaded_bytes, model_bytes, mut report) = download_nsfw_model_file(&app)?;
    report.push("Model installed and ready for explicit analysis.".to_string());
    Ok(NsfwModelDownloadReport {
        info: nsfw_model_info(&app)?,
        source_url: NUDENET_MODEL_DOWNLOAD_URL.to_string(),
        downloaded_bytes,
        model_bytes,
        report,
    })
}

fn download_nsfw_model_file(app: &AppHandle) -> Result<(u64, u64, Vec<String>), String> {
    let target = nsfw_model_download_path(app)?;
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("Failed to create model directory: {error}"))?;
    }

    let wheel_path = target.with_extension("whl.download");
    let model_temp_path = target.with_extension("onnx.download");
    let mut report = vec![
        "Source: NudeNet 3.4.2 PyPI wheel.".to_string(),
        format!("Destination: {}", target.display()),
    ];

    let response = ureq::get(NUDENET_MODEL_DOWNLOAD_URL)
        .set("User-Agent", "Image-Categorizer/1.0")
        .call()
        .map_err(|error| format!("Failed to download NudeNet package: {error}"))?;
    let status = response.status();
    let content_type = response
        .header("content-type")
        .unwrap_or("unknown")
        .to_string();
    report.push(format!("HTTP status: {status}; content-type: {content_type}"));

    let mut reader = response.into_reader();
    let mut file = File::create(&wheel_path)
        .map_err(|error| format!("Failed to create temporary package file: {error}"))?;
    let bytes = io::copy(&mut reader, &mut file)
        .map_err(|error| format!("Failed to save NudeNet package: {error}"))?;
    drop(file);
    report.push(format!("Downloaded package: {bytes} bytes"));

    if bytes < 1_000_000 {
        let preview = fs::read(&wheel_path)
            .ok()
            .map(|data| String::from_utf8_lossy(&data[..data.len().min(240)]).to_string())
            .unwrap_or_default();
        let _ = fs::remove_file(&wheel_path);
        return Err(format!(
            "Downloaded NudeNet package was unexpectedly small ({bytes} bytes). HTTP status: {status}; content-type: {content_type}. Response preview: {preview}"
        ));
    }

    let wheel_file = File::open(&wheel_path)
        .map_err(|error| format!("Failed to open downloaded NudeNet package: {error}"))?;
    let mut archive = zip::ZipArchive::new(wheel_file)
        .map_err(|error| format!("Downloaded NudeNet package is not a valid wheel archive: {error}"))?;
    let mut model_entry = archive
        .by_name("nudenet/320n.onnx")
        .map_err(|error| format!("NudeNet package did not contain nudenet/320n.onnx: {error}"))?;
    let mut model_file = File::create(&model_temp_path)
        .map_err(|error| format!("Failed to create temporary model file: {error}"))?;
    let model_bytes = io::copy(&mut model_entry, &mut model_file)
        .map_err(|error| format!("Failed to extract NudeNet model: {error}"))?;
    drop(model_file);
    drop(model_entry);
    drop(archive);
    report.push(format!("Extracted model: {model_bytes} bytes"));

    if model_bytes < 1_000_000 {
        let _ = fs::remove_file(&model_temp_path);
        let _ = fs::remove_file(&wheel_path);
        return Err(format!("Extracted NudeNet model was unexpectedly small ({model_bytes} bytes)."));
    }

    fs::rename(&model_temp_path, &target)
        .map_err(|error| format!("Failed to install NudeNet model: {error}"))?;
    let _ = fs::remove_file(&wheel_path);
    Ok((bytes, model_bytes, report))
}

fn nsfw_model_info(app: &AppHandle) -> Result<NsfwModelInfo, String> {
    let candidates = nsfw_model_candidates(app)?;
    let path = nsfw_model_path(app).unwrap_or_else(|| candidates[0].clone());
    Ok(NsfwModelInfo {
        exists: path.is_file(),
        path: path.to_string_lossy().to_string(),
        candidates: candidates
            .into_iter()
            .map(|candidate| candidate.to_string_lossy().to_string())
            .collect(),
    })
}

fn nsfw_model_download_path(app: &AppHandle) -> Result<PathBuf, String> {
    Ok(app
        .path()
        .app_data_dir()
        .map_err(|e| format!("Failed to resolve app data dir: {e}"))?
        .join(NUDENET_MODEL_DOWNLOAD_FILENAME))
}

fn nsfw_model_candidates(app: &AppHandle) -> Result<Vec<PathBuf>, String> {
    let app_data_dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("Failed to resolve app data dir: {e}"))?;

    let mut dirs = vec![app_data_dir];
    if let Ok(resource_dir) = app.path().resource_dir() {
        dirs.push(resource_dir);
    }
    if let Ok(exe_path) = std::env::current_exe() {
        if let Some(exe_dir) = exe_path.parent() {
            dirs.push(exe_dir.to_path_buf());
        }
    }

    let mut candidates = Vec::new();
    for dir in dirs {
        for filename in NUDENET_MODEL_FILENAMES {
            candidates.push(dir.join(filename));
        }
    }
    Ok(candidates)
}

fn nsfw_model_path(app: &AppHandle) -> Option<PathBuf> {
    nsfw_model_candidates(app)
        .ok()?
        .into_iter()
        .find(|path| path.is_file())
}

fn nsfw_threshold(config: &LibraryConfig) -> f32 {
    config.nsfw_score_threshold.unwrap_or(DEFAULT_NSFW_THRESHOLD)
}

fn suggestive_threshold(config: &LibraryConfig) -> f32 {
    config.suggestive_score_threshold.unwrap_or(DEFAULT_SUGGESTIVE_THRESHOLD)
}

/// The record's suggestive score: stored, else read back from its labels. `None` = not scored yet.
fn suggestive_score(record: &ImageRecord) -> Option<f32> {
    record.nsfw_score?;
    Some(record.suggestive_score.unwrap_or_else(|| {
        record.nsfw_labels.as_deref().map(nsfw::suggestive_from_labels).unwrap_or(0.0)
    }))
}

/// Both NudeNet thresholds: Explicit at the explicit one, Suggestive when the covered-area score — or
/// an explicit score short of Explicit — reaches the suggestive one.
#[derive(Debug, Clone, Copy)]
struct NsfwRule {
    explicit: f32,
    suggestive: f32,
}

impl NsfwRule {
    fn of(config: &LibraryConfig) -> Self {
        Self { explicit: nsfw_threshold(config), suggestive: suggestive_threshold(config) }
    }

    fn is_explicit(&self, record: &ImageRecord) -> bool {
        record.nsfw_score.is_some_and(|score| score >= self.explicit)
    }

    fn is_suggestive(&self, record: &ImageRecord) -> bool {
        // `nsfw_score` first: it is already in hand, and the read-back parses labels.
        record.nsfw_score.is_some_and(|score| score >= self.suggestive)
            || suggestive_score(record).is_some_and(|score| score >= self.suggestive)
    }
}

/// What decides Explicit, Nudity and Suggestive: the content rating where ratings are in use and the
/// image has a certain one, NudeNet everywhere else. So a library part-way through being rated keeps
/// every image it already had filed, and an Unsure or refused image stays where it was.
struct ContentRule {
    nsfw: NsfwRule,
    /// Empty while ratings are not in use.
    ratings: Arc<records::RatingMap>,
    in_use: bool,
    /// Images showing yoga, which is Suggestive whichever of the two decides (`yoga`).
    yoga: HashSet<String>,
    /// The ones of those the vision model looked at and found nothing stronger in. NudeNet calls many of
    /// them Explicit, so for these it is not asked.
    mild_yoga: HashSet<String>,
}

impl ContentRule {
    fn of(config: &LibraryConfig) -> Self {
        let rated = content_ratings(config);
        let cues = kpop_cues(config);
        let mut yoga: HashSet<String> =
            rated.iter().filter(|(_, rated)| rated.yoga).map(|(hash, _)| hash.clone()).collect();
        let mild_yoga =
            yoga.iter().filter(|hash| rated[*hash].rating == Rating::Suggestive).cloned().collect();
        // An image with no record yet still has its older description to go by.
        yoga.extend(
            cues.iter()
                .filter(|(hash, cue)| {
                    !rated.contains_key(*hash) && yoga::shows_yoga(&format!("{}\n{}", cue.title, cue.lead), &[])
                })
                .map(|(hash, _)| hash.clone()),
        );
        Self {
            nsfw: NsfwRule::of(config),
            ratings: if config.ratings_in_use { rated } else { Arc::default() },
            in_use: config.ratings_in_use,
            yoga,
            mild_yoga,
        }
    }

    fn verdict(&self, hash: &str, record: &ImageRecord) -> Option<(&'static str, &'static str)> {
        match self.ratings.get(hash).map(|rated| rated.rating) {
            Some(Rating::Explicit) => Some((EXPLICIT_CATEGORY, CLASSIFIED_BY_RATING)),
            Some(Rating::Nudity) => Some((NUDITY_CATEGORY, CLASSIFIED_BY_RATING)),
            Some(Rating::Suggestive) => Some((SUGGESTIVE_CATEGORY, CLASSIFIED_BY_RATING)),
            Some(Rating::Safe) => None,
            None if self.mild_yoga.contains(hash) => Some((SUGGESTIVE_CATEGORY, CLASSIFIED_BY_SUGGESTIVE)),
            Some(Rating::Unsure | Rating::Refused) | None if self.nsfw.is_explicit(record) => {
                Some((EXPLICIT_CATEGORY, CLASSIFIED_BY_NSFW))
            }
            Some(Rating::Unsure | Rating::Refused) | None
                if self.nsfw.is_suggestive(record) || self.yoga.contains(hash) =>
            {
                Some((SUGGESTIVE_CATEGORY, CLASSIFIED_BY_SUGGESTIVE))
            }
            _ => None,
        }
    }

    /// Explicit or Nudity — settled whatever the text on it says, so counting its words buys nothing.
    fn outranks_text(&self, hash: &str, record: &ImageRecord) -> bool {
        matches!(self.verdict(hash, record), Some((EXPLICIT_CATEGORY | NUDITY_CATEGORY, _)))
    }

    /// The model itself said K-pop.
    fn seen_as_kpop(&self, hash: &str) -> bool {
        self.ratings.get(hash).is_some_and(|rated| rated.kpop)
    }
}

/// The categories that win over the text rules, in precedence order — Explicit, Nudity, Mosaic,
/// Suggestive — and the one place that order is written down. Explicit stays first: a grid with an
/// explicit tile is still explicit. Mosaic outranks Suggestive because a grid of the library's own
/// screenshots is a grid first, whatever is in one of its tiles.
///
/// K-pop's place depends on what decides Suggestive. Under NudeNet it comes after; once ratings are in
/// use it comes before (the user, 2026-12-22: "K-pop should get handled by its own categorization"), so
/// there Suggestive is left out of `verdict` and applied last, by `reclassify_text_categories`.
struct LeadingRules {
    content: ContentRule,
    /// Images whose description says they are made of smaller images. Worked out once per call
    /// rather than per record question: ~51,000 leads, and the K-pop rule asks again for each.
    mosaics: HashSet<String>,
    /// Images whose description says they are an app or web page (`ui_screen`). Not a leading
    /// category — they only decide the Low/High Text split — but read off the same leads, once.
    ui_screens: HashSet<String>,
}

impl LeadingRules {
    fn of(config: &LibraryConfig) -> Self {
        let cues = kpop_cues(config);
        let mosaics = cues
            .iter()
            .filter(|(hash, cue)| {
                config.images.get(*hash).is_some_and(|record| !mosaic::is_whole_desktop(&record.last_known_path))
                    && mosaic::describes_mosaic(&cue.lead)
            })
            .map(|(hash, _)| hash.clone())
            .collect();
        let ui_screens = cues
            .iter()
            .filter(|(_, cue)| ui_screen::describes_ui(&cue.lead))
            .map(|(hash, _)| hash.clone())
            .collect();
        Self { content: ContentRule::of(config), mosaics, ui_screens }
    }

    /// The category and `classified_by` these rules put this record in, if any.
    fn verdict(&self, hash: &str, record: &ImageRecord) -> Option<(&'static str, &'static str)> {
        match self.content.verdict(hash, record) {
            Some(found) if found.0 != SUGGESTIVE_CATEGORY => Some(found),
            _ if self.mosaics.contains(hash) => Some((mosaic::MOSAIC_CATEGORY, mosaic::CLASSIFIED_BY_MOSAIC)),
            Some(suggestive) if !self.content.in_use => Some(suggestive),
            _ => None,
        }
    }

    /// Suggestive, when it is K-pop's to take first (see the type's doc).
    fn suggestive_after_kpop(&self, hash: &str, record: &ImageRecord) -> Option<(&'static str, &'static str)> {
        if !self.content.in_use || self.verdict(hash, record).is_some() {
            return None;
        }
        self.content.verdict(hash, record)
    }
}

fn reclassify_nsfw_categories(config: &mut LibraryConfig) {
    let any_scored = config.images.values().any(|r| r.nsfw_score.is_some());
    let rules = LeadingRules::of(config);
    let any_yoga = !rules.content.yoga.is_empty();
    if !any_scored && rules.mosaics.is_empty() && !rules.content.in_use && !any_yoga {
        return;
    }
    if any_yoga {
        ensure_category(config, SUGGESTIVE_CATEGORY);
    }
    if any_scored {
        ensure_category(config, EXPLICIT_CATEGORY);
        ensure_category(config, SUGGESTIVE_CATEGORY);
    }
    if rules.content.in_use {
        ensure_category(config, NUDITY_CATEGORY);
    }
    if !rules.mosaics.is_empty() {
        ensure_category(config, mosaic::MOSAIC_CATEGORY);
    }

    for (hash, record) in config.images.iter_mut() {
        // Read the score back from the labels once and keep it, rather than on every save: this runs
        // at every checkpoint, and the K-pop and text rules after it ask again.
        if record.suggestive_score.is_none() {
            record.suggestive_score = suggestive_score(record);
        }
        if is_settled(record) {
            continue;
        }
        if let Some((category, classified_by)) = rules.verdict(hash, record) {
            if record.category.as_deref() != Some(category) {
                record.category = Some(category.to_string());
                record.classified_by = Some(classified_by.to_string());
                record.classified_at = Some(now_iso());
            }
        } else if matches!(
            record.classified_by.as_deref(),
            Some(CLASSIFIED_BY_NSFW | CLASSIFIED_BY_SUGGESTIVE | CLASSIFIED_BY_RATING | mosaic::CLASSIFIED_BY_MOSAIC)
        ) && !(record.category.as_deref() == Some(SUGGESTIVE_CATEGORY)
            && rules.suggestive_after_kpop(hash, record).is_some())
        {
            // A threshold was raised, or a re-describe no longer reads as a mosaic — release back to
            // the auto pipeline.
            record.category = None;
            record.classified_by = None;
            record.classified_at = None;
        }
    }
}

/// Returns what went wrong when the pass ended with an error: the nightly run has nobody to hear its event.
fn run_nsfw_analysis(app: &AppHandle, root_buf: &Path, force: bool, scope: &RunScope) -> Option<String> {
    let control = app.state::<NsfwControl>();
    let is_cancelled = || control.cancel.load(Ordering::SeqCst);

    let result = (|| -> Result<(&'static str, Option<String>), String> {
        let Some(model_path) = nsfw_model_path(app) else {
            let target = nsfw_model_download_path(app)?;
            return Ok((
                "error",
                Some(format!(
                    "NudeNet model is not installed. Open Settings, press Download Model, then run explicit analysis again. Target path: {}",
                    target.display()
                )),
            ));
        };

        let mut session = create_session(&model_path)?;
        let Some(view) = scan_and_reconcile_cancellable(root_buf, &is_cancelled)? else {
            return Ok(("cancelled", Some(STOPPED_DURING_SCAN.to_string())));
        };
        let config = load_library_config(root_buf);

        let pending: Vec<(String, String, String)> = pending_nsfw(&view, &config, force)
            .into_iter()
            .filter(|img| scope.includes(img))
            .map(|img| (img.hash.clone(), img.path.clone(), img.name.clone()))
            .collect();
        drop(config);

        let total = pending.len();
        let mut cancelled = false;
        let mut results: Vec<(String, f32, f32, Vec<String>)> = Vec::new();
        let started = std::time::Instant::now();
        let mut done = 0usize;
        let mut unreadable = 0usize;

        for (index, (hash, path, name)) in pending.iter().enumerate() {
            if is_cancelled() {
                cancelled = true;
                break;
            }
            done += 1;
            // Not abandoned mid-item like the model calls are: one ONNX score is ~100 ms, so the
            // between-items check already answers a Stop faster than a user can notice, and the
            // `Session` would have to be moved in and out of a worker thread for every image.
            match analyze_image_nsfw(&mut session, Path::new(path)) {
                Ok(stats) => results.push((hash.clone(), stats.score, stats.suggestive, stats.labels)),
                // Not given a score: 0 means "looked at, and nothing found".
                Err(e) => {
                    unreadable += 1;
                    eprintln!("NSFW analysis failed for {path}: {e}");
                }
            }

            if results.len() >= ANALYSIS_CHECKPOINT_EVERY {
                commit_nsfw_results(root_buf, &mut results)?;
            }

            let _ = app.emit(
                "nsfw-analysis-progress",
                TextAnalysisProgress {
                    processed: index + 1,
                    total,
                    current_name: name.clone(),
                },
            );
        }

        commit_nsfw_results(root_buf, &mut results)?;
        pass_timings::record(app, "nsfw", done, started.elapsed());

        let message = match (total, unreadable) {
            (0, _) => Some("No images needed NSFW analysis.".to_string()),
            (_, 0) => None,
            _ => Some(format!("{} could not be read and will be tried again next time.", plural(unreadable, "image", "images"))),
        };
        Ok((if cancelled { "cancelled" } else { "completed" }, message))
    })();

    control.running.store(false, Ordering::SeqCst);

    let (status, message) = match result {
        Ok((s, m)) => (s.to_string(), m),
        Err(e) => ("error".to_string(), Some(e)),
    };
    let trouble = (status == "error").then(|| message.clone().unwrap_or_default());
    let _ = app.emit("nsfw-analysis-finished", TextAnalysisFinished { status, message });
    trouble
}

#[tauri::command]
fn analyze_nsfw(
    app: AppHandle,
    control: tauri::State<'_, NsfwControl>,
    root: String,
    force: bool,
    scope: Option<RunScope>,
) -> Result<(), String> {
    if control.running.swap(true, Ordering::SeqCst) {
        return Err("NSFW analysis is already running.".to_string());
    }
    let root_buf = match root_path(&root) {
        Ok(p) => p,
        Err(e) => {
            control.running.store(false, Ordering::SeqCst);
            return Err(e);
        }
    };
    control.cancel.store(false, Ordering::SeqCst);
    let app_handle = main_handle(&app);
    let scope = scope.unwrap_or_default();
    std::thread::spawn(move || run_nsfw_analysis(&app_handle, &root_buf, force, &scope));
    Ok(())
}

#[tauri::command]
fn cancel_nsfw_analysis(control: tauri::State<'_, NsfwControl>) -> Result<(), String> {
    if !control.running.load(Ordering::SeqCst) {
        return Err("No NSFW analysis is running.".to_string());
    }
    control.cancel.store(true, Ordering::SeqCst);
    Ok(())
}

#[tauri::command(async)]
fn set_nsfw_threshold(root: String, threshold: f32) -> Result<LibraryView, String> {
    let root_buf = root_path(&root)?;
    change_and_rescan(&root_buf, |config| {
        config.nsfw_score_threshold = Some(threshold.clamp(0.0, 1.0));
        reclassify_nsfw_categories(config);
        reclassify_text_categories(config);
        Ok(())
    })
}

#[tauri::command(async)]
fn set_suggestive_threshold(root: String, threshold: f32) -> Result<LibraryView, String> {
    let root_buf = root_path(&root)?;
    change_and_rescan(&root_buf, |config| {
        config.suggestive_score_threshold = Some(threshold.clamp(0.0, 1.0));
        reclassify_nsfw_categories(config);
        reclassify_text_categories(config);
        Ok(())
    })
}

fn validate_time_of_day(value: &str) -> Result<String, String> {
    let parts: Vec<&str> = value.split(':').collect();
    let [hour_str, minute_str] = parts[..] else {
        return Err("Time must be in HH:MM format.".to_string());
    };
    let hour: u32 = hour_str.parse().map_err(|_| "Invalid hour.".to_string())?;
    let minute: u32 = minute_str.parse().map_err(|_| "Invalid minute.".to_string())?;
    if hour > 23 || minute > 59 {
        return Err("Time must be between 00:00 and 23:59.".to_string());
    }
    Ok(format!("{hour:02}:{minute:02}"))
}

// Installs, updates, or removes the daily Windows Task Scheduler entry that reinvokes this same
// exe with `--headless-refresh`. The task is authoritative only for *when* the job fires — the
// job itself re-reads `auto_refresh_enabled` on every run and no-ops if it's off, so disabling the
// feature in Settings is always the final word even if the scheduled task somehow survives.
// The task is registered from XML so it can state outright that it must not wake a sleeping
// machine — see `auto_refresh_task_xml` for why that cannot be expressed any other way.
fn configure_scheduled_task(enabled: bool, time: &str) -> Result<(), String> {
    if !enabled {
        let _ = Command::new("schtasks")
            .args(["/Delete", "/F", "/TN", AUTO_REFRESH_TASK_NAME])
            .creation_flags(CREATE_NO_WINDOW)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
        return Ok(());
    }

    let exe = std::env::current_exe().map_err(|error| format!("Failed to resolve executable path: {error}"))?;
    let xml_path = std::env::temp_dir().join(format!("{AUTO_REFRESH_TASK_NAME}-{}.xml", std::process::id()));
    // schtasks /XML reads UTF-16LE with a BOM — the encoding `Export-ScheduledTask` emits. A
    // UTF-8 file is rejected outright as malformed.
    write_utf16le_bom(&xml_path, &auto_refresh_task_xml(&exe, time))
        .map_err(|error| format!("Failed to stage the scheduled task definition: {error}"))?;

    let status = Command::new("schtasks")
        .arg("/Create")
        .arg("/F")
        .arg("/TN")
        .arg(AUTO_REFRESH_TASK_NAME)
        .arg("/XML")
        .arg(&xml_path)
        .creation_flags(CREATE_NO_WINDOW)
        .status();
    let _ = fs::remove_file(&xml_path);

    let status = status.map_err(|error| format!("Failed to run schtasks: {error}"))?;
    if !status.success() {
        return Err("schtasks failed to create the scheduled task.".to_string());
    }
    Ok(())
}

// Escapes the five XML metacharacters. The task definition embeds a filesystem path and a
// `DOMAIN\user`, neither of which is guaranteed free of `&`.
fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

// Writes UTF-16LE with a byte-order mark, the only encoding `schtasks /XML` accepts.
fn write_utf16le_bom(path: &Path, contents: &str) -> io::Result<()> {
    let mut bytes = Vec::with_capacity(contents.len() * 2 + 2);
    bytes.extend_from_slice(&[0xFF, 0xFE]);
    for unit in contents.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    fs::write(path, bytes)
}

// The full task definition, registered through `/XML` rather than schtasks' flag form for one
// reason: the flag form has no way to express `<WakeToRun>`, so it can only ever *inherit* the
// default. That default is False (measured), but nothing in the code said so and nothing stopped
// it drifting. A nightly job is precisely the shape that tempts someone into arming a wake timer,
// so both power-relevant settings are asserted explicitly here instead of left implicit:
//
//   WakeToRun=false          — never bring the machine out of sleep to run this. The refresh is
//                              a convenience pass over a local image library; it is never worth
//                              spinning a sleeping desktop up at 04:00 for.
//   StartWhenAvailable=true  — the necessary other half. Because the task will not wake the
//                              machine, a desktop asleep at the scheduled time would otherwise
//                              skip the pass entirely and silently, every single night. This
//                              runs the missed pass once the user wakes the machine themselves.
//
// The trigger's StartBoundary is a fixed past date because a daily trigger only reads the
// time-of-day from it and rolls forward; registering it does not fire an immediate catch-up run.
fn auto_refresh_task_xml(exe: &Path, time: &str) -> String {
    let user = match (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) {
        (Ok(domain), Ok(name)) => format!("{domain}\\{name}"),
        (Err(_), Ok(name)) => name,
        _ => String::new(),
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.3" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>Image Categorizer nightly refresh. Never wakes the machine.</Description>
  </RegistrationInfo>
  <Principals>
    <Principal id="Author">
      <UserId>{user}</UserId>
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <RunOnlyIfIdle>false</RunOnlyIfIdle>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
    <UseUnifiedSchedulingEngine>true</UseUnifiedSchedulingEngine>
    <IdleSettings>
      <StopOnIdleEnd>false</StopOnIdleEnd>
      <RestartOnIdle>false</RestartOnIdle>
    </IdleSettings>
  </Settings>
  <Triggers>
    <CalendarTrigger>
      <StartBoundary>2020-01-01T{time}:00</StartBoundary>
      <Enabled>true</Enabled>
      <ScheduleByDay>
        <DaysInterval>1</DaysInterval>
      </ScheduleByDay>
    </CalendarTrigger>
  </Triggers>
  <Actions Context="Author">
    <Exec>
      <Command>{command}</Command>
      <Arguments>{arguments}</Arguments>
    </Exec>
  </Actions>
</Task>
"#,
        user = xml_escape(&user),
        time = time,
        command = xml_escape(&exe.to_string_lossy()),
        arguments = xml_escape(HEADLESS_REFRESH_ARG),
    )
}

/// What Windows knows about the scheduled task, as the Automation panel reports it.
///
/// `next_run` and `status` are Windows' own strings, kept verbatim. The alternative — computing
/// the next fire time from the configured `time` — would look tidier and be a different claim:
/// it would say when this app *thinks* the job is due, and stay confidently wrong about a task
/// that has been disabled, deleted, or moved in Task Scheduler. The point of this row is to report
/// the OS, so it reports the OS.
#[derive(Debug, Default, Clone)]
struct ScheduledTaskState {
    installed: bool,
    next_run: Option<String>,
    status: Option<String>,
}

/// Splits one `/FO CSV` row into its fields. Hand-rolled rather than pulling in a CSV crate: the
/// row is three quoted fields written by schtasks, and none of them can contain a quote — a task
/// name with one cannot be registered, and the other two are a formatted date and a status word.
fn split_csv_row(row: &str) -> Vec<String> {
    row.trim()
        .trim_matches('"')
        .split("\",\"")
        .map(|field| field.trim().to_string())
        .collect()
}

/// Blank and `N/A` both mean "nothing to report" — schtasks prints one or the other depending on
/// the field and the task's state, and neither is worth showing to somebody.
fn task_field(fields: &[String], index: usize) -> Option<String> {
    fields
        .get(index)
        .map(|field| field.trim())
        .filter(|field| !field.is_empty() && !field.eq_ignore_ascii_case("N/A"))
        .map(str::to_string)
}

fn scheduled_task_state() -> ScheduledTaskState {
    let Ok(output) = Command::new("schtasks")
        .args(["/Query", "/TN", AUTO_REFRESH_TASK_NAME, "/FO", "CSV", "/NH"])
        .creation_flags(CREATE_NO_WINDOW)
        .stderr(Stdio::null())
        .output()
    else {
        return ScheduledTaskState::default();
    };
    if !output.status.success() {
        return ScheduledTaskState::default();
    }
    // The task exists; anything below this point is presentation and may legitimately come back
    // empty (a locale that formats the date oddly, a Windows build that reorders the columns).
    let text = String::from_utf8_lossy(&output.stdout);
    let fields = text.lines().find(|line| !line.trim().is_empty()).map(split_csv_row).unwrap_or_default();
    ScheduledTaskState {
        installed: true,
        next_run: task_field(&fields, 1),
        status: task_field(&fields, 2),
    }
}

/// Starts the nightly job now, by launching this same exe with the flag the scheduled task uses.
///
/// Deliberately not `schtasks /Run`: that would only work while the task is installed, and the
/// thing being tested here is the *run*, not the trigger. The launched process publishes its state
/// file exactly as a 04:00 run does, so the banner and the panel pick it up within one poll.
#[tauri::command]
fn run_auto_refresh_now(app: AppHandle) -> Result<(), String> {
    if auto_run::read_live(&app).is_some() {
        return Err("An automatic run is already going.".to_string());
    }
    let settings = load_app_settings(&app);
    if !settings.auto_refresh_enabled {
        // The run itself re-reads this and exits immediately, which from here would look like a
        // launch that silently did nothing.
        return Err("Automatic runs are switched off. Turn them on first.".to_string());
    }
    if settings.auto_refresh_roots.is_empty() {
        return Err("No folders are picked for automatic runs.".to_string());
    }
    let exe = std::env::current_exe().map_err(|error| format!("Failed to resolve executable path: {error}"))?;
    Command::new(exe)
        .arg(HEADLESS_REFRESH_ARG)
        .creation_flags(CREATE_NO_WINDOW)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(|_| ())
        .map_err(|error| format!("Failed to start the run: {error}"))
}

fn auto_refresh_settings_view(app: &AppHandle) -> AutoRefreshSettingsView {
    let settings = load_app_settings(app);
    // Read before the struct literal moves `auto_refresh_roots` out of `settings`.
    let vision_minutes = vision_limit_minutes(&settings);
    let titles_minutes = title_limit_minutes(&settings);
    let task = scheduled_task_state();
    AutoRefreshSettingsView {
        enabled: settings.auto_refresh_enabled,
        time: settings.auto_refresh_time.unwrap_or_else(|| DEFAULT_AUTO_REFRESH_TIME.to_string()),
        roots: settings.auto_refresh_roots,
        run_nsfw: settings.auto_refresh_nsfw.unwrap_or(true),
        run_text_analysis: settings.auto_refresh_text_analysis.unwrap_or(true),
        run_text_extraction: settings.auto_refresh_text_extraction.unwrap_or(false),
        run_vision: settings.auto_refresh_vision.unwrap_or(false),
        vision_minutes,
        run_titles: settings.auto_refresh_titles.unwrap_or(true),
        titles_minutes,
        gpu_wait: settings.auto_refresh_gpu_wait.unwrap_or(true),
        low_priority: settings.auto_refresh_low_priority.unwrap_or(true),
        toast: settings.auto_refresh_toast.unwrap_or(true),
        task_installed: task.installed,
        task_next_run: task.next_run,
        task_status: task.status,
        last_run_at: settings.last_auto_refresh_at,
        last_run_summary: settings.last_auto_refresh_summary,
        last_run_no_work: settings.last_auto_refresh_no_work.unwrap_or(false),
    }
}

#[tauri::command]
fn get_auto_refresh_settings(app: AppHandle) -> AutoRefreshSettingsView {
    auto_refresh_settings_view(&app)
}

/// The nightly description pass's GPU budget, in minutes. `0` means "run the backlog down".
///
/// Unset reads as [`DEFAULT_VISION_LIMIT_MINUTES`] rather than as unlimited: an existing install
/// has no value here, and the whole reason this exists is that unlimited was the wrong default.
fn vision_limit_minutes(settings: &AppSettings) -> u32 {
    settings
        .auto_refresh_vision_minutes
        .unwrap_or(DEFAULT_VISION_LIMIT_MINUTES)
        .min(MAX_VISION_LIMIT_MINUTES)
}

/// The nightly title pass's budget, in minutes. `0` means "read the backlog down".
fn title_limit_minutes(settings: &AppSettings) -> u32 {
    settings
        .auto_refresh_titles_minutes
        .unwrap_or(DEFAULT_TITLE_LIMIT_MINUTES)
        .min(MAX_VISION_LIMIT_MINUTES)
}

/// What a nightly refresh running *in another process* is currently doing, or `None` when none is.
///
/// The GUI polls this — see `auto_run` for why a separate process cannot be observed any other way.
#[tauri::command]
fn get_auto_refresh_run(app: AppHandle) -> Option<auto_run::RunState> {
    auto_run::read_live(&app)
}

/// Asks a running nightly refresh to stop. Returns as soon as the request is recorded; the run
/// itself stops at its next per-image check, which the banner reflects as "Stopping…".
#[tauri::command]
fn cancel_auto_refresh_run(app: AppHandle) -> Result<(), String> {
    if auto_run::read_live(&app).is_none() {
        return Err("No automatic refresh is running.".to_string());
    }
    auto_run::request_cancel(&app)
}

#[tauri::command]
fn set_auto_refresh_settings(
    app: AppHandle,
    enabled: bool,
    time: String,
    roots: Vec<String>,
    run_nsfw: bool,
    run_text_analysis: bool,
    run_text_extraction: bool,
    run_vision: bool,
    vision_minutes: u32,
    run_titles: bool,
    titles_minutes: u32,
    gpu_wait: bool,
    low_priority: bool,
    toast: bool,
) -> Result<AutoRefreshSettingsView, String> {
    let time = validate_time_of_day(&time)?;
    if vision_minutes > MAX_VISION_LIMIT_MINUTES {
        return Err(format!(
            "The description time limit must be {MAX_VISION_LIMIT_MINUTES} minutes or less (0 = no limit)."
        ));
    }
    if titles_minutes > MAX_VISION_LIMIT_MINUTES {
        return Err(format!(
            "The title-reading time limit must be {MAX_VISION_LIMIT_MINUTES} minutes or less (0 = no limit)."
        ));
    }
    change_app_settings(&app, |settings| {
        settings.auto_refresh_enabled = enabled;
        settings.auto_refresh_time = Some(time.clone());
        settings.auto_refresh_roots = roots;
        settings.auto_refresh_nsfw = Some(run_nsfw);
        settings.auto_refresh_text_analysis = Some(run_text_analysis);
        settings.auto_refresh_text_extraction = Some(run_text_extraction);
        settings.auto_refresh_vision = Some(run_vision);
        settings.auto_refresh_vision_minutes = Some(vision_minutes);
        settings.auto_refresh_titles = Some(run_titles);
        settings.auto_refresh_titles_minutes = Some(titles_minutes);
        settings.auto_refresh_gpu_wait = Some(gpu_wait);
        settings.auto_refresh_low_priority = Some(low_priority);
        settings.auto_refresh_toast = Some(toast);
    })?;
    configure_scheduled_task(enabled, &time)?;
    Ok(auto_refresh_settings_view(&app))
}

// ============================================================================
// What the next scheduled run would have to do
//
// The Automation panel has to answer "is anything queued for tonight" without paying for a scan:
// `scan_and_reconcile` walks and re-hashes every file under a root — minutes on a 90k-image
// library — which is the right price for a run's first act and an absurd one for opening a tab.
//
// So the queue is measured off the sidecar records the last scan left behind: one JSON read per
// folder, no directory walk. That makes it a statement about the last scan rather than about the
// disk right now, and the panel says exactly that rather than implying the number is live — files
// added since are found by the run itself, and turn up here after it.
//
// It reuses the very `pending_*` selectors the passes use, by rebuilding a `LibraryView` out of
// records rather than counting fields by hand. A second copy of the "already done" rules is
// precisely how a queue readout starts quietly disagreeing with the pass it describes.
// ============================================================================

/// A `LibraryView` reconstructed from the sidecar alone — no walk, no hashing, no thumbnails.
///
/// Only three fields are load-bearing for the `pending_*` selectors (`hash`, `relative_path`,
/// `source_folder`); the rest ride along because the record already holds them. Two known
/// differences from a real scan, both stated in the UI rather than papered over here: files added
/// since the last scan are missing entirely, and duplicates count once (a scan sees two files
/// sharing a hash as two images, the sidecar holds one record).
fn library_view_from_records(root: &Path, config: &LibraryConfig) -> LibraryView {
    let mut folder_counts: HashMap<String, usize> = HashMap::new();
    let mut images = Vec::with_capacity(config.images.len());
    let ratings = content_ratings(config);
    let marked = marked_images(root);
    for (hash, record) in &config.images {
        if record.last_known_path.is_empty() {
            continue;
        }
        let source_folder = record_source_folder(&record.last_known_path).to_string();
        *folder_counts.entry(source_folder.clone()).or_insert(0) += 1;
        images.push(ImageView {
            hash: hash.clone(),
            path: root.join(&record.last_known_path).to_string_lossy().to_string(),
            thumbnail_path: None,
            relative_path: record.last_known_path.clone(),
            name: record
                .last_known_path
                .rsplit('/')
                .next()
                .unwrap_or(&record.last_known_path)
                .to_string(),
            source_folder,
            size: record.size.unwrap_or(0),
            modified_ms: record.modified_ms.unwrap_or(0),
            category: record.category.clone(),
            classified_by: record.classified_by.clone(),
            classified_at: record.classified_at.clone(),
            ocr_word_count: record.ocr_word_count,
            ocr_text_area_ratio: record.ocr_text_area_ratio,
            ocr_text_chars: record.ocr_text_chars,
            nsfw_score: record.nsfw_score,
            nsfw_labels: record.nsfw_labels.clone(),
            suggestive_score: suggestive_score(record),
            video_title: record.video_title.clone().filter(|title| !title.is_empty()),
            vision_desc_chars: record.vision_desc_chars,
            rating: ratings.get(hash).map(|rated| rated.rating),
            // Only counted by, never shown.
            kind: None,
            level: None,
            title: None,
            mark: marked.get(hash).cloned(),
            private: None,
            money: None,
        });
    }

    let mut source_folders: Vec<SourceFolderView> = folder_counts
        .into_iter()
        .map(|(name, image_count)| SourceFolderView {
            relative_path: if name == ROOT_SOURCE_FOLDER { ".".to_string() } else { name.clone() },
            image_count,
            included_in_analysis: !config.excluded_analysis_folders.iter().any(|excluded| excluded == &name),
            name,
            is_manual: false,
        })
        .collect();
    source_folders.sort_by(|a, b| a.name.to_lowercase().cmp(&b.name.to_lowercase()));

    let (ocr_word_threshold, ocr_area_threshold) = ocr_thresholds(config);
    let mut view = LibraryView {
        root: root.to_string_lossy().to_string(),
        source_pattern_preset: config.source_pattern_preset.clone(),
        source_pattern_regex: config.source_pattern_regex.clone(),
        ocr_word_threshold,
        ocr_area_threshold,
        nsfw_score_threshold: nsfw_threshold(config),
        suggestive_score_threshold: suggestive_threshold(config),
        ratings_in_use: config.ratings_in_use,
        types: Vec::new(),
        source_folders,
        categories: Vec::new(),
        unclassified_count: 0,
        images,
        pending: PendingAnalysis::default(),
    };
    view.pending = pending_analysis(&view, config, load_chunk_plan(root).as_ref());
    view
}

/// How many images at least one of `bits`'s passes still has work on — a UNION, read out of the
/// mask table the same way the toolbar's readout reads it. Summing per-pass totals instead would
/// count an image that is new to both Explicit and Text twice.
fn pending_for_passes(pending: &PendingAnalysis, bits: usize) -> usize {
    if bits == 0 {
        return 0;
    }
    pending
        .by_pass_mask
        .iter()
        .enumerate()
        .filter(|(mask, _)| mask & bits != 0)
        .map(|(_, count)| *count)
        .sum()
}

/// The passes a scheduled run is currently configured to perform, as a `PASS_BIT_*` mask.
///
/// Video Dedup (the title pass) was left out of the nightly job until 2026-10, on the grounds that
/// the chunk plan is an interactive decision about which frames are worth describing. What that
/// cost: nothing read a title unattended, so 22,571 frames went unread from mid-August and every
/// one of them was offered to the description pass as if it were a lone image. The plan rebuild a
/// pass ends with is NOT forced — frozen selections carry over and only new groups are sampled —
/// so running it nightly adds groups without reshuffling any reviewed one.
fn scheduled_pass_bits(settings: &AppSettings) -> usize {
    let mut bits = 0;
    if settings.auto_refresh_nsfw.unwrap_or(true) {
        bits |= PASS_BIT_NSFW;
    }
    if settings.auto_refresh_titles.unwrap_or(true) {
        bits |= PASS_BIT_CHUNK;
    }
    if settings.auto_refresh_text_analysis.unwrap_or(true) {
        bits |= PASS_BIT_TEXT;
    }
    if settings.auto_refresh_text_extraction.unwrap_or(false) {
        bits |= PASS_BIT_OCR;
    }
    if settings.auto_refresh_vision.unwrap_or(false) {
        bits |= PASS_BIT_VISION;
    }
    bits
}

/// The pass keys, in queue order, for a mask — the same strings the frontend keys its per-pass
/// labels and `ANALYSIS_PASS_BIT` table by.
fn pass_keys(bits: usize) -> Vec<String> {
    [
        (PASS_BIT_NSFW, "nsfw"),
        (PASS_BIT_TEXT, "text"),
        (PASS_BIT_CHUNK, "chunk"),
        (PASS_BIT_OCR, "ocr"),
        (PASS_BIT_VISION, "vision"),
    ]
    .into_iter()
    .filter(|(bit, _)| bits & bit != 0)
    .map(|(_, key)| key.to_string())
    .collect()
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AutoRunQueueFolder {
    root: String,
    /// The folder is still on disk. A missing one is skipped by the run rather than failing it, so
    /// it is reported here instead of being silently dropped from the total.
    exists: bool,
    /// A sidecar exists, i.e. this folder has been scanned at least once. Without one nothing is
    /// known about it and no count here means anything.
    scanned: bool,
    known_images: usize,
    /// When the sidecar was last written — the moment these counts were true.
    counted_at_ms: Option<u64>,
    pending: PendingAnalysis,
    /// The union over the passes the job is set to run: this folder's share of tonight's work.
    scheduled_pending: usize,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct AutoRunQueue {
    enabled: bool,
    scheduled_passes: Vec<String>,
    folders: Vec<AutoRunQueueFolder>,
    scheduled_pending: usize,
    /// Every configured folder has been scanned and none of them has outstanding work for the
    /// passes the job is set to run.
    ///
    /// Deliberately false when a folder has never been scanned, and when no folder or no pass is
    /// configured at all: "nothing to do" is a claim about work that was counted, and an empty
    /// configuration is a different thing entirely — one the panel says in its own words.
    nothing_to_do: bool,
}

/// What tonight's run would find waiting for it, counted off the last scan of each folder.
#[tauri::command(async)]
fn get_auto_refresh_queue(app: AppHandle) -> AutoRunQueue {
    let settings = load_app_settings(&app);
    let bits = scheduled_pass_bits(&settings);
    let mut folders = Vec::new();
    let mut total = 0usize;

    for root in &settings.auto_refresh_roots {
        let path = PathBuf::from(root);
        let exists = path.is_dir();
        let sidecar = sidecar_path(&path);
        let scanned = sidecar.is_file();
        let counted_at_ms = fs::metadata(&sidecar)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|since| since.as_millis() as u64);

        let (pending, known_images) = if exists && scanned {
            let config = load_library_config(&path);
            let view = library_view_from_records(&path, &config);
            let known = view.images.len();
            (view.pending, known)
        } else {
            (PendingAnalysis::default(), 0)
        };

        let scheduled_pending = pending_for_passes(&pending, bits);
        total += scheduled_pending;
        folders.push(AutoRunQueueFolder {
            root: root.clone(),
            exists,
            scanned,
            known_images,
            counted_at_ms,
            pending,
            scheduled_pending,
        });
    }

    let counted_every_folder = !folders.is_empty() && folders.iter().all(|folder| !folder.exists || folder.scanned);
    AutoRunQueue {
        enabled: settings.auto_refresh_enabled,
        scheduled_passes: pass_keys(bits),
        scheduled_pending: total,
        nothing_to_do: bits != 0 && counted_every_folder && total == 0,
        folders,
    }
}

// Lowers the whole process to below-normal OS scheduling priority so a nightly backlog yields
// CPU to anything running in the foreground (a game, encoding, etc.) instead of competing for it.
fn lower_process_priority() {
    unsafe {
        let _ = SetPriorityClass(GetCurrentProcess(), BELOW_NORMAL_PRIORITY_CLASS);
    }
}

// Caps the rayon global pool at half the logical cores (rather than the all-cores default) so the
// thumbnail pass can't fully saturate the machine during a background refresh.
fn capped_thread_count() -> usize {
    let available = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(4);
    (available / 2).max(1)
}

// Entry point for `--headless-refresh`, run from `setup()` on its own thread while the (windowless)
// event loop runs on the main thread to keep the tray icon's Cancel menu responsive. Sequentially
// reconciles + analyzes every opted-in root, honouring the same per-pass toggles as the GUI's
// "Analyze New" controls, then persists a summary and exits the process.
/// Sets every pass's cancel flag. The passes each poll their own control between items, so this is
/// all a stop consists of — whether it came from the tray menu or from the GUI's Stop button.
fn cancel_all_passes(app: &AppHandle) {
    app.state::<NsfwControl>().cancel.store(true, Ordering::SeqCst);
    app.state::<AnalysisControl>().cancel.store(true, Ordering::SeqCst);
    app.state::<OcrTextControl>().cancel.store(true, Ordering::SeqCst);
    app.state::<ChunkControl>().cancel.store(true, Ordering::SeqCst);
    app.state::<VisionControl>().cancel.store(true, Ordering::SeqCst);
}

/// Clears the way for one pass of the run, unless the run has been asked to stop. The supervisor marks the run
/// and raises the passes' flags under this same lock, so no Stop is wiped by the next pass starting.
fn begin_pass(shared: &Arc<Mutex<auto_run::RunState>>, running: &AtomicBool, cancel: &AtomicBool) -> bool {
    let Ok(state) = shared.lock() else { return false };
    if state.cancel_requested {
        return false;
    }
    running.store(true, Ordering::SeqCst);
    cancel.store(false, Ordering::SeqCst);
    true
}

fn stop_requested(shared: &Arc<Mutex<auto_run::RunState>>) -> bool {
    shared.lock().map_or(true, |state| state.cancel_requested)
}

/// Publishes the run's state once a second, and is the one place that acts on the two things that
/// can stop it from outside the passes themselves: a stop requested by the GUI, and the vision
/// pass's time limit.
///
/// Both live here rather than inside the pass loops for the same reason — the loops already check
/// `control.cancel` between items, so driving them through that flag needs no new checks in any hot
/// path and works identically for every pass. It also means the heartbeat keeps beating during a
/// long `scan_and_reconcile` (minutes on a 90k-image root) that reports no progress of its own,
/// which is what stops the GUI from calling a working run stale.
fn spawn_run_supervisor(app: &AppHandle, shared: &Arc<Mutex<auto_run::RunState>>) {
    let app = main_handle(app);
    let shared = Arc::clone(shared);
    let works = work_window::started_this_run();
    // The run's own limit, as armed and as moved along by pauses. `vision_deadline_ms` is what is
    // in force: this, or the working window's end.
    let mut own_deadline: Option<u64> = None;
    std::thread::spawn(move || loop {
        // Asked without the lock: it is a request, if a short one.
        let window = work_window::ask();
        {
            // Held across the whole body, including the publish: `run_headless_refresh` sets
            // `finished` under this same lock, so once it has, no further publish can start and the
            // file it then deletes stays deleted.
            let Ok(mut state) = shared.lock() else { return };
            if state.finished {
                return;
            }
            let since_last = auto_run::now_ms().saturating_sub(state.heartbeat_ms);
            state.heartbeat_ms = auto_run::now_ms();
            if state.vision_deadline_ms > 0 {
                let own = own_deadline.get_or_insert(state.vision_deadline_ms);
                if app.state::<VisionControl>().paused.load(Ordering::SeqCst) {
                    *own += since_last;
                }
                state.vision_deadline_ms =
                    work_window::deadline(*own, state.vision_deadline_ms, works, window, auto_run::now_ms());
            } else if works && window.is_some_and(|w| !w.active) && !state.cancel_requested {
                // The window closed before the descriptions began.
                state.cancel_requested = true;
                state.window_closed = true;
                state.label = "Stopping — the working window has closed".to_string();
                cancel_all_passes(&app);
            }

            if !state.cancel_requested && auto_run::cancel_requested(&app) {
                state.cancel_requested = true;
                state.label = "Stopping…".to_string();
                cancel_all_passes(&app);
            }

            // The title pass's budget — same mechanism as the GPU one below. Fired whatever phase
            // the run is in: a deadline that passes during another folder's Text pass is still
            // spent, and `title_budget_spent` keeps the next folder's title pass from starting.
            let deadline = state.title_deadline_ms;
            if deadline > 0 && !state.hit_title_limit && auto_run::now_ms() >= deadline {
                state.hit_title_limit = true;
                let control = app.state::<ChunkControl>();
                control.hit_time_limit.store(true, Ordering::SeqCst);
                control.cancel.store(true, Ordering::SeqCst);
                if state.phase == "titles" {
                    state.label = "Stopping titles — reached the time limit".to_string();
                }
            }

            // The GPU budget. `vision_deadline_ms` is only set once descriptions are actually
            // flowing, so the hours the GPU gate may spend waiting for a free card are not charged
            // against it.
            let deadline = state.vision_deadline_ms;
            if deadline > 0 && !state.hit_time_limit && auto_run::now_ms() >= deadline {
                state.hit_time_limit = true;
                state.label = "Stopping — reached the time limit".to_string();
                let control = app.state::<VisionControl>();
                control.hit_time_limit.store(true, Ordering::SeqCst);
                control.cancel.store(true, Ordering::SeqCst);
            }

            auto_run::publish(&app, &state);
        }
        std::thread::sleep(Duration::from_secs(1));
    });
}

/// Mirrors each pass's progress events into the shared run state.
///
/// The passes already emit exactly this, once per item, for the GUI's status line. In a headless
/// run there is no window to receive it — but `app.emit` also reaches Rust listeners in the same
/// process, so subscribing here picks up every pass's progress without touching a single pass.
fn install_progress_mirror(app: &AppHandle, shared: &Arc<Mutex<auto_run::RunState>>) {
    for event_name in [
        "nsfw-analysis-progress",
        "text-analysis-progress",
        "text-extraction-progress",
        "chunk-scan-progress",
        "vision-analysis-progress",
    ] {
        let shared = Arc::clone(shared);
        app.listen(event_name, move |event| {
            let Ok(progress) = serde_json::from_str::<TextAnalysisProgress>(event.payload()) else {
                return;
            };
            let Ok(mut state) = shared.lock() else { return };
            state.processed = progress.processed;
            state.total = progress.total;
            state.current_name = Some(progress.current_name);
        });
    }
}

/// Records which pass is running now, so the banner names it rather than showing a bare count.
fn set_run_phase(shared: &Arc<Mutex<auto_run::RunState>>, phase: &str, label: &str) {
    let Ok(mut state) = shared.lock() else { return };
    state.phase = phase.to_string();
    state.label = label.to_string();
    // Stale counts from the pass that just ended would otherwise show against the new pass's name
    // until its first progress event lands.
    state.processed = 0;
    state.total = 0;
    state.current_name = None;
}

/// Starts the title pass's clock, once per run — the first folder's pass arms it and later
/// folders' passes draw down the same budget. `0` minutes = no limit, nothing armed.
fn arm_title_deadline(shared: &Arc<Mutex<auto_run::RunState>>, minutes: u32) {
    let Ok(mut state) = shared.lock() else { return };
    if minutes > 0 && state.title_deadline_ms == 0 {
        state.title_deadline_ms = auto_run::now_ms() + u64::from(minutes) * 60_000;
        state.title_limit_minutes = minutes;
    }
}

fn title_budget_spent(shared: &Arc<Mutex<auto_run::RunState>>) -> bool {
    shared
        .lock()
        .map(|state| state.hit_title_limit || (state.title_deadline_ms > 0 && auto_run::now_ms() >= state.title_deadline_ms))
        .unwrap_or(false)
}

fn set_run_root(shared: &Arc<Mutex<auto_run::RunState>>, root: &str, index: usize, total: usize) {
    let Ok(mut state) = shared.lock() else { return };
    state.root = Some(root.to_string());
    state.root_index = index;
    state.root_total = total;
}

/// Which passes a scheduled run is set to perform. A struct rather than five positional bools: two
/// adjacent `bool` arguments swapped at a call site compile fine and silently skip a pass.
#[derive(Debug, Clone, Copy, Default)]
struct ScheduledPasses {
    nsfw: bool,
    text: bool,
    titles: bool,
    ocr: bool,
    vision: bool,
}

impl ScheduledPasses {
    fn from_settings(settings: &AppSettings) -> Self {
        Self {
            nsfw: settings.auto_refresh_nsfw.unwrap_or(true),
            text: settings.auto_refresh_text_analysis.unwrap_or(true),
            titles: settings.auto_refresh_titles.unwrap_or(true),
            ocr: settings.auto_refresh_text_extraction.unwrap_or(false),
            vision: settings.auto_refresh_vision.unwrap_or(false),
        }
    }
}

/// A run's outstanding work per pass, accumulated one folder at a time off the scan each folder
/// gets anyway.
#[derive(Debug, Default, Clone, Copy)]
struct PassQueue {
    /// Images inside an included folder and an included category — the pool the passes draw from.
    /// Only ever used to say how much was already up to date in a run that had nothing to do.
    eligible: usize,
    nsfw: usize,
    text: usize,
    titles: usize,
    ocr: usize,
    vision: usize,
    /// Described images that have no type yet.
    unsorted: usize,
}

impl PassQueue {
    fn add(&mut self, pending: &PendingAnalysis) {
        self.eligible += pending.eligible_images;
        self.nsfw += pending_for_passes(pending, PASS_BIT_NSFW);
        self.text += pending_for_passes(pending, PASS_BIT_TEXT);
        self.titles += pending_for_passes(pending, PASS_BIT_CHUNK);
        self.ocr += pending_for_passes(pending, PASS_BIT_OCR);
        self.vision += pending_for_passes(pending, PASS_BIT_VISION);
    }

    /// Whether this run has anything at all to do. A plain sum rather than a union of the mask
    /// table, because the only question ever asked of it is whether it is zero — and for that the
    /// two agree exactly.
    fn has_work(&self, passes: ScheduledPasses) -> bool {
        (passes.nsfw && self.nsfw > 0)
            || (passes.text && self.text > 0)
            || (passes.titles && self.titles > 0)
            || (passes.ocr && self.ocr > 0)
            || (passes.vision && self.vision + self.unsorted > 0)
    }
}

/// Keeps how a run went, for the Automation panel.
fn save_run_summary(app: &AppHandle, summary: String, no_work: bool) {
    let saved = change_app_settings(app, |settings| {
        settings.last_auto_refresh_at = Some(now_iso());
        settings.last_auto_refresh_summary = Some(summary);
        settings.last_auto_refresh_no_work = Some(no_work);
    });
    if let Err(error) = saved {
        eprintln!("{error}");
    }
}

/// A run that ends with the working window was not cancelled by anybody.
fn stopped_summary(window_closed: bool, folders_done: usize, total: usize) -> String {
    let folders = plural(total, "folder", "folders");
    if window_closed {
        format!("Stopped when the working window closed, after {folders_done} of {folders}; the rest is left for the next run.")
    } else {
        format!("Cancelled after {folders_done} of {folders}.")
    }
}

/// The first sentence of a message, with its full stop. A pass's own error runs to several, and the first says
/// what happened.
fn first_sentence(message: &str) -> String {
    let first = message.trim().split_inclusive(". ").next().unwrap_or_default().trim_end();
    if first.ends_with(['.', '!', '?']) { first.to_string() } else { format!("{first}.") }
}

fn run_headless_refresh(app: &AppHandle) {
    let settings = load_app_settings(app);

    if auto_run::read_live(app).is_some() {
        eprintln!("A run is already going; exiting.");
        app.exit(0);
        return;
    }
    if let Some(error) = &settings.unreadable {
        // Not "switched off": the defaults say that, and they are all there is.
        let body = format!("The nightly refresh did not run: its settings file cannot be read ({error}).");
        eprintln!("{body}");
        let _ = app.notification().builder().title("Image Categorizer").body(body).show();
        app.exit(1);
        return;
    }
    if !settings.auto_refresh_enabled {
        eprintln!("Auto-refresh is disabled in settings; exiting.");
        app.exit(0);
        return;
    }

    let (roots, missing): (Vec<String>, Vec<String>) =
        settings.auto_refresh_roots.iter().cloned().partition(|root| Path::new(root).is_dir());
    // What went wrong, for the summary: a run that says "Completed 1 folder." over a failed one is believed.
    let mut problems: Vec<String> = missing.iter().map(|root| format!("{root} was not found.")).collect();
    if roots.is_empty() {
        eprintln!("No auto-refresh folders to work on; exiting.");
        if !problems.is_empty() {
            save_run_summary(app, format!("Nothing was done. {}", problems.join(" ")), false);
        }
        app.exit(0);
        return;
    }

    if settings.auto_refresh_low_priority.unwrap_or(true) {
        lower_process_priority();
    }
    let _ = rayon::ThreadPoolBuilder::new().num_threads(capped_thread_count()).build_global();

    // A stop asked for while nothing was running — or one written just as the previous run exited —
    // must not cancel tonight's job before it starts.
    auto_run::clear_cancel(app);
    let shared = Arc::new(Mutex::new(auto_run::RunState {
        pid: std::process::id(),
        started_at: now_iso(),
        started_ms: auto_run::now_ms(),
        heartbeat_ms: auto_run::now_ms(),
        phase: "starting".to_string(),
        label: "Starting the nightly refresh".to_string(),
        root_total: roots.len(),
        vision_limit_minutes: vision_limit_minutes(&settings),
        ..auto_run::RunState::default()
    }));
    install_progress_mirror(app, &shared);
    spawn_run_supervisor(app, &shared);

    let show_toast = settings.auto_refresh_toast.unwrap_or(true);
    if show_toast {
        let _ = app
            .notification()
            .builder()
            .title("Image Categorizer")
            .body(format!(
                "Nightly refresh starting for {} folder{}. Right-click the tray icon to cancel.",
                roots.len(),
                if roots.len() == 1 { "" } else { "s" }
            ))
            .show();
    }

    let passes = ScheduledPasses::from_settings(&settings);
    let run_nsfw = passes.nsfw;
    let run_text_analysis_pass = passes.text;
    let run_title_pass = passes.titles;
    let run_text_extraction_pass = passes.ocr;
    let run_vision_pass = passes.vision;
    let titles_minutes = title_limit_minutes(&settings);
    // Set once the title budget ran out, by the supervisor mid-pass or found spent before a later
    // folder's pass: what is left is the next night's, and the summary says so.
    let mut titles_stopped_at_limit = false;

    let total_roots = roots.len();
    let mut folders_done = 0usize;
    let mut cancelled = false;
    // What each pass actually had to do, summed over every folder. Two things ride on this: passes
    // with an empty queue are skipped outright (each one otherwise opens with a full
    // `scan_and_reconcile` of its own, which on a large root is minutes spent to discover there is
    // nothing to read), and a run that found nothing anywhere says so instead of reporting a
    // folder count that reads identically to a night of real work.
    let mut queued = PassQueue::default();

    for (root_index, root) in roots.iter().enumerate() {
        let root_buf = PathBuf::from(root);
        set_run_root(&shared, root, root_index + 1, total_roots);
        set_run_phase(&shared, "scanning", "Scanning for new images");
        // The scan is the one thing that always runs: it is what discovers the files the counts
        // below are about. Its view is kept rather than dropped, which is what makes those counts
        // free — every pass would otherwise re-scan to derive the same answer.
        //
        // Cancellable through the state the supervisor already writes: no pass is running yet, so
        // the per-pass flags it sets on a Stop say nothing here, and on a large root this scan is
        // minutes of a run that has been asked to end.
        let scan_cancelled = {
            let shared = Arc::clone(&shared);
            move || stop_requested(&shared)
        };
        // Only a run over several folders has to say which one.
        let mut went_wrong = |what: &str, error: &str| {
            let which = if total_roots > 1 { format!("{}: ", path_name(&root_buf)) } else { String::new() };
            problems.push(format!("{which}{what} failed: {}", first_sentence(error)));
        };
        let view = match scan_and_reconcile_cancellable(&root_buf, &scan_cancelled) {
            Ok(Some(view)) => view,
            Ok(None) => {
                cancelled = true;
                break;
            }
            Err(error) => {
                went_wrong("The scan", &error);
                continue;
            }
        };
        queued.add(&view.pending);
        if run_vision_pass && sorting_in_use(&root_buf) {
            let wanted = images_by_age(&load_library_config(&root_buf));
            queued.unsorted += sorting::waiting(&root_buf, &wanted).unwrap_or(0);
        }

        if run_nsfw && pending_for_passes(&view.pending, PASS_BIT_NSFW) > 0 {
            let control = app.state::<NsfwControl>();
            if begin_pass(&shared, &control.running, &control.cancel) {
                set_run_phase(&shared, "explicit", "Explicit content analysis");
                if let Some(error) = run_nsfw_analysis(app, &root_buf, false, &RunScope::default()) {
                    went_wrong("Explicit analysis", &error);
                }
            }
            cancelled = control.cancel.load(Ordering::SeqCst) || stop_requested(&shared);
        }
        // Counted before the Explicit pass ran, so this can only over-state: scoring removes
        // images from the text queue (an explicit image is already classified) and never adds
        // any. Over-stating costs a pass that finds nothing; under-stating would skip real work.
        if run_text_analysis_pass && !cancelled && pending_for_passes(&view.pending, PASS_BIT_TEXT) > 0 {
            let control = app.state::<AnalysisControl>();
            if begin_pass(&shared, &control.running, &control.cancel) {
                set_run_phase(&shared, "text", "Text analysis");
                if let Some(error) = run_text_analysis(app, &root_buf, false, &RunScope::default()) {
                    went_wrong("Text analysis", &error);
                }
            }
            cancelled = control.cancel.load(Ordering::SeqCst) || stop_requested(&shared);
        }
        // After Text, because the K-pop category only ever takes what would be Low Text, so a frame
        // needs its word count before its title can move it. One budget for the whole run, armed
        // when the first folder's pass starts; a later folder whose turn comes after it ran out
        // is left for the next night rather than started and stopped at once.
        if run_title_pass
            && !cancelled
            && !titles_stopped_at_limit
            && pending_for_passes(&view.pending, PASS_BIT_CHUNK) > 0
        {
            if title_budget_spent(&shared) {
                titles_stopped_at_limit = true;
            } else {
                arm_title_deadline(&shared, titles_minutes);
                let control = app.state::<ChunkControl>();
                // Asked again behind `begin_pass`: a limit that ran out just before it had its flag cleared there.
                let begun = begin_pass(&shared, &control.running, &control.cancel) && !title_budget_spent(&shared);
                if begun {
                    set_run_phase(&shared, "titles", "Reading video titles");
                    if let Some(error) = run_chunk_scan(app, &root_buf, false, &RunScope::default()) {
                        went_wrong("Reading video titles", &error);
                    }
                }
                if control.hit_time_limit.load(Ordering::SeqCst) || (!begun && title_budget_spent(&shared)) {
                    titles_stopped_at_limit = true;
                } else if control.cancel.load(Ordering::SeqCst) {
                    cancelled = true;
                }
                cancelled |= stop_requested(&shared);
            }
        }
        if run_text_extraction_pass && !cancelled && pending_for_passes(&view.pending, PASS_BIT_OCR) > 0 {
            let control = app.state::<OcrTextControl>();
            if begin_pass(&shared, &control.running, &control.cancel) {
                set_run_phase(&shared, "ocr", "Extracting OCR text");
                // Unscoped, as the nightly job always has been: it is the "keep everything current"
                // pass, not the search index's own top-up.
                if let Some(error) = run_text_extraction(app, &root_buf, false, false, &RunScope::default()) {
                    went_wrong("Text extraction", &error);
                }
            }
            cancelled = control.cancel.load(Ordering::SeqCst) || stop_requested(&shared);
        }

        cancelled |= stop_requested(&shared);
        folders_done += 1;
        if cancelled {
            break;
        }
    }

    // The vision pass is deliberately a second phase over the same roots rather than another step
    // inside the loop above, for two reasons. The GPU gate must be consulted exactly once — after
    // the first batch of descriptions starts, *this* process is what is pinning the card, so a
    // re-check per root would see a busy GPU and stall a run that is working (see `gpu_gate`). And
    // descriptions depend on NSFW scores: `pending_vision` skips anything not yet scored, so
    // finishing the scoring for every root first is what stops the last root's images being passed
    // over as "not yet Explicit-analyzed".
    let window_closed = || shared.lock().is_ok_and(|state| state.window_closed);
    let vision_note = if !run_vision_pass || cancelled {
        None
    } else if queued.vision + queued.unsorted == 0 {
        // Nothing to describe, and nothing tonight's Explicit pass could unlock. Skipping the gate
        // here is the payoff for keeping each scan's counts: the gate is a wait of up to four hours
        // for a card this run would then not have used, and until now it was taken unconditionally
        // because answering "is there work?" meant a second scan of every root. The scan that
        // already happened answers it for free.
        Some("Nothing to describe.".to_string())
    } else {
        let mut tally = VisionTally::default();
        let outcome = run_headless_vision(app, &settings, &roots, &shared, &mut tally);
        let skipped = matches!(
            outcome,
            HeadlessVisionOutcome::SkippedGpuBusy | HeadlessVisionOutcome::SkippedBraked(_)
        );
        let mut note = match outcome {
            HeadlessVisionOutcome::Ran => "Descriptions run.".to_string(),
            HeadlessVisionOutcome::Cancelled => {
                cancelled = true;
                if window_closed() { "The descriptions had not begun." } else { "Descriptions cancelled." }.to_string()
            }
            HeadlessVisionOutcome::HitTimeLimit if work_window::started_this_run() => {
                "Descriptions stopped when the working window closed; the rest is left for the next run.".to_string()
            }
            HeadlessVisionOutcome::HitTimeLimit => format!(
                "Descriptions stopped at the {}-minute limit; the rest is left for the next run.",
                vision_limit_minutes(&settings)
            ),
            HeadlessVisionOutcome::SkippedGpuBusy => "Descriptions skipped — the GPU stayed busy.".to_string(),
            HeadlessVisionOutcome::SkippedBraked(brake) => format!("Descriptions skipped — {}", brake.message),
        };
        // How the pass ended is only half of it. A night that stopped at its limit after 40 crashes
        // and a night that described 1,200 images cleanly both used to read "stopped at the
        // 120-minute limit". A skip before anything ran has nothing to count, so it adds nothing;
        // a brake between roots can come after real work, which it does report.
        if !((skipped || window_closed()) && tally.is_empty()) {
            note.push(' ');
            note.push_str(&tally.sentence());
        }
        Some(note)
    };

    let no_work = !cancelled && problems.is_empty() && !queued.has_work(passes);

    let mut summary = if cancelled {
        stopped_summary(window_closed(), folders_done, total_roots)
    } else if no_work {
        // The acknowledgement a run with an empty queue owes. "Completed 1 folder." is what a night
        // that described a thousand images says too, so a schedule that has had nothing to do for
        // weeks reads exactly like one that is working — this is the line that tells them apart.
        // The scan still happened; that is what makes the claim worth anything.
        format!(
            "Nothing to process — all {} eligible image{} across {folders_done} folder{} are up to date.",
            queued.eligible,
            if queued.eligible == 1 { "" } else { "s" },
            if folders_done == 1 { "" } else { "s" }
        )
    } else {
        format!("Completed {folders_done} folder{}.", if folders_done == 1 { "" } else { "s" })
    };
    if titles_stopped_at_limit && !cancelled {
        summary.push_str(&format!(
            " Video titles stopped at the {titles_minutes}-minute limit; the rest is left for the next run."
        ));
    }
    // Redundant next to the sentence above, which already covers every pass including this one.
    if let Some(note) = vision_note.filter(|_| !no_work) {
        summary.push(' ');
        summary.push_str(&note);
    }

    for problem in &problems {
        summary.push(' ');
        summary.push_str(problem);
    }
    save_run_summary(app, summary.clone(), no_work);

    // Stop the supervisor before removing the file, or its next tick would republish a run that has
    // ended and leave the GUI showing a banner for it until the staleness window expired. Setting
    // this under the lock is what makes the ordering hold — see `spawn_run_supervisor`.
    if let Ok(mut state) = shared.lock() {
        state.finished = true;
    }
    auto_run::clear(app);
    auto_run::clear_cancel(app);

    if show_toast {
        let _ = app
            .notification()
            .builder()
            .title("Image Categorizer")
            .body(format!("Nightly refresh: {summary}"))
            .show();
    }

    app.exit(0);
}

enum HeadlessVisionOutcome {
    Ran,
    Cancelled,
    /// The pass used up its GPU budget with work still pending. Distinct from `Cancelled` because
    /// nobody asked for it and nothing is wrong — it is the normal end of a nightly slice.
    HitTimeLimit,
    /// The GPU never freed up inside the gate's budget, so the descriptions were left for the next
    /// run rather than forced onto a card somebody else is using.
    SkippedGpuBusy,
    /// `local-llm-control` is holding a brake, so local model work is being stopped machine-wide.
    /// Distinct from `SkippedGpuBusy` in the way that matters to whoever reads the summary: the
    /// card is not busy, somebody deliberately closed it, and the run standing down is the
    /// intended outcome rather than a missed slot.
    SkippedBraked(llm_brake::Held),
}

/// Whether the vision model still has to be loaded onto the card.
///
/// This is the input that keeps the GPU gate from deadlocking against itself: a resident 26B model
/// leaves far less free VRAM than loading one needs, so requiring load-sized headroom when nothing
/// needs loading would block forever (see `gpu_gate`).
///
/// `Unknown` counts as "needs loading" — the conservative direction. Being wrong that way costs a
/// wait; being wrong the other way starts a load that does not fit and runs ~10x slower off system
/// RAM. An endpoint that is not LM Studio always answers `Unknown` (only its native `/api/v0/models`
/// reports residency), which is the same situation as a server that is simply down: the pass would
/// fail anyway.
fn vision_model_needs_loading(settings: &AppSettings) -> bool {
    let Some(models_url) = vision_rest_models_url(settings) else {
        return true;
    };
    let api_key = vision_api_key(settings);
    vision::model_state(
        &vision::build_probe_agent(),
        &models_url,
        &vision_model(settings),
        api_key.as_deref(),
    ) != vision::ModelState::Loaded
}

/// Sorts what tonight described once the descriptions have used up their time: about a minute for every eight
/// of describing, and never more than a quarter of it. Not in a run that ends with the working window; the
/// next one starts with what is left.
fn sort_after_the_limit(app: &AppHandle, roots: &[String], shared: &Arc<Mutex<auto_run::RunState>>, limit_minutes: u32, tally: &mut VisionTally) {
    if work_window::started_this_run() {
        return;
    }
    let asked_to_stop = || shared.lock().map_or(true, |state| state.cancel_requested);
    let ends = auto_run::now_ms() + u64::from((limit_minutes / 4).max(5)) * 60_000;
    // Set by the time limit, which has done its work.
    app.state::<VisionControl>().cancel.store(false, Ordering::SeqCst);
    set_run_phase(shared, "sorting", "Sorting by type and topic");
    for root in roots {
        let stop = || asked_to_stop() || auto_run::now_ms() >= ends;
        tally.sort(catch_up_sorting(app, Path::new(root), &stop));
    }
}

/// Describes every opted-in root with the local vision model, once the GPU is free to do it.
///
/// Called only from the nightly job. The interactive Describe button has no gate on purpose: a user
/// pressing it is asking for the GPU deliberately, and making them wait behind their own game would
/// be absurd. It is the unattended run that has to be a good neighbour.
///
/// Every root's pass adds its counts to `tally`, whichever way the run then ends.
fn run_headless_vision(
    app: &AppHandle,
    settings: &AppSettings,
    roots: &[String],
    shared: &Arc<Mutex<auto_run::RunState>>,
    tally: &mut VisionTally,
) -> HeadlessVisionOutcome {
    let cancelled = || app.state::<VisionControl>().cancel.load(Ordering::SeqCst);
    app.state::<VisionControl>().hit_time_limit.store(false, Ordering::SeqCst);

    // Before the gate, because the gate would otherwise spend up to four hours waiting for a
    // card that is free — a held brake is not a busy GPU, and the wait would end in a load that
    // is aborted anyway. Checked again between roots below: a nightly slice runs for a while,
    // and the position is most likely taken during it rather than before it.
    //
    // A stop that lifts by itself is waited out here, for the same reason: the gate's four hours are
    // for a card nobody can explain, and a long evening with a game would use them up.
    let stand_by = |brake: llm_brake::Held| -> Option<HeadlessVisionOutcome> {
        let control = app.state::<VisionControl>();
        control.paused.store(true, Ordering::SeqCst);
        let waited = llm_brake::wait_out(brake, &cancelled, &|holder| {
            set_run_phase(shared, "gpu-wait", &format!("Paused while {holder} has the GPU"))
        });
        control.paused.store(false, Ordering::SeqCst);
        match waited {
            llm_brake::Waited::Released => None,
            // The limit stops a pass through the same flag as a Stop does, and a window can close during a pause.
            llm_brake::Waited::Cancelled if control.hit_time_limit.load(Ordering::SeqCst) => Some(HeadlessVisionOutcome::HitTimeLimit),
            llm_brake::Waited::Cancelled => Some(HeadlessVisionOutcome::Cancelled),
            llm_brake::Waited::Held(brake) => Some(HeadlessVisionOutcome::SkippedBraked(brake)),
        }
    };
    if let Some(ended) = llm_brake::held().and_then(stand_by) {
        return ended;
    }

    // Somebody who presses "make the PC work" is not asking it to wait until nobody uses the card.
    if settings.auto_refresh_gpu_wait.unwrap_or(true) && !work_window::started_this_run() {
        set_run_phase(shared, "gpu-wait", "Waiting for the GPU to be free");
        let needs_vram = vision_model_needs_loading(settings);
        let show_toast = settings.auto_refresh_toast.unwrap_or(true);
        let announce_wait = |sample: gpu_gate::GpuSample| {
            if show_toast {
                let _ = app
                    .notification()
                    .builder()
                    .title("Image Categorizer")
                    .body(format!(
                        "GPU busy ({}% in use). Waiting for it to free up before describing images.",
                        sample.utilization_pct
                    ))
                    .show();
            }
        };
        match gpu_gate::wait_until_free(needs_vram, &cancelled, &announce_wait) {
            gpu_gate::GateOutcome::Proceed => {}
            gpu_gate::GateOutcome::Cancelled => return HeadlessVisionOutcome::Cancelled,
            gpu_gate::GateOutcome::TimedOut => return HeadlessVisionOutcome::SkippedGpuBusy,
        }
    }

    // Arm the budget only now. Everything above this line is the gate, which has its own (much
    // longer) ceiling and does not touch the card — charging its wait against the GPU budget could
    // let a run that finally got a free card immediately stop again with nothing described.
    let limit_minutes = vision_limit_minutes(settings);
    let now = auto_run::now_ms();
    let window_end = work_window::first_deadline(now);
    if window_end.is_some() || limit_minutes > 0 {
        if let Ok(mut state) = shared.lock() {
            state.vision_deadline_ms = window_end.unwrap_or(now + u64::from(limit_minutes) * 60_000);
            state.vision_limit_minutes = window_end
                .map_or(limit_minutes, |end| (end.saturating_sub(now) / 60_000) as u32);
        }
    }

    // The deadline is enforced by the supervisor, which stops the pass through `VisionControl`, so
    // check it first: it sets `cancel` too, and reading that alone would report a cancellation
    // nobody asked for.
    let hit_limit = || app.state::<VisionControl>().hit_time_limit.load(Ordering::SeqCst);

    // What earlier nights described and did not get to sort goes first: a run that ends with the
    // working window never reaches the sorting after its descriptions.
    set_run_phase(shared, "vision", "Sorting by type and topic");
    for root in roots {
        tally.sort(catch_up_sorting(app, Path::new(root), &cancelled));
    }
    set_run_phase(shared, "vision", "Describing images");

    for root in roots {
        if hit_limit() {
            return HeadlessVisionOutcome::HitTimeLimit;
        }
        if cancelled() {
            return HeadlessVisionOutcome::Cancelled;
        }
        // Each `run_vision_analysis` opens with a full `scan_and_reconcile` of its root — minutes
        // on the big libraries — so letting the per-root passes discover the brake one at a time
        // would pay that scan for every root to learn the same thing.
        if let Some(brake) = llm_brake::held() {
            if let Some(ended) = stand_by(brake) {
                return ended;
            }
            set_run_phase(shared, "vision", "Describing images");
        }
        let control = app.state::<VisionControl>();
        control.running.store(true, Ordering::SeqCst);
        tally.add(run_vision_analysis(app, &PathBuf::from(root), false, &RunScope::default()));
        if hit_limit() {
            sort_after_the_limit(app, roots, shared, limit_minutes, tally);
            return HeadlessVisionOutcome::HitTimeLimit;
        }
        if cancelled() {
            return HeadlessVisionOutcome::Cancelled;
        }
    }
    HeadlessVisionOutcome::Ran
}

// ============================================================================
// Video chunking (Stage A): OCR the title bar, group frames by video, sample N
// ============================================================================

fn chunk_plan_path(root: &Path) -> PathBuf {
    root.join(CHUNK_PLAN_FILE_NAME)
}

fn load_chunk_plan(root: &Path) -> Option<ChunkPlan> {
    fs::read_to_string(chunk_plan_path(root))
        .ok()
        .and_then(|data| serde_json::from_str::<ChunkPlan>(&data).ok())
}

fn save_chunk_plan(root: &Path, plan: &ChunkPlan) -> Result<(), String> {
    let data = serde_json::to_string_pretty(plan)
        .map_err(|error| format!("Failed to serialize chunk plan: {error}"))?;
    geo::write_sidecar(&chunk_plan_path(root), &data, None)
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ChunkPlanSummary {
    exists: bool,
    path: String,
    groups: usize,
    total_frames: usize,
    selected_frames: usize,
    samples_per_group: u32,
    generated_at: Option<String>,
}

fn chunk_plan_summary(root: &Path) -> ChunkPlanSummary {
    let path = chunk_plan_path(root).to_string_lossy().to_string();
    match load_chunk_plan(root) {
        Some(plan) => ChunkPlanSummary {
            exists: true,
            path,
            groups: plan.groups.len(),
            total_frames: plan.groups.iter().map(|g| g.member_hashes.len()).sum(),
            selected_frames: plan.groups.iter().map(|g| g.selected_hashes.len()).sum(),
            samples_per_group: plan.samples_per_group,
            generated_at: Some(plan.generated_at),
        },
        None => ChunkPlanSummary {
            exists: false,
            path,
            groups: 0,
            total_frames: 0,
            selected_frames: 0,
            samples_per_group: DEFAULT_SAMPLES_PER_GROUP,
            generated_at: None,
        },
    }
}

// (Re)builds and saves the plan from every record confirmed as a video frame. `force` re-samples
// every group; otherwise frozen selections carry over so a rescan that only adds frames never
// reshuffles a set you already reviewed. With no video frames at all, any stale plan is removed so
// the vision pass falls back to describing everything.
fn rebuild_and_save_plan(root: &Path, force: bool) -> Result<ChunkPlanSummary, String> {
    let config = load_library_config(root);
    check_readable(root, &config)?;
    let titled: Vec<(String, String)> = config
        .images
        .iter()
        .filter_map(|(hash, record)| {
            record
                .video_title
                .as_ref()
                .filter(|title| !title.is_empty())
                .map(|title| (hash.clone(), title.clone()))
        })
        .collect();

    if titled.is_empty() {
        let _ = fs::remove_file(chunk_plan_path(root));
        return Ok(chunk_plan_summary(root));
    }

    let previous = load_chunk_plan(root);
    let plan = build_plan(&titled, DEFAULT_SAMPLES_PER_GROUP, now_iso(), previous.as_ref(), force);
    save_chunk_plan(root, &plan)?;
    Ok(chunk_plan_summary(root))
}

#[tauri::command]
fn get_chunk_plan(root: String) -> Result<ChunkPlanSummary, String> {
    let root_buf = root_path(&root)?;
    Ok(chunk_plan_summary(&root_buf))
}

#[tauri::command(async)]
fn regenerate_chunk_plan(root: String) -> Result<ChunkPlanSummary, String> {
    let root_buf = root_path(&root)?;
    rebuild_and_save_plan(&root_buf, true)
}

#[tauri::command]
fn discard_chunk_plan(root: String) -> Result<ChunkPlanSummary, String> {
    let root_buf = root_path(&root)?;
    let path = chunk_plan_path(&root_buf);
    if path.exists() {
        fs::remove_file(&path).map_err(|error| format!("Failed to delete chunk plan: {error}"))?;
    }
    Ok(chunk_plan_summary(&root_buf))
}

#[tauri::command]
fn build_chunk_plan(
    app: AppHandle,
    control: tauri::State<'_, ChunkControl>,
    root: String,
    force: bool,
    scope: Option<RunScope>,
) -> Result<(), String> {
    if control.running.swap(true, Ordering::SeqCst) {
        return Err("Video chunk scan is already running.".to_string());
    }
    let root_buf = match root_path(&root) {
        Ok(path) => path,
        Err(error) => {
            control.running.store(false, Ordering::SeqCst);
            return Err(error);
        }
    };
    control.cancel.store(false, Ordering::SeqCst);
    let app_handle = main_handle(&app);
    let scope = scope.unwrap_or_default();
    std::thread::spawn(move || run_chunk_scan(&app_handle, &root_buf, force, &scope));
    Ok(())
}

#[tauri::command]
fn cancel_chunk_scan(control: tauri::State<'_, ChunkControl>) -> Result<(), String> {
    if !control.running.load(Ordering::SeqCst) {
        return Err("No video chunk scan is running.".to_string());
    }
    control.cancel.store(true, Ordering::SeqCst);
    Ok(())
}

// OCRs the title strip of every not-yet-scanned image (resumable via `video_title`), then rebuilds
// the chunk plan (preserving frozen selections unless `force`). Mirrors the other passes' skeleton.
/// Returns what went wrong when the pass ended with an error: the nightly run has nobody to hear its event.
fn run_chunk_scan(app: &AppHandle, root_buf: &Path, force: bool, scope: &RunScope) -> Option<String> {
    let control = app.state::<ChunkControl>();
    let is_cancelled = || control.cancel.load(Ordering::SeqCst);

    let result = (|| -> Result<(&'static str, Option<String>), String> {
        let Some(view) = scan_and_reconcile_cancellable(root_buf, &is_cancelled)? else {
            return Ok(("cancelled", Some(STOPPED_DURING_SCAN.to_string())));
        };
        let config = load_library_config(root_buf);
        let korean_engine = ocr::korean_engine();

        // Which of the two readings each frame still owes. A frame titled before the Korean pack was
        // installed needs only the Korean one; reading the English again would cost the same again
        // and could only move a grouping key. A frame whose English reading is still to come gets
        // its Korean one only if that English reading finds a title (see `pending_chunk`).
        let pending: Vec<(String, String, String, bool, bool)> = pending_chunk(&view, &config, force)
            .into_iter()
            .filter(|image| scope.includes(image))
            .map(|image| {
                let record = config.images.get(&image.hash);
                let stored_english = record.and_then(|record| record.video_title.as_deref());
                let needs_english = force || stored_english.is_none();
                let needs_korean = korean_engine.is_some()
                    && (needs_english
                        || (stored_english.is_some_and(|title| !title.is_empty())
                            && record.is_some_and(|record| record.video_title_ko.is_none())));
                (image.hash.clone(), image.path.clone(), image.name.clone(), needs_english, needs_korean)
            })
            .collect();
        drop(config);

        // Created once for the pass rather than per frame. Both are used only on this thread.
        let english_engine = ocr::default_engine()?;

        let total = pending.len();
        let mut cancelled = false;
        let mut results: Vec<TitleReading> = Vec::new();
        let started = std::time::Instant::now();
        let mut done = 0usize;

        for (index, (hash, path, name, needs_english, needs_korean)) in pending.iter().enumerate() {
            if is_cancelled() {
                cancelled = true;
                break;
            }
            done += 1;
            // `Some(title)` for a video; `""` means "scanned, no video marker found".
            let read = |engine: &windows::Media::Ocr::OcrEngine| {
                match read_title(engine, Path::new(path)) {
                    Ok(title) => Some(title),
                    Err(error) => {
                        eprintln!("Title-strip OCR failed for {path}: {error}");
                        None
                    }
                }
            };
            let english = if *needs_english { read(&english_engine) } else { None };
            // Freshly read with no title found: nothing for the Korean engine to improve.
            let untitled = english.as_deref().is_some_and(str::is_empty);
            let korean = match (&korean_engine, *needs_korean && !untitled) {
                (Some(engine), true) => read(engine),
                _ => None,
            };
            if english.is_some() || korean.is_some() {
                results.push(TitleReading { hash: hash.clone(), english, korean });
            }

            if results.len() >= ANALYSIS_CHECKPOINT_EVERY {
                commit_chunk_results(root_buf, &mut results)?;
            }

            let _ = app.emit(
                "chunk-scan-progress",
                TextAnalysisProgress { processed: index + 1, total, current_name: name.clone() },
            );
        }

        commit_chunk_results(root_buf, &mut results)?;
        pass_timings::record(app, "chunk", done, started.elapsed());

        let summary = rebuild_and_save_plan(root_buf, force)?;
        let message = Some(format!(
            "{} video{} grouped from {} frame{}; {} selected for description.",
            summary.groups,
            if summary.groups == 1 { "" } else { "s" },
            summary.total_frames,
            if summary.total_frames == 1 { "" } else { "s" },
            summary.selected_frames,
        ));
        Ok((if cancelled { "cancelled" } else { "completed" }, message))
    })();

    control.running.store(false, Ordering::SeqCst);
    let (status, message) = match result {
        Ok((status, message)) => (status.to_string(), message),
        Err(error) => ("error".to_string(), Some(error)),
    };
    let trouble = (status == "error").then(|| message.clone().unwrap_or_default());
    let _ = app.emit("chunk-scan-finished", TextAnalysisFinished { status, message });
    trouble
}

// ============================================================================
// Vision descriptions (Stage B): images -> words via a local vision model
// ============================================================================

fn vision_endpoint(settings: &AppSettings) -> String {
    settings
        .vision_endpoint
        .clone()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_VISION_ENDPOINT.to_string())
}

fn vision_model(settings: &AppSettings) -> String {
    settings
        .vision_model
        .clone()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_VISION_MODEL.to_string())
}

/// The bearer token sent to the vision endpoint, or `None` when unset. LM Studio rejects every
/// request when its "Require API token" auth is on and no token is supplied; most other local
/// servers ignore the header, so it is optional.
fn vision_api_key(settings: &AppSettings) -> Option<String> {
    settings
        .vision_api_key
        .clone()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// Whether the idle lease is armed. On by default: an 18 GB model left resident after a run is a
/// cost every other app on the box pays, and the lease only ever expires a load this app caused.
fn vision_idle_unload(settings: &AppSettings) -> bool {
    settings.vision_idle_unload.unwrap_or(true)
}

fn vision_idle_minutes(settings: &AppSettings) -> u32 {
    settings
        .vision_idle_minutes
        .unwrap_or(model_lease::DEFAULT_IDLE_MINUTES)
        .clamp(model_lease::MIN_IDLE_MINUTES, model_lease::MAX_IDLE_MINUTES)
}

/// The configured idle window, or `None` when the lease is switched off.
fn vision_idle_window(settings: &AppSettings) -> Option<Duration> {
    vision_idle_unload(settings).then(|| Duration::from_secs(u64::from(vision_idle_minutes(settings)) * 60))
}

/// Pushes the current setting into `vision`, which stamps it onto every outgoing request. Call
/// after anything that can change the window — startup and each settings save.
fn apply_idle_ttl(settings: &AppSettings) {
    let seconds = vision_idle_window(settings).map_or(0, |window| window.as_secs() as u32);
    vision::set_idle_ttl_secs(seconds);
}

/// The scheme+authority of the configured endpoint (`http://localhost:1234`), or `None` if it isn't
/// shaped like a URL.
fn endpoint_origin(endpoint: &str) -> Option<String> {
    let (scheme, rest) = endpoint.trim().split_once("://")?;
    let authority = rest.split('/').next().filter(|value| !value.is_empty())?;
    Some(format!("{scheme}://{authority}"))
}

/// LM Studio's **native** `…/api/v0/models`, which is the only endpoint that reports whether a model
/// is actually resident (`/v1/models` lists every downloaded one). Derived from the configured chat
/// endpoint's origin rather than a second setting, and `None` when that isn't a URL — a server that
/// doesn't answer it simply leaves the lease unclaimed.
fn vision_rest_models_url(settings: &AppSettings) -> Option<String> {
    endpoint_origin(&vision_endpoint(settings)).map(|origin| format!("{origin}/api/v0/models"))
}

/// Derives the `…/v1/models` URL from the configured chat-completions endpoint, so the model picker
/// hits the same server without needing a second setting. Strips a trailing `/chat/completions`
/// (the usual shape) — else falls back to appending `/models` beside whatever path is configured.
fn vision_models_url(settings: &AppSettings) -> String {
    let endpoint = vision_endpoint(settings);
    let trimmed = endpoint.trim_end_matches('/');
    let base = trimmed
        .strip_suffix("/chat/completions")
        .or_else(|| trimmed.strip_suffix("/completions"))
        .unwrap_or(trimmed);
    format!("{base}/models")
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct VisionSettingsView {
    endpoint: String,
    model: String,
    api_key: String,
    idle_unload: bool,
    idle_minutes: u32,
}

fn vision_settings_view(settings: &AppSettings) -> VisionSettingsView {
    VisionSettingsView {
        endpoint: vision_endpoint(settings),
        model: vision_model(settings),
        api_key: vision_api_key(settings).unwrap_or_default(),
        idle_unload: vision_idle_unload(settings),
        idle_minutes: vision_idle_minutes(settings),
    }
}

#[tauri::command]
fn get_vision_settings(app: AppHandle) -> VisionSettingsView {
    vision_settings_view(&load_app_settings(&app))
}

#[tauri::command]
fn set_vision_settings(
    app: AppHandle,
    endpoint: String,
    model: String,
    api_key: String,
    idle_unload: bool,
    idle_minutes: u32,
) -> Result<VisionSettingsView, String> {
    let settings = change_app_settings(&app, |settings| {
        settings.vision_endpoint = Some(endpoint.trim().to_string()).filter(|value| !value.is_empty());
        settings.vision_model = Some(model.trim().to_string()).filter(|value| !value.is_empty());
        settings.vision_api_key = Some(api_key.trim().to_string()).filter(|value| !value.is_empty());
        settings.vision_idle_unload = Some(idle_unload);
        settings.vision_idle_minutes = Some(idle_minutes.clamp(model_lease::MIN_IDLE_MINUTES, model_lease::MAX_IDLE_MINUTES));
    })?;
    apply_idle_ttl(&settings);
    Ok(vision_settings_view(&settings))
}

/// Reports the idle lease for the Settings panel: whether this app is holding a load, and how long
/// the window and the endpoint have been quiet.
#[tauri::command]
fn get_vision_idle_status(app: AppHandle) -> IdleLeaseStatus {
    let settings = load_app_settings(&app);
    app.state::<ModelLease>()
        .status(vision_idle_unload(&settings), vision_idle_minutes(&settings))
}

/// Frontend heartbeat: the user just did something in the window. Throttled hard on the JS side —
/// this exists to hold the model open for someone who is working in the app between passes, so it
/// only has to be accurate to the minute.
#[tauri::command]
fn note_app_activity(app: AppHandle) {
    app.state::<ModelLease>().note_app_activity();
}

/// Lists the model ids the configured vision endpoint offers, for the Settings model picker.
#[tauri::command(async)]
fn list_vision_models(app: AppHandle) -> Result<Vec<String>, String> {
    let settings = load_app_settings(&app);
    let models_url = vision_models_url(&settings);
    let api_key = vision_api_key(&settings);
    let agent = vision::build_probe_agent();
    list_models(&agent, &models_url, api_key.as_deref())
}

/// Actively loads `model` into the endpoint now (LM Studio JIT-loads it on a tiny poke), so the user
/// can confirm the model comes up before running Describe instead of discovering mid-run that
/// nothing was loaded. Blocks until the model responds — a cold load legitimately takes a while.
#[tauri::command(async)]
fn load_vision_model(app: AppHandle, model: String) -> Result<String, String> {
    let model = model.trim().to_string();
    if model.is_empty() {
        return Err("Pick or type a model first.".to_string());
    }
    let settings = load_app_settings(&app);
    let endpoint = vision_endpoint(&settings);
    let api_key = vision_api_key(&settings);
    let agent = build_agent();
    // Wrapped so that if this poke is what brings the model up, the app owns that load and may let
    // it expire; if the model was already resident it belongs to whoever loaded it.
    model_lease::with_claim(&app, &model, || {
        warm_model(&agent, &endpoint, &model, api_key.as_deref())
    })?;
    Ok(format!("Model \"{model}\" is loaded and ready."))
}

// Writes one image's description sidecar (`<hash>.json` rich + `<hash>.txt` prose) and returns the
// prose character count.
fn write_vision_description(
    desc_dir: &Path,
    hash: &str,
    relative_path: &str,
    name: &str,
    video_title: Option<&str>,
    record: &records::Record,
    origin: &records::Origin,
) -> Result<u32, String> {
    let description = record.as_description_text();
    let file = serde_json::json!({
        "schemaVersion": VISION_DESC_SCHEMA_VERSION,
        "hash": hash,
        "relativePath": relative_path,
        "name": name,
        "videoTitle": video_title,
        "description": description,
        "rating": records::rate(&record.facts),
        "record": record,
        "model": origin.model,
        "promptVersion": origin.prompt_version,
        "analyzedAt": origin.analyzed_at,
    });
    let json = serde_json::to_string_pretty(&file)
        .map_err(|error| format!("Failed to serialize description: {error}"))?;
    fs::write(desc_dir.join(format!("{hash}.json")), json)
        .map_err(|error| format!("Failed to save description: {error}"))?;
    fs::write(desc_dir.join(format!("{hash}.txt")), &description)
        .map_err(|error| format!("Failed to save description text: {error}"))?;
    Ok(description.chars().count() as u32)
}

// Rebuilds `index.json` (relative path -> hash) from every described record, so a consumer holding
// an image file can resolve it to its `<hash>.json`. Derived from the sidecar, never bookkept
// incrementally, so it can't drift out of sync.
fn write_vision_index(root: &Path, desc_dir: &Path) -> Result<(), String> {
    let config = load_library_config(root);
    check_readable(root, &config)?;
    let mut by_path = serde_json::Map::new();
    for (hash, record) in &config.images {
        if record.vision_desc_chars.is_some() && !record.last_known_path.is_empty() {
            by_path.insert(record.last_known_path.clone(), serde_json::Value::String(hash.clone()));
        }
    }
    let index = serde_json::json!({
        "version": 1,
        "generatedAt": now_iso(),
        "descriptionDir": VISION_DESC_DIR_NAME,
        "byPath": by_path,
    });
    let json = serde_json::to_string_pretty(&index)
        .map_err(|error| format!("Failed to serialize description index: {error}"))?;
    fs::write(desc_dir.join(VISION_INDEX_FILE_NAME), json)
        .map_err(|error| format!("Failed to save description index: {error}"))
}

#[tauri::command]
fn analyze_vision(
    app: AppHandle,
    control: tauri::State<'_, VisionControl>,
    root: String,
    force: bool,
    scope: Option<RunScope>,
) -> Result<(), String> {
    if control.running.swap(true, Ordering::SeqCst) {
        return Err("Vision description is already running.".to_string());
    }
    let root_buf = match root_path(&root) {
        Ok(path) => path,
        Err(error) => {
            control.running.store(false, Ordering::SeqCst);
            return Err(error);
        }
    };
    control.cancel.store(false, Ordering::SeqCst);
    let app_handle = main_handle(&app);
    let scope = scope.unwrap_or_default();
    std::thread::spawn(move || {
        run_vision_analysis(&app_handle, &root_buf, force, &scope);
    });
    Ok(())
}

#[tauri::command]
fn cancel_vision_analysis(control: tauri::State<'_, VisionControl>) -> Result<(), String> {
    if !control.running.load(Ordering::SeqCst) {
        return Err("No vision description is running.".to_string());
    }
    control.cancel.store(true, Ordering::SeqCst);
    Ok(())
}

// Describes eligible images with the local vision model, one at a time, committing after each so a
// stop/crash resumes cleanly (a half-finished item leaves no sidecar and no marker, so it's just
// redone). Eligible = not in an excluded folder, not explicit (per NSFW score), and — when a chunk
// plan exists — every non-video image plus only the sampled frames of each video. Explicit or
// not-yet-NSFW-scored images are skipped and counted so the summary explains what was left out.
//
// This is the pass Stop is judged on: one image is one model generation, tens of seconds to
// minutes, so every long-running step here — the scan, the warm-up, each description — is
// abandoned rather than waited out (`cancellable`). The abandoned image is written nowhere, which
// is what makes it simply pending again next time.
/// How long the Describe pass waits for the model server to answer again after it went down under an
/// image. LM Studio takes a few seconds to notice a llama.cpp abort and ~8 s to reload the 26B model,
/// so a crash costs ~20 s here; three minutes is where it has stopped being a crash.
const ENGINE_RECOVERY_LIMIT: Duration = Duration::from_secs(180);
/// Pause before the first "are you back?" poke, doubling up to `ENGINE_RETRY_MAX_DELAY`.
const ENGINE_RETRY_FIRST_DELAY: Duration = Duration::from_secs(2);
const ENGINE_RETRY_MAX_DELAY: Duration = Duration::from_secs(15);
/// Longest one poke may take, model load included. The poke runs on an abandonable worker and is
/// given up on after this even if its socket never times out: on 2026-09-15 a request LM Studio
/// accepted while the model was being unloaded under it was never answered at all, and the pass sat
/// on it for over an hour.
const ENGINE_PROBE_DEADLINE: Duration = Duration::from_secs(90);

/// What asking the model server "are you still there?" after a failed description found.
enum EngineCheck {
    /// It answered at once with the model resident: the failure belonged to the image, and there
    /// is nothing to wait for.
    Healthy,
    /// It had gone down (or dropped the model) and is answering again now.
    Recovered,
    /// Still not answering after `ENGINE_RECOVERY_LIMIT`; carries the last thing it said.
    Down(String),
    Braked(llm_brake::Held),
    Cancelled,
}

/// What became of one image once the retry rules had their say.
enum DescribeOutcome {
    /// The server answered. What it said may still be a refusal, or nothing usable.
    Answered { reply: records::Reply, retried_smaller: bool },
    /// Failed with the server still up — the image's own problem (unreadable file, empty reply) — or
    /// had the model taken away from it more than `INTERRUPTED_RETRIES` times. Left for the next run,
    /// as it always was.
    Failed(String),
    /// Took the server down at `vision::MAX_EDGE` and again at `vision::RETRY_MAX_EDGE`.
    Quarantined(String),
    /// The server went down and did not come back inside `ENGINE_RECOVERY_LIMIT`.
    ServerDown(String),
    Braked(llm_brake::Held),
    Cancelled,
    Lost,
}

/// What one Describe pass did, in numbers. The GUI reads the same facts in the pass's own message;
/// this is what lets the nightly summary say them too — until 2026-09-15 it reported only how the
/// pass ENDED ("stopped at the 120-minute limit"), never how many failed or were set aside.
#[derive(Debug, Default, Clone, PartialEq)]
struct VisionTally {
    described: usize,
    /// Left for the next run: the image's own trouble, a save that failed, or interrupted twice.
    failed: usize,
    /// Set aside for taking the model server down at both sizes. Disjoint from `failed`.
    set_aside: usize,
    /// The model looks to have declined (`records::Reply::Refused`). Rated "refused", never Safe.
    refused: usize,
    /// Answered with nothing usable. Rated Unsure, never Safe.
    blank: usize,
    /// Described, but only at `vision::RETRY_MAX_EDGE`.
    smaller: usize,
    /// Times the model went away under an image and the pass waited for it to come back.
    outages: usize,
    /// Images given a type, topic and title from their descriptions.
    sorted: usize,
    /// Which step after the descriptions did not finish and why, when nobody stopped it.
    sorting_trouble: Option<String>,
    /// The pass ended with an error — a server that never came back, a model that would not load.
    ended_early: Option<String>,
}

impl VisionTally {
    fn add(&mut self, other: VisionTally) {
        self.described += other.described;
        self.failed += other.failed;
        self.set_aside += other.set_aside;
        self.refused += other.refused;
        self.blank += other.blank;
        self.smaller += other.smaller;
        self.outages += other.outages;
        self.sorted += other.sorted;
        if other.sorting_trouble.is_some() {
            self.sorting_trouble = other.sorting_trouble;
        }
        if other.ended_early.is_some() {
            self.ended_early = other.ended_early;
        }
    }

    fn is_empty(&self) -> bool {
        *self == VisionTally::default()
    }

    fn sort(&mut self, (sorted, trouble): (usize, Option<String>)) {
        self.sorted += sorted;
        if let Some(trouble) = trouble {
            eprintln!("{trouble}");
            self.sorting_trouble = Some(trouble);
        }
    }

    /// "212 described, 3 failed, 1 set aside for crashing the model server; the model server went
    /// down 4 times." — zeros left out, except the one number every summary owes.
    fn sentence(&self) -> String {
        let mut parts = vec![format!("{} described", self.described)];
        if self.refused > 0 {
            parts.push(format!("{} possibly refused by the model", self.refused));
        }
        if self.blank > 0 {
            parts.push(format!("{} without a usable answer", self.blank));
        }
        if self.failed > 0 {
            parts.push(format!("{} failed", self.failed));
        }
        if self.set_aside > 0 {
            parts.push(format!("{} set aside for crashing the model server", self.set_aside));
        }
        if self.smaller > 0 {
            parts.push(format!("{} only at the smaller retry size", self.smaller));
        }
        if self.sorted > 0 {
            parts.push(format!("{} sorted by type and topic", self.sorted));
        }
        let mut sentence = parts.join(", ");
        if self.outages > 0 {
            sentence.push_str(&format!(
                "; the model server went down {} time{}",
                self.outages,
                if self.outages == 1 { "" } else { "s" }
            ));
        }
        sentence.push('.');
        if let Some(trouble) = &self.sorting_trouble {
            sentence.push_str(&format!(" {}", first_sentence(trouble)));
        }
        if let Some(error) = &self.ended_early {
            // The rest of it repeats these counts.
            sentence.push_str(&format!(" Ended early — {}", first_sentence(error)));
        }
        sentence
    }
}

/// How many times one image is tried again, at the same size, after the model was taken away from
/// it by something other than the image (`failure_is_not_the_images`). Once survives a stray unload;
/// an image interrupted again is left for the next run like any ordinary failure — never set aside.
const INTERRUPTED_RETRIES: usize = 1;

/// Whether a failed description says, in its own words, that the image is not what went wrong.
///
/// What qualifies was measured, not guessed:
/// - LM Studio's replies when the model is taken away (`lms unload`, an agent freeing the GPU,
///   another app's eviction): "Model unloaded by user or API request." to a request in flight
///   (server log 2026-09-02, `lms-cli` unloading mid-request), "Model is unloaded" to one behind it,
///   and "Engine protocol startup was aborted" when the unload lands on a JIT load (2026-09-08).
///   A llama.cpp abort answers "Channel Error" instead (4,092 of them 2026-09-13..15), or "fetch
///   failed". The brake causes that last phrase too, but `describe_with_recovery` asks about the
///   brake before it ever gets here.
/// - Our own wall-clock deadline (`cancellable::NO_ANSWER`): a request nobody answered. An image
///   that kills the engine is answered at once; silence is the server's state, not the picture's.
///
/// Without this, an unload during an image's smaller retry was booked as its second crash and set an
/// innocent image aside for good. That is the 2026-09-15 06:30 shape: a real crash at 06:30:02, then
/// the pdfreader TTS agent's `lms unload` at 06:30:16 while the model was reloading for the retry.
fn failure_is_not_the_images(error: &str) -> bool {
    const TAKEN_AWAY: [&str; 3] = [
        "unloaded by user or api request",
        "model is unloaded",
        "engine protocol startup was aborted",
    ];
    let lower = error.to_ascii_lowercase();
    TAKEN_AWAY.iter().any(|phrase| lower.contains(phrase)) || error.starts_with(cancellable::NO_ANSWER)
}

/// One image through the Describe rules, with the model calls passed in so the rules can be tested
/// without a server.
///
/// A failure is followed by `check_engine` before anything else, because what to do next depends
/// entirely on whether the server survived it. Until 2026-09-15 every failure moved straight on to the
/// next image. When the failure was llama.cpp aborting on an oversized image, that fired the next ~36
/// images into a dead server within two seconds, each failing instantly — on 2026-09-15 1,434 of the
/// night's 1,744 requests went that way, across 40 aborts — and none of those images, the culprit
/// included, was recorded, so the next night met the same culprits again. Now the pass waits for the
/// server, retries the same image once at `vision::RETRY_MAX_EDGE`, and sets it aside if it takes the
/// server down a second time.
///
/// Only an outage the image could have caused counts toward that. One whose own error says the model
/// was taken away from it (`failure_is_not_the_images`) buys the image a retry at the SAME size and
/// books nothing against it.
fn describe_with_recovery(
    mut describe: impl FnMut(u32) -> Interrupted<Result<records::Reply, String>>,
    mut check_engine: impl FnMut() -> EngineCheck,
    mut brake_now: impl FnMut() -> Option<llm_brake::Held>,
) -> DescribeOutcome {
    let mut retried_smaller = false;
    let mut interrupted = 0;
    loop {
        let edge = if retried_smaller { vision::RETRY_MAX_EDGE } else { vision::MAX_EDGE };
        let error = match describe(edge) {
            Interrupted::Done(Ok(reply)) => return DescribeOutcome::Answered { reply, retried_smaller },
            Interrupted::Done(Err(error)) => error,
            Interrupted::Cancelled => return DescribeOutcome::Cancelled,
            Interrupted::Lost => return DescribeOutcome::Lost,
        };
        // Asked WITHOUT the cache, and before the server check: a position taken while this very
        // request was in flight is the likeliest explanation for the failure, and waiting for a
        // server that somebody deliberately stopped is the one wrong move available here.
        if let Some(brake) = brake_now() {
            return DescribeOutcome::Braked(brake);
        }
        let not_the_images = failure_is_not_the_images(&error);
        match check_engine() {
            // Taken away from it rather than brought down by it: the same image again, same size.
            // `Healthy` qualifies too — whoever unloaded the model may have reloaded it already.
            EngineCheck::Healthy | EngineCheck::Recovered
                if not_the_images && interrupted < INTERRUPTED_RETRIES =>
            {
                interrupted += 1;
            }
            EngineCheck::Healthy => return DescribeOutcome::Failed(error),
            // Interrupted yet again. Still not evidence against the picture, however often it
            // happens, so it is left for the next run rather than set aside.
            EngineCheck::Recovered if not_the_images => return DescribeOutcome::Failed(error),
            EngineCheck::Recovered if !retried_smaller => retried_smaller = true,
            EngineCheck::Recovered => return DescribeOutcome::Quarantined(error),
            EngineCheck::Down(last) => return DescribeOutcome::ServerDown(last),
            EngineCheck::Braked(brake) => return DescribeOutcome::Braked(brake),
            EngineCheck::Cancelled => return DescribeOutcome::Cancelled,
        }
    }
}

/// Finds out whether the model server survived a failed description and, if it did not, waits for it
/// to come back.
///
/// Residency alone cannot answer that. Right after llama.cpp aborts, LM Studio still lists the model
/// as `loaded` for a few seconds while answering every request with "Channel Error"; once it has
/// cleaned up, the model is just `not-loaded`, and nothing reloads it until somebody asks. So this
/// asks: a 1-token completion, which fails fast on a dead engine and JIT-loads a missing model.
/// `Healthy` needs both halves — the first poke answered AND the model was not missing before it —
/// because a poke that had to load the model proves the server had lost it.
fn check_model_server(
    app: &AppHandle,
    agent: &ureq::Agent,
    endpoint: &str,
    model: &str,
    api_key: Option<&str>,
    rest_models_url: Option<&str>,
    is_cancelled: &dyn Fn() -> bool,
) -> EngineCheck {
    let resident = rest_models_url
        .map(|url| vision::model_state(&vision::build_probe_agent(), url, model, api_key))
        .unwrap_or(vision::ModelState::Unknown);
    let started = std::time::Instant::now();
    let mut delay = ENGINE_RETRY_FIRST_DELAY;
    let mut first = true;
    loop {
        if let Some(brake) = llm_brake::held() {
            return EngineCheck::Braked(brake);
        }
        let poked = {
            let (app, agent, endpoint, model, api_key) =
                (main_handle(&app), agent.clone(), endpoint.to_string(), model.to_string(), api_key.map(str::to_string));
            cancellable::until_cancelled_or_deadline(is_cancelled, ENGINE_PROBE_DEADLINE, move || {
                model_lease::with_claim(&app, &model, || warm_model(&agent, &endpoint, &model, api_key.as_deref()))
            })
        };
        let last = match poked {
            Interrupted::Done(Ok(())) => {
                return if first && resident != vision::ModelState::NotLoaded {
                    EngineCheck::Healthy
                } else {
                    EngineCheck::Recovered
                };
            }
            Interrupted::Done(Err(error)) => error,
            Interrupted::Cancelled => return EngineCheck::Cancelled,
            Interrupted::Lost => "the probe worker ended without a result".to_string(),
        };
        first = false;
        if started.elapsed() >= ENGINE_RECOVERY_LIMIT {
            return EngineCheck::Down(last);
        }
        // Slept in slices, so a Stop or the nightly time limit is answered within a tenth of a second.
        let wake = std::time::Instant::now() + delay;
        while std::time::Instant::now() < wake {
            if is_cancelled() {
                return EngineCheck::Cancelled;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        delay = (delay * 2).min(ENGINE_RETRY_MAX_DELAY);
    }
}

/// Whether the model is up and allowed to work.
enum Ready {
    Go,
    Cancelled,
    Braked(llm_brake::Held),
    Failed(String),
}

/// Puts the images of a group that were not finished back in line, as the next ones up.
fn put_back<T: Clone>(pending: &mut [T], next: &mut usize, group: &[T], unfinished: &[usize]) {
    *next -= unfinished.len();
    for (slot, &at) in pending[*next..].iter_mut().zip(unfinished) {
        *slot = group[at].clone();
    }
}

/// The list of types and every image's labels. Without sorting in use there are no types, and only levels.
fn labels_in_force(root: &Path) -> (Vec<sorting::Type>, HashMap<String, history::InForce>) {
    let types = sorting::open(root).and_then(|db| if sorting::in_use(&db) { sorting::types(&db) } else { Ok(Vec::new()) });
    let read = types.and_then(|types| Ok((types, history::in_force(root)?)));
    let (types, mut labels) = read.unwrap_or_else(|error| {
        eprintln!("{error}");
        Default::default()
    });
    if types.is_empty() {
        for label in labels.values_mut() {
            (label.kind, label.title) = (None, None);
        }
    }
    (types, labels)
}

/// Whether the labels sorting gives are in use in this library.
fn sorting_in_use(root: &Path) -> bool {
    sorting::open(root).is_ok_and(|db| sorting::in_use(&db))
}

/// Measures faces in new images, sorts what Describe has added, and brings the labels up to date. Nothing
/// happens in a library that does not use those labels yet. Returns how many images were sorted, and which step
/// did not finish and why, if one did not: a run that breaks off has still sorted what it sorted.
///
/// What is left when `stop` says so waits for the next time: every answer is saved as it comes.
fn catch_up_sorting(app: &AppHandle, root: &Path, stop: &(dyn Fn() -> bool + Sync)) -> (usize, Option<String>) {
    let mut sorted = 0;
    if !sorting_in_use(root) || stop() {
        return (sorted, None);
    }
    let trouble = sort_what_waits(app, root, stop, &mut sorted).unwrap_or_else(Some);
    if let Some(error) = trouble {
        return (sorted, Some(format!("Sorting did not finish: {error}")));
    }
    let trouble = if stop() { None } else { check_private(app, root, stop).unwrap_or_else(Some) };
    (sorted, trouble.map(|error| format!("The check for passwords and banking did not finish: {error}")))
}

/// The sorting of [`catch_up_sorting`], counted in `sorted` as it goes. Returns what stopped it, if anything did.
fn sort_what_waits(app: &AppHandle, root: &Path, stop: &(dyn Fn() -> bool + Sync), sorted: &mut usize) -> Result<Option<String>, String> {
    let config = load_library_config(root);
    let wanted = images_by_age(&config);
    let report = |what: &'static str| {
        move |processed: usize, total: usize| {
            let _ = app.emit("vision-analysis-progress", TextAnalysisProgress { processed, total, current_name: what.to_string() });
        }
    };
    let mut measured = 0;
    if let Some(model) = nsfw_model_path(app) {
        let images: Vec<(String, PathBuf)> =
            config.images.iter().map(|(hash, record)| (hash.clone(), root.join(&record.last_known_path))).collect();
        measured = sorting::measure_faces(root, &images, &model, stop, &report("measuring faces"))?.0;
    }
    drop(config);
    let mut trouble = None;
    if !stop() && sorting::waiting(root, &wanted)? > 0 {
        let settings = load_app_settings(app);
        apply_idle_ttl(&settings);
        let server = sorting::Server { endpoint: vision_endpoint(&settings), model: vision_model(&settings), api_key: vision_api_key(&settings) };
        let outcome = model_lease::with_claim(app, &server.model, || {
            sorting::run(root, &wanted, &server, 0, &HashMap::new(), stop, &report("sorting by type and topic"))
        });
        match outcome {
            Ok(outcome) => {
                *sorted = outcome.sorted;
                trouble = outcome.stopped.filter(|_| !stop());
            }
            Err(error) => trouble = Some(error),
        }
    }
    if *sorted + measured > 0 {
        let _sidecar_lock = SidecarLock::acquire(root);
        sorting::use_answers(root)?;
    }
    Ok(trouble)
}

/// Looks for passwords, banking and identity papers in the text of images that are new or have more to read.
/// Returns what stopped it, if anything did.
fn check_private(app: &AppHandle, root: &Path, stop: &(dyn Fn() -> bool + Sync)) -> Result<Option<String>, String> {
    let settings = load_app_settings(app);
    apply_idle_ttl(&settings);
    let server = sorting::Server { endpoint: vision_endpoint(&settings), model: vision_model(&settings), api_key: vision_api_key(&settings) };
    let report = |processed: usize, total: usize| {
        let _ = app.emit("vision-analysis-progress", TextAnalysisProgress { processed, total, current_name: "looking for banking and passwords".to_string() });
    };
    let outcome = model_lease::with_claim(app, &server.model, || private_info::run(root, &server, stop, &report))?;
    Ok(outcome.stopped.filter(|_| !stop()))
}

/// Descriptions the library does not know about yet, and how long each is: from a run that was killed between
/// saving a record and its next commit, or that could not write the description's files. Those are written here
/// when they are missing or an older record's — Geo and the viewers read them, and nothing else would write them
/// again, because an image with a record is not described a second time.
fn descriptions_not_noted(root: &Path, desc_dir: &Path, config: &LibraryConfig) -> Vec<(String, u32)> {
    let mut found: Vec<(String, u32)> = records::described(root)
        .into_iter()
        .filter(|(hash, chars)| config.images.get(hash).is_some_and(|image| image.vision_desc_chars != Some(*chars)))
        .collect();
    let known = records::by_hash(root, found.iter().map(|(hash, _)| hash.as_str()));
    found.retain(|(hash, _)| {
        let (Some(record), Some(image)) = (known.get(hash), config.images.get(hash)) else { return false };
        if fs::read_to_string(desc_dir.join(format!("{hash}.txt"))).is_ok_and(|text| text == record.as_description_text()) {
            return true;
        }
        let Some(origin) = records::origin(root, hash) else { return false };
        let name = image.last_known_path.rsplit('/').next().unwrap_or(&image.last_known_path);
        let title = image.video_title.as_deref().filter(|title| !title.is_empty());
        write_vision_description(desc_dir, hash, &image.last_known_path, name, title, record, &origin)
            .map_err(|error| eprintln!("{error}"))
            .is_ok()
    });
    found
}

fn run_vision_analysis(app: &AppHandle, root_buf: &Path, force: bool, scope: &RunScope) -> VisionTally {
    let control = app.state::<VisionControl>();
    let is_cancelled = || control.cancel.load(Ordering::SeqCst);
    let mut tally = VisionTally::default();

    let result = (|| -> Result<(&'static str, Option<String>), String> {
        let settings = load_app_settings(app);
        let endpoint = vision_endpoint(&settings);
        let model = vision_model(&settings);
        let api_key = vision_api_key(&settings);

        let Some(view) = scan_and_reconcile_cancellable(root_buf, &is_cancelled)? else {
            return Ok(("cancelled", Some(STOPPED_DURING_SCAN.to_string())));
        };
        let config = load_library_config(root_buf);
        let plan = load_chunk_plan(root_buf);

        let desc_dir = root_buf.join(VISION_DESC_DIR_NAME);
        fs::create_dir_all(&desc_dir).map_err(|error| format!("Failed to create descriptions folder: {error}"))?;

        let (eligible, skips) = pending_vision(&view, &config, plan.as_ref(), force);
        let VisionSkips { category: skipped_category, quarantined: skipped_quarantined } = skips;

        let mut clumps = rating_clumps(&view, &config, plan.as_ref());
        let mut pending: Vec<(String, String, String, String, Option<String>)> = eligible
            .into_iter()
            .filter(|image| scope.includes(image))
            .map(|image| {
                let title = config
                    .images
                    .get(&image.hash)
                    .and_then(|r| r.video_title.clone())
                    .filter(|t| !t.is_empty());
                (
                    image.hash.clone(),
                    image.path.clone(),
                    image.name.clone(),
                    image.relative_path.clone(),
                    title,
                )
            })
            .collect();
        // Committed with this run's first results.
        let mut results = descriptions_not_noted(root_buf, &desc_dir, &config);
        drop(config);

        let total = pending.len();
        if total == 0 {
            commit_vision_results(root_buf, &mut results)?;
            let _ = write_vision_index(root_buf, &desc_dir);
            let mut notes = vec![];
            tally.sort(catch_up_sorting(app, root_buf, &is_cancelled));
            if tally.sorted > 0 {
                notes.push(format!("{} earlier ones sorted by type and topic", tally.sorted));
            }
            if skipped_category > 0 {
                notes.push(format!("{skipped_category} in omitted categories"));
            }
            if skipped_quarantined > 0 {
                notes.push(format!("{skipped_quarantined} set aside for crashing the model server"));
            }
            let mut message = if notes.is_empty() {
                "No images needed description.".to_string()
            } else {
                format!("Nothing to describe: {}.", notes.join(", "))
            };
            if let Some(trouble) = &tally.sorting_trouble {
                message.push_str(&format!(" {trouble}"));
            }
            return Ok((if is_cancelled() { "cancelled" } else { "completed" }, Some(message)));
        }

        let agent = build_agent();

        // Actively load the chosen model before the first image. LM Studio JIT-loads a cold model on
        // this poke; if it can't (model not downloaded, wrong token, server down) every image would
        // fail identically, so surface that now with the server's own message instead of grinding.
        //
        // Abandonable like the descriptions themselves: loading a 26B model onto a cold card is
        // tens of seconds during which the pass has not reached its loop, and a Stop pressed there
        // used to sit until the load finished. Bounded like every other model call here: a load LM
        // Studio accepts and then drops is otherwise waited on for ever.
        //
        // The brake is asked first, because the warm-up IS a load and a held brake would abort it a
        // couple of seconds in — leaving the user with LM Studio's "Engine protocol startup was
        // aborted", which describes the symptom and names nobody. One that lifts by itself (a game,
        // Read Aloud) is waited out, and the same goes for one that arrives during the load.
        let paused = std::cell::Cell::new(Duration::ZERO);
        let make_ready = |done: usize| -> Ready {
            loop {
                if let Some(brake) = llm_brake::held_now() {
                    let since = std::time::Instant::now();
                    control.paused.store(true, Ordering::SeqCst);
                    let waited = llm_brake::wait_out(brake, &is_cancelled, &|holder| {
                        let current_name = format!("paused while {holder} has the GPU");
                        let _ = app.emit(
                            "vision-analysis-progress",
                            TextAnalysisProgress { processed: done, total, current_name },
                        );
                    });
                    control.paused.store(false, Ordering::SeqCst);
                    paused.set(paused.get() + since.elapsed());
                    match waited {
                        llm_brake::Waited::Released => {}
                        llm_brake::Waited::Cancelled => return Ready::Cancelled,
                        llm_brake::Waited::Held(brake) => return Ready::Braked(brake),
                    }
                }
                let warmed = {
                    let (agent, endpoint, model, api_key, app) =
                        (agent.clone(), endpoint.clone(), model.clone(), api_key.clone(), main_handle(&app));
                    cancellable::until_cancelled_or_deadline(&is_cancelled, vision::REQUEST_DEADLINE, move || {
                        model_lease::with_claim(&app, &model, || {
                            warm_model(&agent, &endpoint, &model, api_key.as_deref())
                        })
                    })
                };
                let error = match warmed {
                    Interrupted::Done(Ok(())) => return Ready::Go,
                    Interrupted::Done(Err(error)) => error,
                    Interrupted::Cancelled => return Ready::Cancelled,
                    Interrupted::Lost => "the warm-up worker ended without a result".to_string(),
                };
                if llm_brake::held_now().is_none() {
                    return Ready::Failed(error);
                }
            }
        };
        match make_ready(0) {
            Ready::Go => {}
            Ready::Cancelled => {
                return Ok((
                    "cancelled",
                    Some("It was still waiting for the model, so nothing was described.".to_string()),
                ));
            }
            Ready::Braked(brake) => {
                return Ok(("cancelled", Some(format!("{} Nothing was described.", brake.message))));
            }
            Ready::Failed(error) => {
                return Err(format!(
                    "Describe couldn't load the model \"{model}\". Pick a model that is downloaded in \
                     LM Studio (Settings → Describe → Load model), and check the endpoint and API token. \
                     Error: {error}"
                ));
            }
        }
        // Only pauses from here on come out of the timed part of the run.
        paused.set(Duration::ZERO);

        let mut cancelled = false;
        let mut endpoint_failures = 0usize;
        let mut last_endpoint_error: Option<String> = None;
        let db = records::open(root_buf)?;
        let _run = history::RunNote::start(
            root_buf,
            "describe",
            &model,
            records::PROMPT_VERSION,
            serde_json::json!({ "instructions": records::prompt(), "pictureEdge": vision::MAX_EDGE, "askedAgain": force }),
        );
        let mut committed = std::time::Instant::now();

        let mut abandoned: Option<String> = None;
        // Set when the pass stood down because somebody is holding the brake, so the summary can
        // say who stopped it instead of reporting a Stop nobody pressed.
        let mut braked: Option<llm_brake::Held> = None;

        // The model-server side of a failure (see `describe_with_recovery`). Outages, smaller
        // retries and set-asides are counted in `tally`; these are the images still to be written
        // as set aside, and the reason the pass stopped if the server never came back.
        let rest_models_url = vision_rest_models_url(&settings);
        let mut quarantined: Vec<String> = Vec::new();
        let mut server_down: Option<String> = None;
        // Timed from after the warm-up: loading the model is once per run, and the Analysis panel's
        // estimate is a per-image figure.
        let started = std::time::Instant::now();
        let mut done = 0usize;

        // One request, produced on a worker so Stop does not have to wait out a generation. Nothing is
        // written until the worker comes back, so an abandoned image has no record and `pending_vision`
        // offers it again on the next run, from the top.
        let attempt = |path: &str, edge: u32| {
            let (agent, endpoint, model, api_key, image) =
                (agent.clone(), endpoint.clone(), model.clone(), api_key.clone(), PathBuf::from(path));
            // Wall clock, not the socket: see `cancellable::until_cancelled_or_deadline`.
            let attempt = cancellable::until_cancelled_or_deadline(&is_cancelled, vision::REQUEST_DEADLINE, move || {
                vision::catalogue_image(&agent, &endpoint, &model, api_key.as_deref(), &image, edge)
            });
            // Every failed attempt, in the server's own words: the recovery rules decide on that text,
            // so the log is where a wrong decision can be traced.
            if let Interrupted::Done(Err(error)) = &attempt {
                eprintln!("Describe attempt for {path} at {edge} px failed: {error}");
            }
            attempt
        };

        let mut next = 0;
        // The brake took the model away in the middle of a group.
        let mut stood_down = false;
        'pass: while next < pending.len() {
            if is_cancelled() {
                cancelled = true;
                break;
            }
            // Cached for a second, so this costs nothing against a generation that takes several.
            // Checked every time round, not once at the top: a brake pressed mid-pass is the case
            // that used to grind through the whole remaining queue starting a load per image.
            if std::mem::take(&mut stood_down) || llm_brake::held().is_some() {
                // A pause can last an evening, so what is done is saved before it.
                if let Err(error) = commit_vision_results(root_buf, &mut results) {
                    eprintln!("{error}; trying again with the next save.");
                }
                match make_ready(done) {
                    Ready::Go => {}
                    Ready::Cancelled => {
                        cancelled = true;
                        break;
                    }
                    Ready::Braked(brake) => {
                        braked = Some(brake);
                        cancelled = true;
                        break;
                    }
                    Ready::Failed(error) => {
                        server_down = Some(error);
                        break;
                    }
                }
            }
            let group = pending[next..pending.len().min(next + VISION_PARALLEL)].to_vec();
            next += group.len();
            let mut strong: Vec<&str> = Vec::new();

            // The group's first attempts go out side by side. Only a good answer is taken from this
            // round: when one image aborts the engine its three neighbours fail with it, and nothing in
            // their errors says which one did it. So every failure is asked again below, alone, under
            // the rules that can tell a bad image from a server that went down.
            let mut firsts: Vec<_> = std::thread::scope(|threads| {
                let running: Vec<_> = group
                    .iter()
                    .map(|(_, path, ..)| threads.spawn(|| attempt(path, vision::MAX_EDGE)))
                    .collect();
                running.into_iter().map(|thread| Some(thread.join().unwrap_or(Interrupted::Lost))).collect()
            });
            // Finished answers first, so a Stop that landed on one image keeps the others.
            let mut order: Vec<usize> = (0..group.len()).collect();
            order.sort_by_key(|&at| !matches!(firsts[at], Some(Interrupted::Done(Ok(_)))));
            let failed_together = |first: &Option<Interrupted<Result<records::Reply, String>>>| {
                matches!(first, Some(Interrupted::Done(Err(_))))
            };
            let mut server_settled = !firsts.iter().any(failed_together);

            for (turn, &at) in order.iter().enumerate() {
                let (hash, path, name, relative_path, title) = &group[at];
                if failed_together(&firsts[at]) {
                    firsts[at] = None;
                    if !server_settled {
                        // Wait for the server before asking anything alone: an attempt fired into an
                        // engine that is still going down would be booked against an innocent image.
                        server_settled = true;
                        if llm_brake::held_now().is_some() {
                            put_back(&mut pending, &mut next, &group, &order[turn..]);
                            stood_down = true;
                            break;
                        }
                        match check_model_server(app, &agent, &endpoint, &model, api_key.as_deref(), rest_models_url.as_deref(), &is_cancelled) {
                            EngineCheck::Healthy => {}
                            EngineCheck::Recovered => {
                                tally.outages += 1;
                                eprintln!("The model server went down under a group of {}; it is answering again.", group.len());
                            }
                            EngineCheck::Down(last) => {
                                server_down = Some(last);
                                break 'pass;
                            }
                            EngineCheck::Braked(_) => {
                                put_back(&mut pending, &mut next, &group, &order[turn..]);
                                stood_down = true;
                                break;
                            }
                            EngineCheck::Cancelled => {
                                cancelled = true;
                                abandoned = Some(name.clone());
                                break 'pass;
                            }
                        }
                    }
                }
                let mut first = firsts[at].take();
                let outcome = describe_with_recovery(
                    |edge| first.take().unwrap_or_else(|| attempt(path, edge)),
                    || {
                        let check = check_model_server(
                            app,
                            &agent,
                            &endpoint,
                            &model,
                            api_key.as_deref(),
                            rest_models_url.as_deref(),
                            &is_cancelled,
                        );
                        if matches!(check, EngineCheck::Recovered) {
                            tally.outages += 1;
                            eprintln!("The model server went down while describing {path}; it is answering again.");
                        }
                        check
                    },
                    llm_brake::held_now,
                );
                match outcome {
                    DescribeOutcome::Answered { reply, retried_smaller: smaller } => {
                        if smaller {
                            tally.smaller += 1;
                            eprintln!("Described {path} at {} px after the full-size attempt took the server down.", vision::RETRY_MAX_EDGE);
                        }
                        let saved = match &reply {
                            records::Reply::Record(record) => {
                                // What this answer replaces on disk, kept in the database: 54,815 of these
                                // were written by an earlier model and cannot be produced again.
                                let replaced = fs::read_to_string(desc_dir.join(format!("{hash}.txt"))).ok();
                                let origin = records::Origin {
                                    model: model.clone(),
                                    prompt_version: records::PROMPT_VERSION,
                                    analyzed_at: now_iso(),
                                };
                                records::save(&db, hash, &reply, replaced.as_deref(), &model, &origin.analyzed_at).and_then(|()| {
                                    write_vision_description(&desc_dir, hash, relative_path, name, title.as_deref(), record, &origin)
                                })
                                .map(Some)
                            }
                            records::Reply::Refused(_) | records::Reply::Blank(_) => {
                                records::save(&db, hash, &reply, None, &model, &now_iso()).map(|()| None)
                            }
                        };
                        match (saved, &reply) {
                            (Err(error), _) => {
                                tally.failed += 1;
                                eprintln!("Failed to save the record for {path}: {error}");
                            }
                            (Ok(chars), records::Reply::Record(record)) => {
                                tally.described += 1;
                                if is_strong(records::rate(&record.facts)) {
                                    strong.push(hash);
                                }
                                results.extend(chars.map(|chars| (hash.clone(), chars)));
                            }
                            (Ok(_), records::Reply::Refused(note)) => {
                                tally.refused += 1;
                                eprintln!("Possible refusal by {model} for {path}: {note}");
                            }
                            (Ok(_), records::Reply::Blank(note)) => {
                                tally.blank += 1;
                                eprintln!("No usable answer from {model} for {path}: {note}");
                            }
                        }
                    }
                    DescribeOutcome::Failed(error) => {
                        tally.failed += 1;
                        eprintln!("Vision description failed for {path}: {error}");
                        // A picture that cannot be opened says nothing about the server, and the same few would
                        // lead the queue again every night.
                        if !error.starts_with(vision::CANNOT_OPEN) {
                            endpoint_failures += 1;
                            last_endpoint_error = Some(error);
                        }
                    }
                    DescribeOutcome::Quarantined(error) => {
                        tally.set_aside += 1;
                        quarantined.push(hash.clone());
                        eprintln!(
                            "Set aside {path}: it took the model server down at {} px and again at {} px. Last error: {error}",
                            vision::MAX_EDGE,
                            vision::RETRY_MAX_EDGE
                        );
                    }
                    DescribeOutcome::ServerDown(last) => {
                        eprintln!("The model server went down while describing {path} and did not come back: {last}");
                        server_down = Some(last);
                        break 'pass;
                    }
                    DescribeOutcome::Braked(brake) => {
                        eprintln!("Interrupted at {path}: {}", brake.message);
                        put_back(&mut pending, &mut next, &group, &order[turn..]);
                        stood_down = true;
                        break;
                    }
                    DescribeOutcome::Cancelled => {
                        cancelled = true;
                        abandoned = Some(name.clone());
                        break 'pass;
                    }
                    DescribeOutcome::Lost => {
                        tally.failed += 1;
                        eprintln!("Vision worker for {path} ended without a result.");
                    }
                }
                done += 1;
                // Each request re-armed the endpoint's idle countdown, so the keep-alive has nothing to
                // do while a pass is grinding.
                app.state::<ModelLease>().note_request();

                if committed.elapsed() >= VISION_COMMIT_EVERY {
                    // Not worth ending a run of many hours over: a virus scanner or a backup holding the
                    // file outlasts the retries now and then. `results` is only cleared by a save that
                    // worked, so the next one takes these along; the last one, after the loop, reports.
                    if let Err(error) = commit_vision_results(root_buf, &mut results) {
                        eprintln!("{error}; trying again with the next save.");
                    }
                    committed = std::time::Instant::now();
                }
                if let Err(error) = commit_vision_quarantine(root_buf, &mut quarantined) {
                    eprintln!("{error}; trying again with the next image.");
                }

                // Fail fast: if the first few requests all bounce off the endpoint with nothing
                // described, the model is unloaded, the server is down, or the API token is wrong —
                // grinding through (and re-encoding) every remaining image would just fail identically.
                // Abort loudly with the server's own error so the user can fix it, instead of the old
                // behaviour of silent slow progress the run never recovers from.
                if tally.described + tally.refused + tally.blank == 0 && endpoint_failures >= VISION_FAIL_FAST_ATTEMPTS {
                    let reason = last_endpoint_error.unwrap_or_else(|| "unknown error".to_string());
                    return Err(format!(
                        "Describe aborted: the vision endpoint failed on the first {endpoint_failures} \
                         image(s) with nothing described. Check that a model is loaded in LM Studio and \
                         that the endpoint and API token in Settings are correct. Last error: {reason}"
                    ));
                }

                let _ = app.emit(
                    "vision-analysis-progress",
                    TextAnalysisProgress { processed: done, total, current_name: name.clone() },
                );
            }
            if !strong.is_empty() {
                clumps.mark_strong(strong);
                clumps.pull_forward(&mut pending[next..], |item| &item.0);
            }
        }

        commit_vision_results(root_buf, &mut results)?;
        commit_vision_quarantine(root_buf, &mut quarantined)?;
        write_vision_index(root_buf, &desc_dir)?;
        pass_timings::record(app, VISION_TIMING, done, started.elapsed().saturating_sub(paused.get()));
        if !cancelled && server_down.is_none() {
            tally.sort(catch_up_sorting(app, root_buf, &is_cancelled));
        }

        let described_ok = tally.described;
        if let Some(reason) = server_down {
            return Err(format!(
                "Describe stopped: the model server went down and was still not answering after {} \
                 minutes. Described {described_ok} image{} before that; the rest is left for the next \
                 run. Last error: {reason}",
                ENGINE_RECOVERY_LIMIT.as_secs() / 60,
                if described_ok == 1 { "" } else { "s" }
            ));
        }

        // A brake is not a Stop and must not read as one: nobody pressed anything in this app,
        // and "Described 412 of 7809 images." with no cause is how a held brake gets mistaken
        // for a crash. Returned before the ordinary summary so the widget's sentence leads.
        if let Some(brake) = braked {
            let mut message = brake.pass_message(described_ok, "description");
            if !brake.enforced {
                message.push_str(
                    " (Local LLM Control could not find lms.exe, so it is not actually \
                     enforcing that position.)",
                );
            }
            return Ok(("cancelled", Some(message)));
        }

        // Counted, not derived from `total`: a stopped run never reaches most of its queue, and
        // `total - failures` would report the whole backlog as described.
        let mut message = if cancelled {
            format!(
                "Described {described_ok} of {total} image{}.",
                if total == 1 { "" } else { "s" }
            )
        } else {
            format!("Described {described_ok} image{}.", if described_ok == 1 { "" } else { "s" })
        };
        if let Some(name) = abandoned {
            message.push_str(&format!(" “{name}” was mid-description and was discarded — it will be redone next run."));
        }
        if tally.refused > 0 {
            message.push_str(&format!(
                " ⚠ {} possibly refused by {model} — see Content rating in the Analysis panel.",
                tally.refused
            ));
        }
        if tally.blank > 0 {
            message.push_str(&format!(" {} came back without a usable answer and rated Unsure.", tally.blank));
        }
        if tally.failed > 0 {
            message.push_str(&format!(" {} failed (see logs; endpoint {endpoint}).", tally.failed));
        }
        if tally.outages > 0 {
            message.push_str(&format!(
                " The model server went down {} time{} and was waited for each time.",
                tally.outages,
                if tally.outages == 1 { "" } else { "s" }
            ));
        }
        if tally.smaller > 0 {
            message.push_str(&format!(" {} described at the smaller retry size.", tally.smaller));
        }
        if tally.set_aside > 0 {
            message.push_str(&format!(
                " {} set aside for taking the server down twice — not offered again unless you force \
                 a re-describe.",
                tally.set_aside
            ));
        }
        if skipped_category > 0 {
            message.push_str(&format!(" {skipped_category} omitted by category."));
        }
        if let Some(trouble) = &tally.sorting_trouble {
            message.push_str(&format!(" {trouble}"));
        }
        Ok((if cancelled { "cancelled" } else { "completed" }, Some(message)))
    })();

    control.running.store(false, Ordering::SeqCst);
    let (status, message) = match result {
        Ok((status, message)) => (status.to_string(), message),
        Err(error) => {
            tally.ended_early = Some(error.clone());
            ("error".to_string(), Some(error))
        }
    };
    let _ = app.emit("vision-analysis-finished", TextAnalysisFinished { status, message });
    tally
}

// =================================================================================================
// Geo layer
//
// Which country each video was filmed in, by its title, and country sets built from that. It writes only its own
// three sidecars (see `geo.rs`) and never touches an image's `category`, so Low Text / High Text membership — the
// filter super-image-viewer browses on — is unaffected by anything here.
//
// The derive is pure over data already on disk (chunk plan × gazetteer), needs no model, and takes a second or
// two, so it is cheap to re-run after every capture session.
// =================================================================================================

fn source_groups(plan: &ChunkPlan) -> Vec<geo::SourceGroup<'_>> {
    plan.groups.iter().map(|group| geo::SourceGroup { title: &group.title, member_hashes: &group.member_hashes }).collect()
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeoSummary {
    exists: bool,
    generated_at: Option<String>,
    stats: geo::GeoStats,
    sets: usize,
    geo_path: String,
    gazetteer_path: String,
    sets_path: String,
}

fn geo_summary(root: &Path, geo_file: Option<&geo::GeoFile>) -> GeoSummary {
    GeoSummary {
        exists: geo_file.is_some(),
        generated_at: geo_file.map(|file| file.generated_at.clone()),
        stats: geo_file.map(|file| file.stats.clone()).unwrap_or_default(),
        sets: geo::load_sets(root).map(|file| file.sets.len()).unwrap_or(0),
        geo_path: geo::geo_path(root).to_string_lossy().to_string(),
        gazetteer_path: geo::gazetteer_path(root).to_string_lossy().to_string(),
        sets_path: geo::sets_path(root).to_string_lossy().to_string(),
    }
}

/// Rebuilds the geo records from scratch. Also rewrites the gazetteer's `unresolved` worklist —
/// the hand-written `overrides` in that file are read, used, and preserved untouched.
#[tauri::command(async)]
fn derive_geo(root: String) -> Result<GeoSummary, String> {
    let root_buf = root_path(&root)?;
    let plan = load_chunk_plan(&root_buf)
        .filter(|plan| !plan.groups.is_empty())
        .ok_or("No video titles read yet. Run Video Dedup first: a country comes from the title of a video.")?;

    // Decisions go into the same file, from the window's other commands: held from the read to the save.
    let _sidecar_lock = SidecarLock::acquire(&root_buf);
    let mut gazetteer = geo::load_gazetteer(&root_buf);
    let previous = geo::load_geo(&root_buf);
    let derived = geo::derive(&source_groups(&plan), &mut gazetteer, previous.as_ref(), now_iso());

    geo::save_gazetteer(&root_buf, &gazetteer)?;
    let json = serde_json::to_string_pretty(&derived)
        .map_err(|error| format!("Failed to serialize geo records: {error}"))?;
    geo::write_sidecar(&geo::geo_path(&root_buf), &json, None)?;

    Ok(geo_summary(&root_buf, Some(&derived)))
}

// ---- Scene kinds -------------------------------------------------------------------------------
// A text-only pass over the descriptions that answers "does this picture show a place at all", so
// country sets can drop the mall interiors, talking heads and browser screenshots that carry a real
// country but teach no geography. See `kinds.rs` for why it reads prose instead of pixels.

#[tauri::command]
fn classify_kinds(
    app: AppHandle,
    control: tauri::State<'_, KindControl>,
    root: String,
    force: bool,
) -> Result<(), String> {
    if control.running.swap(true, Ordering::SeqCst) {
        return Err("Scene classification is already running.".to_string());
    }
    let root_buf = match root_path(&root) {
        Ok(path) => path,
        Err(error) => {
            control.running.store(false, Ordering::SeqCst);
            return Err(error);
        }
    };
    control.cancel.store(false, Ordering::SeqCst);
    let handle = main_handle(&app);
    std::thread::spawn(move || run_kind_classification(&handle, &root_buf, force));
    Ok(())
}

#[tauri::command]
fn cancel_kind_classification(control: tauri::State<'_, KindControl>) -> Result<(), String> {
    if !control.running.load(Ordering::SeqCst) {
        return Err("No scene classification is running.".to_string());
    }
    control.cancel.store(true, Ordering::SeqCst);
    Ok(())
}

/// Classifies every geo-tagged image that has no kind yet (or all of them, with `force`).
///
/// Scoped to geo-tagged images on purpose: they are exactly the population country sets draw from,
/// which is a little over a third of the described library. Results are checkpointed after every
/// batch, so a cancel or a crash costs one batch rather than the whole run.
fn run_kind_classification(app: &AppHandle, root: &Path, force: bool) {
    let control = app.state::<KindControl>();
    let is_cancelled = || control.cancel.load(Ordering::SeqCst);

    let result = (|| -> Result<(&'static str, Option<String>), String> {
        let settings = load_app_settings(app);
        let endpoint = vision_endpoint(&settings);
        let model = vision_model(&settings);
        let api_key = vision_api_key(&settings);

        let geo_file = geo::load_geo(root)
            .ok_or_else(|| "No geo records yet. Run Derive Geo first.".to_string())?;
        let mut kinds_file = kinds::load_kinds(root);
        if kinds_file.unreadable.is_some() {
            // Refused, and says why — before a model call is spent on labels that could not be saved.
            kinds::save_kinds(root, &kinds_file)?;
        }
        if force || kinds_file.prompt_version != kinds::KIND_PROMPT_VERSION {
            // A changed prompt invalidates old labels — keeping them would mix two rubrics.
            kinds_file.kinds.clear();
        }

        // Only images that have a description of their OWN are classifiable. The rest of the
        // geo-tagged population was propagated from a video's sampled frames and never described —
        // they get their kind the same way, by inheriting it (see `propagate_kinds`). Iterating all
        // of them would spend the whole pass skipping two images in five.
        let desc_dir = root.join(VISION_DESC_DIR_NAME);
        let pending: Vec<String> = geo_file
            .images
            .keys()
            .filter(|hash| !kinds_file.kinds.contains_key(*hash))
            .filter(|hash| desc_dir.join(format!("{hash}.txt")).exists())
            .cloned()
            .collect();

        if pending.is_empty() {
            let filled = propagate_and_save_kinds(root, &mut kinds_file, &model)?;
            return Ok((
                "completed",
                Some(format!(
                    "Every described image is already classified; {filled} more inherited from their videos."
                )),
            ));
        }

        let agent = build_agent();
        let total = pending.len();
        let mut processed = 0usize;
        let mut failures = 0usize;
        let mut unparsed = 0usize;
        // Labels from this run. Until there is one nothing is saved: the old ones may just have been cleared, and
        // a server that is down would cost them all.
        let mut classified = 0usize;

        // A Stop can land in two places now — between batches, and part-way through the model call
        // an abandoned batch was waiting on — so the "stopped" exit is a flag the loop breaks with
        // rather than two copies of the same save-and-return.
        let mut stopped = false;
        // Set when the brake is what ended the run, so the summary names it rather than
        // reporting a Stop nobody pressed.
        let mut braked: Option<llm_brake::Held> = None;

        // `processed` moves on by whole batches; an interrupted one is asked again.
        while processed < total {
            let chunk = &pending[processed..total.min(processed + kinds::DEFAULT_BATCH_SIZE)];
            if is_cancelled() {
                stopped = true;
                break;
            }
            // One batch is one model call, and Classify never warms — so with a brake held,
            // every remaining batch would start a load of its own to have it aborted.
            if let Some(brake) = llm_brake::held() {
                match llm_brake::wait_out(brake, &is_cancelled, &|_| {}) {
                    llm_brake::Waited::Released => {}
                    llm_brake::Waited::Cancelled => continue,
                    llm_brake::Waited::Held(brake) => {
                        braked = Some(brake);
                        stopped = true;
                        break;
                    }
                }
            }

            let mut scenes = Vec::with_capacity(chunk.len());
            let mut hashes = Vec::with_capacity(chunk.len());
            for hash in chunk {
                let Ok(text) = fs::read_to_string(desc_dir.join(format!("{hash}.txt"))) else {
                    continue;
                };
                scenes.push(kinds::scene_text(&text, KIND_SCENE_MAX_CHARS));
                hashes.push(hash.clone());
            }
            if scenes.is_empty() {
                processed += chunk.len();
                continue;
            }

            // Classify never warms first, so its own first batch can be the request that JIT-loads
            // the model — claim the lease here for the same reason Describe claims it at warm-up.
            //
            // One batch is one model call, and `kinds_file` is only written after it returns, so an
            // abandoned batch leaves every hash in it unlabelled and pending for the next run.
            let batch = {
                let (agent, endpoint, model, api_key, scenes, app) = (
                    agent.clone(),
                    endpoint.clone(),
                    model.clone(),
                    api_key.clone(),
                    scenes.clone(),
                    main_handle(&app),
                );
                cancellable::until_cancelled(&is_cancelled, move || {
                    model_lease::with_claim(&app, &model, || {
                        kinds::classify_batch(&agent, &endpoint, &model, api_key.as_deref(), &scenes)
                    })
                })
            };
            let batch = match batch {
                Interrupted::Done(batch) => batch,
                Interrupted::Cancelled => {
                    stopped = true;
                    break;
                }
                Interrupted::Lost => Err("the classify worker ended without a result".to_string()),
            };
            match batch {
                Ok(labels) => {
                    for (hash, label) in hashes.iter().zip(labels) {
                        match label {
                            Some(kind) => {
                                kinds_file.kinds.insert(hash.clone(), kind);
                                classified += 1;
                            }
                            // Left unlabelled rather than guessed; the next run picks it up.
                            None => unparsed += 1,
                        }
                    }
                }
                Err(error) => {
                    // Uncached: a batch that just failed is most likely one whose load was
                    // aborted, and the fail-fast below cannot catch it once anything has been
                    // classified — the same hole Describe had.
                    // The check at the top of the loop decides whether to wait or to end.
                    if llm_brake::held_now().is_some() {
                        continue;
                    }
                    failures += 1;
                    // A dead endpoint would otherwise burn through every batch failing identically.
                    if classified == 0 && (failures >= VISION_FAIL_FAST_ATTEMPTS || processed + chunk.len() >= total) {
                        return Err(error);
                    }
                    eprintln!("[kinds] batch failed: {error}");
                }
            }

            processed += chunk.len();
            if classified > 0 {
                stamp_kinds(&mut kinds_file, &model);
                kinds::save_kinds(root, &kinds_file)?;
            }

            let _ = app.emit(
                "kind-classification-progress",
                TextAnalysisProgress {
                    processed,
                    total,
                    current_name: format!("{classified} classified"),
                },
            );
        }

        if stopped {
            // Stamp and save what the completed batches produced — a batch abandoned mid-call put
            // nothing in here, so its hashes stay unclassified and the next run redoes them.
            if classified > 0 {
                stamp_kinds(&mut kinds_file, &model);
                kinds::save_kinds(root, &kinds_file)?;
            }
            let message = match braked {
                Some(brake) => brake.pass_message(classified, "label"),
                None => format!("Stopped after {processed} of {total}."),
            };
            return Ok(("cancelled", Some(message)));
        }

        let filled = propagate_and_save_kinds(root, &mut kinds_file, &model)?;
        let mut message = format!(
            "Classified {classified} image{}, {filled} more inherited from their videos.",
            if classified == 1 { "" } else { "s" }
        );
        if unparsed > 0 {
            message.push_str(&format!(" {unparsed} unlabelled (run again to fill in)."));
        }
        if failures > 0 {
            message.push_str(&format!(" {failures} batches failed."));
        }
        Ok(("completed", Some(message)))
    })();

    control.running.store(false, Ordering::SeqCst);
    let (status, message) = match result {
        Ok((status, message)) => (status.to_string(), message),
        Err(error) => ("error".to_string(), Some(error)),
    };
    let _ = app.emit("kind-classification-finished", TextAnalysisFinished { status, message });
}

fn stamp_kinds(kinds_file: &mut kinds::KindsFile, model: &str) {
    kinds_file.version = kinds::KIND_SCHEMA_VERSION;
    kinds_file.prompt_version = kinds::KIND_PROMPT_VERSION;
    kinds_file.generated_at = now_iso();
    kinds_file.model = model.to_string();
    kinds_file.note = kinds::KINDS_NOTE.to_string();
}

/// Recomputes the inherited kinds from the chunk plan and writes the sidecar. Always rebuilt from
/// scratch rather than accumulated, so a later classification round can revise what a video's
/// undescribed frames inherit. Returns how many frames ended up inheriting a kind.
fn propagate_and_save_kinds(
    root: &Path,
    kinds_file: &mut kinds::KindsFile,
    model: &str,
) -> Result<usize, String> {
    let groups: Vec<Vec<String>> = load_chunk_plan(root)
        .map(|plan| plan.groups.into_iter().map(|group| group.member_hashes).collect())
        .unwrap_or_default();
    kinds_file.propagated = kinds::propagate_kinds(&kinds_file.kinds, &groups);
    stamp_kinds(kinds_file, model);
    kinds::save_kinds(root, kinds_file)?;
    Ok(kinds_file.propagated.len())
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct KindSummary {
    exists: bool,
    generated_at: Option<String>,
    classified: usize,
    /// Geo-tagged images still without a kind — what a run would work through.
    pending: usize,
    counts: HashMap<String, usize>,
    allowed_kinds: Vec<String>,
    kinds_path: String,
}

#[tauri::command(async)]
fn get_kind_summary(root: String) -> Result<KindSummary, String> {
    let root_buf = root_path(&root)?;
    let file = kinds::load_kinds(&root_buf);
    // Counts cover own + inherited, because that is what set building actually filters against.
    let effective = file.effective();
    let mut counts: HashMap<String, usize> = HashMap::new();
    for kind in effective.values() {
        *counts.entry(kind.clone()).or_insert(0) += 1;
    }
    // Pending = geo-tagged images that still have no kind from either route.
    let pending = geo::load_geo(&root_buf)
        .map(|geo| {
            geo.images
                .keys()
                .filter(|hash| !effective.contains_key(*hash))
                .count()
        })
        .unwrap_or(0);
    Ok(KindSummary {
        exists: !effective.is_empty(),
        generated_at: (!file.generated_at.is_empty()).then(|| file.generated_at.clone()),
        classified: effective.len(),
        pending,
        counts,
        allowed_kinds: kinds::allowed_kinds(&file),
        kinds_path: kinds::kinds_path(&root_buf).to_string_lossy().to_string(),
    })
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct RepropagateResult {
    /// Frames that inherited a kind from their video's described frames.
    propagated: usize,
    /// Frames whose video's described frames disagreed, so nothing was vouched for.
    mixed: usize,
    /// How many of those changed away from a real kind — the mislabels this run removed.
    corrected: usize,
}

/// Re-runs ONLY the inheritance step: which unlooked-at frames may take their video's scene kind.
///
/// Pure and instant — it recomputes a derived field from the labels already on disk and calls no
/// model. That is the whole point: when the propagation RULE changes, a library does not have to
/// re-classify ten thousand descriptions to get the benefit, and the frames a stricter rule now
/// declines to vouch for stop being set material as soon as the sets are rebuilt.
#[tauri::command(async)]
fn repropagate_kinds(root: String) -> Result<RepropagateResult, String> {
    let root_buf = root_path(&root)?;
    let mut kinds_file = kinds::load_kinds(&root_buf);
    if kinds_file.kinds.is_empty() {
        return Err(
            "Nothing has been scene-classified yet, so there is nothing to inherit from. Run \
             Classify Scenes first."
                .to_string(),
        );
    }
    let before = kinds_file.propagated.clone();
    let model = kinds_file.model.clone();
    propagate_and_save_kinds(&root_buf, &mut kinds_file, &model)?;

    let mixed = kinds_file
        .propagated
        .values()
        .filter(|kind| kind.as_str() == kinds::KIND_MIXED)
        .count();
    // A frame that used to carry a real kind and is now held out is precisely a mislabel removed.
    let corrected = kinds_file
        .propagated
        .iter()
        .filter(|(hash, kind)| {
            kind.as_str() == kinds::KIND_MIXED
                && before.get(*hash).is_some_and(|old| old != kinds::KIND_MIXED)
        })
        .count();
    Ok(RepropagateResult {
        propagated: kinds_file.propagated.len() - mixed,
        mixed,
        corrected,
    })
}

#[tauri::command(async)]
fn get_geo_summary(root: String) -> Result<GeoSummary, String> {
    let root_buf = root_path(&root)?;
    let geo_file = geo::load_geo(&root_buf);
    Ok(geo_summary(&root_buf, geo_file.as_ref()))
}

#[tauri::command(async)]
fn get_geo_coverage(root: String) -> Result<Option<geo::CoverageView>, String> {
    let root_buf = root_path(&root)?;
    Ok(geo::load_geo(&root_buf).map(|file| geo::coverage_view(&root_buf, &file)))
}

#[tauri::command(async)]
fn build_geo_sets(root: String, target_size: Option<usize>) -> Result<geo::GeoSetsFile, String> {
    let root_buf = root_path(&root)?;
    let geo_file = geo::load_geo(&root_buf)
        .ok_or_else(|| "No geo records yet. Run Derive Geo first.".to_string())?;
    let excluded = geo::load_excluded(&root_buf);
    let kind_file = kinds::load_kinds(&root_buf);
    let allowed = kinds::allowed_kinds(&kind_file);
    let built = geo::build_sets(
        &geo_file,
        target_size.unwrap_or(geo::DEFAULT_SET_SIZE),
        &excluded.excluded,
        &kind_file.effective(),
        &allowed,
        now_iso(),
    );
    let json = serde_json::to_string_pretty(&built)
        .map_err(|error| format!("Failed to serialize geo sets: {error}"))?;
    geo::write_sidecar(&geo::sets_path(&root_buf), &json, None)?;
    Ok(built)
}

#[tauri::command(async)]
fn get_geo_sets(root: String) -> Result<Option<geo::GeoSetsFile>, String> {
    let root_buf = root_path(&root)?;
    Ok(geo::load_sets(&root_buf))
}

/// Write time in epoch seconds, or `None` when the file has never been written.
fn modified_secs(path: &Path) -> Option<u64> {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
        .map(|elapsed| elapsed.as_secs())
}

/// Write time + size, which together move whenever a sidecar is rewritten — by this app or by
/// super-image-viewer, which owns the exclusion list.
fn file_stamp(path: &Path) -> String {
    match fs::metadata(path) {
        Ok(meta) => format!("{}:{}", modified_secs(path).unwrap_or(0), meta.len()),
        Err(_) => "-".to_string(),
    }
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeoStatusView {
    /// Changes whenever any geo sidecar is rewritten. The panel keeps the value it loaded with and
    /// re-checks it when the window comes back — the only way it can notice a write made by another
    /// app while it was in the background.
    fingerprint: String,
    /// When this answer was produced, so the panel can say out loud that it did look again.
    checked_at: String,
    #[serde(flatten)]
    status: geo::GeoStatus,
}

/// Whether what the Geo panel is showing has been overtaken by something written since.
///
/// Cheap on purpose: it stats five sidecars and parses the four SMALL ones, never the multi-megabyte
/// records file. That is what lets the panel re-check freshness on every focus rather than only when
/// the user happens to navigate away and back.
/// How many screenshots were TAKEN over the last `days`, from screenshot-tool's own log.
///
/// Deliberately says nothing about this library. The library counts what survived on disk; this
/// counts the act, and the two disagreeing after a cleanup is expected rather than a fault. The UI
/// shows them side by side and must never present the gap as missing data — see `capture_log`.
///
/// Cheap: a few hundred KB of TSV, versus the 14.6 GB the save folder was measured at. That is the
/// main reason this exists as a log at all rather than as a walk over the filenames.
#[tauri::command]
fn get_capture_activity(days: Option<u32>) -> capture_log::CaptureActivity {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64);
    capture_log::read(days.unwrap_or(30).clamp(1, 3650), now_ms)
}

#[tauri::command(async)]
fn get_geo_status(root: String) -> Result<GeoStatusView, String> {
    let root_buf = root_path(&root)?;
    let sets = geo::load_sets(&root_buf);
    let excluded = geo::load_excluded(&root_buf);
    let kind_file = kinds::load_kinds(&root_buf);
    let allowed = kinds::allowed_kinds(&kind_file);
    let kinds_map = kind_file.effective();

    let geo_file = geo::geo_path(&root_buf);
    let gazetteer_file = geo::gazetteer_path(&root_buf);
    let sets_file = geo::sets_path(&root_buf);
    let status = geo::status(&geo::StatusInput {
        sets: sets.as_ref(),
        excluded: &excluded.excluded,
        kinds: &kinds_map,
        allowed_kinds: &allowed,
        derived_at: modified_secs(&geo_file),
        gazetteer_at: modified_secs(&gazetteer_file),
        sets_at: modified_secs(&sets_file),
    });

    let fingerprint = [
        geo_file,
        gazetteer_file,
        sets_file,
        geo::excluded_path(&root_buf),
        kinds::kinds_path(&root_buf),
    ]
    .iter()
    .map(|path| file_stamp(path))
    .collect::<Vec<String>>()
    .join("|");

    Ok(GeoStatusView { fingerprint, checked_at: now_iso(), status })
}

/// Resolves a set's member hashes to real file paths so the set can be opened or handed to a viewer.
/// Hashes that no longer correspond to a file on disk are dropped rather than returned as blanks.
#[tauri::command(async)]
fn get_geo_set_images(root: String, set_id: String) -> Result<Vec<ImageView>, String> {
    let root_buf = root_path(&root)?;
    let sets = geo::load_sets(&root_buf).ok_or_else(|| "No geo sets have been built.".to_string())?;
    let set = sets
        .sets
        .iter()
        .find(|candidate| candidate.id == set_id)
        .ok_or_else(|| format!("Set '{set_id}' not found."))?;

    // Consume the scan's images into a by-hash map rather than cloning out of it: `ImageView` is a
    // plain serialize-only view and there is no reason to make it Clone just for this.
    let view = scan_and_reconcile(&root_buf)?;
    let mut by_hash: HashMap<String, ImageView> = view
        .images
        .into_iter()
        .map(|image| (image.hash.clone(), image))
        .collect();
    Ok(set
        .members
        .iter()
        .filter_map(|hash| by_hash.remove(hash))
        .collect())
}

// ---- Set review ---------------------------------------------------------------------------
//
// The backward pass over the forward pipeline: what is wrong with the sets that already exist. See
// `review.rs`. Descriptions are read for set members only (a few thousand small files) rather than
// for the whole library, so opening the panel costs a fraction of a derive.

/// Reads relative path -> hash from the description index and inverts it, so a finding can say
/// which file it is about without a full library scan.
fn description_paths(root: &Path) -> HashMap<String, String> {
    let index_path = root.join(VISION_DESC_DIR_NAME).join(VISION_INDEX_FILE_NAME);
    let Ok(text) = fs::read_to_string(index_path) else {
        return HashMap::new();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&text) else {
        return HashMap::new();
    };
    let Some(by_path) = value.get("byPath").and_then(|value| value.as_object()) else {
        return HashMap::new();
    };
    by_path
        .iter()
        .filter_map(|(path, hash)| Some((hash.as_str()?.to_string(), path.clone())))
        .collect()
}

#[tauri::command(async)]
fn review_geo_sets(root: String) -> Result<review::SetReview, String> {
    let root_buf = root_path(&root)?;
    let geo_file = geo::load_geo(&root_buf)
        .ok_or_else(|| "No geo records yet. Run Derive Geo first.".to_string())?;
    let sets = geo::load_sets(&root_buf)
        .ok_or_else(|| "No country sets have been built yet.".to_string())?;
    let kind_file = kinds::load_kinds(&root_buf);
    let kinds_map = kind_file.effective();
    let allowed = kinds::allowed_kinds(&kind_file);
    let mut group_titles: Vec<String> = Vec::new();
    let mut plan_groups: HashMap<String, usize> = HashMap::new();
    for group in load_chunk_plan(&root_buf).map(|plan| plan.groups).unwrap_or_default() {
        plan_groups.extend(group.member_hashes.into_iter().map(|hash| (hash, group_titles.len())));
        group_titles.push(group.title);
    }

    let desc_dir = root_buf.join(VISION_DESC_DIR_NAME);
    let mut members: Vec<&String> = sets
        .sets
        .iter()
        .flat_map(|set| set.members.iter())
        .collect();
    members.sort();
    members.dedup();
    let descriptions: HashMap<String, String> = members
        .into_iter()
        .filter_map(|hash| {
            fs::read_to_string(desc_dir.join(format!("{hash}.txt")))
                .ok()
                .map(|text| (hash.clone(), text))
        })
        .collect();

    let paths = description_paths(&root_buf);
    let input = review::ReviewInput {
        geo: &geo_file,
        sets: &sets,
        kinds: &kinds_map,
        allowed_kinds: &allowed,
        group_titles: &group_titles,
        plan_groups: &plan_groups,
        descriptions: &descriptions,
        paths: &paths,
    };
    Ok(review::review(&input, now_iso()))
}

/// Writes the ticked fixes. Deliberately does NOT re-derive or rebuild: the frontend chains those
/// through the existing commands, so a fix and a rebuild stay separately visible (and separately
/// cancellable) rather than hiding a two-minute pipeline inside a checkbox.
#[tauri::command(async)]
fn apply_geo_review(root: String, fixes: review::ReviewApply) -> Result<review::ReviewApplied, String> {
    let root_buf = root_path(&root)?;
    let _sidecar_lock = SidecarLock::acquire(&root_buf);
    review::apply(&root_buf, &fixes, &now_iso())
}

/// One image behind a worklist title: the hash the frontend resolves against the library it is
/// already holding, plus what the model said about it. That is a hint for the person who decides, no more.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeoLocationImage {
    hash: String,
    description: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct GeoLocationImages {
    /// Every image of the video, even when `images` was capped.
    total: usize,
    images: Vec<GeoLocationImage>,
}

/// The images of the video one worklist title belongs to, so a decision can be made by looking at them
/// instead of guessing at the words.
///
/// Returns hashes rather than resolved paths: the frontend is already holding the scanned library.
#[tauri::command(async)]
fn get_geo_location_images(
    root: String,
    location: String,
    limit: usize,
) -> Result<GeoLocationImages, String> {
    let root_buf = root_path(&root)?;
    let Some(plan) = load_chunk_plan(&root_buf) else {
        return Ok(GeoLocationImages { total: 0, images: Vec::new() });
    };
    let mut hashes = geo::images_of_video(&source_groups(&plan), &location);
    let total = hashes.len();
    // Sorted, so "the third one" stays the third one every time the strip is opened.
    hashes.sort();
    if limit > 0 {
        hashes.truncate(limit);
    }
    let desc_dir = root_buf.join(VISION_DESC_DIR_NAME);
    let images = hashes
        .into_par_iter()
        .map(|hash| {
            let description = fs::read_to_string(desc_dir.join(format!("{hash}.txt"))).unwrap_or_default();
            GeoLocationImage { hash, description }
        })
        .collect();
    Ok(GeoLocationImages { total, images })
}

/// The hand-decision table, so the worklist can show what each title has already been
/// decided to mean — including decisions made by editing the file directly.
#[tauri::command(async)]
fn get_geo_overrides(root: String) -> Result<BTreeMap<String, Option<String>>, String> {
    let root_buf = root_path(&root)?;
    Ok(geo::overrides(&root_buf))
}

/// Decide one worklist line in place. Writing the gazetteer is the whole fix — the decision only
/// reaches the records on the next derive, which is why the UI counts undrived decisions.
#[tauri::command(async)]
fn set_geo_override(
    root: String,
    location: String,
    action: String,
    country: Option<String>,
) -> Result<BTreeMap<String, Option<String>>, String> {
    let root_buf = root_path(&root)?;
    let _sidecar_lock = SidecarLock::acquire(&root_buf);
    geo::set_override(&root_buf, &location, &action, country.as_deref())
}

/// Opens the gazetteer in whatever the OS associates with .json — for bulk edits and for the parts
/// the worklist UI does not cover (`fictionTitlePatterns`).
#[tauri::command]
fn open_geo_gazetteer(root: String) -> Result<(), String> {
    let root_buf = root_path(&root)?;
    let path = geo::gazetteer_path(&root_buf);
    if !path.exists() {
        // Nothing to open before the first derive; write the empty template so the file always
        // exists once asked for.
        geo::save_gazetteer(&root_buf, &geo::Gazetteer::default())?;
    }
    open_image(path.to_string_lossy().to_string())
}

// The selectors behind both `Analyze New`'s pre-count and the passes themselves. What is pinned
// here is mostly *what does NOT count as new*: every one of these is a way the number on screen
// could quietly disagree with the run that follows it.
#[cfg(test)]
mod pending_selection_tests {
    use super::*;

    fn image(hash: &str, relative_path: &str, folder: &str) -> ImageView {
        ImageView {
            hash: hash.to_string(),
            path: format!("D:/library/{relative_path}"),
            thumbnail_path: None,
            relative_path: relative_path.to_string(),
            name: relative_path.rsplit('/').next().unwrap_or(relative_path).to_string(),
            source_folder: folder.to_string(),
            size: 1,
            modified_ms: 1,
            category: None,
            classified_by: None,
            classified_at: None,
            ocr_word_count: None,
            ocr_text_area_ratio: None,
            ocr_text_chars: None,
            nsfw_score: None,
            nsfw_labels: None,
            suggestive_score: None,
            video_title: None,
            vision_desc_chars: None,
            rating: None,
            kind: None,
            level: None,
            title: None,
            mark: None,
            private: None,
            money: None,
        }
    }

    fn library_view(images: Vec<ImageView>, folders: &[&str]) -> LibraryView {
        LibraryView {
            root: "D:/library".to_string(),
            source_pattern_preset: None,
            source_pattern_regex: None,
            ocr_word_threshold: 20,
            ocr_area_threshold: 0.1,
            nsfw_score_threshold: DEFAULT_NSFW_THRESHOLD,
            suggestive_score_threshold: DEFAULT_SUGGESTIVE_THRESHOLD,
            ratings_in_use: false,
            types: Vec::new(),
            source_folders: folders
                .iter()
                .map(|name| SourceFolderView {
                    name: name.to_string(),
                    relative_path: name.to_string(),
                    is_manual: false,
                    image_count: 0,
                    included_in_analysis: true,
                })
                .collect(),
            categories: vec![],
            unclassified_count: 0,
            images,
            pending: PendingAnalysis::default(),
        }
    }

    /// The frontend's side of the mask table: sum the buckets that intersect the ticked passes.
    fn new_images_for(pending: &PendingAnalysis, selection: usize) -> usize {
        pending
            .by_pass_mask
            .iter()
            .enumerate()
            .filter(|(mask, _)| mask & selection != 0)
            .map(|(_, count)| count)
            .sum()
    }

    fn hashes(images: &[&ImageView]) -> Vec<String> {
        images.iter().map(|image| image.hash.clone()).collect()
    }

    #[test]
    fn a_scanned_but_untitled_frame_is_not_pending_for_video_dedup() {
        // `Some("")` means "we looked and there was no video marker". Treating it as pending would
        // re-OCR the title strip of every standalone screenshot on every single run.
        let mut config = LibraryConfig::default();
        config.images.insert("scanned".to_string(), ImageRecord {
            video_title: Some(String::new()),
            ..Default::default()
        });
        config.images.insert("titled".to_string(), ImageRecord {
            video_title: Some("Some Video".to_string()),
            ..Default::default()
        });
        let view = library_view(
            vec![
                image("scanned", "2026-01/a.png", "2026-01"),
                image("titled", "2026-01/b.png", "2026-01"),
                image("fresh", "2026-01/c.png", "2026-01"),
            ],
            &["2026-01"],
        );

        // With the Korean OCR pack installed, a TITLED frame still owes its Korean reading
        // (`title_reading_pending`) — the untitled one never does, which is the point here.
        let mut pending = hashes(&pending_chunk(&view, &config, false));
        pending.sort();
        let expected = if ocr::korean_ocr_available() { vec!["fresh", "titled"] } else { vec!["fresh"] };
        assert_eq!(pending, expected);
        assert_eq!(pending_chunk(&view, &config, true).len(), 3, "force takes everything");
    }

    #[test]
    fn excluded_folders_and_categories_drop_out_of_every_pass() {
        let mut config = LibraryConfig::default();
        config.excluded_analysis_folders = vec!["skipme".to_string()];
        config.excluded_analysis_categories = vec!["High Text".to_string()];
        config.images.insert("categorized".to_string(), ImageRecord {
            category: Some("High Text".to_string()),
            ..Default::default()
        });
        let view = library_view(
            vec![
                image("kept", "2026-01/a.png", "2026-01"),
                image("infolder", "skipme/b.png", "skipme"),
                image("categorized", "2026-01/c.png", "2026-01"),
            ],
            &["2026-01", "skipme"],
        );

        assert_eq!(hashes(&pending_text(&view, &config, false)), vec!["kept"]);
        assert_eq!(hashes(&pending_nsfw(&view, &config, false)), vec!["kept"]);
        assert_eq!(hashes(&pending_text_extraction(&view, &config, false)), vec!["kept"]);
        assert_eq!(hashes(&pending_chunk(&view, &config, false)), vec!["kept"]);
        assert!(analysis_has_included_folder(&view, &config));
    }

    /// The viewers set only the mark: the category still says Low Text, or Explicit.
    #[test]
    fn a_marked_image_drops_out_like_its_older_category() {
        let mut config = LibraryConfig::default();
        config.excluded_analysis_categories = vec!["Low quality".to_string()];
        config.images.insert("explicit".to_string(), ImageRecord { category: Some(EXPLICIT_CATEGORY.to_string()), ..Default::default() });
        let marked = |hash: &str, mark: &str| ImageView {
            mark: Some(mark.to_string()),
            ..image(hash, &format!("2026-01/{hash}.png"), "2026-01")
        };
        let view = library_view(
            vec![image("kept", "2026-01/a.png", "2026-01"), marked("bad", "low quality"), marked("explicit", "low quality"), marked("pinned", "previously pinned")],
            &["2026-01"],
        );
        assert_eq!(hashes(&pending_text(&view, &config, false)), vec!["kept", "pinned"]);
        let (pending, skips) = pending_vision(&view, &config, None, false);
        assert_eq!((pending.len(), skips.category), (2, 2));
        config.excluded_analysis_categories.clear();
        assert_eq!(pending_vision(&view, &config, None, false).0.len(), 4);
    }

    #[test]
    fn a_library_with_every_folder_excluded_is_not_the_same_as_a_finished_one() {
        let mut config = LibraryConfig::default();
        config.excluded_analysis_folders = vec!["2026-01".to_string()];
        let view = library_view(vec![image("a", "2026-01/a.png", "2026-01")], &["2026-01"]);
        assert!(!analysis_has_included_folder(&view, &config));

        // A library with no source folders at all is analyzed out of the root, not excluded.
        let rootonly = library_view(vec![image("a", "a.png", ROOT_SOURCE_FOLDER)], &[]);
        assert!(analysis_has_included_folder(&rootonly, &LibraryConfig::default()));
    }

    #[test]
    fn describe_leaves_quarantined_images_out_unless_forced() {
        let mut config = LibraryConfig::default();
        config.images.insert("crasher".to_string(), ImageRecord {
            nsfw_score: Some(0.0),
            vision_quarantined_at: Some("2026-09-15T08:00:00Z".to_string()),
            ..Default::default()
        });
        config.images.insert("fine".to_string(), ImageRecord {
            nsfw_score: Some(0.0),
            ..Default::default()
        });
        let view = library_view(
            vec![image("crasher", "2026-01/a.png", "2026-01"), image("fine", "2026-01/b.png", "2026-01")],
            &["2026-01"],
        );

        let (pending, skips) = pending_vision(&view, &config, None, false);
        let hashes: Vec<&str> = pending.iter().map(|image| image.hash.as_str()).collect();
        assert_eq!(hashes, vec!["fine"]);
        assert_eq!(skips.quarantined, 1, "the skip has to be countable, like every other reason");

        let (forced, _) = pending_vision(&view, &config, None, true);
        assert_eq!(forced.len(), 2, "a forced re-describe is a person asking, so it tries the crasher too");
    }

    /// Everything without a record is Describe's work, in the order that matters: new captures, then
    /// what NudeNet hinted at, then the described backlog, then a video's surplus frames.
    #[test]
    fn describe_takes_every_unrated_image_most_useful_first() {
        let mut config = LibraryConfig::default();
        config.excluded_analysis_categories = vec!["Low quality".to_string(), EXPLICIT_CATEGORY.to_string()];
        let described = |score: f32| ImageRecord {
            nsfw_score: Some(score),
            vision_desc_chars: Some(400),
            ..Default::default()
        };
        for (hash, record) in [
            ("surplus", ImageRecord { nsfw_score: Some(0.0), ..Default::default() }),
            ("backlog", described(0.0)),
            ("hinted", described(0.06)),
            // Explicit is switched off for analysis, as in the live library — and still gets rated.
            ("explicit", ImageRecord { category: Some(EXPLICIT_CATEGORY.to_string()), ..described(0.99) }),
            ("lowquality", ImageRecord { category: Some("Low quality".to_string()), ..described(0.0) }),
            ("rated", described(0.0)),
            ("refused", described(0.0)),
        ] {
            config.images.insert(hash.to_string(), record);
        }
        config.ratings = Some(Arc::new(
            [("rated", Rating::Safe), ("refused", Rating::Refused)]
                .into_iter()
                .map(|(hash, rating)| (hash.to_string(), records::Rated { rating, kpop: false, yoga: false }))
                .collect(),
        ));
        let names = ["surplus", "backlog", "hinted", "explicit", "lowquality", "rated", "refused", "new"];
        let view = library_view(
            names.iter().map(|name| image(name, &format!("2026-01/{name}.png"), "2026-01")).collect(),
            &["2026-01"],
        );
        let plan = ChunkPlan {
            version: 1,
            generated_at: "2026-01-01T00:00:00Z".to_string(),
            samples_per_group: 1,
            groups: vec![chunker::ChunkGroup {
                title: "Some Video".to_string(),
                member_hashes: vec!["backlog".to_string(), "surplus".to_string()],
                selected_hashes: vec!["backlog".to_string()],
            }],
        };

        let (pending, skips) = pending_vision(&view, &config, Some(&plan), false);
        let order: Vec<&str> = pending.iter().map(|image| image.hash.as_str()).collect();
        assert_eq!(order.len(), 5, "{order:?}");
        assert_eq!(order[0], "new", "an image NudeNet has never seen is not held back any more");
        assert_eq!(HashSet::from([order[1], order[2]]), HashSet::from(["hinted", "explicit"]));
        assert_eq!(order[3..], ["backlog", "surplus"]);
        assert_eq!(skips.category, 1, "Low quality stays switched off");

        let (forced, _) = pending_vision(&view, &config, Some(&plan), true);
        assert_eq!(forced.len(), 7, "a forced run asks again, the refused one included");
    }

    #[test]
    fn the_mask_table_answers_a_tick_combination_as_a_union_not_a_sum() {
        // "a" is new to Explicit and Text both; "b" only to Text. Ticking both must read as two
        // images to analyze, not three — the whole reason the counts ship as a table of masks.
        let mut config = LibraryConfig::default();
        config.images.insert("a".to_string(), ImageRecord {
            video_title: Some(String::new()),
            ocr_text_chars: Some(0),
            ..Default::default()
        });
        config.images.insert("b".to_string(), ImageRecord {
            nsfw_score: Some(0.0),
            video_title: Some(String::new()),
            ocr_text_chars: Some(0),
            ..Default::default()
        });
        let view = library_view(
            vec![
                image("a", "2026-01/a.png", "2026-01"),
                image("b", "2026-01/b.png", "2026-01"),
            ],
            &["2026-01"],
        );

        let pending = pending_analysis(&view, &config, None);
        assert_eq!(new_images_for(&pending, PASS_BIT_NSFW), 1);
        assert_eq!(new_images_for(&pending, PASS_BIT_TEXT), 2);
        assert_eq!(new_images_for(&pending, PASS_BIT_NSFW | PASS_BIT_TEXT), 2, "union, not 3");
        assert_eq!(new_images_for(&pending, PASS_BIT_CHUNK), 0);
        assert_eq!(pending.by_pass_mask.iter().sum::<usize>(), view.images.len(), "every image lands in exactly one bucket");
        assert_eq!(pending.eligible_images, 2);
    }

    #[test]
    fn the_mask_table_leaves_out_what_no_pass_would_touch() {
        // An image in an excluded folder is in bucket 0 with the finished ones: counted as a real
        // image, never as work. Nothing the readout adds up can include it.
        let mut config = LibraryConfig::default();
        config.excluded_analysis_folders = vec!["skipme".to_string()];
        let view = library_view(
            vec![
                image("kept", "2026-01/a.png", "2026-01"),
                image("dropped", "skipme/b.png", "skipme"),
            ],
            &["2026-01", "skipme"],
        );

        let pending = pending_analysis(&view, &config, None);
        assert_eq!(pending.eligible_images, 1);
        assert_eq!(new_images_for(&pending, PASS_MASK_COUNT - 1), 1, "every pass ticked still finds one");
        assert_eq!(pending.by_pass_mask[0], 1, "the excluded image sits in the no-work bucket");
    }

    #[test]
    fn duplicates_are_two_images_to_analyze_even_though_they_share_a_hash() {
        // The pre-count's "new images" number is a union over passes, and it counts files: both
        // copies of a duplicate are read, so counting by hash would under-report the run.
        let config = LibraryConfig::default();
        let view = library_view(
            vec![
                image("same", "2026-01/a.png", "2026-01"),
                image("same", "2026-02/a.png", "2026-02"),
            ],
            &["2026-01", "2026-02"],
        );

        let pending = pending_nsfw(&view, &config, false);
        assert_eq!(pending.len(), 2);
        let files: std::collections::HashSet<&str> =
            pending.iter().map(|image| image.relative_path.as_str()).collect();
        assert_eq!(files.len(), 2);
    }

    /// The same selectors over a real library, printed rather than asserted. Read-only on purpose:
    /// it reconstructs the view from the records already in the sidecar instead of scanning, so it
    /// can be run while a pass is mid-flight — a scan would save the sidecar back and the running
    /// pass would erase it. The cost of not scanning is that images added since the last scan are
    /// missing and records for deleted files linger, so treat the numbers as close, not exact.
    ///
    /// `ICAT_LIBRARY=<root> cargo test pending_counts_against_real_library -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn pending_counts_against_real_library() {
        let Ok(root) = std::env::var("ICAT_LIBRARY") else {
            eprintln!("set ICAT_LIBRARY to a library root");
            return;
        };
        let root = PathBuf::from(root);
        let config = load_library_config(&root);
        assert!(!config.images.is_empty(), "no records in {}", sidecar_path(&root).display());

        let images: Vec<ImageView> = config
            .images
            .iter()
            .map(|(hash, record)| {
                let relative = record.last_known_path.clone();
                let folder = record_source_folder(&relative).to_string();
                let mut view = image(hash, &relative, &folder);
                view.category = record.category.clone();
                view.ocr_word_count = record.ocr_word_count;
                view.ocr_text_chars = record.ocr_text_chars;
                view.nsfw_score = record.nsfw_score;
                view.video_title = record.video_title.clone();
                view.vision_desc_chars = record.vision_desc_chars;
                view
            })
            .collect();
        let folders: Vec<String> = images
            .iter()
            .map(|image| image.source_folder.clone())
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .collect();
        let view = library_view(images, &folders.iter().map(String::as_str).collect::<Vec<_>>());
        let plan = load_chunk_plan(&root);

        let (vision, skips) = pending_vision(&view, &config, plan.as_ref(), false);
        println!("{} records, folders included: {}", view.images.len(), analysis_has_included_folder(&view, &config));
        println!("  Explicit     {}", pending_nsfw(&view, &config, false).len());
        println!("  Video Dedup  {}", pending_chunk(&view, &config, false).len());
        println!("  Text         {}", pending_text(&view, &config, false).len());
        println!("  Extract Text {}", pending_text_extraction(&view, &config, false).len());
        println!("  Describe     {}  (skipped: {} omitted categories)", vision.len(), skips.category);
    }

    #[test]
    fn ocr_word_count_leaves_explicit_images_alone_but_extraction_does_not() {
        let mut config = LibraryConfig::default();
        config.images.insert("explicit".to_string(), ImageRecord {
            nsfw_score: Some(0.99),
            ..Default::default()
        });
        let view = library_view(
            vec![
                image("explicit", "2026-01/a.png", "2026-01"),
                image("safe", "2026-01/b.png", "2026-01"),
            ],
            &["2026-01"],
        );

        assert_eq!(hashes(&pending_text(&view, &config, false)), vec!["safe"]);
        assert_eq!(pending_text_extraction(&view, &config, false).len(), 2);
    }
}

// Where the K-pop category sits in `reclassify_text_categories`: below a hand sort and Explicit,
// above Low Text, never over High Text — and assigned once, so `classified_at` stays put.
#[cfg(test)]
mod kpop_classification_tests {
    use super::*;

    /// A screenshot captured at `secs` past 12:00:00 on 2026-10-18, with its OCR stats and titles.
    fn frame(secs: u32, low_text: bool, english: Option<&str>) -> ImageRecord {
        ImageRecord {
            last_known_path: format!("Screenshots 10-2026/screenshot_20261018_12{:02}{:02}_000_window.png", secs / 60, secs % 60),
            ocr_word_count: Some(if low_text { 5 } else { 500 }),
            ocr_text_area_ratio: Some(if low_text { 0.01 } else { 0.4 }),
            nsfw_score: Some(0.0),
            video_title: english.map(str::to_string),
            ..Default::default()
        }
    }

    fn category(config: &LibraryConfig, hash: &str) -> (Option<String>, Option<String>) {
        let record = &config.images[hash];
        (record.category.clone(), record.classified_by.clone())
    }

    #[test]
    fn kpop_takes_low_text_only_and_yields_to_manual_and_explicit() {
        let mv = Some("(1) aespa 'LEMONADE MV");
        let mut config = LibraryConfig::default();
        config.images.insert("low".into(), frame(0, true, mv));
        config.images.insert("high".into(), frame(1, false, mv));
        let mut explicit = frame(2, true, mv);
        explicit.nsfw_score = Some(0.99);
        config.images.insert("explicit".into(), explicit);
        let mut manual = frame(3, true, mv);
        manual.category = Some("Previously pinned".into());
        manual.classified_by = Some("manual".into());
        config.images.insert("manual".into(), manual);
        config.images.insert("drive".into(), frame(4, true, Some("Driving in Bulgaria BG 4K")));

        reclassify_text_categories(&mut config);

        assert_eq!(category(&config, "low"), (Some("K-pop".into()), Some("auto-kpop".into())));
        assert_eq!(category(&config, "high").0.as_deref(), Some(HIGH_TEXT_CATEGORY), "High Text stays High Text");
        assert_eq!(category(&config, "explicit").0.as_deref(), Some(EXPLICIT_CATEGORY));
        assert_eq!(category(&config, "manual").0.as_deref(), Some("Previously pinned"));
        assert_eq!(category(&config, "drive").0.as_deref(), Some(LOW_TEXT_CATEGORY));
        assert!(config.categories.iter().any(|name| name == "K-pop"));
    }

    // Suggestive sits right under Explicit: it takes K-pop and High Text frames as Explicit does,
    // yields to a hand sort and to Explicit, and reads scores stored before the field existed back
    // out of the labels.
    #[test]
    fn suggestive_sits_between_explicit_and_kpop() {
        let mv = Some("(1) aespa 'LEMONADE MV");
        let mut config = LibraryConfig::default();
        let mut covered = frame(0, true, mv);
        covered.suggestive_score = Some(0.62);
        config.images.insert("covered".into(), covered);
        let mut high = frame(1, false, None);
        high.suggestive_score = Some(0.7);
        config.images.insert("high".into(), high);
        let mut legacy = frame(2, true, None);
        legacy.nsfw_labels = Some(vec!["top FACE_FEMALE 90%".into(), "top BUTTOCKS_COVERED 55%".into()]);
        config.images.insert("legacy".into(), legacy);
        let mut weak_explicit = frame(3, true, None);
        weak_explicit.nsfw_score = Some(0.3);
        config.images.insert("weak".into(), weak_explicit);
        let mut both = frame(4, true, None);
        both.nsfw_score = Some(0.99);
        both.suggestive_score = Some(0.9);
        config.images.insert("both".into(), both);
        let mut manual = frame(5, true, None);
        manual.suggestive_score = Some(0.9);
        manual.category = Some("Previously pinned".into());
        manual.classified_by = Some("manual".into());
        config.images.insert("manual".into(), manual);
        config.images.insert("kpop".into(), frame(6, true, mv));
        config.suggestive_score_threshold = Some(0.3);

        reclassify_nsfw_categories(&mut config);
        reclassify_text_categories(&mut config);

        let suggestive = (Some(SUGGESTIVE_CATEGORY.to_string()), Some(CLASSIFIED_BY_SUGGESTIVE.to_string()));
        assert_eq!(category(&config, "covered"), suggestive, "over K-pop");
        assert_eq!(category(&config, "high"), suggestive, "over High Text");
        assert_eq!(category(&config, "legacy"), suggestive, "read back from the labels");
        assert_eq!(category(&config, "weak"), suggestive, "an explicit score short of Explicit");
        assert_eq!(category(&config, "both").0.as_deref(), Some(EXPLICIT_CATEGORY));
        assert_eq!(category(&config, "manual").0.as_deref(), Some("Previously pinned"));
        assert_eq!(category(&config, "kpop").0.as_deref(), Some("K-pop"));

        // Raised past every score: each Suggestive image goes back to the text rules.
        config.suggestive_score_threshold = Some(0.95);
        reclassify_nsfw_categories(&mut config);
        reclassify_text_categories(&mut config);
        assert_eq!(category(&config, "covered").0.as_deref(), Some("K-pop"));
        assert_eq!(category(&config, "high").0.as_deref(), Some(HIGH_TEXT_CATEGORY));
        assert_eq!(category(&config, "legacy").0.as_deref(), Some(LOW_TEXT_CATEGORY));
        assert!(config.categories.iter().any(|name| name == SUGGESTIVE_CATEGORY));
    }

    #[test]
    fn untitled_frames_between_kpop_frames_are_filled_once() {
        let mv = Some("IVE 'XOXZ' MV");
        let mut config = LibraryConfig::default();
        config.images.insert("a".into(), frame(0, true, mv));
        config.images.insert("gap".into(), frame(5, true, Some(""))); // scanned, no title
        config.images.insert("unread".into(), frame(6, true, None)); // not scanned yet: not evidence
        config.images.insert("b".into(), frame(10, true, mv));
        config.images.insert("after".into(), frame(20, true, Some(""))); // nothing K-pop after it

        reclassify_text_categories(&mut config);
        assert_eq!(category(&config, "gap").0.as_deref(), Some("K-pop"));
        assert_eq!(category(&config, "unread").0.as_deref(), Some(LOW_TEXT_CATEGORY));
        assert_eq!(category(&config, "after").0.as_deref(), Some(LOW_TEXT_CATEGORY));

        // A second save must not touch the stamp: the dashboard reads `classified_at` as "changed".
        let stamped = config.images["gap"].classified_at.clone();
        config.images.get_mut("gap").unwrap().classified_at = Some("sentinel".into());
        reclassify_text_categories(&mut config);
        assert_eq!(config.images["gap"].classified_at.as_deref(), Some("sentinel"));
        assert!(stamped.is_some());
    }

    #[test]
    fn the_korean_reading_counts_and_a_removed_name_releases_its_frames() {
        let mut config = LibraryConfig::default();
        let mut everland = frame(0, true, Some("IVE ForEVER I with EVERLAND"));
        everland.video_title_ko = Some("IVE와 함께 ForEVER | with EVERLAND".into());
        config.images.insert("everland".into(), everland);
        config.images.insert("newgroup".into(), frame(500, true, Some("Some Rookies Live Stage")));
        config.kpop_extra_terms = vec!["Some Rookies".into()];

        reclassify_text_categories(&mut config);
        assert_eq!(category(&config, "everland").0.as_deref(), Some("K-pop"));
        assert_eq!(category(&config, "newgroup").0.as_deref(), Some("K-pop"));

        config.kpop_extra_terms.clear();
        reclassify_text_categories(&mut config);
        assert_eq!(category(&config, "newgroup"), (Some(LOW_TEXT_CATEGORY.into()), Some("auto".into())));
    }

    fn cues(entries: &[(&str, &str)]) -> Arc<desc_cues::CueMap> {
        Arc::new(entries.iter().map(|(hash, text)| (hash.to_string(), desc_cues::parse(text))).collect())
    }

    // An app or web page with too few words for High Text is High Text anyway, and a picture of
    // footage is not, whatever window it sits in.
    #[test]
    fn ui_screens_are_high_text_however_few_words() {
        let mut config = LibraryConfig::default();
        config.images.insert("chat".into(), frame(0, true, None));
        config.images.insert("video".into(), frame(1, true, None));
        config.images.insert("plain".into(), frame(2, true, None));
        config.desc_cues = Some(cues(&[
            ("chat", "This is a screenshot of the Grok Chat application interface. The main chat area is empty."),
            ("video", "This is a screenshot of a web browser playing a driving video on a highway."),
        ]));
        reclassify_text_categories(&mut config);
        assert_eq!(
            category(&config, "chat"),
            (Some(HIGH_TEXT_CATEGORY.into()), Some(ui_screen::CLASSIFIED_BY_UI.into()))
        );
        assert_eq!(category(&config, "video").0.as_deref(), Some(LOW_TEXT_CATEGORY));
        assert_eq!(category(&config, "plain").0.as_deref(), Some(LOW_TEXT_CATEGORY));
    }

    // Mosaic sits under Explicit and over Suggestive, K-pop and both text categories, and lets go
    // when a re-describe no longer reads as one.
    #[test]
    fn mosaic_sits_under_explicit_and_over_the_rest() {
        let grid = "This image is a 4x4 grid collage consisting of sixteen different images.";
        let mv = Some("(1) aespa 'LEMONADE MV");
        let mut config = LibraryConfig::default();
        config.images.insert("low".into(), frame(0, true, None));
        config.images.insert("high".into(), frame(1, false, None));
        config.images.insert("kpop".into(), frame(2, true, mv));
        let mut suggestive = frame(3, true, None);
        suggestive.suggestive_score = Some(0.9);
        config.images.insert("suggestive".into(), suggestive);
        let mut explicit = frame(4, true, None);
        explicit.nsfw_score = Some(0.99);
        config.images.insert("explicit".into(), explicit);
        let mut manual = frame(5, true, None);
        manual.category = Some("Previously pinned".into());
        manual.classified_by = Some("manual".into());
        config.images.insert("manual".into(), manual);
        config.images.insert("plain".into(), frame(6, true, None));
        let hashes = ["low", "high", "kpop", "suggestive", "explicit", "manual"];
        let mut entries: Vec<(&str, &str)> = hashes.iter().map(|hash| (*hash, grid)).collect();
        entries.push(("plain", "This is a screenshot of a YouTube video featuring two distinct scenes."));
        config.desc_cues = Some(cues(&entries));

        reclassify_nsfw_categories(&mut config);
        reclassify_text_categories(&mut config);

        let mosaic = (Some(mosaic::MOSAIC_CATEGORY.to_string()), Some(mosaic::CLASSIFIED_BY_MOSAIC.to_string()));
        for hash in ["low", "high", "kpop", "suggestive"] {
            assert_eq!(category(&config, hash), mosaic, "{hash}");
        }
        assert_eq!(category(&config, "explicit").0.as_deref(), Some(EXPLICIT_CATEGORY));
        assert_eq!(category(&config, "manual").0.as_deref(), Some("Previously pinned"));
        assert_eq!(category(&config, "plain").0.as_deref(), Some(LOW_TEXT_CATEGORY), "two scenes is not a mosaic");
        assert!(config.categories.iter().any(|name| name == mosaic::MOSAIC_CATEGORY));

        // Re-described as a single picture: each one goes back to what the other rules say.
        let single = "This is a video still from a music video featuring four women dancing.";
        config.desc_cues = Some(cues(&hashes.iter().map(|hash| (*hash, single)).collect::<Vec<_>>()));
        reclassify_nsfw_categories(&mut config);
        reclassify_text_categories(&mut config);
        assert_eq!(category(&config, "low").0.as_deref(), Some(LOW_TEXT_CATEGORY));
        assert_eq!(category(&config, "high").0.as_deref(), Some(HIGH_TEXT_CATEGORY));
        assert_eq!(category(&config, "kpop").0.as_deref(), Some("K-pop"));
        assert_eq!(category(&config, "suggestive").0.as_deref(), Some(SUGGESTIVE_CATEGORY));
    }

    #[test]
    fn the_description_reads_the_title_the_band_garbled() {
        let mut config = LibraryConfig::default();
        // OCR kept only the tail; the vision model quoted the whole title.
        config.images.insert("nmixx".into(), frame(0, true, Some("e e e (See that?)\" M/V x")));
        config.images.insert("crayon".into(), frame(500, true, Some("")));
        config.images.insert("drive".into(), frame(1000, true, Some("")));
        config.desc_cues = Some(cues(&[
            ("nmixx", "\"NMIXX(엔믹스) '별별별 (See that?)' M/V - YouTube\"\n\nThis is a video still from a music video."),
            ("crayon", "This is an album cover photo for the K-pop group Crayon Pop. Five women pose."),
            // The song plays in another tab; the picture is a motorcycle video.
            ("drive", "\"FM - Crayon Pop - Deezer\", \"YouTube\", \"The Consumerism Slop Epic...\"\n\nThis is a screenshot of a YouTube video showing a motorcycle dashboard."),
        ]));
        let reasons = reclassify_text_categories(&mut config);
        assert_eq!(category(&config, "nmixx").0.as_deref(), Some("K-pop"));
        assert_eq!(category(&config, "crayon").0.as_deref(), Some("K-pop"));
        assert_eq!(reasons.get("crayon"), Some(&KpopReason::Lead));
        assert_eq!(category(&config, "drive").0.as_deref(), Some(LOW_TEXT_CATEGORY), "a soundtrack tab is not the picture");
    }

    #[test]
    fn a_video_the_descriptions_identify_takes_its_undescribed_frames() {
        let title = Some("(2) cLce,qæAl) - 'HELICOPTER' Official Music Video");
        let mut config = LibraryConfig::default();
        for (index, hash) in ["d1", "d2", "u1", "u2"].iter().enumerate() {
            config.images.insert(hash.to_string(), frame(index as u32 * 1000, true, title));
        }
        let described = "\"(2) CLC(씨엘씨) - 'HELICOPTER' Official Music Video - YouTube\"\n\nThis is a video still from a music video.";
        config.desc_cues = Some(cues(&[("d1", described), ("d2", described)]));
        let reasons = reclassify_text_categories(&mut config);
        for hash in ["d1", "d2", "u1", "u2"] {
            assert_eq!(category(&config, hash).0.as_deref(), Some("K-pop"), "{hash}");
        }
        assert_eq!(reasons.get("u1"), Some(&KpopReason::SameVideo));
    }

    #[test]
    fn a_frame_sorted_into_kpop_by_hand_teaches_its_title() {
        let root = std::env::temp_dir().join(format!("icat-learn-{}", std::process::id()));
        let _ = fs::create_dir_all(&root);
        let mut config = LibraryConfig { root: Some(root.clone()), desc_cues: Some(cues(&[])), ..LibraryConfig::default() };
        let title = Some("Official Dance (We So Alive Ver.)");
        let mut sorted = frame(0, true, title);
        sorted.category = Some("K-pop".into());
        sorted.classified_by = Some("manual".into());
        config.images.insert("sorted".into(), sorted);
        config.images.insert("same".into(), frame(1500, true, title));
        config.images.insert("other".into(), frame(3000, true, Some("Driving in Davao City 4K")));

        let (learned, joined) = learn_from_hand_sorting(&root, &mut config).unwrap();
        assert_eq!(learned, vec!["Official Dance (We So Alive Ver.)".to_string()]);
        assert_eq!(joined, vec!["same".to_string()]);
        assert_eq!(category(&config, "other").0.as_deref(), Some(LOW_TEXT_CATEGORY));
        assert_eq!(kpop_learned::load(&root).titles.len(), 1, "the list is written beside the sidecar");

        // Taught once: a second hand-sort of the same title adds nothing.
        assert!(learn_from_hand_sorting(&root, &mut config).unwrap().0.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn only_titled_frames_owe_a_korean_reading() {
        let with = |english: Option<&str>, korean: Option<&str>| ImageRecord {
            video_title: english.map(str::to_string),
            video_title_ko: korean.map(str::to_string),
            ..Default::default()
        };
        // Without the pack, only the English reading is ever owed — the behaviour before it existed.
        assert!(title_reading_pending(&with(None, None), false));
        assert!(!title_reading_pending(&with(Some("aespa 'LEMONADE MV"), None), false));
        // With it: titled frames backfill, untitled ones (no site marker) are done.
        assert!(title_reading_pending(&with(Some("aespa 'LEMONADE MV"), None), true));
        assert!(!title_reading_pending(&with(Some(""), None), true));
        assert!(!title_reading_pending(&with(Some("aespa 'LEMONADE MV"), Some("aespa 'LEMONADE' MV")), true));
    }

    /// Diagnostic (env-gated, READ-ONLY): runs the classification over a real library in memory and
    /// prints what would move — never saves. `ICAT_TEST_LIBRARY=<root> cargo test --lib
    /// kpop_dry_run -- --nocapture`.
    #[test]
    fn kpop_dry_run_on_a_real_library() {
        let Ok(root) = std::env::var("ICAT_TEST_LIBRARY") else {
            eprintln!("skipping kpop dry run: ICAT_TEST_LIBRARY not set");
            return;
        };
        let root = Path::new(&root);
        let mut config = load_library_config(root);
        let started = std::time::Instant::now();
        // In memory only: no cue cache written, no learned titles saved.
        refresh_desc_cues(root, &mut config, false);
        eprintln!("description cues: {} in {:?}", config.desc_cues.as_ref().map_or(0, |cues| cues.len()), started.elapsed());
        {
            let matcher = kpop::Matcher::new(&config.kpop_extra_terms);
            let cues = kpop_cues(&config);
            let mut file = kpop_learned::load(root);
            let hand_sorted: Vec<(String, String, [String; 2], String)> = config
                .images
                .iter()
                .filter(|(_, r)| r.category.as_deref() == Some(kpop::KPOP_CATEGORY) && r.classified_by.as_deref() == Some("manual"))
                .map(|(hash, r)| {
                    let described = cues.get(hash).filter(|c| !c.tab_strip).map_or(String::new(), |c| c.title.clone());
                    (
                        hash.clone(),
                        r.last_known_path.clone(),
                        [r.video_title.clone().unwrap_or_default(), r.video_title_ko.clone().unwrap_or_default()],
                        described,
                    )
                })
                .collect();
            let added = kpop_learned::learn(
                &mut file,
                hand_sorted.iter().map(|(hash, path, ocr, described)| kpop_learned::HandSorted {
                    hash,
                    path,
                    ocr: [&ocr[0], &ocr[1]],
                    described,
                }),
                |reading| matcher.matches_any(&[reading]),
                "dry-run",
            );
            for entry in &added {
                eprintln!("would learn ({}): {:?}  ← {:?}", entry.source, entry.title, entry.from_path);
            }
            config.kpop_learned = file.titles;
        }
        let before: HashMap<String, Option<String>> =
            config.images.iter().map(|(hash, record)| (hash.clone(), record.category.clone())).collect();
        let started = std::time::Instant::now();
        reclassify_text_categories(&mut config);
        eprintln!("reclassify over {} records: {:?}", config.images.len(), started.elapsed());

        // What each reason newly took, with the readings behind it — the list to read for false
        // positives before trusting a rule change.
        let (leading, (words, area)) = (LeadingRules::of(&config), ocr_thresholds(&config));
        let reasons = kpop_frames(&config, &leading, words, area);
        let cues = kpop_cues(&config);
        let mut joined: BTreeMap<String, BTreeMap<String, usize>> = BTreeMap::new();
        for (hash, record) in &config.images {
            if record.category.as_deref() != Some(kpop::KPOP_CATEGORY) || before[hash].as_deref() == Some(kpop::KPOP_CATEGORY) {
                continue;
            }
            let reason = reasons.get(hash).map_or("?".to_string(), |reason| format!("{reason:?}"));
            let cue = cues.get(hash);
            let shown = match record.video_title.as_deref().filter(|title| !title.is_empty()) {
                Some(title) => format!("ocr: {title}"),
                None => match cue {
                    Some(cue) if !cue.title.is_empty() => format!("desc{}: {} ¦ {}", if cue.tab_strip { "[tabs]" } else { "" }, cue.title, cue.lead.chars().take(90).collect::<String>()),
                    Some(cue) => format!("lead: {}", cue.lead.chars().take(140).collect::<String>()),
                    None => "(nothing)".to_string(),
                },
            };
            *joined.entry(reason).or_default().entry(shown).or_insert(0) += 1;
        }
        for (reason, shown) in &joined {
            eprintln!("== joined K-pop by {reason}: {} frames", shown.values().sum::<usize>());
            let mut sorted: Vec<_> = shown.iter().collect();
            sorted.sort_by(|a, b| b.1.cmp(a.1));
            for (line, count) in sorted.iter().take(60) {
                eprintln!("{count:>5}  {line}");
            }
        }
        // Near misses: still Low Text, but something in a reading looks K-pop. Read these for rules
        // worth adding (or for the soundtrack-tab cases that are Low Text on purpose).
        let suspicious = Regex::new(r"(?i)\bive\b|triple|crayon|k-?pop|idol|girl group|music video|m/v|\bmv\b|아이브|트리플").unwrap();
        let mut near: BTreeMap<String, usize> = BTreeMap::new();
        for (hash, record) in &config.images {
            if record.category.as_deref() != Some(LOW_TEXT_CATEGORY) {
                continue;
            }
            let ocr = record.video_title.as_deref().unwrap_or("");
            let cue = cues.get(hash);
            let text = format!("{ocr} {} {}", cue.map_or("", |c| c.title.as_str()), cue.map_or("", |c| c.lead.as_str()));
            if suspicious.is_match(&text) {
                let shown = format!(
                    "ocr {ocr:?} · desc{} {:?} ¦ {}",
                    if cue.is_some_and(|c| c.tab_strip) { "[tabs]" } else { "" },
                    cue.map_or(String::new(), |c| c.title.chars().take(90).collect()),
                    cue.map_or(String::new(), |c| c.lead.chars().take(80).collect())
                );
                *near.entry(shown).or_insert(0) += 1;
            }
        }
        let mut near: Vec<_> = near.into_iter().collect();
        near.sort_by(|a, b| b.1.cmp(&a.1));
        eprintln!("== near misses (still Low Text): {} frames", near.iter().map(|(_, n)| n).sum::<usize>());
        for (line, count) in near.iter().take(70) {
            eprintln!("{count:>5}  {line}");
        }
        eprintln!("== left K-pop:");
        for (hash, record) in &config.images {
            if before[hash].as_deref() == Some(kpop::KPOP_CATEGORY) && record.category.as_deref() != Some(kpop::KPOP_CATEGORY) {
                let cue = cues.get(hash);
                eprintln!(
                    "  {} → {:?} · ocr {:?} · desc{} {:?}",
                    record.last_known_path,
                    record.category,
                    record.video_title,
                    if cue.is_some_and(|cue| cue.tab_strip) { "[tabs]" } else { "" },
                    cue.map(|cue| cue.title.chars().take(100).collect::<String>())
                );
            }
        }

        let mut moved: BTreeMap<(String, String), usize> = BTreeMap::new();
        let mut by_title: BTreeMap<String, usize> = BTreeMap::new();
        let mut filled = 0usize;
        for (hash, record) in &config.images {
            let old = before[hash].clone().unwrap_or_else(|| "none".into());
            let new = record.category.clone().unwrap_or_else(|| "none".into());
            if old != new {
                *moved.entry((old, new.clone())).or_insert(0) += 1;
            }
            if new == kpop::KPOP_CATEGORY {
                match record.video_title.as_deref().filter(|title| !title.is_empty()) {
                    Some(title) => *by_title.entry(title.to_string()).or_insert(0) += 1,
                    None => filled += 1,
                }
            }
        }
        eprintln!("moves: {moved:?}");
        eprintln!("K-pop with an OCR title: {} titles / {} frames · without one: {filled}",
            by_title.len(), by_title.values().sum::<usize>());
        let mut tally: BTreeMap<String, usize> = BTreeMap::new();
        for (hash, record) in &config.images {
            if record.category.as_deref() == Some(kpop::KPOP_CATEGORY) {
                let reason = match reasons.get(hash) {
                    Some(KpopReason::Learned(_)) => "Learned".to_string(),
                    Some(reason) => format!("{reason:?}"),
                    None => "hand-sorted".to_string(),
                };
                *tally.entry(reason).or_insert(0) += 1;
            }
        }
        eprintln!("K-pop by reason: {tally:?}");
    }
}

// The Automation panel's queue readout, and the decisions a scheduled run makes from the same
// counts. What is pinned here is the one thing that would be expensive to get wrong: a run that
// calls itself empty and skips work, or a gate taken for a pass that had nothing to do.
#[cfg(test)]
mod scheduled_queue_tests {
    use super::*;

    fn record(path: &str) -> ImageRecord {
        ImageRecord { last_known_path: path.to_string(), ..Default::default() }
    }

    fn config_with(records: &[(&str, ImageRecord)]) -> LibraryConfig {
        let mut config = LibraryConfig::default();
        for (hash, record) in records {
            config.images.insert((*hash).to_string(), record.clone());
        }
        config
    }

    /// The whole reason the queue is built out of records instead of a scan: it has to place each
    /// one in its source folder from the stored path alone, or every folder exclusion is ignored.
    #[test]
    fn a_view_from_records_places_images_in_their_source_folders() {
        let config = config_with(&[
            ("a", record("2026-01/a.png")),
            ("b", record("loose.png")),
        ]);
        let view = library_view_from_records(Path::new("D:/library"), &config);

        let mut folders: Vec<&str> = view.images.iter().map(|image| image.source_folder.as_str()).collect();
        folders.sort_unstable();
        assert_eq!(folders, vec!["2026-01", ROOT_SOURCE_FOLDER]);
    }

    /// A record with no path is not an image anywhere — the scan's own reconciliation treats it the
    /// same way, and counting it would inflate every queue on screen by whatever junk is in the file.
    #[test]
    fn a_record_with_no_path_is_not_an_image() {
        let config = config_with(&[("ghost", ImageRecord::default())]);
        assert!(library_view_from_records(Path::new("D:/library"), &config).images.is_empty());
    }

    /// The counts the panel shows have to be the passes' own answer, not a second implementation of
    /// it. An untouched image is work for every pass, one a pass has finished is not.
    #[test]
    fn queue_counts_come_out_of_the_same_selectors_the_passes_use() {
        let config = config_with(&[
            ("fresh", record("2026-01/fresh.png")),
            (
                "done",
                ImageRecord {
                    last_known_path: "2026-01/done.png".to_string(),
                    nsfw_score: Some(0.01),
                    ocr_word_count: Some(4),
                    ocr_text_chars: Some(9),
                    vision_desc_chars: Some(120),
                    ..Default::default()
                },
            ),
        ]);
        let pending = library_view_from_records(Path::new("D:/library"), &config).pending;

        assert_eq!(pending_for_passes(&pending, PASS_BIT_NSFW), 1);
        assert_eq!(pending_for_passes(&pending, PASS_BIT_OCR), 1);
        // Both: `done` was described before records existed, so it has no content rating yet.
        assert_eq!(pending_for_passes(&pending, PASS_BIT_VISION), 2);
    }

    /// A union, never a sum — the same rule the toolbar's readout follows. An image that is new to
    /// two passes is one image to process, and a queue that double-counts it reads as twice the
    /// night's work.
    #[test]
    fn a_multi_pass_image_counts_once_across_passes() {
        let config = config_with(&[("fresh", record("2026-01/fresh.png"))]);
        let pending = library_view_from_records(Path::new("D:/library"), &config).pending;

        assert_eq!(pending_for_passes(&pending, PASS_BIT_NSFW), 1);
        assert_eq!(pending_for_passes(&pending, PASS_BIT_OCR), 1);
        assert_eq!(pending_for_passes(&pending, PASS_BIT_NSFW | PASS_BIT_OCR), 1, "union, not 2");
        assert_eq!(pending_for_passes(&pending, 0), 0, "no pass ticked is no work");
    }

    #[test]
    fn scheduled_bits_follow_the_toggles() {
        let settings = AppSettings {
            auto_refresh_nsfw: Some(true),
            auto_refresh_text_analysis: Some(false),
            auto_refresh_titles: Some(false),
            auto_refresh_text_extraction: Some(true),
            auto_refresh_vision: Some(true),
            ..Default::default()
        };
        let bits = scheduled_pass_bits(&settings);

        assert_eq!(bits, PASS_BIT_NSFW | PASS_BIT_OCR | PASS_BIT_VISION);
        assert_eq!(pass_keys(bits), vec!["nsfw", "ocr", "vision"]);

        let with_titles = AppSettings { auto_refresh_titles: Some(true), ..settings };
        let bits = scheduled_pass_bits(&with_titles);
        assert_eq!(bits & PASS_BIT_CHUNK, PASS_BIT_CHUNK);
        assert_eq!(pass_keys(bits), vec!["nsfw", "chunk", "ocr", "vision"], "queue order: titles after Text");
    }

    /// Unset must read as the documented defaults, not as "off": every install that predates a
    /// toggle has `None` there, and a queue that reported those passes as unscheduled would say a
    /// run has nothing to do on the exact night it has the most.
    #[test]
    fn unset_toggles_read_as_the_defaults_the_run_uses() {
        assert_eq!(
            scheduled_pass_bits(&AppSettings::default()),
            PASS_BIT_NSFW | PASS_BIT_TEXT | PASS_BIT_CHUNK,
            "Explicit, Text and video titles default on; OCR extraction and Describe default off"
        );
        assert_eq!(title_limit_minutes(&AppSettings::default()), DEFAULT_TITLE_LIMIT_MINUTES, "unset is a limit, not unlimited");
    }

    #[test]
    fn a_run_with_every_queue_empty_has_no_work() {
        let all = ScheduledPasses { nsfw: true, text: true, titles: true, ocr: true, vision: true };
        let empty = PassQueue { eligible: 500, ..PassQueue::default() };
        assert!(!empty.has_work(all));

        let one_pass = PassQueue { ocr: 1, ..PassQueue::default() };
        assert!(one_pass.has_work(ScheduledPasses { ocr: true, ..ScheduledPasses::default() }));
        // Work for a pass this run is not configured to perform is not this run's work.
        assert!(!one_pass.has_work(ScheduledPasses { ocr: false, ..all }));

        let titles = PassQueue { titles: 7, ..PassQueue::default() };
        assert!(titles.has_work(ScheduledPasses { titles: true, ..ScheduledPasses::default() }));
        assert!(!titles.has_work(ScheduledPasses { titles: false, ..all }));
    }

    #[test]
    fn schtasks_csv_row_splits_into_its_three_fields() {
        let fields = split_csv_row("\"ImageCategorizerAutoRefresh\",\"27/08/2026 04:00:00\",\"Ready\"");

        assert_eq!(task_field(&fields, 1).as_deref(), Some("27/08/2026 04:00:00"));
        assert_eq!(task_field(&fields, 2).as_deref(), Some("Ready"));
        // `N/A` is what schtasks prints for a disabled task's next run; showing it verbatim would
        // read as a fault rather than as an absence.
        assert_eq!(task_field(&split_csv_row("\"T\",\"N/A\",\"Disabled\""), 1), None);
        assert_eq!(task_field(&fields, 9), None, "a column Windows did not print is simply absent");
    }
}

// Env-gated harness that runs the real geo derive against a real library and prints the resulting
// coverage, without a GUI or a model. Set ICAT_GEO_LIBRARY to the library root and run
// `cargo test geo_derive_against_real_library -- --ignored --nocapture`. Read-only: it derives in
// memory and writes nothing.
#[cfg(test)]
mod geo_real_library_tests {
    use super::*;

    #[test]
    #[ignore]
    fn geo_derive_against_real_library() {
        let Ok(root) = std::env::var("ICAT_GEO_LIBRARY") else {
            eprintln!("set ICAT_GEO_LIBRARY to a library root");
            return;
        };
        let root = PathBuf::from(root);

        let plan = load_chunk_plan(&root).unwrap_or_default();
        let groups = source_groups(&plan);

        // Which title readings were judged the same video. Merging is the one step here that can
        // silently lose information, so the harness prints its biggest decisions to be eyeballed
        // rather than trusted.
        let titles: Vec<&str> = groups.iter().map(|group| group.title).collect();
        let canonical = geo::canonical_groups(&titles);
        let mut merged: HashMap<usize, Vec<usize>> = HashMap::new();
        for (index, root_index) in canonical.iter().enumerate() {
            merged.entry(*root_index).or_default().push(index);
        }
        let mut biggest: Vec<&Vec<usize>> = merged.values().filter(|list| list.len() > 1).collect();
        biggest.sort_by_key(|list| std::cmp::Reverse(list.len()));
        println!("\nlargest title merges (verify these really are one video each):");
        for list in biggest.iter().take(8) {
            println!("  {} readings:", list.len());
            for index in list.iter().take(4) {
                println!("      {:?}", titles[*index]);
            }
            if list.len() > 4 {
                println!("      … and {} more", list.len() - 4);
            }
        }
        println!();

        let mut gazetteer = geo::load_gazetteer(&root);
        let derived = geo::derive(&groups, &mut gazetteer, None, "test".into());
        let coverage = geo::coverage_view(&root, &derived);
        let stats = &derived.stats;

        println!("images with a title    {}", stats.titled);
        println!("TAGGED TOTAL           {}", stats.tagged_total);
        println!(
            "videos                 {} (from {} title readings — {} were OCR splits)",
            stats.sources,
            stats.source_groups,
            stats.source_groups.saturating_sub(stats.sources)
        );
        println!("videos placed          {}", stats.videos_placed);
        println!("news videos skipped    {}", stats.news_skipped);
        println!("fiction videos skipped {}", stats.fiction_groups_skipped);
        println!("worklist               {} videos, {} images", stats.unplaced_videos, stats.unplaced_images);
        println!("countries seen         {}", stats.countries_seen);
        println!();
        for (tier, count) in &coverage.tiers {
            println!("  tier {tier:<6} {count}");
        }
        println!();
        for cluster in &coverage.clusters {
            let names: Vec<String> = cluster
                .countries
                .iter()
                .filter(|country| country.sources > 0)
                .map(|country| format!("{}:{}", country.name, country.sources))
                .collect();
            println!(
                "{:<28} {}/{} ready | {}",
                cluster.name,
                cluster.ready,
                cluster.total,
                names.join("  ")
            );
        }
        if !coverage.off_reference.is_empty() {
            println!("\noff-reference countries: {:?}", coverage.off_reference);
        }
        println!("\ntop unplaced titles (gazetteer worklist):");
        for entry in coverage.worklist.iter().take(20) {
            println!("  {:>4}  {}", entry.images, entry.location);
        }

        let excluded = geo::load_excluded(&root);
        let kind_file = kinds::load_kinds(&root);
        let allowed = kinds::allowed_kinds(&kind_file);
        let sets = geo::build_sets(
            &derived,
            geo::DEFAULT_SET_SIZE,
            &excluded.excluded,
            &kind_file.effective(),
            &allowed,
            "test".into(),
        );
        let diverse = sets.sets.iter().filter(|set| set.quality == "diverse").count();
        println!(
            "\nsets: {} total, {} diverse, {} limited",
            sets.sets.len(),
            diverse,
            sets.sets.len() - diverse
        );
        for set in sets.sets.iter().take(12) {
            println!(
                "  {:<22} {:>3} images  {:>3} videos  {}",
                set.title, set.size, set.sources, set.quality
            );
        }

        assert!(stats.tagged_total > 0, "the real library should produce geo tags");
    }
}

// Env-gated harness that classifies a sample of REAL descriptions through the configured local
// model and prints scene / kind pairs to eyeball. Proves the prompt before a 7k-image pass commits
// to it. Needs ICAT_GEO_LIBRARY (+ optional ICAT_KIND_SAMPLE, default 40); reads the endpoint,
// model and token from the app's own saved settings so no secret is handled here.
// `cargo test classify_kinds_sample -- --ignored --nocapture`
#[cfg(test)]
mod scan_stop_tests {
    use super::*;
    use std::sync::atomic::AtomicUsize;

    fn temp_root(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("icat-scan-stop-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("temp root");
        root
    }

    /// A 2x2 PNG is enough: the scan only has to see a file it recognizes as an image.
    fn write_image(root: &Path, name: &str) {
        let buffer = image::RgbImage::from_pixel(2, 2, image::Rgb([9u8, 9, 9]));
        buffer.save(root.join(name)).expect("write test image");
    }

    #[test]
    fn a_scan_stopped_part_way_writes_nothing() {
        let root = temp_root("aborts");
        for index in 0..8 {
            write_image(&root, &format!("shot-{index}.png"));
        }

        // Stop after the scan has looked at a couple of entries — the shape of a user pressing
        // Stop during the minutes-long opening scan of a large root.
        let seen = AtomicUsize::new(0);
        let stop_after_two = || seen.fetch_add(1, Ordering::SeqCst) >= 2;

        let outcome = scan_and_reconcile_cancellable(&root, &stop_after_two).expect("scan should not error");
        assert!(outcome.is_none(), "a stopped scan must not hand back a library view");
        assert!(
            !root.join(SIDECAR_FILE_NAME).exists(),
            "a stopped scan must leave the sidecar untouched, so the next run starts over"
        );

        let _ = fs::remove_dir_all(&root);
    }

    /// Runs `meanwhile` once, when the scan has looked at everything in the root itself and gets to its folders —
    /// or to the thumbnails, when it has none.
    fn scan_while(root: &Path, meanwhile: impl Fn() + Sync) -> LibraryView {
        let calls = AtomicUsize::new(0);
        let in_the_root = fs::read_dir(root).unwrap().count();
        let hook = || {
            if calls.fetch_add(1, Ordering::SeqCst) == in_the_root {
                meanwhile();
            }
            false
        };
        scan_and_reconcile_cancellable(root, &hook).unwrap().unwrap()
    }

    fn sorted_library(name: &str) -> (PathBuf, String) {
        let root = temp_root(name);
        write_image(&root, "shot.png");
        fs::write(root.join("other.png"), b"not a picture, and an image file to the scan").unwrap();
        change_library(&root, |config| {
            config.categories = vec!["Maps".into(), "Cats".into()];
            Ok(())
        })
        .unwrap();
        let view = scan_and_reconcile(&root).unwrap();
        let hash = view.images.iter().find(|image| image.name == "shot.png").unwrap().hash.clone();
        (root, hash)
    }

    fn sort_by_hand(root: &Path, hash: &str, category: &str) {
        assign_category(root.to_string_lossy().into_owned(), hash.to_string(), Some(category.to_string())).unwrap();
    }

    #[test]
    fn a_moved_image_stays_in_the_library_with_its_category() {
        let (root, hash) = sorted_library("move");
        sort_by_hand(&root, &hash, "Maps");
        let folder = root.to_string_lossy().into_owned();
        let to = |from: &str, target: &str| move_image(folder.clone(), hash.clone(), from.to_string(), target.to_string());

        // Into a folder that does not exist, and matches no pattern of source folders.
        let moved = to("shot.png", "Keepers").unwrap();
        assert_eq!((moved.relative_path.as_str(), moved.source_folder.as_str(), moved.name.as_str()), ("Keepers/shot.png", "Keepers", "shot.png"));
        assert!(Path::new(&moved.path).is_file() && !root.join("shot.png").exists());
        let shown = |view: &LibraryView| view.images.iter().find(|image| image.hash == hash).map(|image| (image.path.clone(), image.category.clone()));
        let view = scan_and_reconcile(&root).unwrap();
        assert_eq!(shown(&view), Some((moved.path.clone(), Some("Maps".into()))), "the next scan finds it where the window was told");

        // The same folder in other letters is the same folder, and nothing moves onto itself.
        assert_eq!(to("Keepers/shot.png", "keepers").unwrap().relative_path, "Keepers/shot.png");
        assert_eq!(load_library_config(&root).manual_source_folders, ["Keepers"]);

        // A name that is taken: both files stay.
        fs::write(root.join("shot.png"), b"another picture of that name").unwrap();
        assert_eq!(to("shot.png", "Keepers").unwrap().relative_path, "Keepers/shot (2).png");
        assert_eq!(load_library_config(&root).images[&hash].last_known_path, "Keepers/shot.png", "that was another file");

        for (from, target) in [("gone.png", "New"), ("Keepers/shot.png", "a/b"), ("Keepers/shot.png", ".hidden"), ("../shot.png", "New")] {
            assert!(to(from, target).is_err(), "{from} to {target}");
        }
        assert!(!root.join("New").exists(), "a move that fails leaves no folder");

        // A library file that cannot be read: the image stays where it is.
        fs::write(root.join(SIDECAR_FILE_NAME), "{ broken").unwrap();
        assert!(to("Keepers/shot.png", "New").is_err());
        assert!(root.join("Keepers/shot.png").is_file() && !root.join("New").exists());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_image_sorted_while_the_scan_runs_stays_sorted() {
        let (root, hash) = sorted_library("sorted-meanwhile");
        let view = scan_while(&root, || {
            // From another thread, as another program would: the lock must be free, not just re-entered.
            std::thread::scope(|threads| {
                threads.spawn(|| {
                    let started = std::time::Instant::now();
                    sort_by_hand(&root, &hash, "Maps");
                    assert!(started.elapsed() < Duration::from_secs(5), "it had to wait for the scan");
                });
            });
        });
        assert_eq!(load_library_config(&root).images[&hash].category.as_deref(), Some("Maps"));
        let shown = view.images.iter().find(|image| image.hash == hash).unwrap();
        assert_eq!(shown.category.as_deref(), Some("Maps"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_image_moved_while_the_scan_runs_keeps_its_labels() {
        let (root, hash) = sorted_library("moved-meanwhile");
        fs::create_dir_all(root.join("Animals")).unwrap();
        fs::rename(root.join("shot.png"), root.join("Animals").join("shot.png")).unwrap();
        change_and_rescan(&root, |config| {
            config.manual_source_folders.push("Animals".into());
            Ok(())
        })
        .unwrap();
        sort_by_hand(&root, &hash, "Cats");
        // The other program's move, out of a folder the scan has yet to look in and into the one it is done with: it
        // sees the image in neither.
        let view = scan_while(&root, || {
            fs::rename(root.join("Animals").join("shot.png"), root.join("shot.png")).unwrap();
            change_library(&root, |config| {
                config.images.get_mut(&hash).unwrap().last_known_path = "shot.png".into();
                Ok(())
            })
            .unwrap();
        });
        assert!(view.images.iter().all(|image| image.hash != hash), "the test needs a scan that missed it");
        let record = load_library_config(&root).images[&hash].clone();
        assert_eq!((record.last_known_path.as_str(), record.category.as_deref()), ("shot.png", Some("Cats")));
        // The next scan has nothing left to put right.
        let view = scan_and_reconcile(&root).unwrap();
        assert_eq!(view.images.iter().filter(|image| image.hash == hash).count(), 1);
        assert_eq!(load_library_config(&root).images[&hash].category.as_deref(), Some("Cats"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_file_that_cannot_be_read_does_not_end_the_scan_or_lose_its_labels() {
        use std::os::windows::fs::OpenOptionsExt;
        let (root, hash) = sorted_library("held");
        sort_by_hand(&root, &hash, "Maps");
        // Changed, so the stored hash does not do, and held by the program that is writing it.
        let held = fs::OpenOptions::new().append(true).share_mode(0).open(root.join("shot.png")).unwrap();
        held.set_modified(SystemTime::now() + Duration::from_secs(60)).unwrap();
        write_image(&root, "new.jpg");
        let view = scan_and_reconcile(&root).unwrap();
        let mut names: Vec<_> = view.images.iter().map(|image| image.name.as_str()).collect();
        names.sort();
        assert_eq!(names, ["new.jpg", "other.png"]);
        assert_eq!(load_library_config(&root).images[&hash].category.as_deref(), Some("Maps"));
        drop(held);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_deleted_file_is_still_forgotten() {
        let (root, hash) = sorted_library("deleted");
        fs::remove_file(root.join("shot.png")).unwrap();
        scan_and_reconcile(&root).unwrap();
        assert!(!load_library_config(&root).images.contains_key(&hash));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_library_that_cannot_be_read_is_not_scanned_as_an_empty_one() {
        let (root, _) = sorted_library("unreadable");
        fs::write(sidecar_path(&root), "{ \"images\": ").unwrap();
        let error = scan_and_reconcile(&root).unwrap_err();
        assert!(error.contains("cannot be read"), "{error}");
        assert!(rebuild_and_save_plan(&root, false).is_err());
        assert!(build_text_index_for(&root).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_renamed_category_keeps_its_switches() {
        let mut config = LibraryConfig {
            categories: vec!["Memes".into(), "Maps".into()],
            excluded_analysis_categories: vec!["Memes".into()],
            text_index_categories: Some(vec!["Memes".into(), "Maps".into()]),
            images: HashMap::from([("a".to_string(), ImageRecord { category: Some("Memes".into()), ..Default::default() })]),
            ..Default::default()
        };
        rename_category_in(&mut config, "Memes", "Jokes").unwrap();
        assert_eq!(config.categories, ["Jokes", "Maps"]);
        assert_eq!(config.excluded_analysis_categories, ["Jokes"]);
        assert_eq!(config.text_index_categories.as_deref(), Some(&["Jokes".to_string(), "Maps".to_string()][..]));
        assert_eq!(config.images["a"].category.as_deref(), Some("Jokes"));
        rename_category_in(&mut config, "Jokes", "jokes").unwrap();
        assert!(rename_category_in(&mut config, "jokes", "MAPS").is_err());
        assert!(rename_category_in(&mut config, "gone", "x").is_err());
    }

    /// A PNG saved under the wrong ending: opened by what it is, for the thumbnail, the scores and Describe.
    #[test]
    fn a_picture_is_opened_by_what_is_in_it() {
        let root = temp_root("ending");
        write_image(&root, "real.png");
        fs::rename(root.join("real.png"), root.join("wrong.jpg")).unwrap();
        assert_eq!(thumbnails::open_picture(&root.join("wrong.jpg")).unwrap().width(), 2);
        assert!(ensure_thumbnail(&root, "h", &root.join("wrong.jpg")).is_some());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_same_scan_completes_when_nothing_stops_it() {
        let root = temp_root("completes");
        for index in 0..8 {
            write_image(&root, &format!("shot-{index}.png"));
        }

        let view = scan_and_reconcile_cancellable(&root, &|| false)
            .expect("scan should not error")
            .expect("an uninterrupted scan returns a view");
        assert_eq!(view.images.len(), 8);
        assert!(root.join(SIDECAR_FILE_NAME).exists());

        let _ = fs::remove_dir_all(&root);
    }
}

// The claim the Stop button now makes, tested against a real socket: an endpoint that accepts the
// request and then says nothing is the exact shape of a model still generating, and the pass must
// come back from it in milliseconds rather than sitting out ureq's 300-second read timeout.
#[cfg(test)]
mod describe_stop_tests {
    use super::*;
    use std::io::Write as _;
    use std::net::TcpListener;
    use std::time::Instant;

    #[test]
    fn a_stop_abandons_an_in_flight_description_instead_of_waiting_for_it() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub endpoint");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            // Accept, then stall — no status line, no body. Closed after a few seconds only so the
            // abandoned worker does not outlive the test binary.
            if let Ok((mut stream, _)) = listener.accept() {
                std::thread::sleep(Duration::from_secs(3));
                let _ = stream.write_all(b"HTTP/1.1 500 Gone
Content-Length: 0

");
            }
        });

        let dir = std::env::temp_dir().join(format!("icat-describe-stop-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("temp dir");
        let image_path = dir.join("frame.png");
        image::RgbImage::from_pixel(2, 2, image::Rgb([4u8, 4, 4]))
            .save(&image_path)
            .expect("write test image");

        let stop = Arc::new(AtomicBool::new(false));
        {
            let stop = Arc::clone(&stop);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(150));
                stop.store(true, Ordering::SeqCst);
            });
        }

        let endpoint = format!("http://127.0.0.1:{port}/v1/chat/completions");
        let path = image_path.clone();
        let started = Instant::now();
        let outcome = cancellable::until_cancelled(&|| stop.load(Ordering::SeqCst), move || {
            let agent = build_agent();
            vision::catalogue_image(&agent, &endpoint, "stub-model", None, &path, vision::MAX_EDGE)
        });
        let elapsed = started.elapsed();

        assert!(matches!(outcome, Interrupted::Cancelled), "a stalled description must read as stopped");
        assert!(
            elapsed < Duration::from_secs(2),
            "Stop must not wait out the request (took {elapsed:?}; the socket timeout alone is minutes)"
        );

        let _ = fs::remove_dir_all(&dir);
    }

    /// The 2026-09-15 06:30 shape: the endpoint takes the request and never answers, and nobody
    /// presses Stop. The deadline has to end it — as a failure the recovery rules do not blame on the
    /// image, never as a Stop nobody pressed.
    #[test]
    fn a_description_nobody_answers_ends_at_the_deadline_and_is_not_blamed_on_the_image() {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stub endpoint");
        let port = listener.local_addr().expect("addr").port();
        std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                std::thread::sleep(Duration::from_secs(3));
                let _ = stream.write_all(b"HTTP/1.1 500 Gone\r\nContent-Length: 0\r\n\r\n");
            }
        });

        let dir = std::env::temp_dir().join(format!("icat-describe-deadline-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("temp dir");
        let image_path = dir.join("frame.png");
        image::RgbImage::from_pixel(2, 2, image::Rgb([4u8, 4, 4]))
            .save(&image_path)
            .expect("write test image");

        let endpoint = format!("http://127.0.0.1:{port}/v1/chat/completions");
        let path = image_path.clone();
        let started = Instant::now();
        let outcome = cancellable::until_cancelled_or_deadline(&|| false, Duration::from_millis(300), move || {
            vision::catalogue_image(&build_agent(), &endpoint, "stub-model", None, &path, vision::MAX_EDGE)
        });
        let elapsed = started.elapsed();

        match outcome {
            Interrupted::Done(Err(error)) => assert!(failure_is_not_the_images(&error), "{error}"),
            _ => panic!("an unanswered description must come back as a failure, not as a Stop"),
        }
        assert!(elapsed < Duration::from_secs(2), "took {elapsed:?}");

        let _ = fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod describe_recovery_tests {
    use super::*;
    use std::cell::RefCell;

    /// Runs the rules against scripted answers: `replies` are what each describe attempt returns,
    /// `checks` what the server check finds after each failure. Returns the outcome, the edge each
    /// attempt was sent at, and how many server checks were made.
    fn run(replies: Vec<Result<&str, &str>>, checks: Vec<EngineCheck>) -> (DescribeOutcome, Vec<u32>, usize) {
        let replies = RefCell::new(replies.into_iter());
        let checks = RefCell::new(checks.into_iter());
        let edges = RefCell::new(Vec::new());
        let mut checked = 0;
        let outcome = describe_with_recovery(
            |edge| {
                edges.borrow_mut().push(edge);
                match replies.borrow_mut().next().expect("an attempt nobody scripted") {
                    Ok(text) => Interrupted::Done(Ok(records::Reply::Record(Box::new(records::Record {
                        description: text.to_string(),
                        ..Default::default()
                    })))),
                    Err(error) => Interrupted::Done(Err(error.to_string())),
                }
            },
            || {
                checked += 1;
                checks.borrow_mut().next().expect("a server check nobody scripted")
            },
            || None,
        );
        (outcome, edges.into_inner(), checked)
    }

    /// What a brake interrupted is asked again first, and nothing is lost or asked twice.
    #[test]
    fn interrupted_images_go_back_to_the_front_of_the_line() {
        let mut pending = vec!["a", "b", "c", "d", "e", "f"];
        let mut next = 4;
        // `a` and `c` were answered; `b` and `d` were not.
        put_back(&mut pending, &mut next, &["a", "b", "c", "d"], &[1, 3]);
        assert_eq!(&pending[next..], ["b", "d", "e", "f"]);
    }

    #[test]
    fn a_description_that_works_is_sent_once_at_full_size() {
        let (outcome, edges, checked) = run(vec![Ok("a desk")], vec![]);
        assert!(matches!(outcome, DescribeOutcome::Answered { retried_smaller: false, .. }));
        assert_eq!(edges, vec![vision::MAX_EDGE]);
        assert_eq!(checked, 0, "a success never asks after the server");
    }

    #[test]
    fn a_failure_with_the_server_up_is_the_images_own_and_is_not_retried() {
        let (outcome, edges, _) = run(vec![Err("empty reply")], vec![EngineCheck::Healthy]);
        assert!(matches!(outcome, DescribeOutcome::Failed(_)));
        assert_eq!(edges, vec![vision::MAX_EDGE]);
    }

    /// The case that burned ~36 images per crash: the server died under the image. The pass must
    /// wait for it and try THIS image again, smaller — not move on to the next one.
    #[test]
    fn a_server_that_went_down_is_waited_for_and_the_same_image_retried_smaller() {
        let (outcome, edges, _) = run(vec![Err("Channel Error"), Ok("a desk")], vec![EngineCheck::Recovered]);
        assert!(matches!(outcome, DescribeOutcome::Answered { retried_smaller: true, .. }));
        assert_eq!(edges, vec![vision::MAX_EDGE, vision::RETRY_MAX_EDGE]);
    }

    #[test]
    fn an_image_that_takes_the_server_down_at_both_sizes_is_set_aside() {
        let (outcome, edges, checked) = run(
            vec![Err("Channel Error"), Err("Channel Error")],
            vec![EngineCheck::Recovered, EngineCheck::Recovered],
        );
        assert!(matches!(outcome, DescribeOutcome::Quarantined(_)));
        assert_eq!(edges, vec![vision::MAX_EDGE, vision::RETRY_MAX_EDGE], "exactly one retry, never a third attempt");
        assert_eq!(checked, 2);
    }

    /// Only a second CRASH sets an image aside. A retry that fails some other way with the server
    /// up is an ordinary failure, left for the next run like any other.
    #[test]
    fn a_retry_that_fails_with_the_server_up_is_a_plain_failure_not_a_quarantine() {
        let (outcome, _, _) = run(
            vec![Err("Channel Error"), Err("empty reply")],
            vec![EngineCheck::Recovered, EngineCheck::Healthy],
        );
        assert!(matches!(outcome, DescribeOutcome::Failed(_)));
    }

    #[test]
    fn a_server_that_never_comes_back_ends_the_image_as_server_down() {
        let (outcome, edges, _) = run(vec![Err("Channel Error")], vec![EngineCheck::Down("refused".to_string())]);
        assert!(matches!(outcome, DescribeOutcome::ServerDown(ref last) if last == "refused"));
        assert_eq!(edges.len(), 1, "no retry is sent into a server that is not answering");
    }

    #[test]
    fn a_brake_after_a_failure_stands_down_without_waiting_for_the_server() {
        let outcome = describe_with_recovery(
            |_| Interrupted::Done(Err("Engine protocol startup was aborted".to_string())),
            || panic!("a held brake must not be waited out"),
            || {
                Some(llm_brake::Held {
                    mode: "halt".to_string(),
                    message: "Local LLM Control is holding local model work.".to_string(),
                    enforced: true,
                    resumes: false,
                    holder: String::new(),
                })
            },
        );
        assert!(matches!(outcome, DescribeOutcome::Braked(_)));
    }

    #[test]
    fn a_stop_during_the_wait_is_a_stop() {
        let (outcome, _, _) = run(vec![Err("Channel Error")], vec![EngineCheck::Cancelled]);
        assert!(matches!(outcome, DescribeOutcome::Cancelled));
    }

    /// LM Studio's own words for a request whose model was unloaded under it.
    const UNLOADED: &str = "http://localhost:1234/v1/chat/completions returned HTTP 400: \
                            {\"error\":\"Model unloaded by user or API request.\"}";

    #[test]
    fn only_words_that_say_the_model_was_taken_away_clear_the_image() {
        assert!(failure_is_not_the_images(UNLOADED));
        assert!(failure_is_not_the_images("… returned HTTP 400: Model is unloaded."));
        assert!(failure_is_not_the_images(
            "… returned HTTP 400: Failed to load model \"x\". Error: Engine protocol startup was aborted."
        ));
        assert!(failure_is_not_the_images(&format!("{} 300 s", cancellable::NO_ANSWER)));
        // What a crash, and the image's own trouble, actually say.
        assert!(!failure_is_not_the_images("… returned HTTP 500: {\"error\":\"Channel Error\"}"));
        assert!(!failure_is_not_the_images("Engine protocol predict request failed: fetch failed"));
        assert!(!failure_is_not_the_images("The model returned an empty description (finish_reason: stop)"));
    }

    /// The case that set innocent images aside: a real crash, then somebody unloads the model during
    /// the smaller retry. That outage is not the image's, so it is tried again at the same smaller
    /// size and never set aside.
    #[test]
    fn an_unload_during_the_smaller_retry_is_not_a_second_crash() {
        let (outcome, edges, _) = run(
            vec![Err("Channel Error"), Err(UNLOADED), Ok("a desk")],
            vec![EngineCheck::Recovered, EngineCheck::Recovered],
        );
        assert!(matches!(outcome, DescribeOutcome::Answered { retried_smaller: true, .. }));
        assert_eq!(edges, vec![vision::MAX_EDGE, vision::RETRY_MAX_EDGE, vision::RETRY_MAX_EDGE]);
    }

    #[test]
    fn an_unload_at_full_size_is_retried_at_full_size() {
        let (outcome, edges, _) = run(vec![Err(UNLOADED), Ok("a desk")], vec![EngineCheck::Recovered]);
        assert!(matches!(outcome, DescribeOutcome::Answered { retried_smaller: false, .. }));
        assert_eq!(edges, vec![vision::MAX_EDGE, vision::MAX_EDGE]);
    }

    #[test]
    fn an_unload_after_the_free_retry_still_never_sets_the_image_aside() {
        let (outcome, edges, _) = run(
            vec![Err("Channel Error"), Err(UNLOADED), Err(UNLOADED)],
            vec![EngineCheck::Recovered, EngineCheck::Recovered, EngineCheck::Recovered],
        );
        assert!(matches!(outcome, DescribeOutcome::Failed(_)));
        assert_eq!(edges.len(), 3, "one free retry, not a loop against somebody unloading on repeat");
    }

    /// An unanswered request is retried even when the server looks fine by the time it is checked:
    /// the image never got an answer either way, and a plain failure would drop it for nothing.
    #[test]
    fn a_request_nobody_answered_is_tried_once_more_even_with_the_server_up() {
        let unanswered = format!("{} 300 s", cancellable::NO_ANSWER);
        let (outcome, edges, _) = run(vec![Err(&unanswered), Ok("a desk")], vec![EngineCheck::Healthy]);
        assert!(matches!(outcome, DescribeOutcome::Answered { retried_smaller: false, .. }));
        assert_eq!(edges, vec![vision::MAX_EDGE, vision::MAX_EDGE]);
    }

    #[test]
    fn the_nightly_counts_say_what_failed_and_what_was_set_aside() {
        let tally = VisionTally { described: 212, failed: 3, set_aside: 1, smaller: 2, outages: 4, ended_early: None, ..VisionTally::default() };
        assert_eq!(
            tally.sentence(),
            "212 described, 3 failed, 1 set aside for crashing the model server, 2 only at the smaller \
             retry size; the model server went down 4 times."
        );
        assert_eq!(VisionTally { described: 5, ..Default::default() }.sentence(), "5 described.");
    }

    #[test]
    fn a_pass_that_ended_early_says_why_in_one_sentence() {
        let tally = VisionTally {
            described: 7,
            ended_early: Some(
                "Describe stopped: the model server went down and was still not answering after 3 \
                 minutes. Described 7 images before that; the rest is left for the next run. Last \
                 error: refused"
                    .to_string(),
            ),
            ..Default::default()
        };
        assert_eq!(
            tally.sentence(),
            "7 described. Ended early — Describe stopped: the model server went down and was still not \
             answering after 3 minutes."
        );
    }

    #[test]
    fn tallies_from_several_folders_add_up() {
        let mut total = VisionTally::default();
        assert!(total.is_empty());
        total.add(VisionTally { described: 10, failed: 1, outages: 2, ..Default::default() });
        total.add(VisionTally { described: 5, set_aside: 1, ended_early: Some("x".to_string()), ..Default::default() });
        assert_eq!(
            total,
            VisionTally { described: 15, failed: 1, set_aside: 1, smaller: 0, outages: 2, ended_early: Some("x".to_string()), ..VisionTally::default() }
        );
    }
}

#[cfg(test)]
mod kind_sample_tests {
    use super::*;

    #[test]
    #[ignore]
    fn classify_kinds_sample() {
        let Ok(root) = std::env::var("ICAT_GEO_LIBRARY") else {
            eprintln!("set ICAT_GEO_LIBRARY");
            return;
        };
        let root = PathBuf::from(root);
        let sample_size: usize = std::env::var("ICAT_KIND_SAMPLE")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(40);

        // Sample from images that are actually IN sets — the population the filter has to fix.
        let sets = geo::load_sets(&root).expect("build sets first");
        let mut members: Vec<String> = sets
            .sets
            .iter()
            .flat_map(|set| set.members.iter().cloned())
            .collect();
        members.sort();
        members.dedup();
        // Deterministic spread across the sorted hash space rather than a clock-seeded shuffle.
        let step = (members.len() / sample_size.max(1)).max(1);
        let picked: Vec<String> = members.iter().step_by(step).take(sample_size).cloned().collect();

        let desc_dir = root.join(VISION_DESC_DIR_NAME);
        let mut scenes = Vec::new();
        let mut kept = Vec::new();
        for hash in &picked {
            let Ok(text) = fs::read_to_string(desc_dir.join(format!("{hash}.txt"))) else {
                continue;
            };
            scenes.push(kinds::scene_text(&text, 700));
            kept.push(hash.clone());
        }

        // Same location Tauri's app_data_dir resolves to on Windows, reached without an AppHandle.
        let settings_path = PathBuf::from(std::env::var("APPDATA").expect("APPDATA"))
            .join("com.slaur.image-categorizer")
            .join("settings.json");
        let settings: AppSettings = fs::read_to_string(&settings_path)
            .ok()
            .and_then(|raw| serde_json::from_str(&raw).ok())
            .unwrap_or_default();
        let endpoint = vision_endpoint(&settings);
        let model = vision_model(&settings);
        let api_key = vision_api_key(&settings);
        let agent = build_agent();

        let mut counts: HashMap<String, usize> = HashMap::new();
        for (chunk_index, chunk) in scenes.chunks(kinds::DEFAULT_BATCH_SIZE).enumerate() {
            let labels = kinds::classify_batch(&agent, &endpoint, &model, api_key.as_deref(), chunk)
                .expect("classify batch");
            for (offset, label) in labels.iter().enumerate() {
                let index = chunk_index * kinds::DEFAULT_BATCH_SIZE + offset;
                let kind = label.clone().unwrap_or_else(|| "<unparsed>".to_string());
                *counts.entry(kind.clone()).or_insert(0) += 1;
                let preview: String = scenes[index].chars().take(150).collect();
                println!("{kind:<10} | {preview}");
            }
        }
        println!("\ncounts: {counts:?}");
        assert!(!counts.is_empty());
    }
}

// A RUNNING window's taskbar icon comes from WM_SETICON, not from the exe's embedded .ico — Tauri
// seeds it from the .ico unless it is overridden, and Windows then upscales a too-small entry at
// scaled DPI, which is what a fuzzy taskbar icon actually is. Handing it a 1024x1024 buffer lets
// Windows do the downscale itself, crisply, at whatever in-between size it asks for. The raw RGBA
// blob is generated from icon.png by icons/build-icons.py; `include_bytes!` gives a `'static` slice
// so `Image::new` borrows it rather than allocating 4 MB at startup.
fn apply_window_icon(window: &tauri::WebviewWindow) {
    let bytes = include_bytes!("../icons/icon.rgba");
    let _ = window.set_icon(tauri::image::Image::new(bytes, 1024, 1024));
}

/// Background threads borrow this and never clone or drop a handle of their own: tao's
/// reference count is not atomic, and a race on it takes the app down with no message.
/// `setup` calls it first, on the main thread.
pub(crate) fn main_handle(app: &AppHandle) -> &'static AppHandle {
    static HANDLE: std::sync::OnceLock<AppHandle> = std::sync::OnceLock::new();
    HANDLE.get_or_init(|| app.clone())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let headless_refresh = std::env::args().any(|arg| arg == HEADLESS_REFRESH_ARG);

    // In headless mode, drop the declarative "main" window from the generated config entirely —
    // rather than merely skipping `.show()` on it — because the frontend's own startup script
    // (`renderer.js`'s `init()`) unconditionally shows the window and kicks off its own scan of
    // the last-used root once it loads. Not creating the webview at all is what actually keeps
    // this run invisible and avoids it racing the GUI's logic against this function's own passes.
    let mut context = tauri::generate_context!();
    if headless_refresh {
        context.config_mut().app.windows.clear();
    }

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .manage(AnalysisControl::default())
        .manage(NsfwControl::default())
        .manage(OcrTextControl::default())
        .manage(ChunkControl::default())
        .manage(VisionControl::default())
        .manage(KindControl::default())
        .manage(ModelLease::default())
        .manage(TextIndexCache::default())
        .manage(TopicControl::default())
        .on_window_event(|window, event| {
            if window.label() == "main" && matches!(event, tauri::WindowEvent::Destroyed) {
                float_window::close_all(window.app_handle());
            }
        })
        .setup(move |app| {
            main_handle(app.handle());
            let startup_settings = load_app_settings(&app.handle().clone());
            if let Some(window) = app.get_webview_window("main") {
                apply_window_icon(&window);
                // Before the frontend unhides it, so the window never appears at one place and then
                // jumps to another. The config's size is the fallback when nothing was saved.
                restore_saved_window_bounds(&window, &startup_settings);
            }
            // Arm the idle lease before anything can send a request: the `ttl` is bound by LM Studio
            // at load time, so a request that goes out before this is set would pin the model for
            // the server's default hour. Headless refresh gets the watchdog too — with no window to
            // report activity, its model is released as soon as the run stops.
            apply_idle_ttl(&startup_settings);
            model_lease::spawn_watchdog(app.handle().clone());
            if headless_refresh {
                let cancel_item = MenuItemBuilder::with_id("cancel-refresh", "Cancel refresh").build(app)?;
                let cancel_item_id = cancel_item.id().clone();
                let menu = MenuBuilder::new(app).item(&cancel_item).build()?;

                let mut tray_builder = TrayIconBuilder::new()
                    .tooltip("Image Categorizer — nightly refresh running")
                    .menu(&menu)
                    .show_menu_on_left_click(true)
                    .on_menu_event(move |app, event| {
                        if event.id() == &cancel_item_id {
                            // Through the supervisor as well: the flags alone say nothing to a scan, and the
                            // next pass clears its own.
                            let _ = auto_run::request_cancel(app);
                            cancel_all_passes(app);
                        }
                    });
                if let Some(icon) = app.default_window_icon().cloned() {
                    tray_builder = tray_builder.icon(icon);
                }
                tray_builder.build(app)?;

                let app_handle = main_handle(app.handle());
                std::thread::spawn(move || {
                    run_headless_refresh(app_handle);
                });
            } else {
                let app_handle = main_handle(app.handle());
                std::thread::spawn(move || {
                    std::thread::sleep(Duration::from_millis(1500));
                    let _ = app_handle.run_on_main_thread(move || {
                        if let Some(window) = app_handle.get_webview_window("main") {
                            let _ = window.show();
                        }
                    });
                });
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            add_kpop_title,
            add_manual_source_folder,
            apply_rules_now,
            get_kpop_overview,
            get_pipeline_overview,
            open_kpop_terms_file,
            preview_rules,
            get_rating_overview,
            get_history_overview,
            get_image_history,
            get_image_details,
            get_card_texts,
            go_back,
            return_to_newest_labels,
            accept_lower_levels,
            get_sorting_overview,
            use_sorting,
            get_sorted_titles,
            get_labels,
            set_label,
            edit_types,
            undo_type_edit,
            try_type,
            sort_waiting,
            set_ratings_in_use,
            ask_again_unanswered,
            refresh_search_index,
            search_images,
            remove_kpop_title,
            analyze_nsfw,
            apply_geo_review,
            analyze_text,
            analyze_vision,
            assign_category,
            build_chunk_plan,
            build_geo_sets,
            build_text_index,
            cancel_chunk_scan,
            cancel_kind_classification,
            cancel_nsfw_analysis,
            cancel_text_analysis,
            cancel_text_extraction,
            cancel_topics,
            cancel_vision_analysis,
            choose_root_folder,
            clear_window_defaults,
            classify_kinds,
            categorize_images,
            create_category,
            delete_category,
            derive_geo,
            discard_chunk_plan,
            download_nsfw_model,
            extract_text,
            get_app_settings,
            get_auto_refresh_settings,
            get_auto_refresh_run,
            get_auto_refresh_queue,
            cancel_auto_refresh_run,
            run_auto_refresh_now,
            get_capture_activity,
            get_chunk_plan,
            get_geo_coverage,
            get_geo_location_images,
            get_geo_overrides,
            get_geo_set_images,
            get_geo_sets,
            get_geo_status,
            get_geo_summary,
            get_image_text,
            get_kind_summary,
            get_nsfw_model_info,
            generate_topics,
            get_text_status,
            get_text_timeline,
            get_topic_status,
            get_vision_idle_status,
            get_vision_settings,
            get_window_defaults,
            import_images,
            list_vision_models,
            load_vision_model,
            move_image,
            note_app_activity,
            open_geo_gazetteer,
            open_image,
            open_root_folder,
            regenerate_chunk_plan,
            remove_manual_source_folder,
            rename_category,
            repropagate_kinds,
            review_geo_sets,
            reveal_image,
            save_window_defaults,
            scan_library,
            search_text,
            select_root_folder,
            set_auto_refresh_settings,
            float_window::float_image,
            float_window::resize_float,
            set_blur_hover_reveal,
            set_blur_nsfw,
            set_blur_unchecked,
            set_dark_mode,
            set_folder_analysis_included,
            set_category_analysis_included,
            set_geo_override,
            set_nsfw_threshold,
            set_suggestive_threshold,
            set_source_pattern,
            set_text_index_folder_included,
            set_text_thresholds,
            set_tile_size,
            set_vision_settings
        ])
        .run(context)
        .expect("error while running tauri application");
}

// End-to-end harness (env-gated) that runs the whole non-GUI pipeline — real scan, real title-strip
// OCR, real grouping/sampling, and the real `describe_image` HTTP path — against a stub endpoint,
// with Claude standing in for the vision model (its per-image descriptions live in DESCRIPTIONS,
// routed by filename and handed to the stub one image at a time). Proves the plumbing on real
// screenshots without a running LM Studio. Set ICAT_TEST_LIBRARY, ICAT_TEST_VISION_ENDPOINT, and
// ICAT_TEST_STUB_RESPONSE_FILE to run it.
#[cfg(test)]
mod e2e_tests {
    use super::*;

    const PYRENEES_DESC: &str = "A first-person dashcam driving still on a two-lane mountain highway, filmed from inside a moving car. The road curves gently right with a white van ahead; a dry-stone retaining wall topped with rockfall netting climbs a steep rock face on the right, while a roadside billboard reading 'caldea' and forested green mountains rise on the left under a clear blue sky with bright sun. The browser title bar reads 'Driving across the Pyrenees mountains from France FR to Andorra AD - YouTube', identifying a YouTube driving video, and the 'caldea' billboard is an Andorran thermal-spa brand consistent with the Andorra approach.\nLocation: Pyrenees mountains, on the France to Andorra route.";

    const NYC_DESC: &str = "A dark night-time aerial shot looking down on a single low, brightly lit commercial building beside a large parking lot, with a tall illuminated pole flying a US flag in the foreground and scattered light poles, a few parked cars, and mostly black surroundings. The window title bar reads 'New York City Skyline at Night Live Screensaver HD, Aerial Landscapes Wallpaper HD Live - YouTube', so the source video claims a New York City skyline, though the visible frame shows an isolated lit building and lot rather than a recognizable skyline. The American flag is consistent with a United States location.\nLocation: United States (title claims New York City; not confirmed by the visible frame).";

    const VSCODE_DESC: &str = "A screenshot of the Visual Studio Code editor (not a video), with the 'aikoodaus' workspace open and several Claude Code chat panels tiled side by side — visible tab titles include 'Evaluate image categorizer Tauri', 'Build neon city asset package', and 'Add deep mining mode to voxel-frontier'. A right-hand sidebar lists a chat history under CHAT / CLAUDE CODE / CODEX, and terminal panes at the bottom show pwsh/node sessions (agent-asset-forge, asset-forge) with a dev server on 127.0.0.1. This is a software-development screenshot, so no geographic location applies.\nLocation: none (code editor screenshot).";

    fn my_description_for(name: &str) -> &'static str {
        if name.contains("052645_109") {
            NYC_DESC
        } else if name.contains("075543_178") {
            VSCODE_DESC
        } else {
            PYRENEES_DESC
        }
    }

    #[test]
    fn end_to_end_describe_with_claude_as_the_model() {
        let (Ok(root_str), Ok(endpoint)) =
            (std::env::var("ICAT_TEST_LIBRARY"), std::env::var("ICAT_TEST_VISION_ENDPOINT"))
        else {
            eprintln!("skipping e2e: ICAT_TEST_LIBRARY / ICAT_TEST_VISION_ENDPOINT not set");
            return;
        };
        let resp_file = std::env::var("ICAT_TEST_STUB_RESPONSE_FILE").expect("ICAT_TEST_STUB_RESPONSE_FILE");
        let model = "claude-as-stub";
        let root = Path::new(&root_str);

        // 1. Real scan — builds the sidecar, thumbnails, and one record per copied screenshot.
        let view = scan_and_reconcile(root).expect("scan");
        eprintln!("\n[1] scanned {} images", view.images.len());

        // 2. Mark every record NudeNet-safe, so nothing is moved ahead in the queue.
        {
            let mut config = load_library_config(root);
            for record in config.images.values_mut() {
                record.nsfw_score = Some(0.0);
            }
            save_library_config(root, &config).unwrap();
        }

        // 3. Real Video Dedup: OCR each title strip, resolve the video title, then build the plan
        //    with samples_per_group = 2 to show de-duplication on the Pyrenees group.
        let mut chunk_results: Vec<TitleReading> = Vec::new();
        for image in &view.images {
            let strip = ocr::extract_title_strip(Path::new(&image.path), TITLE_STRIP_TOP_FRACTION).unwrap_or_default();
            chunk_results.push(TitleReading {
                hash: image.hash.clone(),
                english: Some(clean_title(&strip).unwrap_or_default()),
                korean: None,
            });
        }
        commit_chunk_results(root, &mut chunk_results).unwrap();

        let config = load_library_config(root);
        let titled: Vec<(String, String)> = config
            .images
            .iter()
            .filter_map(|(hash, record)| {
                record.video_title.as_ref().filter(|t| !t.is_empty()).map(|t| (hash.clone(), t.clone()))
            })
            .collect();
        let plan = build_plan(&titled, 2, now_iso(), None, false);
        save_chunk_plan(root, &plan).unwrap();
        eprintln!("[3] chunk plan: {} group(s)", plan.groups.len());
        for group in &plan.groups {
            eprintln!("    {:?}: {} frames -> {} selected", group.title, group.member_hashes.len(), group.selected_hashes.len());
        }

        // 4. Vision pass with Claude as the model: describe non-video images + only the sampled video
        //    frames, writing the real sidecars + index via the real functions.
        let mut selected = std::collections::HashSet::new();
        let mut video_members = std::collections::HashSet::new();
        for group in &plan.groups {
            for hash in &group.member_hashes {
                video_members.insert(hash.clone());
            }
            for hash in &group.selected_hashes {
                selected.insert(hash.clone());
            }
        }

        let desc_dir = root.join(VISION_DESC_DIR_NAME);
        fs::create_dir_all(&desc_dir).unwrap();
        let agent = build_agent();

        let mut described = 0usize;
        eprintln!("[4] describing:");
        for image in &view.images {
            if video_members.contains(&image.hash) && !selected.contains(&image.hash) {
                eprintln!("    SKIP (deduped video frame) {}", image.name);
                continue;
            }
            let my_desc = my_description_for(&image.name);
            let answer = records::Record { description: my_desc.to_string(), ..Default::default() };
            fs::write(&resp_file, serde_json::to_string(&answer).unwrap()).unwrap();

            let reply = vision::catalogue_image(&agent, &endpoint, model, None, Path::new(&image.path), vision::MAX_EDGE)
                .expect("catalogue_image should reach the stub");
            let records::Reply::Record(record) = reply else { panic!("the stub must answer with a record: {reply:?}") };
            assert_eq!(record.description.trim(), my_desc.trim(), "round-trip must return exactly what the model produced");

            let title = config.images.get(&image.hash).and_then(|r| r.video_title.clone()).filter(|t| !t.is_empty());
            let origin = records::Origin { model: model.to_string(), prompt_version: records::PROMPT_VERSION, analyzed_at: now_iso() };
            let chars = write_vision_description(&desc_dir, &image.hash, &image.relative_path, &image.name, title.as_deref(), &record, &origin).unwrap();
            commit_vision_results(root, &mut vec![(image.hash.clone(), chars)]).unwrap();
            described += 1;
            eprintln!("    DESCRIBED {} ({} chars)", image.name, chars);
        }
        write_vision_index(root, &desc_dir).unwrap();

        eprintln!("[done] described {described} images; plan + index written under {}", desc_dir.display());
        assert!(chunk_plan_path(root).exists(), "chunk plan file must exist");
        assert!(desc_dir.join(VISION_INDEX_FILE_NAME).exists(), "description index must exist");
        assert!(described >= 3, "should describe the sampled frames plus the standalone images");
    }
}

#[cfg(test)]
mod content_rating_tests {
    use super::*;

    /// A library of one image per rating, all filed by the rules as they stood before ratings.
    fn library(in_use: bool, images: &[(&str, ImageRecord, Option<(Rating, bool)>)]) -> LibraryConfig {
        LibraryConfig {
            ratings_in_use: in_use,
            nsfw_score_threshold: Some(0.4),
            images: images.iter().map(|(hash, record, _)| (hash.to_string(), record.clone())).collect(),
            ratings: Some(Arc::new(
                images
                    .iter()
                    .filter_map(|(hash, _, rated)| {
                        rated.map(|(rating, kpop)| (hash.to_string(), records::Rated { rating, kpop, yoga: false }))
                    })
                    .collect(),
            )),
            ..LibraryConfig::default()
        }
    }

    fn scored(explicit: f32, words: u32) -> ImageRecord {
        ImageRecord {
            last_known_path: "2026-01/a.png".to_string(),
            nsfw_score: Some(explicit),
            suggestive_score: Some(0.0),
            ocr_word_count: Some(words),
            ocr_text_area_ratio: Some(0.0),
            ..ImageRecord::default()
        }
    }

    fn category<'a>(config: &'a LibraryConfig, hash: &str) -> &'a str {
        config.images[hash].category.as_deref().unwrap_or("-")
    }

    #[test]
    fn explorer_is_given_the_path_in_its_own_syntax() {
        let arg = explorer_select_arg(Path::new(r"D:\Shots 12-2026/a & b.png"));
        assert_eq!(arg, r#"/select,"D:\Shots 12-2026\a & b.png""#);
    }

    /// The promise the preview rests on: until the user switches ratings on, nothing moves for them.
    #[test]
    fn ratings_move_nothing_until_they_are_switched_on() {
        let images = [
            ("a", scored(0.0, 3), Some((Rating::Explicit, false))),
            ("b", scored(0.9, 3), Some((Rating::Safe, false))),
        ];
        let mut config = library(false, &images);
        apply_rules(&mut config);
        assert_eq!((category(&config, "a"), category(&config, "b")), (LOW_TEXT_CATEGORY, EXPLICIT_CATEGORY));
        assert!(!config.categories.iter().any(|name| name == NUDITY_CATEGORY));

        config.ratings_in_use = true;
        let (diff, _) = apply_rules(&mut config);
        assert_eq!((category(&config, "a"), category(&config, "b")), (EXPLICIT_CATEGORY, LOW_TEXT_CATEGORY));
        assert_eq!(diff.changed, 2);

        // And back: NudeNet's scores were never touched, so its verdicts return.
        config.ratings_in_use = false;
        apply_rules(&mut config);
        assert_eq!((category(&config, "a"), category(&config, "b")), (LOW_TEXT_CATEGORY, EXPLICIT_CATEGORY));
    }

    #[test]
    fn yoga_is_suggestive_whichever_decides_unless_the_model_saw_more() {
        let images = [
            ("mild", scored(0.9, 3), Some((Rating::Suggestive, false))),
            ("quiet", scored(0.0, 900), Some((Rating::Suggestive, false))),
            ("nude", scored(0.9, 3), Some((Rating::Nudity, false))),
            ("hand", scored(0.0, 3), Some((Rating::Suggestive, false))),
            ("other", scored(0.9, 3), Some((Rating::Suggestive, false))),
        ];
        for in_use in [false, true] {
            let mut config = library(in_use, &images);
            let mut rated = (*content_ratings(&config)).clone();
            for (hash, rated) in rated.iter_mut() {
                rated.yoga = hash != "other";
            }
            config.ratings = Some(Arc::new(rated));
            let hand = config.images.get_mut("hand").unwrap();
            hand.category = Some("Guest safe".to_string());
            hand.classified_by = Some("manual".to_string());
            apply_rules(&mut config);
            assert_eq!(category(&config, "mild"), SUGGESTIVE_CATEGORY, "NudeNet's Explicit is not asked for");
            assert_eq!(category(&config, "quiet"), SUGGESTIVE_CATEGORY);
            assert_eq!(category(&config, "nude"), if in_use { NUDITY_CATEGORY } else { EXPLICIT_CATEGORY });
            assert_eq!(category(&config, "hand"), "Guest safe");
            assert_eq!(category(&config, "other"), if in_use { SUGGESTIVE_CATEGORY } else { EXPLICIT_CATEGORY });
            assert_eq!(apply_rules(&mut config).0.changed, 0);
        }
    }

    #[test]
    fn each_rating_files_its_image_and_an_uncertain_one_stays_put() {
        let mut config = library(true, &[
            ("explicit", scored(0.0, 3), Some((Rating::Explicit, false))),
            ("nudity", scored(0.9, 3), Some((Rating::Nudity, false))),
            ("suggestive", scored(0.0, 900), Some((Rating::Suggestive, false))),
            ("safe", scored(0.9, 900), Some((Rating::Safe, false))),
            ("unsure", scored(0.9, 3), Some((Rating::Unsure, false))),
            ("refused", scored(0.9, 3), Some((Rating::Refused, false))),
            ("unrated", scored(0.9, 3), None),
        ]);
        apply_rules(&mut config);
        assert_eq!(category(&config, "explicit"), EXPLICIT_CATEGORY);
        assert_eq!(category(&config, "nudity"), NUDITY_CATEGORY);
        assert_eq!(category(&config, "suggestive"), SUGGESTIVE_CATEGORY, "text on it does not matter");
        assert_eq!(category(&config, "safe"), HIGH_TEXT_CATEGORY);
        for hash in ["unsure", "refused", "unrated"] {
            assert_eq!(category(&config, hash), EXPLICIT_CATEGORY, "{hash}: NudeNet still decides");
        }
        // A second save changes nothing — `classified_at` drives the dashboard's activity strip.
        assert_eq!(apply_rules(&mut config).0.changed, 0);
    }

    #[test]
    fn kpop_takes_a_suggestive_frame_but_not_a_nude_one() {
        let titled = |rating| {
            let mut record = scored(0.0, 3);
            record.video_title = Some("aespa 'LEMONADE' MV".to_string());
            (record, Some((rating, true)))
        };
        let (revealing, rated) = titled(Rating::Suggestive);
        let (nude, nude_rated) = titled(Rating::Nudity);
        let mut config = library(true, &[
            ("revealing", revealing.clone(), rated),
            ("nude", nude, nude_rated),
            ("untitled", scored(0.0, 3), Some((Rating::Suggestive, true))),
            ("lyrics", ImageRecord { ocr_word_count: Some(900), ..revealing }, rated),
        ]);
        apply_rules(&mut config);
        assert_eq!(category(&config, "revealing"), kpop::KPOP_CATEGORY);
        assert_eq!(category(&config, "nude"), NUDITY_CATEGORY);
        assert_eq!(category(&config, "untitled"), kpop::KPOP_CATEGORY, "the model saw K-pop where no title said so");
        assert_eq!(category(&config, "lyrics"), HIGH_TEXT_CATEGORY, "High text should be high text");
        assert_eq!(apply_rules(&mut config).0.changed, 0);
    }

    #[test]
    fn a_hand_sorted_image_never_moves() {
        let mut manual = scored(0.0, 3);
        manual.category = Some("Guest safe".to_string());
        manual.classified_by = Some("manual".to_string());
        let mut config = library(true, &[("a", manual, Some((Rating::Explicit, false)))]);
        apply_rules(&mut config);
        assert_eq!(category(&config, "a"), "Guest safe");
    }

    #[test]
    fn a_refusal_reaches_the_summary_of_the_night() {
        let tally = VisionTally { described: 40, refused: 3, blank: 1, ..VisionTally::default() };
        assert_eq!(tally.sentence(), "40 described, 3 possibly refused by the model, 1 without a usable answer.");
    }
}

#[cfg(test)]
mod settings_file_tests {
    use super::*;

    fn settings_file(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("icat-settings-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir.join("settings.json")
    }

    #[test]
    fn settings_that_cannot_be_read_are_never_replaced_by_the_defaults() {
        let path = settings_file("broken");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        // A folder list written as one string, a write cut short, and an empty file.
        for broken in [r#"{ "lastRoot": "D:/a", "autoRefreshRoots": "D:/a" }"#, r#"{ "lastRoot": "D:/a", "vis"#, ""] {
            fs::write(&path, broken).unwrap();
            assert!(read_app_settings(&path).unreadable.is_some());
            let error = change_settings_file(&path, |settings| settings.dark_mode = Some(false)).unwrap_err();
            assert!(error.starts_with("Nothing was saved") && error.contains("settings.json"), "{error}");
            assert_eq!(fs::read_to_string(&path).unwrap(), broken, "left exactly as it was");
        }
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_first_start_has_the_defaults_and_can_save() {
        let path = settings_file("new");
        assert!(read_app_settings(&path).unreadable.is_none());
        change_settings_file(&path, |settings| settings.vision_model = Some("m".into())).unwrap();
        let settings = change_settings_file(&path, |settings| settings.dark_mode = Some(false)).unwrap();
        assert_eq!((settings.vision_model.as_deref(), settings.dark_mode), (Some("m"), Some(false)));
        let text = fs::read_to_string(&path).unwrap();
        assert!(!text.contains("unreadable"), "{text}");
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    /// The nightly run ends with a save, and somebody may be changing a setting at that moment.
    #[test]
    fn two_that_save_at_once_do_not_take_each_others_change_back() {
        let path = settings_file("together");
        std::thread::scope(|threads| {
            for n in 0..8 {
                let path = &path;
                threads.spawn(move || {
                    for m in 0..5 {
                        change_settings_file(path, |settings| settings.known_roots.push(format!("{n}-{m}"))).unwrap();
                    }
                });
            }
        });
        assert_eq!(read_app_settings(&path).known_roots.len(), 40);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}

/// What the nightly run says about itself, and how it is stopped.
#[cfg(test)]
mod nightly_run_tests {
    use super::*;

    #[test]
    fn a_stop_is_not_wiped_by_the_next_pass_starting() {
        let shared = Arc::new(Mutex::new(auto_run::RunState::default()));
        let (running, cancel) = (AtomicBool::new(false), AtomicBool::new(true));
        assert!(begin_pass(&shared, &running, &cancel), "an old flag is no Stop of this run");
        assert!(running.load(Ordering::SeqCst) && !cancel.load(Ordering::SeqCst));

        running.store(false, Ordering::SeqCst);
        cancel.store(true, Ordering::SeqCst);
        shared.lock().unwrap().cancel_requested = true;
        assert!(!begin_pass(&shared, &running, &cancel));
        assert!(cancel.load(Ordering::SeqCst) && !running.load(Ordering::SeqCst));
        assert!(stop_requested(&shared));
    }

    /// The night of 2026-12-29 said "sorting did not finish" and nothing about why.
    #[test]
    fn sorting_that_broke_off_is_counted_and_says_why() {
        let mut tally = VisionTally { described: 3316, ..VisionTally::default() };
        tally.sort((5000, None));
        tally.sort((419, Some("Sorting did not finish: Model is unloaded. Load it and try again".to_string())));
        assert_eq!(tally.sentence(), "3316 described, 5419 sorted by type and topic. Sorting did not finish: Model is unloaded.");
    }

    #[test]
    fn a_run_that_ends_with_the_working_window_is_not_called_cancelled() {
        assert_eq!(stopped_summary(false, 1, 1), "Cancelled after 1 of 1 folder.");
        assert_eq!(
            stopped_summary(true, 1, 3),
            "Stopped when the working window closed, after 1 of 3 folders; the rest is left for the next run."
        );
    }

    #[test]
    fn a_problem_is_told_in_one_sentence() {
        assert_eq!(first_sentence("NudeNet model is not installed. Open Settings, press Download."), "NudeNet model is not installed.");
        assert_eq!(first_sentence("os error 5"), "os error 5.");
        assert_eq!(first_sentence("Is it on?"), "Is it on?");
    }
}

#[cfg(test)]
mod sidecar_safety_tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("icat-sidecar-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn one_image() -> LibraryConfig {
        LibraryConfig {
            images: HashMap::from([("a".to_string(), ImageRecord { category: Some("Guest safe".into()), ..Default::default() })]),
            ..Default::default()
        }
    }

    fn described(root: &Path, hash: &str, facts: records::Facts, title: &str) -> records::Record {
        let record = records::Record { title: title.into(), description: format!("{title}, seen up close."), facts, ..Default::default() };
        let reply = records::Reply::Record(Box::new(record.clone()));
        records::save(&records::open(root).unwrap(), hash, &reply, None, "an-older-model", "2026-12-01T00:00:00.000Z").unwrap();
        record
    }

    /// A description that was saved in the database and could not be written as a file: the image is not described
    /// again, so the files have to come from the record.
    #[test]
    fn a_description_whose_files_were_not_written_gets_them_at_the_next_run() {
        let root = scratch("undescribed");
        let desc_dir = root.join(VISION_DESC_DIR_NAME);
        fs::create_dir_all(&desc_dir).unwrap();
        let record = described(&root, "a", records::Facts::default(), "A lake");
        let chars = record.as_description_text().chars().count() as u32;
        let mut config = one_image();
        config.images.get_mut("a").unwrap().last_known_path = "2026-12/lake.png".into();

        assert_eq!(descriptions_not_noted(&root, &desc_dir, &config), [("a".to_string(), chars)]);
        assert_eq!(fs::read_to_string(desc_dir.join("a.txt")).unwrap(), record.as_description_text());
        let file: serde_json::Value = serde_json::from_str(&fs::read_to_string(desc_dir.join("a.json")).unwrap()).unwrap();
        assert_eq!((file["model"].as_str(), file["analyzedAt"].as_str()), (Some("an-older-model"), Some("2026-12-01T00:00:00.000Z")), "who wrote it, not who copied it");
        assert_eq!((file["name"].as_str(), file["relativePath"].as_str()), (Some("lake.png"), Some("2026-12/lake.png")));

        // An older description under the same name is replaced; one the library knows about is left alone.
        fs::write(desc_dir.join("a.txt"), "what an earlier model said").unwrap();
        descriptions_not_noted(&root, &desc_dir, &config);
        assert_eq!(fs::read_to_string(desc_dir.join("a.txt")).unwrap(), record.as_description_text());
        config.images.get_mut("a").unwrap().vision_desc_chars = Some(chars);
        assert!(descriptions_not_noted(&root, &desc_dir, &config).is_empty());

        // Still no writing it: not noted either, so the run after this one tries again.
        config.images.get_mut("a").unwrap().vision_desc_chars = None;
        assert!(descriptions_not_noted(&root, &root.join("no such folder"), &config).is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn ratings_can_be_asked_for_and_left_out_with_and_without_words() {
        let root = scratch("ratings");
        fs::create_dir_all(root.join(VISION_DESC_DIR_NAME)).unwrap();
        let nude = || records::Facts { genital_object: "yes".into(), ..Default::default() };
        assert_eq!(records::rate(&nude()), Rating::Nudity, "the test needs a picture that is rated so");
        let mut config = LibraryConfig::default();
        for (age, (hash, title)) in [("a", "A beach at night"), ("b", "A beach at noon"), ("c", "A forest at night"), ("d", "A forest at noon")].iter().enumerate() {
            let facts = if age < 2 { nude() } else { records::Facts::default() };
            described(&root, hash, facts, title);
            let image = ImageRecord { last_known_path: format!("{hash}.png"), modified_ms: Some(age as u64), ..Default::default() };
            config.images.insert(hash.to_string(), image);
        }
        // Nobody has rated this one yet.
        config.images.insert("e".into(), ImageRecord { last_known_path: "beach_new.png".into(), modified_ms: Some(9), ..Default::default() });
        save_library_config(&root, &config).unwrap();
        search::sync(&root, &search::stamp(&root), &search_sources(&config), |_, _| {}).unwrap();
        let found = |query: &str| find_images(&root, query, 0).unwrap().hits.into_iter().map(|hit| hit.hash).collect::<Vec<_>>();

        assert_eq!(found("rating:nudity"), ["b", "a"], "the newest first, every time");
        assert_eq!(found("rating:nudity -night"), ["b"]);
        assert_eq!(found("-rating:nudity"), ["e", "d", "c"]);
        let mut beach = found("beach -rating:nudity");
        assert_eq!(beach, ["e"]);
        beach = found("beach");
        beach.sort();
        assert_eq!(beach, ["a", "b", "e"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_mark_goes_when_its_image_is_moved_out_of_that_category() {
        let root = scratch("marks");
        let image = |category: &str| ImageRecord { category: Some(category.into()), classified_by: Some("manual".into()), last_known_path: "a.png".into(), ..Default::default() };
        let mut config = LibraryConfig {
            categories: ["Low quality", "Previously pinned", "Maps"].map(String::from).to_vec(),
            images: ["a", "b", "c", "d"].iter().map(|hash| (hash.to_string(), image("Low quality"))).collect(),
            ..Default::default()
        };
        save_library_config(&root, &config).unwrap();
        // Set as a mark, by hand: that one has nothing to do with the category.
        history::set_by_person(&mut history::open(&root).unwrap(), "mark", "low quality", &["d".to_string()]).unwrap();
        let marked = || {
            let mut found: Vec<_> = history::marked(&root).unwrap().into_iter().map(|(hash, mark)| format!("{hash} {mark}")).collect();
            found.sort();
            found
        };
        assert_eq!(marked().len(), 4);

        config.images.insert("a".into(), image("Maps"));
        config.images.insert("b".into(), image("Previously pinned"));
        config.images.insert("d".into(), image("Maps"));
        save_library_config(&root, &config).unwrap();
        assert_eq!(marked(), ["b previously pinned", "c low quality", "d low quality"]);

        // The category is gone, not the images from it. Nor does an image that left the library lose anything.
        rename_category_in(&mut config, "Low quality", "Blurry").unwrap();
        config.images.remove("b");
        save_library_config(&root, &config).unwrap();
        assert_eq!(marked(), ["b previously pinned", "c low quality", "d low quality"]);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_library_that_cannot_be_read_is_never_overwritten() {
        let root = scratch("broken");
        for broken in ["", "{ \"images\": { \"a\": { \"lastKno"] {
            fs::write(sidecar_path(&root), broken).unwrap();
            let config = load_library_config(&root);
            assert!(config.images.is_empty() && config.unreadable.is_some());
            assert!(save_library_config(&root, &config).unwrap_err().starts_with("Nothing was saved"));
            // The shape every pass uses.
            let mut results = vec![("a".to_string(), 5)];
            assert!(commit_vision_results(&root, &mut results).is_err());
            assert_eq!(results.len(), 1, "kept for the next save");
            assert_eq!(fs::read_to_string(sidecar_path(&root)).unwrap(), broken, "left exactly as it was");
        }
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_new_library_still_starts_empty_and_saves() {
        let root = scratch("new");
        let config = load_library_config(&root);
        assert!(config.unreadable.is_none());
        save_library_config(&root, &config).unwrap();
        save_library_config(&root, &one_image()).unwrap();
        assert_eq!(load_library_config(&root).images["a"].category.as_deref(), Some("Guest safe"));
        let left: Vec<_> = fs::read_dir(&root).unwrap().filter_map(|entry| entry.ok()).map(|entry| entry.file_name()).collect();
        let mut left: Vec<_> = left.into_iter().filter(|name| *name != history::DB_FILE_NAME && *name != history::DIR_NAME).collect();
        left.sort();
        assert_eq!(left, [SIDECAR_FILE_NAME], "no temporary file stays behind");
        let _ = fs::remove_dir_all(&root);
    }

    /// Another program half-way through writing: wait for it instead of believing it.
    #[test]
    fn a_read_that_lands_in_the_middle_of_a_write_waits_for_the_rest() {
        let root = scratch("torn");
        save_library_config(&root, &one_image()).unwrap();
        let whole = fs::read_to_string(sidecar_path(&root)).unwrap();
        fs::write(sidecar_path(&root), &whole[..whole.len() / 2]).unwrap();
        let path = sidecar_path(&root);
        let writer = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(150));
            fs::write(path, whole).unwrap();
        });
        let config = load_library_config(&root);
        writer.join().unwrap();
        assert!(config.unreadable.is_none());
        assert_eq!(config.images.len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    /// Opens the library the way Python's `open()` or a scanner does: nobody may replace it meanwhile.
    fn hold_open(root: &Path) -> File {
        use std::os::windows::fs::OpenOptionsExt;
        const READ_AND_WRITE_BUT_NOT_DELETE: u32 = 0x1 | 0x2;
        fs::OpenOptions::new().read(true).share_mode(READ_AND_WRITE_BUT_NOT_DELETE).open(sidecar_path(root)).unwrap()
    }

    #[test]
    fn a_save_waits_for_a_program_that_holds_the_file() {
        let root = scratch("held");
        save_library_config(&root, &LibraryConfig::default()).unwrap();
        let held = hold_open(&root);
        assert!(fs::rename(sidecar_path(&root), root.join("elsewhere")).is_err(), "the hold has to be a real one");
        let reader = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(1800));
            drop(held);
        });
        save_library_config(&root, &one_image()).unwrap();
        reader.join().unwrap();
        assert_eq!(load_library_config(&root).images.len(), 1);
        let _ = fs::remove_dir_all(&root);
    }

    /// Held for longer than any save waits: refused, nothing lost, and the next save takes it along.
    #[test]
    fn results_survive_a_save_that_was_refused() {
        let root = scratch("refused");
        save_library_config(&root, &one_image()).unwrap();
        let held = hold_open(&root);
        let mut results = vec![("a".to_string(), 5)];
        assert!(commit_vision_results(&root, &mut results).is_err());
        assert_eq!(results.len(), 1);
        assert_eq!(load_library_config(&root).images["a"].vision_desc_chars, None, "the old file, whole");
        drop(held);
        commit_vision_results(&root, &mut results).unwrap();
        assert!(results.is_empty());
        assert_eq!(load_library_config(&root).images["a"].vision_desc_chars, Some(5));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn readers_never_see_a_half_written_library() {
        let root = scratch("atomic");
        let mut big = one_image();
        for n in 0..4000 {
            big.images.insert(format!("image-{n}"), ImageRecord { last_known_path: format!("2026-01/{n}.png"), ..Default::default() });
        }
        save_library_config(&root, &big).unwrap();
        let (path, stop) = (sidecar_path(&root), Arc::new(AtomicBool::new(false)));
        let reader = std::thread::spawn({
            let stop = Arc::clone(&stop);
            move || {
                let (mut reads, mut torn) = (0, 0);
                while !stop.load(Ordering::SeqCst) {
                    if let Ok(data) = fs::read_to_string(&path) {
                        reads += 1;
                        torn += usize::from(serde_json::from_str::<LibraryConfig>(&data).is_err());
                    }
                }
                (reads, torn)
            }
        });
        for _ in 0..25 {
            save_library_config(&root, &big).unwrap();
        }
        stop.store(true, Ordering::SeqCst);
        let (reads, torn) = reader.join().unwrap();
        assert!(reads > 0);
        assert_eq!(torn, 0, "of {reads} reads");
        let _ = fs::remove_dir_all(&root);
    }
}

#[cfg(test)]
mod history_tests {
    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("icat-history-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn image(category: &str, by: &str) -> ImageRecord {
        ImageRecord { category: Some(category.into()), classified_by: Some(by.into()), ..Default::default() }
    }

    fn library(images: &[(&str, &str, &str)]) -> LibraryConfig {
        LibraryConfig {
            images: images.iter().map(|(hash, category, by)| (hash.to_string(), image(category, by))).collect(),
            ..Default::default()
        }
    }

    fn category(root: &Path, hash: &str) -> String {
        load_library_config(root).images[hash].category.clone().unwrap_or_default()
    }

    fn pause() -> String {
        std::thread::sleep(Duration::from_millis(5));
        let at = now_iso();
        std::thread::sleep(Duration::from_millis(5));
        at
    }

    #[test]
    fn going_back_restores_labels_but_not_hand_sorting_levels_or_newer_images() {
        let root = scratch("back");
        save_library_config(&root, &library(&[("moved", "Low Text", "auto"), ("hand", "Low Text", "auto"), ("nsfw", "Low Text", "auto")])).unwrap();
        let before = pause();
        save_library_config(
            &root,
            &library(&[("moved", "K-pop", "auto-kpop"), ("hand", "High Text", "manual"), ("nsfw", "Explicit", "auto-rating"), ("new", "Low Text", "auto")]),
        )
        .unwrap();

        let plan = go_back_to(&root, &before, false, false).unwrap();
        assert_eq!((plan.changed, plan.kept_by_hand, plan.kept_level, plan.newer, plan.applied), (1, 1, 1, 1, false));
        assert_eq!(category(&root, "moved"), "K-pop", "a preview changes nothing");

        assert!(go_back_to(&root, &before, false, true).unwrap().applied);
        assert_eq!(category(&root, "moved"), "Low Text");
        assert_eq!(category(&root, "hand"), "High Text");
        assert_eq!(category(&root, "nsfw"), "Explicit");
        assert_eq!(category(&root, "new"), "Low Text");
        assert_eq!(fs::read_dir(history::dir(&root).join("backups")).unwrap().filter(|entry| {
            entry.as_ref().unwrap().file_name().to_string_lossy().contains("before-going-back")
        }).count(), 1);

        // Only when asked for in so many words.
        go_back_to(&root, &before, true, true).unwrap();
        assert_eq!(category(&root, "nsfw"), "Low Text");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_restored_label_survives_the_rules_until_the_newest_is_asked_for() {
        let root = scratch("settled");
        let mut config = library(&[("a", "K-pop", "restored")]);
        let record = config.images.get_mut("a").unwrap();
        (record.ocr_word_count, record.ocr_text_area_ratio) = (Some(0), Some(0.0));
        save_library_config(&root, &config).unwrap();
        let mut config = load_library_config(&root);
        apply_rules(&mut config);
        assert_eq!(config.images["a"].category.as_deref(), Some("K-pop"));
        assert_eq!(return_to_newest(&root).unwrap(), 1);
        assert_eq!(category(&root, "a"), "Low Text");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_edit_by_another_app_is_noted_at_the_next_save() {
        let root = scratch("other-app");
        save_library_config(&root, &library(&[("a", "Low Text", "auto")])).unwrap();
        let text = fs::read_to_string(sidecar_path(&root)).unwrap().replace("Low Text", "Explicit").replace("\"auto\"", "\"manual\"");
        fs::write(sidecar_path(&root), text).unwrap();
        let config = load_library_config(&root);
        save_library_config(&root, &config).unwrap();
        let changes = history::of_image(&root, "a").unwrap();
        assert!(changes.iter().any(|change| change.field == "category"
            && change.old.as_deref() == Some("Low Text")
            && change.new.as_deref() == Some("Explicit")
            && change.new_by.as_deref() == Some("manual")));
        assert!(changes.iter().any(|change| change.field == "level" && change.new.as_deref() == Some("explicit")));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_level_from_the_model_goes_up_by_itself_and_down_only_when_accepted() {
        let root = scratch("held");
        let mut db = history::open(&root).unwrap();
        let mut say = |value: &str, by: &str| {
            let label = (Some(value.to_string()), Some(by.to_string()));
            history::note(&mut db, history::LEVEL, "test", [("a", label, None)]).unwrap();
        };
        let level = || {
            history::open(&root).unwrap().query_row("SELECT value FROM labels WHERE field = 'level'", [], |row| row.get::<_, String>(0)).unwrap()
        };
        say("explicit", "quick check");
        say("safe", "rating");
        assert_eq!(level(), "safe", "the full rating may correct the quick check");
        say("suggestive", "rating");
        say("explicit", "rating");
        assert_eq!(level(), "explicit");
        say("safe", "rating");
        assert_eq!(level(), "explicit");
        assert_eq!(history::overview(&root).unwrap().held, 1);
        assert_eq!(history::accept_held(&root, None).unwrap(), 1);
        assert_eq!(level(), "safe");
        say("explicit", "rating");
        say("safe", "rating");
        say("explicit", "rating");
        assert_eq!(history::overview(&root).unwrap().held, 0, "nothing waits once the rules agree again");
        say("safe", "manual");
        assert_eq!(level(), "safe", "the user's own word counts at once");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn old_backups_become_the_first_versions_and_finished_months_are_sealed_readable() {
        let root = scratch("import");
        let copy = |name: &str, category: &str, at: &str, made: u64| {
            let path = root.join(format!("{SIDECAR_FILE_NAME}.{name}"));
            let text = serde_json::json!({ "images": { "a": { "category": category, "classifiedBy": "auto", "classifiedAt": at } } }).to_string();
            fs::write(&path, text).unwrap();
            File::options().write(true).open(&path).unwrap().set_modified(UNIX_EPOCH + Duration::from_secs(made)).unwrap();
        };
        // 2026-07-15 and 2026-10-28.
        copy("backup-20260715-1", "High Text", "2026-07-14T10:00:00.000Z", 1_784_073_600);
        copy("bak-before-review", "K-pop", "2026-10-01T10:00:00.000Z", 1_793_145_600);
        save_library_config(&root, &library(&[("a", "Mosaic", "auto-mosaic")])).unwrap();

        let past = history::of_image(&root, "a").unwrap();
        let categories: Vec<_> = past.iter().filter(|change| change.field == "category").map(|change| (change.at.get(..10).unwrap(), change.new.as_deref().unwrap())).collect();
        assert_eq!(&categories[..2], &[("2026-07-14", "High Text"), ("2026-10-01", "K-pop")]);
        assert_eq!(categories[2].1, "Mosaic");

        let sealed = history::dir(&root).join("labels-2026-07.jsonl.zst");
        let text = String::from_utf8(history::read_packed(&sealed).unwrap()).unwrap();
        let line: serde_json::Value = serde_json::from_str(text.trim()).unwrap();
        assert_eq!((&line["id"], &line["new"], &line["source"]), (&"a".into(), &"High Text".into(), &"backup: 20260715 1".into()));
        assert!(history::dir(&root).join("README.txt").exists());

        // A history that was only looked at first still takes the backups in.
        let looked_at = scratch("import-looked-at");
        fs::copy(root.join(format!("{SIDECAR_FILE_NAME}.bak-before-review")), looked_at.join(format!("{SIDECAR_FILE_NAME}.bak-x"))).unwrap();
        assert!(history::overview(&looked_at).unwrap().versions.is_empty());
        save_library_config(&looked_at, &library(&[("a", "Mosaic", "auto-mosaic")])).unwrap();
        assert!(history::of_image(&looked_at, "a").unwrap().iter().any(|change| change.new.as_deref() == Some("K-pop")));
        let _ = fs::remove_dir_all(&looked_at);

        // Going back reads the sealed months.
        go_back_to(&root, "2026-09-01", false, true).unwrap();
        assert_eq!(category(&root, "a"), "High Text");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn an_answer_is_kept_before_it_is_replaced_or_it_is_not_replaced() {
        let root = scratch("answers");
        let reply = |text: &str| records::Reply::Record(Box::new(records::Record { description: text.into(), ..Default::default() }));
        let db = records::open(&root).unwrap();
        records::save(&db, "a", &reply("The first answer."), None, "one", "2026-12-01T00:00:00.000Z").unwrap();
        records::save(&db, "a", &reply("The second answer."), None, "two", "2026-12-02T00:00:00.000Z").unwrap();
        let kept: String = history::open(&root).unwrap().query_row("SELECT answer FROM old_answers", [], |row| row.get(0)).unwrap();
        assert!(kept.contains("The first answer.") && kept.contains("\"model\":\"one\""));

        // The history cannot be written: the answer there is stays.
        for end in ["", "-journal"] {
            let _ = fs::remove_file(root.join(format!("{}{end}", history::DB_FILE_NAME)));
        }
        fs::create_dir(history::db_path(&root)).unwrap();
        assert!(records::save(&db, "a", &reply("The third answer."), None, "three", "2026-12-03T00:00:00.000Z").is_err());
        assert_eq!(records::by_hash(&root, ["a"])["a"].description, "The second answer.");
        drop(db);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_label_the_user_set_in_a_viewer_is_not_touched_and_changes_are_counted() {
        let root = scratch("viewer-label");
        let mut db = history::open(&root).unwrap();
        let version = |db: &rusqlite::Connection| {
            db.query_row("SELECT value FROM meta WHERE key = 'labels-version'", [], |row| row.get::<_, String>(0)).unwrap()
        };
        let label = |value: &str, by: &str| (Some(value.to_string()), Some(by.to_string()));
        history::note(&mut db, history::LEVEL, "test", [("a", label("safe", "rating"), None)]).unwrap();
        assert_eq!(version(&db), "1");
        history::note(&mut db, history::LEVEL, "test", [("a", label("safe", "rating"), None)]).unwrap();
        assert_eq!(version(&db), "1", "nothing changed");
        db.execute("UPDATE labels SET value = 'explicit', decided_by = 'hand'", []).unwrap();
        history::note(&mut db, history::LEVEL, "test", [("a", label("suggestive", "rating"), None)]).unwrap();
        let now: String = db.query_row("SELECT value FROM labels", [], |row| row.get(0)).unwrap();
        assert_eq!((now.as_str(), version(&db).as_str()), ("explicit", "1"));
        drop(db);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn text_amount_and_marks_are_kept_apart_from_the_category() {
        let mut config = library(&[("kpop", "K-pop", "auto-kpop"), ("page", "High Text", "auto"), ("hand", "Low Text", "manual"), ("bad", "Low quality", "manual"), ("new", "Low Text", "auto")]);
        for (hash, words, area) in [("kpop", 0, 0.0), ("page", 900, 0.5), ("hand", 900, 0.5), ("bad", 0, 0.0)] {
            let record = config.images.get_mut(hash).unwrap();
            (record.ocr_word_count, record.ocr_text_area_ratio) = (Some(words), Some(area));
        }
        let text: HashMap<_, _> = text_amounts(&config).into_iter().map(|(hash, (value, _))| (hash, value.unwrap())).collect();
        assert_eq!((text["kpop"].as_str(), text["page"].as_str(), text["hand"].as_str(), text.contains_key("new")), ("low", "high", "low", false));
        assert_eq!(marks(&config), [("bad", (Some("low quality".to_string()), Some("manual".to_string())))]);
    }

    #[test]
    fn a_run_is_written_down_with_what_it_answered_and_an_empty_one_is_not() {
        let root = scratch("runs");
        let db = records::open(&root).unwrap();
        let answer = records::Reply::Record(Box::new(records::Record { description: "A road.".into(), ..Default::default() }));
        {
            let _run = history::RunNote::start(&root, "describe", "one", 3, serde_json::json!({ "instructions": "Look." }));
            records::save(&db, "a", &answer, None, "one", &now_iso()).unwrap();
            records::save(&db, "b", &answer, None, "one", &now_iso()).unwrap();
        }
        pause();
        drop(history::RunNote::start(&root, "describe", "two", 3, serde_json::json!({})));
        let runs = history::overview(&root).unwrap().runs;
        assert_eq!(runs.len(), 1);
        assert_eq!((runs[0].model.as_str(), runs[0].items, runs[0].ended_at.is_some()), ("one", 2, true));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn the_details_of_an_image_are_whole() {
        let root = scratch("details");
        let long = "A road through a forest. ".repeat(200).trim().to_string();
        let long_len = long.len();
        let record = records::Record { description: long.clone(), title: "Maps".into(), tags: vec!["road".into()], ..Default::default() };
        records::save(&records::open(&root).unwrap(), "a", &records::Reply::Record(Box::new(record)), None, "one", &now_iso()).unwrap();
        history::set_by_person(&mut history::open(&root).unwrap(), "topic", "driving", &["a".to_string()]).unwrap();
        let text_file = text_index::text_file_path(&text_dir_path(&root), "a");
        fs::create_dir_all(text_file.parent().unwrap()).unwrap();
        fs::write(&text_file, "word ".repeat(5000)).unwrap();

        let found = image_details(&root, "a").unwrap();
        assert_eq!((found.description, found.window_title.as_str(), found.tags), (long, "Maps", vec!["road".to_string()]));
        assert_eq!((found.text.len(), found.labels["topic"].as_str()), (25_000, "driving"));

        // One nobody has looked at has nothing, and one from before the records has its text file.
        assert_eq!(image_details(&root, "b").unwrap().description, "");
        fs::create_dir_all(root.join(VISION_DESC_DIR_NAME)).unwrap();
        fs::write(root.join(VISION_DESC_DIR_NAME).join("c.txt"), "An older description.").unwrap();
        assert_eq!(image_details(&root, "c").unwrap().description, "An older description.");

        // The cards on screen get the same words, all in one go.
        let cards = card_texts(&root, ["a", "b", "c"].map(String::from).to_vec());
        assert_eq!((cards["a"].description.len(), cards["a"].tags.len()), (long_len, 1));
        assert_eq!((cards["b"].description.as_str(), cards["c"].description.as_str()), ("", "An older description."));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn a_level_is_kept_apart_from_the_category() {
        let mut config = library(&[("kpop", "K-pop", "manual"), ("guest", "Guest safe", "manual"), ("hand", "Explicit", "manual"), ("new", "Low Text", "auto")]);
        config.ratings_in_use = true;
        let rated = |rating| records::Rated { rating, kpop: false, yoga: false };
        config.ratings = Some(Arc::new(HashMap::from([
            ("kpop".to_string(), rated(Rating::Suggestive)),
            ("guest".to_string(), rated(Rating::Suggestive)),
            ("hand".to_string(), rated(Rating::Safe)),
        ])));
        let levels: HashMap<_, _> = content_levels(&config).into_iter().map(|(hash, (value, _))| (hash, value.unwrap())).collect();
        assert_eq!(levels["kpop"], "suggestive");
        assert_eq!(levels["guest"], "guest safe");
        assert_eq!(levels["hand"], "explicit");
        assert_eq!(levels["new"], "not checked");
    }
}
