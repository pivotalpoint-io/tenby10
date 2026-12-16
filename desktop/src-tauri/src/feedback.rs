//! The feedback form. Sends only when the person presses Send.
//!
//! The form in the window collects three answers: what the person uses tenby10 for,
//! a message, and an address for a reply. On Send the app makes one request:
//! `POST {cloud base url}/api/v1/feedback` with a fixed `User-Agent`, no cookies and no
//! auth. The body has exactly the six fields of [`Feedback`], built in
//! [`feedback_body`], the one place it is made. Besides the three answers it carries
//! only the app's version and the operating system: no identifier of any kind, and
//! never hours, scores, app names, window titles, notes or rules. Nothing is written
//! to disk. The form's "See exactly what is sent" shows the body built by the same
//! function, one field per line.
//!
//! Development builds send too, to their own cloud base url, since a request only
//! ever goes on a press.
//!
//! See AUDIT.md §2, item 6.

use std::time::Duration;

/// The path the feedback is posted to, on the same base URL the daemon's sync uses.
pub const FEEDBACK_PATH: &str = "/api/v1/feedback";
/// Sent as the `User-Agent`. Fixed: it carries no version and nothing about the device.
const USER_AGENT: &str = "tenby10-feedback";
/// The body's format. Bumped only if the fields change, and AUDIT.md with it.
pub const SCHEMA: u32 = 1;
/// The longest message sent, in characters (not bytes).
pub const MAX_MESSAGE_CHARS: usize = 2000;
/// The longest reply address accepted.
const MAX_ADDRESS_CHARS: usize = 254;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// What the person uses tenby10 for: one of six fixed answers.
#[derive(serde::Serialize, serde::Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Use {
    /// "Show a client my hours"
    Client,
    /// "My manager or company asked"
    Employer,
    /// "See my team's hours"
    Team,
    /// "Track my own time"
    #[serde(rename = "self")]
    Myself,
    /// "Just trying it"
    Trying,
    /// "Something else"
    Other,
}

/// What the form holds, as the window passes it. Only these three answers.
#[derive(serde::Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct FeedbackInput {
    #[serde(default, rename = "use")]
    pub use_for: Option<Use>,
    #[serde(default)]
    pub message: String,
    #[serde(default)]
    pub reply_to: String,
}

/// The whole request body. These six fields, in this order, and nothing else.
#[derive(serde::Serialize, Clone, Debug, PartialEq, Eq)]
pub struct Feedback {
    pub schema: u32,
    pub app_version: String,
    pub os: &'static str,
    #[serde(rename = "use")]
    pub use_for: Option<Use>,
    pub message: String,
    pub reply_to: String,
}

/// Why the app will not send what the form holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Invalid {
    /// No answer picked and no message written.
    Empty,
    /// The reply address does not look like an email address.
    ReplyTo,
}

/// The message as sent: line endings made `\n`, trimmed, and cut at
/// [`MAX_MESSAGE_CHARS`] characters.
pub fn clean_message(raw: &str) -> String {
    let unified = raw.replace("\r\n", "\n").replace('\r', "\n");
    unified.trim().chars().take(MAX_MESSAGE_CHARS).collect()
}

/// Characters the server refuses anywhere in a reply address.
const REFUSED_IN_ADDRESS: [char; 5] = ['<', '>', '"', ',', ';'];

/// A light check: one `@`, something before it, a dot inside the part after it, no
/// spaces and none of `<`, `>`, `"`, `,` or `;`, at most 254 characters. It is never
/// looser than what the server accepts, so an address that passes here is not refused
/// there. It catches typing slips; it does not prove the address exists.
pub fn looks_like_email(address: &str) -> bool {
    if address.chars().count() > MAX_ADDRESS_CHARS
        || address
            .chars()
            .any(|c| c.is_whitespace() || REFUSED_IN_ADDRESS.contains(&c))
    {
        return false;
    }
    let mut parts = address.split('@');
    let (Some(local), Some(domain), None) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let dot = domain.find('.');
    !local.is_empty()
        && dot.is_some_and(|i| i > 0 && i < domain.len() - 1)
        && !domain.ends_with('.')
}

/// The one place the body is built. The form's preview and the request both come
/// from here.
pub fn build_feedback(app_version: &str, input: &FeedbackInput) -> Feedback {
    Feedback {
        schema: SCHEMA,
        app_version: app_version.to_string(),
        os: crate::usage_report::OS,
        use_for: input.use_for,
        message: clean_message(&input.message),
        reply_to: input.reply_to.trim().to_string(),
    }
}

/// Whether `feedback` may be sent: it has an answer or a message, and any reply
/// address looks like one.
pub fn validate(feedback: &Feedback) -> Result<(), Invalid> {
    if feedback.use_for.is_none() && feedback.message.is_empty() {
        return Err(Invalid::Empty);
    }
    if !feedback.reply_to.is_empty() && !looks_like_email(&feedback.reply_to) {
        return Err(Invalid::ReplyTo);
    }
    Ok(())
}

/// The exact bytes sent as the request body.
pub fn feedback_body(app_version: &str, input: &FeedbackInput) -> String {
    serde_json::to_string(&build_feedback(app_version, input)).unwrap_or_default()
}

/// What the window is told after Send. Never an error string from the network.
#[derive(serde::Serialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// The server confirmed it (HTTP 204).
    Sent,
    /// The app refused to send what the form holds, or the server did (HTTP 400).
    Invalid,
    /// The server is taking no more feedback for now (HTTP 429).
    Limited,
    /// Any other answer, or no answer at all.
    Failed,
}

pub fn outcome_for_status(status: reqwest::StatusCode) -> Outcome {
    match status {
        reqwest::StatusCode::NO_CONTENT => Outcome::Sent,
        reqwest::StatusCode::BAD_REQUEST => Outcome::Invalid,
        reqwest::StatusCode::TOO_MANY_REQUESTS => Outcome::Limited,
        _ => Outcome::Failed,
    }
}

/// Posts `body` to `{base_url}/api/v1/feedback`.
async fn send_to(base_url: &str, body: String) -> Outcome {
    let url = format!("{base_url}{FEEDBACK_PATH}");
    let client = match reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .timeout(REQUEST_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()
    {
        Ok(client) => client,
        Err(e) => {
            eprintln!("[feedback] {e}");
            return Outcome::Failed;
        }
    };
    match client
        .post(url)
        .header(reqwest::header::CONTENT_TYPE, "application/json")
        .body(body)
        .send()
        .await
    {
        Ok(response) => outcome_for_status(response.status()),
        Err(e) => {
            eprintln!("[feedback] {e}");
            Outcome::Failed
        }
    }
}

/// Builds the body from what the form holds, checks it, and sends it once.
pub async fn send(app_version: &str, input: &FeedbackInput) -> Outcome {
    let feedback = build_feedback(app_version, input);
    if validate(&feedback).is_err() {
        return Outcome::Invalid;
    }
    let body = serde_json::to_string(&feedback).unwrap_or_default();
    send_to(&daemon::sync::cloud_base_url(), body).await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input() -> FeedbackInput {
        FeedbackInput {
            use_for: Some(Use::Client),
            message: "Works well.".into(),
            reply_to: "name@example.com".into(),
        }
    }

    /// The body is these six fields and nothing else. Adding one fails here, and
    /// AUDIT.md §2 item 6 must change with it.
    #[test]
    fn the_body_has_exactly_the_six_fields() {
        let body: serde_json::Value =
            serde_json::from_str(&feedback_body("0.10.1", &input())).unwrap();
        let mut keys: Vec<&str> = body
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            ["app_version", "message", "os", "reply_to", "schema", "use"]
        );
    }

    #[test]
    fn the_body_is_exactly_what_audit_md_shows() {
        assert_eq!(
            feedback_body("0.10.1", &input()),
            format!(
                r#"{{"schema":1,"app_version":"0.10.1","os":"{}","use":"client","message":"Works well.","reply_to":"name@example.com"}}"#,
                crate::usage_report::OS
            )
        );
    }

    #[test]
    fn nothing_picked_is_null_and_no_address_is_empty() {
        let only_text = FeedbackInput {
            message: "Hello".into(),
            ..FeedbackInput::default()
        };
        let body: serde_json::Value =
            serde_json::from_str(&feedback_body("1.0.0", &only_text)).unwrap();
        assert!(body["use"].is_null());
        assert_eq!(body["reply_to"], "");
    }

    #[test]
    fn the_six_answers_have_fixed_names() {
        let all = [
            (Use::Client, "client"),
            (Use::Employer, "employer"),
            (Use::Team, "team"),
            (Use::Myself, "self"),
            (Use::Trying, "trying"),
            (Use::Other, "other"),
        ];
        for (answer, name) in all {
            assert_eq!(
                serde_json::to_string(&answer).unwrap(),
                format!("\"{name}\"")
            );
            let back: Use = serde_json::from_str(&format!("\"{name}\"")).unwrap();
            assert_eq!(back, answer);
        }
        for bad in [r#""Client""#, r#""work""#, r#""""#, "3"] {
            assert!(serde_json::from_str::<Use>(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_window_can_pass_only_the_three_answers() {
        let parsed: FeedbackInput = serde_json::from_str(
            r#"{"use":"team","message":"m","reply_to":"a@b.co","hours":5,"agent_id":"x"}"#,
        )
        .unwrap();
        let body = feedback_body("1.0.0", &parsed);
        assert!(!body.contains("hours") && !body.contains("agent_id"));
        assert!(body.contains(r#""use":"team""#));
    }

    #[test]
    fn the_message_is_trimmed_unified_and_capped_in_characters() {
        assert_eq!(clean_message("  one\r\ntwo\rthree \n"), "one\ntwo\nthree");
        // 2,500 two-byte characters: cut at 2,000 characters, not bytes.
        let long = "é".repeat(2_500);
        let cleaned = clean_message(&long);
        assert_eq!(cleaned.chars().count(), MAX_MESSAGE_CHARS);
        assert_eq!(cleaned.len(), MAX_MESSAGE_CHARS * 2);
        assert_eq!(clean_message(&"a".repeat(2_000)).len(), 2_000);
    }

    #[test]
    fn an_answer_or_a_message_is_needed() {
        let build = |use_for, message: &str| {
            build_feedback(
                "1.0.0",
                &FeedbackInput {
                    use_for,
                    message: message.into(),
                    reply_to: String::new(),
                },
            )
        };
        assert_eq!(validate(&build(None, "")), Err(Invalid::Empty));
        assert_eq!(validate(&build(None, "  \r\n ")), Err(Invalid::Empty));
        assert_eq!(validate(&build(Some(Use::Trying), "")), Ok(()));
        assert_eq!(validate(&build(None, "Hello")), Ok(()));
    }

    #[test]
    fn the_reply_address_is_checked_lightly() {
        for good in ["name@example.com", "a.b+c@mail.example.co.uk", "x@y.io"] {
            assert!(looks_like_email(good), "{good}");
        }
        for bad in [
            "name",
            "name@",
            "@example.com",
            "name@example",
            "name@.com",
            "name@example.",
            "na me@example.com",
            "a@b@example.com",
            "a,b@example.com",
            "\"maria\"@example.com",
            "<name@example.com>",
            "name@exa;mple.com",
            "name@example.com,other@example.com",
        ] {
            assert!(!looks_like_email(bad), "{bad}");
        }
        let longest = format!("a@{}.com", "b".repeat(MAX_ADDRESS_CHARS - 6));
        assert!(looks_like_email(&longest));
        assert!(!looks_like_email(&format!("a{longest}")), "255 characters");
        let with_bad_address = build_feedback(
            "1.0.0",
            &FeedbackInput {
                reply_to: "not an address".into(),
                ..input()
            },
        );
        assert_eq!(validate(&with_bad_address), Err(Invalid::ReplyTo));
        let padded = build_feedback(
            "1.0.0",
            &FeedbackInput {
                reply_to: "  name@example.com ".into(),
                ..input()
            },
        );
        assert_eq!(padded.reply_to, "name@example.com");
        assert_eq!(validate(&padded), Ok(()));
    }

    #[test]
    fn the_server_answer_becomes_one_of_four_outcomes() {
        use reqwest::StatusCode;
        assert_eq!(outcome_for_status(StatusCode::NO_CONTENT), Outcome::Sent);
        assert_eq!(
            outcome_for_status(StatusCode::BAD_REQUEST),
            Outcome::Invalid
        );
        assert_eq!(
            outcome_for_status(StatusCode::TOO_MANY_REQUESTS),
            Outcome::Limited
        );
        for other in [
            StatusCode::OK,
            StatusCode::FOUND,
            StatusCode::BAD_GATEWAY,
            StatusCode::INTERNAL_SERVER_ERROR,
        ] {
            assert_eq!(outcome_for_status(other), Outcome::Failed, "{other}");
        }
        assert_eq!(
            serde_json::to_string(&[
                Outcome::Sent,
                Outcome::Invalid,
                Outcome::Limited,
                Outcome::Failed
            ])
            .unwrap(),
            r#"["sent","invalid","limited","failed"]"#
        );
    }

    /// A one-request server on loopback that answers `status` and hands back the
    /// request it read.
    fn one_shot_server(status: &'static str) -> (String, std::thread::JoinHandle<String>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut raw = Vec::new();
            let mut buf = [0u8; 4096];
            loop {
                let n = stream.read(&mut buf).unwrap_or(0);
                if n == 0 {
                    break;
                }
                raw.extend_from_slice(&buf[..n]);
                let text = String::from_utf8_lossy(&raw);
                if let Some(end) = text.find("\r\n\r\n") {
                    let length = text[..end]
                        .lines()
                        .find_map(|l| {
                            l.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse::<usize>().unwrap_or(0))
                        })
                        .unwrap_or(0);
                    if raw.len() >= end + 4 + length {
                        break;
                    }
                }
            }
            let _ = stream.write_all(
                format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
                    .as_bytes(),
            );
            String::from_utf8_lossy(&raw).into_owned()
        });
        (base, handle)
    }

    #[tokio::test]
    async fn one_post_with_the_body_and_nothing_else() {
        let (base, server) = one_shot_server("204 No Content");
        let body = feedback_body("0.10.1", &input());
        assert_eq!(send_to(&base, body.clone()).await, Outcome::Sent);
        let request = server.join().unwrap();
        let (head, sent_body) = request.split_once("\r\n\r\n").unwrap();
        let head = head.to_ascii_lowercase();
        assert!(head.starts_with("post /api/v1/feedback http/1.1"), "{head}");
        assert!(head.contains("user-agent: tenby10-feedback\r\n"), "{head}");
        assert!(head.contains("content-type: application/json"), "{head}");
        assert!(!head.contains("cookie"), "{head}");
        assert!(!head.contains("authorization"), "{head}");
        assert_eq!(sent_body, body);
    }

    #[tokio::test]
    async fn a_limit_or_an_error_is_reported_not_retried() {
        let (base, server) = one_shot_server("429 Too Many Requests");
        assert_eq!(send_to(&base, "{}".into()).await, Outcome::Limited);
        server.join().unwrap();
        let (base, server) = one_shot_server("502 Bad Gateway");
        assert_eq!(send_to(&base, "{}".into()).await, Outcome::Failed);
        server.join().unwrap();
        // A redirect is not followed.
        let (base, server) = one_shot_server("307 Temporary Redirect");
        assert_eq!(send_to(&base, "{}".into()).await, Outcome::Failed);
        server.join().unwrap();
    }

    #[tokio::test]
    async fn no_network_is_a_failure_not_an_error_string() {
        // Nothing listens on this port once the listener is dropped.
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let base = format!("http://127.0.0.1:{port}");
        assert_eq!(send_to(&base, "{}".into()).await, Outcome::Failed);
    }

    #[tokio::test]
    async fn an_empty_form_is_never_sent() {
        assert_eq!(
            send("1.0.0", &FeedbackInput::default()).await,
            Outcome::Invalid
        );
    }
}
