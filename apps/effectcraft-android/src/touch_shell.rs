//! Additive **Open/Close Collapsible Container** touch shell strictly **on top** of EffectCraft.
//!
//! Nothing from EffectCraft's core backend or features is removed. Instead, every control is
//! classified into 5 crisp collapsible containers anchored off a single slim `36 px` bottom bar:
//! - **Tools ▾**: Toggle full Menu/Tools bars + grouped tools (Select/View, Shape/Mask, Type/Paint)
//! - **Edit ▾**: History (Undo/Redo), Create (Solid/Text/Null), Animate (Opacity/Pos/Scale Key, Graph)
//! - **View ▾**: Canvas Zoom (Fit/−/+/100%), Workspaces (Mobile/Minimal/Default), Chrome toggles
//! - **Presets ▾**: Sandboxed **Rhai** 1-tap presets + custom macro runner
//! - **Media ▾**: Multi-select Gallery upload + panic-guarded **Velato 0.13** Lottie validator/import
//! - **⤢ Focus**: 1-tap Zen preview (collapses chrome & maximizes `Comp 1`)
//!
//! Adaptive placement keeps `Comp 1` preview big on every screen:
//! - **Landscape** (`width > height * 1.35`): open container slides out as a right-side card (`260 px`).
//! - **Portrait**: open container opens as a bottom sheet (`200 px`).

use std::path::{Path, PathBuf};

use effectcraft_ui_egui::EffectcraftApp;
use effectcraft_ui_egui::state::Tool;
use egui::{Color32, CornerRadius, Rect, Stroke, UiBuilder, pos2, vec2};
use serde_json::json;

use crate::{mobile_presets, velato_bridge};

const BAR_HEIGHT: f32 = 36.0;
const SIDE_CARD_W: f32 = 264.0;
const SHEET_H: f32 = 200.0;
const MIN_ZOOM: f32 = 0.05;
const MAX_ZOOM: f32 = 8.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Container {
    None,
    Tools,
    Edit,
    View,
    Presets,
    Media,
}

pub struct TouchShellState {
    pub open: Container,
    pub focus_mode: bool,
    pub prev_workspace: String,
    pub custom_rhai: String,
    pub lottie_path: String,
    pub feedback: String,
    pub feedback_is_error: bool,
}

impl Default for TouchShellState {
    fn default() -> Self {
        Self {
            open: Container::None,
            focus_mode: false,
            prev_workspace: "Mobile".to_owned(),
            custom_rhai: "let lid = ensure_layer(\"Mobile Layer\");\nset_expr(lid, \"transform/position\", \"wiggle(3, 12)\");".to_owned(),
            lottie_path: String::new(),
            feedback: "All tools are classified inside containers below — zero features removed.".to_owned(),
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

    fn toggle(&mut self, target: Container) {
        self.open = if self.open == target {
            Container::None
        } else {
            target
        };
    }
}

/// Applies crisp mobile spacing & rounded corners via `egui 0.37`'s `global_style_mut`.
pub fn apply_mobile_spacing(ctx: &egui::Context) {
    ctx.global_style_mut(|style| {
        style.spacing.button_padding = vec2(8.0, 5.0);
        style.spacing.item_spacing = vec2(6.0, 5.0);
        style.visuals.window_corner_radius = CornerRadius::same(10);
        style.visuals.menu_corner_radius = CornerRadius::same(8);
    });
}

/// Handles 2-finger pinch-to-zoom & pan on the Composition viewer while keeping single-finger untouched.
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

/// Splits `full` into `(app_rect, container_rect, bar_rect)` with zero overlap.
/// Landscape uses a right-side card so `Comp 1` preview stays tall; portrait uses a bottom sheet.
pub fn split_rects(full: Rect, open: bool) -> (Rect, Option<Rect>, Rect) {
    let bar_h = BAR_HEIGHT.min(full.height() * 0.22).max(28.0);
    let bar_rect = Rect::from_min_max(pos2(full.min.x, full.max.y - bar_h), full.max);
    let usable = Rect::from_min_max(full.min, pos2(full.max.x, bar_rect.min.y));
    if !open {
        return (usable, None, bar_rect);
    }
    if usable.width() > usable.height() * 1.35 && usable.width() > 520.0 {
        let w = SIDE_CARD_W.min(usable.width() * 0.38);
        let card = Rect::from_min_max(pos2(usable.max.x - w, usable.min.y), usable.max);
        let app_rect = Rect::from_min_max(usable.min, pos2(card.min.x, usable.max.y));
        (app_rect, Some(card), bar_rect)
    } else if usable.height() > 240.0 {
        let h = SHEET_H.min(usable.height() * 0.46);
        let sheet = Rect::from_min_max(pos2(usable.min.x, usable.max.y - h), usable.max);
        let app_rect = Rect::from_min_max(usable.min, pos2(usable.max.x, sheet.min.y));
        (app_rect, Some(sheet), bar_rect)
    } else {
        (usable, None, bar_rect)
    }
}

fn request_gallery_picker(imports_dir: &Path, state: &mut TouchShellState, app: &mut EffectcraftApp) {
    let flag = imports_dir.join(".request_pick_media");
    let _ = std::fs::create_dir_all(imports_dir);
    match std::fs::write(&flag, b"1") {
        Ok(()) => {
            state.set_ok("Opening gallery picker (videos, photos, audio, Lottie JSON)…");
            app.ui.status = state.feedback.clone();
        }
        Err(e) => {
            state.set_err(format!("Could not open gallery picker: {e}"));
            app.ui.status = state.feedback.clone();
        }
    }
}

fn add_key_path(app: &mut EffectcraftApp, state: &mut TouchShellState, path: &str, label: &str) {
    let Some(lid) = app.session.state.selected_layers.first().copied() else {
        state.set_err("Select a layer first to add a keyframe.");
        app.ui.status = state.feedback.clone();
        return;
    };
    let t = app.session.time().seconds();
    match app.session.execute("prop.addKey", json!({"layer": lid.0, "path": path, "time": t})) {
        Ok(_) => {
            state.set_ok(format!("Added {label} keyframe @ {:.2}s", t));
            app.ui.status = state.feedback.clone();
        }
        Err(e) => {
            state.set_err(format!("{label} keyframe failed: {e}"));
            app.ui.status = state.feedback.clone();
        }
    }
}

fn toggle_focus_mode(app: &mut EffectcraftApp, state: &mut TouchShellState) {
    state.focus_mode = !state.focus_mode;
    if state.focus_mode {
        state.prev_workspace = app.ui.workspace.clone();
        state.open = Container::None;
        app.ui.show_menu_bar = false;
        app.ui.show_tools_bar = false;
        app.set_workspace("Minimal");
        state.set_ok("Focus Preview ON (tap ⤢ Focus again to restore).");
    } else {
        app.set_workspace(&state.prev_workspace);
        state.set_ok(format!("Restored {} workspace.", state.prev_workspace));
    }
    app.ui.status = state.feedback.clone();
}

fn section_header(ui: &mut egui::Ui, title: &str) {
    ui.add_space(4.0);
    ui.label(
        egui::RichText::new(title)
            .size(11.0)
            .strong()
            .color(Color32::from_rgb(142, 158, 190)),
    );
    ui.add_space(2.0);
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
    let btn = egui::Button::new(egui::RichText::new(label).size(12.0).color(text_color))
        .fill(fill)
        .stroke(Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 24)))
        .corner_radius(CornerRadius::same(8))
        .min_size(vec2(32.0, 26.0));
    ui.add(btn)
}

fn tool_button(ui: &mut egui::Ui, app: &mut EffectcraftApp, label: &str, tool: Tool) {
    if pill_button(ui, label, app.ui.tool == tool).clicked() {
        app.ui.tool = tool;
    }
}

/// Renders the slim `36 px` classified bottom thumb dock.
pub fn draw_bottom_bar(
    ui: &mut egui::Ui,
    bar_rect: Rect,
    imports_dir: &Path,
    app: &mut EffectcraftApp,
    state: &mut TouchShellState,
) {
    ui.painter().rect_filled(bar_rect, 0.0, Color32::from_rgb(18, 20, 25));
    ui.painter().line_segment(
        [bar_rect.left_top(), bar_rect.right_top()],
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 22)),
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
                ui.spacing_mut().item_spacing.x = 5.0;

                let play_label = if app.playback.playing { "⏸" } else { "▶" };
                if pill_button(ui, play_label, app.playback.playing).clicked() {
                    let _ = effectcraft_ui_egui::menus::invoke(app, &ctx, "playback.toggle", json!({}));
                }
                if pill_button(ui, "＋ Media", false).clicked() {
                    request_gallery_picker(imports_dir, state, app);
                }

                let open = state.open;
                let label = |name: &str, c: Container| {
                    if open == c { format!("{name} ▴") } else { format!("{name} ▾") }
                };
                if pill_button(ui, &label("Tools", Container::Tools), open == Container::Tools).clicked() {
                    state.toggle(Container::Tools);
                }
                if pill_button(ui, &label("Edit", Container::Edit), open == Container::Edit).clicked() {
                    state.toggle(Container::Edit);
                }
                if pill_button(ui, &label("View", Container::View), open == Container::View).clicked() {
                    state.toggle(Container::View);
                }
                if pill_button(ui, &label("Presets", Container::Presets), open == Container::Presets).clicked() {
                    state.toggle(Container::Presets);
                }
                if pill_button(ui, &label("Lottie", Container::Media), open == Container::Media).clicked() {
                    state.toggle(Container::Media);
                }
                if pill_button(ui, "⤢ Focus", state.focus_mode).clicked() {
                    toggle_focus_mode(app, state);
                }
            });
        });
}

fn draw_tools_container(ui: &mut egui::Ui, app: &mut EffectcraftApp) {
    section_header(ui, "FULL DESKTOP BARS (1-TAP SHOW/HIDE)");
    ui.horizontal_wrapped(|ui| {
        if pill_button(ui, "☰ Menu Bar", app.ui.show_menu_bar).clicked() {
            app.ui.show_menu_bar = !app.ui.show_menu_bar;
        }
        if pill_button(ui, "⊞ Tools Bar", app.ui.show_tools_bar).clicked() {
            app.ui.show_tools_bar = !app.ui.show_tools_bar;
        }
    });

    section_header(ui, "SELECT & VIEW");
    ui.horizontal_wrapped(|ui| {
        tool_button(ui, app, "Select", Tool::Selection);
        tool_button(ui, app, "Hand", Tool::Hand);
        tool_button(ui, app, "Zoom", Tool::Zoom);
        tool_button(ui, app, "Rotate", Tool::Rotate);
        tool_button(ui, app, "Anchor", Tool::PanBehind);
        tool_button(ui, app, "Orbit 3D", Tool::Orbit);
    });

    section_header(ui, "SHAPE & MASK");
    ui.horizontal_wrapped(|ui| {
        tool_button(ui, app, "Rect", Tool::Rectangle);
        tool_button(ui, app, "Ellipse", Tool::Ellipse);
        tool_button(ui, app, "Polygon", Tool::Polygon);
        tool_button(ui, app, "Pen", Tool::Pen);
        tool_button(ui, app, "Feather", Tool::MaskFeather);
    });

    section_header(ui, "TYPE, PAINT & MATTES");
    ui.horizontal_wrapped(|ui| {
        tool_button(ui, app, "Text", Tool::Type);
        tool_button(ui, app, "Brush", Tool::Brush);
        tool_button(ui, app, "Clone", Tool::Clone);
        tool_button(ui, app, "Eraser", Tool::Eraser);
        tool_button(ui, app, "Puppet", Tool::Puppet);
        tool_button(ui, app, "Roto", Tool::RotoBrush);
    });
}

fn draw_edit_container(ui: &mut egui::Ui, app: &mut EffectcraftApp, state: &mut TouchShellState) {
    section_header(ui, "HISTORY");
    ui.horizontal_wrapped(|ui| {
        if pill_button(ui, "↶ Undo", false).clicked() {
            let _ = app.session.execute("edit.undo", json!({}));
        }
        if pill_button(ui, "↷ Redo", false).clicked() {
            let _ = app.session.execute("edit.redo", json!({}));
        }
    });

    section_header(ui, "CREATE LAYER");
    ui.horizontal_wrapped(|ui| {
        if pill_button(ui, "+ Solid", false).clicked() {
            let _ = app.session.execute("layer.newSolid", json!({"name": "Solid", "color": "#2f6df6"}));
        }
        if pill_button(ui, "+ Text", false).clicked() {
            let _ = app.session.execute("layer.newText", json!({"text": "Text Layer"}));
        }
        if pill_button(ui, "+ Null", false).clicked() {
            let _ = app.session.execute("layer.newNull", json!({"name": "Null"}));
        }
    });

    section_header(ui, "KEYFRAMES & CURVES");
    ui.horizontal_wrapped(|ui| {
        if pill_button(ui, "◆ Opacity", false).clicked() {
            add_key_path(app, state, "transform/opacity", "Opacity");
        }
        if pill_button(ui, "◆ Position", false).clicked() {
            add_key_path(app, state, "transform/position", "Position");
        }
        if pill_button(ui, "◆ Scale", false).clicked() {
            add_key_path(app, state, "transform/scale", "Scale");
        }
        if pill_button(ui, "∿ Graph Curve", app.ui.timeline.graph_editor).clicked() {
            app.ui.timeline.graph_editor = !app.ui.timeline.graph_editor;
        }
    });
}

fn draw_view_container(ui: &mut egui::Ui, app: &mut EffectcraftApp, state: &mut TouchShellState) {
    section_header(ui, "CANVAS ZOOM (OR PINCH WITH 2 FINGERS)");
    ui.horizontal_wrapped(|ui| {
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
        if pill_button(ui, "100%", app.ui.viewer.zoom == Some(1.0)).clicked() {
            app.ui.viewer.zoom = Some(1.0);
        }
    });

    section_header(ui, "WORKSPACES");
    ui.horizontal_wrapped(|ui| {
        for ws in ["Mobile", "Minimal", "Standard", "Default"] {
            if pill_button(ui, ws, app.ui.workspace == ws).clicked() {
                state.focus_mode = false;
                app.set_workspace(ws);
            }
        }
    });

    section_header(ui, "SCREEN SPACE");
    ui.horizontal_wrapped(|ui| {
        if pill_button(ui, "Menu Bar", app.ui.show_menu_bar).clicked() {
            app.ui.show_menu_bar = !app.ui.show_menu_bar;
        }
        if pill_button(ui, "Tools Bar", app.ui.show_tools_bar).clicked() {
            app.ui.show_tools_bar = !app.ui.show_tools_bar;
        }
        if pill_button(ui, "Focus Preview", state.focus_mode).clicked() {
            toggle_focus_mode(app, state);
        }
    });
}

fn draw_presets_container(ui: &mut egui::Ui, app: &mut EffectcraftApp, state: &mut TouchShellState) {
    section_header(ui, "1-TAP PRESETS (RHAI • UNDOABLE)");
    ui.horizontal_wrapped(|ui| {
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
    section_header(ui, "CUSTOM RHAI MACRO");
    ui.add(
        egui::TextEdit::multiline(&mut state.custom_rhai)
            .font(egui::TextStyle::Monospace)
            .desired_rows(3)
            .desired_width(f32::INFINITY),
    );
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
}

fn draw_media_container(
    ui: &mut egui::Ui,
    imports_dir: &Path,
    app: &mut EffectcraftApp,
    state: &mut TouchShellState,
) {
    section_header(ui, "GALLERY & FILES");
    if pill_button(ui, "＋ Upload Videos / Photos / Audio", true).clicked() {
        request_gallery_picker(imports_dir, state, app);
    }

    section_header(ui, "VELATO 0.13 LOTTIE CHECK & IMPORT");
    ui.add(
        egui::TextEdit::singleline(&mut state.lottie_path)
            .hint_text("/storage/emulated/0/Download/anim.json")
            .desired_width(f32::INFINITY),
    );
    ui.horizontal_wrapped(|ui| {
        if pill_button(ui, "Validate", false).clicked() {
            let path = PathBuf::from(state.lottie_path.trim());
            match velato_bridge::validate_lottie_file(&path) {
                Ok(summary) => state.set_ok(format!("Valid Lottie • {}", summary.format_short())),
                Err(err) => state.set_err(err),
            }
        }
        if pill_button(ui, "Import Lottie", true).clicked() {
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

/// Renders the active collapsible container card/sheet.
pub fn draw_container(
    ui: &mut egui::Ui,
    container_rect: Rect,
    imports_dir: &Path,
    app: &mut EffectcraftApp,
    state: &mut TouchShellState,
) {
    ui.painter().rect_filled(container_rect, 0.0, Color32::from_rgb(23, 25, 32));
    ui.painter().line_segment(
        [container_rect.left_top(), container_rect.right_top()],
        Stroke::new(1.5, Color32::from_rgb(47, 109, 246)),
    );
    ui.painter().line_segment(
        [container_rect.left_top(), container_rect.left_bottom()],
        Stroke::new(1.0, Color32::from_rgba_unmultiplied(255, 255, 255, 22)),
    );

    let inner = container_rect.shrink2(vec2(10.0, 8.0));
    let mut child = ui.new_child(UiBuilder::new().max_rect(inner));
    child.shrink_clip_rect(inner);

    egui::ScrollArea::vertical()
        .id_salt("mobile-container-scroll")
        .auto_shrink([false, false])
        .show(&mut child, |ui| {
            ui.horizontal(|ui| {
                let title = match state.open {
                    Container::Tools => "Tools & Menus",
                    Container::Edit => "Edit, Layers & Keyframes",
                    Container::View => "View, Zoom & Workspaces",
                    Container::Presets => "Presets & Rhai Macros",
                    Container::Media => "Media & Velato Lottie",
                    Container::None => "",
                };
                ui.label(egui::RichText::new(title).strong().size(13.5).color(Color32::WHITE));
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    if pill_button(ui, "✕", false).clicked() {
                        state.open = Container::None;
                    }
                });
            });
            ui.separator();

            match state.open {
                Container::Tools => draw_tools_container(ui, app),
                Container::Edit => draw_edit_container(ui, app, state),
                Container::View => draw_view_container(ui, app, state),
                Container::Presets => draw_presets_container(ui, app, state),
                Container::Media => draw_media_container(ui, imports_dir, app, state),
                Container::None => {}
            }

            ui.add_space(6.0);
            let msg_color = if state.feedback_is_error {
                Color32::from_rgb(255, 130, 130)
            } else {
                Color32::from_rgb(138, 224, 172)
            };
            ui.label(egui::RichText::new(&state.feedback).size(11.0).color(msg_color));
        });
}
