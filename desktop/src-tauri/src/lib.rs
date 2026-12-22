use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::thread;
use tauri::{Emitter, Manager};

struct TrayState {
    toggle_item: tauri::menu::MenuItem<tauri::Wry>,
    menu: tauri::menu::Menu<tauri::Wry>,
    /// Added to the top of `menu` once a newer release is found (see `update_check`).
    update_item: std::sync::Mutex<Option<tauri::menu::MenuItem<tauri::Wry>>>,
}

#[derive(serde::Serialize)]
struct AgentStatus {
    enrolled: bool,
    tracking_active: bool,
    agent_id: String,
    public_key: String,
}

#[derive(serde::Serialize, serde::Deserialize)]
pub struct PermissionsStatus {
    pub requires_permissions: bool,
    pub accessibility: bool,
    pub screen_recording: bool,
    /// Input Monitoring (`kTCCServiceListenEvent`) — the grant rdev's HID event tap
    /// actually needs to capture global keys/clicks/scroll. Distinct from Accessibility.
    pub input_monitoring: bool,
    pub automation: bool,
}

impl PermissionsStatus {
    /// Whether the home screen's permissions banner would show: a permission is
    /// missing, or Screen Recording reads as granted while window titles come back
    /// blank. The same rule as `checkPermissionsStatus` in `main.js`. Always false
    /// where the operating system asks for no permission.
    pub fn any_missing(&self, window_titles_ok: bool) -> bool {
        let all_granted = self.input_monitoring
            && self.accessibility
            && self.screen_recording
            && window_titles_ok
            && self.automation;
        self.requires_permissions && !all_granted
    }
}

/// Live, ground-truth capture health — reflects whether telemetry is *actually*
/// being captured right now, independent of the (cache-prone) TCC preflight checks.
#[derive(serde::Serialize)]
struct CaptureHealth {
    /// The global input event tap is alive (rdev::listen has not errored out).
    input_listener_alive: bool,
    /// An input event was observed within the last few seconds.
    input_recently_seen: bool,
    /// Milliseconds since the last observed input event (-1 if none yet).
    input_idle_ms: i64,
    /// Window titles are coming back with real values. On macOS a withheld Screen
    /// Recording grant blanks them (`kCGWindowName`), which no TCC preflight reports.
    window_titles_ok: bool,
    /// The program whose typing and clicks Windows last kept from tenby10, if any.
    hidden_input_app: Option<String>,
}

mod feedback;
mod home_prompts;
mod links;
mod platform;
#[cfg(target_os = "windows")]
mod reopen;
mod update_check;
mod usage_report;

#[derive(serde::Serialize)]
struct TodayMetrics {
    average_focus: u32,
    active_minutes: u32,
    total_keystrokes: u32,
    total_clicks: u32,
    slot_scores: Vec<u32>,
    /// Start of each slot in `slot_scores`, unix seconds, same order (#157).
    slot_starts: Vec<i64>,
    total_slots: u32,
    /// Slots that cleared the focus gate and bill 10 minutes each (ADR 0012).
    billable_slots: u32,
}

/// Brings the main window back from hidden or minimized and gives it focus. Shared by
/// the tray's "Show Dashboard" item, the macOS Dock icon and a second start on Windows.
fn show_main_window(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.show();
        let _ = window.unminimize();
        let _ = window.set_focus();
    }
}

fn perform_toggle_tracking(app: &tauri::AppHandle) -> Result<bool, String> {
    let telemetry_state = app.state::<Arc<daemon::daemon::TelemetryState>>();
    let currently_enabled = telemetry_state.tracking_enabled.load(Ordering::Relaxed);
    let new_state = !currently_enabled;
    telemetry_state
        .tracking_enabled
        .store(new_state, Ordering::Relaxed);

    let new_text = if new_state {
        "Pause tenby10"
    } else {
        "Resume tenby10"
    };

    let tray_state = app.state::<TrayState>();
    let _ = tray_state.toggle_item.set_text(new_text);

    if let Some(tray) = app.tray_by_id("main_tray") {
        let active_icon_bytes = include_bytes!("../icons/32x32.png").as_slice();
        let active_icon =
            tauri::image::Image::from_bytes(active_icon_bytes).map_err(|e| e.to_string())?;
        let paused_icon =
            tauri::image::Image::from_bytes(include_bytes!("../icons/32x32_paused.png"))
                .map_err(|e| e.to_string())?;
        let new_icon = if new_state { active_icon } else { paused_icon };
        let _ = tray.set_icon(Some(new_icon));
    }

    let _ = app.emit("tracking-status-changed", new_state);

    Ok(new_state)
}

/// Tauri command: pair this device with the cloud. Generates the local keypair, exchanges
/// the pairing token + public key for the cloud agent id, and stores it.
#[tauri::command]
async fn enroll_agent(token: String) -> Result<String, String> {
    let app_home = daemon::env::get_app_home();
    let mut config_path = app_home.clone();
    config_path.push("config.json");

    // 1. Reuse the device's existing keypair on re-pair (first pair generates one). Rotating the
    //    key would orphan slots already signed under the old key, since the cloud validates
    //    signatures against the agent's registered key.
    let mut config = daemon::config::config_for_enrollment(config_path.clone(), &token);

    // 2. Exchange the token + public key for the cloud agent id.
    let base = daemon::sync::cloud_base_url();
    let agent_id = daemon::sync::enroll_with_cloud(&base, &token, &config.public_key).await?;
    config.agent_id = agent_id;

    // 3. Save config locally in ~/.tenby10/config.json.
    daemon::config::save_config(config_path, &config)
        .map_err(|err| format!("Failed to save local configuration: {}", err))?;

    Ok(format!(
        "Device linked.\n\nDevice ID: {}\nPublic key: {}",
        config.agent_id, config.public_key
    ))
}

#[tauri::command]
async fn toggle_tracking(app: tauri::AppHandle) -> Result<bool, String> {
    perform_toggle_tracking(&app)
}

#[tauri::command]
async fn get_agent_status(
    state: tauri::State<'_, Arc<daemon::daemon::TelemetryState>>,
) -> Result<AgentStatus, String> {
    let app_home = daemon::env::get_app_home();
    let mut config_path = app_home.clone();
    config_path.push("config.json");

    let mut enrolled = false;
    let mut agent_id = String::new();
    let mut public_key = String::new();
    if config_path.exists() {
        if let Ok(config) = daemon::config::load_config(config_path) {
            enrolled = !config.agent_id.is_empty();
            agent_id = config.agent_id;
            public_key = config.public_key;
        }
    }
    let tracking_active = state.tracking_enabled.load(Ordering::Relaxed);
    Ok(AgentStatus {
        enrolled,
        tracking_active,
        agent_id,
        public_key,
    })
}

#[tauri::command]
async fn get_today_metrics(
    db: tauri::State<'_, Arc<daemon::db::Database>>,
) -> Result<TodayMetrics, String> {
    let db_clone = db.inner().clone();
    let metrics = tokio::task::spawn_blocking(move || db_clone.get_today_metrics())
        .await
        .map_err(|e| format!("Task join error: {}", e))?
        .map_err(|e| format!("Database error: {}", e))?;

    let (slot_starts, slot_scores) = metrics.4.into_iter().unzip();
    Ok(TodayMetrics {
        average_focus: metrics.0,
        active_minutes: metrics.1,
        total_keystrokes: metrics.2,
        total_clicks: metrics.3,
        slot_scores,
        slot_starts,
        total_slots: metrics.5,
        billable_slots: metrics.6,
    })
}

/// Compact "home" size, in logical pixels. Must stay in step with the window
/// defaults *and* the `minWidth`/`minHeight` in `tauri.conf.json`.
const COMPACT_SIZE: (f64, f64) = (800.0, 600.0);
/// Preferred dashboard size, in logical pixels — enough for the 24×6 slot grid.
const DASHBOARD_SIZE: (f64, f64) = (1200.0, 840.0);
/// Breathing room kept between the window and the edges of the monitor work area,
/// so the expanded dashboard never looks wedged against the Dock or a screen edge.
const SCREEN_MARGIN: f64 = 24.0;

/// UI-only window preferences. Deliberately its own file rather than another field on
/// `config.json`, which belongs to the daemon and is read on the sync path.
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct WindowPreferences {
    /// Preferred dashboard size in logical pixels, as the user last left it.
    #[serde(default)]
    dashboard: Option<(f64, f64)>,
}

fn window_preferences_path() -> std::path::PathBuf {
    let mut path = daemon::env::get_app_home();
    path.push("window.json");
    path
}

fn load_preferred_dashboard_size() -> Option<(f64, f64)> {
    let raw = std::fs::read_to_string(window_preferences_path()).ok()?;
    serde_json::from_str::<WindowPreferences>(&raw)
        .ok()?
        .dashboard
}

/// Best effort on purpose: a window preference is not worth failing navigation over,
/// and the built-in default is a perfectly good fallback.
fn save_preferred_dashboard_size(size: (f64, f64)) {
    if let Ok(raw) = serde_json::to_string_pretty(&WindowPreferences {
        dashboard: Some(size),
    }) {
        let _ = std::fs::write(window_preferences_path(), raw);
    }
}

#[derive(Default)]
struct DashboardWindowInner {
    /// Where the compact window sat before the dashboard expanded it, so leaving the
    /// dashboard puts it back exactly where the user had it.
    compact: Option<(tauri::PhysicalPosition<i32>, tauri::PhysicalSize<u32>)>,
    /// The inner size `resize_and_center` actually applied on the way in. Leaving the
    /// dashboard only records a new preference when the size differs from this —
    /// otherwise a size we clamped to fit a small screen would come back as the user's
    /// stated preference on every screen after it.
    applied: Option<tauri::PhysicalSize<u32>>,
    /// Preferred dashboard size in logical pixels, mirrored from `window.json`.
    preferred: Option<(f64, f64)>,
    /// Whether `preferred` has been read from disk yet this run.
    loaded: bool,
}

#[derive(Default)]
struct DashboardWindow(std::sync::Mutex<DashboardWindowInner>);

impl DashboardWindow {
    /// Poison-tolerant: a panic elsewhere should not permanently wedge navigation.
    fn lock(&self) -> std::sync::MutexGuard<'_, DashboardWindowInner> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Work out the inner size and outer position for a `target`-logical-pixel window
/// centred on a monitor work area. Pure geometry, all physical pixels, in tauri's
/// top-left-origin screen space — split out from `resize_and_center` so the unit
/// conversions and clamps can be tested without a live window.
///
/// The work area already excludes the menu bar and Dock, so clamping to it is what
/// keeps a 1200×840 dashboard usable on a 1280×800 display. `chrome` is the title
/// bar / frame thickness: `set_size` speaks inner size but `set_position` speaks
/// outer position, so it is the outer rect that has to be fitted and centred.
fn fit_centered(
    target: (f64, f64),
    scale: f64,
    chrome: (u32, u32),
    area_position: (i32, i32),
    area_size: (u32, u32),
) -> ((u32, u32), (i32, i32)) {
    let to_physical = |logical: f64| (logical * scale).round() as u32;
    let margin = to_physical(SCREEN_MARGIN) * 2;

    let available_w = area_size.0.saturating_sub(margin + chrome.0);
    let available_h = area_size.1.saturating_sub(margin + chrome.1);

    // Never go under the window's own minimum: the OS would refuse the shrink and the
    // centring maths would then be based on a size the window never actually took.
    let width = to_physical(target.0)
        .min(available_w)
        .max(to_physical(COMPACT_SIZE.0));
    let height = to_physical(target.1)
        .min(available_h)
        .max(to_physical(COMPACT_SIZE.1));

    let outer_w = (width + chrome.0) as i32;
    let outer_h = (height + chrome.1) as i32;
    let position = (
        area_position.0 + (area_size.0 as i32 - outer_w) / 2,
        area_position.1 + (area_size.1 as i32 - outer_h) / 2,
    );

    ((width, height), position)
}

/// Resize `window` to `target` logical pixels and centre it on the work area of the
/// monitor it is currently on.
///
/// The placement is computed here rather than delegated to `WebviewWindow::center`
/// on purpose. On macOS that call lands on `NSWindow.center`, which runs straight
/// away on the main thread while tao applies `set_size` *asynchronously* on the main
/// dispatch queue. So the window gets centred at its old size and only then grows —
/// and because `setContentSize:` pins the frame's bottom-left corner, it expands up
/// and to the right, ending up off-centre and often under the menu bar. (`NSWindow`
/// also centres above the vertical middle by design.) Issuing `set_size` and
/// `set_position` back to back keeps both on that same queue, in order, so the window
/// lands where we asked for it.
fn resize_and_center(
    window: &tauri::WebviewWindow,
    target: (f64, f64),
) -> Result<tauri::PhysicalSize<u32>, String> {
    let outer = window.outer_size().map_err(|e| e.to_string())?;
    let inner = window.inner_size().map_err(|e| e.to_string())?;
    let chrome = (
        outer.width.saturating_sub(inner.width),
        outer.height.saturating_sub(inner.height),
    );

    // `current_monitor` is what makes this behave on a multi-monitor desk: the window
    // expands on the screen it is already on, not always the primary.
    let monitor = window
        .current_monitor()
        .map_err(|e| e.to_string())?
        .or(window.primary_monitor().map_err(|e| e.to_string())?);

    let Some(monitor) = monitor else {
        // No monitor to fit against (headless / hot-unplugged): take the size as asked
        // and leave the window where it is rather than guessing at a position.
        let scale = window.scale_factor().map_err(|e| e.to_string())?;
        let size = tauri::PhysicalSize::new(
            (target.0 * scale).round() as u32,
            (target.1 * scale).round() as u32,
        );
        window
            .set_size(tauri::Size::Physical(size))
            .map_err(|e| e.to_string())?;
        return Ok(size);
    };

    let area = monitor.work_area();
    let ((width, height), (x, y)) = fit_centered(
        target,
        monitor.scale_factor(),
        chrome,
        (area.position.x, area.position.y),
        (area.size.width, area.size.height),
    );

    let size = tauri::PhysicalSize::new(width, height);
    window
        .set_size(tauri::Size::Physical(size))
        .map_err(|e| e.to_string())?;
    window
        .set_position(tauri::Position::Physical(tauri::PhysicalPosition::new(
            x, y,
        )))
        .map_err(|e| e.to_string())?;

    Ok(size)
}

/// Resize the main window when entering/leaving the in-window activity dashboard.
/// The dashboard renders as a view *inside* the existing window (no browser, no
/// second OS window); it just needs more room than the compact metrics home.
///
/// Entering expands to the user's preferred dashboard size — or the built-in default
/// the first time — clamped to the screen and centred. Leaving puts the window back
/// exactly where the compact view was, and records the dashboard size if the user
/// resized it by hand.
#[tauri::command]
async fn set_dashboard_mode(
    app: tauri::AppHandle,
    dashboard_window: tauri::State<'_, DashboardWindow>,
    expand: bool,
) -> Result<(), String> {
    let Some(window) = app.get_webview_window("main") else {
        return Ok(());
    };

    if expand {
        let target = {
            let mut state = dashboard_window.lock();
            if !state.loaded {
                state.preferred = load_preferred_dashboard_size();
                state.loaded = true;
            }
            if let (Ok(position), Ok(size)) = (window.outer_position(), window.inner_size()) {
                state.compact = Some((position, size));
            }
            state.preferred.unwrap_or(DASHBOARD_SIZE)
        };

        let applied = resize_and_center(&window, target)?;
        dashboard_window.lock().applied = Some(applied);
    } else {
        let (compact, applied) = {
            let mut state = dashboard_window.lock();
            (state.compact.take(), state.applied.take())
        };

        remember_hand_resize(&window, &dashboard_window, applied);

        match compact {
            // Same ordering rule as `resize_and_center`: size first, then position.
            Some((position, size)) => {
                window
                    .set_size(tauri::Size::Physical(size))
                    .map_err(|e| e.to_string())?;
                window
                    .set_position(tauri::Position::Physical(position))
                    .map_err(|e| e.to_string())?;
            }
            None => {
                resize_and_center(&window, COMPACT_SIZE)?;
            }
        }
    }

    Ok(())
}

/// Persist the dashboard size if the user dragged the window to a size of their own.
///
/// Comparing against `applied` — what `resize_and_center` actually set on the way in —
/// rather than against the default is the point: on a screen too small for the
/// preferred size we hand the window a clamped size, and saving *that* would quietly
/// shrink the dashboard everywhere from then on. A couple of pixels of slack absorbs
/// rounding through the logical/physical conversion.
fn remember_hand_resize(
    window: &tauri::WebviewWindow,
    dashboard_window: &DashboardWindow,
    applied: Option<tauri::PhysicalSize<u32>>,
) {
    let (Some(applied), Ok(current), Ok(scale)) =
        (applied, window.inner_size(), window.scale_factor())
    else {
        return;
    };

    let resized =
        applied.width.abs_diff(current.width) > 2 || applied.height.abs_diff(current.height) > 2;
    if !resized {
        return;
    }

    let preferred = (
        (current.width as f64 / scale).round(),
        (current.height as f64 / scale).round(),
    );

    let mut state = dashboard_window.lock();
    if state.preferred != Some(preferred) {
        state.preferred = Some(preferred);
        save_preferred_dashboard_size(preferred);
    }
}

/// Recent slot summaries for the dashboard (newest first).
#[tauri::command]
async fn dashboard_slots(
    db: tauri::State<'_, Arc<daemon::db::Database>>,
) -> Result<Vec<daemon::db::SlotSummaryView>, String> {
    let db_clone = db.inner().clone();
    tokio::task::spawn_blocking(move || db_clone.get_recent_slot_summaries(1000))
        .await
        .map_err(|e| format!("Task join error: {}", e))?
        .map_err(|e| format!("Database error: {}", e))
}

/// Slot windows that have raw minute logs but no aggregated summary yet
/// (i.e. the slot is still in progress / pending evaluation).
#[tauri::command]
async fn dashboard_pending_slots(
    db: tauri::State<'_, Arc<daemon::db::Database>>,
) -> Result<Vec<i64>, String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let current_slot_start = now - (now % 600);

    let db_clone = db.inner().clone();
    tokio::task::spawn_blocking(move || db_clone.get_unaggregated_slots(current_slot_start))
        .await
        .map_err(|e| format!("Task join error: {}", e))?
        .map_err(|e| format!("Database error: {}", e))
}

/// The daily work notes (ADR 0019) covering `[from, to)`, latest revision per day,
/// withdrawn days omitted. Empty when the user has no AI configured — the dashboard
/// renders that as an invitation rather than an error.
#[tauri::command]
async fn dashboard_work_notes(
    db: tauri::State<'_, Arc<daemon::db::Database>>,
    from: i64,
    to: i64,
) -> Result<Vec<daemon::db::WorkSummary>, String> {
    let db_clone = db.inner().clone();
    tokio::task::spawn_blocking(move || db_clone.get_work_summaries(from, to))
        .await
        .map_err(|e| format!("Task join error: {}", e))?
        .map_err(|e| format!("Database error: {}", e))
}

/// Notes held up on their way to the verified link (#176): how many days, and the
/// oldest. Drives the dashboard notice.
#[derive(serde::Serialize)]
struct NoteSyncStatus {
    held_up_days: u32,
    oldest_day: Option<i64>,
}

/// Whether daily notes are failing to upload. Read from the notes themselves, so it
/// needs no record of the last sync attempt and survives a restart. A machine that is
/// not enrolled has no link to upload to, and reports nothing held up.
#[tauri::command]
async fn work_note_sync_status(
    db: tauri::State<'_, Arc<daemon::db::Database>>,
) -> Result<NoteSyncStatus, String> {
    let db_clone = db.inner().clone();
    tokio::task::spawn_blocking(move || {
        let mut config_path = daemon::env::get_app_home();
        config_path.push("config.json");
        let config = daemon::config::load_config(config_path).unwrap_or_default();
        if config.agent_id.is_empty() {
            return Ok(NoteSyncStatus {
                held_up_days: 0,
                oldest_day: None,
            });
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
            .unwrap_or(0);
        let (held_up_days, oldest_day) = db_clone
            .overdue_unsent_notes(
                now,
                daemon::sync::SUMMARY_CORRECTION_WINDOW_SECS,
                daemon::sync::NOTE_UPLOAD_OVERDUE_SECS,
            )
            .map_err(|e| format!("Database error: {}", e))?;
        Ok(NoteSyncStatus {
            held_up_days,
            oldest_day,
        })
    })
    .await
    .map_err(|e| format!("Task join error: {}", e))?
}

/// The private daily debriefs covering `[from, to)` (#113). Local-only data:
/// this command is the only reader, and nothing in the sync path can reach the
/// table it comes from.
#[tauri::command]
async fn dashboard_debriefs(
    db: tauri::State<'_, Arc<daemon::db::Database>>,
    from: i64,
    to: i64,
) -> Result<Vec<daemon::db::DailyDebriefView>, String> {
    let db_clone = db.inner().clone();
    tokio::task::spawn_blocking(move || db_clone.get_daily_debriefs(from, to))
        .await
        .map_err(|e| format!("Task join error: {}", e))?
        .map_err(|e| format!("Database error: {}", e))
}

/// Exempt one day's debrief from the retention sweep, or hand it back.
#[tauri::command]
async fn debrief_set_kept(
    db: tauri::State<'_, Arc<daemon::db::Database>>,
    day_start: i64,
    kept: bool,
) -> Result<(), String> {
    let db_clone = db.inner().clone();
    tokio::task::spawn_blocking(move || db_clone.set_debrief_kept(day_start, kept))
        .await
        .map_err(|e| format!("Task join error: {}", e))?
        .map_err(|e| format!("Database error: {}", e))
}

/// Remove one keyword from `distracting_apps` — the debrief's "not a
/// distraction" control. Affects how future minutes are classified; scored
/// slots keep the verdicts they were signed under.
#[tauri::command]
async fn remove_distracting_keyword(keyword: String) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        let mut config_path = daemon::env::get_app_home();
        config_path.push("config.json");
        let mut config = daemon::config::load_config(config_path.clone())?;
        let needle = keyword.trim().to_lowercase();
        if needle.is_empty() {
            return Err("no keyword given".to_string());
        }
        let kept: Vec<&str> = config
            .distracting_apps
            .split(',')
            .map(|s| s.trim())
            .filter(|s| !s.is_empty() && s.to_lowercase() != needle)
            .collect();
        config.distracting_apps = kept.join(", ");
        daemon::config::save_config(config_path, &config)
    })
    .await
    .map_err(|err| format!("keyword removal panicked: {err}"))?
}

/// Whether note generation is live right now: the user's own AI is configured and
/// notes are not opted out. Drives the dashboard's empty state, so the invitation
/// only appears to people who would actually gain something by acting on it.
#[tauri::command]
async fn work_notes_enabled() -> Result<bool, String> {
    // Off the async runtime: `get_llm_provider` builds a `reqwest::blocking::Client`,
    // which blocks waiting on its own runtime. Doing that inside a tokio context panics
    // the worker mid-command, and Tauri then neither resolves nor rejects the call — so
    // the dashboard's `await invoke('work_notes_enabled')` hung forever and every render
    // and event handler behind it never ran (#107). Only reachable with a provider
    // configured, since `get_llm_provider` returns early before building a client.
    tokio::task::spawn_blocking(|| {
        let mut config_path = daemon::env::get_app_home();
        config_path.push("config.json");
        let config = daemon::config::load_config(config_path).unwrap_or_default();
        // The shared predicate, not a second copy of the rule. This one had drifted: it
        // still omitted the engine-mode gate (#96), so it answered "notes on" for a
        // `static` install that will never receive one.
        daemon::daemon::work_notes_enabled(
            &config.engine_mode,
            config.disable_work_summaries,
            daemon::llm::get_llm_provider(&config).is_some(),
        )
    })
    .await
    .map_err(|err| format!("work-notes check panicked: {err}"))
}

/// Classified minute-by-minute activity for a single 10-minute slot.
#[tauri::command]
async fn dashboard_slot_details(
    db: tauri::State<'_, Arc<daemon::db::Database>>,
    start: i64,
) -> Result<Vec<daemon::db::SlotMinuteDetailView>, String> {
    let db_clone = db.inner().clone();
    tokio::task::spawn_blocking(move || db_clone.get_slot_minute_details(start))
        .await
        .map_err(|e| format!("Task join error: {}", e))?
        .map_err(|e| format!("Database error: {}", e))
}

/// Export minute logs as CSV via a native save dialog. Returns the saved path,
/// or `None` if the user cancelled the dialog.
#[tauri::command]
async fn export_dashboard_csv(
    app: tauri::AppHandle,
    db: tauri::State<'_, Arc<daemon::db::Database>>,
    range: String,
    start: Option<i64>,
    end: Option<i64>,
) -> Result<Option<String>, String> {
    let range_for_name = range.clone();
    let db_clone = db.inner().clone();
    let csv =
        tokio::task::spawn_blocking(move || db_clone.export_minute_logs_csv(&range, start, end))
            .await
            .map_err(|e| format!("Task join error: {}", e))?
            .map_err(|e| format!("Database error: {}", e))?;

    use tauri_plugin_dialog::DialogExt;
    let file_path = app
        .dialog()
        .file()
        .add_filter("CSV", &["csv"])
        .set_file_name(format!("tenby10_logs_{}.csv", range_for_name))
        .blocking_save_file();

    let Some(file_path) = file_path else {
        // User cancelled the save dialog.
        return Ok(None);
    };

    let path = file_path.into_path().map_err(|e| e.to_string())?;
    std::fs::write(&path, csv).map_err(|e| e.to_string())?;
    Ok(Some(path.to_string_lossy().to_string()))
}

/// Everything the settings form needs to render itself — and nothing else.
///
/// The Ed25519 signing key is deliberately absent: it never crosses the IPC
/// boundary into the webview at all, so no amount of markup injection in that
/// window can read it. Stealing it would mean forging the ledger this product
/// exists to sell. The BYOK API key is absent for the same reason, replaced by
/// [`Self::llm_api_key_set`] so the form can say "a key is saved" without
/// holding one. `enrollment_token` is left out too: the form never shows it, and
/// what is not sent cannot leak.
///
/// See AUDIT.md gap G2.
#[derive(serde::Serialize)]
struct RedactedAgentConfig {
    agent_id: String,
    public_key: String,
    distracting_apps: String,
    productive_apps: String,
    meeting_apps: String,
    engine_mode: String,
    llm_provider: String,
    /// Whether a BYOK API key is stored in the OS keychain. The value itself is
    /// write-only (see [`AgentConfigUpdate::llm_api_key`]) and is never returned.
    llm_api_key_set: bool,
    llm_base_url: String,
    llm_model: String,
    llm_prompt: String,
    summary_prompt: String,
    disable_work_summaries: bool,
    enforce_synthetic_detection: bool,
    disable_update_check: bool,
    share_usage_counts: bool,
}

impl From<&daemon::config::AgentConfig> for RedactedAgentConfig {
    fn from(config: &daemon::config::AgentConfig) -> Self {
        Self {
            agent_id: config.agent_id.clone(),
            public_key: config.public_key.clone(),
            distracting_apps: config.distracting_apps.clone(),
            productive_apps: config.productive_apps.clone(),
            meeting_apps: config.meeting_apps.clone(),
            engine_mode: config.engine_mode.clone(),
            llm_provider: config.llm_provider.clone(),
            llm_api_key_set: !config.llm_api_key.is_empty(),
            llm_base_url: config.llm_base_url.clone(),
            llm_model: config.llm_model.clone(),
            llm_prompt: config.llm_prompt.clone(),
            summary_prompt: config.summary_prompt.clone(),
            disable_work_summaries: config.disable_work_summaries,
            enforce_synthetic_detection: config.enforce_synthetic_detection,
            disable_update_check: config.disable_update_check,
            share_usage_counts: config.share_usage_counts,
        }
    }
}

/// The fields the settings form owns, as the form sends them.
///
/// This payload structurally cannot carry the signing key — that is the point.
/// [`save_agent_config`] merges it into the stored configuration, so identity and
/// secrets survive a save because nothing in the message could have expressed
/// them in the first place.
#[derive(serde::Deserialize)]
struct AgentConfigUpdate {
    distracting_apps: String,
    productive_apps: String,
    meeting_apps: String,
    engine_mode: String,
    llm_provider: String,
    /// Write-only: the BYOK API key only ever travels app → backend, never back.
    /// `None` (omitted, or JSON `null`) keeps whatever is in the keychain, which
    /// is what an untouched field means now that the form never receives the
    /// stored value. `Some("")` deletes it. `Some(key)` replaces it.
    #[serde(default)]
    llm_api_key: Option<String>,
    llm_base_url: String,
    llm_model: String,
    llm_prompt: String,
    summary_prompt: String,
    disable_work_summaries: bool,
}

fn agent_config_path() -> std::path::PathBuf {
    let mut config_path = daemon::env::get_app_home();
    config_path.push("config.json");
    config_path
}

#[tauri::command]
async fn get_agent_config() -> Result<RedactedAgentConfig, String> {
    daemon::config::load_config(agent_config_path())
        .map(|config| RedactedAgentConfig::from(&config))
}

/// Fold a settings update into an already-loaded configuration, returning the
/// secrets the user asked to delete.
///
/// Everything absent from `update` is left exactly as it was, which is what keeps
/// `private_key`, `agent_id`, `public_key` and `enrollment_token` intact across a
/// save. `llm_api_key` is the one secret the form can write, and only when it
/// actually says so.
fn apply_settings_update(
    config: &mut daemon::config::AgentConfig,
    update: AgentConfigUpdate,
) -> daemon::config::ClearSecrets {
    config.distracting_apps = update.distracting_apps;
    config.productive_apps = update.productive_apps;
    config.meeting_apps = update.meeting_apps;
    config.engine_mode = update.engine_mode;
    config.llm_provider = update.llm_provider;
    config.llm_base_url = update.llm_base_url;
    config.llm_model = update.llm_model;
    config.llm_prompt = update.llm_prompt;
    config.summary_prompt = update.summary_prompt;
    config.disable_work_summaries = update.disable_work_summaries;

    let mut clear = daemon::config::ClearSecrets::NONE;
    if let Some(api_key) = update.llm_api_key {
        // This form is the only place that can tell an emptied field from an
        // untouched one — an untouched field sends `None` — so it is the only place
        // that may ask for a stored secret to be deleted.
        clear.llm_api_key = api_key.is_empty();
        config.llm_api_key = api_key;
    }
    clear
}

/// Path-parameterised form of [`save_agent_config`], so the merge can be tested
/// without pointing the whole app at a temp directory.
fn save_agent_config_at(
    config_path: std::path::PathBuf,
    update: AgentConfigUpdate,
) -> Result<(), String> {
    let mut config = daemon::config::load_config(config_path.clone())?;
    let clear = apply_settings_update(&mut config, update);
    daemon::config::save_config_clearing(config_path, &config, clear)
}

/// The endpoint and model each provider actually calls when the user leaves
/// those settings blank. The UI reads them from here rather than carrying its
/// own copy, so the form can never advertise a model the daemon doesn't use.
#[derive(serde::Serialize)]
struct LlmProviderDefaults {
    provider: String,
    base_url: String,
    model: String,
}

#[tauri::command]
async fn get_llm_provider_defaults() -> Result<Vec<LlmProviderDefaults>, String> {
    Ok(["openai", "anthropic", "gemini"]
        .iter()
        .filter_map(|provider| {
            daemon::llm::provider_defaults(provider).map(|(base_url, model)| LlmProviderDefaults {
                provider: provider.to_string(),
                base_url: base_url.to_string(),
                model: model.to_string(),
            })
        })
        .collect())
}

/// How long a prompt may be before it can no longer be synced. The form reads it from
/// here rather than carrying its own copy, so the length it enforces can never drift from
/// the length `save_config` accepts.
#[tauri::command]
async fn get_max_prompt_bytes() -> Result<usize, String> {
    Ok(daemon::config::MAX_PROMPT_BYTES)
}

#[tauri::command]
async fn save_agent_config(new_config: AgentConfigUpdate) -> Result<(), String> {
    save_agent_config_at(agent_config_path(), new_config)
}

/// The newer release found by the update check, if any, for the in-app banner.
#[tauri::command]
fn get_available_update(
    state: tauri::State<'_, update_check::UpdateState>,
) -> Option<update_check::AvailableUpdate> {
    state.0.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Opens the release page of the update found. The URL is the one the app built
/// from the version, never one passed in from the window.
#[tauri::command]
fn open_update_page(app: tauri::AppHandle) -> Result<(), String> {
    update_check::open_release_page(&app)
}

/// Opens one of the app's fixed addresses in the browser or mail app. The window
/// names the link; the address comes from [`links::Link`], never from the window.
#[tauri::command]
fn open_link(app: tauri::AppHandle, link: links::Link) -> Result<(), String> {
    links::open(&app, link)
}

/// The one optional card the home screen shows, if any. Decided in
/// [`home_prompts::choose_card`]; the window only shows what it is told.
#[tauri::command]
async fn get_home_card(
    db: tauri::State<'_, Arc<daemon::db::Database>>,
) -> Result<Option<home_prompts::HomeCard>, String> {
    let db = db.inner().clone();
    tokio::task::spawn_blocking(move || {
        let state = home_prompts::load(&home_prompts::state_path());
        let usage_on = usage_report::usage_report_enabled(&agent_config_path());
        // The count only matters while the feedback card is still to come.
        let active_days = if state.feedback_card_done {
            0
        } else {
            db.count_active_days(0)
                .map_err(|e| format!("Database error: {e}"))?
        };
        Ok(home_prompts::choose_card(&state, usage_on, active_days))
    })
    .await
    .map_err(|e| format!("Task join error: {e}"))?
}

/// Ends the feedback card for good: "Star on GitHub", "No thanks", or the mail link
/// from the feedback form. A confirmed send ends it in [`send_feedback`].
#[tauri::command]
async fn finish_feedback_card() -> Result<(), String> {
    tokio::task::spawn_blocking(|| {
        home_prompts::update(&home_prompts::state_path(), |state| {
            state.feedback_card_done = true;
        })
        .map(|_| ())
    })
    .await
    .map_err(|e| format!("Task join error: {e}"))?
}

/// The body the feedback form would send now, built by [`feedback::feedback_body`],
/// the same function the request uses. For "See exactly what is sent".
#[tauri::command]
fn preview_feedback(app: tauri::AppHandle, input: feedback::FeedbackInput) -> String {
    feedback::feedback_body(&app.package_info().version.to_string(), &input)
}

/// Sends the feedback form, once, on the person's press. A confirmed send also ends
/// the feedback card, wherever the form was opened from.
#[tauri::command]
async fn send_feedback(
    app: tauri::AppHandle,
    input: feedback::FeedbackInput,
) -> Result<feedback::Outcome, String> {
    let version = app.package_info().version.to_string();
    let outcome = feedback::send(&version, &input).await;
    if outcome == feedback::Outcome::Sent {
        let _ = tokio::task::spawn_blocking(|| {
            home_prompts::update(&home_prompts::state_path(), |state| {
                state.feedback_card_done = true;
            })
        })
        .await;
    }
    Ok(outcome)
}

/// What Settings shows about the usage report: whether it is on, the exact body that
/// would go now, and when one last went.
#[derive(serde::Serialize)]
struct UsageReportStatus {
    enabled: bool,
    /// Built by [`usage_report::report_body`], the same function the request uses.
    body: String,
    /// When the server last confirmed a report, unix seconds.
    last_sent_at: Option<i64>,
    /// When the last request was made, unix seconds; 0 = never.
    last_attempt_at: i64,
}

#[tauri::command]
async fn get_usage_report_status(
    app: tauri::AppHandle,
    db: tauri::State<'_, Arc<daemon::db::Database>>,
    telemetry: tauri::State<'_, Arc<daemon::daemon::TelemetryState>>,
) -> Result<UsageReportStatus, String> {
    let version = app.package_info().version.to_string();
    let db = db.inner().clone();
    let telemetry = telemetry.inner().clone();
    tokio::task::spawn_blocking(move || {
        let config_path = agent_config_path();
        let now = usage_report::now_secs();
        let facts = usage_report::gather_facts(&version, &config_path, &db, &telemetry, now);
        let record = usage_report::read_record(&usage_report::record_path());
        UsageReportStatus {
            enabled: usage_report::usage_report_enabled(&config_path),
            body: usage_report::report_body(&facts),
            last_sent_at: record.last_sent_at,
            last_attempt_at: record.last_attempt_at,
        }
    })
    .await
    .map_err(|e| format!("Task join error: {e}"))
}

/// Saves the usage report switch on its own, marks the home screen question as
/// answered, and on a "yes" wakes the report loop so the first report goes now.
async fn save_usage_choice(
    wake: &usage_report::UsageReportWake,
    enabled: Option<bool>,
) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        if let Some(enabled) = enabled {
            let path = agent_config_path();
            let mut config = daemon::config::load_config(path.clone())?;
            config.share_usage_counts = enabled;
            daemon::config::save_config(path, &config)?;
        }
        home_prompts::update(&home_prompts::state_path(), |state| {
            state.usage_question_answered = true;
        })
        .map(|_| ())
    })
    .await
    .map_err(|e| format!("Task join error: {e}"))??;
    if enabled == Some(true) {
        wake.0.notify_one();
    }
    Ok(())
}

/// The "Share usage counts" switch in Settings → Connect.
#[tauri::command]
async fn set_usage_report_enabled(
    wake: tauri::State<'_, usage_report::UsageReportWake>,
    enabled: bool,
) -> Result<(), String> {
    save_usage_choice(&wake, Some(enabled)).await
}

/// The home screen question. "Share" turns the report on; "No thanks" leaves the
/// setting as it is, which is off.
#[tauri::command]
async fn answer_usage_question(
    wake: tauri::State<'_, usage_report::UsageReportWake>,
    share: bool,
) -> Result<(), String> {
    save_usage_choice(&wake, share.then_some(true)).await
}

/// The "Check for updates" switch. Saved on its own, so it takes effect without the
/// rest of the settings form.
#[tauri::command]
async fn set_update_check_enabled(enabled: bool) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        let path = agent_config_path();
        let mut config = daemon::config::load_config(path.clone())?;
        config.disable_update_check = !enabled;
        daemon::config::save_config(path, &config)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[tauri::command]
async fn check_permissions() -> Result<PermissionsStatus, String> {
    platform::check_permissions()
}

/// Ground-truth capture health, independent of the cache-prone TCC preflight checks.
/// This is what actually tells the user whether telemetry is being captured.
#[tauri::command]
async fn get_capture_health(
    state: tauri::State<'_, Arc<daemon::daemon::TelemetryState>>,
) -> Result<CaptureHealth, String> {
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let last_ms = state.last_input_event_ms.load(Ordering::Relaxed);
    let input_idle_ms = if last_ms == 0 { -1 } else { now_ms - last_ms };

    // Re-derive title health from a fresh window read rather than trusting the
    // cache-prone TCC preflight (issue #6). Reads window metadata only — no pixels
    // are captured anywhere in this process (ADR 0018). Internally throttled, so
    // polling every 10s is cheap; still off the UI thread as it touches the OS.
    let probe_state = state.inner().clone();
    let window_titles_ok =
        tauri::async_runtime::spawn_blocking(move || probe_state.refresh_window_title_health())
            .await
            .map_err(|err| format!("Window title health probe failed to run: {}", err))?;

    Ok(CaptureHealth {
        input_listener_alive: state.input_listener_alive.load(Ordering::Relaxed),
        // Consider input "recently seen" if an event arrived in the last 5 seconds.
        input_recently_seen: (0..=5_000).contains(&input_idle_ms),
        input_idle_ms,
        window_titles_ok,
        hidden_input_app: state.hidden_input_app.lock().unwrap().clone(),
    })
}

#[tauri::command]
async fn open_accessibility_settings(app: tauri::AppHandle) -> Result<(), String> {
    platform::open_accessibility_settings(&app)
}

#[tauri::command]
async fn open_input_monitoring_settings(app: tauri::AppHandle) -> Result<(), String> {
    platform::open_input_monitoring_settings(&app)
}

#[tauri::command]
async fn open_screen_recording_settings(app: tauri::AppHandle) -> Result<(), String> {
    platform::open_screen_recording_settings(&app)
}

#[tauri::command]
async fn open_automation_settings(app: tauri::AppHandle) -> Result<(), String> {
    platform::open_automation_settings(&app)
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    // Before the lock: data from an earlier Windows build may have to move first, and an
    // older version that is still running is then found by its own lock.
    daemon::env::prepare_app_home();

    // 0. Ensure single instance per environment
    let app_home = daemon::env::get_app_home();
    let mut lock_path = app_home.clone();
    lock_path.push("tenby10.lock");

    // Ensure directory exists
    let _ = std::fs::create_dir_all(&app_home);

    let lock_file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)
        .expect("Failed to open lock file");

    use fs2::FileExt;
    if lock_file.try_lock_exclusive().is_err() {
        // Two copies would write to one database, so this one always exits.
        #[cfg(target_os = "windows")]
        if reopen::request_window(&app_home) {
            println!("tenby10 is already running. Showing its window.");
            std::process::exit(0);
        }
        eprintln!("[ERROR] Another instance of tenby10 is already running in this environment.");
        std::process::exit(1);
    }

    // Keep lock_file alive for the duration of the process
    // We can do this by leaking it or moving it into the Tauri state
    Box::leak(Box::new(lock_file));

    #[cfg(target_os = "windows")]
    let reopen_requests = reopen::ReopenRequests::listen(&app_home);

    // Bootstrap the background telemetry daemon

    let mut db_path = app_home.clone();
    db_path.push("tenby10.db");

    println!("Tauri starting Telemetry Core Database at {:?}", db_path);
    let db =
        Arc::new(daemon::db::Database::new(db_path).expect("Failed to initialize SQLite database"));

    // No local HTTP server is started here (#40). The activity dashboard renders
    // inside the app window from `#[tauri::command]` IPC, so the Axum server no
    // longer backs any view — leaving it running would keep a loopback port open
    // that nothing consumes. The standalone `daemon` binary can still opt into it
    // for triage; see `daemon::dashboard::start_dashboard_server`.

    let state = Arc::new(daemon::daemon::TelemetryState::new());

    // Start global keyboard/mouse listeners
    daemon::daemon::start_input_listener(state.clone());

    // Start daemon loop in a background thread so Tauri doesn't block the UI!
    let daemon_state = state.clone();
    let db_for_daemon = db.clone();
    thread::spawn(move || {
        daemon::daemon::start_daemon_loop(db_for_daemon, daemon_state);
    });

    let db_for_setup = db.clone();
    let state_for_setup = state.clone();

    // Start Tauri GUI app
    tauri::Builder::default()
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_dialog::init())
        .manage(state.clone())
        .manage(db.clone())
        .manage(DashboardWindow::default())
        .manage(update_check::UpdateState::default())
        .manage(usage_report::UsageReportWake::default())
        .invoke_handler(tauri::generate_handler![
            enroll_agent,
            toggle_tracking,
            get_agent_status,
            get_today_metrics,
            set_dashboard_mode,
            dashboard_slots,
            dashboard_pending_slots,
            dashboard_slot_details,
            dashboard_work_notes,
            work_note_sync_status,
            dashboard_debriefs,
            debrief_set_kept,
            remove_distracting_keyword,
            work_notes_enabled,
            export_dashboard_csv,
            get_agent_config,
            save_agent_config,
            get_llm_provider_defaults,
            get_max_prompt_bytes,
            get_available_update,
            open_update_page,
            open_link,
            get_home_card,
            finish_feedback_card,
            preview_feedback,
            send_feedback,
            get_usage_report_status,
            set_usage_report_enabled,
            answer_usage_question,
            set_update_check_enabled,
            check_permissions,
            get_capture_health,
            open_accessibility_settings,
            open_input_monitoring_settings,
            open_screen_recording_settings,
            open_automation_settings
        ])
        .on_window_event(|window, event| match event {
            tauri::WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                let _ = window.hide();
            }
            // When the OS window regains focus, tell the frontend to refresh. The
            // WebView's setInterval is throttled by macOS App Nap while the window is
            // backgrounded, so metrics freeze until it is looked at again. This native
            // focus signal fires reliably where the DOM `window` focus event does not.
            tauri::WindowEvent::Focused(true) => {
                let _ = window.emit("window-focused", ());
            }
            _ => {}
        })
        .setup(move |app| {
            let active_icon_bytes = include_bytes!("../icons/128x128.png").as_slice();

            let active_icon =
                tauri::image::Image::from_bytes(active_icon_bytes).expect("Failed to create icon");

            let tray_icon_bytes = include_bytes!("../icons/32x32.png").as_slice();
            let tray_icon = tauri::image::Image::from_bytes(tray_icon_bytes)
                .expect("Failed to create tray icon");

            let _paused_icon =
                tauri::image::Image::from_bytes(include_bytes!("../icons/32x32_paused.png"))
                    .expect("Failed to create paused icon");

            if daemon::env::is_dev() {
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.set_title("tenby10 (Dev)");
                    let _ = window.set_icon(active_icon.clone());
                }
            }
            let title_suffix = if daemon::env::is_dev() { " (Dev)" } else { "" };
            let exit_suffix = if daemon::env::is_dev() { " (Dev)" } else { "" };

            let toggle_item = tauri::menu::MenuItem::with_id(
                app,
                "toggle_tracking",
                "Pause tenby10",
                true,
                None::<&str>,
            )?;
            let show_item = tauri::menu::MenuItem::with_id(
                app,
                "show_window",
                format!("Show Dashboard{}", title_suffix),
                true,
                None::<&str>,
            )?;
            let exit_item = tauri::menu::MenuItem::with_id(
                app,
                "exit",
                format!("Exit tenby10{}", exit_suffix),
                true,
                None::<&str>,
            )?;

            let tray_menu = tauri::menu::Menu::with_items(
                app,
                &[
                    &toggle_item,
                    &show_item,
                    &tauri::menu::PredefinedMenuItem::separator(app)?,
                    &exit_item,
                ],
            )?;

            app.manage(TrayState {
                toggle_item: toggle_item.clone(),
                menu: tray_menu.clone(),
                update_item: std::sync::Mutex::new(None),
            });

            let _tray = tauri::tray::TrayIconBuilder::with_id("main_tray")
                .icon(tray_icon.clone())
                .menu(&tray_menu)
                .show_menu_on_left_click(true)
                .on_menu_event(move |app, event| match event.id.as_ref() {
                    "toggle_tracking" => {
                        let _ = perform_toggle_tracking(app);
                    }
                    "show_window" => show_main_window(app),
                    update_check::TRAY_ITEM_ID => {
                        let _ = update_check::open_release_page(app);
                    }
                    "exit" => {
                        app.exit(0);
                    }
                    _ => {}
                })
                .build(app)?;

            // Starting the app again while it runs brings its window back (reopen.rs).
            #[cfg(target_os = "windows")]
            if let Some(requests) = reopen_requests {
                let handle = app.handle().clone();
                thread::spawn(move || {
                    while requests.wait() {
                        show_main_window(&handle);
                    }
                });
            }

            tauri::async_runtime::spawn(update_check::run(
                app.handle().clone(),
                agent_config_path(),
            ));

            // The install week is settled on the first launch with this build, so it
            // stays the same whether or not the usage report is ever switched on.
            let db_for_week = db_for_setup.clone();
            tauri::async_runtime::spawn_blocking(move || {
                let earliest = db_for_week.earliest_record().ok().flatten();
                home_prompts::ensure_install_week(
                    &home_prompts::state_path(),
                    earliest,
                    usage_report::now_secs(),
                );
            });

            tauri::async_runtime::spawn(usage_report::run(
                app.package_info().version.to_string(),
                agent_config_path(),
                db_for_setup.clone(),
                state_for_setup.clone(),
                app.state::<usage_report::UsageReportWake>().0.clone(),
            ));

            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            // Closing the window only hides it, so a click on the Dock icon arrives as
            // a reopen request with nothing visible. Show the window, as the tray does.
            #[cfg(target_os = "macos")]
            if let tauri::RunEvent::Reopen { .. } = event {
                show_main_window(app);
            }
            #[cfg(not(target_os = "macos"))]
            let _ = (app, event);
        });
}

/// The settings form no longer sees the signing key, so nothing on the round trip
/// can put it back: every save reaches `save_config` carrying whatever the load
/// found, and a signing key lost on the way orphans every slot the ledger already
/// carries. The daemon holds the guard that makes that safe (#109) — these tests
/// check this crate's half, that a save asks to delete only what the user emptied.
/// Read them as a safety interlock, not as coverage.
#[cfg(test)]
mod settings_save_tests {
    use super::{save_agent_config_at, AgentConfigUpdate, RedactedAgentConfig};
    use daemon::config::{load_config, save_config, AgentConfig};
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::sync::{Mutex, MutexGuard, Once};

    static INIT_KEYCHAIN: Once = Once::new();
    static COUNTER: AtomicU32 = AtomicU32::new(0);
    /// One process-wide store keyed by service + account, exactly like the real
    /// thing — so every test in here writes to the same two slots. Serialise them
    /// rather than let cargo's thread pool interleave a save with another test's
    /// assertion.
    static KEYCHAIN: Mutex<()> = Mutex::new(());
    static STORE: Mutex<Option<HashMap<String, Vec<u8>>>> = Mutex::new(None);

    /// A stand-in keychain that actually remembers what was written to it.
    ///
    /// `keyring::mock` cannot be used here: it hands out a fresh, empty credential
    /// per `Entry::new`, so a value written through one entry is invisible to the
    /// next one — which would make "the stored key survived" pass whether or not it
    /// did. These tests exist to catch a *deleted* signing key, so the store has to
    /// distinguish "still there" from "gone", and that needs real persistence keyed
    /// by service and account.
    #[derive(Debug)]
    struct StoreCredential(String);

    impl keyring::credential::CredentialApi for StoreCredential {
        fn set_secret(&self, secret: &[u8]) -> keyring::Result<()> {
            let mut store = STORE.lock().unwrap_or_else(|e| e.into_inner());
            store
                .get_or_insert_with(HashMap::new)
                .insert(self.0.clone(), secret.to_vec());
            Ok(())
        }

        fn get_secret(&self) -> keyring::Result<Vec<u8>> {
            let store = STORE.lock().unwrap_or_else(|e| e.into_inner());
            match store.as_ref().and_then(|s| s.get(&self.0)) {
                Some(secret) => Ok(secret.clone()),
                None => Err(keyring::Error::NoEntry),
            }
        }

        fn delete_credential(&self) -> keyring::Result<()> {
            let mut store = STORE.lock().unwrap_or_else(|e| e.into_inner());
            match store.as_mut().and_then(|s| s.remove(&self.0)) {
                Some(_) => Ok(()),
                None => Err(keyring::Error::NoEntry),
            }
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }
    }

    #[derive(Debug)]
    struct StoreBuilder;

    impl keyring::credential::CredentialBuilderApi for StoreBuilder {
        fn build(
            &self,
            _target: Option<&str>,
            service: &str,
            user: &str,
        ) -> keyring::Result<Box<keyring::Credential>> {
            Ok(Box::new(StoreCredential(format!("{service}\u{0}{user}"))))
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn persistence(&self) -> keyring::credential::CredentialPersistence {
            keyring::credential::CredentialPersistence::ProcessOnly
        }
    }

    /// Route keychain access to the in-process store so tests never touch — or
    /// prompt for — the real OS keychain.
    fn keychain() -> MutexGuard<'static, ()> {
        INIT_KEYCHAIN.call_once(|| {
            keyring::set_default_credential_builder(Box::new(StoreBuilder));
        });
        KEYCHAIN
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn temp_config_path() -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let mut path = std::env::temp_dir();
        path.push(format!(
            "tenby10_desktop_cfg_test_{}_{}.json",
            std::process::id(),
            n
        ));
        path
    }

    /// An enrolled device: identity and both secrets stored the way the app stores
    /// them (keychain for the secrets, sanitized JSON on disk).
    fn enrolled(path: &PathBuf) -> AgentConfig {
        let mut config = daemon::config::generate_enrollment_keys("tok");
        config.agent_id = "agent_under_test".to_string();
        config.llm_provider = "openai".to_string();
        config.llm_api_key = "sk-the-users-own-key".to_string();
        save_config(path.clone(), &config).expect("the baseline save should succeed");
        config
    }

    /// What the settings form sends: rules and prompts, no secrets, `llm_api_key`
    /// left as `None` because the user did not touch the field.
    fn settings_only_update() -> AgentConfigUpdate {
        AgentConfigUpdate {
            distracting_apps: "youtube".to_string(),
            productive_apps: "vscode".to_string(),
            meeting_apps: "zoom".to_string(),
            engine_mode: "llm".to_string(),
            llm_provider: "anthropic".to_string(),
            llm_api_key: None,
            llm_base_url: String::new(),
            llm_model: String::new(),
            llm_prompt: daemon::config::default_llm_prompt(),
            summary_prompt: daemon::config::default_summary_prompt(),
            disable_work_summaries: false,
        }
    }

    /// The one that matters. A save carrying no secrets must leave the keychain
    /// entries exactly as they were — the signing key above all, since losing it
    /// orphans the ledger it signed.
    #[test]
    fn a_save_without_secrets_leaves_the_keychain_intact() {
        let _guard = keychain();
        let path = temp_config_path();
        let before = enrolled(&path);

        save_agent_config_at(path.clone(), settings_only_update())
            .expect("the save should succeed");

        let after = load_config(path.clone()).expect("the config should still load");
        assert_eq!(
            after.private_key, before.private_key,
            "the signing key must survive a settings save"
        );
        assert_eq!(
            after.llm_api_key, before.llm_api_key,
            "an untouched API key field must keep the stored key"
        );
        // Identity the form never sees is preserved for the same reason.
        assert_eq!(after.public_key, before.public_key);
        assert_eq!(after.agent_id, "agent_under_test");
        assert_eq!(after.enrollment_token, before.enrollment_token);
        // And the settings the form *did* send actually landed.
        assert_eq!(after.productive_apps, "vscode");
        assert_eq!(after.engine_mode, "llm");
        assert_eq!(after.llm_provider, "anthropic");

        let _ = std::fs::remove_file(&path);
    }

    /// A settings save made while `config.json` happens to be absent. `load_config`
    /// used to skip the keychain overlay on that path, so this exact sequence handed
    /// `save_config` an empty `private_key` and deleted a live signing key. Both ends
    /// of that are fixed in the daemon now (#109); this holds the app-level behaviour
    /// those two fixes exist for.
    #[test]
    fn a_save_with_no_config_file_still_keeps_a_stored_signing_key() {
        let _guard = keychain();
        let path = temp_config_path();
        let before = enrolled(&path);
        std::fs::remove_file(&path).expect("the config file should exist to be removed");

        save_agent_config_at(path.clone(), settings_only_update())
            .expect("the save should succeed");

        let after = load_config(path.clone()).expect("the config should load");
        assert_eq!(
            after.private_key, before.private_key,
            "a missing config.json must not cost the user their signing key"
        );

        let _ = std::fs::remove_file(&path);
    }

    /// Clearing the field is the one way the form deletes a stored API key — and it
    /// must still be the only secret that moves.
    #[test]
    fn clearing_the_api_key_deletes_only_the_api_key() {
        let _guard = keychain();
        let path = temp_config_path();
        let before = enrolled(&path);

        let update = AgentConfigUpdate {
            llm_api_key: Some(String::new()),
            ..settings_only_update()
        };
        save_agent_config_at(path.clone(), update).expect("the save should succeed");

        let after = load_config(path.clone()).expect("the config should load");
        assert!(
            after.llm_api_key.is_empty(),
            "an emptied field must remove the stored key"
        );
        assert_eq!(
            after.private_key, before.private_key,
            "clearing the API key must not touch the signing key"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn a_typed_api_key_replaces_the_stored_one() {
        let _guard = keychain();
        let path = temp_config_path();
        let before = enrolled(&path);

        let update = AgentConfigUpdate {
            llm_api_key: Some("sk-a-brand-new-key".to_string()),
            ..settings_only_update()
        };
        save_agent_config_at(path.clone(), update).expect("the save should succeed");

        let after = load_config(path.clone()).expect("the config should load");
        assert_eq!(after.llm_api_key, "sk-a-brand-new-key");
        assert_eq!(after.private_key, before.private_key);

        let _ = std::fs::remove_file(&path);
    }

    /// A rejected save must not half-apply: the API key is written by the same
    /// `save_config` call that validates the prompts, so a refusal leaves both alone.
    #[test]
    fn a_rejected_save_changes_no_secret() {
        let _guard = keychain();
        let path = temp_config_path();
        let before = enrolled(&path);

        let update = AgentConfigUpdate {
            llm_prompt: "x".repeat(daemon::config::MAX_PROMPT_BYTES + 1),
            llm_api_key: Some("sk-should-never-land".to_string()),
            ..settings_only_update()
        };
        save_agent_config_at(path.clone(), update)
            .expect_err("an over-long prompt must be refused");

        let after = load_config(path.clone()).expect("the config should load");
        assert_eq!(after.llm_api_key, before.llm_api_key);
        assert_eq!(after.private_key, before.private_key);

        let _ = std::fs::remove_file(&path);
    }

    /// The reason all of the above is safe to rely on: the webview is never sent a
    /// secret it could hand back. Asserted on the serialized JSON, since that is
    /// what actually crosses the IPC boundary.
    #[test]
    fn the_redacted_config_carries_no_secret_over_ipc() {
        let mut config = daemon::config::generate_enrollment_keys("tok_secret");
        config.llm_api_key = "sk-super-secret-key".to_string();
        let private_key = config.private_key.clone();
        assert!(!private_key.is_empty());

        let json = serde_json::to_string(&RedactedAgentConfig::from(&config))
            .expect("the redacted config should serialize");

        assert!(
            !json.contains(&private_key),
            "the signing key must never cross into the webview: {json}"
        );
        assert!(
            !json.contains("private_key"),
            "not even the field should exist: {json}"
        );
        assert!(
            !json.contains("sk-super-secret-key"),
            "the API key value must never cross into the webview: {json}"
        );
        assert!(
            !json.contains("tok_secret"),
            "the enrollment token is not the form's business either: {json}"
        );
        // What the form does get: enough to say "a key is saved".
        assert!(json.contains("\"llm_api_key_set\":true"), "was: {json}");

        config.llm_api_key = String::new();
        let json = serde_json::to_string(&RedactedAgentConfig::from(&config)).expect("serializes");
        assert!(json.contains("\"llm_api_key_set\":false"), "was: {json}");
    }
}

#[cfg(test)]
mod window_geometry_tests {
    use super::{fit_centered, COMPACT_SIZE, DASHBOARD_SIZE, SCREEN_MARGIN};

    /// Title bar thickness in physical pixels for a given scale factor.
    fn chrome(scale: f64) -> (u32, u32) {
        (0, (28.0 * scale) as u32)
    }

    /// The outer window must land fully inside the work area, and the gaps left and
    /// right (top and bottom) must match — that is what "centred" has to mean here.
    fn assert_centered_inside(
        (width, height): (u32, u32),
        (x, y): (i32, i32),
        chrome: (u32, u32),
        area_position: (i32, i32),
        area_size: (u32, u32),
    ) {
        let outer_w = (width + chrome.0) as i32;
        let outer_h = (height + chrome.1) as i32;

        let left = x - area_position.0;
        let right = (area_position.0 + area_size.0 as i32) - (x + outer_w);
        let top = y - area_position.1;
        let bottom = (area_position.1 + area_size.1 as i32) - (y + outer_h);

        assert!(
            left >= 0 && right >= 0,
            "overflows horizontally: {left}/{right}"
        );
        assert!(
            top >= 0 && bottom >= 0,
            "overflows vertically: {top}/{bottom}"
        );
        // Odd leftovers make one side a pixel wider; anything more is not centred.
        assert!(
            (left - right).abs() <= 1,
            "off-centre horizontally: {left}/{right}"
        );
        assert!(
            (top - bottom).abs() <= 1,
            "off-centre vertically: {top}/{bottom}"
        );
    }

    /// 14" MacBook Pro, 1512×982 logical at 2x, menu bar taken off the top. The
    /// dashboard fits at its full preferred size and sits dead centre.
    #[test]
    fn retina_laptop_keeps_the_preferred_size() {
        let area_position = (0, 74); // menu bar, physical
        let area_size = (3024, 1890);
        let (size, position) =
            fit_centered(DASHBOARD_SIZE, 2.0, chrome(2.0), area_position, area_size);

        assert_eq!(size, (2400, 1680), "1200x840 logical at 2x");
        assert_centered_inside(size, position, chrome(2.0), area_position, area_size);
    }

    /// 1280×800 at 1x — the case the old code got wrong. 840 points tall plus a title
    /// bar does not fit under the menu bar, so the height has to give.
    #[test]
    fn short_screen_clamps_height_instead_of_overflowing() {
        let area_position = (0, 25);
        let area_size = (1280, 775);
        let (size, position) =
            fit_centered(DASHBOARD_SIZE, 1.0, chrome(1.0), area_position, area_size);

        assert!(
            size.1 < DASHBOARD_SIZE.1 as u32,
            "height should be clamped, got {}",
            size.1
        );
        assert_eq!(size.0, DASHBOARD_SIZE.0 as u32, "width still fits");
        assert_centered_inside(size, position, chrome(1.0), area_position, area_size);

        // The margin is honoured, not eaten, when clamping.
        let gap = position.1 - area_position.1;
        assert!(gap >= SCREEN_MARGIN as i32, "margin collapsed: {gap}");
    }

    /// A work area too small even for the compact window: the clamp must not drive the
    /// request below `minWidth`/`minHeight`, which the OS would refuse anyway — that
    /// would leave the centring maths based on a size the window never took.
    #[test]
    fn never_requests_less_than_the_window_minimum() {
        let (size, _) = fit_centered(DASHBOARD_SIZE, 1.0, chrome(1.0), (0, 0), (700, 500));

        assert_eq!(size.0, COMPACT_SIZE.0 as u32);
        assert_eq!(size.1, COMPACT_SIZE.1 as u32);
    }

    /// Each axis clamps on its own: a wide-but-short work area gives up height only.
    #[test]
    fn clamps_each_axis_independently() {
        let (size, _) = fit_centered(DASHBOARD_SIZE, 1.0, chrome(1.0), (0, 0), (900, 640));

        assert_eq!(
            size.0, 852,
            "width follows the work area, still above the minimum"
        );
        assert_eq!(
            size.1, COMPACT_SIZE.1 as u32,
            "height bottoms out at the minimum"
        );
    }

    /// A monitor to the left of the primary has a negative origin. The window has to
    /// follow the work area rather than centring on the global origin.
    #[test]
    fn centers_on_a_secondary_monitor_with_negative_origin() {
        let area_position = (-2560, -140);
        let area_size = (2560, 1400);
        let (size, position) =
            fit_centered(DASHBOARD_SIZE, 1.0, chrome(1.0), area_position, area_size);

        assert!(
            position.0 < 0,
            "should stay on the left-hand monitor, got x={}",
            position.0
        );
        assert_centered_inside(size, position, chrome(1.0), area_position, area_size);
    }

    /// A remembered size from a roomier monitor must still be fitted to the screen the
    /// window is actually on, rather than reopening off the bottom of it.
    #[test]
    fn remembered_size_larger_than_the_screen_is_clamped() {
        let area_position = (0, 25);
        let area_size = (1440, 875);
        let remembered = (1900.0, 1200.0);
        let (size, position) = fit_centered(remembered, 1.0, chrome(1.0), area_position, area_size);

        assert!(size.0 < remembered.0 as u32 && size.1 < remembered.1 as u32);
        assert_centered_inside(size, position, chrome(1.0), area_position, area_size);
    }

    /// `window.json` is written by us but read back after upgrades, so it has to
    /// survive a missing field rather than throwing the preference away on a parse
    /// error and silently reverting to the default.
    #[test]
    fn window_preferences_round_trip() {
        let raw = serde_json::to_string(&super::WindowPreferences {
            dashboard: Some((1400.0, 900.0)),
        })
        .expect("serialises");
        let parsed: super::WindowPreferences = serde_json::from_str(&raw).expect("parses");
        assert_eq!(parsed.dashboard, Some((1400.0, 900.0)));

        let empty: super::WindowPreferences = serde_json::from_str("{}").expect("parses empty");
        assert_eq!(empty.dashboard, None);
    }

    /// Collapsing back to the compact size is the same computation, so it centres too.
    #[test]
    fn compact_size_is_centered_as_well() {
        let area_position = (0, 74);
        let area_size = (3024, 1890);
        let (size, position) =
            fit_centered(COMPACT_SIZE, 2.0, chrome(2.0), area_position, area_size);

        assert_eq!(size, (1600, 1200));
        assert_centered_inside(size, position, chrome(2.0), area_position, area_size);
    }
}

#[cfg(test)]
mod blocking_boundary_tests {
    /// #107: `get_llm_provider` builds a `reqwest::blocking::Client`, which blocks
    /// waiting on its own runtime. Constructing one on the async runtime panics the
    /// tokio worker mid-command, and Tauri then neither resolves nor rejects the
    /// call — so the dashboard's `await invoke('work_notes_enabled')` hung forever
    /// and every render and handler behind it never ran.
    ///
    /// This asserts the safe shape rather than the bug: the probe belongs on a
    /// blocking thread. Written as a `#[tokio::test]` on purpose — the async
    /// context is the whole point, and the same body called directly here would
    /// reproduce the panic.
    ///
    /// Uses a loopback base URL so the provider resolves without an API key and
    /// without reading the OS keychain, which would make this test prompt or hang
    /// depending on the machine it runs on.
    #[tokio::test]
    async fn test_provider_probe_runs_off_the_async_runtime() {
        let mut config = daemon::config::AgentConfig {
            llm_provider: "openai".to_string(),
            llm_base_url: "http://localhost:11434/v1".to_string(),
            ..Default::default()
        };
        config.engine_mode = "llm".to_string();

        let enabled = tokio::task::spawn_blocking(move || {
            daemon::daemon::work_notes_enabled(
                &config.engine_mode,
                config.disable_work_summaries,
                daemon::llm::get_llm_provider(&config).is_some(),
            )
        })
        .await
        .expect("the provider probe must not panic on a blocking thread");

        assert!(
            enabled,
            "engine llm + a loopback provider + notes not disabled means notes are on"
        );
    }
}

#[cfg(test)]
mod permissions_tests {
    use super::PermissionsStatus;

    fn all_granted() -> PermissionsStatus {
        PermissionsStatus {
            requires_permissions: true,
            accessibility: true,
            screen_recording: true,
            input_monitoring: true,
            automation: true,
        }
    }

    /// The usage report's `opened` stage rests on this, so it must match the home
    /// screen banner: any missing permission, or blank titles behind a green Screen
    /// Recording, counts as missing.
    #[test]
    fn missing_permissions_match_the_home_screen_banner() {
        assert!(!all_granted().any_missing(true));
        assert!(
            all_granted().any_missing(false),
            "blank titles count as missing"
        );
        for unset in 0..4 {
            let mut status = all_granted();
            match unset {
                0 => status.accessibility = false,
                1 => status.screen_recording = false,
                2 => status.input_monitoring = false,
                _ => status.automation = false,
            }
            assert!(status.any_missing(true), "permission {unset}");
        }
        let windows = PermissionsStatus {
            requires_permissions: false,
            ..all_granted()
        };
        assert!(
            !windows.any_missing(false),
            "nothing to grant, nothing missing"
        );
    }
}
