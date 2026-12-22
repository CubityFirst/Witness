//! Phosphor (regular) icons as font glyphs — they tint with the text colour
//! like `fill=currentColor` did — plus the two animations: the spinning
//! `CircleNotch` and the 1.2 s recording pulse. Both are static when Windows
//! "Show animations" is off (`SPI_GETCLIENTAREAANIMATION`).
//!
//! Animations never request repaints themselves: a hidden root still runs
//! full passes on Windows, so an unconditional repaint would burn CPU in the
//! tray. They flag the pass instead, and `app.rs` schedules the next frame
//! only while the window is shown and not minimized (design §4.2). The dot
//! and the spinner, which can run for hours, also ask for few frames, and
//! for none while another window has the foreground.

use eframe::egui::{self, Color32, RichText};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

pub use egui_phosphor::regular as ph;

static ANIMATIONS: AtomicBool = AtomicBool::new(true);

/// Frame interval of short animations (shimmer, highlight fade, mic check).
const SMOOTH_FRAME: Duration = Duration::from_millis(33);
/// Frame interval of the recording dot and the spinner: every frame lays
/// out and draws the whole window, for as long as a meeting lasts.
const SLOW_FRAME: Duration = Duration::from_millis(100);

/// Set at theme install from `platform::system::client_area_animations()`.
pub fn set_animations(enabled: bool) {
    ANIMATIONS.store(enabled, Ordering::Relaxed);
}

/// Whether spinners spin and the recording dot pulses.
pub fn animations_enabled() -> bool {
    ANIMATIONS.load(Ordering::Relaxed)
}

fn animation_flag_id() -> egui::Id {
    egui::Id::new("witness-animation-requested")
}

/// Record that this pass drew something animated.
pub fn request_animation_frame(ctx: &egui::Context) {
    request_frame(ctx, SMOOTH_FRAME);
}

fn request_frame(ctx: &egui::Context, interval: Duration) {
    if animations_enabled() {
        ctx.data_mut(|d| {
            let next = d.get_temp_mut_or(animation_flag_id(), interval);
            *next = interval.min(*next);
        });
    }
}

/// How soon what was drawn since the last call wants its next frame (clears
/// the request). `app.rs` schedules it while the window is visible.
pub fn take_animation_request(ctx: &egui::Context) -> Option<Duration> {
    ctx.data_mut(|d| d.remove_temp::<Duration>(animation_flag_id()))
}

fn foreground_id() -> egui::Id {
    egui::Id::new("witness-window-foreground")
}

/// Whether the main window has the foreground; set by `app.rs` every pass.
pub fn set_foreground(ctx: &egui::Context, foreground: bool) {
    ctx.data_mut(|d| d.insert_temp(foreground_id(), foreground));
}

fn foreground(ctx: &egui::Context) -> bool {
    ctx.data(|d| d.get_temp(foreground_id())).unwrap_or(false)
}

/// A Phosphor glyph as rich text at `size` points.
pub fn icon(glyph: &str, size: f32) -> RichText {
    RichText::new(glyph).size(size)
}

/// Paint the spinner glyph centred in `rect` (for custom widgets, e.g. a
/// spinner inside a button). In a background window it only moves along
/// with the passes other things cause.
pub fn paint_spinner(ui: &egui::Ui, rect: egui::Rect, size: f32, color: Color32) {
    let angle = if animations_enabled() {
        if foreground(ui.ctx()) {
            request_frame(ui.ctx(), SLOW_FRAME);
        }
        let t = ui.input(|i| i.time);
        (t.fract() as f32) * std::f32::consts::TAU
    } else {
        0.0
    };
    paint_rotated_glyph(
        ui.painter(),
        rect.center(),
        ph::CIRCLE_NOTCH,
        size,
        color,
        angle,
    );
}

/// Draw `glyph` rotated by `angle` (clockwise radians) about its ink centre,
/// which sits at `center`.
pub fn paint_rotated_glyph(
    painter: &egui::Painter,
    center: egui::Pos2,
    glyph: &str,
    size: f32,
    color: Color32,
    angle: f32,
) {
    let galley = painter.layout_no_wrap(glyph.to_string(), egui::FontId::proportional(size), color);
    // Rotate about the glyph's ink box, not the line box, so it doesn't wobble.
    let pivot = if galley.mesh_bounds.is_positive() {
        galley.mesh_bounds.center().to_vec2()
    } else {
        galley.rect.center().to_vec2()
    };
    let pos = center - egui::emath::Rot2::from_angle(angle) * pivot;
    painter.add(egui::epaint::TextShape::new(pos, galley, color).with_angle(angle));
}

/// Opacity of the pulsing recording dot/icon: 1 → 0.3 → 1 over 1.2 s
/// (ease-in-out). 1.0 when animations are off or in a background window.
pub fn pulse_alpha(ctx: &egui::Context) -> f32 {
    if !animations_enabled() || !foreground(ctx) {
        return 1.0;
    }
    request_frame(ctx, SLOW_FRAME);
    let t = ctx.input(|i| i.time);
    pulse_at(t)
}

fn pulse_at(t: f64) -> f32 {
    let phase = (t % 1.2) / 1.2;
    let wave = 0.5 + 0.5 * (phase * std::f64::consts::TAU).cos();
    (0.3 + 0.7 * wave) as f32
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pulse_goes_from_one_to_point_three_and_back() {
        assert!((pulse_at(0.0) - 1.0).abs() < 1e-6);
        assert!((pulse_at(0.6) - 0.3).abs() < 1e-6);
        assert!((pulse_at(1.2) - 1.0).abs() < 1e-4);
        assert!(pulse_at(0.3) > 0.3 && pulse_at(0.3) < 1.0);
    }

    /// The frame `draw` asks for when `app.rs` schedules it, as the delay
    /// egui hands eframe.
    fn scheduled(foreground: bool, draw: impl Fn(&mut egui::Ui)) -> Duration {
        let ctx = crate::ui::theme::test_context();
        let mut delay = Duration::ZERO;
        // The first passes ask for more of their own (fonts, sizing).
        for _ in 0..4 {
            let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                set_foreground(ui.ctx(), foreground);
                draw(ui);
                if let Some(interval) = take_animation_request(ui.ctx()) {
                    crate::bridge::repaint_after(ui.ctx(), interval);
                }
            });
            output.textures_delta.clear();
            delay = output.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
        }
        delay
    }

    #[test]
    fn long_animations_run_slowly_and_only_in_the_foreground() {
        let dot = |ui: &mut egui::Ui| {
            pulse_alpha(ui.ctx());
        };
        let spinner = |ui: &mut egui::Ui| {
            let rect = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(16.0, 16.0));
            paint_spinner(ui, rect, 13.0, Color32::WHITE);
        };
        // egui takes the predicted frame time off again: 100 ms in the end.
        let near = |delay: Duration, ms: f32| (delay.as_secs_f32() * 1e3 - ms).abs() < 0.5;
        assert!(near(scheduled(true, dot), 100.0));
        assert!(near(scheduled(true, spinner), 100.0));
        assert_eq!(scheduled(false, dot), Duration::MAX);
        assert_eq!(scheduled(false, spinner), Duration::MAX);
        // A short animation beside them keeps its rate, focused or not.
        let both = |ui: &mut egui::Ui| {
            pulse_alpha(ui.ctx());
            request_animation_frame(ui.ctx());
        };
        assert!(near(scheduled(true, both), 33.0));
        assert!(near(scheduled(false, both), 33.0));
    }

    #[test]
    fn the_dot_is_solid_in_a_background_window() {
        let ctx = egui::Context::default();
        ctx.input_mut(|i| i.time = 0.6);
        assert_eq!(pulse_alpha(&ctx), 1.0);
        set_foreground(&ctx, true);
        assert!((pulse_alpha(&ctx) - 0.3).abs() < 1e-6);
    }
}
