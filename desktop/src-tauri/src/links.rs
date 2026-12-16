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
}

/// Where a pairing code is made.
pub const PAIRING_PAGE: &str = "https://tenby10.pivotalpoint.io/dashboard/add-device";

impl Link {
    /// The address this link opens.
    pub fn address(self) -> String {
        match self {
            Link::PairingPage => PAIRING_PAGE.to_string(),
        }
    }
}

/// Opens `link` in the default browser or mail app.
pub fn open(app: &tauri::AppHandle, link: Link) -> Result<(), String> {
    use tauri_plugin_opener::OpenerExt;
    app.opener()
        .open_url(link.address(), None::<&str>)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_window_names_a_link_and_never_an_address() {
        let link: Link = serde_json::from_str(r#""pairing_page""#).unwrap();
        assert_eq!(link.address(), PAIRING_PAGE);
        for raw in [
            r#""https://example.com""#,
            r#""mailto:someone@example.com""#,
            r#""PairingPage""#,
            r#"{"url":"https://example.com"}"#,
        ] {
            assert!(serde_json::from_str::<Link>(raw).is_err(), "{raw}");
        }
    }
}
