mod native_apps;
mod share_image;
mod shortcut_recording;
mod try_run;
mod update_backup;

use selara_core::app_server;
use selara_core::codex_cli::{self, CodexLoginStatus};
use selara_core::commands::{
    merge_commands, parse_command_pack, render_command_pack, MergeMode, MergeReport,
};
use selara_core::config::{serve_pidfile, ApiKeySource, AppConfig, ProviderAuth};
use selara_core::history::{self, HistoryEntry};
use selara_core::providers::{list_provider_models, ProviderKind};
use selara_core::secrets;
use selara_core::usage::{self, UsageSummary};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};
use tauri::{
    menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu},
    tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent},
    AppHandle, Emitter, Manager, RunEvent, Runtime, WindowEvent, Wry,
};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt as _};
use tauri_plugin_dialog::DialogExt;
use tauri_plugin_shell::process::{CommandChild, CommandEvent, TerminatedPayload};
use tauri_plugin_shell::ShellExt;
use tauri_plugin_updater::{Update, UpdaterExt};

static APP_OPERATION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
static MAINTENANCE: AtomicBool = AtomicBool::new(false);
struct LoginState {
    active: bool,
    cancelled: bool,
}
static LOGIN: Mutex<LoginState> = Mutex::new(LoginState {
    active: false,
    cancelled: false,
});
struct LoginAttempt;
impl Drop for LoginAttempt {
    fn drop(&mut self) {
        lock(&LOGIN).active = false;
    }
}
struct Maintenance;
impl Maintenance {
    fn begin() -> Self {
        MAINTENANCE.store(true, Ordering::SeqCst);
        Self
    }
}
impl Drop for Maintenance {
    fn drop(&mut self) {
        MAINTENANCE.store(false, Ordering::SeqCst);
        // It can begin and end between two polls; make the next one publish.
        TRAY_DIRTY.store(true, Ordering::SeqCst);
    }
}
static TRAY_DIRTY: AtomicBool = AtomicBool::new(false);

// Stays on the main thread so its reply cannot overtake a later write.
#[tauri::command]
fn get_config() -> Result<AppConfig, String> {
    let path = AppConfig::default_path();
    AppConfig::load_or_init(&path).map_err(|e| e.to_string())
}

#[tauri::command]
fn save_config(app: AppHandle, config: AppConfig) -> Result<(), String> {
    let path = AppConfig::default_path();
    AppConfig::update(&path, move |current| {
        *current = config;
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    refresh_command_menu(&app);
    Ok(())
}

/// Save one Settings tab without touching the others. The file is re-read
/// first so a change made elsewhere (for example the Limits page inside
/// `selara serve`) survives, and the merged config is returned so the UI can
/// refresh its copy.
#[tauri::command]
fn save_config_section(
    app: AppHandle,
    section: String,
    value: serde_json::Value,
) -> Result<AppConfig, String> {
    let path = AppConfig::default_path();
    let cfg = AppConfig::update(&path, move |cfg| cfg.apply_section(&section, value))
        .map_err(|e| e.to_string())?;
    refresh_command_menu(&app);
    Ok(cfg)
}

/// Where the current provider's key comes from (env, keychain, config, none).
/// The keychain can wait on a prompt, so this runs on the blocking pool and
/// not on the main thread or an async worker.
#[tauri::command]
async fn api_key_source() -> Result<ApiKeySource, String> {
    tauri::async_runtime::spawn_blocking(|| {
        let cfg = AppConfig::load_or_init(&AppConfig::default_path()).map_err(|e| e.to_string())?;
        Ok(cfg.api_key_source())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Store a key in the OS keychain for `kind` and drop any plaintext copy from
/// config.toml so the keychain entry is what `serve` and the CLI use.
#[tauri::command]
fn store_api_key(
    app: AppHandle,
    kind: ProviderKind,
    api_key: String,
) -> Result<ApiKeySource, String> {
    secrets::keychain_set(kind, &api_key).map_err(|e| e.to_string())?;
    let path = AppConfig::default_path();
    let cfg = AppConfig::update(&path, move |cfg| {
        cfg.clear_plaintext_keys(kind);
        Ok(())
    })
    .map_err(|e| e.to_string())?;
    refresh_command_menu(&app);
    Ok(cfg.api_key_source())
}

#[tauri::command]
fn clear_api_key(kind: ProviderKind) -> Result<ApiKeySource, String> {
    secrets::keychain_delete(kind).map_err(|e| e.to_string())?;
    let cfg = AppConfig::load_or_init(&AppConfig::default_path()).map_err(|e| e.to_string())?;
    Ok(cfg.api_key_source())
}

/// Inspect only the CLI runtime; a version check does not prove account access.
#[tauri::command]
async fn cli_provider_status(
    kind: ProviderKind,
    binary: Option<std::path::PathBuf>,
    check_updates: Option<bool>,
) -> Result<selara_core::cli_provider::CliStatus, String> {
    if !kind.is_cli() {
        return Err("This connection does not use an external CLI.".into());
    }
    let mut status = selara_core::cli_provider::inspect(kind, binary)
        .await
        .map_err(|e| e.to_string())?;
    if let (Some(true), Some(version)) = (check_updates, &status.version) {
        if let Some(latest) = selara_core::cli_provider::available_update(kind, version).await {
            status.message = format!("Update available ({latest}). Update your CLI to see newly supported models, then refresh.");
        }
    }
    Ok(status)
}

/// Save every command as a TOML pack via a save dialog. Returns the path, or
/// `None` when the dialog was cancelled. Runs off the main thread because the
/// blocking dialog must not be shown from it.
#[tauri::command]
async fn export_commands(app: tauri::AppHandle) -> Result<Option<String>, String> {
    let cfg = AppConfig::load_or_init(&AppConfig::default_path()).map_err(|e| e.to_string())?;
    let text = render_command_pack(&cfg.commands).map_err(|e| e.to_string())?;
    tauri::async_runtime::spawn_blocking(move || {
        let Some(picked) = app
            .dialog()
            .file()
            .set_title("Export Selara commands")
            .set_file_name("selara-commands.toml")
            .add_filter("Command pack", &["toml", "json"])
            .blocking_save_file()
        else {
            return Ok::<Option<String>, String>(None);
        };
        let path = picked.into_path().map_err(|e| e.to_string())?;
        std::fs::write(&path, text).map_err(|e| e.to_string())?;
        Ok(Some(path.display().to_string()))
    })
    .await
    .map_err(|e| format!("export task failed: {e}"))?
}

/// Pick a TOML/JSON pack, merge it into the config with `mode`, save, and
/// report what happened. `None` when the dialog was cancelled.
#[tauri::command]
async fn import_commands(
    app: tauri::AppHandle,
    mode: MergeMode,
) -> Result<Option<MergeReport>, String> {
    let refresh_handle = app.clone();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let Some(picked) = app
            .dialog()
            .file()
            .set_title("Import Selara commands")
            .add_filter("Command pack", &["toml", "json"])
            .blocking_pick_file()
        else {
            return Ok::<Option<MergeReport>, String>(None);
        };
        let path = picked.into_path().map_err(|e| e.to_string())?;
        let text = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        let incoming = parse_command_pack(&text).map_err(|e| e.to_string())?;
        let cfg_path = AppConfig::default_path();
        let report = std::sync::Arc::new(Mutex::new(None));
        let report_out = report.clone();
        AppConfig::update(&cfg_path, move |cfg| {
            // The custom-instruction shortcut is registered before command
            // shortcuts, so an import that claims it would make the next
            // `serve` config reload fail instead of activating.
            let reserved = [cfg.hotkey.as_str()];
            *report_out.lock().unwrap_or_else(|e| e.into_inner()) =
                Some(merge_commands(&mut cfg.commands, incoming, mode, &reserved));
            Ok(())
        })
        .map_err(|e| e.to_string())?;
        let report = report.lock().unwrap_or_else(|e| e.into_inner()).take();
        Ok::<Option<MergeReport>, String>(report)
    })
    .await
    .map_err(|e| format!("import task failed: {e}"))??;
    if result.is_some() {
        refresh_command_menu(&refresh_handle);
    }
    Ok(result)
}

#[tauri::command]
fn config_path() -> String {
    AppConfig::default_path().display().to_string()
}

/// Transformations `selara serve` recorded, newest first (see `selara_core::history`).
// Stays on the main thread so its reply cannot overtake a later write.
#[tauri::command]
fn history_list() -> Result<Vec<HistoryEntry>, String> {
    history::load(&history::history_path(&AppConfig::default_path())).map_err(|e| e.to_string())
}

#[tauri::command]
fn history_clear() -> Result<(), String> {
    history::clear(&history::history_path(&AppConfig::default_path())).map_err(|e| e.to_string())
}

#[tauri::command]
fn history_path() -> String {
    history::history_path(&AppConfig::default_path())
        .display()
        .to_string()
}

fn configure_auth_home() -> Result<(), String> {
    let config = AppConfig::load_or_init(&AppConfig::default_path()).map_err(|e| e.to_string())?;
    app_server::configure_home(config.provider.codex_home.as_deref());
    Ok(())
}

#[tauri::command]
async fn chatgpt_auth_status() -> Result<CodexLoginStatus, String> {
    if MAINTENANCE.load(Ordering::SeqCst) {
        return Err("An account change or update is in progress".into());
    }
    configure_auth_home()?;
    codex_cli::login_status().await.map_err(|e| e.to_string())
}

async fn change_auth<F, Fut>(app: AppHandle, operation: F) -> Result<CodexLoginStatus, String>
where
    F: FnOnce() -> Fut,
    Fut: std::future::Future<Output = Result<(), String>>,
{
    let _operation = APP_OPERATION
        .try_lock()
        .map_err(|_| "An account change or update is already in progress")?;
    let _maintenance = Maintenance::begin();
    configure_auth_home()?;
    let handle = app.clone();
    let was_running = tauri::async_runtime::spawn_blocking(move || {
        let sup = handle.state::<Supervisor>(); let _transition = lock(&sup.transition);
        if sup.managed_pid().is_none() {
            if serve_status().running { return Err("Stop the externally started background service before changing the shared Codex account".to_string()); }
            return Ok(false);
        }
        if let Err(error) = quiesce_serve_locked(&handle, &sup) {
            let _ = resume_serve_locked(&handle, &sup); return Err(error);
        }
        Ok(true)
    }).await.map_err(|e| e.to_string())??;
    let outcome = operation().await;
    let _ = app_server::reset().await;
    let handle = app.clone();
    let resumed = tauri::async_runtime::spawn_blocking(move || {
        let sup = handle.state::<Supervisor>();
        let _transition = lock(&sup.transition);
        if was_running && sup.managed_pid().is_some() {
            let reload = protocol_request_locked(
                &handle,
                &sup,
                selara_core::desktop_protocol::ProtocolCommand::ReloadAuth,
            );
            let resume = resume_serve_locked(&handle, &sup);
            reload?;
            resume?;
        } else if was_running && sup.desired.load(Ordering::SeqCst) {
            start_serve_locked(&handle, &sup)?;
        }
        Ok::<_, String>(())
    })
    .await
    .map_err(|e| e.to_string())?;
    outcome?;
    resumed?;
    codex_cli::login_status().await.map_err(|e| e.to_string())
}

#[tauri::command]
#[allow(deprecated)]
async fn chatgpt_login(app: AppHandle) -> Result<CodexLoginStatus, String> {
    {
        let mut login = lock(&LOGIN);
        if login.active {
            return Err("Sign-in is already in progress".into());
        }
        *login = LoginState {
            active: true,
            cancelled: false,
        };
    }
    let _attempt = LoginAttempt;
    let handle = app.clone();
    change_auth(app, || async move {
        if lock(&LOGIN).cancelled {
            return Err("Sign-in cancelled".into());
        }
        let login = app_server::begin_login().await.map_err(|e| e.to_string())?;
        if lock(&LOGIN).cancelled {
            let _ = app_server::cancel_login().await;
            return Err("Sign-in cancelled".into());
        }
        if let Err(error) = handle.shell().open(&login.auth_url, None) {
            let _ = app_server::cancel_login().await;
            return Err(error.to_string());
        }
        login.wait().await.map_err(|e| e.to_string())
    })
    .await
}

#[tauri::command]
async fn chatgpt_login_cancel() -> Result<(), String> {
    {
        let mut login = lock(&LOGIN);
        if !login.active {
            return Err("No sign-in is in progress".into());
        }
        login.cancelled = true;
    }
    match app_server::cancel_login().await {
        Ok(()) => Ok(()),
        Err(error)
            if error
                .to_string()
                .contains("No browser sign-in is in progress") =>
        {
            Ok(())
        }
        Err(error) => Err(error.to_string()),
    }
}

#[tauri::command]
async fn chatgpt_logout(app: AppHandle) -> Result<CodexLoginStatus, String> {
    change_auth(app, || async {
        app_server::logout().await.map_err(|e| e.to_string())
    })
    .await
}

#[tauri::command]
async fn list_chatgpt_models_cmd() -> Result<Vec<String>, String> {
    if MAINTENANCE.load(Ordering::SeqCst) {
        return Err("An account change or update is in progress".into());
    }
    configure_auth_home()?;
    app_server::models().await.map_err(|e| e.to_string())
}

/// A saved key belongs to its saved endpoint. In particular, opening a
/// different provider must never forward the active provider's environment key.
fn catalog_key(cfg: &AppConfig, kind: ProviderKind, base_url: &str) -> Option<String> {
    let matches = |p: &selara_core::config::ProviderConfig| {
        p.kind == kind
            && p.auth == ProviderAuth::ApiKey
            && kind.resolve_base_url(&p.base_url) == kind.resolve_base_url(base_url)
    };
    if cfg.provider.kind == kind && cfg.provider.auth == ProviderAuth::ApiKey {
        return matches(&cfg.provider)
            .then(|| cfg.resolve_api_key().ok())
            .flatten();
    }
    let saved = cfg.provider_connections.values().find(|p| matches(p))?;
    secrets::keychain_get(kind)
        .ok()
        .flatten()
        .or_else(|| saved.api_key.clone())
}

/// Scope offline results to the effective credential without giving the
/// webview access to environment or Keychain values. CLI accounts are managed
/// externally, so their best available identity is the selected executable.
#[tauri::command]
async fn model_catalog_scope(
    kind: ProviderKind,
    auth: ProviderAuth,
    base_url: String,
    identity: Vec<String>,
) -> Result<String, String> {
    let key = if !kind.is_cli() && auth == ProviderAuth::ApiKey {
        catalog_key(&get_config()?, kind, &base_url)
    } else {
        None
    };
    Ok(catalog_digest(
        kind,
        auth,
        &base_url,
        &identity,
        key.as_deref(),
    ))
}

fn catalog_digest(
    kind: ProviderKind,
    auth: ProviderAuth,
    base: &str,
    identity: &[String],
    key: Option<&str>,
) -> String {
    use sha2::{Digest, Sha256};
    let scope = serde_json::to_vec(&(kind, auth, kind.resolve_base_url(base), identity, key))
        .expect("catalog identity is serializable");
    format!("{:x}", Sha256::digest(scope))
}

#[tauri::command]
async fn list_provider_models_cmd(
    kind: ProviderKind,
    base_url: String,
    api_key: Option<String>,
    binary: Option<std::path::PathBuf>,
) -> Result<Vec<String>, String> {
    if kind.is_cli() {
        return selara_core::cli_provider::list_models(kind, binary.as_deref())
            .await
            .map_err(|e| e.to_string());
    }
    let cfg = get_config()?;
    let key = api_key
        .filter(|k| !k.trim().is_empty())
        .or_else(|| catalog_key(&cfg, kind, &base_url))
        .unwrap_or_default();
    list_provider_models(kind, &base_url, key.trim())
        .await
        .map_err(|e| e.to_string())
}

/// Whether `selara serve` is running, read from the `serve.pid` file it writes
/// next to the config. Shown on the Settings app's Status tab.
#[derive(Debug, Clone, serde::Serialize)]
struct ServeStatus {
    running: bool,
    pid: Option<u32>,
    pidfile: String,
}

fn pid_alive(pid: u32) -> bool {
    #[cfg(unix)]
    {
        // Signal 0 checks existence without delivering anything.
        pid > 0 && unsafe { libc::kill(pid as i32, 0) == 0 }
    }
    #[cfg(not(unix))]
    {
        let _ = pid;
        false
    }
}

/// Token totals and estimated cost from the local `usage.jsonl` ledger.
/// Parses the whole ledger, so it runs on the blocking pool.
#[tauri::command]
async fn usage_summary() -> Result<UsageSummary, String> {
    tauri::async_runtime::spawn_blocking(|| {
        let path = usage::usage_path(&AppConfig::default_path());
        usage::summary(&path).map_err(|e| e.to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Truncate the local usage ledger and return the (now empty) summary.
#[tauri::command]
fn clear_usage() -> Result<UsageSummary, String> {
    let path = usage::usage_path(&AppConfig::default_path());
    usage::clear(&path).map_err(|e| e.to_string())?;
    usage::summary(&path).map_err(|e| e.to_string())
}

#[tauri::command]
fn serve_status() -> ServeStatus {
    let pidfile = serve_pidfile(&AppConfig::default_path());
    let pid = std::fs::read_to_string(&pidfile)
        .ok()
        .and_then(|raw| raw.trim().parse::<u32>().ok());
    ServeStatus {
        running: pid.is_some_and(pid_alive),
        pid,
        pidfile: pidfile.display().to_string(),
    }
}

/// Only the managed selection process can report its Accessibility grant.
#[tauri::command]
fn accessibility_status(app: AppHandle) -> selara_core::desktop_protocol::AxTrust {
    use selara_core::desktop_protocol::AxTrust;
    let sup = app.state::<Supervisor>();
    if sup.managed_pid().is_none() {
        return AxTrust::Unknown;
    }
    let trust = lock(&sup.protocol_status)
        .as_ref()
        .map(|s| s.ax_trust)
        .unwrap_or(AxTrust::Unknown);
    trust
}

#[tauri::command]
#[allow(deprecated)]
async fn open_accessibility_settings(app: AppHandle) -> Result<(), String> {
    if app.state::<Supervisor>().managed_pid().is_some() {
        let handle = app.clone();
        tauri::async_runtime::spawn_blocking(move || {
            let sup = handle.state::<Supervisor>();
            let _transition = lock(&sup.transition);
            protocol_request_locked(
                &handle,
                &sup,
                selara_core::desktop_protocol::ProtocolCommand::RequestPermission,
            )
            .map(|_| ())
        })
        .await
        .map_err(|e| e.to_string())??;
    }
    app.shell()
        .open(
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility",
            None,
        )
        .map_err(|e| e.to_string())
}

// ---------------------------------------------------------------------------
// serve supervisor
//
// The Settings app bundles the `selara` CLI as a Tauri sidecar and runs
// `selara serve` itself, so a user no longer needs a terminal open for the
// hotkey. A `serve` started by hand (for example `cargo run -p selara --
// serve`) is detected through its pidfile and left alone.
// ---------------------------------------------------------------------------

/// Lines of `serve` output kept for the Status tab's log panel.
const LOG_LINES: usize = 200;
/// Give up restarting when `serve` exits this many times within the window.
const MAX_RESTARTS: usize = 5;
const RESTART_WINDOW: Duration = Duration::from_secs(60);
/// How long `stop_serve` waits for SIGTERM before SIGKILL.
const STOP_GRACE: Duration = Duration::from_secs(2);

#[derive(Default)]
struct Supervisor {
    request_sequence: AtomicU64,
    /// Counts log lines, so a poll can tell that Status has new output.
    log_sequence: AtomicU64,
    /// Serializes every start / stop / restart.
    ///
    /// The checks that decide whether to spawn read `child` and the pidfile,
    /// and both locks are released again before the new handle is stored. Two
    /// overlapping requests — the `RunEvent::Ready` start racing a tray or
    /// Status-tab click, say — could therefore both pass those checks, spawn a
    /// sidecar each, and leave the second `child` assignment hiding the first
    /// process from Stop and Quit, still holding the global hotkey. This is
    /// held across the whole check → spawn → store sequence, and across a
    /// restart's stop-then-start, so only one transition is ever in flight.
    transition: Mutex<()>,
    /// Short state publications only; readers never take transition while a request waits.
    lifecycle: Mutex<()>,
    /// The sidecar we spawned, if any. `None` while stopped or external.
    child: Mutex<Option<CommandChild>>,
    /// When the last few automatic restarts happened (crash-loop guard).
    restarts: Mutex<VecDeque<Instant>>,
    /// Last `LOG_LINES` lines of stdout/stderr plus supervisor notes.
    log: Mutex<VecDeque<String>>,
    /// Whether the user wants `serve` running; a `Terminated` event only
    /// restarts while this is true.
    desired: AtomicBool,
    /// Bumped on every spawn and stop so a reader task for an old child
    /// cannot restart over a newer one.
    generation: AtomicU64,
    /// Why the last start or restart did not happen, for the UI.
    last_error: Mutex<Option<String>>,
    /// Latest status reported by a managed child. Parent Accessibility state
    /// is intentionally never substituted for this value.
    protocol_status: Mutex<Option<selara_core::desktop_protocol::ServeStatus>>,
    protocol_waiters: Mutex<
        HashMap<String, std::sync::mpsc::Sender<selara_core::desktop_protocol::ProtocolResponse>>,
    >,
    /// The service generation and run id for the command currently admitted
    /// through the tray. The service generation prevents a Cancel sent after
    /// a restart from reaching an unrelated run that reused the same id.
    active_run: Mutex<Option<ActiveRun>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ActiveRun {
    service_generation: u64,
    run_id: u64,
}

/// A poisoned lock only means a panic elsewhere; the data is still usable.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Supervisor {
    fn push_log(&self, line: impl Into<String>) {
        let line = line.into();
        let mut log = lock(&self.log);
        if log.len() >= LOG_LINES {
            log.pop_front();
        }
        log.push_back(line);
        self.log_sequence.fetch_add(1, Ordering::Relaxed);
    }

    fn set_error(&self, err: Option<String>) {
        *lock(&self.last_error) = err;
    }

    fn managed_pid(&self) -> Option<u32> {
        lock(&self.child).as_ref().map(|c| c.pid())
    }

    fn active_run(&self) -> Option<ActiveRun> {
        *lock(&self.active_run)
    }
}

/// Tray items whose enabled/checked state follows the supervisor.
struct TrayMenu {
    start: MenuItem<Wry>,
    stop: MenuItem<Wry>,
    restart: MenuItem<Wry>,
    login: CheckMenuItem<Wry>,
    /// "Update to vX.Y.Z…"; disabled with a status text until a check finds one.
    update: MenuItem<Wry>,
    commands: Submenu<Wry>,
    custom_instruction: MenuItem<Wry>,
    cancel_command: MenuItem<Wry>,
    command_status: MenuItem<Wry>,
    command_items: Mutex<Vec<MenuItem<Wry>>>,
}

fn menu_command_id(menu_id: &str) -> Option<&str> {
    menu_id.strip_prefix("command:")
}

fn configured_menu_accelerator(hotkey: Option<&str>) -> Option<String> {
    let hotkey = hotkey?.trim();
    if hotkey.is_empty() {
        return None;
    }
    // Tauri's native menu parser accepts the same modifier/key vocabulary as
    // the global hotkey parser. It drops an accelerator it cannot parse, so
    // keep malformed values out of the native item while still leaving the
    // configured global shortcut to the service (which reports conflicts).
    let mut parts = hotkey.split('+').map(str::trim);
    let key = parts.next_back().unwrap_or_default();
    if key.is_empty() || parts.any(|part| part.is_empty()) {
        return None;
    }
    let normalized_key = key.to_ascii_lowercase();
    let modifiers: Vec<_> = hotkey
        .split('+')
        .take_while(|part| !part.trim().eq_ignore_ascii_case(key))
        .map(|part| part.trim().to_ascii_lowercase())
        .collect();
    #[cfg(target_os = "macos")]
    let native_primary = modifiers
        .iter()
        .any(|modifier| matches!(modifier.as_str(), "command" | "cmd" | "super"));
    #[cfg(not(target_os = "macos"))]
    let native_primary = modifiers
        .iter()
        .any(|modifier| matches!(modifier.as_str(), "control" | "ctrl"));
    if native_primary && matches!(normalized_key.as_str(), "z" | "c" | "x" | "v") {
        return None;
    }
    Some(hotkey.to_string())
}

fn menu_command_enabled(app: &AppHandle) -> bool {
    let sup = app.state::<Supervisor>();
    let managed = sup.managed_pid().is_some();
    let external = !managed && serve_status().running;
    managed && !external && !MAINTENANCE.load(Ordering::SeqCst) && !shortcut_recording::active()
}

/// Rebuild only the user command portion of the tray menu. This runs on the
/// Tauri main thread because native menu APIs are main-thread-bound. The
/// service status gate is applied to every item so an externally-started
/// `serve` cannot receive requests from this app.
fn refresh_command_menu_main(app: &AppHandle) {
    let Some(menu) = app.try_state::<TrayMenu>() else {
        return;
    };
    let enabled = menu_command_enabled(app);
    let active = app.state::<Supervisor>().active_run().is_some();
    let service_running = serve_status().running;
    let recording = shortcut_recording::active();
    let managed = app.state::<Supervisor>().managed_pid().is_some();
    let _ = menu
        .start
        .set_enabled(!service_running && !managed && !recording);
    let _ = menu.stop.set_enabled(managed && !recording);
    let _ = menu.restart.set_enabled(managed && !recording);
    let _ = menu
        .commands
        .set_enabled(enabled || active || service_running);
    let _ = menu.custom_instruction.set_enabled(enabled);
    let _ = menu.cancel_command.set_enabled(active);
    let _ = menu.command_status.set_enabled(false);
    let _ = menu.command_status.set_text(if enabled {
        "Commands replace the selected text"
    } else if service_running {
        "Stop the external serve to enable commands"
    } else if MAINTENANCE.load(Ordering::SeqCst) {
        "Commands paused during maintenance"
    } else {
        "Start serve to enable commands"
    });

    let old = std::mem::take(&mut *lock(&menu.command_items));
    for item in &old {
        let _ = menu.commands.remove(item);
    }

    let cfg = match AppConfig::load_or_init(&AppConfig::default_path()) {
        Ok(cfg) => cfg,
        Err(error) => {
            let _ = menu
                .command_status
                .set_text(format!("Could not load commands: {error}"));
            return;
        }
    };
    let mut items = Vec::with_capacity(cfg.commands.len());
    for command in cfg.commands {
        let id = format!("command:{}", command.id);
        let accelerator = if shortcut_recording::active() {
            None
        } else {
            configured_menu_accelerator(command.hotkey.as_deref())
        };
        let label = command.label;
        let item = match MenuItem::with_id(
            app,
            id.clone(),
            label.clone(),
            enabled,
            accelerator.as_deref(),
        ) {
            Ok(item) => item,
            Err(error) if accelerator.is_some() => {
                app.state::<Supervisor>().push_log(format!(
                    "[menu] shortcut rejected for `{id}` ({error}); adding it without a menu shortcut"
                ));
                match MenuItem::with_id(app, id.clone(), label, enabled, None::<&str>) {
                    Ok(item) => item,
                    Err(fallback_error) => {
                        app.state::<Supervisor>().push_log(format!(
                            "[menu] could not add command `{id}` without a shortcut: {fallback_error}"
                        ));
                        continue;
                    }
                }
            }
            Err(error) => {
                app.state::<Supervisor>()
                    .push_log(format!("[menu] could not add command `{id}`: {error}"));
                continue;
            }
        };
        if let Err(error) = menu.commands.append(&item) {
            app.state::<Supervisor>()
                .push_log(format!("[menu] could not append command: {error}"));
            continue;
        }
        items.push(item);
    }
    *lock(&menu.command_items) = items;
}

fn refresh_command_menu(app: &AppHandle) {
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || refresh_command_menu_main(&handle));
}

/// Config can be edited by `selara` or another Settings process, an external
/// `serve` can start or exit, and the login item can change, all without a
/// protocol status frame. Poll for those and publish when one has changed.
fn spawn_command_menu_refreshes(app: AppHandle) {
    std::thread::spawn(move || {
        let mut seen = tray_stamp(&app);
        let mut seen_log = app
            .state::<Supervisor>()
            .log_sequence
            .load(Ordering::Relaxed);
        loop {
            std::thread::sleep(Duration::from_secs(2));
            let sup = app.state::<Supervisor>();
            // A stop takes the child before its process exits, which would
            // read as an external serve. Look again once the change is done.
            let stamp = match sup.transition.try_lock() {
                Err(std::sync::TryLockError::WouldBlock) => continue,
                _settled => tray_stamp(&app),
            };
            // Publishing parses the config and replaces every menu item on
            // the main thread, so only do it when an input has changed.
            let log = sup.log_sequence.load(Ordering::Relaxed);
            let dirty = TRAY_DIRTY.swap(false, Ordering::SeqCst);
            if dirty || stamp != seen {
                seen = stamp;
                seen_log = log;
                notify(&app);
            } else if log != seen_log {
                // New output only concerns the Status page. Rebuilding the
                // menu for it could loop, since a failed rebuild logs.
                seen_log = log;
                let _ = app.emit("serve-changed", ());
            }
        }
    });
}

/// Everything the tray and the Status page show that can change without a
/// status frame. Cheap enough to poll from a worker thread.
#[derive(PartialEq)]
struct TrayStamp {
    config: Option<(std::time::SystemTime, u64)>,
    managed: bool,
    /// Pid of a running `serve`, ours or external.
    service: Option<u32>,
    recording: bool,
    maintenance: bool,
    active: bool,
    login: bool,
}

fn tray_stamp(app: &AppHandle) -> TrayStamp {
    let sup = app.state::<Supervisor>();
    let service = serve_status();
    TrayStamp {
        config: std::fs::metadata(AppConfig::default_path())
            .ok()
            .and_then(|meta| Some((meta.modified().ok()?, meta.len()))),
        managed: sup.managed_pid().is_some(),
        service: service.pid.filter(|_| service.running),
        recording: shortcut_recording::active(),
        maintenance: MAINTENANCE.load(Ordering::SeqCst),
        active: sup.active_run().is_some(),
        login: app.autolaunch().is_enabled().unwrap_or(false),
    }
}

/// Re-sync the tray items and tell the Settings window something changed.
fn notify(app: &AppHandle) {
    // Menu setters wait for the main thread. A worker must never wait here
    // while holding a supervisor lock that the main thread needs during exit.
    // Read the current state when the queued publication runs so an obsolete
    // notification cannot restore an earlier process's tray state.
    let handle = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(menu) = handle.try_state::<TrayMenu>() {
            let managed = handle.state::<Supervisor>().managed_pid().is_some();
            let external = !managed && serve_status().running;
            let _ = menu.start.set_enabled(!managed && !external);
            let _ = menu.stop.set_enabled(managed);
            let _ = menu.restart.set_enabled(managed);
            let _ = menu
                .login
                .set_checked(handle.autolaunch().is_enabled().unwrap_or(false));
        }
        let sup = handle.state::<Supervisor>();
        if let Some(active) = sup.active_run() {
            let current_generation = sup.generation.load(Ordering::SeqCst);
            let managed = sup.managed_pid().is_some();
            let status = lock(&sup.protocol_status).clone();
            let finished = !managed
                || active.service_generation != current_generation
                || status.as_ref().is_some_and(|status| {
                    status.generation >= active.run_id
                        && !(status.generation == active.run_id
                            && status.readiness
                                == selara_core::desktop_protocol::ServeReadiness::Busy)
                });
            if finished {
                // A new admission may have published its token after the
                // snapshot above. Preserve that newer cancellation target.
                let mut current = lock(&sup.active_run);
                if *current == Some(active) {
                    *current = None;
                }
            }
        }
        refresh_command_menu_main(&handle);
        let _ = handle.emit("serve-changed", ());
    });
}

/// How often an unchanged heartbeat still refreshes the tray and Settings, so
/// state nothing else watches (the usage ledger) shows up.
const HEARTBEAT_REFRESH: Duration = Duration::from_secs(60);

/// `serve` repeats its status every 5 s. A refresh reloads the config,
/// rebuilds the tray menu and makes Settings re-read everything, so a frame
/// that says nothing new is skipped.
fn status_needs_refresh(
    previous: Option<&selara_core::desktop_protocol::ServeStatus>,
    response: &selara_core::desktop_protocol::ProtocolResponse,
    since_refresh: Duration,
) -> bool {
    response.id.is_some()
        || !response.ok
        || previous != Some(&response.status)
        || since_refresh >= HEARTBEAT_REFRESH
}

/// Spawn the `serve` sidecar unless one (ours or external) already runs.
fn start_serve(app: &AppHandle) -> Result<(), String> {
    let sup = app.state::<Supervisor>();
    let _transition = lock(&sup.transition);
    if MAINTENANCE.load(Ordering::SeqCst) {
        return Err("Finish the account change or update before starting the service".into());
    }
    start_serve_locked(app, &sup)
}

/// The body of `start_serve`; the caller holds `Supervisor::transition`.
///
/// `notify` only takes `child` and the tray state, never `transition`, so it is
/// safe to call from here.
fn start_serve_locked(app: &AppHandle, sup: &Supervisor) -> Result<(), String> {
    if sup.managed_pid().is_some() {
        return Ok(());
    }
    if shortcut_recording::active() {
        return Err("Finish recording the shortcut before starting the service".into());
    }
    let status = serve_status();
    if status.running {
        let pid = status.pid.unwrap_or(0);
        sup.push_log(format!(
            "external serve running (pid {pid}); not starting a second instance"
        ));
        sup.desired.store(false, Ordering::SeqCst);
        sup.set_error(None);
        notify(app);
        return Ok(());
    }

    let spawned = app.shell().sidecar("selara").and_then(|cmd| {
        cmd.args(["serve", "--desktop-protocol"])
            .set_raw_out(true)
            .spawn()
    });
    let (mut rx, child) = match spawned {
        Ok(pair) => pair,
        Err(e) => {
            let msg = format!("could not start serve: {e}");
            sup.push_log(msg.clone());
            sup.set_error(Some(msg.clone()));
            sup.desired.store(false, Ordering::SeqCst);
            notify(app);
            return Err(msg);
        }
    };
    let pid = child.pid();
    let generation_guard = lock(&sup.lifecycle);
    let generation = sup.generation.fetch_add(1, Ordering::SeqCst) + 1;
    *lock(&sup.protocol_status) = None;
    lock(&sup.protocol_waiters).clear();
    sup.desired.store(true, Ordering::SeqCst);
    sup.set_error(None);
    *lock(&sup.child) = Some(child);
    sup.push_log(format!("started serve (pid {pid})"));
    notify(app);
    drop(generation_guard);

    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let mut decoder = selara_core::desktop_protocol::ResponseDecoder::default();
        let mut last_refresh = Instant::now();
        while let Some(event) = rx.recv().await {
            let sup = app.state::<Supervisor>();
            if sup.generation.load(Ordering::SeqCst) != generation {
                break;
            }
            match event {
                CommandEvent::Stdout(bytes) => {
                    for frame in decoder.push(&bytes) {
                        let _publication = lock(&sup.lifecycle);
                        if sup.generation.load(Ordering::SeqCst) != generation {
                            break;
                        }
                        match frame {
                            Ok(response)
                                if response.version
                                    == selara_core::desktop_protocol::PROTOCOL_VERSION
                                    && response.status.version
                                        == selara_core::desktop_protocol::PROTOCOL_VERSION =>
                            {
                                let previous =
                                    lock(&sup.protocol_status).replace(response.status.clone());
                                let refresh = status_needs_refresh(
                                    previous.as_ref(),
                                    &response,
                                    last_refresh.elapsed(),
                                );
                                if let Some(id) = &response.id {
                                    if let Some(waiter) = lock(&sup.protocol_waiters).remove(id) {
                                        let _ = waiter.send(response.clone());
                                    }
                                }
                                let _ = app.emit("serve-protocol", response);
                                if refresh {
                                    last_refresh = Instant::now();
                                    notify(&app);
                                }
                            }
                            Ok(_) => sup.push_log(
                                "Unsupported background service protocol; reinstall Selara",
                            ),
                            Err(error) => sup.push_log(error),
                        }
                    }
                }
                CommandEvent::Stderr(bytes) => {
                    sup.push_log(String::from_utf8_lossy(&bytes).trim_end().to_string());
                }
                CommandEvent::Error(e) => sup.push_log(format!("[supervisor] {e}")),
                CommandEvent::Terminated(payload) => {
                    on_terminated(&app, generation, payload);
                    break;
                }
                _ => {}
            }
        }
    });
    Ok(())
}

/// Caller holds transition across request and any following stop/install.
fn protocol_request_locked(
    _app: &AppHandle,
    sup: &Supervisor,
    command: selara_core::desktop_protocol::ProtocolCommand,
) -> Result<selara_core::desktop_protocol::ProtocolResponse, String> {
    protocol_request_with_timeout_locked(_app, sup, command, Duration::from_secs(30))
}

fn protocol_request_with_timeout_locked(
    _app: &AppHandle,
    sup: &Supervisor,
    command: selara_core::desktop_protocol::ProtocolCommand,
    timeout: Duration,
) -> Result<selara_core::desktop_protocol::ProtocolResponse, String> {
    let generation = sup.generation.load(Ordering::SeqCst);
    let sequence = sup.request_sequence.fetch_add(1, Ordering::SeqCst);
    let id = format!("desktop-{generation}-{sequence}");
    let request = selara_core::desktop_protocol::ProtocolRequest {
        version: selara_core::desktop_protocol::PROTOCOL_VERSION,
        id: id.clone(),
        command,
    };
    let (tx, rx) = std::sync::mpsc::channel();
    lock(&sup.protocol_waiters).insert(id.clone(), tx);
    let result = (|| {
        {
            let mut child = lock(&sup.child);
            child
                .as_mut()
                .ok_or("The background service is not managed by this app")?
                .write(
                    format!(
                        "{}\n",
                        serde_json::to_string(&request).map_err(|e| e.to_string())?
                    )
                    .as_bytes(),
                )
                .map_err(|e| e.to_string())?;
        }
        let response = rx.recv_timeout(timeout).map_err(|_| {
            "The background service did not acknowledge the request; try restarting it".to_string()
        })?;
        if sup.generation.load(Ordering::SeqCst) != generation {
            return Err("The background service changed during the request".into());
        }
        if !response.ok {
            return Err(response
                .error
                .unwrap_or_else(|| "Background service request failed".into()));
        }
        Ok(response)
    })();
    lock(&sup.protocol_waiters).remove(&id);
    result
}

#[cfg(target_os = "macos")]
fn frontmost_source_pid() -> Option<i32> {
    selara_platform::macos::frontmost_pid()
}

#[cfg(not(target_os = "macos"))]
fn frontmost_source_pid() -> Option<i32> {
    None
}

/// Admit one menu-triggered run. The source pid is intentionally captured by
/// the menu callback before any Settings/custom-instruction UI can become
/// frontmost. Only the short protocol admission is serialized with service
/// transitions; the run itself continues in `serve` after this function
/// returns.
fn dispatch_menu_command(
    app: &AppHandle,
    target_pid: i32,
    command: selara_core::desktop_protocol::ProtocolCommand,
) {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let sup = app.state::<Supervisor>();
        let response = {
            let _transition = lock(&sup.transition);
            if MAINTENANCE.load(Ordering::SeqCst) || shortcut_recording::active() {
                return;
            }
            if sup.managed_pid().is_none() {
                let message = if serve_status().running {
                    "Stop the externally started background service before using tray commands"
                } else {
                    "Start the Selara background service before using tray commands"
                };
                report_command_error(&app, message);
                return;
            }
            let response = protocol_request_locked(
                &app,
                &sup,
                match command {
                    selara_core::desktop_protocol::ProtocolCommand::RunCommand {
                        command_id,
                        ..
                    } => selara_core::desktop_protocol::ProtocolCommand::RunCommand {
                        command_id,
                        target_pid,
                    },
                    selara_core::desktop_protocol::ProtocolCommand::CustomInstruction {
                        ..
                    } => selara_core::desktop_protocol::ProtocolCommand::CustomInstruction {
                        target_pid,
                    },
                    other => other,
                },
            );
            if let Ok(response) = &response {
                // Keep the service generation paired with the admission while
                // the transition lock is held. A restart cannot race between
                // the ACK and publication of the active run token.
                *lock(&sup.active_run) = Some(ActiveRun {
                    service_generation: sup.generation.load(Ordering::SeqCst),
                    run_id: response.status.generation,
                });
            }
            response
        };
        match response {
            Ok(_) => {
                notify(&app);
            }
            Err(error) => {
                if is_transport_error(&error) {
                    report_command_error(&app, &error);
                } else {
                    // `serve` has already shown its selection/limit/app-filter
                    // refusal in its own progress window. Keep the tray log in
                    // sync without opening a duplicate native dialog.
                    record_command_error(&app, &error);
                }
            }
        }
    });
}

fn cancel_active_command(app: &AppHandle) {
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let sup = app.state::<Supervisor>();
        let Some(active) = sup.active_run() else {
            return;
        };
        let result = {
            let _transition = lock(&sup.transition);
            let result = if sup.generation.load(Ordering::SeqCst) != active.service_generation {
                Err("The background service changed; the command is already cancelled".into())
            } else if sup.managed_pid().is_none() {
                Err("The background service is not managed by this app".into())
            } else {
                protocol_request_locked(
                    &app,
                    &sup,
                    selara_core::desktop_protocol::ProtocolCommand::Cancel {
                        run_id: active.run_id,
                    },
                )
                .map(|_| ())
            };
            // A concurrent command may have replaced the tray's active token
            // while this request waited. Only clear the token observed at the
            // start of this cancellation; never hide a newer run.
            let mut current = lock(&sup.active_run);
            if *current == Some(active) {
                *current = None;
            }
            result
        };
        if let Err(error) = result {
            report_command_error(&app, &format!("cancel failed: {error}"));
        }
        notify(&app);
    });
}

fn report_command_error(app: &AppHandle, message: &str) {
    record_command_error(app, message);
    app.dialog().message(message).title("Selara").show(|_| {});
}

fn record_command_error(app: &AppHandle, message: &str) {
    app.state::<Supervisor>()
        .push_log(format!("[command] {message}"));
    let _ = app.emit("command-error", message.to_string());
    notify(app);
}

fn is_transport_error(message: &str) -> bool {
    message.contains("did not acknowledge")
        || message.contains("changed during the request")
        || message.contains("not managed by this app")
        || message.contains("Broken pipe")
        || (message.contains("background service") && message.contains("failed"))
}

fn quiesce_serve_locked(
    app: &AppHandle,
    sup: &Supervisor,
) -> Result<selara_core::desktop_protocol::ProtocolResponse, String> {
    let response = protocol_request_locked(
        app,
        sup,
        selara_core::desktop_protocol::ProtocolCommand::Quiesce,
    )?;
    if response.status.readiness != selara_core::desktop_protocol::ServeReadiness::Quiesced {
        return Err("The background service has not finished pausing".into());
    }
    Ok(response)
}

fn quiesce_serve(
    app: &AppHandle,
) -> Result<selara_core::desktop_protocol::ProtocolResponse, String> {
    let sup = app.state::<Supervisor>();
    let _transition = lock(&sup.transition);
    quiesce_serve_locked(app, &sup)
}

fn resume_serve_locked(app: &AppHandle, sup: &Supervisor) -> Result<(), String> {
    protocol_request_locked(
        app,
        sup,
        selara_core::desktop_protocol::ProtocolCommand::Resume,
    )
    .map(|_| ())
}
fn resume_serve(app: &AppHandle) -> Result<(), String> {
    let sup = app.state::<Supervisor>();
    let _transition = lock(&sup.transition);
    if MAINTENANCE.load(Ordering::SeqCst) {
        return Err("Finish the account change or update before resuming the service".into());
    }
    resume_serve_locked(app, &sup)
}

/// Called from the reader task when our child exits. Restarts with backoff
/// while `desired`, unless it keeps dying (`MAX_RESTARTS` in `RESTART_WINDOW`).
fn on_terminated(app: &AppHandle, generation: u64, payload: TerminatedPayload) {
    let sup = app.state::<Supervisor>();
    let _publication = lock(&sup.lifecycle);
    if sup.generation.load(Ordering::SeqCst) != generation {
        // stop_serve or a newer start already took over this slot.
        return;
    }
    *lock(&sup.child) = None;
    *lock(&sup.protocol_status) = None;
    lock(&sup.protocol_waiters).clear();
    let why = match (payload.code, payload.signal) {
        (Some(code), _) => format!("exit code {code}"),
        (None, Some(sig)) => format!("signal {sig}"),
        (None, None) => "unknown reason".to_string(),
    };
    sup.push_log(format!("serve exited ({why})"));
    if !sup.desired.load(Ordering::SeqCst) {
        notify(app);
        return;
    }

    let now = Instant::now();
    let attempt = {
        let mut restarts = lock(&sup.restarts);
        while restarts
            .front()
            .is_some_and(|t| now.duration_since(*t) > RESTART_WINDOW)
        {
            restarts.pop_front();
        }
        if restarts.len() >= MAX_RESTARTS {
            None
        } else {
            restarts.push_back(now);
            Some(restarts.len())
        }
    };
    match attempt {
        None => {
            sup.desired.store(false, Ordering::SeqCst);
            let msg = format!(
                "serve exited {MAX_RESTARTS} times within {}s (last: {why}); not restarting. Check the log below, then press Start.",
                RESTART_WINDOW.as_secs()
            );
            sup.push_log(msg.clone());
            sup.set_error(Some(msg));
            notify(app);
        }
        Some(n) => {
            // 1, 2, 4, 8, 16 seconds.
            let delay = Duration::from_secs(1 << (n - 1).min(4));
            sup.push_log(format!(
                "restarting serve in {}s (attempt {n} of {MAX_RESTARTS})",
                delay.as_secs()
            ));
            notify(app);
            let app = app.clone();
            std::thread::spawn(move || {
                std::thread::sleep(delay);
                let sup = app.state::<Supervisor>();
                loop {
                    {
                        let _transition = lock(&sup.transition);
                        if !sup.desired.load(Ordering::SeqCst)
                            || sup.generation.load(Ordering::SeqCst) != generation
                            || MAINTENANCE.load(Ordering::SeqCst)
                        {
                            break;
                        }
                        if !shortcut_recording::active() {
                            let _ = start_serve_locked(&app, &sup);
                            break;
                        }
                    }
                    // A crash must not re-register shortcuts beneath a live
                    // recorder. Its next heartbeat fails, or its lease expires.
                    std::thread::sleep(Duration::from_millis(100));
                }
            });
        }
    }
}

/// Stop the managed `serve`. SIGTERM first so it can clean up, SIGKILL if it
/// is still around after `STOP_GRACE`. Waits until the pid is gone so a
/// following `start_serve` does not mistake the corpse for an external serve.
fn stop_serve(app: &AppHandle) -> Result<(), String> {
    let sup = app.state::<Supervisor>();
    let _transition = lock(&sup.transition);
    stop_serve_locked(app, &sup)
}

/// The body of `stop_serve`; the caller holds `Supervisor::transition`.
fn stop_serve_locked(app: &AppHandle, sup: &Supervisor) -> Result<(), String> {
    sup.desired.store(false, Ordering::SeqCst);
    let child = lock(&sup.child).take();
    let Some(child) = child else {
        notify(app);
        return Ok(());
    };
    let pid = child.pid();
    #[cfg(unix)]
    unsafe {
        libc::kill(pid as i32, libc::SIGTERM);
    }
    let deadline = Instant::now() + STOP_GRACE;
    while pid_alive(pid) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    if pid_alive(pid) {
        #[cfg(unix)]
        unsafe {
            libc::kill(pid as i32, libc::SIGKILL);
        }
        let deadline = Instant::now() + Duration::from_secs(1);
        while pid_alive(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    let _publication = lock(&sup.lifecycle);
    if pid_alive(pid) {
        *lock(&sup.child) = Some(child);
        return Err(format!(
            "Could not stop serve (pid {pid}); it remains managed"
        ));
    }
    sup.generation.fetch_add(1, Ordering::SeqCst);
    *lock(&sup.protocol_status) = None;
    lock(&sup.protocol_waiters).clear();
    sup.push_log(format!("stopped serve (pid {pid})"));
    notify(app);
    Ok(())
}

fn restart_serve(app: &AppHandle) -> Result<(), String> {
    let sup = app.state::<Supervisor>();
    // One transition, so nothing can start a second sidecar in the window
    // between the stop and the start.
    let _transition = lock(&sup.transition);
    if shortcut_recording::active() {
        return Err("Finish recording the shortcut before restarting the service".into());
    }
    if MAINTENANCE.load(Ordering::SeqCst) {
        return Err("Finish the account change or update before restarting the service".into());
    }
    stop_serve_locked(app, &sup)?;
    lock(&sup.restarts).clear();
    start_serve_locked(app, &sup)
}

/// Run a supervisor action off the main thread: `stop_serve` can wait up to
/// three seconds, which must not freeze the Settings window or the tray.
async fn supervise<F>(app: AppHandle, f: F) -> Result<(), String>
where
    F: FnOnce(&AppHandle) -> Result<(), String> + Send + 'static,
{
    tauri::async_runtime::spawn_blocking(move || f(&app))
        .await
        .map_err(|e| format!("supervisor task failed: {e}"))?
}

#[tauri::command]
async fn serve_start(app: AppHandle) -> Result<(), String> {
    supervise(app, start_serve).await
}

#[tauri::command]
async fn serve_stop(app: AppHandle) -> Result<(), String> {
    supervise(app, stop_serve).await
}

#[tauri::command]
async fn serve_restart(app: AppHandle) -> Result<(), String> {
    supervise(app, restart_serve).await
}

#[tauri::command]
async fn serve_quiesce(
    app: AppHandle,
) -> Result<selara_core::desktop_protocol::ProtocolResponse, String> {
    tauri::async_runtime::spawn_blocking(move || quiesce_serve(&app))
        .await
        .map_err(|e| format!("supervisor task failed: {e}"))?
}

#[tauri::command]
async fn serve_resume(app: AppHandle) -> Result<(), String> {
    supervise(app, resume_serve).await
}

#[tauri::command]
fn serve_log(app: AppHandle) -> Vec<String> {
    lock(&app.state::<Supervisor>().log)
        .iter()
        .cloned()
        .collect()
}

#[derive(Debug, Clone, serde::Serialize)]
struct SupervisorStatus {
    /// The app spawned the running `serve`.
    managed: bool,
    /// Pid of the running `serve`, managed or external.
    pid: Option<u32>,
    /// A `serve` started outside the app is running (we will not spawn one).
    external: bool,
    last_error: Option<String>,
    child_status: Option<selara_core::desktop_protocol::ServeStatus>,
}

#[tauri::command]
fn serve_supervisor_status(app: AppHandle) -> SupervisorStatus {
    let sup = app.state::<Supervisor>();
    let managed = sup.managed_pid();
    let last_error = lock(&sup.last_error).clone();
    let child_status = managed.and_then(|_| lock(&sup.protocol_status).clone());
    let status = serve_status();
    SupervisorStatus {
        managed: managed.is_some(),
        pid: managed.or(status.running.then_some(status.pid).flatten()),
        external: managed.is_none() && status.running,
        last_error,
        child_status,
    }
}

// ---------------------------------------------------------------------------
// auto-update
//
// Releases publish a signed `Selara.app.tar.gz` plus `latest.json`; the
// updater plugin compares the running version with that manifest. Until a
// maintainer generates the signing keypair, `tauri.conf.json` carries a
// placeholder public key and every check must fail closed (no network).
// ---------------------------------------------------------------------------

/// The `plugins.updater.pubkey` value shipped until a real key is generated.
const UPDATER_PUBKEY_PLACEHOLDER: &str = "REPLACE_WITH_TAURI_UPDATER_PUBKEY";
/// First automatic check after launch waits this long so startup stays quick.
const UPDATE_CHECK_STARTUP_DELAY: Duration = Duration::from_secs(10);
/// Interval between automatic checks while the app runs.
const UPDATE_CHECK_INTERVAL: Duration = Duration::from_secs(24 * 60 * 60);

/// Whether the configured updater public key is real. An empty key or the
/// placeholder means no release could have been signed for this build, so a
/// check would only ever fail; callers skip the network in that case.
fn updater_configured(pubkey: &str) -> bool {
    let key = pubkey.trim();
    !key.is_empty() && key != UPDATER_PUBKEY_PLACEHOLDER
}

/// `plugins.updater.pubkey` from the bundled `tauri.conf.json`.
fn configured_pubkey(app: &AppHandle) -> String {
    app.config()
        .plugins
        .0
        .get("updater")
        .and_then(|v| v.get("pubkey"))
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string()
}

/// Result of an update check, for the Status tab and the tray.
#[derive(Debug, Clone, serde::Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
enum UpdateStatus {
    /// The build has no real signing key; checks are skipped.
    Unconfigured,
    UpToDate {
        current: String,
    },
    Available {
        current: String,
        version: String,
        notes: Option<String>,
        date: Option<String>,
    },
    Downloading {
        version: String,
        downloaded: u64,
        total: Option<u64>,
    },
    Waiting {
        version: String,
    },
    Installing {
        version: String,
    },
    Error {
        message: String,
    },
}

#[derive(Default)]
struct UpdateState {
    /// The update found by the last check, ready for `install_update`.
    pending: Mutex<Option<Update>>,
    /// Last result, so the Status tab can show it without a new check.
    last: Mutex<Option<UpdateStatus>>,
    /// Set while an install runs. `download_and_install` replaces the app
    /// bundle and then asks for a restart, so two concurrent runs would race
    /// over the same files.
    installing: AtomicBool,
}

/// Push the result to the tray item and the Settings window.
fn apply_update_status(app: &AppHandle, status: &UpdateStatus) {
    if let Some(menu) = app.try_state::<TrayMenu>() {
        let (text, enabled) = match status {
            UpdateStatus::Unconfigured => ("Updates not configured".to_string(), false),
            UpdateStatus::UpToDate { current } => {
                (format!("Selara v{current} is up to date"), false)
            }
            UpdateStatus::Available { version, .. } => (format!("Update to v{version}…"), true),
            UpdateStatus::Downloading { .. } => ("Downloading update…".into(), false),
            UpdateStatus::Waiting { .. } => ("Finishing active work…".into(), false),
            UpdateStatus::Installing { .. } => ("Installing update…".into(), false),
            UpdateStatus::Error { .. } => (
                "Update failed; try again…".to_string(),
                app.state::<UpdateState>()
                    .pending
                    .lock()
                    .is_ok_and(|p| p.is_some()),
            ),
        };
        // An install in flight owns this item: a check that finishes in the
        // middle of one must not re-enable it.
        let installing = app
            .try_state::<UpdateState>()
            .is_some_and(|s| s.installing.load(Ordering::SeqCst));
        let _ = menu.update.set_text(text);
        let _ = menu.update.set_enabled(enabled && !installing);
    }
    let _ = app.emit("update-changed", status.clone());
}

/// Ask the release feed for a newer build. Never contacts the network while
/// the placeholder public key is configured.
async fn perform_update_check(app: &AppHandle) -> UpdateStatus {
    let Ok(_operation) = APP_OPERATION.try_lock() else {
        return lock(&app.state::<UpdateState>().last)
            .clone()
            .unwrap_or(UpdateStatus::Error {
                message: "An account change or update is in progress".into(),
            });
    };
    perform_update_check_inner(app).await
}

fn publish_update_status(app: &AppHandle, status: UpdateStatus) {
    *lock(&app.state::<UpdateState>().last) = Some(status.clone());
    apply_update_status(app, &status);
}

async fn perform_update_check_inner(app: &AppHandle) -> UpdateStatus {
    let current = app.package_info().version.to_string();
    let state = app.state::<UpdateState>();
    let status = if !updater_configured(&configured_pubkey(app)) {
        UpdateStatus::Unconfigured
    } else {
        let result = async {
            let updater = app
                .updater_builder()
                .timeout(Duration::from_secs(30))
                .build()
                .map_err(|e| e.to_string())?;
            updater.check().await.map_err(|e| e.to_string())
        }
        .await;
        match result {
            Ok(Some(mut update)) => {
                update.timeout = Some(Duration::from_secs(300));
                let status = UpdateStatus::Available {
                    current,
                    version: update.version.clone(),
                    notes: update.body.clone(),
                    date: update.date.map(|d| d.to_string()),
                };
                *lock(&state.pending) = Some(update);
                status
            }
            Ok(None) => UpdateStatus::UpToDate { current },
            Err(message) => UpdateStatus::Error { message },
        }
    };
    if !matches!(status, UpdateStatus::Available { .. }) {
        *lock(&state.pending) = None;
    }
    *lock(&state.last) = Some(status.clone());
    apply_update_status(app, &status);
    status
}

/// Run one install at a time. The tray item and the Status button both reach
/// `install_update`, and each caller clones the same pending `Update`, so
/// without this guard two `download_and_install` runs could replace the app
/// bundle concurrently and both ask for a restart.
async fn perform_update_install(app: &AppHandle) -> Result<(), String> {
    let _operation = APP_OPERATION
        .try_lock()
        .map_err(|_| "An account change or update check is already in progress")?;
    let _maintenance = Maintenance::begin();
    if app
        .state::<UpdateState>()
        .installing
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return Err("an update is already being installed".to_string());
    }
    if let Some(menu) = app.try_state::<TrayMenu>() {
        let _ = menu.update.set_text("Installing update…");
        let _ = menu.update.set_enabled(false);
    }
    let result = install_pending_update(app).await;
    if let Err(message) = &result {
        app.state::<UpdateState>()
            .installing
            .store(false, Ordering::SeqCst);
        publish_update_status(
            app,
            UpdateStatus::Error {
                message: message.clone(),
            },
        );
    }
    result
}

/// Download and install the pending update (checking first when there is
/// none), stop the managed `serve`, and relaunch into the new build.
async fn install_pending_update(app: &AppHandle) -> Result<(), String> {
    let pending = lock(&app.state::<UpdateState>().pending).clone();
    let update = match pending {
        Some(update) => update,
        None => match perform_update_check_inner(app).await {
            UpdateStatus::Available { .. } => lock(&app.state::<UpdateState>().pending)
                .clone()
                .ok_or("Update is no longer available")?,
            UpdateStatus::UpToDate { current } => {
                return Err(format!("Selara v{current} is already up to date"))
            }
            UpdateStatus::Unconfigured => return Err(
                "This local build has updates disabled. Install the notarized release from GitHub."
                    .into(),
            ),
            UpdateStatus::Error { message } => return Err(message),
            _ => return Err("An update is already in progress".into()),
        },
    };
    let version = update.version.clone();
    publish_update_status(
        app,
        UpdateStatus::Downloading {
            version: version.clone(),
            downloaded: 0,
            total: None,
        },
    );
    // Each notification updates the native menu and crosses the webview
    // bridge. Bound that work independently of the network chunk size.
    let mut last_progress = Instant::now();
    let mut downloaded = 0u64;
    let bytes = update
        .download(
            |count, total| {
                downloaded = downloaded.saturating_add(count as u64);
                if total != Some(downloaded) && last_progress.elapsed() < Duration::from_millis(100)
                {
                    return;
                }
                last_progress = Instant::now();
                publish_update_status(
                    app,
                    UpdateStatus::Downloading {
                        version: version.clone(),
                        downloaded,
                        total,
                    },
                );
            },
            || {},
        )
        .await
        .map_err(|e| format!("Could not verify the update download: {e}"))?;
    // download() verifies the signature AFTER its finish callback. Only this
    // successfully awaited result may pause workers or touch the installation.
    app_server::reset().await.map_err(|e| e.to_string())?;
    let handle = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let app_path = update_backup::running_app()?;
        let sup = handle.state::<Supervisor>();
        let _transition = lock(&sup.transition);
        let was_running = sup.managed_pid().is_some();
        if !was_running && serve_status().running {
            return Err(
                "Stop the externally started background service before installing this update"
                    .into(),
            );
        }
        // A blocked attempt must not leave a full app backup on every retry.
        // Keep this check and preparation in the same supervisor transition.
        let backup =
            update_backup::Backup::prepare(&app_path, &handle.package_info().version.to_string())?;
        let desired = sup.desired.swap(false, Ordering::SeqCst);
        publish_update_status(
            &handle,
            UpdateStatus::Waiting {
                version: version.clone(),
            },
        );
        if was_running {
            if let Err(error) = quiesce_serve_locked(&handle, &sup) {
                let resume = resume_serve_locked(&handle, &sup);
                sup.desired.store(desired, Ordering::SeqCst);
                return Err(format!(
                    "Could not pause active work: {error}{}",
                    resume
                        .err()
                        .map(|e| format!("; resume failed: {e}"))
                        .unwrap_or_default()
                ));
            }
            if let Err(error) = stop_serve_locked(&handle, &sup) {
                let resume = resume_serve_locked(&handle, &sup);
                sup.desired.store(desired, Ordering::SeqCst);
                return Err(format!(
                    "Could not stop the background process: {error}{}",
                    resume
                        .err()
                        .map(|e| format!("; resume failed: {e}"))
                        .unwrap_or_default()
                ));
            }
        }
        publish_update_status(
            &handle,
            UpdateStatus::Installing {
                version: version.clone(),
            },
        );
        match backup.install_archive(&version, &bytes) {
            Ok(()) => Ok(()),
            Err(failure) => {
                if failure.restored && was_running && desired {
                    if let Err(error) = start_serve_locked(&handle, &sup) {
                        return Err(format!(
                            "{}; background restart failed: {error}",
                            failure.message
                        ));
                    }
                }
                Err(failure.message)
            }
        }
    })
    .await
    .map_err(|e| format!("Update installation task failed: {e}"))??;
    // Tauri waits for ExitRequested/Exit when restarting off the main thread.
    // Those handlers stop the supervisor, so the blocking transaction must
    // return and release its transition and installation locks first. The
    // outer maintenance guard still prevents new work until this process exits.
    app.restart();
}

/// Startup + every 24 h: check in the background; `apply_update_status`
/// lights up the tray item when something is found.
fn spawn_update_checks(app: AppHandle) {
    std::thread::spawn(move || {
        std::thread::sleep(UPDATE_CHECK_STARTUP_DELAY);
        loop {
            tauri::async_runtime::block_on(perform_update_check(&app));
            std::thread::sleep(UPDATE_CHECK_INTERVAL);
        }
    });
}

#[tauri::command]
fn app_version(app: AppHandle) -> String {
    app.package_info().version.to_string()
}

/// Ask before a destructive action with a native alert attached to the
/// Settings window. The confirm button carries the action's name (for
/// example "Clear History"), as macOS alerts do, rather than OK.
#[tauri::command]
async fn confirm_action(
    app: AppHandle,
    window: tauri::Window,
    title: String,
    message: String,
    confirm_label: String,
) -> bool {
    use tauri_plugin_dialog::{MessageDialogButtons, MessageDialogKind};
    app.dialog()
        .message(message)
        .title(title)
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom(
            confirm_label,
            "Cancel".into(),
        ))
        .parent(&window)
        .blocking_show()
}

/// The macOS accent color as `#rrggbb`, so custom controls match the native
/// checkboxes and switches. WebKit's CSS `AccentColor` is always the default
/// blue inside a WKWebView, so the UI cannot read the user's choice itself.
#[tauri::command]
fn system_accent_color() -> Option<String> {
    #[cfg(target_os = "macos")]
    {
        use objc2_app_kit::{NSColor, NSColorSpace};
        let color =
            NSColor::controlAccentColor().colorUsingColorSpace(&NSColorSpace::sRGBColorSpace())?;
        let channel = |value: f64| (value.clamp(0.0, 1.0) * 255.0).round() as u8;
        Some(format!(
            "#{:02x}{:02x}{:02x}",
            channel(color.redComponent()),
            channel(color.greenComponent()),
            channel(color.blueComponent())
        ))
    }
    #[cfg(not(target_os = "macos"))]
    {
        None
    }
}

/// Run a draft command on sample text with the active provider (the model
/// override when given), through the same cleanup as a real run. Counts
/// toward Usage. Errors are user-readable.
#[tauri::command]
async fn try_command(
    prompt: String,
    text: String,
    model: Option<String>,
) -> Result<try_run::TryResult, String> {
    // A ChatGPT-backed try would start the Codex runtime while an account
    // change or update is replacing it, like the other app-server commands.
    if MAINTENANCE.load(Ordering::SeqCst) {
        return Err("An account change or update is in progress".into());
    }
    try_run::run(prompt, text, model).await
}

/// Report the version of the writing runtime staged with this app, without
/// launching a system CLI or depending on the user's PATH.
#[tauri::command]
fn bundled_codex_version() -> Option<String> {
    let metadata: Option<&str> = include!(concat!(env!("OUT_DIR"), "/bundled_codex_provenance.rs"));
    let provenance: serde_json::Value = serde_json::from_str(metadata?).ok()?;
    provenance
        .get("source_version")?
        .as_str()
        .map(str::to_owned)
}

/// The last check's result, without touching the network. Lets the Settings
/// window recover a status that was emitted before its listener was bound.
#[tauri::command]
fn update_status(app: AppHandle) -> Option<UpdateStatus> {
    lock(&app.state::<UpdateState>().last).clone()
}

#[tauri::command]
async fn check_for_updates(app: AppHandle) -> Result<UpdateStatus, String> {
    Ok(perform_update_check(&app).await)
}

#[tauri::command]
async fn install_update(app: AppHandle) -> Result<(), String> {
    perform_update_install(&app).await
}

fn show_settings<R: Runtime>(app: &tauri::AppHandle<R>) {
    if let Some(win) = app.get_webview_window("settings") {
        let _ = win.show();
        let _ = win.set_focus();
    }
}

/// Rewrites an existing login item with this build's executable and arguments.
/// The plugin only checks file existence, so initializing it alone would leave
/// legacy entries opening Settings at every login. Disabled stays disabled.
fn refresh_enabled_autostart<R: Runtime>(app: &AppHandle<R>) -> Result<bool, String> {
    let autolaunch = app.autolaunch();
    let enabled = autolaunch.is_enabled().map_err(|e| e.to_string())?;
    if enabled {
        autolaunch.enable().map_err(|e| e.to_string())?;
    }
    Ok(enabled)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_shell::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec!["--background"]),
        ))
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_process::init())
        .manage(Supervisor::default())
        .manage(UpdateState::default())
        .invoke_handler(tauri::generate_handler![
            get_config,
            save_config,
            save_config_section,
            shortcut_recording::set_shortcut_recording,
            api_key_source,
            store_api_key,
            clear_api_key,
            export_commands,
            import_commands,
            config_path,
            history_list,
            history_clear,
            history_path,
            chatgpt_auth_status,
            chatgpt_login,
            chatgpt_login_cancel,
            chatgpt_logout,
            list_chatgpt_models_cmd,
            list_provider_models_cmd,
            model_catalog_scope,
            serve_status,
            usage_summary,
            clear_usage,
            serve_start,
            serve_stop,
            serve_restart,
            serve_quiesce,
            serve_resume,
            serve_log,
            serve_supervisor_status,
            accessibility_status,
            open_accessibility_settings,
            app_version,
            bundled_codex_version,
            system_accent_color,
            confirm_action,
            cli_provider_status,
            check_for_updates,
            update_status,
            install_update,
            try_command,
            native_apps::app_icon,
            native_apps::running_apps,
            native_apps::choose_app,
            share_image::copy_png,
            share_image::save_png
        ])
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            let handle = app.handle().clone();
            let show_i = MenuItem::with_id(app, "show", "Open Settings", true, None::<&str>)?;
            let commands_menu = Submenu::with_id(app, "commands", "Commands", true)?;
            let custom_instruction_i = MenuItem::with_id(
                app,
                "custom-instruction",
                "Custom instruction…",
                false,
                None::<&str>,
            )?;
            let cancel_command_i =
                MenuItem::with_id(app, "cancel-command", "Cancel command", false, None::<&str>)?;
            let command_status_i = MenuItem::with_id(
                app,
                "command-status",
                "Loading commands…",
                false,
                None::<&str>,
            )?;
            commands_menu.append(&custom_instruction_i)?;
            commands_menu.append(&cancel_command_i)?;
            commands_menu.append(&PredefinedMenuItem::separator(app)?)?;
            commands_menu.append(&command_status_i)?;
            let start_i = MenuItem::with_id(app, "serve-start", "Start serve", true, None::<&str>)?;
            let stop_i = MenuItem::with_id(app, "serve-stop", "Stop serve", false, None::<&str>)?;
            let restart_i =
                MenuItem::with_id(app, "serve-restart", "Restart serve", false, None::<&str>)?;
            let login_checked = refresh_enabled_autostart(app.handle()).unwrap_or_else(|e| {
                app.state::<Supervisor>().push_log(format!(
                    "[supervisor] could not refresh start at login: {e}"
                ));
                app.autolaunch().is_enabled().unwrap_or(false)
            });
            let login_i = CheckMenuItem::with_id(
                app,
                "login",
                "Start at login",
                true,
                login_checked,
                None::<&str>,
            )?;
            let check_update_i = MenuItem::with_id(
                app,
                "update-check",
                "Check for updates…",
                true,
                None::<&str>,
            )?;
            let update_i =
                MenuItem::with_id(app, "update", "No update checked yet", false, None::<&str>)?;
            let quit_i = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
            let menu = Menu::with_items(
                app,
                &[
                    &show_i,
                    &commands_menu,
                    &PredefinedMenuItem::separator(app)?,
                    &start_i,
                    &stop_i,
                    &restart_i,
                    &PredefinedMenuItem::separator(app)?,
                    &login_i,
                    &PredefinedMenuItem::separator(app)?,
                    &check_update_i,
                    &update_i,
                    &PredefinedMenuItem::separator(app)?,
                    &quit_i,
                ],
            )?;
            app.manage(TrayMenu {
                start: start_i,
                stop: stop_i,
                restart: restart_i,
                login: login_i,
                update: update_i,
                commands: commands_menu,
                custom_instruction: custom_instruction_i,
                cancel_command: cancel_command_i,
                command_status: command_status_i,
                command_items: Mutex::new(Vec::new()),
            });

            refresh_command_menu_main(app.handle());

            // Keep the transparent menu-bar mark separate from the app-bundle icon.
            let tray_icon = tauri::image::Image::from_bytes(include_bytes!(
                "../../../../assets/branding/quotation-mono/template/36x36.png"
            ))?;
            let tray = TrayIconBuilder::new()
                .icon(tray_icon)
                .icon_as_template(true)
                .menu(&menu)
                .tooltip("Selara")
                .on_menu_event(move |app, event| {
                    if shortcut_recording::active()
                        && (event.id.as_ref().starts_with("command:")
                            || event.id.as_ref() == "custom-instruction")
                    {
                        return;
                    }
                    // Read this before dispatching any action that could show
                    // Settings or a custom-instruction window. The service
                    // uses it to capture the target app's selection.
                    let source_pid = frontmost_source_pid();
                    match event.id.as_ref() {
                        "show" => show_settings(app),
                        "custom-instruction" => {
                            if let Some(target_pid) = source_pid {
                                dispatch_menu_command(
                                app,
                                target_pid,
                                selara_core::desktop_protocol::ProtocolCommand::CustomInstruction {
                                    target_pid,
                                },
                            );
                            } else {
                                report_command_error(
                                    app,
                                    "Could not identify the source application",
                                );
                            }
                        }
                        "cancel-command" => cancel_active_command(app),
                        id if id.starts_with("command:") => {
                            if let (Some(target_pid), Some(command_id)) =
                                (source_pid, menu_command_id(id))
                            {
                                dispatch_menu_command(
                                    app,
                                    target_pid,
                                    selara_core::desktop_protocol::ProtocolCommand::RunCommand {
                                        command_id: command_id.to_string(),
                                        target_pid,
                                    },
                                );
                            } else {
                                report_command_error(
                                    app,
                                    "Could not identify the source application",
                                );
                            }
                        }
                        "serve-start" | "serve-stop" | "serve-restart" => {
                            // Off the main thread: stopping waits for the child.
                            let action: fn(&AppHandle) -> Result<(), String> =
                                match event.id.as_ref() {
                                    "serve-start" => start_serve,
                                    "serve-stop" => stop_serve,
                                    _ => restart_serve,
                                };
                            let app = app.clone();
                            std::thread::spawn(move || {
                                if let Err(e) = action(&app) {
                                    app.state::<Supervisor>().set_error(Some(e));
                                    notify(&app);
                                }
                            });
                        }
                        "login" => {
                            let al = app.autolaunch();
                            let result = if al.is_enabled().unwrap_or(false) {
                                al.disable()
                            } else {
                                al.enable()
                            };
                            if let Err(e) = result {
                                app.state::<Supervisor>()
                                    .push_log(format!("[supervisor] start at login: {e}"));
                            }
                            notify(app);
                        }
                        "update-check" => {
                            let app = app.clone();
                            tauri::async_runtime::spawn(async move {
                                perform_update_check(&app).await;
                            });
                        }
                        "update" => {
                            let app = app.clone();
                            tauri::async_runtime::spawn(async move {
                                if let Err(e) = perform_update_install(&app).await {
                                    app.state::<Supervisor>().push_log(format!("[updater] {e}"));
                                    let status = UpdateStatus::Error { message: e };
                                    *lock(&app.state::<UpdateState>().last) = Some(status.clone());
                                    apply_update_status(&app, &status);
                                }
                            });
                        }
                        "quit" => app.exit(0),
                        _ => {}
                    }
                })
                .on_tray_icon_event(|tray, event| {
                    if let TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    } = event
                    {
                        show_settings(tray.app_handle());
                    }
                });

            let _tray = tray.build(app)?;

            if let Some(win) = app.get_webview_window("settings") {
                #[cfg(target_os = "macos")]
                {
                    use window_vibrancy::{apply_vibrancy, NSVisualEffectMaterial};
                    let _ = apply_vibrancy(&win, NSVisualEffectMaterial::Sidebar, None, None);
                }
                #[cfg(debug_assertions)]
                {
                    win.open_devtools();
                }
                let h = handle.clone();
                win.on_window_event(move |event| {
                    if matches!(
                        event,
                        WindowEvent::Focused(false)
                            | WindowEvent::CloseRequested { .. }
                            | WindowEvent::Destroyed
                    ) {
                        shortcut_recording::release_on_blur(&h);
                    }
                    if let WindowEvent::CloseRequested { api, .. } = event {
                        api.prevent_close();
                        if let Some(w) = h.get_webview_window("settings") {
                            let _ = w.hide();
                        }
                    }
                });
            }

            // Ensure config exists on first launch.
            let _ = get_config();
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building Selara desktop")
        .run(|app, event| match event {
            #[cfg(target_os = "macos")]
            RunEvent::Reopen { .. } => show_settings(app),
            // The event loop is up: start `serve` unless one already runs.
            RunEvent::Ready => {
                // Explicit app launches should expose Settings immediately;
                // login-item launches keep Settings hidden.
                if !std::env::args_os().any(|arg| arg == "--background") {
                    show_settings(app);
                }
                let app = app.clone();
                spawn_update_checks(app.clone());
                spawn_command_menu_refreshes(app.clone());
                std::thread::spawn(move || {
                    let _ = start_serve(&app);
                });
            }
            // Take the sidecar down with us so no orphan keeps the hotkey.
            RunEvent::ExitRequested { .. } | RunEvent::Exit => {
                let _ = stop_serve(app);
            }
            _ => {}
        });
}

#[cfg(test)]
mod tests {
    use super::{
        configured_menu_accelerator, is_transport_error, menu_command_id, updater_configured,
        UPDATER_PUBKEY_PLACEHOLDER,
    };

    #[test]
    fn repeated_heartbeats_refresh_only_when_something_changed() {
        use super::{status_needs_refresh, HEARTBEAT_REFRESH};
        use selara_core::desktop_protocol::{
            AxTrust, ProtocolResponse, ServeReadiness, ServeStatus, PROTOCOL_VERSION,
        };
        use std::time::Duration;
        let status = |readiness| ServeStatus {
            version: PROTOCOL_VERSION,
            id: None,
            readiness,
            ax_trust: AxTrust::Granted,
            generation: 3,
            external: false,
        };
        let frame = |readiness| ProtocolResponse {
            version: PROTOCOL_VERSION,
            id: None,
            ok: true,
            status: status(readiness),
            error: None,
        };
        let ready = status(ServeReadiness::Ready);
        let soon = Duration::from_secs(5);

        assert!(status_needs_refresh(
            None,
            &frame(ServeReadiness::Ready),
            soon
        ));
        assert!(!status_needs_refresh(
            Some(&ready),
            &frame(ServeReadiness::Ready),
            soon
        ));
        assert!(status_needs_refresh(
            Some(&ready),
            &frame(ServeReadiness::Busy),
            soon
        ));
        assert!(status_needs_refresh(
            Some(&ready),
            &frame(ServeReadiness::Ready),
            HEARTBEAT_REFRESH
        ));
        let reply = ProtocolResponse {
            id: Some("request".into()),
            ..frame(ServeReadiness::Ready)
        };
        assert!(status_needs_refresh(Some(&ready), &reply, soon));
        let failed = ProtocolResponse {
            ok: false,
            error: Some("failed".into()),
            ..frame(ServeReadiness::Ready)
        };
        assert!(status_needs_refresh(Some(&ready), &failed, soon));
    }

    #[test]
    fn catalog_cache_separates_credentials_and_endpoints() {
        use super::{catalog_digest, catalog_key, AppConfig, ProviderAuth, ProviderKind};
        let kind = ProviderKind::OpenAiCompatible;
        let digest = |url, key| catalog_digest(kind, ProviderAuth::ApiKey, url, &[], Some(key));
        let original = digest("", "first-key");
        assert!(!original.contains("first-key"));
        assert_ne!(original, digest("", "second-key"));
        assert_ne!(original, digest("https://another.example/v1", "first-key"));
        assert_eq!(original, digest("https://api.openai.com/v1/", "first-key"));
        let mut cfg = AppConfig::default();
        cfg.provider.kind = kind;
        cfg.provider.auth = ProviderAuth::ApiKey;
        cfg.provider.base_url = "https://saved.example/v1".into();
        cfg.provider.api_key = Some("saved-key".into());
        assert!(catalog_key(&cfg, kind, "https://other.example/v1").is_none());
        assert!(catalog_key(&cfg, ProviderKind::Anthropic, "").is_none());
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn system_accent_color_is_an_srgb_hex() {
        let hex = super::system_accent_color().expect("macOS always reports an accent color");
        assert_eq!(hex.len(), 7, "{hex}");
        assert!(
            hex.starts_with('#') && hex[1..].chars().all(|c| c.is_ascii_hexdigit()),
            "{hex}"
        );
    }

    #[test]
    fn menu_command_ids_preserve_the_configured_id() {
        for command_id in [
            "proofread",
            "command:proofread",
            "command:command:proofread",
            "custom:résumé",
        ] {
            let menu_id = format!("command:{command_id}");
            assert_eq!(menu_command_id(&menu_id), Some(command_id));
        }
        assert_eq!(menu_command_id("custom-instruction"), None);
    }

    #[test]
    fn menu_accelerator_omits_empty_and_malformed_specs() {
        assert_eq!(configured_menu_accelerator(None), None);
        assert_eq!(configured_menu_accelerator(Some("  ")), None);
        assert_eq!(configured_menu_accelerator(Some("command++p")), None);
        assert_eq!(
            configured_menu_accelerator(Some("command+shift+p")),
            Some("command+shift+p".to_string())
        );
    }

    #[test]
    fn command_transport_errors_are_distinguished_from_service_refusals() {
        assert!(is_transport_error(
            "The background service did not acknowledge the request; try restarting it"
        ));
        assert!(is_transport_error(
            "The background service changed during the request"
        ));
        assert!(!is_transport_error(
            "Select text first, then run the command again"
        ));
        assert!(!is_transport_error(
            "This command is not enabled for this app"
        ));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn menu_accelerator_does_not_claim_native_edit_shortcuts() {
        for hotkey in [
            "command+z",
            "command+shift+z",
            "command+c",
            "command+x",
            "command+v",
        ] {
            assert_eq!(configured_menu_accelerator(Some(hotkey)), None, "{hotkey}");
        }
        assert_eq!(
            configured_menu_accelerator(Some("command+shift+p")),
            Some("command+shift+p".to_string())
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn legacy_login_item_migrates_without_enabling_disabled_login() {
        use std::{fs, process::Command};
        // The actual plugin writes a LaunchAgent. Isolate HOME in a child
        // process so this regression never changes the user's login items.
        if std::env::var_os("SELARA_AUTOSTART_TEST_CHILD").is_none() {
            let temporary = std::env::temp_dir().join(format!(
                "selara-autostart-test-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            fs::create_dir_all(temporary.join("Library/LaunchAgents")).unwrap();
            let status = Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "tests::legacy_login_item_migrates_without_enabling_disabled_login",
                ])
                .env("SELARA_AUTOSTART_TEST_CHILD", "1")
                .env("HOME", &temporary)
                .status()
                .unwrap();
            fs::remove_dir_all(temporary).unwrap();
            assert!(status.success());
            return;
        }
        let plist = std::path::PathBuf::from(std::env::var_os("HOME").unwrap())
            .join("Library/LaunchAgents/SelaraAutostartFixture.plist");
        fs::write(&plist, r#"<?xml version="1.0"?><plist version="1.0"><dict><key>ProgramArguments</key><array><string>/Applications/Selara.app/Contents/MacOS/selara-desktop</string></array></dict></plist>"#).unwrap();
        let app = tauri::test::mock_builder()
            .plugin(
                tauri_plugin_autostart::Builder::new()
                    .app_name("SelaraAutostartFixture")
                    .macos_launcher(tauri_plugin_autostart::MacosLauncher::LaunchAgent)
                    .arg("--background")
                    .build(),
            )
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .unwrap();
        assert!(super::refresh_enabled_autostart(app.handle()).unwrap());
        let migrated = fs::read_to_string(&plist).unwrap();
        assert!(migrated.contains("<string>--background</string>"));
        assert!(!migrated.contains("/Applications/Selara.app"));
        fs::remove_file(&plist).unwrap();
        assert!(!super::refresh_enabled_autostart(app.handle()).unwrap());
        assert!(!plist.exists());
    }

    #[test]
    fn placeholder_and_empty_pubkeys_fail_closed() {
        assert!(!updater_configured(UPDATER_PUBKEY_PLACEHOLDER));
        assert!(!updater_configured(&format!(
            "  {UPDATER_PUBKEY_PLACEHOLDER}\n"
        )));
        assert!(!updater_configured(""));
        assert!(!updater_configured("   "));
    }

    #[test]
    fn real_pubkey_is_configured() {
        // Shape of a `tauri signer generate` public key (base64 minisign).
        assert!(updater_configured(
            "dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IEFCQ0RFRgpSV1FBQkNERUY="
        ));
    }
}

#[cfg(test)]
mod update_transport_tests {
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::time::{Duration, Instant};
    use tauri_plugin_updater::UpdaterExt;

    /// Read one complete HTTP request header from an accepted fixture connection.
    fn read_request(stream: &mut TcpStream) -> Vec<u8> {
        // macOS can inherit the listener's nonblocking mode. Wait for the
        // request before replying, or the updater can reject an unsolicited response.
        stream.set_nonblocking(false).unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut request = Vec::new();
        let mut byte = [0u8; 1];
        while !request.ends_with(b"\r\n\r\n") && request.len() < 16384 {
            stream.read_exact(&mut byte).unwrap();
            request.push(byte[0]);
        }
        assert!(
            request.ends_with(b"\r\n\r\n"),
            "incomplete HTTP request headers"
        );
        request
    }

    #[test]
    fn fixture_waits_for_complete_request_on_nonblocking_stream() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut client = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut stream, _) = listener.accept().unwrap();
        // Model macOS's inherited nonblocking mode on every platform.
        stream.set_nonblocking(true).unwrap();
        let sender = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(30));
            client.write_all(b"GET /latest.json HTTP/1.1\r\n").unwrap();
            std::thread::sleep(Duration::from_millis(30));
            client.write_all(b"Host: localhost\r\n\r\n").unwrap();
        });
        let request = read_request(&mut stream);
        sender.join().unwrap();
        assert_eq!(
            request,
            b"GET /latest.json HTTP/1.1\r\nHost: localhost\r\n\r\n"
        );
    }

    #[tokio::test]
    async fn actual_updater_verifies_downloads_and_rejects_missing_tampered_or_interrupted_feeds() {
        let fixture: serde_json::Value =
            serde_json::from_str(include_str!("../tests/updater-signature.json")).unwrap();
        for scenario in ["valid", "missing", "tampered", "interrupted"] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let payload = fixture["payload"].as_str().unwrap().as_bytes().to_vec();
            let manifest = serde_json::json!({"version":"0.2.0","platforms":{"darwin-aarch64":{"url":format!("{base}/app.tar.gz"),"signature":fixture["signature"]}}}).to_string();
            let expected = payload.clone();
            let server = std::thread::spawn(move || {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut remaining = if scenario == "missing" { 1 } else { 2 };
                while remaining > 0 && Instant::now() < deadline {
                    let Ok((mut stream, _)) = listener.accept() else {
                        std::thread::sleep(Duration::from_millis(5));
                        continue;
                    };
                    let request = read_request(&mut stream);
                    let archive = String::from_utf8_lossy(&request).starts_with("GET /app.tar.gz ");
                    let (status, bytes) = if scenario == "missing" {
                        ("404 Not Found", b"missing".to_vec())
                    } else if archive && scenario == "tampered" {
                        ("200 OK", b"tampered".to_vec())
                    } else if archive {
                        ("200 OK", payload.clone())
                    } else {
                        ("200 OK", manifest.as_bytes().to_vec())
                    };
                    let size = bytes.len()
                        + if archive && scenario == "interrupted" {
                            100
                        } else {
                            0
                        };
                    write!(stream, "HTTP/1.1 {status}\r\nContent-Length: {size}\r\nContent-Type: application/json\r\nConnection: close\r\n\r\n").unwrap();
                    stream.write_all(&bytes).unwrap();
                    remaining -= 1;
                }
                assert_eq!(remaining, 0);
            });
            let mut context = tauri::test::mock_context(tauri::test::noop_assets());
            context.config_mut().plugins.0.insert("updater".into(), serde_json::json!({"dangerousInsecureTransportProtocol":true,"pubkey":fixture["publicKey"],"endpoints":[]}));
            let app = tauri::test::mock_builder()
                .plugin(
                    tauri_plugin_updater::Builder::new()
                        .pubkey(fixture["publicKey"].as_str().unwrap())
                        .build(),
                )
                .build(context)
                .unwrap();
            let updater = app
                .updater_builder()
                .target("darwin-aarch64")
                .endpoints(vec![format!("{base}/latest.json").parse().unwrap()])
                .unwrap()
                .timeout(Duration::from_secs(2))
                .build()
                .unwrap();
            let check = updater.check().await;
            if scenario == "missing" {
                assert!(check.is_err(), "missing feed must not be up to date");
            } else {
                let mut update = check.unwrap().unwrap();
                update.timeout = Some(Duration::from_secs(2));
                let result = update.download(|_, _| {}, || {}).await;
                if scenario == "valid" {
                    assert_eq!(result.unwrap(), expected);
                } else {
                    assert!(result.is_err(), "{scenario}");
                }
            }
            server.join().unwrap();
        }
    }
}
