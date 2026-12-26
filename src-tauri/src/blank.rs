//! Pictures with nothing in them: one flat colour, or a window that is empty inside its frame. They get the mark
//! "blank", which every viewer hides together with the other marks and every analysis skips.
//!
//! Decided from the cached thumbnail, in every scan, without a model. Each image is measured once; the number is
//! kept, so a changed limit needs no new look at the pictures.
//!
//! Measured on the user's 70,279 images (2026-12-26): at a spread of up to 12 there are 61, each of them blank to
//! the eye. The first real picture (a blue screen in a video) came at 20, dark game frames from 25 on.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use image::RgbImage;
use rayon::prelude::*;
use rusqlite::{params, Connection};

use crate::history;

pub const MARK: &str = "blank";
const DECIDED_BY: &str = "detector";
/// How far any pixel in the middle may be from the middle's usual colour, of 255.
const MAX_SPREAD: u8 = 12;
/// The part at the top and at the bottom that does not count: title bar, tabs, message box, player controls.
const EDGE_TALL: f32 = 0.14;
const EDGE_WIDE: f32 = 0.05;
/// A side shorter than this has no frame to leave out.
const MIN_FRAMED: u32 = 20;

/// An image to look at.
pub struct Picture {
    pub hash: String,
    pub thumbnail: PathBuf,
    pub original: PathBuf,
}

/// The biggest difference, in any colour channel, between a pixel in the middle and the middle's median colour.
fn spread(image: &RgbImage) -> u8 {
    let (width, height) = image.dimensions();
    let framed = width > MIN_FRAMED && height > MIN_FRAMED;
    let edge = |side: u32, share: f32| if framed { (side as f32 * share).round() as u32 } else { 0 };
    let (side, end) = (edge(width, EDGE_WIDE), edge(height, EDGE_TALL));
    let mut counts = [[0u32; 256]; 3];
    for y in end..height - end {
        for x in side..width - side {
            for (channel, value) in image.get_pixel(x, y).0.iter().enumerate() {
                counts[channel][usize::from(*value)] += 1;
            }
        }
    }
    let of_channel = |counts: &[u32; 256]| {
        let half = counts.iter().sum::<u32>().div_ceil(2);
        let mut seen = 0;
        let median = counts.iter().position(|count| {
            seen += count;
            seen >= half
        });
        let lowest = counts.iter().position(|count| *count > 0);
        let highest = counts.iter().rposition(|count| *count > 0);
        match (median, lowest, highest) {
            (Some(median), Some(lowest), Some(highest)) => (median - lowest).max(highest - median) as u8,
            _ => u8::MAX,
        }
    };
    counts.iter().map(of_channel).max().unwrap_or(u8::MAX)
}

/// A thumbnail has no transparency, so a drawing in one colour on a transparent ground looks flat in it.
fn drawn_in_transparency(original: &Path) -> bool {
    image::open(original).is_ok_and(|image| {
        image.color().has_alpha() && {
            let image = image.into_rgba8();
            let first = image.pixels().next().map(|pixel| pixel.0[3]);
            image.pixels().any(|pixel| Some(pixel.0[3]) != first)
        }
    })
}

fn measure(picture: &Picture) -> Option<u8> {
    let found = spread(&image::open(&picture.thumbnail).ok()?.into_rgb8());
    Some(if found <= MAX_SPREAD && drawn_in_transparency(&picture.original) { u8::MAX } else { found })
}

fn failed(error: impl std::fmt::Display) -> String {
    format!("Blank images: {error}")
}

fn hashes(db: &Connection, sql: &str) -> Result<HashSet<String>, String> {
    let mut statement = db.prepare(sql).map_err(failed)?;
    let rows = statement.query_map([], |row| row.get(0)).map_err(failed)?;
    rows.collect::<Result<_, _>>().map_err(failed)
}

/// Measures the pictures that are new and marks the blank ones. A mark that is there already stays, and so does
/// "no mark" when that was the user's choice. Returns how many were measured and how many were marked.
pub fn mark_blank(root: &Path, pictures: &[Picture]) -> Result<(usize, usize), String> {
    let mut db = history::open(root)?;
    db.execute_batch("CREATE TABLE IF NOT EXISTS blank_checks (hash TEXT PRIMARY KEY, spread INTEGER NOT NULL) WITHOUT ROWID")
        .map_err(failed)?;
    let measured = hashes(&db, "SELECT hash FROM blank_checks")?;
    let new: HashMap<&str, u8> = pictures
        .par_iter()
        .filter(|picture| !measured.contains(&picture.hash))
        .filter_map(|picture| Some((picture.hash.as_str(), measure(picture)?)))
        .collect();
    if !new.is_empty() {
        let transaction = db.transaction().map_err(failed)?;
        for (hash, spread) in &new {
            transaction.execute("INSERT OR REPLACE INTO blank_checks VALUES (?1, ?2)", params![hash, spread]).map_err(failed)?;
        }
        transaction.commit().map_err(failed)?;
    }
    let blank = hashes(
        &db,
        &format!(
            "SELECT hash FROM blank_checks WHERE spread <= {MAX_SPREAD} AND hash NOT IN
                (SELECT hash FROM labels WHERE field = 'mark' AND (value IS NOT NULL OR decided_by = '{}'))",
            history::BY_PERSON
        ),
    )?;
    if blank.is_empty() {
        return Ok((new.len(), 0));
    }
    let label = || (Some(MARK.to_string()), Some(DECIDED_BY.to_string()));
    let marked = history::note(&mut db, "mark", "blank images", blank.iter().map(|hash| (hash.as_str(), label(), None)))?;
    Ok((new.len(), marked))
}

#[cfg(test)]
mod tests {
    use super::*;
    use image::{Rgb, Rgba, RgbaImage};

    fn flat(width: u32, height: u32, shade: u8) -> RgbImage {
        RgbImage::from_pixel(width, height, Rgb([shade; 3]))
    }

    fn fill(image: &mut RgbImage, x: std::ops::Range<u32>, y: std::ops::Range<u32>, shade: u8) {
        for y in y {
            for x in x.clone() {
                image.put_pixel(x, y, Rgb([shade; 3]));
            }
        }
    }

    #[test]
    fn one_colour_and_an_empty_window_are_blank_and_anything_in_the_middle_is_not() {
        assert_eq!(spread(&flat(480, 270, 15)), 0);
        assert_eq!(spread(&flat(480, 9, 25)), 0);
        let mut window = flat(480, 270, 12);
        fill(&mut window, 0..480, 0..20, 230);
        fill(&mut window, 400..470, 245..265, 200);
        assert_eq!(spread(&window), 0, "title bar and message box");
        fill(&mut window, 230..232, 130..132, 90);
        assert!(spread(&window) > MAX_SPREAD, "a small logo in the middle");
        let mut dark = flat(480, 270, 4);
        fill(&mut dark, 100..380, 60..200, 30);
        assert!(spread(&dark) > MAX_SPREAD, "a dark scene");
        let mut thin = flat(480, 15, 10);
        fill(&mut thin, 0..30, 0..3, 200);
        assert!(spread(&thin) > MAX_SPREAD, "a strip has no frame");
    }

    #[test]
    fn blank_images_are_marked_once_and_the_users_choice_stays() {
        let root = std::env::temp_dir().join(format!("icat-blank-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let picture = |name: &str, image: image::DynamicImage| {
            let original = root.join(format!("{name}.png"));
            image.save(&original).unwrap();
            let thumbnail = root.join(format!("{name}-small.png"));
            image.into_rgb8().save(&thumbnail).unwrap();
            Picture { hash: name.to_string(), thumbnail, original }
        };
        let mut scene = flat(100, 60, 0);
        fill(&mut scene, 30..60, 20..40, 200);
        let drawing = RgbaImage::from_fn(100, 60, |x, _| Rgba([255, 255, 255, if x > 50 { 255 } else { 0 }]));
        let pictures = [
            picture("empty", flat(100, 60, 0).into()),
            picture("bad", flat(100, 60, 9).into()),
            picture("wanted", flat(100, 60, 99).into()),
            picture("scene", scene.into()),
            picture("drawing", drawing.into()),
        ];
        let mut db = history::open(&root).unwrap();
        history::set_by_person(&mut db, "mark", "low quality", &["bad".to_string()]).unwrap();
        db.execute("INSERT INTO labels VALUES ('wanted', 'mark', NULL, 'hand', '')", []).unwrap();
        assert_eq!(mark_blank(&root, &pictures).unwrap(), (5, 1));
        assert_eq!(mark_blank(&root, &pictures).unwrap(), (0, 0));
        let marks = history::marked(&root).unwrap();
        assert_eq!((marks.len(), marks["empty"].as_str(), marks["bad"].as_str()), (2, MARK, "low quality"));
        // The viewer takes a mark off by writing down "none, by hand".
        db.execute("UPDATE labels SET value = NULL, decided_by = 'hand' WHERE hash = 'empty'", []).unwrap();
        assert_eq!(mark_blank(&root, &pictures).unwrap(), (0, 0));
        drop(db);
        let _ = std::fs::remove_dir_all(&root);
    }
}
