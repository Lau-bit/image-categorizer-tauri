//! Local vision-model description pass.
//!
//! Sends each image to an OpenAI-compatible chat-completions endpoint (LM Studio at
//! `http://localhost:1234/v1/chat/completions` by default) with a base64 data URL, and returns the
//! model's prose description. The prose is what other apps (e.g. Local LLM Chat) read back as a
//! text stand-in for the picture.
//!
//! The image is re-encoded to a size-bounded JPEG before sending: it guarantees a format the model
//! accepts and keeps the POST body small enough that inference — not upload — is the bottleneck.

use std::io::Cursor;
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use image::ExtendedColorType;

use crate::records;

/// Longest edge (px) the image is downscaled to before sending. Big enough to keep a title bar and
/// road signs legible to the model, small enough to keep the request light.
pub const MAX_EDGE: u32 = 1280;

/// Longest edge (px) for the single retry an image gets after the model server went down while it
/// was being described.
///
/// Gemma 4's vision tower spends roughly one token per 48×48 px, and llama.cpp aborts the whole
/// server when one image's tokens exceed the micro-batch (`n_ubatch`, LM Studio's default 512) —
/// "non-causal attention requires n_ubatch >= n_tokens". A 1280×720 screenshot is ~380 tokens and
/// fine; a near-square 1280×1024 region capture is ~570 and takes the server down. At 896 even a
/// square image is ~350 tokens, under 512 with room to spare, so the retry survives on a server
/// that was never reconfigured.
pub const RETRY_MAX_EDGE: u32 = 896;
const JPEG_QUALITY: u8 = 82;

/// Idle TTL, in seconds, attached to every chat request this process sends — `0` sends none.
///
/// Process-global on purpose: it is a policy about a process-wide resource (how long a model *this
/// process loaded* may sit resident), not a per-call argument, and threading it through six call
/// sites would only copy one value around. `lib.rs` sets it at startup and whenever the setting
/// changes; `model_lease` is what reasons about it.
///
/// **LM Studio binds `ttl` at load time.** The field takes effect only on the request that
/// JIT-loads the model, and is ignored — the countdown merely reset — when the model is already
/// resident. That is exactly the semantics wanted here: this app can shorten the idle life of a
/// model it loaded, and can never shorten one another app or the GUI loaded. Verified 2026-08-07
/// against LM Studio 0.3.x: `ttl:300` sent at an already-loaded `gemma-4-26b-a4b` left `lms ps`
/// reporting `60m / 1h`, while the same field on a cold model came up `5m / 5m`. Any request from
/// any client resets the countdown, so another app's traffic keeps the model alive with no
/// coordination on this side. Servers that are not LM Studio ignore the extra field.
static IDLE_TTL_SECS: AtomicU32 = AtomicU32::new(0);

/// Sets the `ttl` sent with every subsequent request; `0` disables it.
pub fn set_idle_ttl_secs(seconds: u32) {
    IDLE_TTL_SECS.store(seconds, Ordering::Relaxed);
}

pub fn idle_ttl_secs() -> u32 {
    IDLE_TTL_SECS.load(Ordering::Relaxed)
}

/// Folds the configured idle TTL into a request body. Separate from the body builders so the
/// behaviour is testable without an endpoint.
fn with_idle_ttl(mut body: serde_json::Value) -> serde_json::Value {
    let seconds = idle_ttl_secs();
    if seconds > 0 {
        if let Some(map) = body.as_object_mut() {
            map.insert("ttl".to_string(), serde_json::json!(seconds));
        }
    }
    body
}

/// Whether the endpoint currently holds a given model in memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelState {
    Loaded,
    NotLoaded,
    /// The server didn't answer, or isn't LM Studio. Only LM Studio's `/api/v0/models` reports
    /// residency — the OpenAI-compatible `/v1/models` lists every *downloaded* model regardless.
    Unknown,
}

/// Encodes bytes as standard (padded) base64. Kept dependency-free — it is a few lines and avoids
/// pulling in a crate just for the data URL.
fn base64_encode(data: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity((data.len() + 2) / 3 * 4);
    for chunk in data.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(TABLE[((n >> 18) & 63) as usize] as char);
        out.push(TABLE[((n >> 12) & 63) as usize] as char);
        out.push(if chunk.len() > 1 { TABLE[((n >> 6) & 63) as usize] as char } else { '=' });
        out.push(if chunk.len() > 2 { TABLE[(n & 63) as usize] as char } else { '=' });
    }
    out
}

/// How an error about the picture itself begins, as against one from the model server.
pub const CANNOT_OPEN: &str = "Cannot open image";

/// Loads `path`, downscales it to fit `max_edge`, and returns a `data:image/jpeg;base64,...` URL.
fn image_to_jpeg_data_url(path: &Path, max_edge: u32) -> Result<String, String> {
    let img = crate::thumbnails::open_picture(path).map_err(|e| format!("{CANNOT_OPEN}: {e}"))?;
    let (w, h) = (img.width(), img.height());
    let img = if w.max(h) > max_edge {
        let scale = max_edge as f32 / w.max(h) as f32;
        let nw = ((w as f32 * scale) as u32).max(1);
        let nh = ((h as f32 * scale) as u32).max(1);
        img.resize(nw, nh, image::imageops::FilterType::Triangle)
    } else {
        img
    };
    let rgb = img.to_rgb8();

    let mut buffer: Vec<u8> = Vec::new();
    {
        let mut cursor = Cursor::new(&mut buffer);
        let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut cursor, JPEG_QUALITY);
        encoder
            .encode(rgb.as_raw(), rgb.width(), rgb.height(), ExtendedColorType::Rgb8)
            .map_err(|e| format!("{CANNOT_OPEN}: JPEG encode failed: {e}"))?;
    }

    Ok(format!("data:image/jpeg;base64,{}", base64_encode(&buffer)))
}

/// Longest one model request may take, end to end. A big vision request can legitimately take a
/// couple of minutes; one that has not answered in five has not been answered at all.
///
/// The Describe pass enforces this itself, on the wall clock (`cancellable::until_cancelled_or_deadline`),
/// because the socket cannot be trusted to: on 2026-09-15 a request LM Studio accepted during a model
/// reload was never answered, and the old 300 s *read* timeout never fired.
pub const REQUEST_DEADLINE: Duration = Duration::from_secs(300);

/// A ureq agent with sane timeouts for a local model. Connection is quick; the rest of the request
/// gets an OVERALL ceiling rather than a per-read one — a per-read timeout bounds neither the upload
/// of the image nor a server that trickles bytes, and `.timeout` covers writes too. It sits a little
/// past [`REQUEST_DEADLINE`] on purpose: the wall-clock bound in the pass fires first and says what
/// happened in its own words, and this one lets the abandoned worker thread end instead of holding
/// its socket forever.
pub fn build_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(10))
        .timeout(REQUEST_DEADLINE + Duration::from_secs(30))
        .build()
}

/// A short-tempered agent for the background lease work — the residency probe and the keep-alive
/// poke. Both run on a timer against a local server and must never wedge the watchdog for the five
/// minutes `build_agent` is willing to wait on a real inference.
pub fn build_probe_agent() -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_secs(5))
        .timeout_read(Duration::from_secs(30))
        .build()
}

/// Asks for one image's structured record (`records`) — what the Describe pass uses.
///
/// `api_key`, when `Some`, is sent as an `Authorization: Bearer <key>` header — LM Studio rejects every
/// request with `invalid_api_key` when its "Require API token" auth is on and no token is supplied.
/// `max_edge` is [`MAX_EDGE`] normally, [`RETRY_MAX_EDGE`] for the one smaller retry after an image took
/// the model server down.
///
/// It replaced a free-prose request, and three things about it were measured on 2026-12-22 (`records`,
/// module doc): the answer is held to `records::SCHEMA`, without which this model refuses about a third of explicit
/// images; reasoning is off, which these models otherwise spend the token budget on; and the server
/// answering with nothing usable is a `Reply`, not an error, so it is recorded instead of retried every
/// night.
pub fn catalogue_image(
    agent: &ureq::Agent,
    endpoint: &str,
    model: &str,
    api_key: Option<&str>,
    path: &Path,
    max_edge: u32,
) -> Result<records::Reply, String> {
    const SCHEMA_SLOT: &str = "@record-schema@";
    let data_url = image_to_jpeg_data_url(path, max_edge)?;
    let body = with_idle_ttl(serde_json::json!({
        "model": model,
        "messages": [{
            "role": "user",
            "content": [
                { "type": "text", "text": records::prompt() },
                { "type": "image_url", "image_url": { "url": data_url } }
            ]
        }],
        "max_tokens": records::MAX_COMPLETION_TOKENS,
        "temperature": 0,
        "reasoning_effort": "none",
        "response_format": SCHEMA_SLOT,
        "stream": false
    }));
    // Spliced in as text: a `Value` would sort the fields, and the model answers in schema order.
    let body = serde_json::to_string(&body)
        .map_err(|e| format!("Failed to build request: {e}"))?
        .replacen(&format!("\"{SCHEMA_SLOT}\""), records::SCHEMA, 1);

    let mut request = agent.post(endpoint).set("Content-Type", "application/json");
    if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        request = request.set("Authorization", &format!("Bearer {key}"));
    }
    let response = match request.send_string(&body) {
        Ok(response) => response,
        Err(ureq::Error::Status(code, response)) => return Err(status_error(endpoint, code, response)),
        Err(error) => return Err(format!("Vision request to {endpoint} failed: {error}")),
    };
    let text = response.into_string().map_err(|e| format!("Failed to read vision response: {e}"))?;
    let json: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("Vision response was not JSON: {e}"))?;
    match json["choices"].get(0) {
        Some(choice) => Ok(records::parse_reply(choice)),
        // LM Studio answers some failures with 200 and an `error` body: the server's trouble, not an
        // answer about the picture.
        None => Err(format!(
            "The endpoint answered without a result: {}",
            text.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(240).collect::<String>()
        )),
    }
}

/// Sends a text-only chat completion and returns the model's trimmed reply.
///
/// Same endpoint, auth and error handling as `describe_image`, minus the picture — used by passes
/// that reason over descriptions the vision pass already produced. That distinction matters for
/// cost: re-reading 10k images through a vision model is hours of GPU, whereas re-reading their
/// prose is a text pass that batches many items per request.
pub fn chat_text(
    agent: &ureq::Agent,
    endpoint: &str,
    model: &str,
    api_key: Option<&str>,
    prompt: &str,
    max_tokens: u32,
) -> Result<String, String> {
    let body = with_idle_ttl(serde_json::json!({
        "model": model,
        "messages": [{ "role": "user", "content": prompt }],
        "max_tokens": max_tokens,
        "temperature": 0.0,
        // As in every other request here. Left to think, Qwen spent all 6,000 tokens on it in three scene batches
        // of four and answered nothing, after 86 s each; without it a batch takes 3 s (2026-12-30).
        "reasoning_effort": "none",
        "stream": false
    }));
    let body_str = serde_json::to_string(&body).map_err(|e| format!("Failed to build request: {e}"))?;

    let mut request = agent.post(endpoint).set("Content-Type", "application/json");
    if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        request = request.set("Authorization", &format!("Bearer {key}"));
    }

    let response = match request.send_string(&body_str) {
        Ok(response) => response,
        Err(ureq::Error::Status(code, response)) => return Err(status_error(endpoint, code, response)),
        Err(error) => return Err(format!("Request to {endpoint} failed: {error}")),
    };

    let response_text = response
        .into_string()
        .map_err(|e| format!("Failed to read response: {e}"))?;
    let json: serde_json::Value =
        serde_json::from_str(&response_text).map_err(|e| format!("Response was not JSON: {e}"))?;

    let choice = &json["choices"][0];
    let content = choice["message"]["content"].as_str().map(str::trim).unwrap_or("");
    if !content.is_empty() {
        return Ok(content.to_string());
    }
    // Same reasoning-model trap as the vision path: a thinking model can burn the whole budget in
    // `reasoning_content` and return empty `content` with finish_reason "length".
    let finish = choice["finish_reason"].as_str().unwrap_or("unknown");
    Err(format!(
        "The model returned an empty reply (finish_reason: {finish}). If it is a reasoning model, \
         raise the token budget or pick one that answers directly."
    ))
}

/// Asks a text question whose answer must have the given format (a `response_format` value, as text: a
/// parsed one would have its fields sorted, and the model answers in their order). Returns the answer's JSON.
#[allow(clippy::too_many_arguments)]
pub fn chat_json(
    agent: &ureq::Agent,
    endpoint: &str,
    model: &str,
    api_key: Option<&str>,
    instructions: &str,
    question: &str,
    format: &str,
    max_tokens: u32,
) -> Result<String, String> {
    const FORMAT_SLOT: &str = "@answer-format@";
    let body = with_idle_ttl(serde_json::json!({
        "model": model,
        "messages": [{ "role": "system", "content": instructions }, { "role": "user", "content": question }],
        "max_tokens": max_tokens,
        "temperature": 0,
        "reasoning_effort": "none",
        "response_format": FORMAT_SLOT,
        "stream": false
    }));
    let body = serde_json::to_string(&body)
        .map_err(|e| format!("Failed to build request: {e}"))?
        .replacen(&format!("\"{FORMAT_SLOT}\""), format, 1);
    let mut request = agent.post(endpoint).set("Content-Type", "application/json");
    if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        request = request.set("Authorization", &format!("Bearer {key}"));
    }
    let response = match request.send_string(&body) {
        Ok(response) => response,
        Err(ureq::Error::Status(code, response)) => return Err(status_error(endpoint, code, response)),
        Err(error) => return Err(format!("Request to {endpoint} failed: {error}")),
    };
    let text = response.into_string().map_err(|e| format!("Failed to read response: {e}"))?;
    let json: serde_json::Value = serde_json::from_str(&text).map_err(|e| format!("Response was not JSON: {e}"))?;
    let choice = &json["choices"][0];
    match choice["message"]["content"].as_str().map(str::trim) {
        Some(content) if !content.is_empty() && choice["finish_reason"] != "length" => Ok(content.to_string()),
        _ => Err(format!("No complete answer (finish_reason: {}).", choice["finish_reason"].as_str().unwrap_or("unknown"))),
    }
}

/// Reads the server's error body on a non-2xx response and folds it into a one-line message, so a
/// failure carries LM Studio's own explanation (missing token, no model loaded) instead of a code.
fn status_error(context: &str, code: u16, response: ureq::Response) -> String {
    let body = response.into_string().unwrap_or_default();
    let preview: String = body.split_whitespace().collect::<Vec<_>>().join(" ").chars().take(300).collect();
    format!("{context} returned HTTP {code}: {preview}")
}

/// Lists the model ids the endpoint advertises. LM Studio's `/v1/models` returns every *downloaded*
/// model (not only the loaded one), which is exactly what a picker needs. `models_url` is the
/// `…/v1/models` URL; `api_key` is sent as a bearer token when the server requires one.
pub fn list_models(agent: &ureq::Agent, models_url: &str, api_key: Option<&str>) -> Result<Vec<String>, String> {
    let mut request = agent.get(models_url);
    if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        request = request.set("Authorization", &format!("Bearer {key}"));
    }
    let text = match request.call() {
        Ok(response) => response.into_string().map_err(|e| format!("Failed to read models response: {e}"))?,
        Err(ureq::Error::Status(code, response)) => return Err(status_error(models_url, code, response)),
        Err(error) => return Err(format!("Request to {models_url} failed: {error}")),
    };
    let json: serde_json::Value =
        serde_json::from_str(&text).map_err(|e| format!("Models response was not JSON: {e}"))?;
    let ids = json["data"]
        .as_array()
        .map(|arr| arr.iter().filter_map(|m| m["id"].as_str().map(str::to_string)).collect::<Vec<_>>())
        .unwrap_or_default();
    Ok(ids)
}

/// Reports whether `model` is currently resident at the endpoint.
///
/// `rest_models_url` is LM Studio's **native** `…/api/v0/models` (not the OpenAI-compatible
/// `/v1/models`, which lists every downloaded model with no residency field). This is what lets the
/// app tell "my request is about to load this model" from "somebody else already had it loaded" —
/// the difference between owning the load and borrowing it.
///
/// Never returns an error: a probe is advisory, and an unreachable or non-LM-Studio server just
/// means the app claims nothing and leaves the model alone.
pub fn model_state(
    agent: &ureq::Agent,
    rest_models_url: &str,
    model: &str,
    api_key: Option<&str>,
) -> ModelState {
    let mut request = agent.get(rest_models_url);
    if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        request = request.set("Authorization", &format!("Bearer {key}"));
    }
    let Ok(response) = request.call() else {
        return ModelState::Unknown;
    };
    let Ok(text) = response.into_string() else {
        return ModelState::Unknown;
    };
    let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) else {
        return ModelState::Unknown;
    };
    let Some(entries) = json["data"].as_array() else {
        return ModelState::Unknown;
    };
    parse_model_state(entries, model)
}

/// The residency decision, split out from the HTTP so the id-matching rules are testable.
fn parse_model_state(entries: &[serde_json::Value], model: &str) -> ModelState {
    for entry in entries {
        if entry["id"].as_str() != Some(model) {
            continue;
        }
        return match entry["state"].as_str() {
            Some("loaded") => ModelState::Loaded,
            Some("not-loaded") => ModelState::NotLoaded,
            // Any transitional state ("loading", …) means somebody else's load may already be in
            // flight. Unknown claims nothing — mistaking another app's load for ours is the one
            // error worth being conservative about, and the cost is only a missed idle window.
            _ => ModelState::Unknown,
        };
    }
    // The server answered and doesn't list that id at all, so it cannot be resident.
    ModelState::NotLoaded
}

/// Actively loads `model` by sending a tiny 1-token completion — LM Studio JIT-loads a cold model on
/// the first request and answers instantly if it is already warm. This is how the app *loads* the
/// picked model instead of failing the whole run against an empty server. Returns `Ok` once the
/// model responds; the read timeout is generous because a cold load can take a while.
pub fn warm_model(agent: &ureq::Agent, endpoint: &str, model: &str, api_key: Option<&str>) -> Result<(), String> {
    let body = with_idle_ttl(serde_json::json!({
        "model": model,
        "messages": [{ "role": "user", "content": "ok" }],
        "max_tokens": 1,
        "temperature": 0.0,
        "stream": false
    }));
    let body_str = serde_json::to_string(&body).map_err(|e| format!("Failed to build request: {e}"))?;

    let mut request = agent.post(endpoint).set("Content-Type", "application/json");
    if let Some(key) = api_key.map(str::trim).filter(|k| !k.is_empty()) {
        request = request.set("Authorization", &format!("Bearer {key}"));
    }
    match request.send_string(&body_str) {
        Ok(_) => Ok(()),
        Err(ureq::Error::Status(code, response)) => Err(status_error(endpoint, code, response)),
        Err(error) => Err(format!("Request to {endpoint} failed: {error}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Env-gated live integration check (needs a running endpoint): exercises the FULL app path —
    // JPEG re-encode, data URL, the real request with the raised token budget, and the new
    // empty-content diagnosis — against an actual model. Set ICAT_LIVE_ENDPOINT, ICAT_LIVE_MODEL,
    // ICAT_TEST_TITLE_IMAGE (and ICAT_LIVE_TOKEN if the server needs one) to run it; otherwise skips.
    #[test]
    fn catalogue_image_hits_live_endpoint() {
        let (Ok(endpoint), Ok(model), Ok(image)) = (
            std::env::var("ICAT_LIVE_ENDPOINT"),
            std::env::var("ICAT_LIVE_MODEL"),
            std::env::var("ICAT_TEST_TITLE_IMAGE"),
        ) else {
            eprintln!("skipping live describe test: ICAT_LIVE_ENDPOINT/ICAT_LIVE_MODEL/ICAT_TEST_TITLE_IMAGE not all set");
            return;
        };
        let token = std::env::var("ICAT_LIVE_TOKEN").ok();
        let agent = build_agent();
        let result = catalogue_image(&agent, &endpoint, &model, token.as_deref(), std::path::Path::new(&image), MAX_EDGE);
        match result {
            Ok(records::Reply::Record(record)) => {
                eprintln!("LIVE DESCRIBE OK ({} chars), rated {:?}", record.description.len(), records::rate(&record.facts));
                assert!(!record.description.trim().is_empty(), "description must not be empty");
            }
            Ok(other) => panic!("live describe gave no record: {other:?}"),
            Err(error) => panic!("live describe failed: {error}"),
        }
    }

    // The idle-TTL knob is a process-wide static, so these two run under one lock and restore it —
    // otherwise `cargo test`'s thread pool has them clobbering each other (and the body assertions
    // in other tests) at random.
    static TTL_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn idle_ttl_is_folded_into_the_body_only_when_set() {
        let _guard = TTL_LOCK.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let previous = idle_ttl_secs();

        set_idle_ttl_secs(0);
        let plain = with_idle_ttl(serde_json::json!({ "model": "m", "max_tokens": 1 }));
        assert!(plain.get("ttl").is_none(), "no ttl must be sent when the feature is off");

        set_idle_ttl_secs(300);
        let leased = with_idle_ttl(serde_json::json!({ "model": "m", "max_tokens": 1 }));
        assert_eq!(leased["ttl"], serde_json::json!(300));
        // The rest of the body must survive untouched — the ttl is an addition, not a rewrite.
        assert_eq!(leased["model"], serde_json::json!("m"));
        assert_eq!(leased["max_tokens"], serde_json::json!(1));

        set_idle_ttl_secs(previous);
    }

    // Residency is what decides whether this app owns a load, so the id/state matching is pinned
    // against LM Studio's real `/api/v0/models` shape (captured 2026-08-07).
    #[test]
    fn model_state_reads_lm_studio_residency() {
        let entries = serde_json::json!([
            { "id": "google/gemma-4-26b-a4b", "state": "loaded", "type": "vlm" },
            { "id": "google/gemma-4-12b", "state": "not-loaded", "type": "vlm" },
            { "id": "somebody/loading-right-now", "state": "loading", "type": "vlm" },
            { "id": "no/state-field", "type": "vlm" }
        ]);
        let entries = entries.as_array().unwrap();

        assert_eq!(parse_model_state(entries, "google/gemma-4-26b-a4b"), ModelState::Loaded);
        assert_eq!(parse_model_state(entries, "google/gemma-4-12b"), ModelState::NotLoaded);
        // Transitional and missing states claim nothing.
        assert_eq!(parse_model_state(entries, "somebody/loading-right-now"), ModelState::Unknown);
        assert_eq!(parse_model_state(entries, "no/state-field"), ModelState::Unknown);
        // A model the server has never heard of cannot be resident.
        assert_eq!(parse_model_state(entries, "who/knows"), ModelState::NotLoaded);
    }

    // The whole vision *request* is built without the LLM — if base64 is wrong the model just gets
    // garbage, so pin it to the RFC 4648 vectors before anyone blames the endpoint.
    #[test]
    fn base64_matches_rfc4648_vectors() {
        assert_eq!(base64_encode(b""), "");
        assert_eq!(base64_encode(b"f"), "Zg==");
        assert_eq!(base64_encode(b"fo"), "Zm8=");
        assert_eq!(base64_encode(b"foo"), "Zm9v");
        assert_eq!(base64_encode(b"foob"), "Zm9vYg==");
        assert_eq!(base64_encode(b"fooba"), "Zm9vYmE=");
        assert_eq!(base64_encode(b"foobar"), "Zm9vYmFy");
    }

    /// The whole request over a real socket: the schema arrives with its fields in the order written
    /// (the model answers in that order), and the reply comes back as a record.
    #[test]
    fn the_request_carries_the_schema_in_order_and_reads_the_record_back() {
        let dir = std::env::temp_dir().join(format!("icat-catalogue-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("one.png");
        image::RgbImage::from_pixel(64, 48, image::Rgb([90u8, 90, 90])).save(&path).expect("write test image");

        let (endpoint, server) = server_that_answers(r#"{"description":"A grey field.","woman_role":"none","revealing":false,"bare_parts":[],"genital_object":"no","sexual_activity":false,"meant_to_arouse":false,"public_art":false,"kpop":false,"kind":"other","tags":["grey"],"title":"","app_or_site":"","location":""}"#);
        let reply = catalogue_image(&build_agent(), &endpoint, "stub", None, &path, MAX_EDGE).expect("an answer");
        let records::Reply::Record(record) = reply else { panic!("expected a record, got {reply:?}") };
        assert_eq!(record.description, "A grey field.");

        let sent = server.join().expect("server");
        let body: serde_json::Value = serde_json::from_str(sent.split_once("\r\n\r\n").unwrap().1).expect("valid JSON sent");
        assert_eq!(body["response_format"]["type"], "json_schema");
        assert_eq!(body["reasoning_effort"], "none");
        let schema = &sent[sent.find("\"json_schema\"").expect("schema sent")..];
        assert!(schema.find("\"description\"").unwrap() < schema.find("\"woman_role\"").unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_plain_question_is_answered_without_thinking_first() {
        let (endpoint, server) = server_that_answers("1: outdoor");
        assert_eq!(chat_text(&build_agent(), &endpoint, "stub", None, "What is it?", 50).unwrap(), "1: outdoor");
        let sent = server.join().expect("server");
        let body: serde_json::Value = serde_json::from_str(sent.split_once("\r\n\r\n").unwrap().1).expect("valid JSON sent");
        assert_eq!((body["reasoning_effort"].as_str(), body["max_tokens"].as_u64()), (Some("none"), Some(50)));
    }

    /// Takes one request, answers it with `content`, and hands back what it was sent.
    fn server_that_answers(content: &'static str) -> (String, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let endpoint = format!("http://{}/v1/chat/completions", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().expect("accept");
            let mut seen = Vec::new();
            let mut buffer = [0u8; 65536];
            loop {
                let read = socket.read(&mut buffer).expect("read");
                seen.extend_from_slice(&buffer[..read]);
                let text = String::from_utf8_lossy(&seen);
                if let Some((head, body)) = text.split_once("\r\n\r\n") {
                    let length: usize = head
                        .lines()
                        .find_map(|line| line.to_ascii_lowercase().strip_prefix("content-length:").map(|n| n.trim().parse().unwrap()))
                        .expect("a length");
                    if body.len() >= length {
                        break;
                    }
                }
            }
            let reply = serde_json::json!({ "choices": [{ "message": { "content": content }, "finish_reason": "stop" }] }).to_string();
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len()).expect("reply");
            String::from_utf8_lossy(&seen).into_owned()
        });
        (endpoint, server)
    }

    /// Decodes standard padded base64 — the inverse of `base64_encode`, for tests only.
    fn base64_decode(text: &str) -> Vec<u8> {
        const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let value = |c: u8| TABLE.iter().position(|&t| t == c).expect("base64 character") as u32;
        let mut out = Vec::new();
        for chunk in text.as_bytes().chunks(4) {
            let pad = chunk.iter().filter(|&&c| c == b'=').count();
            let n = chunk
                .iter()
                .take(4 - pad)
                .enumerate()
                .fold(0u32, |acc, (i, &c)| acc | (value(c) << (18 - 6 * i)));
            out.push((n >> 16) as u8);
            if pad < 2 {
                out.push((n >> 8) as u8);
            }
            if pad < 1 {
                out.push(n as u8);
            }
        }
        out
    }

    /// The retry exists to put fewer image tokens in front of the model, so it has to actually send
    /// a smaller picture — a square 1280 capture at the retry edge arrives as 896×896.
    #[test]
    fn the_retry_edge_really_sends_a_smaller_picture() {
        let dir = std::env::temp_dir().join(format!("icat-retry-edge-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let path = dir.join("square.png");
        image::RgbImage::from_pixel(1280, 1280, image::Rgb([40u8, 90, 160]))
            .save(&path)
            .expect("write test image");

        let size_at = |edge| {
            let url = image_to_jpeg_data_url(&path, edge).expect("encode");
            let bytes = base64_decode(&url["data:image/jpeg;base64,".len()..]);
            let decoded = image::load_from_memory(&bytes).expect("a JPEG the endpoint could read");
            (decoded.width(), decoded.height())
        };
        assert_eq!(size_at(MAX_EDGE), (1280, 1280));
        assert_eq!(size_at(RETRY_MAX_EDGE), (RETRY_MAX_EDGE, RETRY_MAX_EDGE));

        let _ = std::fs::remove_dir_all(&dir);
    }

    // Env-gated (needs ICAT_TEST_TITLE_IMAGE): proves the image actually re-encodes to a JPEG data
    // URL the endpoint would accept — everything up to the HTTP call.
    #[test]
    fn jpeg_data_url_is_well_formed() {
        let Ok(path) = std::env::var("ICAT_TEST_TITLE_IMAGE") else {
            eprintln!("skipping jpeg data-url test: ICAT_TEST_TITLE_IMAGE not set");
            return;
        };
        let url = image_to_jpeg_data_url(std::path::Path::new(&path), MAX_EDGE).expect("should encode a data URL");
        assert!(url.starts_with("data:image/jpeg;base64,"), "wrong prefix: {}", &url[..40.min(url.len())]);

        let payload = &url["data:image/jpeg;base64,".len()..];
        assert!(payload.len() > 100, "payload too small: {}", payload.len());
        assert_eq!(payload.len() % 4, 0, "base64 must be padded to a multiple of 4");
        assert!(
            payload.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'+' || b == b'/' || b == b'='),
            "payload contains non-base64 characters"
        );
        // The JPEG SOI marker (0xFF 0xD8) always base64-encodes to a leading "/9".
        assert!(payload.starts_with("/9"), "payload should decode to a JPEG: {}", &payload[..8]);
    }
}
