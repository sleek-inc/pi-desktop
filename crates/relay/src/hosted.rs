//! The paid hosted relay: accounts, sign-in, and retention by plan.
//!
//! Self-hosted relays don't use any of this. On a hosted relay every device
//! connects with an account token instead of the shared relay token. People
//! get a token by signing in with an email link or with GitHub at `/login`.
//! Devices are bound to the account they first connected with, and pairing
//! never crosses accounts. Sealed event history expires after the plan's
//! retention, through a TTL index.
//!
//! Billing is not built in: a plan is a name on the account
//! (`pi-relay admin set-plan`), and `--retention plan=days` maps it to how
//! long history is kept.

use crate::Relay;
use crate::store::{Account, Store};
use axum::extract::{Form, Query, State};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Router, http::StatusCode};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

const LOGIN_TTL: Duration = Duration::from_secs(15 * 60);
const STATE_TTL_SECS: u64 = 10 * 60;

#[derive(Clone, Debug)]
pub struct GithubOAuth {
    pub client_id: String,
    pub client_secret: String,
}

#[derive(Clone, Debug, Default)]
pub struct HostedConfig {
    /// Where people reach the relay, e.g. `https://relay.pi.dev`.
    pub public_url: String,
    pub github: Option<GithubOAuth>,
    /// SMTP URL for sign-in emails, e.g. `smtps://user:pass@smtp.example.com`.
    /// Without it the link is written to the log (for development).
    pub smtp_url: Option<String>,
    pub mail_from: String,
    /// Days of history kept per plan; a plan not listed keeps everything.
    pub retention_days: HashMap<String, u64>,
    /// Signs OAuth `state` values; random per process.
    pub state_secret: [u8; 32],
}

impl HostedConfig {
    pub fn retention(&self, plan: &str) -> Option<Duration> {
        self.retention_days
            .get(plan)
            .map(|d| Duration::from_secs(d * 86_400))
    }

    /// Parse `free=7,pro=90`.
    pub fn parse_retention(spec: &str) -> Result<HashMap<String, u64>, String> {
        spec.split(',')
            .filter(|p| !p.trim().is_empty())
            .map(|p| {
                let (plan, days) = p
                    .split_once('=')
                    .ok_or(format!("expected plan=days, got {p}"))?;
                let days: u64 = days
                    .trim()
                    .parse()
                    .map_err(|_| format!("bad number of days in {p}"))?;
                Ok((plan.trim().to_string(), days))
            })
            .collect()
    }
}

pub(crate) fn routes<S: Store>() -> Router<Arc<Relay<S>>> {
    Router::new()
        .route("/login", get(login_page::<S>))
        .route("/auth/email", post(email_start::<S>))
        .route("/auth/email/verify", get(email_verify::<S>))
        .route("/auth/github", get(github_start::<S>))
        .route("/auth/github/callback", get(github_callback::<S>))
}

fn esc(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn page(title: &str, body: &str) -> Html<String> {
    Html(format!(
        r#"<!doctype html><html lang="en"><head><meta charset="utf-8"><meta name="viewport" content="width=device-width,initial-scale=1">
<title>{t} · Pi Desktop</title>
<style>body{{font:16px/1.5 system-ui,sans-serif;max-width:32rem;margin:4rem auto;padding:0 1rem;color:#1a1a1a}}
input,button,a.btn{{font:inherit;padding:.6rem .8rem;border-radius:.5rem;border:1px solid #ccc}}button,a.btn{{background:#111;color:#fff;border-color:#111;cursor:pointer;text-decoration:none;display:inline-block}}
code{{display:block;word-break:break-all;background:#f4f4f4;padding:.8rem;border-radius:.5rem}}.muted{{color:#666;font-size:.9em}}</style></head>
<body><h1>{t}</h1>{body}</body></html>"#,
        t = esc(title),
    ))
}

fn not_hosted() -> Response {
    (StatusCode::NOT_FOUND, "this relay has no accounts").into_response()
}

fn random_token(prefix: &str) -> String {
    let mut b = [0u8; 32];
    getrandom::fill(&mut b).expect("random bytes");
    format!("{prefix}{}", URL_SAFE_NO_PAD.encode(b))
}

fn hash(s: &str) -> [u8; 32] {
    Sha256::digest(s.as_bytes()).into()
}

/// Make an account token and show it, with a link the desktop app opens.
async fn issue_token<S: Store>(relay: &Relay<S>, account: &Account, h: &HostedConfig) -> Response {
    let token = random_token("pdt_");
    if let Err(e) = relay
        .store
        .create_token(&account.user_id, hash(&token))
        .await
    {
        return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
    }
    let ws = format!(
        "{}/ws",
        h.public_url
            .replacen("https://", "wss://", 1)
            .replacen("http://", "ws://", 1)
    );
    let deep = format!(
        "pidesktop://auth?relay={}&token={}",
        urlencoding_component(&ws),
        urlencoding_component(&token)
    );
    info!(user = %account.user_id, "issued account token");
    page(
        "You're signed in",
        &format!(
            r#"<p>{who}</p><p><a class="btn" href="{deep}">Open Pi Desktop</a></p>
<p>Or copy this token into Pi Desktop, <code>pi --rc --rc-token</code> or <code>pdctl --token</code>. It is shown once.</p>
<code>{token}</code><p>Relay: <code>{ws}</code></p><p class="muted">Plan: {plan}</p>"#,
            who = esc(account.email.as_deref().unwrap_or("Signed in with GitHub.")),
            deep = esc(&deep),
            token = esc(&token),
            ws = esc(&ws),
            plan = esc(&account.plan),
        ),
    )
    .into_response()
}

fn urlencoding_component(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

async fn login_page<S: Store>(State(relay): State<Arc<Relay<S>>>) -> Response {
    let Some(h) = &relay.config.hosted else {
        return not_hosted();
    };
    let github = if h.github.is_some() {
        r#"<p><a class="btn" href="/auth/github">Sign in with GitHub</a></p><p class="muted">or get a link by email:</p>"#
    } else {
        ""
    };
    page(
        "Sign in",
        &format!(
            r#"{github}<form method="post" action="/auth/email"><input type="email" name="email" required placeholder="you@example.com" autocomplete="email"> <button>Email me a link</button></form>"#
        ),
    )
    .into_response()
}

#[derive(Deserialize)]
struct EmailForm {
    email: String,
}

async fn email_start<S: Store>(
    State(relay): State<Arc<Relay<S>>>,
    Form(f): Form<EmailForm>,
) -> Response {
    let Some(h) = relay.config.hosted.clone() else {
        return not_hosted();
    };
    let email = f.email.trim().to_lowercase();
    if email.len() > 254 || !email.contains('@') || email.contains(char::is_whitespace) {
        return page("Sign in", "<p>That doesn't look like an email address.</p>").into_response();
    }
    let token = random_token("");
    if let Err(e) = relay
        .store
        .create_login(&email, hash(&token), LOGIN_TTL)
        .await
    {
        return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response();
    }
    let link = format!("{}/auth/email/verify?t={token}", h.public_url);
    match &h.smtp_url {
        Some(url) => {
            if let Err(e) = send_mail(url, &h.mail_from, &email, &link).await {
                warn!("sign-in email to {email} failed: {e}");
                return page(
                    "Sign in",
                    "<p>We couldn't send the email. Try again in a minute.</p>",
                )
                .into_response();
            }
        }
        None => info!("sign-in link for {email} (no SMTP configured): {link}"),
    }
    page(
        "Check your email",
        &format!(
            "<p>We sent a sign-in link to {}. It works once, for 15 minutes.</p>",
            esc(&email)
        ),
    )
    .into_response()
}

async fn send_mail(url: &str, from: &str, to: &str, link: &str) -> anyhow::Result<()> {
    use lettre::{AsyncSmtpTransport, AsyncTransport, Message, Tokio1Executor};
    let mail = Message::builder()
        .from(from.parse()?)
        .to(to.parse()?)
        .subject("Sign in to Pi Desktop")
        .body(format!(
            "Open this link to sign in to Pi Desktop:\n\n{link}\n\nIt works once, for 15 minutes. If you didn't ask for it, ignore this email.\n"
        ))?;
    AsyncSmtpTransport::<Tokio1Executor>::from_url(url)?
        .build()
        .send(mail)
        .await?;
    Ok(())
}

#[derive(Deserialize)]
struct VerifyQuery {
    t: String,
}

async fn email_verify<S: Store>(
    State(relay): State<Arc<Relay<S>>>,
    Query(q): Query<VerifyQuery>,
) -> Response {
    let Some(h) = relay.config.hosted.clone() else {
        return not_hosted();
    };
    let email = match relay.store.take_login(hash(&q.t)).await {
        Ok(Some(e)) => e,
        Ok(None) => {
            return page(
                "Link expired",
                r#"<p>That sign-in link was used or has expired. <a href="/login">Get a new one</a>.</p>"#,
            )
            .into_response();
        }
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    };
    match relay.store.account_by_email(&email).await {
        Ok(a) => issue_token(&relay, &a, &h).await,
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
    }
}

/// `nonce.expiry.mac`, so the callback needs no server-side session.
fn make_state(secret: &[u8; 32]) -> String {
    let nonce = random_token("");
    let exp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        + STATE_TTL_SECS;
    let mac = Sha256::digest(
        [
            secret.as_slice(),
            nonce.as_bytes(),
            exp.to_string().as_bytes(),
        ]
        .concat(),
    );
    format!("{nonce}.{exp}.{}", URL_SAFE_NO_PAD.encode(mac))
}

fn check_state(secret: &[u8; 32], state: &str) -> bool {
    let mut parts = state.splitn(3, '.');
    let (Some(nonce), Some(exp), Some(mac)) = (parts.next(), parts.next(), parts.next()) else {
        return false;
    };
    let Ok(exp_n) = exp.parse::<u64>() else {
        return false;
    };
    if exp_n
        < SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    {
        return false;
    }
    let want = Sha256::digest([secret.as_slice(), nonce.as_bytes(), exp.as_bytes()].concat());
    URL_SAFE_NO_PAD.encode(want) == mac
}

async fn github_start<S: Store>(State(relay): State<Arc<Relay<S>>>) -> Response {
    let Some(h) = &relay.config.hosted else {
        return not_hosted();
    };
    let Some(gh) = &h.github else {
        return not_hosted();
    };
    let url = format!(
        "https://github.com/login/oauth/authorize?client_id={}&redirect_uri={}&scope=read:user%20user:email&state={}",
        urlencoding_component(&gh.client_id),
        urlencoding_component(&format!("{}/auth/github/callback", h.public_url)),
        urlencoding_component(&make_state(&h.state_secret)),
    );
    Redirect::to(&url).into_response()
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
}

async fn github_callback<S: Store>(
    State(relay): State<Arc<Relay<S>>>,
    Query(q): Query<CallbackQuery>,
) -> Response {
    let Some(h) = relay.config.hosted.clone() else {
        return not_hosted();
    };
    let Some(gh) = h.github.clone() else {
        return not_hosted();
    };
    let (Some(code), Some(state)) = (q.code, q.state) else {
        return page(
            "Sign-in cancelled",
            r#"<p><a href="/login">Try again</a>.</p>"#,
        )
        .into_response();
    };
    if !check_state(&h.state_secret, &state) {
        return page(
            "Sign-in expired",
            r#"<p><a href="/login">Start again</a>.</p>"#,
        )
        .into_response();
    }
    match github_user(&gh, &code).await {
        Ok((id, login, email)) => match relay
            .store
            .account_by_github(id, &login, email.as_deref())
            .await
        {
            Ok(a) => issue_token(&relay, &a, &h).await,
            Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e.to_string()).into_response(),
        },
        Err(e) => {
            warn!("GitHub sign-in failed: {e}");
            page(
                "Sign-in failed",
                r#"<p>GitHub didn't confirm the sign-in. <a href="/login">Try again</a>.</p>"#,
            )
            .into_response()
        }
    }
}

/// Exchange the OAuth code; return GitHub's user id, login and primary email.
async fn github_user(
    gh: &GithubOAuth,
    code: &str,
) -> anyhow::Result<(i64, String, Option<String>)> {
    let http = reqwest::Client::builder().user_agent("pi-relay").build()?;
    let token: serde_json::Value = http
        .post("https://github.com/login/oauth/access_token")
        .header("accept", "application/json")
        .form(&[
            ("client_id", gh.client_id.as_str()),
            ("client_secret", gh.client_secret.as_str()),
            ("code", code),
        ])
        .send()
        .await?
        .json()
        .await?;
    let access = token["access_token"]
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("no access token: {token}"))?;
    let user: serde_json::Value = http
        .get("https://api.github.com/user")
        .bearer_auth(access)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let id = user["id"]
        .as_i64()
        .ok_or_else(|| anyhow::anyhow!("no user id"))?;
    let login = user["login"].as_str().unwrap_or_default().to_string();
    let emails: serde_json::Value = http
        .get("https://api.github.com/user/emails")
        .bearer_auth(access)
        .send()
        .await?
        .json()
        .await
        .unwrap_or(serde_json::Value::Null);
    let email = emails
        .as_array()
        .and_then(|list| {
            list.iter().find(|e| {
                e["primary"].as_bool() == Some(true) && e["verified"].as_bool() == Some(true)
            })
        })
        .and_then(|e| e["email"].as_str())
        .map(|e| e.to_lowercase());
    Ok((id, login, email))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_round_trip() {
        let secret = [7u8; 32];
        let s = make_state(&secret);
        assert!(check_state(&secret, &s));
        assert!(!check_state(&[8u8; 32], &s));
        assert!(!check_state(&secret, "x.1.y"));
    }

    #[test]
    fn retention_spec() {
        let r = HostedConfig::parse_retention("free=7, pro=90").unwrap();
        assert_eq!(r["free"], 7);
        assert_eq!(r["pro"], 90);
        assert!(HostedConfig::parse_retention("free").is_err());
    }
}
