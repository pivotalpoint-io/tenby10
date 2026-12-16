//! The opt-in usage report. Off unless the person switches it on.
//!
//! When `share_usage_counts` is on in `config.json` (the "Share usage counts" switch
//! in Settings → Connect, or "Share" on the home screen question), the app sends one
//! request at most once every 24 hours: `POST {cloud base url}/api/v1/usage` with a
//! fixed `User-Agent`, no cookies and no auth. The body has exactly the seven fields of
//! [`UsageReport`], built in [`build_report`], the one place it is made. It carries no
//! identifier of any kind, and never hours, scores, app names, window titles, notes or
//! rules. A missing or unreadable setting means off, and the setting is read before
//! every send. Development builds never send.
//!
//! The last body, exactly as sent, and when it went are kept in
//! `~/.tenby10/usage_report.json`. Settings shows the body that would go now, built
//! by the same function and shown one field per line.
//!
//! See AUDIT.md §2, item 5.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

/// The path the report is posted to, on the same base URL the daemon's sync uses.
pub const USAGE_PATH: &str = "/api/v1/usage";
/// Sent as the `User-Agent`. Fixed: it carries no version and nothing about the device.
const USER_AGENT: &str = "tenby10-usage-report";
/// The body's format. Bumped only if the fields change, and AUDIT.md with it.
pub const SCHEMA: u32 = 1;

/// How often a report may go.
const REPORT_INTERVAL_SECS: i64 = 24 * 60 * 60;
/// Wait after launch before the first look, so the report never competes with start-up.
/// A "yes" ends the wait at once.
const FIRST_LOOK_DELAY: Duration = Duration::from_secs(120);
/// How often the loop wakes to see whether a report is due. Waking is local only.
const WAKE_INTERVAL: Duration = Duration::from_secs(60 * 60);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);

/// The operating system, as the report names it.
pub const OS: &str = if cfg!(target_os = "macos") {
    "macos"
} else if cfg!(target_os = "windows") {
    "windows"
} else {
    "linux"
};

/// How far setup got. Ordered: the report sends the furthest one reached.
#[derive(serde::Serialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Stage {
    /// The app runs but lacks a permission it needs to count activity (macOS only).
    Opened,
    /// Permissions are in place and nothing has been recorded yet.
    Ready,
    /// At least one ten-minute record exists.
    Recording,
    /// This computer is paired.
    Connected,
}

/// The furthest stage reached. `permissions_missing` is the check behind the home
/// screen's permissions banner ([`crate::PermissionsStatus::any_missing`]); it is
/// always false on Windows and Linux, which ask for no permission.
pub fn stage(paired: bool, has_record: bool, permissions_missing: bool) -> Stage {
    if paired {
        Stage::Connected
    } else if has_record {
        Stage::Recording
    } else if permissions_missing {
        Stage::Opened
    } else {
        Stage::Ready
    }
}

/// The whole report. These seven fields, in this order, and nothing else.
#[derive(serde::Serialize, Clone, Debug, PartialEq, Eq)]
pub struct UsageReport {
    pub schema: u32,
    pub app_version: String,
    pub os: &'static str,
    pub install_week: String,
    pub stage: Stage,
    pub active_days_7: u32,
    pub ai: bool,
}

/// What the report is made from, gathered on this machine by [`gather_facts`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Facts {
    pub app_version: String,
    pub install_week: String,
    pub paired: bool,
    pub has_record: bool,
    pub permissions_missing: bool,
    pub active_days_7: u32,
    pub ai: bool,
}

/// The one place the report is built. The Settings preview and the request both
/// come from here.
pub fn build_report(facts: &Facts) -> UsageReport {
    UsageReport {
        schema: SCHEMA,
        app_version: facts.app_version.clone(),
        os: OS,
        install_week: facts.install_week.clone(),
        stage: stage(facts.paired, facts.has_record, facts.permissions_missing),
        active_days_7: facts.active_days_7.min(7),
        ai: facts.ai,
    }
}

/// The exact bytes sent as the request body.
pub fn report_body(facts: &Facts) -> String {
    serde_json::to_string(&build_report(facts)).unwrap_or_default()
}

/// Whether a report is due, given when the last attempt was (unix seconds, 0 = never).
pub fn report_is_due(last_attempt_at: i64, now: i64) -> bool {
    // A clock set backwards would otherwise hold off reports until it caught up.
    last_attempt_at > now || now - last_attempt_at >= REPORT_INTERVAL_SECS
}

/// Whether to send now. Development builds never do, and nothing goes unless the
/// switch is on.
pub fn may_send(is_dev: bool, enabled: bool, last_attempt_at: i64, now: i64) -> bool {
    !is_dev && enabled && report_is_due(last_attempt_at, now)
}

/// The few `config.json` fields the report reads, without touching the keychain.
#[derive(serde::Deserialize, Default)]
struct ConfigFacts {
    #[serde(default)]
    share_usage_counts: bool,
    #[serde(default)]
    agent_id: String,
    #[serde(default)]
    engine_mode: String,
    #[serde(default)]
    llm_provider: String,
}

impl ConfigFacts {
    /// `ai` in the report: the AI scoring switch is on and a provider is chosen.
    fn ai_on(&self) -> bool {
        self.engine_mode == "llm" && !self.llm_provider.is_empty()
    }
}

fn read_config_facts(config_path: &Path) -> Option<ConfigFacts> {
    let raw = std::fs::read_to_string(config_path).ok()?;
    serde_json::from_str(&raw).ok()
}

/// The switch. A missing or unreadable file, or a missing field, means off.
pub fn usage_report_enabled(config_path: &Path) -> bool {
    read_config_facts(config_path).is_some_and(|facts| facts.share_usage_counts)
}

/// What is kept in `usage_report.json`: the last body and when it was tried and sent.
#[derive(serde::Serialize, serde::Deserialize, Default, Clone, Debug, PartialEq, Eq)]
pub struct SendRecord {
    /// When the last request was made, unix seconds; 0 = never. Written before the
    /// request, so a network that is down costs one try a day rather than one an hour.
    #[serde(default)]
    pub last_attempt_at: i64,
    /// The exact body of the last request.
    #[serde(default)]
    pub last_body: Option<String>,
    /// When the server last confirmed a report (HTTP 204), unix seconds.
    #[serde(default)]
    pub last_sent_at: Option<i64>,
}

pub fn record_path() -> PathBuf {
    let mut path = daemon::env::get_app_home();
    path.push("usage_report.json");
    path
}

pub fn read_record(path: &Path) -> SendRecord {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn write_record(path: &Path, record: &SendRecord) {
    if let Ok(raw) = serde_json::to_string_pretty(record) {
        let _ = std::fs::write(path, raw);
        daemon::env::secure_file(path);
    }
}

/// Midnight, local time, six days before today: the start of "the last 7 days".
pub fn seven_day_start(now: i64) -> i64 {
    use chrono::TimeZone;
    let today = chrono::Local
        .timestamp_opt(now, 0)
        .earliest()
        .map(|dt| dt.date_naive())
        .unwrap_or_default();
    let first = today - chrono::Days::new(6);
    first
        .and_hms_opt(0, 0, 0)
        .and_then(|midnight| chrono::Local.from_local_datetime(&midnight).earliest())
        .map_or(now - 7 * 86_400, |dt| dt.timestamp())
}

/// Gathers the facts on this machine. Blocking: reads files and the local database,
/// and asks the operating system about permissions.
pub fn gather_facts(
    app_version: &str,
    config_path: &Path,
    db: &daemon::db::Database,
    telemetry: &daemon::daemon::TelemetryState,
    now: i64,
) -> Facts {
    let config = read_config_facts(config_path).unwrap_or_default();
    let earliest = db.earliest_record().ok().flatten();
    let install_week =
        crate::home_prompts::ensure_install_week(&crate::home_prompts::state_path(), earliest, now);
    let permissions_missing = crate::platform::check_permissions()
        .map(|status| status.any_missing(telemetry.refresh_window_title_health()))
        .unwrap_or(false);
    Facts {
        app_version: app_version.to_string(),
        install_week,
        paired: !config.agent_id.is_empty(),
        has_record: db.has_slot_record().unwrap_or(false),
        permissions_missing,
        active_days_7: db.count_active_days(seven_day_start(now)).unwrap_or(0),
        ai: config.ai_on(),
    }
}

async fn send(body: String) -> Result<(), String> {
    let url = format!("{}{}", daemon::sync::cloud_base_url(), USAGE_PATH);
    let client = reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())?;
    let response = client
        .post(url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    if response.status() == reqwest::StatusCode::NO_CONTENT {
        Ok(())
    } else {
        Err(format!("the server answered {}", response.status()))
    }
}

pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Wakes the loop at once, so the first report goes right after a "yes".
#[derive(Default)]
pub struct UsageReportWake(pub Arc<tokio::sync::Notify>);

/// Runs for the life of the app. Development builds never send.
pub async fn run(
    app_version: String,
    config_path: PathBuf,
    db: Arc<daemon::db::Database>,
    telemetry: Arc<daemon::daemon::TelemetryState>,
    wake: Arc<tokio::sync::Notify>,
) {
    if daemon::env::is_dev() {
        return;
    }
    let record_path = record_path();

    tokio::select! {
        _ = tokio::time::sleep(FIRST_LOOK_DELAY) => {}
        _ = wake.notified() => {}
    }
    loop {
        let now = now_secs();
        let record = read_record(&record_path);
        // The switch is read here, before every send, so turning it off applies at once.
        if may_send(
            daemon::env::is_dev(),
            usage_report_enabled(&config_path),
            record.last_attempt_at,
            now,
        ) {
            let (version, path, db_ref, tel) = (
                app_version.clone(),
                config_path.clone(),
                db.clone(),
                telemetry.clone(),
            );
            let body = tokio::task::spawn_blocking(move || {
                report_body(&gather_facts(&version, &path, &db_ref, &tel, now))
            })
            .await;
            if let Ok(body) = body {
                let mut record = SendRecord {
                    last_attempt_at: now,
                    last_body: Some(body.clone()),
                    ..record
                };
                write_record(&record_path, &record);
                match send(body).await {
                    Ok(()) => {
                        record.last_sent_at = Some(now);
                        write_record(&record_path, &record);
                    }
                    Err(e) => eprintln!("[usage-report] {e}"),
                }
            }
        }
        tokio::select! {
            _ = tokio::time::sleep(WAKE_INTERVAL) => {}
            _ = wake.notified() => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts() -> Facts {
        Facts {
            app_version: "0.10.1".into(),
            install_week: "2026-W51".into(),
            paired: false,
            has_record: true,
            permissions_missing: false,
            active_days_7: 5,
            ai: false,
        }
    }

    /// The report is these seven fields and nothing else. Adding one fails here, and
    /// AUDIT.md §2 item 5 must change with it.
    #[test]
    fn the_body_has_exactly_the_seven_fields() {
        let body: serde_json::Value = serde_json::from_str(&report_body(&facts())).unwrap();
        let mut keys: Vec<&str> = body
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "active_days_7",
                "ai",
                "app_version",
                "install_week",
                "os",
                "schema",
                "stage"
            ]
        );
    }

    #[test]
    fn the_body_is_exactly_what_audit_md_shows() {
        assert_eq!(
            report_body(&facts()),
            format!(
                r#"{{"schema":1,"app_version":"0.10.1","os":"{OS}","install_week":"2026-W51","stage":"recording","active_days_7":5,"ai":false}}"#
            )
        );
        assert!(["macos", "windows", "linux"].contains(&OS));
    }

    #[test]
    fn active_days_never_exceed_seven() {
        let many = Facts {
            active_days_7: 12,
            ..facts()
        };
        assert_eq!(build_report(&many).active_days_7, 7);
    }

    #[test]
    fn the_stage_is_the_furthest_reached() {
        assert_eq!(stage(false, false, true), Stage::Opened);
        assert_eq!(stage(false, false, false), Stage::Ready);
        assert_eq!(stage(false, true, true), Stage::Recording);
        assert_eq!(stage(false, true, false), Stage::Recording);
        assert_eq!(stage(true, false, true), Stage::Connected);
        assert_eq!(stage(true, true, false), Stage::Connected);
        assert!(Stage::Opened < Stage::Ready && Stage::Recording < Stage::Connected);
        assert_eq!(
            serde_json::to_string(&[
                Stage::Opened,
                Stage::Ready,
                Stage::Recording,
                Stage::Connected
            ])
            .unwrap(),
            r#"["opened","ready","recording","connected"]"#
        );
    }

    #[test]
    fn reports_at_most_once_a_day() {
        let now = 1_800_000_000;
        assert!(report_is_due(0, now));
        assert!(report_is_due(now - REPORT_INTERVAL_SECS, now));
        assert!(!report_is_due(now - REPORT_INTERVAL_SECS + 1, now));
        assert!(!report_is_due(now, now));
        // A clock moved backwards does not hold off reports.
        assert!(report_is_due(now + 3600, now));
    }

    #[test]
    fn nothing_goes_unless_switched_on() {
        let now = 1_800_000_000;
        assert!(!may_send(false, false, 0, now));
        assert!(may_send(false, true, 0, now));
        assert!(!may_send(false, true, now - 60, now), "not twice in a day");
    }

    #[test]
    fn development_builds_never_send() {
        let now = 1_800_000_000;
        assert!(!may_send(true, true, 0, now));
        assert!(!may_send(true, true, now - 2 * REPORT_INTERVAL_SECS, now));
    }

    fn temp_path(name: &str) -> PathBuf {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "tenby10-usage-report-{}-{}-{name}",
            std::process::id(),
            now_secs()
        ));
        path
    }

    #[test]
    fn the_switch_is_off_by_default_and_off_when_unreadable() {
        let path = temp_path("config.json");
        assert!(!usage_report_enabled(&path), "missing file means off");
        std::fs::write(&path, r#"{"agent_id":"a"}"#).unwrap();
        assert!(!usage_report_enabled(&path), "absent field means off");
        std::fs::write(&path, r#"{"share_usage_counts":false}"#).unwrap();
        assert!(!usage_report_enabled(&path));
        std::fs::write(&path, "not json").unwrap();
        assert!(!usage_report_enabled(&path), "unreadable means off");
        std::fs::write(&path, r#"{"share_usage_counts":"yes"}"#).unwrap();
        assert!(
            !usage_report_enabled(&path),
            "a value that is not true means off"
        );
        std::fs::write(&path, r#"{"share_usage_counts":true}"#).unwrap();
        assert!(usage_report_enabled(&path));
        assert!(
            !daemon::config::AgentConfig::default().share_usage_counts,
            "a new config starts off"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn ai_means_the_ai_switch_is_on_with_a_provider() {
        let path = temp_path("ai-config.json");
        let ai = |raw: &str| {
            std::fs::write(&path, raw).unwrap();
            read_config_facts(&path).unwrap_or_default().ai_on()
        };
        assert!(!ai(r#"{}"#));
        assert!(!ai(r#"{"engine_mode":"static","llm_provider":"openai"}"#));
        assert!(!ai(r#"{"engine_mode":"llm","llm_provider":""}"#));
        assert!(ai(r#"{"engine_mode":"llm","llm_provider":"anthropic"}"#));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_send_record_round_trips() {
        let path = temp_path("usage_report.json");
        assert_eq!(read_record(&path), SendRecord::default());
        let record = SendRecord {
            last_attempt_at: 1_234,
            last_body: Some(report_body(&facts())),
            last_sent_at: Some(1_234),
        };
        write_record(&path, &record);
        assert_eq!(read_record(&path), record);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_week_window_starts_at_local_midnight_six_days_back() {
        let now = 1_797_422_400; // 2026-12-16 12:00 UTC
        let start = seven_day_start(now);
        assert!(now - start > 6 * 86_400 && now - start <= 7 * 86_400 + 3_600);
        let (day_start, _) = daemon::db::local_day_bounds(start);
        assert_eq!(day_start, start, "starts exactly at a local midnight");
    }
}
