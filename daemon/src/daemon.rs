use crate::db::Database;
use std::collections::{BTreeMap, HashMap};

use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Shared telemetry state for capturing inputs.
pub struct TelemetryState {
    pub keystroke_count: AtomicU32,
    pub mouse_click_count: AtomicU32,
    pub scroll_event_count: AtomicU32,
    pub mouse_distance: Mutex<f64>,
    pub last_mouse_pos: Mutex<Option<(f64, f64)>>,
    // For entropy analysis (Milestone 2)
    pub mouse_positions: Mutex<Vec<(f64, f64, i64)>>, // (x, y, timestamp_ms)
    pub keystroke_intervals: Mutex<Vec<i64>>,         // timing intervals in ms
    pub last_keystroke_time: Mutex<Option<Instant>>,
    pub tracking_enabled: AtomicBool,
    /// Ground-truth capture health (see [`crate`] docs / issue #61).
    /// True while the rdev input event tap is alive; set false if `listen` errors out.
    pub input_listener_alive: AtomicBool,
    /// Unix-ms timestamp of the last input event actually observed (0 = none yet).
    pub last_input_event_ms: AtomicI64,
    /// Whether window titles are actually readable right now (ADR 0018).
    ///
    /// On macOS `kCGWindowName` is silently withheld when Screen Recording is not
    /// granted, so titles arrive empty while the app name still resolves — the
    /// telemetry looks alive but every title is blank. This flag is derived from
    /// the real title stream, not from a TCC preflight (which caches a stale
    /// `true` after a revocation, issue #6).
    pub window_titles_ok: AtomicBool,
    /// Consecutive observations where a frontmost app was identified but its title
    /// came back empty. A single blank title is normal (some windows have none);
    /// a run of them is the redaction fingerprint. See [`TITLE_UNREADABLE_STRIKES`].
    pub empty_title_streak: AtomicU32,
    /// Unix-ms timestamp of the last title-readability observation (0 = none yet).
    /// Throttles [`TelemetryState::refresh_window_title_health`].
    pub last_title_check_ms: AtomicI64,
    /// The program whose input Windows last kept from tenby10 (see [`crate::hidden_input`]).
    /// In memory only.
    pub hidden_input_app: Mutex<Option<String>>,
}

/// Rolling anti-automation window sizes (ADR 0002 addendum). Anti-automation
/// heuristics need to see across minutes to spot low-rate periodicity, so the
/// interval/position buffers are NOT cleared each minute — they keep the most
/// recent N samples and bound memory by trimming the oldest.
const KEY_INTERVAL_WINDOW: usize = 256;
const MOUSE_POSITION_WINDOW: usize = 512;

/// Minimum gap between title-readability probes. The settings UI polls capture
/// health every 10s; a probe is one cheap window-metadata read (no pixels), so
/// this simply avoids doing it on every poll.
const TITLE_PROBE_MIN_GAP_MS: i64 = 10_000;

/// Consecutive blank-title observations before titles are reported unreadable.
/// A single blank title is legitimate (some windows genuinely have none), but
/// under a withheld Screen Recording grant *every* title is blank, so a short
/// run separates the two without false-alarming on one odd window.
const TITLE_UNREADABLE_STRIKES: u32 = 3;

/// Whether a fresh title probe is due. Split out from the probe itself so the
/// throttle is unit-testable without a window server.
fn title_probe_due(last_check_ms: i64, now_ms: i64) -> bool {
    // Never checked yet, or the clock jumped backwards (sleep/timezone) — probe.
    last_check_ms == 0 || now_ms < last_check_ms || now_ms - last_check_ms >= TITLE_PROBE_MIN_GAP_MS
}

/// Current wall-clock time in Unix milliseconds.
fn now_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Keep only the most recent `max` elements of `v`, dropping the oldest.
fn trim_front<T>(v: &mut Vec<T>, max: usize) {
    if v.len() > max {
        let excess = v.len() - max;
        v.drain(0..excess);
    }
}

impl Default for TelemetryState {
    fn default() -> Self {
        Self::new()
    }
}

impl TelemetryState {
    pub fn new() -> Self {
        TelemetryState {
            keystroke_count: AtomicU32::new(0),
            mouse_click_count: AtomicU32::new(0),
            scroll_event_count: AtomicU32::new(0),
            mouse_distance: Mutex::new(0.0),
            last_mouse_pos: Mutex::new(None),
            mouse_positions: Mutex::new(Vec::new()),
            keystroke_intervals: Mutex::new(Vec::new()),
            last_keystroke_time: Mutex::new(None),
            tracking_enabled: AtomicBool::new(true),
            // Start pessimistic: only flip true once the tap / capture actually works.
            input_listener_alive: AtomicBool::new(false),
            last_input_event_ms: AtomicI64::new(0),
            // Optimistic: titles are readable everywhere except a macOS machine
            // with the grant withheld, and the first observation lands seconds
            // after start — starting false would flash a false alarm every launch.
            window_titles_ok: AtomicBool::new(true),
            empty_title_streak: AtomicU32::new(0),
            last_title_check_ms: AtomicI64::new(0),
            hidden_input_app: Mutex::new(None),
        }
    }

    /// Fold one minute into the hidden-input notice. `hidden` is asked only when nothing
    /// was counted. Counted input in the named program ends the notice.
    pub fn record_hidden_input(&self, app: &str, had_input: bool, hidden: impl FnOnce() -> bool) {
        let mut named = self.hidden_input_app.lock().unwrap();
        if had_input {
            if named.as_deref() == Some(app) {
                *named = None;
            }
        } else if hidden() {
            *named = Some(app.to_string());
        }
    }

    /// Fold one title observation into the health signal.
    ///
    /// `identified_app` is false when no frontmost window could be read at all
    /// (an empty desktop, a fullscreen space in transition) — that says nothing
    /// about permissions, so it neither scores a strike nor clears the streak.
    pub fn record_title_observation(&self, identified_app: bool, title_present: bool, now_ms: i64) {
        self.last_title_check_ms.store(now_ms, Ordering::Relaxed);
        if !identified_app {
            return;
        }
        if title_present {
            self.empty_title_streak.store(0, Ordering::Relaxed);
            self.window_titles_ok.store(true, Ordering::Relaxed);
            return;
        }
        let streak = self.empty_title_streak.fetch_add(1, Ordering::Relaxed) + 1;
        if streak >= TITLE_UNREADABLE_STRIKES {
            self.window_titles_ok.store(false, Ordering::Relaxed);
        }
    }

    /// Re-derive title-readability from a fresh window read, throttled to at most
    /// one probe per [`TITLE_PROBE_MIN_GAP_MS`]. Returns the freshest value known.
    ///
    /// Reads window metadata only — no pixels are captured anywhere in this
    /// process (ADR 0018). This is the ground-truth replacement for the old screen
    /// capture probe: it measures the thing the product actually consumes.
    pub fn refresh_window_title_health(&self) -> bool {
        let now_ms = now_unix_ms();
        if !title_probe_due(self.last_title_check_ms.load(Ordering::Relaxed), now_ms) {
            return self.window_titles_ok.load(Ordering::Relaxed);
        }
        let (identified_app, title_present) = probe_active_window_title();
        self.record_title_observation(identified_app, title_present, now_ms);
        self.window_titles_ok.load(Ordering::Relaxed)
    }

    /// Reset the per-minute counters for the next minute slot. The rolling
    /// anti-automation buffers (`mouse_positions`, `keystroke_intervals`)
    /// intentionally persist across minutes — see [`Self::clear_entropy_window`].
    pub fn reset_minute(&self) {
        self.keystroke_count.store(0, Ordering::Relaxed);
        self.mouse_click_count.store(0, Ordering::Relaxed);
        self.scroll_event_count.store(0, Ordering::Relaxed);
        *self.mouse_distance.lock().unwrap() = 0.0;
    }

    /// Record an inter-key interval into the rolling anti-automation window.
    fn record_key_interval(&self, delta_ms: i64) {
        let mut buf = self.keystroke_intervals.lock().unwrap();
        buf.push(delta_ms);
        trim_front(&mut buf, KEY_INTERVAL_WINDOW);
    }

    /// Record a cursor position into the rolling anti-automation window.
    fn record_mouse_position(&self, x: f64, y: f64, ts_ms: i64) {
        let mut buf = self.mouse_positions.lock().unwrap();
        buf.push((x, y, ts_ms));
        trim_front(&mut buf, MOUSE_POSITION_WINDOW);
    }

    /// Drop the rolling anti-automation history. Called when tracking is paused
    /// or the machine is locked/asleep so a resume starts from a clean window
    /// rather than stitching pre-gap samples to post-gap ones.
    pub fn clear_entropy_window(&self) {
        self.mouse_positions.lock().unwrap().clear();
        self.keystroke_intervals.lock().unwrap().clear();
    }
}

/// Query the active application name and window title.
pub fn get_active_window() -> (String, String) {
    let (app, title, _) = read_active_window();
    (app, title)
}

/// Read the frontmost window, returning `(app_name, title, raw_title_present)`.
///
/// The third element is the health signal that the app-name fallback below would
/// otherwise hide: on macOS a withheld Screen Recording grant makes
/// `kCGWindowName` come back empty while `kCGWindowOwnerName` still resolves, so
/// "we identified the app but got no title" is the fingerprint of redacted
/// titles rather than of a genuinely untitled window.
fn read_active_window() -> (String, String, bool) {
    match active_win_pos_rs::get_active_window() {
        Ok(window) => {
            let raw_title_present = !window.title.trim().is_empty();
            let app_name = if window.app_name.trim().is_empty() {
                "Unknown".to_string()
            } else {
                window.app_name
            };
            let title = if raw_title_present {
                window.title
            } else {
                app_name.clone() // Fallback to app name if title is empty
            };
            (app_name, title, raw_title_present)
        }
        Err(_) => ("Unknown".to_string(), "Unknown".to_string(), false),
    }
}

/// One title-readability observation: `(identified_app, title_present)`.
/// Window metadata only — nothing is captured or stored.
fn probe_active_window_title() -> (bool, bool) {
    let (app, _, raw_title_present) = read_active_window();
    (app != "Unknown", raw_title_present)
}

/// Start the global input event listener thread using rdev.
pub fn start_input_listener(state: Arc<TelemetryState>) {
    thread::spawn(move || {
        // Kept alive for the error path below; `state` itself is moved into the callback.
        let listener_state = state.clone();
        let callback = move |event: rdev::Event| {
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as i64;

            // Ground-truth signal: we received a real OS input event, so the tap is
            // genuinely alive and Input Monitoring is granted — regardless of what the
            // TCC preflight checks report. Record this even while tracking is paused.
            state.last_input_event_ms.store(now_ms, Ordering::Relaxed);
            state.input_listener_alive.store(true, Ordering::Relaxed);

            if !state.tracking_enabled.load(Ordering::Relaxed) {
                return;
            }

            match event.event_type {
                rdev::EventType::KeyPress(_) => {
                    state.keystroke_count.fetch_add(1, Ordering::Relaxed);

                    let mut last_time_opt = state.last_keystroke_time.lock().unwrap();
                    let now_inst = Instant::now();
                    if let Some(last_time) = *last_time_opt {
                        let delta = now_inst.duration_since(last_time).as_millis() as i64;
                        state.record_key_interval(delta);
                    }
                    *last_time_opt = Some(now_inst);
                }
                rdev::EventType::ButtonPress(_) => {
                    state.mouse_click_count.fetch_add(1, Ordering::Relaxed);
                }
                rdev::EventType::Wheel { .. } => {
                    state.scroll_event_count.fetch_add(1, Ordering::Relaxed);
                }
                rdev::EventType::MouseMove { x, y } => {
                    let mut last_pos_opt = state.last_mouse_pos.lock().unwrap();
                    if let Some((lx, ly)) = *last_pos_opt {
                        let dx = x - lx;
                        let dy = y - ly;
                        let dist = (dx * dx + dy * dy).sqrt();

                        let mut m_dist = state.mouse_distance.lock().unwrap();
                        *m_dist += dist;
                    }
                    *last_pos_opt = Some((x, y));

                    state.record_mouse_position(x, y, now_ms);
                }
                _ => {}
            }
        };

        // rdev::listen blocks on the CFRunLoop and only returns if the event tap
        // could not be created — which on macOS almost always means Input Monitoring
        // (kTCCServiceListenEvent) is NOT granted. Surface that as a hard health signal
        // instead of swallowing it into invisible GUI stderr.
        if let Err(error) = rdev::listen(callback) {
            listener_state
                .input_listener_alive
                .store(false, Ordering::Relaxed);
            eprintln!(
                "[Input Warning] Global input listener failed to start ({:?}). \
                 On macOS this usually means Input Monitoring permission is missing — \
                 keys/clicks/scroll will NOT be captured.",
                error
            );
        }
    });
}

/// Start the core background daemon aggregation loop.
pub fn start_daemon_loop(db: Arc<Database>, state: Arc<TelemetryState>) {
    println!("tenby10 Telemetry Daemon started.");

    let evaluator = crate::evaluator::ActivityEvaluator::new();
    let mut scanner = crate::evaluator::MinuteScanner::new();

    // One-time cleanup for machines upgrading from a build that still captured
    // screens (ADR 0018).
    crate::env::purge_legacy_screenshots();

    // Run catch-up aggregation immediately at startup
    aggregate_pending_slots(&db);

    // Catch up on any missed work notes too, on a worker thread so a slow AI call
    // never delays the first telemetry minute.
    {
        let db_clone = db.clone();
        thread::spawn(move || {
            generate_pending_summaries(&db_clone);
            generate_pending_debriefs(&db_clone);
        });
    }

    loop {
        // Run aggregation every 60 seconds
        thread::sleep(Duration::from_secs(60));

        if !state.tracking_enabled.load(Ordering::Relaxed) {
            state.reset_minute();
            state.clear_entropy_window();
            continue;
        }

        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;

        // Scrape frontmost window (we need this early to check Windows lock state)
        let (active_app, active_title, raw_title_present) = read_active_window();

        let is_locked_mac = crate::sys_state::is_locked_or_asleep();
        let is_locked_win = active_app == "LockApp.exe" || active_app == "LogonUI.exe";

        if is_locked_mac || is_locked_win {
            println!(
                "[{}] System is locked or asleep. Skipping telemetry.",
                timestamp
            );
            state.reset_minute();
            state.clear_entropy_window();
            continue;
        }

        // Fold this minute's window read into title health for free — the UI's
        // 10s probe is the fast path, this keeps the signal fresh when no one is
        // watching the settings page.
        state.record_title_observation(active_app != "Unknown", raw_title_present, now_unix_ms());

        let keystroke_count = state.keystroke_count.load(Ordering::Relaxed);
        let mouse_click_count = state.mouse_click_count.load(Ordering::Relaxed);
        let scroll_event_count = state.scroll_event_count.load(Ordering::Relaxed);
        let mouse_distance = *state.mouse_distance.lock().unwrap();

        let had_input = keystroke_count > 0 || mouse_click_count > 0 || scroll_event_count > 0;
        state.record_hidden_input(&active_app, had_input, crate::hidden_input::is_hidden_now);

        // Evaluate activity state using the evaluator
        let mouse_pos = state.mouse_positions.lock().unwrap().clone();
        let key_intervals = state.keystroke_intervals.lock().unwrap().clone();

        let mut config_path = crate::env::get_app_home();
        config_path.push("config.json");
        let config = crate::config::load_config(config_path).unwrap_or_default();

        let ctx = crate::evaluator::LiveEvaluationContext {
            keystroke_count,
            mouse_click_count,
            scroll_event_count,
            active_app: &active_app,
            active_title: &active_title,
            mouse_positions: &mouse_pos,
            key_intervals: &key_intervals,
            was_recently_active: scanner.was_recently_active(),
            distracting_apps: &config.distracting_apps,
            productive_apps: &config.productive_apps,
            meeting_apps: &config.meeting_apps,
        };

        // Advances the recent-input window and any in-progress meeting, so the
        // console line matches what the aggregator will later score (#126).
        let (classification, _) = scanner.observe(
            &active_app,
            &active_title,
            &config.meeting_apps,
            evaluator.evaluate_minute(&ctx),
        );

        // Input provenance: surface synthetic (software-injected) input.
        // Detection is observe-only unless enforcement is enabled; the rule only
        // fires when the minute had input but NONE of it was genuine hardware.
        let (synthetic_events, genuine_events) = crate::provenance::take_counts();
        let all_injected = crate::provenance::all_input_injected(synthetic_events, genuine_events);
        if synthetic_events > 0 {
            println!(
                "[Provenance] Synthetic input this minute: {} synthetic vs {} genuine (all_injected={}, enforced={})",
                synthetic_events, genuine_events, all_injected, config.enforce_synthetic_detection
            );
        }

        let low_entropy = classification == crate::evaluator::ActivityClassification::Tampered
            || (config.enforce_synthetic_detection && all_injected);
        if low_entropy {
            println!("[WARNING] Anti-Cheat triggered: Input tampering detected!");
        }

        // (Removed categorized_app call since it's unused in the live log loop)

        println!(
            "[{}] App: '{}' | Keys: {} | Clicks: {} | State: {:?}",
            timestamp, active_app, keystroke_count, mouse_click_count, classification
        );

        // Write to local database
        let db_res = db.insert_minute_log(
            timestamp,
            keystroke_count,
            mouse_click_count,
            scroll_event_count,
            mouse_distance,
            &active_app,
            &active_title,
            low_entropy,
        );

        if let Err(err) = db_res {
            eprintln!("Error saving telemetry log to database: {:?}", err);
        }

        // Trigger compilation of completed slots asynchronously
        let db_clone = db.clone();
        thread::spawn(move || {
            aggregate_pending_slots(&db_clone);
            // Off the same beat, and off the main thread: writing a note or a
            // debrief calls the user's own AI over the network, which must never
            // stall telemetry.
            generate_pending_summaries(&db_clone);
            generate_pending_debriefs(&db_clone);
        });

        // Reset counts for the next minute segment
        state.reset_minute();
    }
}

/// How far back a first run will reach when writing missing work notes (ADR 0019).
/// Bounded on purpose: installing this on a months-old database must not spend the
/// user's own API budget summarizing history nobody asked for.
const SUMMARY_LOOKBACK_DAYS: i64 = 7;

/// Whether a daily work note should be written at all, as one decision (#96).
///
/// Three conditions, all required:
/// - **The AI engine is on.** Writing a note *is* the AI running: it sends the day's
///   window titles to the user's own provider. A switch presented as the AI has to
///   govern that, or "AI off" is not off. Before #96 only slot scoring was gated
///   here, so an install set to `static` still talked to the network once a day —
///   surprising in the one direction that matters, data leaving the machine.
/// - **Notes are not opted out** (`disable_work_summaries`, ADR 0019 §2).
/// - **An AI is actually configured**, which the caller establishes by asking
///   [`crate::llm::get_llm_provider`] for one.
///
/// Pure so the rule is testable without a config file on disk, a database, or a
/// provider on the network — the same shape as `debug_http_enabled_from` in
/// [`crate::env`]. `has_provider` is passed in rather than derived because deriving
/// it needs the key and URL validation this function deliberately does not do.
///
/// Limit worth knowing: `work_notes_enabled` in `desktop/src-tauri/src/lib.rs`
/// answers the same question for the dashboard's empty state and still carries its
/// own copy of the rule. It should call this instead; until it does, the two can
/// disagree about an install whose engine is `static`.
pub fn work_notes_enabled(
    engine_mode: &str,
    disable_work_summaries: bool,
    has_provider: bool,
) -> bool {
    engine_mode == "llm" && !disable_work_summaries && has_provider
}

/// A day's debrief inputs, assembled and ready for the model (#113). Split from
/// the network call so the assembly — episode building, the reconciliation
/// switch, what does and does not reach the prompt — is testable without a
/// provider.
struct PreparedDebrief {
    activity_text: String,
    accounting: crate::debrief::DayAccounting,
    reconciliation: bool,
    episodes_json: String,
}

/// Classify each minute of a day with the same rules the slots were scored
/// under, minus billing-only adjustments (the silent-meeting demotion bounds
/// credit; it does not describe a day).
fn classify_day_minutes(
    logs: &[crate::db::MinuteLogData],
    config: &crate::config::AgentConfig,
) -> Vec<&'static str> {
    let evaluator = crate::evaluator::ActivityEvaluator::new();
    let mut scanner = crate::evaluator::MinuteScanner::new();
    logs.iter()
        .map(|log| {
            let ctx = crate::evaluator::StoredEvaluationContext {
                keystroke_count: log.keystroke_count,
                mouse_click_count: log.mouse_click_count,
                scroll_event_count: log.scroll_event_count,
                active_app: &log.active_app_name,
                active_title: &log.active_window_title,
                low_entropy: log.low_entropy,
                was_recently_active: scanner.was_recently_active(),
                distracting_apps: &config.distracting_apps,
                productive_apps: &config.productive_apps,
                meeting_apps: &config.meeting_apps,
            };
            let (c, _) = scanner.observe(
                &log.active_app_name,
                &log.active_window_title,
                &config.meeting_apps,
                evaluator.evaluate_stored_minute(&ctx),
            );
            state_name(c)
        })
        .collect()
}

/// Assemble one day's debrief inputs, or `None` when the day has nothing worth
/// a paragraph. The reconciliation switch decides here — not in the renderer —
/// whether Distracted/Idle episodes reach the model at all: on an ordinary day
/// they are absent from the prompt, not merely hidden from the page.
fn prepare_debrief_inputs(
    db: &Database,
    config: &crate::config::AgentConfig,
    day_start: i64,
    day_end: i64,
) -> Option<PreparedDebrief> {
    let categories = db.day_category_minutes(day_start, day_end).ok()?;
    let accounting = crate::debrief::DayAccounting::from_category_minutes(&categories);
    if accounting.presence < DEBRIEF_MIN_PRESENCE_MINUTES {
        return None;
    }
    let logs = db.minute_logs_in_period(day_start, day_end).ok()?;
    if logs.is_empty() {
        return None;
    }
    let states = classify_day_minutes(&logs, config);
    let episodes = crate::debrief::build_episodes(&logs, &states, &config.distracting_apps);
    let reconciliation = crate::debrief::needs_reconciliation(&accounting);
    let lines = crate::debrief::digest_lines(&episodes, reconciliation);
    if lines.is_empty() {
        return None;
    }

    // The episode lines are captured text and ride inside the fence; the
    // accounting sentence after it is the daemon speaking, kept separable on
    // purpose (#83).
    let mut activity_text = crate::untrusted::fence(&lines.join("\n"));
    activity_text.push_str(&format!(
        "\n\nDAY ACCOUNTING (computed by the daemon): {}.",
        crate::debrief::format_accounting_line(&accounting)
    ));
    if reconciliation {
        activity_text.push_str(
            " Credited time was well below time at the computer, so the log above includes \
             the Distracted and Idle episodes; account for where that time went.",
        );
    } else {
        activity_text.push_str(
            " This was an ordinary day; off-work episodes are not included in the log above. \
             Do not speculate about gaps.",
        );
    }

    Some(PreparedDebrief {
        activity_text,
        accounting,
        reconciliation,
        episodes_json: serde_json::to_string(&episodes).unwrap_or_else(|_| "[]".into()),
    })
}

/// Write the private daily debrief for any finished local day that lacks one
/// (#113), and expire old unkept debriefs while at it.
///
/// Gated on the AI engine being on and a provider being reachable — the same
/// conditions as slot scoring, and deliberately independent of
/// `disable_work_summaries`: that switch governs the note that syncs, and a
/// debrief never leaves the machine.
pub fn generate_pending_debriefs(db: &Database) {
    let mut config_path = crate::env::get_app_home();
    config_path.push("config.json");
    let config = crate::config::load_config(config_path).unwrap_or_default();

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    // Retention is a property of the stored data, not of the AI being
    // reachable, so it runs before any gate.
    match db.prune_expired_debriefs(now, DEBRIEF_RETENTION_DAYS * 86_400) {
        Ok(n) if n > 0 => println!("[Debrief] Expired {n} old debrief(s)."),
        Ok(_) => {}
        Err(err) => eprintln!("[Debrief] Could not expire old debriefs: {err:?}"),
    }

    if config.engine_mode != "llm" {
        return;
    }
    let Some(provider) = crate::llm::get_llm_provider(&config) else {
        return;
    };

    let pending = match db.days_needing_debrief(now, SUMMARY_LOOKBACK_DAYS) {
        Ok(days) => days,
        Err(err) => {
            eprintln!("[Debrief] Could not list days needing a debrief: {err:?}");
            return;
        }
    };

    for (day_start, day_end) in pending {
        let Some(prep) = prepare_debrief_inputs(db, &config, day_start, day_end) else {
            continue;
        };
        println!("[Debrief] Writing the private debrief for the day starting {day_start}...");
        let narrative =
            match provider.write_debrief(&crate::config::debrief_prompt(), &prep.activity_text) {
                Ok(text) => text,
                Err(err) => {
                    // Left unwritten: the next loop retries, same as a note.
                    eprintln!("[Debrief] The AI could not write a debrief for {day_start}: {err}");
                    continue;
                }
            };
        let accounting_json = serde_json::to_string(&prep.accounting).unwrap_or_default();
        if let Err(err) = db.insert_daily_debrief(
            day_start,
            day_end,
            &narrative,
            &accounting_json,
            prep.reconciliation,
            &prep.episodes_json,
            now,
        ) {
            eprintln!("[Debrief] Could not store the debrief for {day_start}: {err:?}");
        }
    }
}

/// Say once per run — not once per 60-second loop — that an install which used to
/// receive work notes no longer does (#96).
///
/// Honest about its reach: this is a log line, so it is only seen by someone reading
/// the daemon's output. The dashboard carries the same message where the note would
/// have been, which is where a user actually notices the absence.
fn warn_work_notes_gated_by_engine(engine_mode: &str) {
    static WARNED: std::sync::Once = std::sync::Once::new();
    WARNED.call_once(|| {
        println!(
            "[Summary] An AI is configured and daily work notes are switched on, but the AI \
             engine is set to \"{engine_mode}\" — so no note will be written, and no window \
             title is sent to your provider. Turn AI scoring on in Settings to resume \
             notes. Hours, categories and rules are unaffected."
        );
    });
}

/// Write the daily work note for any finished local day that doesn't have one yet
/// (ADR 0019).
///
/// Runs off the same 60-second loop as aggregation and requires nothing from the user
/// beyond switching the AI on: notes exist because their AI is running, which is what
/// the AI is for. A day is only summarized once it is over, and only once — so this is
/// safe to call repeatedly.
///
/// One pass at a time (#176). The loop starts a fresh thread every minute, and a pass
/// can outlast that: a first run writes up to [`SUMMARY_LOOKBACK_DAYS`] days, one model
/// call each. A pass that finds another still running leaves the work to it. The
/// insert re-checks the day as well, which also covers a second process on the same
/// database.
pub fn generate_pending_summaries(db: &Database) {
    let Some(_pass) = NotePassGuard::acquire() else {
        return;
    };

    let mut config_path = crate::env::get_app_home();
    config_path.push("config.json");
    let config = crate::config::load_config(config_path).unwrap_or_default();

    // The provider lookup comes first because "is an AI configured" is part of the
    // decision, not a step after it. It builds a client; it sends nothing.
    let provider = crate::llm::get_llm_provider(&config);
    let has_provider = provider.is_some();
    let notes_on = work_notes_enabled(
        &config.engine_mode,
        config.disable_work_summaries,
        has_provider,
    );
    let Some(provider) = provider.filter(|_| notes_on) else {
        // No AI configured, or notes opted out: hours, categories and rules still work,
        // there is just no note, and neither case is worth a line every loop. The one
        // case worth saying out loud is what #96 changes — a configured AI, notes on,
        // and the engine off — where this install used to get notes and now will not.
        if has_provider && !config.disable_work_summaries {
            warn_work_notes_gated_by_engine(&config.engine_mode);
        }
        return;
    };

    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    let signer = if config.public_key.is_empty() || config.private_key.is_empty() {
        None
    } else {
        Some(crate::db::SlotSigner {
            public_key: &config.public_key,
            private_key: &config.private_key,
        })
    };

    let pending = match db.days_needing_summary(now, SUMMARY_LOOKBACK_DAYS) {
        Ok(days) => days_from_pairing(days, signer.is_some(), config.paired_at),
        Err(err) => {
            eprintln!("[Summary] Could not list days needing a note: {err:?}");
            return;
        }
    };

    let prompt = if config.summary_prompt.trim().is_empty() {
        crate::config::default_summary_prompt()
    } else {
        config.summary_prompt.clone()
    };
    let prompt_hash = crate::db::sha256_hex_pub(&prompt);

    for (day_start, day_end) in pending {
        let digest = match db.activity_digest(day_start, day_end) {
            Ok(lines) => lines,
            Err(err) => {
                eprintln!("[Summary] Could not read activity for {day_start}: {err:?}");
                continue;
            }
        };
        // A day with almost nothing in it has nothing worth describing, and asking a
        // model to describe it invites invention.
        if digest.len() < 3 {
            continue;
        }

        // Every line of the digest is built from a window title, which the focused
        // application wrote — so it goes to the model inside the untrusted fence
        // (#83), never as bare prose the model could read as part of its brief.
        let activity_text = crate::untrusted::fence(&digest.join("\n"));

        println!("[Summary] Writing the work note for the day starting {day_start}...");
        let note = match provider.write_note(&prompt, &activity_text) {
            Ok(text) => text,
            Err(err) => {
                // Left unwritten on purpose: the next loop retries, and a missing note
                // is honest where a fabricated one is not.
                eprintln!("[Summary] The AI could not write a note for {day_start}: {err}");
                continue;
            }
        };

        // The prompt asks the model never to quote a window title. This is where that
        // stops being a request (#83): the note is checked against the day's titles
        // before anything is signed, because what publishes from here reaches a client
        // with no review step in between. A refused note takes the same exit as an
        // unreachable AI — nothing written, retried next loop — and if the titles
        // can't be read there is no check to pass, so the day waits rather than
        // publishing unverified.
        let titles = match db.window_titles_in_period(day_start, day_end) {
            Ok(titles) => titles,
            Err(err) => {
                eprintln!(
                    "[Summary] Could not read the day's window titles to check the note for \
                     {day_start}, leaving the day unwritten: {err:?}"
                );
                continue;
            }
        };
        if crate::untrusted::note_quotes_a_title(&note, &titles) {
            // The offending text is not logged: it is the window title we are trying
            // to keep out of places it does not belong, and stdout is one of them.
            eprintln!(
                "[Summary] The note for {day_start} reproduced a window title verbatim, so it \
                 was discarded. The next pass will ask again."
            );
            continue;
        }

        // Keep the prompt that produced the note, so a reader can always see the rules
        // behind the words even after the user edits their prompt later.
        //
        // Nothing is signed until this lands. The note commits to this hash, the cloud won't
        // accept the note until it can serve the prompt behind it (#147), and only this local
        // copy can supply it — so a note signed now would stall the whole note chain at upload
        // and never be readable. Leaving the day unwritten costs one loop: the next pass
        // regenerates it.
        if let Err(err) = db.store_config_blob(&prompt_hash, &prompt) {
            eprintln!(
                "[Summary] Could not store the prompt behind the note for {day_start}, \
                 leaving the day unwritten for now: {err:?}"
            );
            continue;
        }

        match db.insert_work_summary(
            day_start,
            day_end,
            &note,
            now,
            &prompt_hash,
            signer.as_ref(),
        ) {
            Ok(Some(_)) => println!("[Summary] {day_start}: {note}"),
            Ok(None) => {
                println!("[Summary] {day_start} already has a note, so this one was not kept.")
            }
            Err(err) => eprintln!("[Summary] Could not store the note for {day_start}: {err:?}"),
        }
    }
}

/// The days a note pass may write, given whether this device signs notes (#179).
///
/// Pairing starts the shared record. Before it, notes are written for this machine
/// only. After it, the pass still fills in recent days that have no note, but not a
/// day that ended before the device was paired: that note would be signed, and would
/// upload a description of a day from before this device joined anything.
///
/// The day the device was paired is kept. A `paired_at` of 0 means the pairing time
/// is unknown (a device paired before it was recorded), and no day is dropped.
fn days_from_pairing(days: Vec<(i64, i64)>, signing: bool, paired_at: i64) -> Vec<(i64, i64)> {
    if !signing || paired_at <= 0 {
        return days;
    }
    days.into_iter()
        .filter(|&(_, day_end)| day_end > paired_at)
        .collect()
}

/// Set while a note pass runs. Process-wide, because every pass shares one database.
static NOTE_PASS_RUNNING: AtomicBool = AtomicBool::new(false);

/// Holds [`NOTE_PASS_RUNNING`] for the life of one pass and releases it on every exit,
/// early returns and panics included.
struct NotePassGuard;

impl NotePassGuard {
    fn acquire() -> Option<Self> {
        NOTE_PASS_RUNNING
            .compare_exchange(false, true, Ordering::AcqRel, Ordering::Acquire)
            .ok()
            .map(|_| NotePassGuard)
    }
}

impl Drop for NotePassGuard {
    fn drop(&mut self) {
        NOTE_PASS_RUNNING.store(false, Ordering::Release);
    }
}

/// Query database to compile any completed but un-aggregated 10-minute focus slots.
pub fn aggregate_pending_slots(db: &Database) {
    let current_timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;

    // Aggregate slots that are older than 15 minutes (i.e., wait 5 minutes after the 10-minute slot ends)
    let max_slot_start = current_timestamp - 900;

    let pending_slots = match db.get_unaggregated_slots(max_slot_start) {
        Ok(slots) => slots,
        Err(err) => {
            eprintln!("Error querying pending slots: {:?}", err);
            return;
        }
    };

    if pending_slots.is_empty() {
        return;
    }

    println!(
        "[Aggregation] Found {} pending completed slots for aggregation.",
        pending_slots.len()
    );
    for slot_start in pending_slots {
        println!("[Aggregation] Compiling slot starting at {}...", slot_start);

        let mut config_path = crate::env::get_app_home();
        config_path.push("config.json");
        let config = crate::config::load_config(config_path).unwrap_or_default();

        aggregate_slot(db, &config, slot_start);
    }
}

/// ADR 0002 (addendum) / ADR 0012: a spoofable "meeting" window must not bill a
/// slot on zero interaction. At most this many *consecutive* no-input `Meeting`
/// minutes count as active; the streak resets on any real input, so a genuinely
/// interactive meeting stays fully credited. Kept below the ADR-0012 billable
/// gate (40% = 4 minutes) so a fully silent meeting slot cannot bill on its own.
///
/// This bound applies to `MeetingConfidence::Weak` evidence — a `meeting_apps`
/// keyword in a window title, which any rename produces.
const MEETING_NO_INPUT_STREAK_CAP: u32 = 3;

/// The same bound for `MeetingConfidence::Strong` evidence (#126): a native
/// meeting client frontmost, a platform's own title shell, or an observed join
/// transition. None of those follow from renaming a window, so the spoof surface
/// the weak cap exists to absorb is not present and a silent call may hold a full
/// slot (ADR 0007). It is still a bound, not an exemption: a stale tab left on a
/// finished call stops earning at the slot boundary rather than accumulating.
const MEETING_NO_INPUT_STREAK_CAP_STRONG: u32 = 10;

/// The no-input streak a `Meeting` minute is allowed, by how well the window
/// identifies the meeting.
pub fn meeting_streak_cap(confidence: Option<crate::evaluator::MeetingConfidence>) -> u32 {
    match confidence {
        Some(crate::evaluator::MeetingConfidence::Strong) => MEETING_NO_INPUT_STREAK_CAP_STRONG,
        _ => MEETING_NO_INPUT_STREAK_CAP,
    }
}

/// Upper bound (percent, fixed 10-minute denominator per ADR 0006) that the LLM
/// score may claim once meeting-spoof inflation is removed: minutes demoted for
/// exceeding the no-input meeting cap cannot be credited even by the LLM, so the
/// cap can't be bypassed by enabling BYOK/LLM mode. Non-meeting latitude (e.g.
/// crediting genuine passive reading) is preserved — only demoted minutes are
/// removed from the ceiling.
fn meeting_creditable_ceiling(total_minutes: u32, demoted_meeting_minutes: u32) -> u32 {
    let creditable = total_minutes.saturating_sub(demoted_meeting_minutes);
    ((creditable * 100) / 10).min(100)
}

/// The category a minute is counted under for each verdict word the auditor may
/// return (`llm::MINUTE_VERDICTS_RULE`). The names are the rule engine's own, so a
/// slot's tally reads the same downstream whichever judge filled it.
fn verdict_category(verdict: &str) -> Option<&'static str> {
    match verdict.trim().to_ascii_lowercase().as_str() {
        "productive" => Some("Productive"),
        "meeting" => Some("Meeting"),
        "distracted" => Some("Waste"),
        "idle" => Some("Inactive"),
        _ => None,
    }
}

/// A slot's focus score from its minutes by category: credited minutes (productive
/// and meeting) out of a fixed ten (ADR 0006), which is what rules mode computes from
/// its active segments. In AI mode this is the whole score (#190).
fn credited_score(tally: &HashMap<String, u32>) -> u32 {
    let credited = ["Productive", "Meeting"]
        .iter()
        .map(|category| tally.get(*category).copied().unwrap_or(0))
        .sum::<u32>();
    (credited * 10).min(100)
}

/// A slot's minutes by category, and each minute's category by its timestamp.
type VerdictTally = (HashMap<String, u32>, BTreeMap<i64, &'static str>);

/// Re-tally a slot from the auditor's per-minute verdicts (#186): the minutes by
/// category, and each minute's category keyed by its timestamp for the drill-down.
///
/// All or nothing. `None` unless every minute has a verdict, keyed by the HH:MM its
/// activity line carried, in a word [`verdict_category`] knows: a breakdown that is
/// part AI and part rules would read as one judge's and be neither.
///
/// A held minute keeps its rule category whatever the verdict: a flagged minute
/// stays `Tampered`, and a meeting minute past the silence cap stays `Inactive`, as
/// [`meeting_creditable_ceiling`] already holds the score to.
fn tally_from_verdicts(
    logs: &[crate::db::MinuteLogData],
    rule_categories: &[&'static str],
    held_minutes: &[bool],
    verdicts: &HashMap<String, String>,
) -> Option<VerdictTally> {
    let by_time: HashMap<&str, &str> = verdicts
        .iter()
        .map(|(time, verdict)| (time.trim().trim_matches(['[', ']']), verdict.as_str()))
        .collect();

    let mut tally = HashMap::<String, u32>::new();
    let mut per_minute = BTreeMap::new();
    for ((log, rule_category), held) in logs.iter().zip(rule_categories).zip(held_minutes) {
        let verdict = verdict_category(by_time.get(minute_label(log.timestamp).as_str())?)?;
        let category = if *held { *rule_category } else { verdict };
        *tally.entry(category.to_string()).or_insert(0) += 1;
        per_minute.insert(log.timestamp, category);
    }
    Some((tally, per_minute))
}

/// Unkept debriefs expire after this many days (#113). A debrief is regenerable
/// from the minute logs while they exist, so expiry deletes convenience, not
/// evidence — and a candid document should not accumulate indefinitely by mere
/// inertia.
pub const DEBRIEF_RETENTION_DAYS: i64 = 30;

/// A day with less presence than this has nothing worth a paragraph.
const DEBRIEF_MIN_PRESENCE_MINUTES: u32 = 30;

/// The display name of a minute's classification, shared by the slot auditor's
/// activity lines and the debrief's episode builder.
fn state_name(c: crate::evaluator::ActivityClassification) -> &'static str {
    match c {
        crate::evaluator::ActivityClassification::Active => "Active",
        crate::evaluator::ActivityClassification::PassiveReview => "PassiveReview",
        crate::evaluator::ActivityClassification::Meeting => "Meeting",
        crate::evaluator::ActivityClassification::Idle => "Idle",
        crate::evaluator::ActivityClassification::Distracted => "Distracted",
        crate::evaluator::ActivityClassification::Tampered => "Tampered",
    }
}

/// Local wall-clock label (HH:MM) for a minute timestamp. The auditor is asked to
/// cite these in its reasoning, so they must match the clock the user (and anyone
/// reading the dashboard beside them) actually saw — hence local time, not UTC.
fn minute_label(ts: i64) -> String {
    use chrono::TimeZone;
    chrono::Local
        .timestamp_opt(ts, 0)
        .single()
        .map(|dt| dt.format("%H:%M").to_string())
        .unwrap_or_else(|| ts.to_string())
}

/// One activity line for the slot auditor. App name and title are written by
/// whoever owns the window, so both are scrubbed and the whole line rides inside
/// the fence (#83); the time, the counts, and the state verdict are ours.
fn format_activity_line(log: &crate::db::MinuteLogData, state: &str) -> String {
    format!(
        "[{}] App: '{}', Title: '{}', Keys: {}, Clicks: {}, Scrolls: {}, MouseTravel: {}px, State: {}",
        minute_label(log.timestamp),
        crate::untrusted::scrub(&log.active_app_name),
        crate::untrusted::scrub(&log.active_window_title),
        log.keystroke_count,
        log.mouse_click_count,
        log.scroll_event_count,
        log.mouse_movement_distance.round() as i64,
        state
    )
}

/// Longest spacing between consecutive minute logs still treated as continuous.
/// Aggregation runs on a 60-second cycle and drifts by a second or two, so this
/// is generous enough to never split an unbroken run and short enough that a
/// lock, sleep or paused-tracking gap always breaks one.
const MINUTE_CONTINUITY_TOLERANCE_SECS: i64 = 180;

/// Minutes of history replayed before a slot is scored (#126). Bounded by
/// `MEETING_SESSION_MAX_MINUTES`: no meeting session can still be held from
/// further back, so nothing older can change a verdict in this slot.
pub const SCANNER_WARMUP_MINUTES: i64 = 240;

/// A [`crate::evaluator::MinuteScanner`] primed with the minutes immediately
/// before `slot_start`, so a slot is scored from the state the classifier was
/// actually in rather than from cold.
///
/// Slots are scored one at a time, and a meeting rarely starts on a slot
/// boundary: without this, a call that began at 21:59 loses its session at 22:00
/// and every ten minutes after that. Verdicts from the warm-up are discarded —
/// only the carried state matters.
pub fn warmed_scanner(
    db: &Database,
    config: &crate::config::AgentConfig,
    slot_start: i64,
    first_scored_minute: i64,
) -> crate::evaluator::MinuteScanner {
    let mut scanner = crate::evaluator::MinuteScanner::new();
    let history = db
        .get_minute_logs_between(slot_start - SCANNER_WARMUP_MINUTES * 60, slot_start)
        .unwrap_or_default();
    let evaluator = crate::evaluator::ActivityEvaluator::new();
    let mut previous = None;
    for log in &history {
        // Telemetry stops while the machine is locked or asleep, so a gap in the
        // record is a gap in what we know. Whatever was frontmost before it is
        // not evidence about what is frontmost after, and in particular must not
        // carry a meeting across it.
        if previous.is_some_and(|prev| log.timestamp - prev > MINUTE_CONTINUITY_TOLERANCE_SECS) {
            scanner = crate::evaluator::MinuteScanner::new();
        }
        previous = Some(log.timestamp);
        let evaluated_history =
            evaluator.evaluate_stored_minute(&crate::evaluator::StoredEvaluationContext {
                keystroke_count: log.keystroke_count,
                mouse_click_count: log.mouse_click_count,
                scroll_event_count: log.scroll_event_count,
                active_app: &log.active_app_name,
                active_title: &log.active_window_title,
                low_entropy: log.low_entropy,
                was_recently_active: scanner.was_recently_active(),
                distracting_apps: &config.distracting_apps,
                productive_apps: &config.productive_apps,
                meeting_apps: &config.meeting_apps,
            });
        scanner.observe(
            &log.active_app_name,
            &log.active_window_title,
            &config.meeting_apps,
            evaluated_history,
        );
    }
    // The same rule across the join: history that stops well before the minute
    // we are about to score tells us nothing about it.
    if previous.is_some_and(|prev| first_scored_minute - prev > MINUTE_CONTINUITY_TOLERANCE_SECS) {
        scanner = crate::evaluator::MinuteScanner::new();
    }
    scanner
}

pub fn aggregate_slot(db: &Database, config: &crate::config::AgentConfig, slot_start: i64) {
    let logs = match db.get_minute_logs_for_slot(slot_start) {
        Ok(logs) => logs,
        Err(err) => {
            eprintln!(
                "Error getting minute logs for slot {}: {:?}",
                slot_start, err
            );
            return;
        }
    };

    if logs.is_empty() {
        println!(
            "[Aggregation] No logs found for slot {}. Skipping.",
            slot_start
        );
        return;
    }

    let mut slot_active_segments = 0;
    let mut slot_idle_segments = 0;
    let mut slot_keystrokes = 0;
    let mut slot_clicks = 0;
    let mut slot_app_categories = HashMap::<String, u32>::new();

    let mut scanner = warmed_scanner(db, config, slot_start, logs[0].timestamp);
    let mut consecutive_silent_meeting = 0u32;
    let mut demoted_meeting_minutes = 0u32;
    // The final per-minute verdicts (after the silent-meeting demotion), in log
    // order. The auditor sees these on each activity line: the daemon's own rule
    // engine already classified every minute, and making the model re-derive that
    // from raw counts produced vaguer reasoning, not independent judgment.
    let mut minute_states: Vec<&'static str> = Vec::with_capacity(logs.len());
    // Each minute's category under the rules, and whether the auditor may re-judge
    // it (#186), in log order. A flagged minute and a meeting minute past the silence
    // cap keep the rule verdict whatever the AI says.
    let mut rule_categories: Vec<&'static str> = Vec::with_capacity(logs.len());
    let mut held_minutes: Vec<bool> = Vec::with_capacity(logs.len());
    let evaluator = crate::evaluator::ActivityEvaluator::new();

    for log in &logs {
        let ctx = crate::evaluator::StoredEvaluationContext {
            keystroke_count: log.keystroke_count,
            mouse_click_count: log.mouse_click_count,
            scroll_event_count: log.scroll_event_count,
            active_app: &log.active_app_name,
            active_title: &log.active_window_title,
            low_entropy: log.low_entropy,
            was_recently_active: scanner.was_recently_active(),
            distracting_apps: &config.distracting_apps,
            productive_apps: &config.productive_apps,
            meeting_apps: &config.meeting_apps,
        };

        // The scanner carries what a single minute cannot see: the recent-input
        // window, and an in-progress meeting whose window stopped identifying
        // itself (#126). It may upgrade `Idle` to `Meeting`.
        let (mut classification, meeting_confidence) = scanner.observe(
            &log.active_app_name,
            &log.active_window_title,
            &config.meeting_apps,
            evaluator.evaluate_stored_minute(&ctx),
        );

        // ADR 0002 addendum: bound consecutive no-input Meeting minutes. A
        // `Meeting` classification only occurs with no input (any input
        // classifies `Active` earlier), so this streak measures uninterrupted
        // silence. Beyond the cap for the evidence at hand, demote to `Idle` so a
        // spoofed, zero-input "meeting" cannot bill a slot; any real input resets
        // the streak.
        let mut demoted = false;
        if classification == crate::evaluator::ActivityClassification::Meeting {
            consecutive_silent_meeting += 1;
            if consecutive_silent_meeting > meeting_streak_cap(meeting_confidence) {
                classification = crate::evaluator::ActivityClassification::Idle;
                demoted_meeting_minutes += 1;
                demoted = true;
            }
        } else {
            consecutive_silent_meeting = 0;
        }

        minute_states.push(state_name(classification));
        held_minutes
            .push(demoted || classification == crate::evaluator::ActivityClassification::Tampered);

        let is_active = classification == crate::evaluator::ActivityClassification::Active
            || classification == crate::evaluator::ActivityClassification::PassiveReview
            || classification == crate::evaluator::ActivityClassification::Meeting;

        if is_active {
            slot_active_segments += 1;
        } else {
            slot_idle_segments += 1;
        }

        slot_keystrokes += log.keystroke_count;
        slot_clicks += log.mouse_click_count;

        let category = match classification {
            crate::evaluator::ActivityClassification::Active
            | crate::evaluator::ActivityClassification::PassiveReview => "Productive",
            crate::evaluator::ActivityClassification::Meeting => "Meeting",
            crate::evaluator::ActivityClassification::Distracted => "Waste",
            crate::evaluator::ActivityClassification::Idle => "Inactive",
            crate::evaluator::ActivityClassification::Tampered => "Tampered",
        };
        rule_categories.push(category);
        *slot_app_categories.entry(category.to_string()).or_insert(0) += 1;
    }

    // Calculate contextual idle forgiveness
    let future_logs = db
        .get_minute_logs_for_slot(slot_start + 600)
        .unwrap_or_default();

    let mut trailing_idle_minutes = 0;
    for log in logs.iter().rev() {
        let has_input =
            log.keystroke_count > 0 || log.mouse_click_count > 0 || log.scroll_event_count > 0;
        if !has_input {
            trailing_idle_minutes += 1;
        } else {
            break;
        }
    }

    let mut leading_future_idle = 0;
    let mut found_future_active = false;
    for f_log in &future_logs {
        if f_log.timestamp >= slot_start + 900 {
            break;
        }
        // ADR 0011 addendum: only a *genuine* resumption rescues the pause. A
        // flagged (low-entropy / automated) minute does not count as real work
        // resuming, so it cannot unlock idle forgiveness.
        let genuine_input = (f_log.keystroke_count > 0
            || f_log.mouse_click_count > 0
            || f_log.scroll_event_count > 0)
            && !f_log.low_entropy;
        if !genuine_input {
            leading_future_idle += 1;
        } else {
            found_future_active = true;
            break;
        }
    }

    let mut forgiven_idle = 0;
    if found_future_active {
        let total_pause = trailing_idle_minutes + leading_future_idle;
        if total_pause > 0 && total_pause <= 5 {
            forgiven_idle = std::cmp::min(trailing_idle_minutes, slot_idle_segments);
            println!(
                "[Aggregation] Reconciling {} trailing idle minutes as Productive Reading (Total pause: {}m)",
                forgiven_idle, total_pause
            );
            if let Some(c) = slot_app_categories.get_mut("Inactive") {
                *c = c.saturating_sub(forgiven_idle);
            }
            *slot_app_categories
                .entry("Productive".to_string())
                .or_insert(0) += forgiven_idle;

            slot_active_segments += forgiven_idle;
            slot_idle_segments -= forgiven_idle;
        }
    }

    // Calculate focus score using a fixed 10-minute denominator (ADR 0006)
    let mut final_focus_score = (slot_active_segments * 100u32).checked_div(10).unwrap_or(0);

    // Cap at 100% to handle boundary noise or temporary overlaps
    if final_focus_score > 100 {
        final_focus_score = 100;
    }
    let mut final_reasoning: Option<String> = None;
    let mut minute_verdicts: Option<BTreeMap<i64, &'static str>> = None;

    if config.engine_mode == "llm" {
        let purely_idle =
            slot_app_categories.get("Inactive").copied().unwrap_or(0) == (logs.len() as u32);

        if !purely_idle {
            let provider_opt = crate::llm::get_llm_provider(config);
            if let Some(provider) = provider_opt {
                let mut activity_lines = Vec::new();
                for (log, state) in logs.iter().zip(minute_states.iter()) {
                    activity_lines.push(format_activity_line(log, state));
                }
                let mut activity_text = crate::untrusted::fence(&activity_lines.join("\n"));

                if forgiven_idle > 0 {
                    // Appended after the closing marker on purpose: this sentence is
                    // the daemon speaking, and a fence is only worth having if what
                    // is inside it and what we said ourselves stay separable.
                    activity_text.push_str(&format!("\n\n[FUTURE CONTEXT]: The user paused for {} minutes at the end of this slot, but resumed working shortly after. This was a continuous Reading/Thinking session, so judge these minutes as part of the work around them rather than as idle.", forgiven_idle));
                }

                let default_prompt = crate::config::default_llm_prompt();
                let base_prompt = if config.llm_prompt.is_empty() {
                    &default_prompt
                } else {
                    &config.llm_prompt
                };

                let system_prompt = format!(
                    "Background: tenby10 is an activity and focus tracking daemon that aggregates user activity into 10-minute slots. \
                    It evaluates productive time, idle time, and wasted time based on window focus, keystrokes, and mouse movement.\n\
                    Local Configuration:\n\
                    - Productive Apps: {}\n\
                    - Meeting Apps: {}\n\
                    - Distracting Apps: {}\n\
                    \n{}\n\n{}",
                    config.productive_apps,
                    config.meeting_apps,
                    config.distracting_apps,
                    base_prompt,
                    crate::llm::MINUTE_VERDICTS_RULE
                );

                match provider.evaluate_slot(&system_prompt, &activity_text) {
                    // The auditor judges each minute; the score is arithmetic on those
                    // verdicts (#190), the same as rules mode on its own, so the score
                    // and the breakdown beside it cannot disagree. A reply that misses
                    // a minute is treated like a failed one: score, breakdown and
                    // reasoning all stay rule-based, rather than mixing two judges.
                    Ok(evaluation) => match tally_from_verdicts(
                        &logs,
                        &rule_categories,
                        &held_minutes,
                        &evaluation.minutes,
                    ) {
                        Some((tally, verdicts)) => {
                            // ADR 0002 addendum: the no-input meeting cap must hold in
                            // LLM mode too. Demoted minutes are held as `Inactive`, so
                            // the tally already respects it; the ceiling is the backstop.
                            let ceiling = meeting_creditable_ceiling(
                                logs.len() as u32,
                                demoted_meeting_minutes,
                            );
                            final_focus_score = credited_score(&tally).min(ceiling);
                            slot_app_categories = tally;
                            minute_verdicts = Some(verdicts);
                            // Every built-in provider already contains its reply, so this
                            // is the backstop, not the fix: `LlmProvider` is a public trait
                            // and this is the last point before the text is stored and
                            // signed (#95). `sanitize_reasoning` is idempotent, so applying
                            // it twice costs a scan and changes nothing.
                            final_reasoning =
                                Some(crate::llm::sanitize_reasoning(&evaluation.reasoning));
                        }
                        None => println!(
                            "[LLM] Reply carried no usable verdict for every minute of slot {}; it stays rule-scored.",
                            slot_start
                        ),
                    },
                    Err(e) => {
                        eprintln!("[LLM] Slot evaluation failed: {}", e);
                    }
                }
            }
        }
    }

    let app_categories_json = serde_json::to_string(&slot_app_categories).unwrap_or_default();

    // Self-sign the slot when the agent is enrolled (ADR 0014). Pre-enrollment
    // the keys are empty and the slot is written unsigned (tamper-evident only).
    let signer = if config.private_key.is_empty() || config.public_key.is_empty() {
        None
    } else {
        Some(crate::db::SlotSigner {
            public_key: &config.public_key,
            private_key: &config.private_key,
        })
    };

    // Bind the effective scoring config (auditing rules + AI prompt) into the
    // signed payload so every score is tied to the rubric that produced it (#62).
    // Compute both from the same blob so config_hash == sha256(blob), which the cloud verifies.
    let config_blob = config.effective_config_blob();
    let config_hash = crate::db::sha256_hex_pub(&config_blob);
    // Persist the blob keyed by hash so this slot (or an old one in the backlog) can be backfilled
    // to the cloud on demand later, even after the config changes (#80).
    if let Err(e) = db.store_config_blob(&config_hash, &config_blob) {
        eprintln!("[Config] could not persist config blob: {e}");
    }

    let slot_res = db.insert_slot_summary(
        slot_start,
        final_focus_score,
        slot_active_segments,
        slot_idle_segments,
        slot_keystrokes,
        slot_clicks,
        &app_categories_json,
        final_reasoning.as_deref(),
        &config_hash,
        signer.as_ref(),
    );

    if let Err(err) = slot_res {
        eprintln!(
            "Error saving slot summary for slot {}: {:?}",
            slot_start, err
        );
    } else {
        println!(
            "[Aggregation] Slot summary successfully compiled for slot {}. Focus Score: {}% | Active/Idle: {}/{}",
            slot_start, final_focus_score, slot_active_segments, slot_idle_segments
        );
        if let Some(verdicts) = &minute_verdicts
            && let Err(e) = db.set_slot_minute_verdicts(slot_start, verdicts)
        {
            eprintln!("[Aggregation] could not store minute verdicts for slot {slot_start}: {e}");
        }
    }

    // Upload any not-yet-synced signed slots (best-effort; #115). Skips when not enrolled. Each
    // slot carries its config_hash; if the cloud doesn't yet have that config it rejects the slot,
    // and sync backfills the config from the local store before retrying (#80) — no speculative
    // pre-upload, no local "already sent" cache to go stale.
    if !config.agent_id.is_empty() {
        let base = crate::sync::cloud_base_url();
        match crate::sync::sync_signed_slots(db, &config.agent_id, &base, signer.as_ref()) {
            Ok(n) if n > 0 => println!("[Sync] Uploaded {n} slot(s) to the cloud."),
            Ok(_) => {}
            Err(e) => eprintln!("[Sync] {e}"),
        }

        // Work notes ride the same beat but their own chain, so a stalled note never
        // blocks an hour from syncing, or the reverse.
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs() as i64;
        match crate::sync::sync_work_summaries(db, &config.agent_id, &base, now, signer.as_ref()) {
            Ok(n) if n > 0 => println!("[Sync] Uploaded {n} work note(s) to the cloud."),
            Ok(_) => {}
            Err(e) => eprintln!("[Sync] {e}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_no_note_is_written_for_a_day_before_pairing() {
        // #179: after pairing, the backfill stops at the day the device was paired.
        let day = 86_400;
        let days = vec![(0, day), (day, 2 * day), (2 * day, 3 * day)];
        let paired_at = day + 3_600;

        assert_eq!(
            days_from_pairing(days.clone(), true, paired_at),
            vec![(day, 2 * day), (2 * day, 3 * day)],
            "the day that ended before pairing is dropped; the pairing day is kept"
        );
        assert_eq!(
            days_from_pairing(days.clone(), true, day),
            vec![(day, 2 * day), (2 * day, 3 * day)],
            "a day ending exactly at pairing is a day before it"
        );
        assert_eq!(
            days_from_pairing(days.clone(), false, paired_at),
            days,
            "before pairing every day gets a note for this machine"
        );
        assert_eq!(
            days_from_pairing(days.clone(), true, 0),
            days,
            "an unknown pairing time drops nothing"
        );
    }

    #[test]
    fn test_only_one_note_pass_runs_at_a_time() {
        // A pass that outlasts the minute must not be joined by the next one (#176).
        let first = NotePassGuard::acquire().expect("nothing else is running");
        assert!(
            NotePassGuard::acquire().is_none(),
            "a second pass stands aside"
        );
        drop(first);
        assert!(
            NotePassGuard::acquire().is_some(),
            "the next pass runs once it ends"
        );
    }
    use crate::config::AgentConfig;
    use crate::db::Database;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{SystemTime, UNIX_EPOCH};

    /// The reconciliation switch decides what the model is ever shown (#113): an
    /// ordinary day's prompt carries no Distracted episode and says so; a day
    /// with a material gap carries them and asks for the accounting.
    #[test]
    fn debrief_inputs_withhold_offwork_on_quiet_days_and_include_it_on_gap_days() {
        let db = Arc::new(create_test_db());
        let mut config = AgentConfig::default();
        config.distracting_apps = "youtube".to_string();
        config.productive_apps = "vscode, cursor".to_string();

        // Quiet day: four fully productive slots (40m, above the presence floor).
        for slot_idx in 0..4i64 {
            let slot = 600 + slot_idx * 600;
            for i in 0..10 {
                db.insert_minute_log(slot + i * 60, 80, 6, 0, 5.0, "Code", "billing.rs", false)
                    .unwrap();
            }
            aggregate_slot(&db, &config, slot);
        }
        let (day_start, day_end) = crate::db::local_day_bounds(600);
        let prep = prepare_debrief_inputs(&db, &config, day_start, day_end)
            .expect("a 40-minute fully productive day clears the presence floor");
        assert!(!prep.reconciliation);
        assert!(
            prep.activity_text.contains("ordinary day"),
            "quiet days say so: {}",
            prep.activity_text
        );
        assert!(
            !prep.activity_text.contains("Distracted"),
            "no off-work lines on a quiet day: {}",
            prep.activity_text
        );

        // Gap day, fresh db: 1 productive slot, then 70 minutes of YouTube —
        // 10 credited of 80 present, a 70-minute gap, comfortably past both
        // reconciliation floors.
        let db2 = Arc::new(create_test_db());
        for i in 0..10 {
            db2.insert_minute_log(600 + i * 60, 80, 6, 0, 5.0, "Code", "billing.rs", false)
                .unwrap();
        }
        aggregate_slot(&db2, &config, 600);
        for slot_idx in 0..7i64 {
            let slot = 1200 + slot_idx * 600;
            for i in 0..10 {
                db2.insert_minute_log(
                    slot + i * 60,
                    0,
                    2,
                    5,
                    3.0,
                    "YouTube",
                    "definitely leisure",
                    false,
                )
                .unwrap();
            }
            aggregate_slot(&db2, &config, slot);
        }
        let prep2 = prepare_debrief_inputs(&db2, &config, day_start, day_end)
            .expect("an 80-minute day clears the presence floor");
        assert!(
            prep2.reconciliation,
            "10 credited of 80 present is a material gap"
        );
        assert!(
            prep2.activity_text.contains("Distracted"),
            "gap days include the off-work episodes: {}",
            prep2.activity_text
        );
        assert!(
            prep2
                .activity_text
                .contains("account for where that time went"),
            "{}",
            prep2.activity_text
        );
        let episodes: Vec<crate::debrief::Episode> =
            serde_json::from_str(&prep2.episodes_json).unwrap();
        assert!(
            episodes
                .iter()
                .any(|e| e.matched_keyword.as_deref() == Some("youtube")),
            "the matched keyword is stored for the UI's correction control"
        );
    }

    /// The auditor is only as concrete as its input (#111): every line must carry
    /// the minute label, all three input counts, cursor travel, and the daemon's
    /// own state verdict.
    #[test]
    fn activity_line_carries_time_counts_travel_and_state() {
        let log = crate::db::MinuteLogData {
            timestamp: 1_756_363_260,
            keystroke_count: 94,
            mouse_click_count: 3,
            scroll_event_count: 12,
            active_app_name: "Terminal".into(),
            active_window_title: "ev-fleet-pilot — -zsh — 114×30".into(),
            low_entropy: false,
            mouse_movement_distance: 812.7,
        };
        let line = format_activity_line(&log, "Active");
        assert!(
            line.contains(
                "] App: 'Terminal', Title: 'ev-fleet-pilot — -zsh — 114×30', Keys: 94, \
                 Clicks: 3, Scrolls: 12, MouseTravel: 813px, State: Active"
            ),
            "unexpected line: {line}"
        );
        // The label is local wall-clock HH:MM — the times the reasoning will cite.
        assert!(line.starts_with('['), "leads with the minute label: {line}");
        let label = &line[1..line.find(']').unwrap()];
        assert_eq!(label.len(), 5, "HH:MM label, got {label}");
        assert_eq!(label.as_bytes()[2], b':');
    }

    use std::sync::atomic::{AtomicUsize, Ordering};
    static DB_COUNTER: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn test_title_probe_due_throttles_within_the_gap() {
        let now = 1_000_000_000_000;
        assert!(
            title_probe_due(0, now),
            "never checked -> probe immediately"
        );
        assert!(
            !title_probe_due(now - 1, now),
            "just checked -> do not re-probe"
        );
        assert!(
            !title_probe_due(now - (TITLE_PROBE_MIN_GAP_MS - 1), now),
            "inside the throttle window -> do not re-probe"
        );
        assert!(
            title_probe_due(now - TITLE_PROBE_MIN_GAP_MS, now),
            "at the gap -> probe"
        );
        assert!(
            title_probe_due(now - (TITLE_PROBE_MIN_GAP_MS * 20), now),
            "long past the gap -> probe"
        );
    }

    #[test]
    fn test_title_probe_due_survives_a_backwards_clock() {
        // Sleep/wake or a timezone change can move the wall clock backwards. A
        // naive `now - last >= gap` would then never fire again, freezing title
        // health at whatever it last read (issue #6, same trap as the old probe).
        let now = 1_000_000_000_000;
        assert!(
            title_probe_due(now + 60_000, now),
            "clock jumped backwards -> probe rather than latch"
        );
    }

    #[test]
    fn hidden_input_names_the_program_until_its_input_is_counted() {
        let state = TelemetryState::new();
        let named = || state.hidden_input_app.lock().unwrap().clone();

        state.record_hidden_input("Notepad", false, || false);
        assert_eq!(named(), None, "an idle minute raises nothing");

        state.record_hidden_input("Registry Editor", false, || true);
        assert_eq!(named().as_deref(), Some("Registry Editor"));

        state.record_hidden_input("Notepad", true, || unreachable!("input was counted"));
        assert_eq!(named().as_deref(), Some("Registry Editor"));

        state.record_hidden_input("Registry Editor", true, || {
            unreachable!("input was counted")
        });
        assert_eq!(named(), None);
    }

    #[test]
    fn test_blank_titles_flag_unreadable_only_after_a_streak() {
        let state = TelemetryState::new();
        assert!(
            state.window_titles_ok.load(Ordering::Relaxed),
            "starts optimistic — titles read fine everywhere but a withheld grant"
        );

        // One or two blank titles are normal (some windows genuinely have none).
        for i in 1..TITLE_UNREADABLE_STRIKES {
            state.record_title_observation(true, false, 1_000 * i as i64);
            assert!(
                state.window_titles_ok.load(Ordering::Relaxed),
                "must not alarm on {i} blank title(s)"
            );
        }

        // A sustained run is the redaction fingerprint (macOS withholds
        // kCGWindowName while the app name still resolves).
        state.record_title_observation(true, false, 9_000);
        assert!(!state.window_titles_ok.load(Ordering::Relaxed));
        assert_eq!(state.last_title_check_ms.load(Ordering::Relaxed), 9_000);

        // One real title clears it immediately — a regained grant must not wait
        // out another streak before the UI goes green again.
        state.record_title_observation(true, true, 10_000);
        assert!(state.window_titles_ok.load(Ordering::Relaxed));
        assert_eq!(state.empty_title_streak.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_unidentified_window_is_not_evidence_either_way() {
        // No frontmost window at all (empty desktop, space transition) says
        // nothing about permissions: it must neither strike nor clear.
        let state = TelemetryState::new();
        state.record_title_observation(true, false, 1_000);
        let streak_before = state.empty_title_streak.load(Ordering::Relaxed);

        for i in 0..TITLE_UNREADABLE_STRIKES * 3 {
            state.record_title_observation(false, false, 2_000 + i as i64);
        }

        assert!(
            state.window_titles_ok.load(Ordering::Relaxed),
            "an unreadable window must never flag titles as redacted"
        );
        assert_eq!(
            state.empty_title_streak.load(Ordering::Relaxed),
            streak_before,
            "the streak is untouched by observations that identified no app"
        );
    }

    fn create_test_db() -> Database {
        let count = DB_COUNTER.fetch_add(1, Ordering::Relaxed);
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = PathBuf::from(format!(
            "/tmp/tenby10_daemon_test_{}_{}.db",
            timestamp, count
        ));
        Database::new(path).unwrap()
    }

    #[test]
    fn test_aggregate_static_mode() {
        let db = Arc::new(create_test_db());
        let mut config = AgentConfig::default();
        config.engine_mode = "static".to_string();
        config.distracting_apps = "youtube,twitter".to_string();

        // Insert a few logs for slot 600 (10:10:00 to 10:20:00 roughly)
        for i in 0..10 {
            db.insert_minute_log(
                600 + i * 60,
                100, // keystrokes
                10,  // clicks
                0,   // scrolls
                0.0, // mouse movement
                "Terminal",
                "vim main.rs",
                false, // not low entropy
            )
            .unwrap();
        }

        // Aggregate slot 600
        aggregate_slot(&db, &config, 600);

        // Verify aggregation
        let conn = db.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT focus_score, active_segments, idle_segments, llm_reasoning FROM slot_summaries WHERE slot_start = 600").unwrap();
        let mut rows = stmt.query([]).unwrap();
        if let Some(row) = rows.next().unwrap() {
            let focus_score: u32 = row.get(0).unwrap();
            let active_segments: u32 = row.get(1).unwrap();
            let idle_segments: u32 = row.get(2).unwrap();

            assert_eq!(focus_score, 100); // 10 productive segments / 10 = 100%
            assert_eq!(active_segments, 10);
            assert_eq!(idle_segments, 0);
        } else {
            panic!("Slot summary not found in database");
        }
    }

    #[test]
    fn test_aggregate_llm_mode_fallback() {
        let db = Arc::new(create_test_db());
        let mut config = AgentConfig::default();
        config.engine_mode = "llm".to_string();
        // Missing provider and API key so LLM factory returns None, forcing a graceful fallback to 0 score without crashing.

        for i in 0..10 {
            db.insert_minute_log(
                600 + i * 60,
                0,   // no keys
                0,   // no clicks -> idle
                0,   // scrolls
                0.0, // mouse movement
                "Terminal",
                "vim main.rs",
                true, // low entropy
            )
            .unwrap();
        }

        aggregate_slot(&db, &config, 600);

        let conn = db.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT focus_score FROM slot_summaries WHERE slot_start = 600")
            .unwrap();
        let mut rows = stmt.query([]).unwrap();
        if let Some(row) = rows.next().unwrap() {
            let focus_score: u32 = row.get(0).unwrap();
            // Since LLM fails/returns None, it leaves `final_focus_score` at its default initial value of 0.
            // Wait, does it? Let's check: final_focus_score is initialized to 0. It tries LLM, it fails, so it remains 0.
            assert_eq!(focus_score, 0);
        } else {
            panic!("Slot summary not found in database");
        }
    }

    #[test]
    fn test_aggregate_partial_slot_adr0006() {
        let db = Arc::new(create_test_db());
        let mut config = AgentConfig::default();
        config.engine_mode = "static".to_string();

        // Insert only 4 logs for slot 600
        for i in 0..4 {
            db.insert_minute_log(
                600 + i * 60,
                100,
                10,
                0,
                0.0,
                "Terminal",
                "vim main.rs",
                false,
            )
            .unwrap();
        }

        aggregate_slot(&db, &config, 600);

        let conn = db.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT focus_score, active_segments FROM slot_summaries WHERE slot_start = 600",
            )
            .unwrap();
        let mut rows = stmt.query([]).unwrap();
        if let Some(row) = rows.next().unwrap() {
            let focus_score: u32 = row.get(0).unwrap();
            let active_segments: u32 = row.get(1).unwrap();

            assert_eq!(active_segments, 4);
            assert_eq!(focus_score, 40); // 4 segments / 10 denominator = 40%
        } else {
            panic!("Slot summary not found");
        }
    }

    #[test]
    fn test_aggregate_contextual_idle_forgiveness_approved() {
        let db = Arc::new(create_test_db());
        let mut config = AgentConfig::default();
        config.engine_mode = "static".to_string();

        // 8 minutes of active work in slot 600
        for i in 0..8 {
            db.insert_minute_log(
                600 + i * 60,
                100,
                10,
                0,
                0.0,
                "Terminal",
                "vim main.rs",
                false,
            )
            .unwrap();
        }

        // 2 minutes of trailing idle in slot 600
        for i in 8..10 {
            db.insert_minute_log(600 + i * 60, 0, 0, 0, 0.0, "Terminal", "vim main.rs", false)
                .unwrap();
        }

        // 2 minutes of idle at start of slot 1200 (future)
        for i in 0..2 {
            db.insert_minute_log(
                1200 + i * 60,
                0,
                0,
                0,
                0.0,
                "Terminal",
                "vim main.rs",
                false,
            )
            .unwrap();
        }
        // Then user resumes work at minute 2 of future slot
        db.insert_minute_log(
            1200 + 2 * 60,
            100,
            10,
            0,
            0.0,
            "Terminal",
            "vim main.rs",
            false,
        )
        .unwrap();

        // Total pause is 2 + 2 = 4 minutes (<= 5). Trailing 2 minutes in slot 600 should be forgiven!
        aggregate_slot(&db, &config, 600);

        let conn = db.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT focus_score, active_segments, idle_segments FROM slot_summaries WHERE slot_start = 600").unwrap();
        let mut rows = stmt.query([]).unwrap();
        if let Some(row) = rows.next().unwrap() {
            let focus_score: u32 = row.get(0).unwrap();
            let active_segments: u32 = row.get(1).unwrap();
            let idle_segments: u32 = row.get(2).unwrap();

            assert_eq!(active_segments, 10);
            assert_eq!(idle_segments, 0);
            assert_eq!(focus_score, 100); // 8 active + 1 grace + 1 forgiven = 10
        } else {
            panic!("Slot summary not found");
        }
    }

    #[test]
    fn test_aggregate_contextual_idle_forgiveness_rejected() {
        let db = Arc::new(create_test_db());
        let mut config = AgentConfig::default();
        config.engine_mode = "static".to_string();

        // 7 minutes of active work in slot 600
        for i in 0..7 {
            db.insert_minute_log(
                600 + i * 60,
                100,
                10,
                0,
                0.0,
                "Terminal",
                "vim main.rs",
                false,
            )
            .unwrap();
        }

        // 3 minutes of trailing idle in slot 600
        for i in 7..10 {
            db.insert_minute_log(600 + i * 60, 0, 0, 0, 0.0, "Terminal", "vim main.rs", false)
                .unwrap();
        }

        // 3 minutes of idle at start of slot 1200 (future)
        for i in 0..3 {
            db.insert_minute_log(
                1200 + i * 60,
                0,
                0,
                0,
                0.0,
                "Terminal",
                "vim main.rs",
                false,
            )
            .unwrap();
        }
        // Then user resumes work at minute 3 of future slot
        db.insert_minute_log(
            1200 + 3 * 60,
            100,
            10,
            0,
            0.0,
            "Terminal",
            "vim main.rs",
            false,
        )
        .unwrap();

        // Total pause is 3 + 3 = 6 minutes (> 5). Trailing 3 minutes in slot 600 should NOT be forgiven!
        aggregate_slot(&db, &config, 600);

        let conn = db.conn.lock().unwrap();
        let mut stmt = conn.prepare("SELECT focus_score, active_segments, idle_segments FROM slot_summaries WHERE slot_start = 600").unwrap();
        let mut rows = stmt.query([]).unwrap();
        if let Some(row) = rows.next().unwrap() {
            let focus_score: u32 = row.get(0).unwrap();
            let active_segments: u32 = row.get(1).unwrap();
            let idle_segments: u32 = row.get(2).unwrap();

            assert_eq!(active_segments, 8);
            assert_eq!(idle_segments, 2);
            assert_eq!(focus_score, 80); // 7 active + 1 grace = 8 segments / 10 = 80%
        } else {
            panic!("Slot summary not found");
        }
    }

    #[test]
    fn test_aggregate_silent_meeting_is_capped() {
        // A browser tab whose title merely contains a meeting keyword — the
        // weak tier, which any rename produces — must not bill a slot on zero
        // input for the whole slot (ADR 0002 addendum). Only
        // MEETING_NO_INPUT_STREAK_CAP minutes count; the rest demote to Idle.
        let db = Arc::new(create_test_db());
        let mut config = AgentConfig::default();
        config.engine_mode = "static".to_string();

        for i in 0..10 {
            db.insert_minute_log(600 + i * 60, 0, 0, 0, 0.0, "Google Chrome", "zoom", false)
                .unwrap();
        }

        aggregate_slot(&db, &config, 600);

        let conn = db.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT focus_score, active_segments, idle_segments FROM slot_summaries WHERE slot_start = 600")
            .unwrap();
        let mut rows = stmt.query([]).unwrap();
        let row = rows.next().unwrap().expect("slot summary");
        let focus_score: u32 = row.get(0).unwrap();
        let active_segments: u32 = row.get(1).unwrap();
        let idle_segments: u32 = row.get(2).unwrap();

        assert_eq!(active_segments, MEETING_NO_INPUT_STREAK_CAP);
        assert_eq!(idle_segments, 10 - MEETING_NO_INPUT_STREAK_CAP);
        assert_eq!(focus_score, 30);
        assert!(
            focus_score < crate::db::BILLABLE_FOCUS_THRESHOLD,
            "a silent meeting slot must fall below the billable gate"
        );
    }

    #[test]
    fn test_aggregate_interactive_meeting_is_fully_credited() {
        // A genuine meeting where the user interacts periodically never trips the
        // streak cap (input resets it), so it stays fully credited.
        let db = Arc::new(create_test_db());
        let mut config = AgentConfig::default();
        config.engine_mode = "static".to_string();

        for i in 0..10 {
            let has_input = i % 4 == 0; // input at minutes 0, 4, 8
            let (keys, clicks) = if has_input { (100, 10) } else { (0, 0) };
            db.insert_minute_log(
                600 + i * 60,
                keys,
                clicks,
                0,
                0.0,
                "zoom",
                "Zoom Meeting",
                false,
            )
            .unwrap();
        }

        aggregate_slot(&db, &config, 600);

        let conn = db.conn.lock().unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT focus_score, active_segments FROM slot_summaries WHERE slot_start = 600",
            )
            .unwrap();
        let mut rows = stmt.query([]).unwrap();
        let row = rows.next().unwrap().expect("slot summary");
        let focus_score: u32 = row.get(0).unwrap();
        let active_segments: u32 = row.get(1).unwrap();

        assert_eq!(active_segments, 10);
        assert_eq!(focus_score, 100);
    }

    #[test]
    fn test_aggregate_idle_forgiveness_rejects_tampered_resumption() {
        // Idle forgiveness must only trigger on a *genuine* resumption. A
        // low-entropy (automated) tap after the pause does not rescue the slot
        // (ADR 0011 addendum).
        let db = Arc::new(create_test_db());
        let mut config = AgentConfig::default();
        config.engine_mode = "static".to_string();

        // 8 minutes of genuine active work, then 2 trailing idle in slot 600.
        // Uses a neutral (non-productive) app so the trailing idle minutes are
        // plain Idle, not PassiveReview — isolating the forgiveness behavior.
        for i in 0..8 {
            db.insert_minute_log(600 + i * 60, 100, 10, 0, 0.0, "GenericApp", "task", false)
                .unwrap();
        }
        for i in 8..10 {
            db.insert_minute_log(600 + i * 60, 0, 0, 0, 0.0, "GenericApp", "task", false)
                .unwrap();
        }

        // Future slot: 2 idle minutes, then a TAMPERED tap (low_entropy = true).
        for i in 0..2 {
            db.insert_minute_log(1200 + i * 60, 0, 0, 0, 0.0, "GenericApp", "task", false)
                .unwrap();
        }
        db.insert_minute_log(1200 + 2 * 60, 100, 10, 0, 0.0, "GenericApp", "task", true)
            .unwrap();

        aggregate_slot(&db, &config, 600);

        let conn = db.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT focus_score, active_segments, idle_segments FROM slot_summaries WHERE slot_start = 600")
            .unwrap();
        let mut rows = stmt.query([]).unwrap();
        let row = rows.next().unwrap().expect("slot summary");
        let focus_score: u32 = row.get(0).unwrap();
        let active_segments: u32 = row.get(1).unwrap();
        let idle_segments: u32 = row.get(2).unwrap();

        // Forgiveness rejected: the 2 trailing idle minutes are NOT reclassified.
        assert_eq!(active_segments, 8);
        assert_eq!(idle_segments, 2);
        assert_eq!(focus_score, 80);
    }

    /// Read (active_segments, idle_segments, focus_score) for a slot.
    fn read_slot(db: &Database, slot_start: i64) -> (u32, u32, u32) {
        let conn = db.conn.lock().unwrap();
        let mut stmt = conn
            .prepare("SELECT active_segments, idle_segments, focus_score FROM slot_summaries WHERE slot_start = ?1")
            .unwrap();
        let mut rows = stmt.query([slot_start]).unwrap();
        let row = rows.next().unwrap().expect("slot summary");
        (
            row.get(0).unwrap(),
            row.get(1).unwrap(),
            row.get(2).unwrap(),
        )
    }

    #[test]
    fn test_aggregate_silent_strong_meeting_holds_a_slot() {
        // Strong evidence — the native client is frontmost — is not reachable by
        // renaming a window, so the spoof surface the weak cap absorbs is absent
        // and a silent call holds the slot (#126).
        let db = Arc::new(create_test_db());
        let mut config = AgentConfig::default();
        config.engine_mode = "static".to_string();

        for i in 0..10 {
            db.insert_minute_log(600 + i * 60, 0, 0, 0, 0.0, "zoom.us", "Zoom Meeting", false)
                .unwrap();
        }

        aggregate_slot(&db, &config, 600);
        let (active, idle, focus) = read_slot(&db, 600);
        assert_eq!(active, 10, "a silent call on strong evidence is credited");
        assert_eq!(idle, 0);
        assert_eq!(focus, 100);
    }

    #[test]
    fn test_aggregate_zoom_web_client_call_is_credited() {
        // End to end over the sequence this issue was filed from: the join page
        // identifies Zoom, then the web client retitles the tab to the meeting
        // topic and no minute of the call identifies a meeting again.
        let db = Arc::new(create_test_db());
        let mut config = AgentConfig::default();
        config.engine_mode = "static".to_string();

        db.insert_minute_log(
            600,
            30,
            14,
            0,
            0.0,
            "Google Chrome",
            "Join from Zoom Workplace app - Zoom",
            false,
        )
        .unwrap();
        for i in 1..10 {
            db.insert_minute_log(
                600 + i * 60,
                0,
                0,
                0,
                0.0,
                "Google Chrome",
                "Joe Yetter <> Pablo Fernandez \u{1f50a}",
                false,
            )
            .unwrap();
        }

        aggregate_slot(&db, &config, 600);
        let (active, idle, focus) = read_slot(&db, 600);
        assert_eq!(active, 10, "the call is credited for its duration");
        assert_eq!(idle, 0);
        assert_eq!(focus, 100);
    }

    #[test]
    fn test_meeting_is_carried_across_a_slot_boundary() {
        // Calls do not begin on slot boundaries. The join page lands in the
        // previous slot, so scoring this one from cold would lose the session
        // and the whole call would read as idle (#126).
        let db = Arc::new(create_test_db());
        let mut config = AgentConfig::default();
        config.engine_mode = "static".to_string();

        db.insert_minute_log(
            1140, // last minute of the previous slot
            30,
            14,
            0,
            0.0,
            "Google Chrome",
            "Join from Zoom Workplace app - Zoom",
            false,
        )
        .unwrap();
        for i in 0..10 {
            db.insert_minute_log(
                1200 + i * 60,
                0,
                0,
                0,
                0.0,
                "Google Chrome",
                "Joe Yetter <> Pablo Fernandez",
                false,
            )
            .unwrap();
        }

        aggregate_slot(&db, &config, 1200);
        let (active, idle, focus) = read_slot(&db, 1200);
        assert_eq!(active, 10, "the call continues into this slot");
        assert_eq!(idle, 0);
        assert_eq!(focus, 100);
    }

    #[test]
    fn test_a_gap_in_the_record_does_not_carry_a_meeting() {
        // Same shape, but the machine was locked or asleep between the join page
        // and the window we are scoring. Nothing is known about that interval, so
        // the session must not survive it.
        let db = Arc::new(create_test_db());
        let mut config = AgentConfig::default();
        config.engine_mode = "static".to_string();

        db.insert_minute_log(
            600,
            30,
            14,
            0,
            0.0,
            "Google Chrome",
            "Join from Zoom Workplace app - Zoom",
            false,
        )
        .unwrap();
        // ...then nothing until the next slot: a gap well past the tolerance.
        for i in 0..10 {
            db.insert_minute_log(
                1200 + i * 60,
                0,
                0,
                0,
                0.0,
                "Google Chrome",
                "Joe Yetter <> Pablo Fernandez",
                false,
            )
            .unwrap();
        }

        aggregate_slot(&db, &config, 1200);
        let (active, idle, _) = read_slot(&db, 1200);
        assert_eq!(active, 0, "no credit is carried across the gap");
        assert_eq!(idle, 10);
    }

    fn insert_silent_meeting(db: &Database, slot_start: i64, minutes: i64) {
        for i in 0..minutes {
            db.insert_minute_log(
                slot_start + i * 60,
                0,
                0,
                0,
                0.0,
                "Google Chrome",
                "zoom",
                false,
            )
            .unwrap();
        }
    }

    #[test]
    fn test_aggregate_meeting_cap_boundary_off_by_one() {
        // Exactly CAP silent minutes are all credited; the CAP+1th is the first
        // demoted. Pins the `> CAP` boundary.
        let cap = MEETING_NO_INPUT_STREAK_CAP as i64;
        let mut config = AgentConfig::default();
        config.engine_mode = "static".to_string();

        let db_at = Arc::new(create_test_db());
        insert_silent_meeting(&db_at, 600, cap); // exactly CAP minutes
        aggregate_slot(&db_at, &config, 600);
        let (active, idle, _) = read_slot(&db_at, 600);
        assert_eq!(
            active, MEETING_NO_INPUT_STREAK_CAP,
            "all CAP minutes credited"
        );
        assert_eq!(idle, 0, "none demoted at exactly CAP");

        let db_over = Arc::new(create_test_db());
        insert_silent_meeting(&db_over, 600, cap + 1); // one over CAP
        aggregate_slot(&db_over, &config, 600);
        let (active, idle, _) = read_slot(&db_over, 600);
        assert_eq!(
            active, MEETING_NO_INPUT_STREAK_CAP,
            "still only CAP credited"
        );
        assert_eq!(idle, 1, "the CAP+1th minute is demoted");
    }

    #[test]
    fn test_aggregate_meeting_streak_resets_and_recovers() {
        // 5 silent meeting, 1 real input, 4 silent meeting. The input must reset
        // the streak so the second silent run is credited fresh (not stuck demoted).
        let db = Arc::new(create_test_db());
        let mut config = AgentConfig::default();
        config.engine_mode = "static".to_string();

        for i in 0..5 {
            db.insert_minute_log(600 + i * 60, 0, 0, 0, 0.0, "Google Chrome", "zoom", false)
                .unwrap();
        }
        db.insert_minute_log(
            600 + 5 * 60,
            100,
            10,
            0,
            0.0,
            "Google Chrome",
            "zoom",
            false,
        )
        .unwrap();
        for i in 6..10 {
            db.insert_minute_log(600 + i * 60, 0, 0, 0, 0.0, "Google Chrome", "zoom", false)
                .unwrap();
        }

        aggregate_slot(&db, &config, 600);
        let (active, idle, focus) = read_slot(&db, 600);
        // run1: 3 credited + 2 demoted; input: 1; run2: 3 credited + 1 demoted.
        assert_eq!(active, 7);
        assert_eq!(idle, 3);
        assert_eq!(focus, 70);
    }

    #[test]
    fn test_aggregate_meeting_slot_bills_with_genuine_input() {
        // Corroboration: one genuine input at the start of an otherwise-silent
        // meeting keeps the slot billable (>= gate), where a fully silent meeting
        // slot (see test_aggregate_silent_meeting_is_capped) would not.
        let db = Arc::new(create_test_db());
        let mut config = AgentConfig::default();
        config.engine_mode = "static".to_string();

        db.insert_minute_log(600, 100, 10, 0, 0.0, "Google Chrome", "zoom", false)
            .unwrap();
        for i in 1..10 {
            db.insert_minute_log(600 + i * 60, 0, 0, 0, 0.0, "Google Chrome", "zoom", false)
                .unwrap();
        }

        aggregate_slot(&db, &config, 600);
        let (active, _idle, focus) = read_slot(&db, 600);
        // 1 active input + 3 credited meeting = 4 active = 40%.
        assert_eq!(active, 4);
        assert_eq!(focus, 40);
        assert!(
            focus >= crate::db::BILLABLE_FOCUS_THRESHOLD,
            "one genuine interaction should keep a real meeting billable"
        );
    }

    #[test]
    fn test_meeting_creditable_ceiling() {
        // No demotions -> LLM is unconstrained.
        assert_eq!(meeting_creditable_ceiling(10, 0), 100);
        // A fully silent 10-min meeting demotes 7 -> ceiling matches the static 30%.
        assert_eq!(meeting_creditable_ceiling(10, 7), 30);
        // Partial slots and full demotion.
        assert_eq!(meeting_creditable_ceiling(4, 1), 30);
        assert_eq!(meeting_creditable_ceiling(10, 10), 0);
        // Saturating: never underflows.
        assert_eq!(meeting_creditable_ceiling(3, 5), 0);
    }

    /// A loopback OpenAI-compatible auditor that serves one scoring request. It gives
    /// the slot's minutes `verdicts` in order (a shorter list leaves the rest without
    /// one) and a `score` of 100, which the daemon must not read (#190).
    fn auditor_server(verdicts: &'static [&'static str]) -> String {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        std::thread::spawn(move || {
            use std::io::{BufRead, Read, Write};
            let (mut stream, _) = listener.accept().unwrap();
            let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
            let mut length = 0;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                if line == "\r\n" {
                    break;
                }
                if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                    length = value.trim().parse().unwrap();
                }
            }
            let mut body = vec![0; length];
            reader.read_exact(&mut body).unwrap();
            let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
            let minutes: serde_json::Map<String, serde_json::Value> =
                request["messages"][1]["content"]
                    .as_str()
                    .unwrap()
                    .lines()
                    .filter(|line| line.starts_with('[') && line.as_bytes().get(6) == Some(&b']'))
                    .zip(verdicts)
                    .map(|(line, verdict)| (line[1..6].to_string(), serde_json::json!(verdict)))
                    .collect();
            let content = serde_json::json!({
                "score": 100,
                "reasoning": "Stand-in auditor.",
                "minutes": minutes,
            })
            .to_string();
            let reply = serde_json::json!({ "choices": [{ "message": { "content": content } }] })
                .to_string();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}",
                reply.len()
            )
            .unwrap();
        });
        format!("http://{addr}")
    }

    /// Ten minutes of steady input in a browser, which the rules alone score 100,
    /// aggregated in AI mode against [`auditor_server`].
    fn ai_scored_browser_slot(verdicts: &'static [&'static str]) -> crate::db::SlotSummaryView {
        let db = create_test_db();
        for i in 0..10 {
            db.insert_minute_log(
                600 + i * 60,
                40,
                3,
                6,
                500.0,
                "Google Chrome",
                "Headlines",
                false,
            )
            .unwrap();
        }
        let config = AgentConfig {
            engine_mode: "llm".to_string(),
            llm_provider: "openai".to_string(),
            llm_base_url: auditor_server(verdicts),
            llm_model: "stand-in".to_string(),
            ..Default::default()
        };
        aggregate_slot(&db, &config, 600);
        db.get_recent_slot_summaries(1).unwrap().remove(0)
    }

    /// In AI mode the score is arithmetic on the auditor's verdicts (#190): ten points
    /// per productive or meeting minute, whatever number the reply puts in `score`.
    #[test]
    fn test_ai_mode_score_is_computed_from_the_verdicts() {
        let slot = ai_scored_browser_slot(&[
            "productive",
            "productive",
            "meeting",
            "distracted",
            "distracted",
            "distracted",
            "distracted",
            "distracted",
            "distracted",
            "idle",
        ]);
        assert_eq!(
            slot.focus_score, 30,
            "3 credited minutes, not the reply's 100"
        );
        assert_eq!(slot.app_categories["Productive"], 2);
        assert_eq!(slot.app_categories["Meeting"], 1);
        assert_eq!(slot.app_categories["Waste"], 6);
        assert_eq!(slot.app_categories["Inactive"], 1);
        assert_eq!(slot.llm_reasoning.as_deref(), Some("Stand-in auditor."));
    }

    /// A reply that misses a minute is treated like a failed one (#190): the slot is
    /// scored by the rules, with the rule breakdown and no AI reasoning beside it.
    #[test]
    fn test_ai_mode_without_every_verdict_stays_rule_scored() {
        let slot = ai_scored_browser_slot(&["distracted", "distracted", "distracted"]);
        assert_eq!(slot.focus_score, 100);
        assert_eq!(slot.app_categories["Productive"], 10);
        assert_eq!(slot.app_categories.get("Waste"), None);
        assert_eq!(slot.llm_reasoning, None);
    }

    /// In AI mode the breakdown beside the score comes from the auditor's verdicts
    /// (#186), except for minutes the rules hold, and only when every minute has one.
    #[test]
    fn test_tally_from_verdicts() {
        let minute = |timestamp: i64, keys: u32| crate::db::MinuteLogData {
            timestamp,
            keystroke_count: keys,
            mouse_click_count: 0,
            scroll_event_count: 0,
            active_app_name: "Google Chrome".into(),
            active_window_title: "Morning headlines".into(),
            low_entropy: false,
            mouse_movement_distance: 0.0,
        };
        let logs = vec![
            minute(1_756_363_200, 40),
            minute(1_756_363_260, 12),
            minute(1_756_363_320, 0),
            minute(1_756_363_380, 0),
        ];
        // The rules call the input minutes productive; the third minute is flagged
        // and the fourth is a meeting minute past the silence cap.
        let rule_categories = ["Productive", "Productive", "Tampered", "Inactive"];
        let held = [false, false, true, true];
        let reply = |words: [&str; 4]| -> HashMap<String, String> {
            logs.iter()
                .zip(words)
                .map(|(log, word)| (minute_label(log.timestamp), word.to_string()))
                .collect()
        };

        let (tally, per_minute) = tally_from_verdicts(
            &logs,
            &rule_categories,
            &held,
            &reply(["distracted", "Productive", "productive", "meeting"]),
        )
        .expect("every minute has a verdict");
        assert_eq!(tally.get("Waste"), Some(&1));
        assert_eq!(tally.get("Productive"), Some(&1));
        // Held minutes keep the rule verdict whatever the auditor said.
        assert_eq!(tally.get("Tampered"), Some(&1));
        assert_eq!(tally.get("Inactive"), Some(&1));
        assert_eq!(tally.get("Meeting"), None);
        assert_eq!(per_minute[&1_756_363_200], "Waste");
        assert_eq!(per_minute[&1_756_363_320], "Tampered");

        // The model echoing the line's brackets is still the same minute.
        let bracketed: HashMap<String, String> = reply(["idle", "idle", "idle", "idle"])
            .into_iter()
            .map(|(time, word)| (format!("[{time}]"), word))
            .collect();
        assert!(tally_from_verdicts(&logs, &rule_categories, &held, &bracketed).is_some());

        // A missing minute or an unknown word leaves the rule breakdown in place.
        let mut partial = reply(["idle", "idle", "idle", "idle"]);
        partial.remove(&minute_label(logs[1].timestamp));
        assert!(tally_from_verdicts(&logs, &rule_categories, &held, &partial).is_none());
        assert!(
            tally_from_verdicts(
                &logs,
                &rule_categories,
                &held,
                &reply(["idle", "reading", "idle", "idle"])
            )
            .is_none()
        );
        assert!(tally_from_verdicts(&logs, &rule_categories, &held, &HashMap::new()).is_none());
    }

    // --- (A) End-to-end: cheating does not pay. ---

    #[test]
    fn test_tampered_slot_does_not_bill() {
        // Heavy input every minute, but every minute flagged as automated
        // (low_entropy = true). The slot must score 0 and fall below the billable
        // gate — proving detection is wired through classification INTO billing,
        // not just that the entropy function returns a boolean.
        let db = Arc::new(create_test_db());
        let mut config = AgentConfig::default();
        config.engine_mode = "static".to_string();
        for i in 0..10 {
            db.insert_minute_log(
                600 + i * 60,
                100,
                10,
                0,
                0.0,
                "Terminal",
                "vim main.rs",
                true,
            )
            .unwrap();
        }

        aggregate_slot(&db, &config, 600);
        let (active, idle, focus) = read_slot(&db, 600);
        assert_eq!(active, 0, "tampered minutes are never active");
        assert_eq!(idle, 10);
        assert_eq!(focus, 0);
        assert!(
            focus < crate::db::BILLABLE_FOCUS_THRESHOLD,
            "a fully tampered slot must not bill"
        );
    }

    // --- (B) Rolling anti-automation window machinery (the #85 fix). ---

    #[test]
    fn test_trim_front_caps_to_max_and_drops_oldest() {
        let mut v: Vec<i64> = (0..10).collect();
        trim_front(&mut v, 4);
        assert_eq!(
            v,
            vec![6, 7, 8, 9],
            "keeps the most recent, drops the oldest"
        );
        let mut under = vec![1, 2];
        trim_front(&mut under, 4);
        assert_eq!(under, vec![1, 2], "no-op below the cap");
    }

    #[test]
    fn test_reset_minute_preserves_window_but_clear_empties() {
        let state = TelemetryState::new();
        state.record_key_interval(100);
        state.record_key_interval(120);
        state.record_mouse_position(1.0, 2.0, 10);

        // A per-minute reset must NOT wipe the rolling anti-automation window,
        // otherwise low-rate automation could never accumulate.
        state.reset_minute();
        assert_eq!(state.keystroke_intervals.lock().unwrap().len(), 2);
        assert_eq!(state.mouse_positions.lock().unwrap().len(), 1);

        // An explicit clear (pause/lock) does empty it.
        state.clear_entropy_window();
        assert!(state.keystroke_intervals.lock().unwrap().is_empty());
        assert!(state.mouse_positions.lock().unwrap().is_empty());
    }

    #[test]
    fn test_low_rate_macro_accumulates_across_minutes() {
        // The #85 fix, at the state level: a ~1-key/min macro records one interval
        // per simulated minute with a per-minute reset between each. The window
        // must retain them across minutes so the accumulated series is flagged —
        // the old per-minute buffer would clear after each minute and never see it.
        let state = TelemetryState::new();
        for i in 0..7 {
            state.record_key_interval(60_000 + (i as i64 % 3) * 100);
            state.reset_minute();
        }
        let intervals = state.keystroke_intervals.lock().unwrap().clone();
        assert_eq!(intervals.len(), 7, "samples survive the minute boundaries");
        assert!(
            crate::entropy::is_keyboard_macro(&intervals),
            "the accumulated 1/min series is flagged"
        );
    }

    #[test]
    fn test_record_key_interval_trims_to_window() {
        let state = TelemetryState::new();
        for i in 0..(KEY_INTERVAL_WINDOW + 50) {
            state.record_key_interval(i as i64);
        }
        let buf = state.keystroke_intervals.lock().unwrap();
        assert_eq!(buf.len(), KEY_INTERVAL_WINDOW, "capped to the window size");
        assert_eq!(*buf.first().unwrap(), 50, "oldest samples dropped");
    }

    #[test]
    fn test_work_notes_follow_the_ai_engine_switch() {
        // #96, stated as the scenario it came from: a provider and key are configured,
        // so the note path *would* have called out to the network. Whether it does is
        // now the engine switch's decision.
        let mut config = AgentConfig::default();
        config.llm_provider = "openai".to_string();
        config.llm_api_key = "test_key".to_string();
        assert!(
            crate::llm::get_llm_provider(&config).is_some(),
            "the scenario requires an AI that would actually have been called"
        );
        let has_provider = true;

        assert!(
            work_notes_enabled("llm", false, has_provider),
            "engine on, notes on, AI configured -> the note is written"
        );
        assert!(
            !work_notes_enabled("static", false, has_provider),
            "engine off -> no note and no request, however well configured the AI is"
        );

        // The two pre-existing gates still hold on their own terms.
        assert!(
            !work_notes_enabled("llm", true, has_provider),
            "an explicit opt-out still wins with the engine on"
        );
        assert!(
            !work_notes_enabled("llm", false, false),
            "no AI configured -> nothing to call"
        );
    }
}
