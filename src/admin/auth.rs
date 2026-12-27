//! Sign-in for the admin pages: "Log in with GitHub", for the verified
//! emails in `AUTH_ALLOWED_EMAILS`. A port of the github-login skill's
//! template (see `docs/DEPLOY.md`); keep its checks in any change:
//!
//! - a random `state` and a PKCE verifier, tied to the browser by a signed
//!   cookie, so only the browser that started a login can finish it;
//! - only verified emails count, and the list is checked on every request,
//!   so taking an address off it ends that session;
//! - cookies are signed (HMAC-SHA256, the cookie's name included), `HttpOnly`,
//!   `SameSite=Lax`, and on https `Secure` with the `__Host-` prefix;
//! - GitHub's token is dropped once the emails are read.
//!
//! Nothing is stored on the server: a new `AUTH_SECRET` signs everyone out.

use std::sync::Arc;

use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{Html, IntoResponse, Redirect, Response};
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};

use crate::config::AdminAuth;
use crate::{now_ts, AppState};

pub const CALLBACK_PATH: &str = "/admin/callback";
const LOGIN: &str = "radio_admin";
const START: &str = "radio_admin_start";
const START_SECONDS: i64 = 600;

/// Who is signed in.
#[derive(Debug, Clone)]
pub struct Session {
    pub email: String,
    pub expires_at: i64,
    /// Must come back in the `x-csrf` header of every change.
    pub csrf: String,
}

#[derive(Serialize, Deserialize)]
struct StartData {
    state: String,
    verifier: String,
    exp: i64,
}

#[derive(Serialize, Deserialize)]
struct LoginData {
    email: String,
    exp: i64,
}

/// Signs and reads the cookies.
pub struct Keys {
    key: hmac::Key,
    /// `__Host-` on https: a subdomain can't set or overwrite such a cookie.
    prefix: &'static str,
    secure: bool,
}

impl Keys {
    pub fn new(auth: Option<&AdminAuth>) -> Self {
        // Without a login the admin pages don't exist; any key will do.
        let secret = auth.map(|a| a.secret.0.as_bytes().to_vec()).unwrap_or_else(|| random_bytes(32));
        let secure = auth.is_some_and(AdminAuth::https);
        Keys { key: hmac::Key::new(hmac::HMAC_SHA256, &secret), prefix: if secure { "__Host-" } else { "" }, secure }
    }

    fn sign(&self, name: &str, body: &str) -> String {
        hex(hmac::sign(&self.key, format!("{name}.{body}").as_bytes()).as_ref())
    }

    /// A `Set-Cookie` value: hex(JSON).signature, or a deletion when `data` is `None`.
    fn cookie(&self, name: &str, data: Option<&impl Serialize>, max_age: i64) -> HeaderValue {
        let value = match data {
            Some(d) => {
                let body = hex(&serde_json::to_vec(d).expect("cookie json"));
                let sig = self.sign(name, &body);
                format!("{body}.{sig}")
            }
            None => String::new(),
        };
        let secure = if self.secure { "; Secure" } else { "" };
        HeaderValue::from_str(&format!("{}{name}={value}; Max-Age={max_age}; Path=/; HttpOnly; SameSite=Lax{secure}", self.prefix)).expect("cookie")
    }

    fn read<T: for<'de> Deserialize<'de>>(&self, name: &str, headers: &HeaderMap) -> Option<T> {
        let full = format!("{}{name}", self.prefix);
        let value = cookies(headers).find(|(k, _)| *k == full)?.1;
        let (body, sig) = value.split_once('.')?;
        let sig = unhex(sig)?;
        hmac::verify(&self.key, format!("{name}.{body}").as_bytes(), &sig).ok()?;
        serde_json::from_slice(&unhex(body)?).ok()
    }

    fn session(&self, auth: &AdminAuth, headers: &HeaderMap, now: i64) -> Option<Session> {
        let d: LoginData = self.read(LOGIN, headers)?;
        if d.exp <= now || !auth.is_allowed(&d.email) {
            return None;
        }
        let csrf = self.sign("csrf", &format!("{}.{}", d.email, d.exp))[..32].to_string();
        Some(Session { email: d.email, expires_at: d.exp, csrf })
    }
}

/// Equal, compared in constant time (for equal lengths).
pub fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
}

fn random_bytes(n: usize) -> Vec<u8> {
    let mut b = vec![0u8; n];
    SystemRandom::new().fill(&mut b).expect("system random");
    b
}

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn unhex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) || s.len() > 4096 {
        return None;
    }
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok()).collect()
}

/// base64url without padding, for the PKCE challenge.
fn base64url(b: &[u8]) -> String {
    const A: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(b.len() * 4 / 3 + 3);
    for c in b.chunks(3) {
        let n = (c[0] as u32) << 16 | (*c.get(1).unwrap_or(&0) as u32) << 8 | *c.get(2).unwrap_or(&0) as u32;
        for i in 0..=c.len() {
            out.push(A[(n >> (18 - 6 * i) & 63) as usize] as char);
        }
    }
    out
}

fn cookies(headers: &HeaderMap) -> impl Iterator<Item = (&str, &str)> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
}

/// The signed-in admin, if any. The email list is checked every time.
pub fn session(st: &AppState, headers: &HeaderMap) -> Option<Session> {
    st.admin_keys.session(st.cfg.admin.as_ref()?, headers, now_ts())
}

fn callback_url(auth: &AdminAuth) -> String {
    format!("{}{CALLBACK_PATH}", auth.url)
}

#[derive(Deserialize)]
pub struct StartQuery {
    /// Set after a refusal: let someone with two GitHub accounts choose another.
    pick: Option<String>,
}

pub async fn login(State(st): State<Arc<AppState>>, Query(q): Query<StartQuery>) -> Response {
    let Some(auth) = st.cfg.admin.as_ref() else { return StatusCode::NOT_FOUND.into_response() };
    let state = hex(&random_bytes(24));
    let verifier = hex(&random_bytes(48));
    let challenge = base64url(ring::digest::digest(&ring::digest::SHA256, verifier.as_bytes()).as_ref());
    let cb = callback_url(auth);
    let mut params = vec![
        ("client_id", auth.client_id.as_str()),
        ("redirect_uri", &cb),
        ("state", &state),
        ("code_challenge", &challenge),
        ("code_challenge_method", "S256"),
    ];
    if q.pick.is_some() {
        params.push(("prompt", "select_account"));
    }
    let url = url::Url::parse_with_params("https://github.com/login/oauth/authorize", &params).expect("authorize url");
    let start = StartData { state, verifier, exp: now_ts() + START_SECONDS };
    let mut r = Redirect::to(url.as_str()).into_response(); // 303; any redirect works here
    r.headers_mut().append(header::SET_COOKIE, st.admin_keys.cookie(START, Some(&start), START_SECONDS));
    r
}

#[derive(Deserialize)]
pub struct Callback {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

#[derive(Deserialize)]
struct Token {
    access_token: Option<String>,
}

#[derive(Deserialize)]
struct Email {
    email: String,
    verified: bool,
    #[serde(default)]
    primary: bool,
}

fn refused(code: StatusCode, msg: &str, pick_account: bool) -> Response {
    (code, Html(super::login_page(Some(msg), pick_account))).into_response()
}

pub async fn callback(State(st): State<Arc<AppState>>, headers: HeaderMap, Query(q): Query<Callback>) -> Response {
    let Some(auth) = st.cfg.admin.as_ref() else { return StatusCode::NOT_FOUND.into_response() };
    let keys = &st.admin_keys;
    // Only the browser that started this login may finish it.
    let started = keys.read::<StartData>(START, &headers).filter(|s| s.exp > now_ts());
    let Some(started) = started.filter(|s| same(q.state.as_deref().unwrap_or_default().as_bytes(), s.state.as_bytes())) else {
        return refused(StatusCode::BAD_REQUEST, "This login has expired. Try again.", false);
    };
    let Some(code) = q.code.filter(|_| q.error.is_none()) else {
        return refused(StatusCode::BAD_REQUEST, "GitHub login was cancelled.", false);
    };
    let emails = match github_emails(&st.cfg.user_agent, auth, &code, &started.verifier).await {
        Ok(Some(e)) => e,
        Ok(None) => return refused(StatusCode::BAD_REQUEST, "GitHub didn't accept this login. Try again.", false),
        Err(e) => {
            tracing::warn!("admin sign-in: GitHub can't be reached: {e}");
            return refused(StatusCode::BAD_GATEWAY, "GitHub can't be reached right now. Try again in a minute.", false);
        }
    };
    // Unverified addresses don't count: anyone can add someone else's address to their account.
    let mut emails = emails;
    emails.sort_by_key(|e| !e.primary);
    let Some(email) = emails.iter().find(|e| e.verified && auth.is_allowed(&e.email)).map(|e| e.email.to_lowercase()) else {
        tracing::warn!("admin sign-in refused: no allowed, verified email on that GitHub account");
        return refused(StatusCode::FORBIDDEN, "This GitHub account isn't allowed here.", true);
    };
    tracing::info!("admin signed in");
    let max_age = st.cfg.admin_session.as_secs() as i64;
    let login = LoginData { email, exp: now_ts() + max_age };
    let mut r = Redirect::to("/admin").into_response();
    let h = r.headers_mut();
    h.append(header::SET_COOKIE, keys.cookie(LOGIN, Some(&login), max_age));
    h.append(header::SET_COOKIE, keys.cookie(START, None::<&StartData>, 0));
    r
}

pub async fn logout(State(st): State<Arc<AppState>>) -> Response {
    let mut r = Redirect::to("/admin").into_response();
    r.headers_mut().append(header::SET_COOKIE, st.admin_keys.cookie(LOGIN, None::<&LoginData>, 0));
    r
}

/// Exchanges the code and reads the account's emails; the token is dropped
/// afterwards. `Ok(None)`: GitHub didn't accept the code.
async fn github_emails(user_agent: &str, auth: &AdminAuth, code: &str, verifier: &str) -> Result<Option<Vec<Email>>, String> {
    let client = reqwest::Client::builder()
        .user_agent(user_agent)
        .redirect(reqwest::redirect::Policy::none())
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;
    let form: String = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("client_id", &auth.client_id)
        .append_pair("client_secret", &auth.client_secret.0)
        .append_pair("code", code)
        .append_pair("redirect_uri", &callback_url(auth))
        .append_pair("code_verifier", verifier)
        .finish();
    let token: Token = client
        .post("https://github.com/login/oauth/access_token")
        .header(header::ACCEPT, "application/json")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(form)
        .send()
        .await
        .map_err(|e| format!("token: {e}"))?
        .json()
        .await
        .map_err(|e| format!("token: {e}"))?;
    // GitHub reports a bad code with status 200 and no token.
    let Some(access) = token.access_token else { return Ok(None) };
    let emails = client
        .get("https://api.github.com/user/emails")
        .bearer_auth(&access)
        .header(header::ACCEPT, "application/vnd.github+json")
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .map_err(|e| format!("emails: {e}"))?
        .json()
        .await
        .map_err(|e| format!("emails: {e}"))?;
    Ok(Some(emails))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth(url: &str) -> AdminAuth {
        AdminAuth::new(url, "id", "secret", &"k".repeat(32), "me@example.com").unwrap()
    }

    fn with_cookie(v: &HeaderValue) -> HeaderMap {
        let set = v.to_str().unwrap();
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, set.split(';').next().unwrap().parse().unwrap());
        h
    }

    #[test]
    fn sessions_are_signed_checked_and_expire() {
        let a = auth("https://radio.example");
        let k = Keys::new(Some(&a));
        let c = k.cookie(LOGIN, Some(&LoginData { email: "me@example.com".into(), exp: 2000 }), 60);
        let set = c.to_str().unwrap();
        assert!(set.starts_with("__Host-radio_admin=") && set.contains("; Secure") && set.contains("Path=/;") && set.contains("HttpOnly"), "{set}");
        let s = k.session(&a, &with_cookie(&c), 1000).expect("valid");
        assert_eq!(s.email, "me@example.com");
        assert_eq!(s.csrf.len(), 32);
        assert!(k.session(&a, &with_cookie(&c), 2000).is_none(), "expired");
        // Taken off the list: the session ends.
        let other = AdminAuth::new("https://radio.example", "id", "secret", &"k".repeat(32), "you@example.com").unwrap();
        assert!(k.session(&other, &with_cookie(&c), 1000).is_none(), "no longer allowed");
        // Another key, a made-up cookie, or the start cookie passed off as a login.
        let k2 = Keys::new(Some(&AdminAuth::new("https://radio.example", "id", "secret", &"z".repeat(32), "me@example.com").unwrap()));
        assert!(k2.session(&a, &with_cookie(&c), 1000).is_none());
        let forged = format!("__Host-radio_admin={}.{}", hex(br#"{"email":"me@example.com","exp":9999999999}"#), "00".repeat(32));
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, forged.parse().unwrap());
        assert!(k.session(&a, &h, 1000).is_none());
        let start = k.cookie(START, Some(&LoginData { email: "me@example.com".into(), exp: 2000 }), 60);
        let swapped = start.to_str().unwrap().split(';').next().unwrap().replace("radio_admin_start=", "radio_admin=");
        h.insert(header::COOKIE, swapped.parse().unwrap());
        assert!(k.session(&a, &h, 1000).is_none(), "the cookie's name is signed");
    }

    #[test]
    fn no_host_prefix_or_secure_on_localhost() {
        let a = auth("http://localhost:8080");
        let k = Keys::new(Some(&a));
        let c = k.cookie(LOGIN, Some(&LoginData { email: "me@example.com".into(), exp: 2000 }), 60);
        let set = c.to_str().unwrap();
        assert!(set.starts_with("radio_admin=") && !set.contains("Secure"), "{set}");
        assert!(k.session(&a, &with_cookie(&c), 1000).is_some());
    }

    #[test]
    fn pkce_challenge_is_rfc7636() {
        // RFC 7636 appendix B.
        let v = "dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk";
        assert_eq!(base64url(ring::digest::digest(&ring::digest::SHA256, v.as_bytes()).as_ref()), "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM");
        assert_eq!(base64url(b"f"), "Zg");
        assert_eq!(base64url(b"fo"), "Zm8");
        assert_eq!(base64url(b"foo"), "Zm9v");
    }

    #[test]
    fn compares_tokens() {
        assert!(same(b"abc", b"abc"));
        assert!(!same(b"abc", b"abd"));
        assert!(!same(b"abc", b"ab"));
    }
}
