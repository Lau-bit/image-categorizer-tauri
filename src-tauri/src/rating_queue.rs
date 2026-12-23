//! The order Describe takes unrated images in, so the explicit ones are found first.
//!
//! Most of the library has no content rating yet and one costs over a second, but images that belong
//! together mostly get the same one. Measured on the 2,672 rated Low Text images (2026-12-23):
//! - **No video title:** of the images taken within a minute of one rated Suggestive or stronger, 68%
//!   were too. Of the rest, 8%.
//! - **A video title:** once two frames of a video came out Safe, 1.7% of its other frames did not, and
//!   0.2% were Explicit or Nudity.
//!
//! So a clump is a video, or a burst of untitled captures. Two images speak for it first; a strong rating
//! pulls the rest of the clump to the front, also while a run is going.
//!
//! **This only decides who is asked first. No image is given a rating because of its neighbours**: in a
//! video with one Suggestive frame, most other frames are Safe.

use crate::chunker::ChunkGroup;
use std::collections::{HashMap, HashSet};

/// Untitled captures no further apart than this are one burst.
const BURST_GAP_MS: u64 = 120_000;
/// An untitled capture this close to a strongly rated one is probably more of the same.
const NEAR_MS: u64 = 60_000;
/// Ratings that speak for a clump before the rest of it can wait.
const SCOUTS: usize = 2;

pub struct Capture<'a> {
    pub hash: &'a str,
    pub taken_ms: u64,
    pub rated: bool,
    /// Rated, or sorted by hand, Suggestive or stronger.
    pub strong: bool,
    /// Still waiting for a rating, and one could change where it is shown (Low Text or no category).
    pub wanted: bool,
    /// A video frame beyond the ones sampled for its title.
    pub surplus: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Lead {
    /// Beside a strong one.
    Near,
    /// Speaks for its clump.
    Scout,
    /// No title to go by, so nothing vouches for it.
    Untitled,
    Titled,
}

struct Place {
    title: Option<usize>,
    taken_ms: u64,
    wanted: bool,
    scout: bool,
}

#[derive(Default)]
pub struct Clumps {
    places: HashMap<String, Place>,
    strong_titles: HashSet<usize>,
    /// Sorted.
    strong_times: Vec<u64>,
}

impl Clumps {
    pub fn of(captures: &[Capture], groups: &[ChunkGroup]) -> Self {
        let titles: HashMap<&str, usize> = groups
            .iter()
            .enumerate()
            .flat_map(|(at, group)| group.member_hashes.iter().map(move |hash| (hash.as_str(), at)))
            .collect();

        let mut by_title: HashMap<usize, Vec<&Capture>> = HashMap::new();
        let mut untitled: Vec<&Capture> = Vec::new();
        for capture in captures {
            match titles.get(capture.hash) {
                Some(&title) => by_title.entry(title).or_default().push(capture),
                None => untitled.push(capture),
            }
        }
        untitled.sort_by_key(|capture| capture.taken_ms);

        let mut scouts: HashSet<&str> = HashSet::new();
        for clump in by_title.values() {
            scouts.extend(scouts_of(clump));
        }
        for burst in untitled.chunk_by(|a, b| b.taken_ms - a.taken_ms <= BURST_GAP_MS) {
            scouts.extend(scouts_of(burst));
        }

        let mut clumps = Self::default();
        for capture in captures {
            clumps.places.insert(
                capture.hash.to_string(),
                Place {
                    title: titles.get(capture.hash).copied(),
                    taken_ms: capture.taken_ms,
                    wanted: capture.wanted,
                    scout: scouts.contains(capture.hash),
                },
            );
        }
        clumps.mark_strong(captures.iter().filter(|capture| capture.strong).map(|capture| capture.hash));
        clumps
    }

    pub fn mark_strong<'a>(&mut self, hashes: impl IntoIterator<Item = &'a str>) {
        for hash in hashes {
            if let Some(place) = self.places.get(hash) {
                self.strong_titles.extend(place.title);
                self.strong_times.push(place.taken_ms);
            }
        }
        self.strong_times.sort_unstable();
    }

    /// `None` for an image whose rating would not change where it is shown.
    pub fn lead(&self, hash: &str) -> Option<Lead> {
        let place = self.places.get(hash).filter(|place| place.wanted)?;
        let near = match place.title {
            Some(title) => self.strong_titles.contains(&title),
            None => {
                let from = self.strong_times.partition_point(|&at| at + NEAR_MS < place.taken_ms);
                self.strong_times.get(from).is_some_and(|&at| at <= place.taken_ms + NEAR_MS)
            }
        };
        Some(match place {
            _ if near => Lead::Near,
            Place { scout: true, .. } => Lead::Scout,
            Place { title: None, .. } => Lead::Untitled,
            _ => Lead::Titled,
        })
    }

    /// Moves what is now beside a strong one to the front of what is left of a run.
    pub fn pull_forward<T>(&self, rest: &mut [T], hash: impl Fn(&T) -> &str) {
        rest.sort_by_cached_key(|item| self.lead(hash(item)) != Some(Lead::Near));
    }
}

fn scouts_of<'a>(clump: &[&Capture<'a>]) -> Vec<&'a str> {
    let rated = clump.iter().filter(|capture| capture.rated).count();
    clump
        .iter()
        .filter(|capture| capture.wanted && !capture.surplus)
        .take(SCOUTS.saturating_sub(rated))
        .map(|capture| capture.hash)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn capture(hash: &str, taken_s: u64) -> Capture<'_> {
        Capture { hash, taken_ms: taken_s * 1000, rated: false, strong: false, wanted: true, surplus: false }
    }

    fn rated(hash: &str, taken_s: u64, strong: bool) -> Capture<'_> {
        Capture { rated: true, strong, wanted: false, ..capture(hash, taken_s) }
    }

    #[test]
    fn a_burst_is_judged_by_two_and_a_strong_one_pulls_its_neighbours() {
        let captures = [
            capture("a", 1000),
            capture("b", 1010),
            capture("c", 1020),
            rated("strong", 5000, true),
            capture("beside", 5059),
            capture("same burst, too far", 5110),
        ];
        let clumps = Clumps::of(&captures, &[]);
        assert_eq!(clumps.lead("a"), Some(Lead::Scout));
        assert_eq!(clumps.lead("b"), Some(Lead::Scout));
        assert_eq!(clumps.lead("c"), Some(Lead::Untitled));
        assert_eq!(clumps.lead("beside"), Some(Lead::Near));
        assert_ne!(clumps.lead("same burst, too far"), Some(Lead::Near));
        assert_eq!(clumps.lead("strong"), None, "already rated");
    }

    #[test]
    fn a_video_waits_once_two_frames_were_safe_and_comes_back_when_one_was_not() {
        let captures = [
            rated("s1", 1, false),
            rated("s2", 90_000, false),
            capture("rest", 180_000),
            capture("other", 1),
        ];
        let group = |title: &str, members: &[&str]| ChunkGroup {
            title: title.to_string(),
            member_hashes: members.iter().map(|hash| hash.to_string()).collect(),
            selected_hashes: Vec::new(),
        };
        let mut clumps = Clumps::of(&captures, &[group("One", &["s1", "s2", "rest"]), group("Two", &["other"])]);
        assert_eq!(clumps.lead("rest"), Some(Lead::Titled));
        assert_eq!(clumps.lead("other"), Some(Lead::Scout), "nobody has looked at this video yet");

        clumps.mark_strong(["s2"]);
        let mut queue = vec!["other", "rest"];
        clumps.pull_forward(&mut queue, |hash| hash);
        assert_eq!(queue, ["rest", "other"]);
    }
}
