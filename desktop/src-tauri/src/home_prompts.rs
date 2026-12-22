//! The optional card on the home screen, and the small file that remembers what was
//! answered.
//!
//! The home screen shows at most one optional card. Which one is decided here, so the
//! window only shows what it is told. What was answered is kept in
//! `~/.tenby10/home_prompts.json` (the app home), never in `config.json` and never in
//! the keychain.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Days with recorded activity before the feedback card appears. One, so it shows from
/// the first day, once the first ten-minute record is logged.
pub const FEEDBACK_AFTER_ACTIVE_DAYS: u32 = 1;

/// What the home screen prompts have been told so far.
#[derive(serde::Serialize, serde::Deserialize, Default, Clone, Debug, PartialEq, Eq)]
pub struct PromptState {
    /// The usage question was answered, either way, on the home screen or with the
    /// switch in Settings. It is asked once.
    #[serde(default)]
    pub usage_question_answered: bool,
    /// The card's "Star on GitHub" or "No thanks" was pressed, feedback was sent from the
    /// form, or the form's "Email it instead" was used. The card never comes back.
    #[serde(default)]
    pub feedback_card_done: bool,
    /// The ISO week (`YYYY-Www`) this app first ran on this machine, as best known
    /// locally. Written once by [`ensure_install_week`] so it stays the same.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub install_week: Option<String>,
}

/// The optional card to show.
#[derive(serde::Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HomeCard {
    /// "Share usage counts?" (see `usage_report.rs`).
    UsageQuestion,
    /// "What do you use tenby10 for?", which opens the feedback form.
    Feedback,
}

/// Which optional card the home screen shows, given what was answered, whether the
/// usage report is already on, and how many local days have recorded activity. The
/// feedback card comes first once there is activity, whether or not the usage question
/// was answered. The usage question shows before that, and after the feedback card is
/// done.
pub fn choose_card(
    state: &PromptState,
    usage_report_on: bool,
    active_days: u32,
) -> Option<HomeCard> {
    if !state.feedback_card_done && active_days >= FEEDBACK_AFTER_ACTIVE_DAYS {
        return Some(HomeCard::Feedback);
    }
    if !state.usage_question_answered && !usage_report_on {
        return Some(HomeCard::UsageQuestion);
    }
    None
}

/// `YYYY-Www`, the ISO week of `ts` in local time.
pub fn iso_week(ts: i64) -> String {
    use chrono::{Datelike, TimeZone};
    let date = chrono::Local
        .timestamp_opt(ts, 0)
        .earliest()
        .map(|dt| dt.date_naive())
        .or_else(|| chrono::DateTime::from_timestamp(ts, 0).map(|dt| dt.date_naive()))
        .unwrap_or_default();
    let week = date.iso_week();
    format!("{:04}-W{:02}", week.year(), week.week())
}

/// Whether `raw` is exactly `YYYY-Www`. A stored value that is not is recomputed, so
/// nothing but a week can reach the usage report from this file.
pub fn is_iso_week(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() == 8
        && bytes[..4].iter().all(u8::is_ascii_digit)
        && bytes[4] == b'-'
        && bytes[5] == b'W'
        && bytes[6..].iter().all(u8::is_ascii_digit)
        && matches!(raw[6..].parse::<u32>(), Ok(1..=53))
}

/// The stored install week, writing it first if there is none yet: the week of the
/// earliest local record if one exists, otherwise the week of `now`.
pub fn ensure_install_week(path: &Path, earliest_record: Option<i64>, now: i64) -> String {
    let _guard = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut state = load(path);
    if let Some(week) = state.install_week.as_deref().filter(|w| is_iso_week(w)) {
        return week.to_string();
    }
    let first = earliest_record.map_or(now, |t| t.min(now));
    let week = iso_week(first);
    state.install_week = Some(week.clone());
    // Best effort: if the write fails the same week is worked out again next time.
    let _ = write(path, &state);
    week
}

/// Serializes read-modify-write of the file, which more than one command touches.
static FILE_LOCK: Mutex<()> = Mutex::new(());

pub fn state_path() -> PathBuf {
    let mut path = daemon::env::get_app_home();
    path.push("home_prompts.json");
    path
}

/// A missing or unreadable file reads as nothing answered yet.
pub fn load(path: &Path) -> PromptState {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
        .unwrap_or_default()
}

fn write(path: &Path, state: &PromptState) -> Result<(), String> {
    let raw = serde_json::to_string_pretty(state).map_err(|e| e.to_string())?;
    std::fs::write(path, raw).map_err(|e| e.to_string())?;
    daemon::env::secure_file(path);
    Ok(())
}

/// Applies `change` to the stored state and writes it back.
pub fn update(path: &Path, change: impl FnOnce(&mut PromptState)) -> Result<PromptState, String> {
    let _guard = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut state = load(path);
    change(&mut state);
    write(path, &state)?;
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answered() -> PromptState {
        PromptState {
            usage_question_answered: true,
            ..PromptState::default()
        }
    }

    #[test]
    fn the_feedback_card_shows_from_the_first_active_day() {
        // Whether or not the usage question was answered, or the report is on.
        for state in [PromptState::default(), answered()] {
            for usage_on in [false, true] {
                for days in [1, 2, 40] {
                    assert_eq!(
                        choose_card(&state, usage_on, days),
                        Some(HomeCard::Feedback)
                    );
                }
            }
        }
    }

    #[test]
    fn the_usage_question_shows_before_activity_and_after_feedback() {
        let fresh = PromptState::default();
        assert_eq!(choose_card(&fresh, false, 0), Some(HomeCard::UsageQuestion));
        let feedback_done = PromptState {
            feedback_card_done: true,
            ..PromptState::default()
        };
        assert_eq!(
            choose_card(&feedback_done, false, 30),
            Some(HomeCard::UsageQuestion)
        );
        // Answered, or switched on in Settings first: nothing left to ask.
        assert_eq!(choose_card(&answered(), false, 0), None);
        assert_eq!(choose_card(&fresh, true, 0), None);
        assert_eq!(choose_card(&feedback_done, true, 30), None);
    }

    #[test]
    fn the_feedback_card_never_comes_back_once_done() {
        let done = PromptState {
            feedback_card_done: true,
            ..answered()
        };
        assert_eq!(choose_card(&done, false, 2), None);
        assert_eq!(choose_card(&done, true, 400), None);
    }

    #[test]
    fn iso_weeks_are_formatted_and_checked() {
        // 2026-12-16 12:00 UTC is a Wednesday in ISO week 51 in every time zone.
        assert_eq!(iso_week(1_797_422_400), "2026-W51");
        assert!(is_iso_week("2026-W51"));
        assert!(is_iso_week("2027-W01"));
        for bad in [
            "",
            "2026-51",
            "2026-W5",
            "2026-W00",
            "2026-W54",
            "2026-w51",
            "20x6-W51",
            "2026-W511",
        ] {
            assert!(!is_iso_week(bad), "{bad}");
        }
    }

    #[test]
    fn the_install_week_is_written_once_and_kept() {
        let mut path = std::env::temp_dir();
        path.push(format!("tenby10-install-week-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);

        let now = 1_797_422_400; // 2026-W51
        let earlier = now - 28 * 86_400; // a Wednesday in 2026-W47
        assert_eq!(ensure_install_week(&path, Some(earlier), now), "2026-W47");
        // Kept, whatever the records or the clock say later.
        assert_eq!(
            ensure_install_week(&path, None, now + 90 * 86_400),
            "2026-W47"
        );
        assert_eq!(load(&path).install_week.as_deref(), Some("2026-W47"));

        // No record: the week of the first launch.
        let _ = std::fs::remove_file(&path);
        assert_eq!(ensure_install_week(&path, None, now), "2026-W51");

        // A hand-edited value that is not a week is replaced, never passed on.
        std::fs::write(&path, r#"{"install_week":"my name"}"#).unwrap();
        assert_eq!(ensure_install_week(&path, None, now), "2026-W51");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_state_file_round_trips_and_tolerates_damage() {
        let mut path = std::env::temp_dir();
        path.push(format!("tenby10-home-prompts-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);

        assert_eq!(load(&path), PromptState::default(), "missing means fresh");
        update(&path, |s| s.feedback_card_done = true).unwrap();
        update(&path, |s| s.usage_question_answered = true).unwrap();
        let state = load(&path);
        assert!(state.feedback_card_done && state.usage_question_answered);

        std::fs::write(&path, "not json").unwrap();
        assert_eq!(
            load(&path),
            PromptState::default(),
            "unreadable means fresh"
        );
        let _ = std::fs::remove_file(&path);
    }
}
