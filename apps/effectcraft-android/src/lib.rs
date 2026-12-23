//! Native Android entry point (`cdylib`) for EffectCraft.
//!
//! Packaged directly into a signed APK via `tools/android/build-apk.sh` (no Gradle required).
//! Uses `android-activity`'s `native-activity` backend hosted by `EffectCraftActivity`,
//! routing rendering through `eframe` + `wgpu` (Vulkan with GLES 3.0 fallback).
//!
//! Cross-language signaling follows the primitive-only JNI pattern observed in shipping
//! Rust+wgpu Android APKs (verified via REA `inspect-native-exports`): Java writes SAF
//! paths atomically under `filesDir/imports/` and invokes zero-allocation primitive JNI
//! exports here, avoiding any version-coupled `jni` crate API or raw UTF-8 pointer juggling.

#![cfg(target_os = "android")]

#[path = "../../effectcraft/src/audio_out.rs"]
mod audio_out;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

use android_activity::AndroidApp;
use effectcraft_ui_egui::EffectcraftApp;
use serde_json::json;
use winit::platform::android::EventLoopBuilderExtAndroid;

/// Fallback 2D texture limit when `/proc/meminfo` cannot be read.
const DEFAULT_MOBILE_MAX_TEX_DIM: u32 = 8192;
const LOW_RAM_THRESHOLD_MIB: u64 = 4500;
const LOW_RAM_MAX_TEX_DIM: u32 = 4096;

/// Android `ComponentCallbacks2` trim-memory thresholds.
const TRIM_MEMORY_RUNNING_LOW: i32 = 10;
const TRIM_MEMORY_RUNNING_CRITICAL: i32 = 15;

static PENDING_OPEN_DIRTY: AtomicBool = AtomicBool::new(false);
static PENDING_SAVE_DIRTY: AtomicBool = AtomicBool::new(false);
static TRIM_MEMORY_LEVEL: AtomicI32 = AtomicI32::new(0);
static LIFECYCLE_STATE: AtomicI32 = AtomicI32::new(0);
static CUTOUT_TOP_PX: AtomicI32 = AtomicI32::new(0);
static CUTOUT_BOTTOM_PX: AtomicI32 = AtomicI32::new(0);
static CUTOUT_LEFT_PX: AtomicI32 = AtomicI32::new(0);
static CUTOUT_RIGHT_PX: AtomicI32 = AtomicI32::new(0);

#[unsafe(no_mangle)]
pub extern "C" fn Java_ai_storyteller_effectcraft_android_EffectCraftActivity_nativePendingOpenDirty(
    _env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
) {
    PENDING_OPEN_DIRTY.store(true, Ordering::Release);
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_ai_storyteller_effectcraft_android_EffectCraftActivity_nativePendingSaveDirty(
    _env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
) {
    PENDING_SAVE_DIRTY.store(true, Ordering::Release);
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_ai_storyteller_effectcraft_android_EffectCraftActivity_nativeOnTrimMemory(
    _env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
    level: i32,
) {
    TRIM_MEMORY_LEVEL.fetch_max(level, Ordering::AcqRel);
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_ai_storyteller_effectcraft_android_EffectCraftActivity_nativeDisplayCutoutInsets(
    _env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
    top: i32,
    bottom: i32,
    left: i32,
    right: i32,
) {
    CUTOUT_TOP_PX.store(top.max(0), Ordering::Relaxed);
    CUTOUT_BOTTOM_PX.store(bottom.max(0), Ordering::Relaxed);
    CUTOUT_LEFT_PX.store(left.max(0), Ordering::Relaxed);
    CUTOUT_RIGHT_PX.store(right.max(0), Ordering::Relaxed);
}

#[unsafe(no_mangle)]
pub extern "C" fn Java_ai_storyteller_effectcraft_android_EffectCraftActivity_nativeOnLifecycle(
    _env: *mut std::ffi::c_void,
    _class: *mut std::ffi::c_void,
    state: i32,
) {
    LIFECYCLE_STATE.store(state, Ordering::Release);
}

struct MobileBudgets {
    total_ram_mib: Option<u64>,
    gpu_upload_mb: u64,
    gpu_memcap_mb: u64,
    max_tex_dim: u32,
}

fn read_total_ram_mib() -> Option<u64> {
    let meminfo = std::fs::read_to_string("/proc/meminfo").ok()?;
    let line = meminfo.lines().find(|l| l.starts_with("MemTotal:"))?;
    let kib: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kib / 1024)
}

fn compute_mobile_budgets(total_ram_mib: Option<u64>) -> MobileBudgets {
    match total_ram_mib {
        Some(ram) => MobileBudgets {
            total_ram_mib: Some(ram),
            // 10% of UMA RAM clamped to [128, 512] MiB (desktop default is 1536 MiB).
            gpu_upload_mb: (ram / 10).clamp(128, 512),
            // 22% of UMA RAM clamped to [384, 1536] MiB (desktop default is 2048 MiB).
            gpu_memcap_mb: (ram.saturating_mul(22) / 100).clamp(384, 1536),
            max_tex_dim: if ram < LOW_RAM_THRESHOLD_MIB {
                LOW_RAM_MAX_TEX_DIM
            } else {
                DEFAULT_MOBILE_MAX_TEX_DIM
            },
        },
        None => MobileBudgets {
            total_ram_mib: None,
            gpu_upload_mb: 256,
            gpu_memcap_mb: 768,
            max_tex_dim: DEFAULT_MOBILE_MAX_TEX_DIM,
        },
    }
}

fn take_signal_file(path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let _ = std::fs::remove_file(path);
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

#[unsafe(no_mangle)]
pub fn android_main(app: AndroidApp) {
    let files_dir = app
        .internal_data_path()
        .unwrap_or_else(|| PathBuf::from("/data/local/tmp/effectcraft"));
    let config_dir = files_dir.join("config");
    let projects_dir = files_dir.join("projects");
    let imports_dir = files_dir.join("imports");
    let cache_dir = files_dir
        .parent()
        .map(|p| p.join("cache"))
        .unwrap_or_else(|| files_dir.join("cache"));

    let _ = std::fs::create_dir_all(&config_dir);
    let _ = std::fs::create_dir_all(&projects_dir);
    let _ = std::fs::create_dir_all(&imports_dir);
    let _ = std::fs::create_dir_all(&cache_dir);

    let budgets = compute_mobile_budgets(read_total_ram_mib());
    let saved_backend = std::fs::read_to_string(config_dir.join("graphics_backend.txt"))
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| matches!(s.as_str(), "vulkan" | "gl"));

    // SAFETY: Called once on the single startup thread before winit or worker threads spawn.
    unsafe {
        std::env::set_var("HOME", &files_dir);
        std::env::set_var("TMPDIR", &cache_dir);
        std::env::set_var("EFFECTCRAFT_CONFIG_DIR", &config_dir);
        if std::env::var_os("WGPU_BACKEND").is_none()
            && let Some(backend) = saved_backend.as_deref()
        {
            std::env::set_var("WGPU_BACKEND", backend);
        }
        if std::env::var_os("EFFECTCRAFT_FONT_DIRS").is_none() {
            std::env::set_var("EFFECTCRAFT_FONT_DIRS", "/system/fonts");
        }
        if std::env::var_os("EFFECTCRAFT_GPU_UPLOAD_MB").is_none() {
            std::env::set_var("EFFECTCRAFT_GPU_UPLOAD_MB", budgets.gpu_upload_mb.to_string());
        }
        if std::env::var_os("EFFECTCRAFT_GPU_MEMCAP_MB").is_none() {
            std::env::set_var("EFFECTCRAFT_GPU_MEMCAP_MB", budgets.gpu_memcap_mb.to_string());
        }
        if std::env::var_os("EFFECTCRAFT_MAX_TEX_DIM").is_none() {
            std::env::set_var("EFFECTCRAFT_MAX_TEX_DIM", budgets.max_tex_dim.to_string());
        }
    }

    if let Err(e) = effectcraft_engine::logging::attach_session_log_with_header(
        &effectcraft_engine::logging::log_dir(Some(&config_dir)),
        &format!("effectcraft-android {}\n", env!("CARGO_PKG_VERSION")),
    ) {
        eprintln!("effectcraft-android: session log unavailable: {e}");
    }

    log::info!(
        "starting effectcraft-android {} (ram_mib={:?}, gpu_upload_mb={}, gpu_memcap_mb={}, max_tex_dim={}, files={})",
        env!("CARGO_PKG_VERSION"),
        budgets.total_ram_mib,
        budgets.gpu_upload_mb,
        budgets.gpu_memcap_mb,
        budgets.max_tex_dim,
        files_dir.display(),
    );

    if let Err(e) = run_android(app, config_dir, imports_dir, budgets.max_tex_dim) {
        log::error!("effectcraft-android failed to run: {e}");
    }
}

fn wgpu_options(default_max_tex_dim: u32) -> eframe::WgpuConfiguration {
    use eframe::egui_wgpu::WgpuSetup;
    let mut config = eframe::WgpuConfiguration::default()
        .with_surface_config(eframe::SurfaceConfig::LOW_LATENCY);
    if let WgpuSetup::CreateNew(setup) = &mut config.wgpu_setup {
        // Match desktop: disable indirect call validation shader that can break mobile drivers.
        setup.instance_descriptor.flags = setup
            .instance_descriptor
            .flags
            .difference(eframe::wgpu::InstanceFlags::VALIDATION_INDIRECT_CALL)
            .with_env();
        setup.device_descriptor = Arc::new(move |adapter| {
            let max_dim = std::env::var("EFFECTCRAFT_MAX_TEX_DIM")
                .ok()
                .and_then(|v| v.parse::<u32>().ok())
                .filter(|&v| v >= 2048)
                .unwrap_or(default_max_tex_dim);
            let adapter_limits = adapter.limits();
            eframe::wgpu::DeviceDescriptor {
                label: Some("EffectCraft Android device"),
                required_limits: eframe::wgpu::Limits {
                    max_texture_dimension_2d: adapter_limits.max_texture_dimension_2d.min(max_dim),
                    ..adapter_limits
                },
                memory_hints: eframe::wgpu::MemoryHints::MemoryUsage,
                ..Default::default()
            }
        });
    }
    config
}

fn run_android(
    android_app: AndroidApp,
    config_dir: PathBuf,
    imports_dir: PathBuf,
    default_max_tex_dim: u32,
) -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_title("EffectCraft"),
        event_loop_builder: Some(Box::new(move |builder| {
            builder.with_android_app(android_app);
        })),
        wgpu_options: wgpu_options(default_max_tex_dim),
        ..Default::default()
    };

    eframe::run_native(
        "EffectCraft",
        options,
        Box::new(move |cc| {
            effectcraft_ui_egui::framework::install(&cc.egui_ctx)?;
            EffectcraftApp::install_ime_reset_hooks(&cc.egui_ctx);

            let gpu_failures = effectcraft_ui_egui::gpu_failure::GpuFailureBridge::new(&cc.egui_ctx);
            if let Some(rs) = &cc.wgpu_render_state {
                log::info!("android GPU adapter: {:?}", rs.adapter.get_info());
                let errors = gpu_failures.clone();
                rs.device.on_uncaptured_error(Arc::new(move |error| {
                    let message = format!("uncaptured GPU error: {error}");
                    if errors.report(&message, false) {
                        log::error!("{message}");
                    }
                }));
                let lost = gpu_failures.clone();
                rs.device.set_device_lost_callback(move |reason, message| {
                    lost.report(&format!("GPU device lost ({reason:?}): {message}"), true);
                });
            } else {
                log::warn!("effectcraft-android: no wgpu render state; falling back to CPU rendering");
            }

            let mut session = effectcraft_host::session();
            session.check_footage_on_open = true;
            session.autosave.background = true;

            let plugins = config_dir.join(effectcraft_engine::commands::PLUGINS_DIR);
            if plugins.is_dir() {
                let _ = session.execute(
                    "effect.plugins.load",
                    json!({"folder": plugins.to_string_lossy()}),
                );
                if let Err(e) = session.execute("library.loadInstalled", json!({})) {
                    log::warn!("plug-in library: {e}");
                }
            }
            session.config = Some(Arc::new(effectcraft_engine::config::DirConfig::new(config_dir)));
            session.load_settings();

            let recovery = session.begin_recovery();
            let mut app = EffectcraftApp::new(session);
            app.set_startup_update_check(false);
            app.set_gpu_failure_bridge(gpu_failures);

            // Default to the compact full-width Mobile workspace on first launch.
            if !app.ui.saved_workspaces.contains_key(&app.ui.workspace) && app.ui.workspace == "Default" {
                app.set_workspace("Mobile");
            }

            app.ui.start_screen = true;
            if let Some(r) = recovery {
                app.offer_recovery(r);
            }
            // In-app file browser works on Android without desktop rfd portals.
            app.hooks.import_browser = true;
            // Real-time AAudio preview playback via cpal (reusing desktop audio_out).
            app.hooks.audio_device = Some(Box::new(audio_out::open));
            app.hooks.audio_devices = Some(Box::new(audio_out::devices));

            // Pick up any document staged by an incoming VIEW intent before the first frame.
            PENDING_OPEN_DIRTY.store(true, Ordering::Release);

            log::info!(
                "effectcraft-android: app created (workspace={}); awaiting first frame",
                app.ui.workspace
            );
            Ok(Box::new(AndroidAppShell {
                app,
                imports_dir,
                drawn: false,
                last_lifecycle: 0,
                last_cutout: (0, 0, 0, 0),
            }))
        }),
    )
}

struct AndroidAppShell {
    app: EffectcraftApp,
    imports_dir: PathBuf,
    drawn: bool,
    last_lifecycle: i32,
    last_cutout: (i32, i32, i32, i32),
}

impl AndroidAppShell {
    fn drain_platform_signals(&mut self) {
        if PENDING_OPEN_DIRTY.swap(false, Ordering::AcqRel)
            && let Some(path) = take_signal_file(&self.imports_dir.join(".pending_open"))
        {
            let lower = path.to_ascii_lowercase();
            let res = if lower.ends_with(".ecproj") {
                self.app.session.execute("file.open", json!({"path": path}))
            } else {
                self.app.session.execute("file.import", json!({"paths": [path]}))
            };
            match res {
                Ok(_) => log::info!("effectcraft-android: opened/imported staged file: {path}"),
                Err(e) => {
                    log::warn!("effectcraft-android: failed to open/import {path}: {e}");
                    self.app.ui.status = e.to_string();
                }
            }
        }

        if PENDING_SAVE_DIRTY.swap(false, Ordering::AcqRel)
            && let Some(uri) = take_signal_file(&self.imports_dir.join(".pending_save_uri"))
        {
            log::info!("effectcraft-android: SAF destination selected: {uri}");
            self.app.ui.status = format!("Save destination selected: {uri}");
        }

        let trim = TRIM_MEMORY_LEVEL.swap(0, Ordering::AcqRel);
        if trim >= TRIM_MEMORY_RUNNING_LOW {
            let what = if trim >= TRIM_MEMORY_RUNNING_CRITICAL { "all" } else { "memory" };
            log::warn!("effectcraft-android: onTrimMemory({trim}) -> edit.purge({what})");
            if let Err(e) = self.app.session.execute("edit.purge", json!({"what": what})) {
                log::warn!("effectcraft-android: purge failed: {e}");
            }
        }

        let state = LIFECYCLE_STATE.load(Ordering::Acquire);
        if state != self.last_lifecycle {
            self.last_lifecycle = state;
            log::info!("effectcraft-android: lifecycle state={state}");
            if state == 1 {
                let _ = self.app.session.execute("edit.purge", json!({"what": "memory"}));
            }
        }

        let cutout = (
            CUTOUT_TOP_PX.load(Ordering::Relaxed),
            CUTOUT_BOTTOM_PX.load(Ordering::Relaxed),
            CUTOUT_LEFT_PX.load(Ordering::Relaxed),
            CUTOUT_RIGHT_PX.load(Ordering::Relaxed),
        );
        if cutout != self.last_cutout {
            self.last_cutout = cutout;
            log::info!(
                "effectcraft-android: cutout insets px (top={}, bottom={}, left={}, right={})",
                cutout.0,
                cutout.1,
                cutout.2,
                cutout.3
            );
        }
    }
}

impl eframe::App for AndroidAppShell {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.drain_platform_signals();
        self.app.tick(ctx, frame);
        self.app.finish_ime_logic(ctx);
        self.app.close_path(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ppp = ui.ctx().pixels_per_point().max(1.0);
        let (top, bottom, left, right) = self.last_cutout;
        if top > 0 || bottom > 0 || left > 0 || right > 0 {
            let margin = egui::Margin {
                left: (left as f32 / ppp).round().clamp(0.0, 96.0) as i8,
                right: (right as f32 / ppp).round().clamp(0.0, 96.0) as i8,
                top: (top as f32 / ppp).round().clamp(0.0, 96.0) as i8,
                bottom: (bottom as f32 / ppp).round().clamp(0.0, 96.0) as i8,
            };
            egui::Frame::NONE.inner_margin(margin).show(ui, |ui| {
                self.app.ui(ui, frame);
            });
        } else {
            self.app.ui(ui, frame);
        }
        if !self.drawn {
            self.drawn = true;
            log::info!("effectcraft-android: first frame drawn");
        }
    }

    fn on_exit(&mut self) {
        log::info!("effectcraft-android: exiting cleanly");
    }
}
