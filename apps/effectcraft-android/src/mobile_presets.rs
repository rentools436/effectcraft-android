//! Additive **Rhai** macro/preset layer strictly on top of EffectCraft's existing engine.
//!
//! Rhai runs inside a sandboxed `'static` command-recorder (`set_max_operations`), emitting
//! ordered [`MacroOp`] steps that are then executed through `Session::execute`. EffectCraft's
//! built-in undo/redo stack, `boa_engine` expressions, and renderer remain untouched.

use std::cell::RefCell;
use std::rc::Rc;

use effectcraft_engine::Session;
use serde_json::{Value, json};

const MAX_RHAI_OPS: u64 = 50_000;

pub struct MobilePreset {
    pub id: &'static str,
    pub label: &'static str,
    pub description: &'static str,
    pub script: &'static str,
}

pub const PRESETS: &[MobilePreset] = &[
    MobilePreset {
        id: "camera_shake",
        label: "Camera Shake",
        description: "Handheld wiggle(6, 18) on Position",
        script: r#"let lid = ensure_layer("Camera Shake Base");
set_expr(lid, "transform/position", "wiggle(6, 18)");"#,
    },
    MobilePreset {
        id: "velocity_bounce",
        label: "Velocity Bounce",
        description: "Scale pop keyframes with overshoot",
        script: r#"let lid = ensure_layer("Bounce Layer");
add_key_at(lid, "transform/scale", 0.0, "[65, 65, 100]");
add_key_at(lid, "transform/scale", 0.35, "[108, 108, 100]");
add_key_at(lid, "transform/scale", 0.55, "[100, 100, 100]");"#,
    },
    MobilePreset {
        id: "typewriter_text",
        label: "Typewriter Text",
        description: "New Text layer with reveal expression",
        script: r#"let lid = add_text("EffectCraft Mobile");
set_expr(lid, "text/sourceText", "let t = Math.max(0, time - inPoint); let n = Math.floor(t * 14); value.substr(0, n);");"#,
    },
    MobilePreset {
        id: "glitch_pulse",
        label: "Glitch Pulse",
        description: "Opacity stutter + Gaussian Blur",
        script: r#"let lid = ensure_layer("Glitch Layer");
apply_effect(lid, "Gaussian Blur");
set_expr(lid, "transform/opacity", "wiggle(14, 35) > 75 ? 100 : 40");"#,
    },
    MobilePreset {
        id: "smooth_zoom",
        label: "Smooth Zoom",
        description: "2-keyframe 100% -> 122% push-in on Scale",
        script: r#"let lid = ensure_layer("Zoom Layer");
add_key_at(lid, "transform/scale", 0.0, "[100, 100, 100]");
add_key_at(lid, "transform/scale", 2.0, "[122, 122, 100]");"#,
    },
    MobilePreset {
        id: "glow_title",
        label: "Glow Title",
        description: "Centered title + breathing scale pulse",
        script: r#"let lid = add_text("MOTION");
apply_effect(lid, "Glow");
set_expr(lid, "transform/scale", "let p = 100 + Math.sin(time * 2.4) * 4; [p, p, 100]");"#,
    },
];

pub enum MacroOp {
    EnsureLayer { name: String },
    AddText { text: String },
    AddNull { name: String },
    ApplyEffect { slot: i64, effect: String },
    SetExpr { slot: i64, path: String, expr: String },
    AddKeyAt { slot: i64, path: String, offset_s: f64, value_json: String },
    RawExec { cmd: String, params_json: String },
}

fn push_slot(ops: &Rc<RefCell<Vec<MacroOp>>>, op: MacroOp) -> i64 {
    let mut list = ops.borrow_mut();
    let idx = list.len() as i64;
    list.push(op);
    idx
}

pub fn record_script(script: &str) -> Result<Vec<MacroOp>, String> {
    let ops: Rc<RefCell<Vec<MacroOp>>> = Rc::new(RefCell::new(Vec::new()));
    let mut engine = rhai::Engine::new();
    engine.set_max_operations(MAX_RHAI_OPS);

    let q = Rc::clone(&ops);
    engine.register_fn("ensure_layer", move |name: &str| {
        push_slot(&q, MacroOp::EnsureLayer { name: name.to_owned() })
    });

    let q = Rc::clone(&ops);
    engine.register_fn("add_text", move |text: &str| {
        push_slot(&q, MacroOp::AddText { text: text.to_owned() })
    });

    let q = Rc::clone(&ops);
    engine.register_fn("add_null", move |name: &str| {
        push_slot(&q, MacroOp::AddNull { name: name.to_owned() })
    });

    let q = Rc::clone(&ops);
    engine.register_fn("apply_effect", move |slot: i64, effect: &str| {
        q.borrow_mut().push(MacroOp::ApplyEffect { slot, effect: effect.to_owned() });
    });

    let q = Rc::clone(&ops);
    engine.register_fn("set_expr", move |slot: i64, path: &str, expr: &str| {
        q.borrow_mut().push(MacroOp::SetExpr { slot, path: path.to_owned(), expr: expr.to_owned() });
    });

    let q = Rc::clone(&ops);
    engine.register_fn("add_key_at", move |slot: i64, path: &str, offset_s: f64, value_json: &str| {
        q.borrow_mut().push(MacroOp::AddKeyAt {
            slot,
            path: path.to_owned(),
            offset_s,
            value_json: value_json.to_owned(),
        });
    });

    let q = Rc::clone(&ops);
    engine.register_fn("exec", move |cmd: &str, params_json: &str| {
        q.borrow_mut().push(MacroOp::RawExec {
            cmd: cmd.to_owned(),
            params_json: params_json.to_owned(),
        });
    });

    engine.run(script).map_err(|e| format!("Rhai error: {e}"))?;
    let recorded = ops.borrow_mut().drain(..).collect();
    Ok(recorded)
}

fn ensure_comp(session: &mut Session) {
    if session.active_comp_id().is_none() {
        let _ = session.execute(
            "comp.new",
            json!({"name": "Comp 1", "width": 1080, "height": 1920, "frameRate": 30.0, "duration": 10.0}),
        );
    }
}

fn resolve_layer(slots: &[Option<u64>], slot: i64) -> Result<u64, String> {
    if slot >= 0
        && let Some(Some(id)) = slots.get(slot as usize)
    {
        return Ok(*id);
    }
    Err(format!("invalid layer handle {slot}"))
}

fn parse_json(raw: &str) -> Result<Value, String> {
    serde_json::from_str(raw).map_err(|e| format!("invalid JSON `{raw}`: {e}"))
}

/// Evaluates a sandboxed Rhai preset script and runs its recorded ops via `Session::execute`.
pub fn run_script(session: &mut Session, script: &str) -> Result<String, String> {
    let ops = record_script(script)?;
    let mut slots: Vec<Option<u64>> = Vec::with_capacity(ops.len());
    let mut applied = 0usize;
    let base_time = session.time().seconds();

    for op in ops {
        let created_id = match op {
            MacroOp::EnsureLayer { name } => {
                ensure_comp(session);
                if let Some(lid) = session.state.selected_layers.first() {
                    Some(lid.0)
                } else {
                    let out = session
                        .execute("layer.newSolid", json!({"name": name, "color": "#2f6df6"}))
                        .map_err(|e| format!("layer.newSolid failed: {e}"))?;
                    applied += 1;
                    out["layer"].as_u64()
                }
            }
            MacroOp::AddText { text } => {
                ensure_comp(session);
                let out = session
                    .execute("layer.newText", json!({"text": text}))
                    .map_err(|e| format!("layer.newText failed: {e}"))?;
                applied += 1;
                out["layer"].as_u64()
            }
            MacroOp::AddNull { name } => {
                ensure_comp(session);
                let out = session
                    .execute("layer.newNull", json!({"name": name}))
                    .map_err(|e| format!("layer.newNull failed: {e}"))?;
                applied += 1;
                out["layer"].as_u64()
            }
            MacroOp::ApplyEffect { slot, effect } => {
                let lid = resolve_layer(&slots, slot)?;
                let _ = session
                    .execute("effect.apply", json!({"layers": [lid], "effect": effect}))
                    .map_err(|e| format!("effect.apply({effect}) failed: {e}"))?;
                applied += 1;
                None
            }
            MacroOp::SetExpr { slot, path, expr } => {
                let lid = resolve_layer(&slots, slot)?;
                let _ = session
                    .execute("prop.setExpression", json!({"layer": lid, "path": path, "expression": expr}))
                    .map_err(|e| format!("prop.setExpression({path}) failed: {e}"))?;
                applied += 1;
                None
            }
            MacroOp::AddKeyAt { slot, path, offset_s, value_json } => {
                let lid = resolve_layer(&slots, slot)?;
                let value = parse_json(&value_json)?;
                let time = (base_time + offset_s).max(0.0);
                let _ = session
                    .execute("prop.addKey", json!({"layer": lid, "path": path, "time": time, "value": value}))
                    .map_err(|e| format!("prop.addKey({path}) failed: {e}"))?;
                applied += 1;
                None
            }
            MacroOp::RawExec { cmd, params_json } => {
                let params = parse_json(&params_json)?;
                let _ = session
                    .execute(&cmd, params)
                    .map_err(|e| format!("{cmd} failed: {e}"))?;
                applied += 1;
                None
            }
        };
        slots.push(created_id);
    }

    Ok(format!("Applied {applied} step(s) via Rhai (undoable with ↶)"))
}
