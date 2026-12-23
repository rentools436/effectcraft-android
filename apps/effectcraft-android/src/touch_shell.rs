//! Additive touch-first mobile shell rendered cleanly **on top** of EffectCraft's egui UI.
//!
//! Features:
//! - Reserves a sleek bottom thumb bar (`38 px`) with rounded pills — zero overlap over panels.
//! - Collapsible `☰ Menu` toggle (desktop menu bar starts hidden on phones, 1 tap to reveal).
//! - Quick `▶/⏸`, `↶ Undo`, `↷ Redo`, `◆ Key`, `∿ Graph`, `✦ Presets`, `⊞ Lottie`, and `⇄ Layout`.
//! - Slide-up drawer for **Rhai** 1-tap presets + custom macro runner and **Velato** Lottie checker.
//! - 2-finger pinch-to-zoom & pan on the upper Composition viewer (single-finger untouched).

use std::path::PathBuf;

use effectcraft_ui_egui::EffectcraftApp;
use egui::{Color32, CornerRadius, Rect, Stroke, UiBuilder, pos2, vec2};
use serde_json::json;

use crate::{mobile_presets, velato_bridge};

const BAR_HEIGHT: f32 = 38.0;
const DRAWER_HEIGHT: f32 = 210.0;
const MIN_ZOOM: f32 = 0.05;
const MAX_ZOOM: f32 = 8.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DrawerTab {
    None,
    Presets,
    Lottie,
}

pub struct TouchShellState {
    pub drawer: DrawerTab,
    pub custom_rhai: String,
    pub lottie_path: String,
    pub feedback: String,
    pub feedback_is_error: bool,
}

impl Default for TouchShellState {
    fn default() -> Self {
        Self {
            drawer: DrawerTab::None,
            custom_rhai: "let lid = ensure_layer(\"Mobile Layer\");\nset_expr(lid, \"transform/position\", \"wiggle(3, 12)\");".to_owned(),
            lottie_path: String::new(),
            feedback: "Tap a preset or run Rhai macro — every edit supports Undo (↶).".to_owned(),
            feedback_is_error: false,
        }
    }
}

impl TouchShellState {
    pub fn set_ok(&mut self, msg: impl Into<String>) {
        self.feedback = msg.into();
        self.feedback_is_error = false;
    }

    pub fn set_err(&mut self, msg: impl Into<String>) {
        self.feedback = msg.into();
        self.feedback_is_error = true;
    }
}

/// Applies subtle mobile spacing/rounding tweaks so touch targets feel crisp and clean.
pub fn apply_mobile_spacing(ctx: &egui::Context) {
    ctx.global_style_mut(|style| {
        style.spacing.button_padding = vec2(8.0, 5.0);
        style.spacing.item_spacing = vec2(6.0, 5.0);
        style.visuals.window_corner_radius = CornerRadius::same(10);
        style.visuals.menu_corner_radius = CornerRadius::same(8);
    });
}

fn request_gallery_picker(imports_dir: &std::path::Path, state: &mut TouchShellState, app: &mut EffectcraftApp) {
    let flag = imports_dir.join(".request_pick_media");
    let _ = std::fs::create_dir_all(imports_dir);
    match std::fs::write(&flag, b"1") {
        Ok(()) => {
            state.set_ok("Opening gallery picker (select videos, photos, audio, or Lottie JSON)…");
            app.ui.status = state.feedback.clone();
        }
        Err(e) => {
            state.set_err(format!("Could not open gallery picker: {e}"));
            app.ui.status = state.feedback.clone();
        }
    }
}

/// Handles 2-finger pinch-to-zoom & pan on the upper Composition viewer region.
/// Single-finger taps/drags stay completely untouched for EffectCraft's own tools/gizmos.
pub fn handle_pinch_zoom(ctx: &egui::Context, app: &mut EffectcraftApp, viewer_region: Rect) {
    let Some(touch) = ctx.input(|i| i.multi_touch()) else {
        return;
    };
    if !viewer_region.contains(touch.center_pos) {
        return;
    }
    let delta_zoom = touch.zoom_delta;
    if (delta_zoom - 1.0).abs() > 0.002 {
        let base = app.ui.viewer.zoom.unwrap_or(0.5);
        app.ui.viewer.zoom = Some((base * delta_zoom).clamp(MIN_ZOOM, MAX_ZOOM));
    }
    if touch.translation_delta.length_sq() > 0.25 {
        app.ui.viewer.pan[0] += touch.translation_delta.x;
        app.ui.viewer.pan[1] += touch.translation_delta.y;
    }
}

/// Splits `full` into `(app_rect, drawer_rect, bar_rect)` so the mobile shell never overlaps panels.
pub fn split_rects(full: Rect, drawer_open: bool) -> (Rect, Option<Rect>, Rect) {
    let bar_h = BAR_HEIGHT.min(full.height() * 0.25).max(28.0);
    let bar_rect = Rect::from_min_max(pos2(full.min.x, full.max.y - bar_h), full.max);
    if drawer_open && full.height() > 260.0 {
        let d_h = DRAWER_HEIGHT.min((full.height() - bar_h) * 0.48);
        let drawer_rect = Rect::from_min_max(
            pos2(full.min.x, bar_rect.min.y - d_h),
            pos2(full.max.x, bar_rect.min.y),
        );
        let app_rect = Rect::from_min_max(full.min, pos2(full.max.x, drawer_rect.min.y));
        (app_rect, Some(drawer_rect), bar_rect)
    } else {
        let app_rect = Rect::from_min_max(full.min, pos2(full.max.x, bar_rect.min.y));
        (app_rect, None, bar_rect)
    }
}

fn cycle_workspace(app: &mut EffectcraftApp) {
    let next = match app.ui.workspace.as_str() {
        "Mobile" => "Minimal",
        "Minimal" => "Default",
        _ => "Mobile",
    };
    app.set_workspace(next);
    app.ui.status = format!("Workspace: {next}");
}

fn add_keyframe_now(app: &mut EffectcraftApp, state: &mut TouchShellState) {
    let Some(lid) = app.session.state.selected_layers.first().copied() else {
        state.set_err("Select a layer first to add a keyframe.");
        app.ui.status = state.feedback.clone();
        return;
    };
    let t = app.session.time().seconds();
    match app.session.execute(
        "prop.addKey",
        json!({"layer": lid.0, "path": "transform/opacity", "time": t}),
    ) {
        Ok(_) => {
            state.set_ok(format!("Added Opacity keyframe @ {:.2}s", t));
            app.ui.status = state.feedback.clone();
        }
        Err(e) => {
            state.set_err(format!("Keyframe failed: {e}"));
            app.ui.status = state.feedback.clone();
        }
    }
}

fn pill_button(ui: &mut egui::Ui, label: &str, active: bool) -> egui::Response {
    let fill = if active {
        Color32::from_rgb(47, 109, 246)
    } else {
        Color32::from_rgb(38, 41, 49)
    };
    let text_color = if active {
        Color32::WHITE
    } else {
        Color32::from_rgb(225, 229, 238)
    };
    let btn = egui::Button::new(egui::RichText::new(label).size(12.5).color(text_color))
        .fill(fill)
        .stroke(Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 26)))
        .corner_radius(CornerRadius::same(8))
        .min_size(vec2(34.0, 28.0));
    ui.add(btn)
}

/// Renders the frosted bottom quick-action bar.
pub fn draw_bottom_bar(
    ui: &mut egui::Ui,
    bar_rect: Rect,
    imports_dir: &std::path::Path,
    app: &mut EffectcraftApp,
    state: &mut TouchShellState,
) {
    ui.painter().rect_filled(bar_rect, 0.0, Color32::from_rgb(20, 22, 27));
    ui.painter().line_segment(
        [bar_rect.left_top(), bar_rect.right_top()],
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 24)),
    );

    let ctx = ui.ctx().clone();
    let inner = bar_rect.shrink2(vec2(6.0, 4.0));
    let mut child = ui.new_child(UiBuilder::new().max_rect(inner));
    child.shrink_clip_rect(inner);
    egui::ScrollArea::horizontal()
        .id_salt("mobile-bottom-bar")
        .auto_shrink([false, false])
        .show(&mut child, |ui| {
            ui.horizontal_centered(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;

                if pill_button(ui, "☰ Menu", app.ui.show_menu_bar).clicked() {
                    app.ui.show_menu_bar = !app.ui.show_menu_bar;
                }

                if pill_button(ui, "＋ Media", false).clicked() {
                    request_gallery_picker(imports_dir, state, app);
                }

                let play_label = if app.playback.playing { "⏸ Stop" } else { "▶ Play" };
                if pill_button(ui, play_label, app.playback.playing).clicked() {
                    let _ = effectcraft_ui_egui::menus::invoke(app, &ctx, "playback.toggle", json!({}));
                }

                if pill_button(ui, "↶", false).clicked() {
                    let _ = app.session.execute("edit.undo", json!({}));
                }
                if pill_button(ui, "↷", false).clicked() {
                    let _ = app.session.execute("edit.redo", json!({}));
                }
                if pill_button(ui, "◆ Key", false).clicked() {
                    add_keyframe_now(app, state);
                }
                if pill_button(ui, "∿ Graph", app.ui.timeline.graph_editor).clicked() {
                    app.ui.timeline.graph_editor = !app.ui.timeline.graph_editor;
                }
                if pill_button(ui, "✦ Presets", state.drawer == DrawerTab::Presets).clicked() {
                    state.drawer = if state.drawer == DrawerTab::Presets {
                        DrawerTab::None
                    } else {
                        DrawerTab::Presets
                    };
                }
                if pill_button(ui, "⊞ Lottie", state.drawer == DrawerTab::Lottie).clicked() {
                    state.drawer = if state.drawer == DrawerTab::Lottie {
                        DrawerTab::None
                    } else {
                        DrawerTab::Lottie
                    };
                }
                if pill_button(ui, "Fit", app.ui.viewer.zoom.is_none()).clicked() {
                    app.ui.viewer.zoom = None;
                    app.ui.viewer.pan = [0.0, 0.0];
                }
                if pill_button(ui, "−", false).clicked() {
                    let z = app.ui.viewer.zoom.unwrap_or(0.5);
                    app.ui.viewer.zoom = Some((z * 0.8).clamp(MIN_ZOOM, MAX_ZOOM));
                }
                if pill_button(ui, "+", false).clicked() {
                    let z = app.ui.viewer.zoom.unwrap_or(0.5);
                    app.ui.viewer.zoom = Some((z * 1.25).clamp(MIN_ZOOM, MAX_ZOOM));
                }
                let ws_label = format!("⇄ {}", app.ui.workspace);
                if pill_button(ui, &ws_label, false).clicked() {
                    cycle_workspace(app);
                }
            });
        });
}

fn draw_presets_body(ui: &mut egui::Ui, app: &mut EffectcraftApp, state: &mut TouchShellState) {
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(6.0, 6.0);
        for preset in mobile_presets::PRESETS {
            if pill_button(ui, preset.label, false)
                .on_hover_text(preset.description)
                .clicked()
            {
                match mobile_presets::run_script(&mut app.session, preset.script) {
                    Ok(msg) => {
                        state.set_ok(format!("{}: {msg}", preset.label));
                        app.ui.status = state.feedback.clone();
                    }
                    Err(err) => {
                        state.set_err(err);
                        app.ui.status = state.feedback.clone();
                    }
                }
            }
        }
    });
    ui.add_space(6.0);
    ui.horizontal(|ui| {
        ui.label(egui::RichText::new("Custom Rhai Macro:").size(12.0).color(Color32::from_rgb(175, 182, 196)));
        if pill_button(ui, "Run Rhai", true).clicked() {
            match mobile_presets::run_script(&mut app.session, &state.custom_rhai) {
                Ok(msg) => {
                    state.set_ok(msg);
                    app.ui.status = state.feedback.clone();
                }
                Err(err) => {
                    state.set_err(err);
                    app.ui.status = state.feedback.clone();
                }
            }
        }
    });
    ui.add(
        egui::TextEdit::multiline(&mut state.custom_rhai)
            .font(egui::TextStyle::Monospace)
            .desired_rows(3)
            .desired_width(f32::INFINITY),
    );
}

fn draw_lottie_body(ui: &mut egui::Ui, app: &mut EffectcraftApp, state: &mut TouchShellState) {
    ui.label(
        egui::RichText::new("Panic-guarded Velato 0.13 Lottie checker (validates before built-in import):")
            .size(12.0)
            .color(Color32::from_rgb(185, 192, 206)),
    );
    ui.add_space(4.0);
    ui.horizontal(|ui| {
        ui.add(
            egui::TextEdit::singleline(&mut state.lottie_path)
                .hint_text("/storage/emulated/0/Download/anim.json")
                .desired_width((ui.available_width() - 180.0).max(120.0)),
        );
        if pill_button(ui, "Validate", false).clicked() {
            let path = PathBuf::from(state.lottie_path.trim());
            match velato_bridge::validate_lottie_file(&path) {
                Ok(summary) => {
                    state.set_ok(format!("Valid Lottie • {}", summary.format_short()));
                }
                Err(err) => state.set_err(err),
            }
        }
        if pill_button(ui, "Import", true).clicked() {
            let raw = state.lottie_path.trim().to_owned();
            let path = PathBuf::from(&raw);
            match velato_bridge::validate_lottie_file(&path) {
                Ok(summary) => match app.session.execute("file.import", json!({"paths": [raw]})) {
                    Ok(_) => {
                        state.set_ok(format!("Imported Lottie • {}", summary.format_short()));
                        app.ui.status = state.feedback.clone();
                    }
                    Err(err) => state.set_err(format!("Import error: {err}")),
                },
                Err(err) => state.set_err(err),
            }
        }
    });
}

/// Renders the slide-up drawer for Rhai Presets or Velato Lottie Validation.
pub fn draw_drawer(
    ui: &mut egui::Ui,
    drawer_rect: Rect,
    app: &mut EffectcraftApp,
    state: &mut TouchShellState,
) {
    ui.painter().rect_filled(drawer_rect, 0.0, Color32::from_rgb(24, 26, 33));
    ui.painter().line_segment(
        [drawer_rect.left_top(), drawer_rect.right_top()],
        Stroke::new(1.5, Color32::from_rgb(47, 109, 246)),
    );
    let inner = drawer_rect.shrink2(vec2(10.0, 8.0));
    let mut child = ui.new_child(UiBuilder::new().max_rect(inner));
    child.shrink_clip_rect(inner);

    egui::ScrollArea::vertical()
        .id_salt("mobile-drawer-scroll")
        .auto_shrink([false, false])
        .show(&mut child, |ui| {
            ui.horizontal(|ui| {
                let title = match state.drawer {
                    DrawerTab::Presets => "✦ Mobile Presets & Rhai Macros",
                    DrawerTab::Lottie => "⊞ Velato Lottie Validator & Import",
                    DrawerTab::None => "",
                };
                ui.label(egui::RichText::new(title).strong().size(13.5).color(Color32::WHITE));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if pill_button(ui, "✕ Close", false).clicked() {
                        state.drawer = DrawerTab::None;
                    }
                });
            });
            ui.add_space(4.0);
            match state.drawer {
                DrawerTab::Presets => draw_presets_body(ui, app, state),
                DrawerTab::Lottie => draw_lottie_body(ui, app, state),
                DrawerTab::None => {}
            }
            ui.add_space(4.0);
            let msg_color = if state.feedback_is_error {
                Color32::from_rgb(255, 130, 130)
            } else {
                Color32::from_rgb(138, 224, 172)
            };
            ui.label(egui::RichText::new(&state.feedback).size(11.5).color(msg_color));
        });
}
