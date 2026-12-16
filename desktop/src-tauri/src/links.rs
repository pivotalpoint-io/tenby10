//! The fixed addresses the app opens in the default browser or mail app.
//!
//! The window asks for a [`Link`] by name and never passes an address, so nothing
//! running in the window can open an address outside this list. Opening one hands it
//! to the operating system, which opens it in the browser or mail app; the app itself
//! requests none of them. See AUDIT.md §2.

/// Every address a button in the window can open.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Link {
    /// The dashboard page where a pairing code is made.
    PairingPage,
    /// The source repository, where a person can star it.
    Repository,
    /// A new email to the person who builds tenby10, in the mail app.
    Feedback,
}

/// Where a pairing code is made.
pub const PAIRING_PAGE: &str = "https://tenby10.pivotalpoint.io/dashboard/add-device";
/// The source repository.
pub const REPOSITORY: &str = "https://github.com/pivotalpoint-io/tenby10";
/// Where feedback goes.
pub const FEEDBACK_EMAIL: &str = "tenby10@pivotalpoint.io";

/// The operating system as a person would name it, for the feedback subject line.
pub const fn os_display_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "macOS"
    } else if cfg!(target_os = "windows") {
        "Windows"
    } else {
        "Linux"
    }
}

/// Percent-encodes everything but unreserved characters, for a `mailto:` subject.
fn encode_component(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for byte in raw.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
            out.push(byte as char);
        } else {
            out.push_str(&format!("%{byte:02X}"));
        }
    }
    out
}

impl Link {
    /// The address this link opens. `app_version` is used only by [`Link::Feedback`],
    /// whose subject line names the version and operating system and nothing else.
    pub fn address(self, app_version: &str) -> String {
        match self {
            Link::PairingPage => PAIRING_PAGE.to_string(),
            Link::Repository => REPOSITORY.to_string(),
            Link::Feedback => {
                let subject = format!("tenby10 feedback ({app_version}, {})", os_display_name());
                format!(
                    "mailto:{FEEDBACK_EMAIL}?subject={}",
                    encode_component(&subject)
                )
            }
        }
    }
}

/// Opens `link` in the default browser or mail app.
pub fn open(app: &tauri::AppHandle, link: Link) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    let version = app.package_info().version.to_string();
    app.opener()
        .open_url(link.address(&version), None::<&str>)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_names_a_link_and_never_an_address() {
        let link: Link = serde_json::from_str(r#""pairing_page""#).unwrap();
        assert_eq!(link.address("1.0.0"), PAIRING_PAGE);
        let link: Link = serde_json::from_str(r#""repository""#).unwrap();
        assert_eq!(link.address("1.0.0"), REPOSITORY);
        let link: Link = serde_json::from_str(r#""feedback""#).unwrap();
        assert!(link
            .address("1.0.0")
            .starts_with("mailto:tenby10@pivotalpoint.io?"));
        for raw in [
            r#""https://example.com""#,
            r#""mailto:someone@example.com""#,
            r#""PairingPage""#,
            r#"{"url":"https://example.com"}"#,
        ] {
            assert!(serde_json::from_str::<Link>(raw).is_err(), "{raw}");
        }
    }

    #[test]
    fn the_feedback_email_has_a_subject_and_nothing_else() {
        let address = Link::Feedback.address("0.10.1");
        assert_eq!(
            address,
            format!(
                "mailto:tenby10@pivotalpoint.io?subject=tenby10%20feedback%20%280.10.1%2C%20{}%29",
                os_display_name()
            )
        );
        assert!(!address.contains("body="), "the body is left empty");
        assert!(["macOS", "Windows", "Linux"].contains(&os_display_name()));
    }
}
