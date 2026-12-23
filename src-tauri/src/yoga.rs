//! Yoga content is Suggestive (the user, 2026-12-22), whoever decides: the content rating or NudeNet.
//!
//! Read off the words the vision model already wrote, so it needs no new question and no re-run. NudeNet
//! cannot name an activity, and it filed yoga as Explicit: of 38 such images, the vision model saw a bare
//! part or a sexual act in none. The rating missed the other way: a yoga lesson is "informative", so Safe.
//!
//! **What is being DONE decides, not the word.** An interview with a yoga teacher, a chat about "deity
//! yoga", yoga pants and a rolled-up mat in a moving box all say yoga and show none.
//!
//! The same file is in image-categorizer-tauri and video-categorizer-tauri. Change the two together.

use std::sync::OnceLock;

use regex::Regex;

/// Yoga as an activity: "yoga poses", "hot yoga workout", "on a yellow yoga mat", "practicing yoga".
fn activity() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?ix)
              \byoga\W+(?:[\w-]+\s+){0,3}?(?:work-?outs?|exercis\w+|poses?|posing|stretch\w*|routines?|flows?|sessions?|sequences?|positions?|class(?:es)?|streams?)\b
            | \bon\s(?:top\sof\s)?(?:a|an|the|her|his|their)\s(?:[\w-]+,?\s+){0,5}yoga(?:/\w+)?\smat\b
            | \b(?:is|are|woman|man|person|people)\s(?:shown\s)?(?:practi[cs]ing|doing)\s(?:\w+\s)?yoga\b",
        )
        .expect("yoga activity regex")
    })
}

/// A body moving or posing — what has to stand beside a bare "yoga" or "yoga mat" tag.
fn movement() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)\b(?:stretch\w*|exercis\w+|work-?outs?|poses?|posing|leg (?:lift|raise)s?|lung(?:es?|ing)|squat\w*|(?:sit|sits|sitting|seated|lies|lying|kneel\w*)\b[^.]{0,60}\bmat)\b")
            .expect("yoga movement regex")
    })
}

/// Whether a picture or video shows yoga, going by its description (title included) and its tags.
pub fn shows_yoga(prose: &str, tags: &[String]) -> bool {
    if activity().is_match(prose) {
        return true;
    }
    let tagged = tags.iter().any(|tag| {
        let tag = tag.trim().to_lowercase();
        tag == "yoga" || tag.ends_with(" yoga") || tag == "yoga mat"
    });
    tagged && movement().is_match(prose)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(list: &[&str]) -> Vec<String> {
        list.iter().map(|tag| tag.to_string()).collect()
    }

    #[test]
    fn yoga_being_done_counts() {
        for prose in [
            "A woman performs various yoga poses on a white mat in a bright room.",
            "Korean Girl Hot Yoga Workout | Eunyoung1238 - YouTube",
            "Korean Girl Hot Yoga Stream | eunyoung1238",
            "A man performs a series of stretching and yoga exercises.",
            "She performs yoga or pilates exercises on a yellow mat.",
            "In the first frame she lies on her back on an orange yoga mat with knees bent.",
            "She is on her hands and knees on a light-colored yoga/exercise mat.",
            "A woman practicing yoga in a park.",
        ] {
            assert!(shows_yoga(prose, &[]), "{prose}");
        }
        assert!(shows_yoga("A woman holds a leg lift in front of a mirror.", &tags(&["woman", "yoga"])));
        assert!(shows_yoga("A young woman is sitting on a yellow mat.", &tags(&["yoga mat", "leggings"])));
    }

    #[test]
    fn yoga_only_mentioned_does_not() {
        for prose in [
            "\"I Was Essentially in a Cult\" - Former Kundalini Yoga Teacher Speaks Out - YouTube",
            "The text discusses Buddhist concepts such as emptiness, deity yoga and dream yoga.",
            "Om 108 Times - Music for Yoga & Meditation - YouTube",
            "A rolled-up speckled yoga mat rests on the floor nearby.",
            "A woman in yoga pants gives a leg massage.",
            "Thumbnails featuring Yogi Hendlin and Anton Petrov.",
            "A Lenovo Yoga laptop on a desk.",
        ] {
            assert!(!shows_yoga(prose, &[]), "{prose}");
        }
        assert!(!shows_yoga("A screenshot of an interview about a cult.", &tags(&["yoga", "interview"])));
        assert!(!shows_yoga("She poses in front of a mirror.", &tags(&["yoga pants"])));
    }
}
