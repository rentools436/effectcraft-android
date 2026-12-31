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
#[path = "../../effectcraft/src/launch_guard.rs"]
mod launch_guard;
mod mcp_http;
mod mobile_presets;
mod touch_shell;
mod velato_bridge;

#[cfg(test)]
#[allow(dead_code)]
fn test_child_spawn_lock() {}

use std::fs::File;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

use android_activity::AndroidApp;
use effectcraft_ui_egui::EffectcraftApp;
use serde_json::json;

/// Fallback 2D texture limit when `/proc/meminfo` cannot be read.
const DEFAULT_MOBILE_MAX_TEX_DIM: u32 = 8192;
const LOW_RAM_THRESHOLD_MIB: u64 = 4500;
const LOW_RAM_MAX_TEX_DIM: u32 = 4096;

/// Android `ComponentCallbacks2` trim-memory thresholds.
const TRIM_MEMORY_RUNNING_LOW: i32 = 10;
const TRIM_MEMORY_RUNNING_CRITICAL: i32 = 15;
const TRIM_MEMORY_MODERATE: i32 = 60;
const TRIM_MEMORY_COMPLETE: i32 = 80;

const MAX_LOGCAT_BYTES: usize = 3900;
const MAX_EXTERNAL_LOG_BYTES: u64 = 4 * 1024 * 1024;

#[link(name = "log")]
unsafe extern "C" {
    fn __android_log_write(
        prio: std::ffi::c_int,
        tag: *const std::ffi::c_char,
        text: *const std::ffi::c_char,
    ) -> std::ffi::c_int;
}

#[link(name = "android")]
unsafe extern "C" {
    fn ANativeActivity_finish(activity: *mut std::ffi::c_void);
}

static PENDING_OPEN_DIRTY: AtomicBool = AtomicBool::new(false);
static PENDING_SAVE_DIRTY: AtomicBool = AtomicBool::new(false);
static TRIM_MEMORY_LEVEL: AtomicI32 = AtomicI32::new(0);
static LIFECYCLE_STATE: AtomicI32 = AtomicI32::new(0);
static CUTOUT_TOP_PX: AtomicI32 = AtomicI32::new(0);
static CUTOUT_BOTTOM_PX: AtomicI32 = AtomicI32::new(0);
static CUTOUT_LEFT_PX: AtomicI32 = AtomicI32::new(0);
static CUTOUT_RIGHT_PX: AtomicI32 = AtomicI32::new(0);
static EXTERNAL_LOG: OnceLock<Mutex<Option<(File, u64)>>> = OnceLock::new();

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

fn android_log_write(level: log::Level, target: &str, msg: &str) {
    let prio: std::ffi::c_int = match level {
        log::Level::Error => 6,
        log::Level::Warn => 5,
        log::Level::Info => 4,
        log::Level::Debug => 3,
        log::Level::Trace => 2,
    };
    let mut combined = format!("{target}: {msg}").replace('\0', " ");
    if combined.len() > MAX_LOGCAT_BYTES {
        combined.truncate(combined.floor_char_boundary(MAX_LOGCAT_BYTES));
    }
    if let Ok(c_msg) = std::ffi::CString::new(combined) {
        // SAFETY: `c"EffectCraft"` and `c_msg` are valid NUL-terminated C strings.
        unsafe {
            let _ = __android_log_write(prio, c"EffectCraft".as_ptr(), c_msg.as_ptr());
        }
    }
}

fn init_external_log(path: &Path) {
    let _ = EXTERNAL_LOG.get_or_init(|| {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(path)
            .ok();
        Mutex::new(file.map(|f| (f, 0)))
    });
}

// Never call `log::*!` inside this sink (it runs inside `Logger::log`).
fn android_log_sink(level: log::Level, target: &str, msg: &str) {
    android_log_write(level, target, msg);
    let Some(slot) = EXTERNAL_LOG.get() else {
        return;
    };
    let mut guard = slot.lock().unwrap_or_else(PoisonError::into_inner);
    let Some((file, written)) = guard.as_mut() else {
        return;
    };
    let line = format!("{level:<5} {target}: {msg}\n");
    let len = u64::try_from(line.len()).unwrap_or(u64::MAX);
    if written.saturating_add(len) > MAX_EXTERNAL_LOG_BYTES {
        let _ = file.write_all(b"--- external log reached 4 MiB cap ---\n");
        *guard = None;
        return;
    }
    if file.write_all(line.as_bytes()).is_err() {
        *guard = None;
        return;
    }
    *written = written.saturating_add(len);
}

fn format_panic_payload(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unknown panic payload".to_owned()
    }
}

fn append_crash_file(dir: &Path, report: &str) {
    let _ = std::fs::create_dir_all(dir);
    if let Ok(mut file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("crash-rust.log"))
    {
        let _ = file.write_all(report.as_bytes());
    }
}

fn write_crash_files(external_logs_dir: &Path, config_logs_dir: &Path, report: &str) {
    append_crash_file(external_logs_dir, report);
    append_crash_file(config_logs_dir, report);
}

fn install_panic_hook(external_logs_dir: PathBuf, config_logs_dir: PathBuf) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let payload = format_panic_payload(info.payload());
        let location = info
            .location()
            .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()))
            .unwrap_or_else(|| "<unknown>".to_owned());
        let bt = std::backtrace::Backtrace::force_capture();
        let report = format!(
            "EffectCraft Android Rust panic\nversion: {}\nlocation: {location}\npayload: {payload}\n\nbacktrace:\n{bt}\n",
            env!("CARGO_PKG_VERSION"),
        );
        android_log_write(log::Level::Error, "panic", &format!("{location}: {payload}"));
        write_crash_files(&external_logs_dir, &config_logs_dir, &report);
        previous(info);
    }));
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

fn configure_startup_env(
    files_dir: &Path,
    cache_dir: &Path,
    config_dir: &Path,
    saved_backend: Option<&str>,
    budgets: &MobileBudgets,
) {
    // SAFETY: Called once on the single startup thread before winit or worker threads spawn.
    unsafe {
        std::env::set_var("HOME", files_dir);
        std::env::set_var("TMPDIR", cache_dir);
        std::env::set_var("EFFECTCRAFT_CONFIG_DIR", config_dir);
        if std::env::var_os("WGPU_BACKEND").is_none_or(|v| v.is_empty())
            && let Some(backend) = saved_backend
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
    let external_dir = app
        .external_data_path()
        .unwrap_or_else(|| files_dir.clone());
    let config_dir = files_dir.join("config");
    let projects_dir = files_dir.join("projects");
    let imports_dir = files_dir.join("imports");
    let cache_dir = files_dir
        .parent()
        .map(|p| p.join("cache"))
        .unwrap_or_else(|| files_dir.join("cache"));
    let external_logs_dir = external_dir.join("Logs");
    let config_logs_dir = effectcraft_engine::logging::log_dir(Some(&config_dir));

    let _ = std::fs::create_dir_all(&config_dir);
    let _ = std::fs::create_dir_all(&projects_dir);
    let _ = std::fs::create_dir_all(&imports_dir);
    let _ = std::fs::create_dir_all(&cache_dir);
    let _ = std::fs::create_dir_all(&external_logs_dir);

    init_external_log(&external_logs_dir.join("effectcraft-android.log"));
    effectcraft_engine::logging::set_extra_sink(android_log_sink);
    effectcraft_engine::logging::install();
    install_panic_hook(external_logs_dir.clone(), config_logs_dir.clone());

    let budgets = compute_mobile_budgets(read_total_ram_mib());
    let saved_backend = std::fs::read_to_string(config_dir.join("graphics_backend.txt"))
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .filter(|s| matches!(s.as_str(), "vulkan" | "gl"));
    configure_startup_env(&files_dir, &cache_dir, &config_dir, saved_backend.as_deref(), &budgets);

    if let Err(e) = effectcraft_engine::logging::attach_session_log_with_header(
        &config_logs_dir,
        &format!("effectcraft-android {}\n", env!("CARGO_PKG_VERSION")),
    ) {
        log::warn!("effectcraft-android: session log unavailable: {e}");
    }

    let backend_override = std::env::var_os("WGPU_BACKEND").filter(|v| !v.is_empty());
    let launch = launch_guard::Launch::begin(Some(&config_dir), backend_override.is_some());
    let on_gl = launch.backends == Some(eframe::wgpu::Backends::GL);

    let startup_summary = format!(
        "effectcraft-android {}\narch={}\nram_mib={:?}\ngpu_upload_mb={}\ngpu_memcap_mb={}\nmax_tex_dim={}\nfiles={}\nexternal={}\nbackend_override={:?}\nlaunch_source={:?}\nlaunch_backends={:?}\n",
        env!("CARGO_PKG_VERSION"),
        std::env::consts::ARCH,
        budgets.total_ram_mib,
        budgets.gpu_upload_mb,
        budgets.gpu_memcap_mb,
        budgets.max_tex_dim,
        files_dir.display(),
        external_dir.display(),
        backend_override,
        launch.source,
        launch.backends,
    );
    let _ = std::fs::write(external_logs_dir.join("startup.log"), &startup_summary);

    log::info!(
        "starting effectcraft-android {} (ram_mib={:?}, gpu_upload_mb={}, gpu_memcap_mb={}, max_tex_dim={}, backend_source={:?}, files={})",
        env!("CARGO_PKG_VERSION"),
        budgets.total_ram_mib,
        budgets.gpu_upload_mb,
        budgets.gpu_memcap_mb,
        budgets.max_tex_dim,
        launch.source,
        files_dir.display(),
    );

    effectcraft_engine::text::fonts::scan_system_in_background();

    let activity_ptr = app.activity_as_ptr();
    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        run_android(app, config_dir.clone(), imports_dir, budgets.max_tex_dim, launch)
    }));
    match outcome {
        Ok(Ok(())) => log::info!("effectcraft-android: event loop exited normally"),
        Ok(Err(e)) => {
            if on_gl {
                launch_guard::opengl_failed(Some(&config_dir));
            }
            let msg = format!("effectcraft-android failed to run: {e}\n");
            log::error!("{msg}");
            write_crash_files(&external_logs_dir, &config_logs_dir, &msg);
        }
        Err(payload) => {
            let msg = format!(
                "effectcraft-android panicked: {}\n",
                format_panic_payload(&*payload),
            );
            android_log_write(log::Level::Error, "panic", &msg);
            write_crash_files(&external_logs_dir, &config_logs_dir, &msg);
        }
    }

    if !activity_ptr.is_null() {
        // SAFETY: `activity_ptr` came from `AndroidApp::activity_as_ptr()` and stays valid
        // until `android_main` returns to `android-activity`.
        unsafe {
            ANativeActivity_finish(activity_ptr);
        }
    }
}

fn wgpu_options(
    default_max_tex_dim: u32,
    backends: Option<eframe::wgpu::Backends>,
) -> eframe::WgpuConfiguration {
    use eframe::egui_wgpu::WgpuSetup;
    let mut config = eframe::WgpuConfiguration::default()
        .with_surface_config(eframe::SurfaceConfig::LOW_LATENCY);
    if let WgpuSetup::CreateNew(setup) = &mut config.wgpu_setup {
        // Keep Android restricted to a single backend so `create_surface` never touches
        // the same `ANativeWindow` for both Vulkan and EGL simultaneously.
        setup.instance_descriptor.backends = backends
            .or_else(eframe::wgpu::Backends::from_env)
            .unwrap_or(eframe::wgpu::Backends::VULKAN);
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

fn install_gpu_callbacks(
    cc: &eframe::CreationContext<'_>,
    gpu_failures: &effectcraft_ui_egui::gpu_failure::GpuFailureBridge,
) {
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
}

fn run_android(
    android_app: AndroidApp,
    config_dir: PathBuf,
    imports_dir: PathBuf,
    default_max_tex_dim: u32,
    mut launch: launch_guard::Launch,
) -> eframe::Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_title("EffectCraft"),
        android_app: Some(android_app),
        renderer: eframe::Renderer::Wgpu,
        wgpu_options: wgpu_options(default_max_tex_dim, launch.backends),
        ..Default::default()
    };

    eframe::run_native(
        "EffectCraft",
        options,
        Box::new(move |cc| {
            effectcraft_ui_egui::framework::install(&cc.egui_ctx)?;
            EffectcraftApp::install_ime_reset_hooks(&cc.egui_ctx);

            let gpu_failures = effectcraft_ui_egui::gpu_failure::GpuFailureBridge::new(&cc.egui_ctx);
            install_gpu_callbacks(cc, &gpu_failures);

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
            session.config = Some(Arc::new(effectcraft_engine::config::DirConfig::new(config_dir.clone())));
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
            // Collapse both desktop bars on phones so Comp 1 preview gets maximum room immediately.
            // Both remain 1 tap away inside the `Tools ▾` and `View ▾` containers.
            app.ui.show_menu_bar = false;
            app.ui.show_tools_bar = false;
            touch_shell::apply_mobile_spacing(&cc.egui_ctx);
            if let Some(note) = launch.notice.take()
                && app.ui.status.is_empty()
            {
                app.ui.status = note;
            }
            if let Some(r) = recovery {
                app.offer_recovery(r);
            }
            // In-app file browser works on Android without desktop rfd portals.
            app.hooks.import_browser = true;
            // Real-time AAudio preview playback via cpal (reusing desktop audio_out).
            app.hooks.audio_device = Some(Box::new(audio_out::open));
            app.hooks.audio_devices = Some(Box::new(audio_out::devices));

            let (ctrl_tx, ctrl_rx) = std::sync::mpsc::channel::<effectcraft_ui_egui::ControlRequest>();
            let bg_sync = Arc::new(Mutex::new(BgBridgeSync::new()));
            let ctrl_addr = start_internal_control_bridge(
                ctrl_tx,
                cc.egui_ctx.clone(),
                Arc::clone(&bg_sync),
            );
            app = app.with_control(ctrl_rx);
            if let Some(addr) = &ctrl_addr {
                log::info!("effectcraft-android: internal live control bridge ready at {addr}");
            }

            // Pick up any document staged by an incoming VIEW intent before the first frame.
            PENDING_OPEN_DIRTY.store(true, Ordering::Release);

            log::info!(
                "effectcraft-android: app created (workspace={}); awaiting first frame",
                app.ui.workspace
            );
            let files_dir = config_dir.parent().map(Path::to_path_buf).unwrap_or_else(|| config_dir.clone());
            Ok(Box::new(AndroidAppShell {
                app,
                imports_dir,
                launch,
                drawn: false,
                last_lifecycle: 0,
                last_cutout: (0, 0, 0, 0),
                bg_sync,
                touch_shell: touch_shell::TouchShellState::new(files_dir, config_dir, ctrl_addr),
            }))
        }),
    )
}

/// Keeps MCP tool calls instant (<10 ms) even when Android pauses `NativeActivity`'s render loop
/// (e.g. while the user switches to Chrome / Google Gemini). Foreground edits snapshot into `fg_json`
/// on pause; background edits run directly on `session` and sync right back into `app.session` on resume.
struct BgBridgeSync {
    session: effectcraft_engine::Session,
    fg_json: Option<String>,
    fg_rev: u64,
    applied_fg_rev: u64,
    bg_json: Option<String>,
    bg_dirty: bool,
}

impl BgBridgeSync {
    fn new() -> Self {
        Self {
            session: effectcraft_host::session(),
            fg_json: None,
            fg_rev: 0,
            applied_fg_rev: 0,
            bg_json: None,
            bg_dirty: false,
        }
    }

    fn pull_latest_fg(&mut self) {
        if self.fg_rev != self.applied_fg_rev
            && let Some(raw) = self.fg_json.as_deref()
            && let Ok(proj) = effectcraft_engine::project::Project::from_json_transfer(raw)
        {
            self.session.project = Arc::new(proj);
            self.session.revision = self.session.revision.wrapping_add(1);
            self.applied_fg_rev = self.fg_rev;
        }
    }

    fn execute_bg(&mut self, method: &str, params: &serde_json::Value) -> serde_json::Value {
        self.pull_latest_fg();
        match method {
            "engine.commands" => {
                let args = json!({
                    "filter": params.get("filter"),
                    "enabledOnly": params.get("enabledOnly"),
                });
                match self.session.execute("command.list", args) {
                    Ok(v) => json!({"ok": true, "result": v}),
                    Err(e) => json!({"ok": false, "error": e.to_string()}),
                }
            }
            "engine.execute" | "ui.menu.invoke" => {
                let id = params
                    .get("command")
                    .or_else(|| params.get("id"))
                    .and_then(serde_json::Value::as_str);
                let Some(id) = id else {
                    return json!({"ok": false, "error": "missing `command`"});
                };
                let args = params
                    .get("params")
                    .cloned()
                    .filter(|v| !v.is_null())
                    .unwrap_or_else(|| json!({}));
                let rev_before = self.session.revision;
                match self.session.execute(id, args) {
                    Ok(v) => {
                        if self.session.revision != rev_before {
                            self.bg_json = Some(self.session.project.to_json_compact());
                            self.bg_dirty = true;
                        }
                        json!({"ok": true, "result": v})
                    }
                    Err(e) => json!({"ok": false, "error": e.to_string()}),
                }
            }
            "ui.inspect" => {
                let active_comp = self.session.active_comp_id().map(|c| c.0);
                let selected: Vec<u64> = self
                    .session
                    .state
                    .selected_layers
                    .iter()
                    .map(|l| l.0)
                    .collect();
                json!({
                    "ok": true,
                    "result": {
                        "backgroundMode": true,
                        "activeComp": active_comp,
                        "selectedLayers": selected,
                        "revision": self.session.revision,
                    }
                })
            }
            "ui.menu.list" | "ui.elements" => json!({"ok": true, "result": []}),
            other => json!({
                "ok": false,
                "error": format!("`{other}` requires EffectCraft in foreground; all 771 engine commands (`execute_command` / `command_run` / `run_script`) work instantly in background")
            }),
        }
    }
}

/// Internal loopback-only JSON-lines control listener wired directly into `EffectcraftApp::with_control`.
/// Executes live on the UI thread when EffectCraft is foreground, and falls back instantly (<10 ms)
/// to `BgBridgeSync` whenever Android pauses the `NativeActivity` render loop.
fn start_internal_control_bridge(
    tx: std::sync::mpsc::Sender<effectcraft_ui_egui::ControlRequest>,
    ctx: egui::Context,
    bg_sync: Arc<Mutex<BgBridgeSync>>,
) -> Option<String> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).ok()?;
    let addr = listener.local_addr().ok()?.to_string();
    let _ = std::thread::Builder::new()
        .name("ec-ctrl-bridge".into())
        .spawn(move || {
            for stream in listener.incoming().flatten() {
                let tx = tx.clone();
                let ctx = ctx.clone();
                let bg = Arc::clone(&bg_sync);
                let _ = std::thread::Builder::new()
                    .name("ec-ctrl-conn".into())
                    .spawn(move || serve_internal_control(stream, &tx, &ctx, &bg));
            }
        });
    Some(addr)
}

fn serve_internal_control(
    mut stream: std::net::TcpStream,
    tx: &std::sync::mpsc::Sender<effectcraft_ui_egui::ControlRequest>,
    ctx: &egui::Context,
    bg_sync: &Mutex<BgBridgeSync>,
) {
    use std::io::{BufRead, BufReader};
    let Ok(read_stream) = stream.try_clone() else { return };
    let mut reader = BufReader::new(read_stream);
    let mut line = String::new();
    while let Ok(n) = reader.read_line(&mut line) {
        if n == 0 {
            break;
        }
        let msg: serde_json::Value = match serde_json::from_str(line.trim()) {
            Ok(v) => v,
            Err(e) => {
                let _ = writeln!(stream, "{}", json!({"ok": false, "error": format!("bad json: {e}")}));
                line.clear();
                continue;
            }
        };
        line.clear();
        let method = msg.get("method").and_then(serde_json::Value::as_str).unwrap_or("").to_owned();
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        // When Android pauses the UI thread (state == 1), skip waiting completely and answer in <10 ms.
        let reply = if LIFECYCLE_STATE.load(Ordering::Acquire) != 0 {
            bg_sync
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .execute_bg(&method, &params)
        } else {
            let (req, rx) = effectcraft_ui_egui::ControlRequest::new(method.clone(), params.clone());
            let abandoned = req.abandoned.clone();
            if tx.send(req).is_err() {
                break;
            }
            ctx.request_repaint();
            match rx.recv_timeout(std::time::Duration::from_millis(2000)) {
                Ok(v) => v,
                Err(_) => {
                    abandoned.store(true, Ordering::SeqCst);
                    bg_sync
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .execute_bg(&method, &params)
                }
            }
        };
        if writeln!(stream, "{reply}").is_err() || stream.flush().is_err() {
            break;
        }
    }
}

struct AndroidAppShell {
    app: EffectcraftApp,
    imports_dir: PathBuf,
    launch: launch_guard::Launch,
    drawn: bool,
    last_lifecycle: i32,
    last_cutout: (i32, i32, i32, i32),
    bg_sync: Arc<Mutex<BgBridgeSync>>,
    touch_shell: touch_shell::TouchShellState,
}

impl AndroidAppShell {
    fn drain_pending_files(&mut self) {
        if PENDING_OPEN_DIRTY.swap(false, Ordering::AcqRel)
            && let Some(raw) = take_signal_file(&self.imports_dir.join(".pending_open"))
        {
            let mut media_paths = Vec::new();
            for line in raw.lines().map(str::trim).filter(|s| !s.is_empty()) {
                let lower = line.to_ascii_lowercase();
                if lower.ends_with(".ecproj") {
                    match self.app.session.execute("file.open", json!({"path": line})) {
                        Ok(_) => log::info!("effectcraft-android: opened project: {line}"),
                        Err(e) => {
                            log::warn!("effectcraft-android: failed to open {line}: {e}");
                            self.app.ui.status = e.to_string();
                        }
                    }
                    continue;
                }
                if lower.ends_with(".json") {
                    match velato_bridge::validate_lottie_file(Path::new(line)) {
                        Ok(summary) => {
                            let info = format!("Velato validated Lottie • {}", summary.format_short());
                            log::info!("effectcraft-android: {info}");
                            self.touch_shell.set_ok(info);
                        }
                        Err(err) => {
                            log::warn!("effectcraft-android: {err}");
                            self.touch_shell.set_err(err);
                        }
                    }
                }
                media_paths.push(line.to_owned());
            }
            if !media_paths.is_empty() {
                let count = media_paths.len();
                match self.app.session.execute("file.import", json!({"paths": media_paths})) {
                    Ok(_) => {
                        let msg = format!("Imported {count} item(s) into Project");
                        log::info!("effectcraft-android: {msg}");
                        self.touch_shell.set_ok(msg);
                        self.app.ui.status = self.touch_shell.feedback.clone();
                    }
                    Err(e) => {
                        log::warn!("effectcraft-android: failed to import media: {e}");
                        self.touch_shell.set_err(format!("Import failed: {e}"));
                        self.app.ui.status = self.touch_shell.feedback.clone();
                    }
                }
            }
        }

        if PENDING_SAVE_DIRTY.swap(false, Ordering::AcqRel)
            && let Some(uri) = take_signal_file(&self.imports_dir.join(".pending_save_uri"))
        {
            log::info!("effectcraft-android: SAF destination selected: {uri}");
            self.app.ui.status = format!("Save destination selected: {uri}");
        }
    }

    fn drain_platform_signals(&mut self) {
        self.drain_pending_files();

        let trim = TRIM_MEMORY_LEVEL.swap(0, Ordering::AcqRel);
        // Ignore TRIM_MEMORY_UI_HIDDEN (20) and TRIM_MEMORY_BACKGROUND (40) sent on normal app switches.
        let purge_what = if trim == TRIM_MEMORY_RUNNING_CRITICAL || trim >= TRIM_MEMORY_COMPLETE {
            Some("all")
        } else if trim == TRIM_MEMORY_RUNNING_LOW || trim == TRIM_MEMORY_MODERATE {
            Some("memory")
        } else {
            None
        };
        if let Some(what) = purge_what {
            log::warn!("effectcraft-android: onTrimMemory({trim}) -> edit.purge({what})");
            if let Err(e) = self.app.session.execute("edit.purge", json!({"what": what})) {
                log::warn!("effectcraft-android: purge failed: {e}");
            }
        }

        // Apply any edits made by Gemini/Claude while EffectCraft was paused in background.
        let pending_bg_proj = {
            let mut sync = self.bg_sync.lock().unwrap_or_else(PoisonError::into_inner);
            if sync.bg_dirty {
                sync.bg_dirty = false;
                sync.bg_json.take()
            } else {
                None
            }
        };
        if let Some(raw) = pending_bg_proj
            && let Ok(proj) = effectcraft_engine::project::Project::from_json_transfer(&raw)
        {
            self.app.session.project = Arc::new(proj);
            self.app.session.revision = self.app.session.revision.wrapping_add(1);
            log::info!("effectcraft-android: synced background MCP edits into live canvas");
        }

        let state = LIFECYCLE_STATE.load(Ordering::Acquire);
        if state != self.last_lifecycle {
            self.last_lifecycle = state;
            log::info!("effectcraft-android: lifecycle state={state}");
            if state == 1 {
                let snap = self.app.session.project.to_json_compact();
                {
                    let mut sync = self.bg_sync.lock().unwrap_or_else(PoisonError::into_inner);
                    sync.fg_json = Some(snap);
                    sync.fg_rev = sync.fg_rev.wrapping_add(1);
                }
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
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {
        self.app.raw_input_hook(ctx, raw_input);
    }

    fn logic(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        self.drain_platform_signals();
        self.app.tick(ctx, frame);
        self.app.finish_ime_logic(ctx);
        self.app.close_path(ctx);
    }

    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut eframe::Frame) {
        let ppp = ui.ctx().pixels_per_point().max(1.0);
        let (top, bottom, left, right) = self.last_cutout;
        let mut render_shell = |ui: &mut egui::Ui, shell: &mut AndroidAppShell| {
            let full = ui.max_rect();
            let open = shell.touch_shell.open != touch_shell::Container::None;
            let (app_rect, container_rect, bar_rect) = touch_shell::split_rects(full, open);
            let viewer_region = egui::Rect::from_min_max(
                app_rect.min,
                egui::pos2(app_rect.max.x, app_rect.min.y + app_rect.height() * 0.62),
            );
            touch_shell::handle_pinch_zoom(ui.ctx(), &mut shell.app, viewer_region);

            let mut app_ui = ui.new_child(egui::UiBuilder::new().max_rect(app_rect));
            app_ui.shrink_clip_rect(app_rect);
            shell.app.ui(&mut app_ui, frame);

            if let Some(cr) = container_rect {
                touch_shell::draw_container(ui, cr, &shell.imports_dir, &mut shell.app, &mut shell.touch_shell);
            }
            touch_shell::draw_bottom_bar(ui, bar_rect, &shell.imports_dir, &mut shell.app, &mut shell.touch_shell);
        };

        if top > 0 || bottom > 0 || left > 0 || right > 0 {
            let margin = egui::Margin {
                left: (left as f32 / ppp).round().clamp(0.0, 96.0) as i8,
                right: (right as f32 / ppp).round().clamp(0.0, 96.0) as i8,
                top: (top as f32 / ppp).round().clamp(0.0, 96.0) as i8,
                bottom: (bottom as f32 / ppp).round().clamp(0.0, 96.0) as i8,
            };
            egui::Frame::NONE.inner_margin(margin).show(ui, |ui| render_shell(ui, self));
        } else {
            render_shell(ui, self);
        }
        if !self.drawn {
            self.drawn = true;
            touch_shell::apply_mobile_spacing(ui.ctx());
            log::info!("effectcraft-android: first frame drawn");
        }
        if let Some(left) = self.launch.frame_drawn() {
            ui.ctx().request_repaint_after(left);
        }
    }

    fn on_exit(&mut self) {
        self.launch.exited();
        self.app.on_exit();
        log::info!("effectcraft-android: exiting cleanly");
    }
}
