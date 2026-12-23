//! local-llm-control's working window: "make the PC work", pressed on its widget.
//!
//! `GET http://127.0.0.1:5289/api/work` says whether a window is open and until when. A headless run
//! reads it and moves its own time limit:
//!
//! - a run the widget started (`LLM_WORK=1`) lasts exactly as long as the window;
//! - an ordinary scheduled run lasts at least as long, and falls back to its own limit when the
//!   window is closed.
//!
//! No answer means no window, as with the brake, except to a run that lives by it: that one keeps
//! the last limit it was given, so a widget restarting does not end it.

use std::sync::OnceLock;
use std::time::Duration;

const URL: &str = "http://127.0.0.1:5289/api/work";
/// What a run the widget started may take when the widget cannot be asked at all.
const FALLBACK_MS: u64 = 2 * 60 * 60 * 1000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Window {
    pub active: bool,
    pub until_ms: u64,
}

/// Did the widget start this run?
pub fn started_this_run() -> bool {
    static STARTED: OnceLock<bool> = OnceLock::new();
    *STARTED.get_or_init(|| std::env::var_os("LLM_WORK").is_some_and(|value| value == "1"))
}

/// The window now, or `None` when the widget does not answer.
pub fn ask() -> Option<Window> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(Duration::from_millis(300))
        .timeout_read(Duration::from_millis(300))
        .build();
    parse(&agent.get(URL).call().ok()?.into_string().ok()?)
}

fn parse(body: &str) -> Option<Window> {
    let value: serde_json::Value = serde_json::from_str(body).ok()?;
    Some(Window { active: value.get("active")?.as_bool()?, until_ms: value["until"].as_u64().unwrap_or(0) })
}

/// When a run that starts using the GPU now should stop, before its own limit is looked at.
/// `None` for a run that is not the widget's.
pub fn first_deadline(now_ms: u64) -> Option<u64> {
    started_this_run().then(|| match ask() {
        Some(window) if window.active => window.until_ms,
        Some(_) => now_ms,
        None => now_ms + FALLBACK_MS,
    })
}

/// The limit that holds now. `own` is the run's own (0 = none), `current` what was last in force.
pub fn deadline(own: u64, current: u64, works: bool, window: Option<Window>, now_ms: u64) -> u64 {
    match window {
        Some(window) if works => if window.active { window.until_ms } else { now_ms },
        Some(window) if window.active && own > 0 => own.max(window.until_ms),
        _ if works => current,
        _ => own,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OPEN: Option<Window> = Some(Window { active: true, until_ms: 900 });
    const SHUT: Option<Window> = Some(Window { active: false, until_ms: 0 });

    #[test]
    fn a_run_the_widget_started_lasts_as_long_as_the_window() {
        assert_eq!(deadline(0, 500, true, OPEN, 100), 900, "a second press makes it longer");
        assert_eq!(deadline(0, 900, true, SHUT, 100), 100, "closed means stop now");
        assert_eq!(deadline(0, 900, true, None, 100), 900, "a widget that restarts changes nothing");
    }

    #[test]
    fn a_scheduled_run_is_only_ever_made_longer() {
        assert_eq!(deadline(500, 500, false, OPEN, 100), 900);
        assert_eq!(deadline(2_000, 2_000, false, OPEN, 100), 2_000);
        assert_eq!(deadline(500, 900, false, SHUT, 100), 500, "closed gives it its own limit back");
        assert_eq!(deadline(500, 900, false, None, 100), 500);
        assert_eq!(deadline(0, 0, false, OPEN, 100), 0, "one without a limit stays without");
    }

    #[test]
    fn answers_that_make_no_sense_are_no_answer() {
        assert_eq!(parse(r#"{"active":true,"until":900,"hours":2.0}"#), OPEN);
        for body in ["", "{}", r#"{"error":"try /api/health"}"#] {
            assert_eq!(parse(body), None);
        }
    }
}
