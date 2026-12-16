//! The optional card on the home screen, and the small file that remembers what was
//! answered.
//!
//! The home screen shows at most one optional card. Which one is decided here, so the
//! window only shows what it is told. What was answered is kept in
//! `~/.tenby10/home_prompts.json` (the app home), never in `config.json` and never in
//! the keychain.

use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// Days with recorded activity before the feedback card appears.
pub const FEEDBACK_AFTER_ACTIVE_DAYS: u32 = 3;

/// What the home screen prompts have been told so far.
#[derive(serde::Serialize, serde::Deserialize, Default, Clone, Debug, PartialEq, Eq)]
pub struct PromptState {
    /// Any of the feedback card's buttons was pressed. The card never comes back.
    #[serde(default)]
    pub feedback_card_done: bool,
}

/// The optional card to show.
#[derive(serde::Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum HomeCard {
    Feedback,
}

/// Which optional card the home screen shows, given what was answered and how many
/// local days have recorded activity.
pub fn choose_card(state: &PromptState, active_days: u32) -> Option<HomeCard> {
    if !state.feedback_card_done && active_days >= FEEDBACK_AFTER_ACTIVE_DAYS {
        return Some(HomeCard::Feedback);
    }
    None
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

/// Applies `change` to the stored state and writes it back.
pub fn update(path: &Path, change: impl FnOnce(&mut PromptState)) -> Result<PromptState, String> {
    let _guard = FILE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut state = load(path);
    change(&mut state);
    let raw = serde_json::to_string_pretty(&state).map_err(|e| e.to_string())?;
    std::fs::write(path, raw).map_err(|e| e.to_string())?;
    daemon::env::secure_file(path);
    Ok(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_feedback_card_waits_for_three_active_days() {
        let fresh = PromptState::default();
        assert_eq!(choose_card(&fresh, 0), None);
        assert_eq!(choose_card(&fresh, 2), None);
        assert_eq!(choose_card(&fresh, 3), Some(HomeCard::Feedback));
        assert_eq!(choose_card(&fresh, 40), Some(HomeCard::Feedback));
    }

    #[test]
    fn the_feedback_card_never_comes_back_once_done() {
        let done = PromptState {
            feedback_card_done: true,
        };
        assert_eq!(choose_card(&done, 3), None);
        assert_eq!(choose_card(&done, 400), None);
    }

    #[test]
    fn the_state_file_round_trips_and_tolerates_damage() {
        let mut path = std::env::temp_dir();
        path.push(format!("tenby10-home-prompts-{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);

        assert_eq!(load(&path), PromptState::default(), "missing means fresh");
        update(&path, |s| s.feedback_card_done = true).unwrap();
        assert!(load(&path).feedback_card_done);

        std::fs::write(&path, "not json").unwrap();
        assert_eq!(
            load(&path),
            PromptState::default(),
            "unreadable means fresh"
        );
        let _ = std::fs::remove_file(&path);
    }
}
