//! Floating image windows: an image dragged out of the in-app viewer becomes a small borderless window
//! that stays on top of everything (`src/float.html`).
//!
//! The window follows the cursor from here, not from the page: the button is still held down in the MAIN
//! window when the image leaves it, and positions reported by a page are in that page's own scaled pixels,
//! which stop meaning anything on a monitor with another scale. The cursor's physical position always does.

use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::Duration;

use serde::Deserialize;
use tauri::{AppHandle, Manager, PhysicalPosition, PhysicalSize, WebviewUrl, WebviewWindow, WebviewWindowBuilder};
use windows::Win32::Foundation::POINT;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetAsyncKeyState, VK_LBUTTON, VK_RBUTTON};
use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;

pub const LABEL_PREFIX: &str = "float-";
const MIN_SIDE: f64 = 64.0;
const MAX_SIDE: f64 = 8000.0;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FloatRequest {
    path: String,
    /// Shown when the webview cannot decode the file itself (TIFF).
    fallback: Option<String>,
    name: String,
    /// The image as it was on screen, in the main page's pixels.
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    /// Where on the image it was taken hold of (0..1 each way); absent when it was not dragged.
    grab: Option<(f64, f64)>,
}

fn cursor() -> Option<(f64, f64)> {
    let mut point = POINT::default();
    unsafe { GetCursorPos(&mut point) }.ok()?;
    Some((point.x as f64, point.y as f64))
}

/// Either button, because a left-handed setup swaps which physical one is "left".
fn button_held() -> bool {
    [VK_LBUTTON, VK_RBUTTON].iter().any(|key| unsafe { GetAsyncKeyState(key.0 as i32) } < 0)
}

fn clamped(width: f64, height: f64) -> PhysicalSize<u32> {
    let grow = (MIN_SIDE / width.min(height).max(1.0)).max(1.0);
    let shrink = (MAX_SIDE / width.max(height).max(1.0)).min(1.0);
    let scale = if shrink < 1.0 { shrink } else { grow };
    let side = |value: f64| (value * scale).round().clamp(1.0, MAX_SIDE) as u32;
    PhysicalSize::new(side(width), side(height))
}

fn place_at_cursor(window: &WebviewWindow, (grab_x, grab_y): (f64, f64)) -> Option<()> {
    let (x, y) = cursor()?;
    // The size as it is now: crossing to a monitor with another scale resizes the window.
    let size = window.outer_size().ok()?;
    let at = PhysicalPosition::new(
        (x - size.width as f64 * grab_x).round() as i32,
        (y - size.height as f64 * grab_y).round() as i32,
    );
    window.set_position(at).ok()
}

/// `async` is required: a window built on the main thread waits for the very loop it is blocking.
#[tauri::command]
pub async fn float_image(app: AppHandle, window: WebviewWindow, request: FloatRequest) -> Result<String, String> {
    if !Path::new(&request.path).is_file() {
        return Err("File does not exist.".to_string());
    }
    let text = |error: tauri::Error| format!("Failed to open a floating window: {error}");
    let scale = window.scale_factor().map_err(text)?;
    let origin = window.inner_position().map_err(text)?;
    let size = clamped(request.width * scale, request.height * scale);

    static NEXT: AtomicU32 = AtomicU32::new(1);
    let label = format!("{LABEL_PREFIX}{}", NEXT.fetch_add(1, Ordering::Relaxed));
    let data = serde_json::json!({ "path": request.path, "fallback": request.fallback, "name": request.name });
    let float = WebviewWindowBuilder::new(&app, &label, WebviewUrl::App("float.html".into()))
        .title(&request.name)
        .decorations(false)
        .shadow(false)
        .always_on_top(true)
        .skip_taskbar(true)
        .maximizable(false)
        .min_inner_size(1.0, 1.0)
        // Taking focus would end the drag that is still going on in the main window.
        .focused(false)
        // Off every screen until it has its real place and size, so it never flashes elsewhere.
        .position(-30000.0, -30000.0)
        .inner_size(size.width as f64 / scale, size.height as f64 / scale)
        .background_color(tauri::utils::config::Color(12, 12, 12, 255))
        .initialization_script(format!("window.__FLOAT__ = {data};"))
        .build()
        .map_err(text)?;

    match request.grab {
        Some(grab) => {
            // Position first: arriving on a monitor with another scale resizes the window.
            place_at_cursor(&float, grab);
            float.set_size(size).map_err(text)?;
            place_at_cursor(&float, grab);
            std::thread::spawn(move || {
                while button_held() {
                    if place_at_cursor(&float, grab).is_none() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(8));
                }
            });
        }
        None => {
            let at = PhysicalPosition::new(
                origin.x + (request.x * scale).round() as i32,
                origin.y + (request.y * scale).round() as i32,
            );
            float.set_position(at).map_err(text)?;
            float.set_size(size).map_err(text)?;
            float.set_position(at).map_err(text)?;
        }
    }
    Ok(label)
}

/// Resizes a floating window, keeping the point at `anchor` (0..1 each way) where it is. Sizes are in
/// physical pixels.
#[tauri::command]
pub fn resize_float(window: WebviewWindow, width: f64, height: f64, anchor: (f64, f64)) -> Result<(), String> {
    if !window.label().starts_with(LABEL_PREFIX) {
        return Err("Not a floating image.".to_string());
    }
    let text = |error: tauri::Error| error.to_string();
    let (old, at, new) = (window.outer_size().map_err(text)?, window.outer_position().map_err(text)?, clamped(width, height));
    let moved = |was: u32, is: u32, part: f64| ((was as f64 - is as f64) * part).round() as i32;
    window.set_size(new).map_err(text)?;
    if anchor != (0.0, 0.0) {
        window
            .set_position(PhysicalPosition::new(
                at.x + moved(old.width, new.width, anchor.0),
                at.y + moved(old.height, new.height, anchor.1),
            ))
            .map_err(text)?;
    }
    Ok(())
}

/// Closes every floating image. They go with the main window: left open, they would keep the whole app
/// running with nothing to show for it.
pub fn close_all(app: &AppHandle) {
    for (label, window) in app.webview_windows() {
        if label.starts_with(LABEL_PREFIX) {
            let _ = window.close();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_size_is_kept_in_bounds_without_changing_its_shape() {
        assert_eq!(clamped(800.0, 600.0), PhysicalSize::new(800, 600));
        assert_eq!(clamped(16000.0, 4000.0), PhysicalSize::new(8000, 2000));
        assert_eq!(clamped(40.0, 20.0), PhysicalSize::new(128, 64));
        assert_eq!(clamped(0.0, 0.0), PhysicalSize::new(1, 1));
    }
}
