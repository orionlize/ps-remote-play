// SPDX-License-Identifier: AGPL-3.0-only
//! PSN sign-in, only to learn the account ID that registration needs
//! (FR-CON-02). The same flow as chiaki-ng's external-browser login and its
//! `scripts/psn-account-id.py`:
//!
//! 1. The user opens [`login_url`] in a browser and signs in on Sony's page;
//!    the app never sees the password.
//! 2. Sony sends the browser to [`REDIRECT`] with `?code=…`. That address is
//!    fixed for Remote Play's client ID, so nothing local can catch it: the
//!    page just says "redirect", and the user copies the address back.
//!    [`code_from_redirect`] reads the code out of it.
//! 3. [`account`] trades the code for an access token and asks what account
//!    the token belongs to.
//!
//! Only the account ID is kept. The tokens are dropped as soon as the answer
//! is in: nothing here signs in to PSN again, and PSN remote connection
//! (which would need them) isn't built (see docs/m0.md).

use std::fmt;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use serde_json::Value;

/// Where Sony sends the browser after sign-in.
pub const REDIRECT: &str = "https://remoteplay.dl.playstation.net/remoteplay/redirect";

// Sony's PS Remote Play client for Windows. Every Remote Play client
// (chiaki-ng, PXPlay) signs in as it; Sony gives out no others.
const CLIENT_ID: &str = "ba495a24-818c-472b-b12d-ff231c1b5745";
const CLIENT_SECRET: &str = "mvaiZkRsAsI1IBkY";
const AUTHORIZE_URL: &str = "https://auth.api.sonyentertainmentnetwork.com/2.0/oauth/authorize";
const TOKEN_URL: &str = "https://auth.api.sonyentertainmentnetwork.com/2.0/oauth/token";
/// Enough to read the account; chiaki-ng asks for more because it also
/// starts remote sessions through PSN.
const SCOPE: &str = "psn:clientapp";
/// Sony's sign-in page in Chinese (checked 2026-11-29).
const LOCALE: &str = "zh_CN";
/// Both requests together. Sony's servers are slow from mainland China.
const TIMEOUT: Duration = Duration::from_secs(30);

/// The sign-in page. `prompt=always` asks for the account every time, so a
/// browser that is still signed in to another PSN account doesn't pick it
/// silently.
pub fn login_url() -> String {
    let query = form_urlencoded::Serializer::new(String::new())
        .append_pair("service_entity", "urn:service-entity:psn")
        .append_pair("response_type", "code")
        .append_pair("client_id", CLIENT_ID)
        .append_pair("redirect_uri", REDIRECT)
        .append_pair("scope", SCOPE)
        .append_pair("request_locale", LOCALE)
        .append_pair("ui", "pr")
        .append_pair("service_logo", "ps")
        .append_pair("layout_type", "popup")
        .append_pair("smcid", "remoteplay")
        .append_pair("prompt", "always")
        .append_pair("PlatformPrivacyWs1", "minimal")
        .finish();
    format!("{AUTHORIZE_URL}?{query}")
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// The pasted text isn't the redirect address.
    NotRedirect,
    /// The redirect address carries no code (copied too early).
    NoCode,
    /// Sony's page sent back an error instead of a code (`error=…`).
    Denied(String),
    /// Sony refused the code: it was used already, or it expired.
    CodeRejected,
    /// Couldn't reach Sony (DNS, TLS, timeout, proxy).
    Network(String),
    /// Sony answered something we don't understand.
    Server(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NotRedirect => write!(f, "not the address of {REDIRECT}"),
            Error::NoCode => f.write_str("the address has no code in it"),
            Error::Denied(why) => write!(f, "sign-in failed: {why}"),
            Error::CodeRejected => f.write_str("the code was used already or expired"),
            Error::Network(e) => write!(f, "can't reach PSN: {e}"),
            Error::Server(e) => write!(f, "unexpected answer from PSN: {e}"),
        }
    }
}

impl std::error::Error for Error {}

/// Reads the code out of the redirect address the user copied. Takes it with
/// or without `https://`, and with anything around it on the line.
pub fn code_from_redirect(pasted: &str) -> Result<String, Error> {
    let bare = REDIRECT.trim_start_matches("https://");
    let text = pasted.trim();
    let at = text.find(bare).ok_or(Error::NotRedirect)?;
    let rest = &text[at + bare.len()..];
    // Whatever follows the address on the line (a quote, a space) isn't
    // part of it.
    let rest = rest
        .split(|c: char| c.is_whitespace() || "\"'<>".contains(c))
        .next()
        .unwrap_or_default();
    let rest = rest.strip_prefix('/').unwrap_or(rest);
    let query = match rest.as_bytes().first() {
        None | Some(b'#') => "",
        Some(b'?') => &rest[1..],
        Some(_) => return Err(Error::NotRedirect),
    };
    let query = query.split('#').next().unwrap_or_default();
    let mut code = None;
    let mut error = None;
    let mut description = None;
    for (key, value) in form_urlencoded::parse(query.as_bytes()) {
        match &*key {
            "code" if !value.is_empty() => code = Some(value.into_owned()),
            "error" => error = Some(value.into_owned()),
            "error_description" => description = Some(value.into_owned()),
            _ => {}
        }
    }
    if let Some(error) = error {
        return Err(Error::Denied(description.unwrap_or(error)));
    }
    code.ok_or(Error::NoCode)
}

/// Whose code it was.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Account {
    /// The numeric user ID; registration wants its 8 little-endian bytes.
    pub user_id: u64,
    /// The PSN name, if Sony says it.
    pub online_id: Option<String>,
}

impl Account {
    /// The account ID as registration takes it.
    pub fn id(&self) -> [u8; 8] {
        self.user_id.to_le_bytes()
    }

    /// The account ID as chiaki-ng shows it (12 characters ending in '=').
    pub fn id_base64(&self) -> String {
        BASE64.encode(self.id())
    }
}

/// Trades the code for a token and asks Sony whose it is. Blocks for up to
/// 30 seconds. A code works once, and only for a few minutes.
pub fn account(code: &str) -> Result<Account, Error> {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .timeout_global(Some(TIMEOUT))
        .http_status_as_error(false)
        .build()
        .into();
    let basic = format!(
        "Basic {}",
        BASE64.encode(format!("{CLIENT_ID}:{CLIENT_SECRET}"))
    );

    let response = agent
        .post(TOKEN_URL)
        .header("Authorization", &basic)
        .send_form([
            ("grant_type", "authorization_code"),
            ("code", code),
            ("redirect_uri", REDIRECT),
        ]);
    let token = match answer(response)? {
        Ok(body) => text_field(&body, "access_token")
            .ok_or_else(|| Error::Server("no access_token".into()))?,
        Err(body) if body["error"] == "invalid_grant" => return Err(Error::CodeRejected),
        Err(body) => return Err(refused("token", &body)),
    };

    let response = agent
        .get(format!("{TOKEN_URL}/{}", path_segment(&token)))
        .header("Authorization", &basic)
        .call();
    match answer(response)? {
        Ok(body) => account_from(&body),
        Err(body) => Err(refused("account", &body)),
    }
}

/// The JSON body: `Ok` on 2xx, `Err` on an error status.
fn answer(
    response: Result<ureq::http::Response<ureq::Body>, ureq::Error>,
) -> Result<Result<Value, Value>, Error> {
    let mut response = response.map_err(|e| Error::Network(e.to_string()))?;
    let status = response.status();
    let text = response
        .body_mut()
        .read_to_string()
        .map_err(|e| Error::Network(e.to_string()))?;
    let body: Value = serde_json::from_str(&text)
        .map_err(|_| Error::Server(format!("HTTP {}: {}", status.as_u16(), clip(&text))))?;
    Ok(if status.is_success() {
        Ok(body)
    } else {
        Err(body)
    })
}

fn refused(step: &str, body: &Value) -> Error {
    let why = text_field(body, "error_description")
        .or_else(|| text_field(body, "error"))
        .unwrap_or_else(|| clip(&body.to_string()));
    Error::Server(format!("{step}: {why}"))
}

fn account_from(body: &Value) -> Result<Account, Error> {
    // A string in Sony's answers; a 64-bit number doesn't survive JSON
    // readers that use doubles.
    let user_id = match &body["user_id"] {
        Value::String(s) => s.parse().ok(),
        Value::Number(n) => n.as_u64(),
        _ => None,
    }
    .ok_or_else(|| Error::Server("no user_id".into()))?;
    Ok(Account {
        user_id,
        online_id: text_field(body, "online_id").filter(|s| !s.is_empty()),
    })
}

fn text_field(body: &Value, key: &str) -> Option<String> {
    body[key].as_str().map(str::to_owned)
}

/// Escapes a token for the URL path. Sony's are hex and dashes, so this is
/// only a guard.
fn path_segment(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn clip(text: &str) -> String {
    const MAX: usize = 200;
    match text.char_indices().nth(MAX) {
        Some((at, _)) => format!("{}…", &text[..at]),
        None => text.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn login_url_has_the_redirect() {
        let url = login_url();
        assert!(url.starts_with(AUTHORIZE_URL));
        assert!(url.contains(&format!("client_id={CLIENT_ID}")));
        assert!(url.contains(
            "redirect_uri=https%3A%2F%2Fremoteplay.dl.playstation.net%2Fremoteplay%2Fredirect"
        ));
        assert!(url.contains("scope=psn%3Aclientapp"));
    }

    #[test]
    fn code_from_pasted_addresses() {
        let code = |s: &str| code_from_redirect(s);
        let ok = |s: &str| Ok::<String, Error>(s.to_owned());
        assert_eq!(code(&format!("{REDIRECT}?code=v3.AbCd12")), ok("v3.AbCd12"));
        assert_eq!(
            code("  remoteplay.dl.playstation.net/remoteplay/redirect?code=v3.x&cid=1 \n"),
            ok("v3.x"),
            "no scheme, other parameters, whitespace"
        );
        assert_eq!(
            code(&format!("\"{REDIRECT}?code=a%2Bb\"")),
            ok("a+b"),
            "quoted, escaped"
        );
        assert_eq!(code(&format!("{REDIRECT}?code=abc#frag")), ok("abc"));
        assert_eq!(code(&format!("{REDIRECT}?cid=1&code=")), Err(Error::NoCode));
        assert_eq!(code(REDIRECT), Err(Error::NoCode));
        assert_eq!(
            code(&format!(
                "{REDIRECT}?error=access_denied&error_description=User+denied"
            )),
            Err(Error::Denied("User denied".into()))
        );
        assert_eq!(
            code(&format!("{REDIRECT}?error=login_required")),
            Err(Error::Denied("login_required".into()))
        );
        assert_eq!(
            code("https://example.com/?code=abc"),
            Err(Error::NotRedirect)
        );
        assert_eq!(
            code(&format!("{REDIRECT}x?code=abc")),
            Err(Error::NotRedirect)
        );
        assert_eq!(code(""), Err(Error::NotRedirect));
    }

    #[test]
    fn account_id_forms() {
        let a = Account {
            user_id: 0x0807_0605_0403_0201,
            online_id: None,
        };
        assert_eq!(a.id(), [1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(a.id_base64(), "AQIDBAUGBwg=");
    }

    #[test]
    fn account_from_answers() {
        let body = serde_json::json!({
            "user_id": "578437695752307201",
            "online_id": "Someone",
            "scopes": "psn:clientapp",
        });
        assert_eq!(
            account_from(&body),
            Ok(Account {
                user_id: 578437695752307201,
                online_id: Some("Someone".into()),
            })
        );
        let number = serde_json::json!({ "user_id": 42u64 });
        assert_eq!(account_from(&number).map(|a| a.user_id), Ok(42));
        assert!(account_from(&serde_json::json!({ "user_id": "x" })).is_err());
        assert!(account_from(&serde_json::json!({})).is_err());
    }

    #[test]
    fn escapes_path() {
        assert_eq!(path_segment("ab-12_.~"), "ab-12_.~");
        assert_eq!(path_segment("a/b c"), "a%2Fb%20c");
    }

    /// Asks Sony with a made-up code; Sony must say the code is bad, which
    /// means the client ID, the secret and the request are all accepted.
    /// Needs the network: `cargo test -p psn -- --ignored`.
    #[test]
    #[ignore]
    fn sony_rejects_a_made_up_code() {
        assert_eq!(account("not-a-real-code"), Err(Error::CodeRejected));
    }
}
