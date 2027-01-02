use std::path::Path;

use image::RgbImage;
use ndarray::Array4;
use ort::session::Session;
use ort::value::TensorRef;

const MODEL_INPUT_SIZE: u32 = 320;
const DETECTION_MIN_CONFIDENCE: f32 = 0.25;

// NudeNet v3 320n.onnx class order from the packaged model.
pub const CLASS_NAMES: &[&str] = &[
    "FEMALE_GENITALIA_COVERED", // 0
    "FACE_FEMALE",              // 1
    "BUTTOCKS_EXPOSED",         // 2
    "FEMALE_BREAST_EXPOSED",    // 3
    "FEMALE_GENITALIA_EXPOSED", // 4
    "MALE_BREAST_EXPOSED",      // 5
    "ANUS_EXPOSED",             // 6
    "FEET_EXPOSED",             // 7
    "BELLY_COVERED",            // 8
    "FEET_COVERED",             // 9
    "ARMPITS_COVERED",          // 10
    "ARMPITS_EXPOSED",          // 11
    "FACE_MALE",                // 12
    "BELLY_EXPOSED",            // 13
    "MALE_GENITALIA_EXPOSED",   // 14
    "ANUS_COVERED",             // 15
    "FEMALE_BREAST_COVERED",    // 16
    "BUTTOCKS_COVERED",         // 17
];

// Indices treated as sexually explicit content
const EXPLICIT_INDICES: &[usize] = &[2, 3, 4, 5, 6, 14];

// Indices treated as suggestive: the same intimate areas, covered — lingerie, swimwear, a tight
// outfit. Not belly, armpits or feet, covered or not: those fire on any beach photo.
const SUGGESTIVE_INDICES: &[usize] = &[0, 15, 16, 17];

pub struct NsfwStats {
    pub score: f32,
    /// Max over `SUGGESTIVE_INDICES`. The explicit `score` is kept apart: the Suggestive rule
    /// reads both, at its own threshold.
    pub suggestive: f32,
    pub labels: Vec<String>,
}

/// The suggestive score recovered from a record's stored labels, for images scored before the
/// score itself was stored. Labels name the top six classes at whole percents, so a covered class
/// that is missing ranked below six others — read as 0, which only matters if six classes beat a
/// threshold it would have met.
pub fn suggestive_from_labels(labels: &[String]) -> f32 {
    labels
        .iter()
        .filter_map(|label| {
            let rest = label.strip_prefix("top ").or_else(|| label.strip_prefix("suggestive "))?;
            let (class, pct) = rest.rsplit_once(' ')?;
            let index = CLASS_NAMES.iter().position(|name| *name == class)?;
            if !SUGGESTIVE_INDICES.contains(&index) {
                return None;
            }
            pct.strip_suffix('%')?.parse::<f32>().ok().map(|pct| pct / 100.0)
        })
        .fold(0.0f32, f32::max)
}

pub fn create_session(model_path: &Path) -> Result<Session, String> {
    Session::builder()
        .map_err(|e| format!("Failed to create ORT builder: {e}"))?
        .commit_from_file(model_path)
        .map_err(|e| format!("Failed to load NudeNet model from {}: {e}", model_path.display()))
}

pub fn analyze_image_nsfw(session: &mut Session, path: &Path) -> Result<NsfwStats, String> {
    let img = crate::thumbnails::open_picture(path)
        .map_err(|e| format!("Cannot open image: {e}"))?
        .into_rgb8();

    let tensor = letterbox_to_tensor(&img);

    let input_name = session
        .inputs()
        .first()
        .map(|input| input.name().to_string())
        .ok_or_else(|| "NudeNet model has no inputs.".to_string())?;

    let tensor_ref = TensorRef::from_array_view(tensor.view())
        .map_err(|e| format!("Failed to create tensor: {e}"))?;
    let outputs = session
        .run(ort::inputs![input_name.as_str() => tensor_ref])
        .map_err(|e| format!("Inference error using model input '{input_name}': {e}"))?;

    // Expected output shape: [1, 22, anchors]  (4 box coords + 18 class scores)
    let view = outputs[0]
        .try_extract_array::<f32>()
        .map_err(|e| format!("Cannot extract output tensor: {e}"))?;
    let shape = view.shape();

    let class_count = CLASS_NAMES.len();
    if shape.len() < 3 || shape[1] < 4 + class_count {
        return Err(format!("Unexpected model output shape: {shape:?}"));
    }

    let num_anchors = shape[2];
    let mut per_class_max = vec![0.0f32; class_count];

    for anchor in 0..num_anchors {
        for cls in 0..class_count {
            let score = view[[0, 4 + cls, anchor]];
            if score > per_class_max[cls] {
                per_class_max[cls] = score;
            }
        }
    }

    let score = EXPLICIT_INDICES
        .iter()
        .map(|&i| per_class_max[i])
        .fold(0.0f32, f32::max);
    let suggestive = SUGGESTIVE_INDICES
        .iter()
        .map(|&i| per_class_max[i])
        .fold(0.0f32, f32::max);

    let mut top_classes: Vec<(usize, f32)> = per_class_max
        .iter()
        .copied()
        .enumerate()
        .collect();
    top_classes.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));

    let mut labels: Vec<String> = EXPLICIT_INDICES
        .iter()
        .filter(|&&i| per_class_max[i] >= DETECTION_MIN_CONFIDENCE)
        .map(|&i| format!("explicit {} {:.0}%", CLASS_NAMES[i], per_class_max[i] * 100.0))
        .collect();
    labels.extend(
        SUGGESTIVE_INDICES
            .iter()
            .filter(|&&i| per_class_max[i] >= DETECTION_MIN_CONFIDENCE)
            .map(|&i| format!("suggestive {} {:.0}%", CLASS_NAMES[i], per_class_max[i] * 100.0)),
    );
    labels.extend(
        top_classes
            .into_iter()
            .take(6)
            .filter(|(_, score)| *score >= 0.01)
            .map(|(i, score)| format!("top {} {:.0}%", CLASS_NAMES[i], score * 100.0)),
    );
    if labels.is_empty() {
        labels.push("No NudeNet class reached 1% confidence.".to_string());
    }

    Ok(NsfwStats { score, suggestive, labels })
}

/// A face, in percent of the picture's width (`x`, `w`) and height (`y`, `h`).
#[derive(Debug, Clone, Copy, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct Face {
    pub x: f32,
    pub y: f32,
    pub w: f32,
    pub h: f32,
    pub sure: f32,
}

impl Face {
    /// Whether two boxes are the same face: they share close to half of the smaller one.
    pub fn is_same(&self, other: &Face) -> bool {
        let wide = (self.x + self.w).min(other.x + other.w) - self.x.max(other.x);
        let tall = (self.y + self.h).min(other.y + other.h) - self.y.max(other.y);
        wide.max(0.0) * tall.max(0.0) > 0.45 * (self.w * self.h).min(other.w * other.h)
    }
}

const FACES: [usize; 2] = [1, 12];
/// Set on 71 images looked at by a person: below it, headlights and posters turn up as faces.
const FACE_MIN_CONFIDENCE: f32 = 0.3;
/// Enough for a face beside a streamer: such a picture has people in it, and faces in the shade score low.
const ANY_FACE_MIN_CONFIDENCE: f32 = 0.2;

/// For a face that only a closer look found. Below it, parts of maps, tanks and microphones turn up as faces
/// (514 streamer pictures, 2026-12-26).
const CLOSER_FACE_MIN_CONFIDENCE: f32 = 0.5;
/// How much a closer look sees at once, as a share of the picture's shorter side, and how far it moves on.
const CLOSER_LOOK: f32 = 0.65;
const CLOSER_STEP: f32 = 0.6;

/// The tallest face of those the detector is sure enough about.
pub fn biggest_face(faces: &[Face]) -> Option<Face> {
    faces.iter().copied().filter(|face| face.sure >= FACE_MIN_CONFIDENCE).max_by(|a, b| a.h.total_cmp(&b.h))
}

/// Every face once: of boxes that cover each other, the one the detector is surest about.
pub fn distinct_faces(mut faces: Vec<Face>) -> Vec<Face> {
    faces.sort_by(|a, b| b.sure.total_cmp(&a.sure));
    let mut kept: Vec<Face> = Vec::new();
    for face in faces {
        if !kept.iter().any(|other| face.is_same(other)) {
            kept.push(face);
        }
    }
    kept
}

/// Every box the detector takes for a face, several for the same one. The model tells women's from men's; here
/// they are the same.
pub fn find_faces(session: &mut Session, path: &Path) -> Result<Vec<Face>, String> {
    let img = crate::thumbnails::open_picture(path).map_err(|e| format!("Cannot open image: {e}"))?.into_rgb8();
    faces_in(session, &img)
}

/// The faces found by looking at one part of the picture after the other. The detector sees everything at 320
/// pixels: in a whole screenshot a face a tenth of its height is 18 of them, and half hidden it is missed.
pub fn find_faces_closer(session: &mut Session, path: &Path) -> Result<Vec<Face>, String> {
    let img = crate::thumbnails::open_picture(path).map_err(|e| format!("Cannot open image: {e}"))?.into_rgb8();
    let (width, height) = img.dimensions();
    let side = ((width.min(height) as f32 * CLOSER_LOOK) as u32).max(1);
    let mut found = Vec::new();
    for top in part_starts(height, side) {
        for left in part_starts(width, side) {
            let part = image::imageops::crop_imm(&img, left, top, side, side).to_image();
            let (across, down) = (side as f32 / width as f32, side as f32 / height as f32);
            found.extend(faces_in(session, &part)?.into_iter().filter(|face| face.sure >= CLOSER_FACE_MIN_CONFIDENCE).map(|face| Face {
                x: left as f32 / width as f32 * 100.0 + face.x * across,
                y: top as f32 / height as f32 * 100.0 + face.y * down,
                w: face.w * across,
                h: face.h * down,
                sure: face.sure,
            }));
        }
    }
    Ok(distinct_faces(found))
}

/// Where parts of `side` pixels start so that they overlap and reach from end to end.
fn part_starts(length: u32, side: u32) -> Vec<u32> {
    let room = length.saturating_sub(side);
    let steps = (room as f32 / (side as f32 * CLOSER_STEP)).ceil() as u32;
    (0..=steps).map(|step| if steps == 0 { 0 } else { (u64::from(room) * u64::from(step) / u64::from(steps)) as u32 }).collect()
}

fn faces_in(session: &mut Session, img: &RgbImage) -> Result<Vec<Face>, String> {
    let (width, height) = (img.width() as f32, img.height() as f32);
    let tensor = letterbox_to_tensor(img);
    let input = session.inputs().first().map(|input| input.name().to_string()).ok_or("NudeNet model has no inputs.")?;
    let tensor = TensorRef::from_array_view(tensor.view()).map_err(|e| format!("Failed to create tensor: {e}"))?;
    let outputs = session.run(ort::inputs![input.as_str() => tensor]).map_err(|e| format!("Inference error: {e}"))?;
    let view = outputs[0].try_extract_array::<f32>().map_err(|e| format!("Cannot extract output tensor: {e}"))?;
    if view.shape().len() < 3 || view.shape()[1] < 4 + CLASS_NAMES.len() {
        return Err(format!("Unexpected model output shape: {:?}", view.shape()));
    }
    let size = MODEL_INPUT_SIZE as f32;
    let scale = (size / width).min(size / height);
    let (pad_x, pad_y) = ((size - width * scale) / 2.0, (size - height * scale) / 2.0);
    let mut found = Vec::new();
    for anchor in 0..view.shape()[2] {
        let sure = FACES.iter().map(|class| view[[0, 4 + class, anchor]]).fold(0.0f32, f32::max);
        if sure < ANY_FACE_MIN_CONFIDENCE {
            continue;
        }
        let at = |row: usize| view[[0, row, anchor]];
        let (w, h) = (at(2) / scale, at(3) / scale);
        found.push(Face {
            x: (((at(0) - pad_x) / scale - w / 2.0) / width * 100.0).clamp(0.0, 100.0),
            y: (((at(1) - pad_y) / scale - h / 2.0) / height * 100.0).clamp(0.0, 100.0),
            w: (w / width * 100.0).min(100.0),
            h: (h / height * 100.0).min(100.0),
            sure,
        });
    }
    Ok(found)
}

fn letterbox_to_tensor(img: &RgbImage) -> Array4<f32> {
    let size = MODEL_INPUT_SIZE as usize;
    let (w, h) = img.dimensions();
    let scale = (size as f32 / w as f32).min(size as f32 / h as f32);
    let new_w = ((w as f32 * scale) as u32).max(1);
    let new_h = ((h as f32 * scale) as u32).max(1);
    let pad_x = (size - new_w as usize) / 2;
    let pad_y = (size - new_h as usize) / 2;

    let resized = image::imageops::resize(img, new_w, new_h, image::imageops::FilterType::Triangle);

    // Fill with neutral gray (114/255), then stamp resized pixels
    let mut tensor = Array4::<f32>::from_elem([1, 3, size, size], 114.0 / 255.0);
    for y in 0..new_h as usize {
        for x in 0..new_w as usize {
            let px = resized.get_pixel(x as u32, y as u32);
            tensor[[0, 0, pad_y + y, pad_x + x]] = px[0] as f32 / 255.0;
            tensor[[0, 1, pad_y + y, pad_x + x]] = px[1] as f32 / 255.0;
            tensor[[0, 2, pad_y + y, pad_x + x]] = px[2] as f32 / 255.0;
        }
    }
    tensor
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_closer_look_covers_the_whole_picture() {
        for (length, side) in [(1920, 702), (1080, 702), (702, 702), (300, 702), (5000, 100)] {
            let starts = part_starts(length, side);
            assert_eq!(starts[0], 0);
            assert!(starts.last().unwrap() + side >= length, "{length} {side}");
            assert!(starts.windows(2).all(|pair| pair[1] > pair[0] && pair[1] - pair[0] <= side), "{length} {side}");
        }
    }

    #[test]
    fn suggestive_is_read_back_from_covered_classes_only() {
        let labels: Vec<String> = [
            "explicit BUTTOCKS_EXPOSED 31%",
            "top FACE_FEMALE 88%",
            "top FEMALE_BREAST_COVERED 62%",
            "top BELLY_COVERED 70%",
            "top BUTTOCKS_COVERED 40%",
        ]
        .iter()
        .map(|label| label.to_string())
        .collect();
        assert!((suggestive_from_labels(&labels) - 0.62).abs() < 1e-6);
        assert_eq!(suggestive_from_labels(&["No NudeNet class reached 1% confidence.".to_string()]), 0.0);
        assert_eq!(suggestive_from_labels(&["NSFW analysis error: Cannot open image".to_string()]), 0.0);
    }
}
