//! Account authentication, native ChatGPT OAuth (browser PKCE + device code),
//! Codex fallback credential resolution, and secret redaction.
use std::{
    env, fmt, fs,
    io::{self, BufRead, Write},
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Context, Result, anyhow, bail, ensure};
use axum::{
    Router,
    extract::{Query, State},
    http::StatusCode,
    response::Html,
    routing::get,
};
use base64::{Engine as _, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Client, Url, header, redirect::Policy};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines},
    net::TcpListener,
    process::{ChildStdin, ChildStdout, Command},
    sync::{Mutex as AsyncMutex, oneshot},
    time::timeout,
};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::{options::executable, process::isolate_process_group};

mod profiles;
use profiles::TokenSlot;
pub use profiles::{AccountEdit, Accounts, Profile};

pub const ENV_ACCESS_TOKEN: &str = "FREEFALL_ACCESS_TOKEN";
pub const ENV_ACCOUNT_ID: &str = "FREEFALL_ACCOUNT_ID";

pub const OAUTH_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
pub const OAUTH_ISSUER: &str = "https://auth.openai.com";
pub const OAUTH_ORIGINATOR: &str = "freefall";
pub const OAUTH_LOOPBACK_HOST: &str = "127.0.0.1";
pub const OAUTH_LOOPBACK_PORT: u16 = 1455;
pub const OAUTH_REDIRECT_PATH: &str = "/auth/callback";

const APP_SERVER_TIMEOUT: Duration = Duration::from_secs(5);
const STATUS_APP_SERVER_TIMEOUT: Duration = Duration::from_secs(2);
const BROWSER_LOGIN_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const DEVICE_APPROVAL_WINDOW_SECS: u64 = 15 * 60;
const REFRESH_MARGIN_SECS: u64 = 120;
#[cfg(target_os = "linux")]
const USER_AGENT: &str = concat!(
    "Freefall/",
    env!("CARGO_PKG_VERSION"),
    " (linux) SkydiveEvents/1"
);
#[cfg(not(target_os = "linux"))]
const CLIENT_VERSION: &str = "26.1213.1002518";
#[cfg(not(target_os = "linux"))]
const USER_AGENT: &str = "Skydive/1.0 (macOS) SkydiveEvents/1";

static REFRESH_LOCK: OnceLock<AsyncMutex<()>> = OnceLock::new();

fn refresh_lock() -> &'static AsyncMutex<()> {
    REFRESH_LOCK.get_or_init(|| AsyncMutex::new(()))
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthSource {
    Env,
    FreefallAuth(PathBuf),
    AuthFile(PathBuf),
    CodexAppServer,
}

impl fmt::Display for AuthSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Env => write!(f, "env ({ENV_ACCESS_TOKEN})"),
            Self::FreefallAuth(path) => write!(f, "freefall sign-in ({})", path.display()),
            Self::AuthFile(path) => write!(f, "auth.json ({})", path.display()),
            Self::CodexAppServer => write!(f, "codex app-server"),
        }
    }
}

/// Non-secret summary of the active account for UI display and diagnostics.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountSummary {
    pub source: AuthSource,
    pub email: Option<String>,
    pub plan: Option<String>,
    pub account_id: Option<String>,
    pub can_sign_out: bool,
    pub needs_refresh: bool,
    pub expired: bool,
}

impl AccountSummary {
    pub fn display_label(&self) -> String {
        let plan_label = self
            .plan
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|plan| format!("ChatGPT {}", capitalize_first(plan)));
        let email = self
            .email
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        match (plan_label, email) {
            (Some(plan), Some(email)) => format!("{plan} · {email}"),
            (Some(plan), None) => plan,
            (None, Some(email)) => email.to_owned(),
            (None, None) => match &self.source {
                AuthSource::Env => "Signed in via environment token".to_owned(),
                AuthSource::FreefallAuth(_) => "ChatGPT account".to_owned(),
                AuthSource::AuthFile(_) => "Signed in via Codex".to_owned(),
                AuthSource::CodexAppServer => "Signed in via Codex app-server".to_owned(),
            },
        }
    }

    pub fn short_label(&self) -> String {
        if self.expired {
            return "Sign-in expired".to_owned();
        }
        if let Some(email) = self
            .email
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return truncate_chars(email, 26);
        }
        if let Some(plan) = self
            .plan
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            return format!("ChatGPT {}", capitalize_first(plan));
        }
        match &self.source {
            AuthSource::Env => "Env token".to_owned(),
            AuthSource::FreefallAuth(_) => "Signed in".to_owned(),
            AuthSource::AuthFile(_) | AuthSource::CodexAppServer => "Codex".to_owned(),
        }
    }

    pub fn source_label(&self) -> &'static str {
        match &self.source {
            AuthSource::Env => ENV_ACCESS_TOKEN,
            AuthSource::FreefallAuth(_) => "Freefall sign-in",
            AuthSource::AuthFile(_) => "Codex auth.json",
            AuthSource::CodexAppServer => "Codex app-server",
        }
    }

    pub fn source_detail(&self) -> String {
        match &self.source {
            AuthSource::Env => format!("Environment variable ({ENV_ACCESS_TOKEN})"),
            AuthSource::FreefallAuth(path) => {
                format!("Freefall ({})", crate::config::display_path(path))
            }
            AuthSource::AuthFile(path) => {
                format!("Codex ({})", crate::config::display_path(path))
            }
            AuthSource::CodexAppServer => "Codex app-server".to_owned(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum AuthStatus {
    #[default]
    Unknown,
    SignedOut {
        reason: Option<String>,
    },
    SignedIn(AccountSummary),
}

impl AuthStatus {
    pub fn is_signed_in(&self) -> bool {
        matches!(self, Self::SignedIn(_))
    }

    pub fn is_signed_out(&self) -> bool {
        matches!(self, Self::SignedOut { .. })
    }

    pub fn summary(&self) -> Option<&AccountSummary> {
        match self {
            Self::SignedIn(summary) => Some(summary),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignInMethod {
    /// Browser PKCE with loopback callback, automatically falling back to device code
    /// if the callback port is already in use.
    Auto,
    /// Browser PKCE with loopback callback only.
    Browser,
    /// One-time device-code approval flow (works even without a local loopback callback).
    DeviceCode,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SignInProgress {
    Starting,
    BrowserPending {
        auth_url: String,
    },
    DeviceCode {
        user_code: String,
        verification_url: String,
    },
    Exchanging,
}

#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    access_token: String,
    account_id: Option<String>,
    source: AuthSource,
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("access_token", &"<redacted>")
            .field("account_id", &self.account_id)
            .field("source", &self.source)
            .finish()
    }
}

impl Credentials {
    pub fn new(
        access_token: impl Into<String>,
        account_id: Option<String>,
        source: AuthSource,
    ) -> Self {
        Self {
            access_token: access_token.into(),
            account_id,
            source,
        }
    }

    pub fn access_token(&self) -> &str {
        &self.access_token
    }

    pub fn account_id(&self) -> Option<&str> {
        self.account_id.as_deref()
    }

    pub fn source(&self) -> &AuthSource {
        &self.source
    }

    /// Replace any occurrence of the bearer access token with `<redacted>`.
    pub fn redact(&self, text: &str) -> String {
        redact_secrets(text, &[self.access_token.as_str()])
    }

    fn client_headers(&self) -> Result<header::HeaderMap> {
        let token = self.access_token.trim();
        ensure!(!token.is_empty(), "Empty access token");
        let mut auth = header::HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| anyhow!("Access token contains invalid HTTP header characters"))?;
        auth.set_sensitive(true);
        let mut headers = header::HeaderMap::new();
        headers.insert(header::AUTHORIZATION, auth);
        if let Some(account_id) = self.account_id.as_deref().filter(|id| !id.is_empty()) {
            let value = header::HeaderValue::from_str(account_id)
                .map_err(|_| anyhow!("Account ID contains invalid HTTP header characters"))?;
            headers.insert("chatgpt-account-id", value);
        }
        // The reference macOS build number does not describe a Linux installation.
        #[cfg(not(target_os = "linux"))]
        headers.insert(
            "oai-client-version",
            header::HeaderValue::from_static(CLIENT_VERSION),
        );
        headers.insert(
            header::ACCEPT,
            header::HeaderValue::from_static("application/json"),
        );
        headers.insert(
            header::USER_AGENT,
            header::HeaderValue::from_static(USER_AGENT),
        );
        Ok(headers)
    }

    /// Build a strict HTTPS-only, non-redirecting HTTP client with credential headers.
    pub fn client(&self) -> Result<Client> {
        Client::builder()
            .https_only(true)
            .default_headers(self.client_headers()?)
            .redirect(Policy::none())
            .timeout(Duration::from_secs(20))
            .build()
            .map_err(|e| anyhow!("{}", self.redact(&e.to_string())))
    }
}

#[derive(Clone, Serialize, Deserialize)]
struct StoredTokens {
    #[serde(default)]
    id_token: String,
    access_token: String,
    #[serde(default)]
    refresh_token: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    account_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    plan: Option<String>,
    #[serde(default)]
    expires_at: u64,
}

impl fmt::Debug for StoredTokens {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StoredTokens")
            .field("id_token", &"<redacted>")
            .field("access_token", &"<redacted>")
            .field("refresh_token", &"<redacted>")
            .field("account_id", &self.account_id)
            .field("email", &self.email)
            .field("plan", &self.plan)
            .field("expires_at", &self.expires_at)
            .finish()
    }
}

impl StoredTokens {
    fn summary(&self, source: AuthSource, now_secs: u64, can_sign_out: bool) -> AccountSummary {
        let has_refresh = !self.refresh_token.trim().is_empty();
        let is_past_exp = self.expires_at > 0 && now_secs >= self.expires_at;
        let is_expiring =
            self.expires_at > 0 && now_secs.saturating_add(REFRESH_MARGIN_SECS) >= self.expires_at;
        AccountSummary {
            source,
            email: self.email.clone(),
            plan: self.plan.clone(),
            account_id: self.account_id.clone(),
            can_sign_out,
            needs_refresh: is_expiring && has_refresh,
            expired: is_past_exp && !has_refresh,
        }
    }

    fn needs_refresh_at(&self, now_secs: u64) -> bool {
        self.expires_at > 0 && now_secs.saturating_add(REFRESH_MARGIN_SECS) >= self.expires_at
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct JwtClaims {
    account_id: Option<String>,
    email: Option<String>,
    plan: Option<String>,
    expires_at: Option<u64>,
}

fn decode_jwt_payload(jwt: &str) -> Option<Value> {
    let payload = jwt.split('.').nth(1)?;
    let unpadded = payload.trim_end_matches('=');
    let bytes = URL_SAFE_NO_PAD.decode(unpadded).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn extract_jwt_claims(id_token: &str, access_token: &str) -> JwtClaims {
    fn nested_obj<'a>(
        claims: Option<&'a Value>,
        key: &str,
    ) -> Option<&'a serde_json::Map<String, Value>> {
        claims?.get(key)?.as_object()
    }

    let id = decode_jwt_payload(id_token);
    let access = decode_jwt_payload(access_token);

    let auth_id = nested_obj(id.as_ref(), "https://api.openai.com/auth");
    let auth_access = nested_obj(access.as_ref(), "https://api.openai.com/auth");
    let profile_id = nested_obj(id.as_ref(), "https://api.openai.com/profile");
    let profile_access = nested_obj(access.as_ref(), "https://api.openai.com/profile");

    let account_id = first_non_empty_str(&[
        auth_id
            .and_then(|o| o.get("chatgpt_account_id"))
            .and_then(Value::as_str),
        auth_access
            .and_then(|o| o.get("chatgpt_account_id"))
            .and_then(Value::as_str),
    ]);
    let email = first_non_empty_str(&[
        id.as_ref()
            .and_then(|c| c.get("email"))
            .and_then(Value::as_str),
        profile_id
            .and_then(|o| o.get("email"))
            .and_then(Value::as_str),
        access
            .as_ref()
            .and_then(|c| c.get("email"))
            .and_then(Value::as_str),
        profile_access
            .and_then(|o| o.get("email"))
            .and_then(Value::as_str),
    ]);
    let plan = first_non_empty_str(&[
        auth_id
            .and_then(|o| o.get("chatgpt_plan_type"))
            .and_then(Value::as_str),
        auth_access
            .and_then(|o| o.get("chatgpt_plan_type"))
            .and_then(Value::as_str),
    ]);
    let expires_at = access
        .as_ref()
        .and_then(|c| c.get("exp"))
        .and_then(Value::as_u64);

    JwtClaims {
        account_id,
        email,
        plan,
        expires_at,
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn redact_secrets(text: &str, secrets: &[&str]) -> String {
    let mut out = text.to_owned();
    for secret in secrets {
        let token = secret.trim();
        if !token.is_empty() {
            out = out.replace(token, "<redacted>");
        }
    }
    out
}

fn capitalize_first(value: &str) -> String {
    let mut chars = value.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let prefix: String = text.chars().take(max_chars.saturating_sub(1)).collect();
    format!("{prefix}…")
}

/// User-scoped path for Freefall's own stored OAuth tokens:
/// - Linux/Unix: `$XDG_STATE_HOME/freefall/auth.json` (fallback `~/.local/state/freefall/auth.json`)
/// - Windows: `%LOCALAPPDATA%\freefall\auth.json` (fallback `%APPDATA%` / `%USERPROFILE%\.local\state`)
pub fn freefall_auth_path() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        let base = env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .or_else(|| {
                env::var_os("APPDATA")
                    .filter(|v| !v.is_empty())
                    .map(PathBuf::from)
            })
            .or_else(|| {
                env::var_os("USERPROFILE")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".local").join("state"))
            })?;
        Some(base.join("freefall").join("auth.json"))
    }
    #[cfg(not(windows))]
    {
        let base = env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .or_else(|| {
                env::var_os("HOME")
                    .filter(|v| !v.is_empty())
                    .map(|h| PathBuf::from(h).join(".local").join("state"))
            })?;
        Some(base.join("freefall").join("auth.json"))
    }
}

fn auth_directory(path: &Path) -> Result<&Path> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(parent)
        .with_context(|| format!("Creating auth directory {}", parent.display()))?;
    Ok(parent)
}

fn save_private_json(path: &Path, tokens: &impl Serialize) -> Result<()> {
    let parent = auth_directory(path)?;
    let serialized = serde_json::to_string_pretty(tokens).context("Serializing auth tokens")?;
    let tmp = parent.join(format!(".auth.{}.tmp", Uuid::new_v4().simple()));
    let write_result = (|| -> Result<()> {
        let mut open = fs::OpenOptions::new();
        open.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            open.mode(0o600);
        }
        let mut file = open
            .open(&tmp)
            .with_context(|| format!("Creating temporary auth file in {}", parent.display()))?;
        file.write_all(serialized.as_bytes())
            .with_context(|| format!("Writing {}", path.display()))?;
        file.write_all(b"\n")
            .with_context(|| format!("Writing {}", path.display()))?;
        file.sync_all()
            .with_context(|| format!("Syncing {}", path.display()))?;
        drop(file);
        fs::rename(&tmp, path).with_context(|| format!("Replacing {}", path.display()))?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    write_result
}

#[cfg(test)]
fn save_stored_tokens(path: &Path, tokens: &StoredTokens) -> Result<()> {
    TokenSlot {
        path,
        profile: None,
    }
    .save_login(tokens, false)
}

#[cfg(test)]
fn load_stored_tokens(path: &Path) -> Result<StoredTokens> {
    TokenSlot {
        path,
        profile: None,
    }
    .load()?
    .context("Missing default tokens")
}

fn normalize_tokens(mut stored: StoredTokens) -> Result<StoredTokens> {
    stored.access_token = stored.access_token.trim().to_owned();
    stored.id_token = stored.id_token.trim().to_owned();
    stored.refresh_token = stored.refresh_token.trim().to_owned();
    ensure!(
        !stored.access_token.is_empty(),
        "Incomplete Freefall auth file"
    );
    let claims = extract_jwt_claims(&stored.id_token, &stored.access_token);
    if stored
        .account_id
        .as_deref()
        .is_none_or(|s| s.trim().is_empty())
    {
        stored.account_id = claims.account_id;
    }
    if stored.email.as_deref().is_none_or(|s| s.trim().is_empty()) {
        stored.email = claims.email;
    }
    if stored.plan.as_deref().is_none_or(|s| s.trim().is_empty()) {
        stored.plan = claims.plan;
    }
    if stored.expires_at == 0
        && let Some(exp) = claims.expires_at
    {
        stored.expires_at = exp;
    }
    Ok(stored)
}

fn clear_stored_tokens_at(path: &Path) -> Result<bool> {
    match fs::remove_file(path) {
        Ok(()) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err).with_context(|| format!("Removing {}", path.display())),
    }
}

/// Remove Freefall's own stored OAuth tokens without modifying Codex CLI credentials.
pub fn sign_out() -> Result<bool> {
    sign_out_for(&Accounts::load(None, false)?)
}

pub(crate) fn sign_out_for(accounts: &Accounts) -> Result<bool> {
    let Some(path) = freefall_auth_path() else {
        return Ok(false);
    };
    TokenSlot {
        path: &path,
        profile: accounts.current.as_ref(),
    }
    .sign_out()
}

#[derive(Clone, Debug)]
struct OAuthConfig {
    issuer: String,
    allow_http: bool,
    browser_timeout: Duration,
    device_window_secs: u64,
    poll_override: Option<Duration>,
}

impl Default for OAuthConfig {
    fn default() -> Self {
        Self {
            issuer: OAUTH_ISSUER.to_owned(),
            allow_http: false,
            browser_timeout: BROWSER_LOGIN_TIMEOUT,
            device_window_secs: DEVICE_APPROVAL_WINDOW_SECS,
            poll_override: None,
        }
    }
}

impl OAuthConfig {
    fn http_client(&self) -> Result<Client> {
        Client::builder()
            .https_only(!self.allow_http)
            .redirect(Policy::none())
            .timeout(Duration::from_secs(20))
            .user_agent(format!("freefall/{}", env!("CARGO_PKG_VERSION")))
            .build()
            .context("Creating OAuth HTTP client")
    }
}

#[derive(Deserialize)]
struct AuthFile {
    tokens: AuthTokens,
}

#[derive(Deserialize)]
struct AuthTokens {
    #[serde(default)]
    id_token: Option<String>,
    access_token: String,
    account_id: String,
}

struct ResolveEnv {
    profile: Option<Profile>,
    access_token: Option<String>,
    account_id: Option<String>,
    freefall_auth_path: Option<PathBuf>,
    codex_home: Option<PathBuf>,
    home: Option<PathBuf>,
    codex_bin: Option<PathBuf>,
    app_server_timeout: Duration,
    oauth: OAuthConfig,
    now_secs: Option<u64>,
}

impl ResolveEnv {
    fn from_process(accounts: &Accounts) -> Self {
        let use_default = accounts.current.is_none();
        Self {
            profile: accounts.current.clone(),
            access_token: use_default
                .then(|| env::var(ENV_ACCESS_TOKEN).ok())
                .flatten(),
            account_id: use_default.then(|| env::var(ENV_ACCOUNT_ID).ok()).flatten(),
            freefall_auth_path: freefall_auth_path(),
            codex_home: env::var_os("CODEX_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from),
            home: env::var_os("HOME")
                .filter(|v| !v.is_empty())
                .or_else(|| env::var_os("USERPROFILE").filter(|v| !v.is_empty()))
                .map(PathBuf::from),
            codex_bin: use_default.then(|| executable("codex")).flatten(),
            app_server_timeout: APP_SERVER_TIMEOUT,
            oauth: OAuthConfig::default(),
            now_secs: None,
        }
    }

    fn now(&self) -> u64 {
        self.now_secs.unwrap_or_else(unix_now_secs)
    }
}

fn auth_json_path(codex_home: Option<&Path>, home: Option<&Path>) -> Option<PathBuf> {
    codex_home
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| p.join("auth.json"))
        .or_else(|| {
            home.filter(|p| !p.as_os_str().is_empty())
                .map(|h| h.join(".codex").join("auth.json"))
        })
}

fn parse_auth_json(contents: &str, path: &Path, source: AuthSource) -> Result<Credentials> {
    let (creds, _) = parse_auth_json_with_summary(contents, path, source, unix_now_secs())?;
    Ok(creds)
}

fn parse_auth_json_with_summary(
    contents: &str,
    path: &Path,
    source: AuthSource,
    now_secs: u64,
) -> Result<(Credentials, AccountSummary)> {
    let AuthFile { tokens } = serde_json::from_str(contents).with_context(|| {
        format!(
            "Missing or invalid ChatGPT login in Codex auth.json ({})",
            path.display()
        )
    })?;
    let access_token = tokens.access_token.trim();
    let account_id = tokens.account_id.trim();
    ensure!(
        !access_token.is_empty() && !account_id.is_empty(),
        "Incomplete Codex account in {}",
        path.display()
    );
    let claims = extract_jwt_claims(tokens.id_token.as_deref().unwrap_or(""), access_token);
    let expired = claims
        .expires_at
        .is_some_and(|exp| exp > 0 && now_secs >= exp);
    let summary = AccountSummary {
        source: source.clone(),
        email: claims.email,
        plan: claims.plan,
        account_id: Some(account_id.to_owned()),
        can_sign_out: false,
        needs_refresh: false,
        expired,
    };
    let creds = Credentials::new(access_token.to_owned(), Some(account_id.to_owned()), source);
    Ok((creds, summary))
}

pub(crate) fn default_sign_in_hint() -> String {
    format!(
        "Run `freefall --login` (or click Sign in in `freefall --bar`) to sign in with ChatGPT — Codex CLI is not required. You can also reuse `codex login` or set {ENV_ACCESS_TOKEN}."
    )
}

pub(crate) fn profile_sign_in_hint(name: &str) -> String {
    format!(
        "Sign in to '{name}' under Settings → Account or run `freefall --login --account {name}`."
    )
}

/// Named profiles only use their own native OAuth credentials.
/// The Default profile uses the original credential order.
/// 1. `FREEFALL_ACCESS_TOKEN` (with optional `FREEFALL_ACCOUNT_ID`)
/// 2. Freefall's own stored OAuth tokens (`$XDG_STATE_HOME/freefall/auth.json` / `%LOCALAPPDATA%\freefall\auth.json`), refreshing automatically when needed
/// 3. `$CODEX_HOME/auth.json` or `~/.codex/auth.json`
/// 4. `codex app-server --stdio` JSON-RPC (`initialize` -> `account/read`) fallback
pub async fn resolve() -> Result<Credentials> {
    resolve_for(&Accounts::load(None, false)?).await
}

pub(crate) async fn resolve_for(accounts: &Accounts) -> Result<Credentials> {
    resolve_with(&ResolveEnv::from_process(accounts)).await
}

/// Inspect current authentication status without triggering network token refresh.
/// Suitable for displaying account status in `--bar`.
pub async fn inspect_status() -> AuthStatus {
    match Accounts::load(None, false) {
        Ok(accounts) => inspect_status_for(&accounts).await,
        Err(err) => AuthStatus::SignedOut {
            reason: Some(err.to_string()),
        },
    }
}

pub(crate) async fn inspect_status_for(accounts: &Accounts) -> AuthStatus {
    let mut env = ResolveEnv::from_process(accounts);
    env.app_server_timeout = STATUS_APP_SERVER_TIMEOUT;
    inspect_status_with(&env).await
}

async fn resolve_with(env: &ResolveEnv) -> Result<Credentials> {
    if env.profile.is_none()
        && let Some(raw_token) = &env.access_token
    {
        let token = raw_token.trim();
        ensure!(!token.is_empty(), "{ENV_ACCESS_TOKEN} is set but empty");
        let account_id = env
            .account_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned);
        return Ok(Credentials::new(token, account_id, AuthSource::Env));
    }

    if let Some(path) = &env.freefall_auth_path {
        let slot = TokenSlot {
            path,
            profile: env.profile.as_ref(),
        };
        if let Some(mut stored) = slot.load()? {
            if stored.needs_refresh_at(env.now()) {
                let _guard = refresh_lock().lock().await;
                stored = slot.load()?.context("Signed out during token refresh")?;
                if stored.needs_refresh_at(env.now()) {
                    ensure!(
                        !stored.refresh_token.is_empty(),
                        "Saved ChatGPT sign-in expired. Sign in again."
                    );
                    let refreshed = refresh_tokens(&env.oauth, &stored)
                        .await
                        .context("Saved ChatGPT sign-in could not be refreshed. Sign in again.")?;
                    slot.save_refresh(&stored, &refreshed)?;
                    stored = refreshed;
                }
            }
            return Ok(Credentials::new(
                stored.access_token,
                stored.account_id,
                AuthSource::FreefallAuth(path.clone()),
            ));
        }
    }
    if let Some(p) = &env.profile {
        bail!(
            "Account '{}' is signed out. {}",
            p.name,
            profile_sign_in_hint(&p.name)
        );
    }

    let primary_path = auth_json_path(env.codex_home.as_deref(), env.home.as_deref());
    let file_read_err = match &primary_path {
        Some(path) => match fs::read_to_string(path) {
            Ok(contents) => {
                return parse_auth_json(&contents, path, AuthSource::AuthFile(path.clone()));
            }
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => Some(format!("{}: {err}", path.display())),
        },
        None => None,
    };

    let hint = default_sign_in_hint();
    if let Some(codex) = &env.codex_bin {
        match resolve_via_app_server(codex, primary_path.as_deref(), env.app_server_timeout).await {
            Ok(creds) => return Ok(creds),
            Err(app_err) => {
                if let Some(file_err) = file_read_err {
                    bail!(
                        "Not signed in to Freefall (optional Codex fallback failed: {file_err}; codex app-server: {app_err:#}). {hint}"
                    );
                }
                bail!(
                    "Not signed in to Freefall (optional codex app-server fallback failed: {app_err:#}). {hint}"
                );
            }
        }
    }

    if let Some(file_err) = file_read_err {
        bail!(
            "Not signed in to Freefall (could not read optional Codex auth.json: {file_err}). {hint}"
        );
    }

    bail!("Not signed in to Freefall. {hint}")
}

async fn inspect_status_with(env: &ResolveEnv) -> AuthStatus {
    let now = env.now();

    if env.profile.is_none()
        && let Some(raw_token) = &env.access_token
    {
        let token = raw_token.trim();
        if token.is_empty() {
            return AuthStatus::SignedOut {
                reason: Some(format!("{ENV_ACCESS_TOKEN} is set but empty")),
            };
        }
        let claims = extract_jwt_claims("", token);
        let account_id = env
            .account_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
            .or(claims.account_id);
        let expired = claims.expires_at.is_some_and(|exp| exp > 0 && now >= exp);
        return AuthStatus::SignedIn(AccountSummary {
            source: AuthSource::Env,
            email: claims.email,
            plan: claims.plan,
            account_id,
            can_sign_out: false,
            needs_refresh: false,
            expired,
        });
    }

    if let Some(path) = &env.freefall_auth_path {
        let slot = TokenSlot {
            path,
            profile: env.profile.as_ref(),
        };
        match slot.load() {
            Ok(Some(stored)) => {
                return AuthStatus::SignedIn(stored.summary(
                    AuthSource::FreefallAuth(path.clone()),
                    now,
                    true,
                ));
            }
            Ok(None) => (),
            Err(err) => {
                return AuthStatus::SignedOut {
                    reason: Some(err.to_string()),
                };
            }
        }
    }
    if env.profile.is_some() {
        return AuthStatus::SignedOut { reason: None };
    }

    let primary_path = auth_json_path(env.codex_home.as_deref(), env.home.as_deref());
    if let Some(path) = &primary_path
        && let Ok(contents) = fs::read_to_string(path)
        && let Ok((_, summary)) =
            parse_auth_json_with_summary(&contents, path, AuthSource::AuthFile(path.clone()), now)
    {
        return AuthStatus::SignedIn(summary);
    }

    if let Some(codex) = &env.codex_bin
        && let Ok(creds) =
            resolve_via_app_server(codex, primary_path.as_deref(), env.app_server_timeout).await
    {
        let claims = extract_jwt_claims("", creds.access_token());
        let expired = claims.expires_at.is_some_and(|exp| exp > 0 && now >= exp);
        return AuthStatus::SignedIn(AccountSummary {
            source: creds.source().clone(),
            email: claims.email,
            plan: claims.plan,
            account_id: creds.account_id().map(str::to_owned).or(claims.account_id),
            can_sign_out: false,
            needs_refresh: false,
            expired,
        });
    }

    AuthStatus::SignedOut { reason: None }
}

struct Pkce {
    verifier: String,
    challenge: String,
}

impl Pkce {
    fn generate() -> Self {
        let mut bytes = [0u8; 64];
        for chunk in bytes.as_chunks_mut::<16>().0 {
            chunk.copy_from_slice(Uuid::new_v4().as_bytes());
        }
        let verifier = URL_SAFE_NO_PAD.encode(bytes);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        Self {
            verifier,
            challenge,
        }
    }
}

fn random_state() -> String {
    let mut bytes = [0u8; 32];
    for chunk in bytes.as_chunks_mut::<16>().0 {
        chunk.copy_from_slice(Uuid::new_v4().as_bytes());
    }
    URL_SAFE_NO_PAD.encode(bytes)
}

fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~') {
            out.push(byte as char);
        } else {
            out.push('%');
            out.push(
                char::from_digit(u32::from(byte >> 4), 16)
                    .unwrap()
                    .to_ascii_uppercase(),
            );
            out.push(
                char::from_digit(u32::from(byte & 0x0f), 16)
                    .unwrap()
                    .to_ascii_uppercase(),
            );
        }
    }
    out
}

fn encode_form(pairs: &[(&str, &str)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}={}", percent_encode(k), percent_encode(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn html_escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for ch in text.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn auth_error_message(status: reqwest::StatusCode, body: &str, secrets: &[&str]) -> String {
    let parsed = serde_json::from_str::<Value>(body).ok();
    let raw_msg = parsed
        .as_ref()
        .and_then(|v| {
            first_non_empty_str(&[
                v.get("error_description").and_then(Value::as_str),
                v.get("detail").and_then(Value::as_str),
                v.pointer("/error/message").and_then(Value::as_str),
                v.get("error").and_then(Value::as_str),
            ])
        })
        .unwrap_or_else(|| body.trim().to_owned());
    let collapsed = raw_msg.split_whitespace().collect::<Vec<_>>().join(" ");
    let redacted = redact_secrets(&collapsed, secrets);
    let snippet = truncate_chars(&redacted, 200);
    if snippet.is_empty() {
        format!("ChatGPT sign-in failed (HTTP {})", status.as_u16())
    } else {
        format!("ChatGPT sign-in failed ({}): {snippet}", status.as_u16())
    }
}

fn parse_oauth_tokens(
    response: &Value,
    previous: Option<&StoredTokens>,
    now_secs: u64,
) -> Result<StoredTokens> {
    let id_token = response
        .get("id_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| previous.map(|p| p.id_token.clone()))
        .unwrap_or_default();
    let access_token = response
        .get("access_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| previous.map(|p| p.access_token.clone()))
        .context("The account returned no usable access token")?;
    let refresh_token = response
        .get("refresh_token")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| previous.map(|p| p.refresh_token.clone()))
        .unwrap_or_default();

    let claims = extract_jwt_claims(&id_token, &access_token);
    let expires_in_exp = response
        .get("expires_in")
        .and_then(Value::as_u64)
        .filter(|&secs| secs > 0)
        .map(|secs| now_secs.saturating_add(secs));
    let expires_at = claims.expires_at.or(expires_in_exp).unwrap_or(0);

    Ok(StoredTokens {
        id_token,
        access_token,
        refresh_token,
        account_id: claims
            .account_id
            .or_else(|| previous.and_then(|p| p.account_id.clone())),
        email: claims
            .email
            .or_else(|| previous.and_then(|p| p.email.clone())),
        plan: claims
            .plan
            .or_else(|| previous.and_then(|p| p.plan.clone())),
        expires_at,
    })
}

async fn exchange_authorization_code(
    config: &OAuthConfig,
    code: &str,
    redirect_uri: &str,
    code_verifier: &str,
) -> Result<StoredTokens> {
    let http = config.http_client()?;
    let secrets = [code, code_verifier];
    let body = encode_form(&[
        ("grant_type", "authorization_code"),
        ("code", code),
        ("redirect_uri", redirect_uri),
        ("client_id", OAUTH_CLIENT_ID),
        ("code_verifier", code_verifier),
    ]);
    let response = http
        .post(format!("{}/oauth/token", config.issuer))
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(body)
        .send()
        .await
        .map_err(|e| {
            anyhow!(
                "Exchanging sign-in code: {}",
                redact_secrets(&e.to_string(), &secrets)
            )
        })?;
    let status = response.status();
    let text = response.text().await.map_err(|e| {
        anyhow!(
            "Reading token response: {}",
            redact_secrets(&e.to_string(), &secrets)
        )
    })?;
    if !status.is_success() {
        bail!("{}", auth_error_message(status, &text, &secrets));
    }
    let parsed: Value = serde_json::from_str(&text)
        .map_err(|_| anyhow!("The account returned an unreadable sign-in response"))?;
    parse_oauth_tokens(&parsed, None, unix_now_secs())
}

async fn refresh_tokens(config: &OAuthConfig, previous: &StoredTokens) -> Result<StoredTokens> {
    ensure!(
        !previous.refresh_token.trim().is_empty(),
        "No refresh token available"
    );
    let http = config.http_client()?;
    let secrets = [
        previous.refresh_token.as_str(),
        previous.access_token.as_str(),
        previous.id_token.as_str(),
    ];
    let payload = json!({
        "client_id": OAUTH_CLIENT_ID,
        "grant_type": "refresh_token",
        "refresh_token": previous.refresh_token,
    });
    let response = http
        .post(format!("{}/oauth/token", config.issuer))
        .json(&payload)
        .send()
        .await
        .map_err(|e| {
            anyhow!(
                "Refreshing ChatGPT token: {}",
                redact_secrets(&e.to_string(), &secrets)
            )
        })?;
    let status = response.status();
    let text = response.text().await.map_err(|e| {
        anyhow!(
            "Reading refresh response: {}",
            redact_secrets(&e.to_string(), &secrets)
        )
    })?;
    if !status.is_success() {
        bail!("{}", auth_error_message(status, &text, &secrets));
    }
    let parsed: Value = serde_json::from_str(&text)
        .map_err(|_| anyhow!("The account returned an unreadable refresh response"))?;
    parse_oauth_tokens(&parsed, Some(previous), unix_now_secs())
}

#[derive(Clone)]
struct CallbackState {
    expected_state: String,
    tx: Arc<Mutex<Option<oneshot::Sender<Result<String>>>>>,
    shutdown: CancellationToken,
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

fn callback_html(title: &str, body: &str, ok: bool) -> Html<String> {
    let accent = if ok { "#0e7eeb" } else { "#d92d2d" };
    let title = html_escape(title);
    let body = html_escape(body);
    Html(format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title} — Freefall</title>
<style>
  body {{ font-family: system-ui, -apple-system, Segoe UI, sans-serif; background: #f8fafd; color: #141f32; display: flex; align-items: center; justify-content: center; min-height: 100vh; margin: 0; padding: 24px; }}
  .card {{ background: #fff; border: 1px solid #cbd6e5; border-radius: 14px; padding: 28px 32px; max-width: 420px; box-shadow: 0 8px 28px rgba(20, 31, 50, 0.08); text-align: center; }}
  .dot {{ width: 12px; height: 12px; border-radius: 999px; background: {accent}; display: inline-block; margin-bottom: 12px; }}
  h1 {{ font-size: 19px; margin: 0 0 8px; }}
  p {{ font-size: 14px; color: #586882; margin: 0; line-height: 1.5; }}
</style>
</head>
<body>
  <div class="card">
    <div class="dot"></div>
    <h1>{title}</h1>
    <p>{body}</p>
  </div>
</body>
</html>"#
    ))
}

async fn oauth_callback_handler(
    State(state): State<CallbackState>,
    Query(query): Query<CallbackQuery>,
) -> (StatusCode, Html<String>) {
    if let Some(err) = query
        .error
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let detail = query
            .error_description
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(err);
        if let Some(tx) = state.tx.lock().unwrap().take() {
            let _ = tx.send(Err(anyhow!("ChatGPT sign-in was declined: {detail}")));
        }
        state.shutdown.cancel();
        return (
            StatusCode::BAD_REQUEST,
            callback_html("Sign-in canceled", detail, false),
        );
    }

    if query.state.as_deref() != Some(state.expected_state.as_str()) {
        if let Some(tx) = state.tx.lock().unwrap().take() {
            let _ = tx.send(Err(anyhow!("OAuth state mismatch in sign-in callback")));
        }
        state.shutdown.cancel();
        return (
            StatusCode::BAD_REQUEST,
            callback_html(
                "Sign-in failed",
                "The sign-in state did not match. Return to Freefall and try again.",
                false,
            ),
        );
    }

    let Some(code) = query
        .code
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        if let Some(tx) = state.tx.lock().unwrap().take() {
            let _ = tx.send(Err(anyhow!(
                "Sign-in callback did not include an authorization code"
            )));
        }
        state.shutdown.cancel();
        return (
            StatusCode::BAD_REQUEST,
            callback_html(
                "Sign-in failed",
                "Missing authorization code. Return to Freefall and try again.",
                false,
            ),
        );
    };

    if let Some(tx) = state.tx.lock().unwrap().take() {
        let _ = tx.send(Ok(code.to_owned()));
    }
    state.shutdown.cancel();
    (
        StatusCode::OK,
        callback_html(
            "Signed in to Freefall",
            "You can close this tab and return to Freefall.",
            true,
        ),
    )
}

fn build_authorize_url(
    issuer: &str,
    redirect_uri: &str,
    pkce: &Pkce,
    state: &str,
) -> Result<String> {
    let mut url = Url::parse(&format!("{issuer}/oauth/authorize"))
        .context("Building OAuth authorization URL")?;
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", OAUTH_CLIENT_ID)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("scope", "openid profile email offline_access")
        .append_pair("code_challenge", &pkce.challenge)
        .append_pair("code_challenge_method", "S256")
        .append_pair("id_token_add_organizations", "true")
        .append_pair("codex_cli_simplified_flow", "true")
        .append_pair("originator", OAUTH_ORIGINATOR)
        .append_pair("state", state);
    Ok(url.into())
}

async fn sign_in_browser_with_listener<F>(
    config: &OAuthConfig,
    listener: TcpListener,
    open_browser: bool,
    cancel: CancellationToken,
    mut on_progress: F,
) -> Result<StoredTokens>
where
    F: FnMut(SignInProgress),
{
    let port = listener
        .local_addr()
        .context("Reading local OAuth callback port")?
        .port();
    let redirect_uri = format!("http://localhost:{port}{OAUTH_REDIRECT_PATH}");
    let pkce = Pkce::generate();
    let expected_state = random_state();
    let auth_url = build_authorize_url(&config.issuer, &redirect_uri, &pkce, &expected_state)?;

    let (code_tx, code_rx) = oneshot::channel::<Result<String>>();
    let server_shutdown = CancellationToken::new();
    let callback_state = CallbackState {
        expected_state,
        tx: Arc::new(Mutex::new(Some(code_tx))),
        shutdown: server_shutdown.clone(),
    };

    let app = Router::new()
        .route(OAUTH_REDIRECT_PATH, get(oauth_callback_handler))
        .with_state(callback_state);

    let shutdown_signal = server_shutdown.clone();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app)
            .with_graceful_shutdown(async move {
                shutdown_signal.cancelled().await;
            })
            .await;
    });

    on_progress(SignInProgress::BrowserPending {
        auth_url: auth_url.clone(),
    });
    if open_browser {
        let _ = open_browser_url(&auth_url);
    }

    let code_result = tokio::select! {
        biased;
        _ = cancel.cancelled() => Err(anyhow!("Sign-in canceled")),
        res = timeout(config.browser_timeout, code_rx) => match res {
            Ok(Ok(inner)) => inner,
            Ok(Err(_)) => Err(anyhow!("Sign-in callback listener closed unexpectedly")),
            Err(_) => Err(anyhow!("Sign-in timed out before the browser returned")),
        },
    };

    server_shutdown.cancel();
    let _ = timeout(Duration::from_secs(2), server).await;

    let code = code_result?;
    if cancel.is_cancelled() {
        bail!("Sign-in canceled");
    }

    on_progress(SignInProgress::Exchanging);
    let tokens = tokio::select! {
        biased;
        _ = cancel.cancelled() => bail!("Sign-in canceled"),
        res = exchange_authorization_code(config, &code, &redirect_uri, &pkce.verifier) => res?,
    };
    Ok(tokens)
}

#[derive(Clone, Debug)]
struct DeviceCodeChallenge {
    user_code: String,
    verification_url: String,
    device_auth_id: String,
    poll_interval: Duration,
}

async fn request_device_code(config: &OAuthConfig) -> Result<DeviceCodeChallenge> {
    let http = config.http_client()?;
    let response = http
        .post(format!(
            "{}/api/accounts/deviceauth/usercode",
            config.issuer
        ))
        .json(&json!({ "client_id": OAUTH_CLIENT_ID }))
        .send()
        .await
        .context("Contacting ChatGPT sign-in service")?;
    let status = response.status();
    let text = response
        .text()
        .await
        .context("Reading ChatGPT device-code response")?;
    if !status.is_success() {
        if status == reqwest::StatusCode::NOT_FOUND {
            bail!("This account cannot sign in by device code");
        }
        bail!("{}", auth_error_message(status, &text, &[]));
    }
    let parsed: Value = serde_json::from_str(&text)
        .map_err(|_| anyhow!("The account returned an unreadable sign-in response"))?;
    let user_code = parsed
        .get("user_code")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("The account returned no sign-in code")?
        .to_owned();
    let device_auth_id = parsed
        .get("device_auth_id")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .context("The account returned no device authorization ID")?
        .to_owned();
    let raw_interval = parsed
        .get("interval")
        .and_then(|v| {
            v.as_u64()
                .or_else(|| v.as_str().and_then(|s| s.trim().parse::<u64>().ok()))
        })
        .unwrap_or(5)
        .clamp(1, 60);
    let poll_interval = config
        .poll_override
        .unwrap_or_else(|| Duration::from_secs(raw_interval));
    Ok(DeviceCodeChallenge {
        user_code,
        verification_url: format!("{}/codex/device", config.issuer),
        device_auth_id,
        poll_interval,
    })
}

async fn sign_in_device_code_with<F>(
    config: &OAuthConfig,
    open_browser: bool,
    cancel: CancellationToken,
    mut on_progress: F,
) -> Result<StoredTokens>
where
    F: FnMut(SignInProgress),
{
    on_progress(SignInProgress::Starting);
    let challenge = tokio::select! {
        biased;
        _ = cancel.cancelled() => bail!("Sign-in canceled"),
        res = request_device_code(config) => res?,
    };

    on_progress(SignInProgress::DeviceCode {
        user_code: challenge.user_code.clone(),
        verification_url: challenge.verification_url.clone(),
    });
    if open_browser {
        let _ = open_browser_url(&challenge.verification_url);
    }

    let http = config.http_client()?;
    let poll_secs = challenge.poll_interval.as_secs().max(1);
    let attempts = (config.device_window_secs / poll_secs).max(1);
    let payload = json!({
        "device_auth_id": challenge.device_auth_id,
        "user_code": challenge.user_code,
    });
    let mut reached = false;
    let mut last_network_err: Option<String> = None;

    for _ in 0..attempts {
        if cancel.is_cancelled() {
            bail!("Sign-in canceled");
        }
        let poll = tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("Sign-in canceled"),
            res = http
                .post(format!("{}/api/accounts/deviceauth/token", config.issuer))
                .json(&payload)
                .send() => res,
        };
        match poll {
            Ok(response) => {
                reached = true;
                let status = response.status();
                let text = response.text().await.unwrap_or_default();
                if status == reqwest::StatusCode::FORBIDDEN
                    || status == reqwest::StatusCode::NOT_FOUND
                {
                    // Approval still pending.
                } else if !status.is_success() {
                    bail!("{}", auth_error_message(status, &text, &[]));
                } else {
                    let granted: Value = serde_json::from_str(&text)
                        .map_err(|_| anyhow!("Unreadable device-code approval response"))?;
                    let auth_code = granted
                        .get("authorization_code")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .context("Missing authorization_code in approval response")?;
                    let code_verifier = granted
                        .get("code_verifier")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .context("Missing code_verifier in approval response")?;
                    on_progress(SignInProgress::Exchanging);
                    let redirect_uri = format!("{}/deviceauth/callback", config.issuer);
                    let tokens = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => bail!("Sign-in canceled"),
                        res = exchange_authorization_code(
                            config,
                            auth_code,
                            &redirect_uri,
                            code_verifier,
                        ) => res?,
                    };
                    return Ok(tokens);
                }
            }
            Err(err) => {
                last_network_err = Some(err.to_string());
            }
        }
        tokio::select! {
            biased;
            _ = cancel.cancelled() => bail!("Sign-in canceled"),
            _ = tokio::time::sleep(challenge.poll_interval) => {}
        }
    }

    if !reached && let Some(err) = last_network_err {
        bail!("Could not reach ChatGPT sign-in service: {err}");
    }
    bail!("That sign-in code expired before it was approved")
}

async fn sign_in_with<F>(
    config: &OAuthConfig,
    (path, accounts): (&Path, &Accounts),
    method: SignInMethod,
    bind_port: u16,
    open_browser: bool,
    cancel: CancellationToken,
    mut on_progress: F,
) -> Result<AccountSummary>
where
    F: FnMut(SignInProgress),
{
    let completion = cancel.clone();
    let tokens = match method {
        SignInMethod::DeviceCode => {
            sign_in_device_code_with(config, open_browser, cancel, on_progress).await
        }
        SignInMethod::Browser => {
            on_progress(SignInProgress::Starting);
            let listener = TcpListener::bind((OAUTH_LOOPBACK_HOST, bind_port))
                .await
                .with_context(|| {
                    format!(
                        "Could not open local sign-in callback on {OAUTH_LOOPBACK_HOST}:{bind_port}; try device-code sign-in instead"
                    )
                })?;
            sign_in_browser_with_listener(config, listener, open_browser, cancel, on_progress).await
        }
        SignInMethod::Auto => {
            on_progress(SignInProgress::Starting);
            match TcpListener::bind((OAUTH_LOOPBACK_HOST, bind_port)).await {
                Ok(listener) => {
                    sign_in_browser_with_listener(
                        config,
                        listener,
                        open_browser,
                        cancel,
                        on_progress,
                    )
                    .await
                }
                Err(_) => sign_in_device_code_with(config, open_browser, cancel, on_progress).await,
            }
        }
    }?;
    ensure!(!completion.is_cancelled(), "Sign-in canceled");
    let profile = accounts.current.as_ref();
    let create = profile.is_some_and(|p| !accounts.profiles.contains(p));
    TokenSlot { path, profile }.save_login(&tokens, create)?;
    Ok(tokens.summary(
        AuthSource::FreefallAuth(path.to_path_buf()),
        unix_now_secs(),
        true,
    ))
}

/// Perform interactive native ChatGPT OAuth sign-in and store credentials in
/// Freefall's user-scoped auth file (mode `0600` on Unix).
pub async fn sign_in<F>(
    method: SignInMethod,
    cancel: CancellationToken,
    on_progress: F,
) -> Result<AccountSummary>
where
    F: FnMut(SignInProgress),
{
    sign_in_for(&Accounts::load(None, false)?, method, cancel, on_progress).await
}

pub(crate) async fn sign_in_for(
    accounts: &Accounts,
    method: SignInMethod,
    cancel: CancellationToken,
    on_progress: impl FnMut(SignInProgress),
) -> Result<AccountSummary> {
    let save_path = freefall_auth_path()
        .context("Could not determine user state directory for storing sign-in credentials")?;
    sign_in_with(
        &OAuthConfig::default(),
        (&save_path, accounts),
        method,
        OAUTH_LOOPBACK_PORT,
        true,
        cancel,
        on_progress,
    )
    .await
}

fn validate_browser_url(url: &str) -> Result<()> {
    ensure!(
        url.starts_with("https://") && !url.chars().any(char::is_control),
        "Refusing to open non-HTTPS sign-in URL"
    );
    Ok(())
}

/// Open an HTTPS sign-in URL in the user's default desktop browser.
pub fn open_browser_url(url: &str) -> Result<()> {
    validate_browser_url(url)?;

    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};

        let verb: Vec<u16> = OsStr::new("open").encode_wide().chain([0]).collect();
        let target: Vec<u16> = OsStr::new(url).encode_wide().chain([0]).collect();
        let result = unsafe {
            ShellExecuteW(
                std::ptr::null_mut(),
                verb.as_ptr(),
                target.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                SW_SHOWNORMAL,
            )
        };
        ensure!(
            result as isize > 32,
            "Windows could not open the default browser (ShellExecuteW code {})",
            result as isize
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("Starting xdg-open to open browser")?;
        Ok(())
    }

    #[cfg(all(unix, not(target_os = "linux")))]
    {
        std::process::Command::new("open")
            .arg(url)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .context("Starting open to launch browser")?;
        Ok(())
    }
}

async fn send_rpc(stdin: &mut ChildStdin, payload: &Value) -> Result<()> {
    stdin
        .write_all(format!("{payload}\n").as_bytes())
        .await
        .context("Writing JSON-RPC request to codex app-server")?;
    stdin
        .flush()
        .await
        .context("Flushing JSON-RPC request to codex app-server")
}

async fn read_rpc_response(
    lines: &mut Lines<BufReader<ChildStdout>>,
    expected_id: u64,
) -> Result<Value> {
    while let Some(line) = lines
        .next_line()
        .await
        .context("Reading JSON-RPC response from codex app-server")?
    {
        let trimmed = line.trim();
        if trimmed.is_empty() || !trimmed.starts_with('{') {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        if message.get("id").and_then(Value::as_u64) != Some(expected_id) {
            continue;
        }
        if let Some(err) = message.get("error").filter(|v| !v.is_null()) {
            let detail = err
                .get("message")
                .and_then(Value::as_str)
                .unwrap_or("unknown JSON-RPC error");
            bail!("codex app-server error: {detail}");
        }
        return message
            .get("result")
            .cloned()
            .context("codex app-server response missing result");
    }
    bail!("codex app-server closed stdout before responding")
}

fn first_non_empty_str(candidates: &[Option<&str>]) -> Option<String> {
    candidates
        .iter()
        .flatten()
        .map(|s| s.trim())
        .find(|s| !s.is_empty())
        .map(str::to_owned)
}

fn extract_app_server_credentials(
    result: &Value,
    server_codex_home: Option<&Path>,
    primary_path: Option<&Path>,
) -> Result<Credentials> {
    let access_token = first_non_empty_str(&[
        result
            .pointer("/tokens/access_token")
            .and_then(Value::as_str),
        result
            .pointer("/tokens/accessToken")
            .and_then(Value::as_str),
        result.get("accessToken").and_then(Value::as_str),
        result.get("access_token").and_then(Value::as_str),
        result
            .pointer("/account/accessToken")
            .and_then(Value::as_str),
        result
            .pointer("/account/access_token")
            .and_then(Value::as_str),
    ]);
    let account_id = first_non_empty_str(&[
        result.pointer("/tokens/account_id").and_then(Value::as_str),
        result.pointer("/tokens/accountId").and_then(Value::as_str),
        result.get("accountId").and_then(Value::as_str),
        result.get("account_id").and_then(Value::as_str),
        result.get("chatgptAccountId").and_then(Value::as_str),
        result.pointer("/account/accountId").and_then(Value::as_str),
        result
            .pointer("/account/account_id")
            .and_then(Value::as_str),
        result
            .pointer("/account/chatgptAccountId")
            .and_then(Value::as_str),
        result
            .pointer("/workspaceRouting/chatgptAccountId")
            .and_then(Value::as_str),
    ]);
    if let Some(token) = access_token {
        return Ok(Credentials::new(
            token,
            account_id,
            AuthSource::CodexAppServer,
        ));
    }

    if let Some(codex_home) = server_codex_home {
        let candidate = codex_home.join("auth.json");
        if (primary_path != Some(candidate.as_path()) || candidate.is_file())
            && let Ok(contents) = fs::read_to_string(&candidate)
        {
            return parse_auth_json(&contents, &candidate, AuthSource::CodexAppServer);
        }
    }

    match result.get("account") {
        None | Some(Value::Null) => bail!("no signed-in Codex account"),
        Some(account) => match account.get("type").and_then(Value::as_str) {
            Some("chatgpt") => bail!(
                "ChatGPT account is signed in via Codex, but no bearer token or auth.json was exposed"
            ),
            Some(kind) => bail!("Codex account type '{kind}' is not a ChatGPT login"),
            None => bail!("codex app-server did not return usable credentials"),
        },
    }
}

async fn app_server_exchange(
    stdin: &mut ChildStdin,
    lines: &mut Lines<BufReader<ChildStdout>>,
    primary_path: Option<&Path>,
) -> Result<Credentials> {
    let initialize = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "clientInfo": {
                "name": "freefall",
                "version": env!("CARGO_PKG_VERSION"),
            }
        }
    });
    send_rpc(stdin, &initialize).await?;
    let init_result = read_rpc_response(lines, 1).await?;
    let server_codex_home = init_result
        .get("codexHome")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .map(PathBuf::from);

    let initialized = json!({
        "jsonrpc": "2.0",
        "method": "initialized",
        "params": {}
    });
    send_rpc(stdin, &initialized).await?;

    let account_read = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "account/read",
        "params": {
            "refreshToken": false
        }
    });
    send_rpc(stdin, &account_read).await?;
    let account_result = read_rpc_response(lines, 2).await?;
    extract_app_server_credentials(&account_result, server_codex_home.as_deref(), primary_path)
}

async fn resolve_via_app_server(
    codex: &Path,
    primary_path: Option<&Path>,
    limit: Duration,
) -> Result<Credentials> {
    let mut cmd = Command::new(codex);
    cmd.args(["app-server", "--stdio"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    isolate_process_group(&mut cmd);
    let mut attempts = 0u8;
    let mut child = loop {
        match cmd.spawn() {
            Ok(child) => break child,
            Err(err) if err.kind() == std::io::ErrorKind::ExecutableFileBusy && attempts < 5 => {
                attempts += 1;
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(err) => {
                return Err(err).with_context(|| format!("Starting {}", codex.display()));
            }
        }
    };
    let mut stdin = child
        .stdin
        .take()
        .context("Missing codex app-server stdin")?;
    let stdout = child
        .stdout
        .take()
        .context("Missing codex app-server stdout")?;
    let mut lines = BufReader::new(stdout).lines();

    let outcome = timeout(
        limit,
        app_server_exchange(&mut stdin, &mut lines, primary_path),
    )
    .await;

    drop(stdin);
    drop(lines);
    let _ = child.kill().await;
    let _ = child.wait().await;

    match outcome {
        Ok(result) => result,
        Err(_) => bail!("timed out after {:.1}s", limit.as_secs_f64()),
    }
}

/// Run interactive native ChatGPT OAuth sign-in from the CLI and verify credentials.
pub async fn login() -> Result<()> {
    login_for(&Accounts::load(None, false)?).await
}

pub async fn login_for(accounts: &Accounts) -> Result<()> {
    println!("=== freefall Login ===");
    println!("Profile: {}", accounts.label());
    let cancel = CancellationToken::new();
    let cancel_signal = cancel.clone();
    let signal_task = tokio::spawn(async move {
        if crate::interrupt().await.is_ok() {
            cancel_signal.cancel();
        }
    });

    let summary = sign_in_for(
        accounts,
        SignInMethod::Auto,
        cancel,
        |progress| match progress {
            SignInProgress::Starting => {
                println!("Starting ChatGPT sign-in...");
            }
            SignInProgress::BrowserPending { auth_url } => {
                println!("Opened your browser to sign in with ChatGPT.");
                println!("If the browser did not open, visit:\n  {auth_url}");
                println!("Waiting for sign-in callback (Ctrl+C to cancel)...");
            }
            SignInProgress::DeviceCode {
                user_code,
                verification_url,
            } => {
                println!("Visit {verification_url} and enter this code:");
                println!("  {user_code}");
                println!("Waiting for approval (Ctrl+C to cancel)...");
            }
            SignInProgress::Exchanging => {
                println!("Completing sign-in...");
            }
        },
    )
    .await;

    signal_task.abort();
    let summary = summary?;

    println!("Verifying credentials...");
    let creds = resolve_for(accounts)
        .await
        .context("Sign-in succeeded, but freefall could not load credentials")?;
    println!("Login verified.");
    println!("  account     : {}", summary.display_label());
    println!("  auth source : {}", creds.source());
    if let Some(account_id) = creds.account_id() {
        println!("  account id  : {account_id}");
    }
    Ok(())
}

fn parse_yes_no_default_yes(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.is_empty() || trimmed.eq_ignore_ascii_case("y") || trimmed.eq_ignore_ascii_case("yes")
}

async fn read_prompt_line() -> Result<Option<String>> {
    // A blocking Tokio stdin read would hold runtime shutdown open on SIGINT.
    let (tx, rx) = oneshot::channel();
    std::thread::Builder::new()
        .name("auth-prompt".into())
        .spawn(move || {
            let mut line = String::new();
            let res = io::stdin().lock().read_line(&mut line).map(|n| (n, line));
            let _ = tx.send(res);
        })?;
    tokio::select! {
        biased;
        signal = crate::interrupt() => {
            signal?;
            bail!("Sign-in canceled");
        }
        res = rx => match res {
            Ok(Ok((0, _))) => Ok(None),
            Ok(Ok((_, line))) => Ok(Some(line)),
            Ok(Err(err)) => Err(err).context("Reading sign-in confirmation"),
            Err(_) => Ok(None),
        },
    }
}

async fn ensure_cli_auth_with<PromptFn, PromptFut, LoginFn, LoginFut>(
    env: &ResolveEnv,
    accounts: &Accounts,
    allow_prompt: bool,
    prompt_user: PromptFn,
    run_login: LoginFn,
) -> Result<()>
where
    PromptFn: FnOnce(&str, &str) -> PromptFut,
    PromptFut: std::future::Future<Output = Result<bool>>,
    LoginFn: FnOnce() -> LoginFut,
    LoginFut: std::future::Future<Output = Result<()>>,
{
    let err = match resolve_with(env).await {
        Ok(_) => return Ok(()),
        Err(err) => err,
    };

    // If FREEFALL_ACCESS_TOKEN is explicitly set for the Default profile,
    // signing in natively would still be overridden by the environment variable.
    if !allow_prompt || (env.profile.is_none() && env.access_token.is_some()) {
        return Err(err);
    }

    let (notice, prompt) = if let Some(profile) = &accounts.current {
        let msg = format!("{err:#}");
        let notice = if msg.starts_with(&format!("Account '{}' is signed out.", profile.name)) {
            format!("Account '{}' is not signed in.", profile.name)
        } else {
            msg
        };
        (
            notice,
            format!("Sign in to '{}' with ChatGPT now? [Y/n] ", profile.name),
        )
    } else {
        let msg = format!("{err:#}");
        let notice = if msg.starts_with("Not signed in to Freefall") {
            "Not signed in to Freefall (ChatGPT sign-in is built in — Codex CLI is not required)."
                .to_owned()
        } else {
            msg
        };
        (notice, "Sign in with ChatGPT now? [Y/n] ".to_owned())
    };

    if prompt_user(&notice, &prompt).await? {
        run_login().await
    } else {
        Err(err)
    }
}

/// Verify credentials before starting a CLI session. When `allow_prompt` is true
/// (interactive terminal), offer to run the built-in ChatGPT OAuth sign-in flow
/// immediately so users do not need the `codex` CLI or a separate setup step.
pub async fn ensure_cli_auth(accounts: &Accounts, allow_prompt: bool) -> Result<()> {
    let env = ResolveEnv::from_process(accounts);
    ensure_cli_auth_with(
        &env,
        accounts,
        allow_prompt,
        |notice, prompt| {
            let notice = notice.to_owned();
            let prompt = prompt.to_owned();
            async move {
                println!("{notice}");
                print!("{prompt}");
                let _ = io::stdout().flush();
                match read_prompt_line().await? {
                    Some(line) => Ok(parse_yes_no_default_yes(&line)),
                    None => Ok(false),
                }
            }
        },
        || login_for(accounts),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, routing::post};
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn write_fixture(path: &Path, content: &str) -> Result<()> {
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::write(path, content)?;
        Ok(())
    }

    #[cfg(unix)]
    fn write_executable_script(dir: &Path, name: &str, script: &str) -> Result<PathBuf> {
        let path = dir.join(name);
        fs::write(&path, script)?;
        let mut perms = fs::metadata(&path)?.permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&path, perms)?;
        Ok(path)
    }

    fn make_jwt(payload: &Value) -> String {
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256","typ":"JWT"}"#);
        let body = URL_SAFE_NO_PAD.encode(payload.to_string().as_bytes());
        format!("{header}.{body}.signature")
    }

    pub(super) fn base_env() -> ResolveEnv {
        ResolveEnv {
            profile: None,
            access_token: None,
            account_id: None,
            freefall_auth_path: None,
            codex_home: None,
            home: None,
            codex_bin: None,
            app_server_timeout: Duration::from_secs(1),
            oauth: OAuthConfig::default(),
            now_secs: Some(1_700_000_000),
        }
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_identifies_freefall_without_a_macos_build_number() -> Result<()> {
        let creds = Credentials::new("test-token", Some("test-account".into()), AuthSource::Env);
        let headers = creds.client_headers()?;
        assert_eq!(
            headers[header::USER_AGENT],
            format!(
                "Freefall/{} (linux) SkydiveEvents/1",
                env!("CARGO_PKG_VERSION")
            )
        );
        assert!(!headers.contains_key("oai-client-version"));
        assert!(headers[header::AUTHORIZATION].is_sensitive());
        assert_eq!(headers["chatgpt-account-id"], "test-account");
        Ok(())
    }

    #[tokio::test]
    async fn env_override_takes_priority_over_auth_json() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let auth_path = dir.path().join("auth.json");
        write_fixture(
            &auth_path,
            r#"{"tokens":{"access_token":"file-token","account_id":"file-acct"}}"#,
        )?;
        let ff_auth = dir.path().join("freefall-auth.json");
        save_stored_tokens(
            &ff_auth,
            &StoredTokens {
                id_token: String::new(),
                access_token: "freefall-stored-token".into(),
                refresh_token: String::new(),
                account_id: Some("acct-ff".into()),
                email: None,
                plan: None,
                expires_at: 0,
            },
        )?;

        let with_account = resolve_with(&ResolveEnv {
            access_token: Some("  env-secret-token  ".into()),
            account_id: Some(" env-acct-123 ".into()),
            freefall_auth_path: Some(ff_auth.clone()),
            codex_home: Some(dir.path().to_path_buf()),
            ..base_env()
        })
        .await?;
        assert_eq!(with_account.access_token(), "env-secret-token");
        assert_eq!(with_account.account_id(), Some("env-acct-123"));
        assert_eq!(with_account.source(), &AuthSource::Env);

        let without_account = resolve_with(&ResolveEnv {
            access_token: Some("env-only-token".into()),
            account_id: Some("   ".into()),
            freefall_auth_path: Some(ff_auth),
            codex_home: Some(dir.path().to_path_buf()),
            ..base_env()
        })
        .await?;
        assert_eq!(without_account.access_token(), "env-only-token");
        assert_eq!(without_account.account_id(), None);
        assert_eq!(without_account.source(), &AuthSource::Env);
        assert!(without_account.client().is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn empty_env_token_is_rejected_without_falling_back() -> Result<()> {
        let dir = tempfile::tempdir()?;
        write_fixture(
            &dir.path().join("auth.json"),
            r#"{"tokens":{"access_token":"file-token","account_id":"file-acct"}}"#,
        )?;

        let err = resolve_with(&ResolveEnv {
            access_token: Some("   ".into()),
            codex_home: Some(dir.path().to_path_buf()),
            ..base_env()
        })
        .await
        .unwrap_err();
        assert!(err.to_string().contains(ENV_ACCESS_TOKEN));
        Ok(())
    }

    #[tokio::test]
    async fn auth_json_resolution_prefers_codex_home_over_home() -> Result<()> {
        let codex_home = tempfile::tempdir()?;
        let home = tempfile::tempdir()?;
        let codex_auth = codex_home.path().join("auth.json");
        let home_auth = home.path().join(".codex").join("auth.json");
        write_fixture(
            &codex_auth,
            r#"{"tokens":{"access_token":"codex-home-tok","account_id":"acct-codex-home"}}"#,
        )?;
        write_fixture(
            &home_auth,
            r#"{"tokens":{"access_token":"home-tok","account_id":"acct-home"}}"#,
        )?;

        let from_codex_home = resolve_with(&ResolveEnv {
            codex_home: Some(codex_home.path().to_path_buf()),
            home: Some(home.path().to_path_buf()),
            ..base_env()
        })
        .await?;
        assert_eq!(from_codex_home.access_token(), "codex-home-tok");
        assert_eq!(from_codex_home.account_id(), Some("acct-codex-home"));
        assert_eq!(
            from_codex_home.source(),
            &AuthSource::AuthFile(codex_auth.clone())
        );

        let from_home = resolve_with(&ResolveEnv {
            home: Some(home.path().to_path_buf()),
            ..base_env()
        })
        .await?;
        assert_eq!(from_home.access_token(), "home-tok");
        assert_eq!(from_home.account_id(), Some("acct-home"));
        assert_eq!(from_home.source(), &AuthSource::AuthFile(home_auth));
        Ok(())
    }

    #[tokio::test]
    async fn malformed_or_incomplete_auth_json_errors_cleanly() -> Result<()> {
        for (name, payload) in [
            ("invalid json", "{not valid json"),
            ("missing tokens", r#"{"other": true}"#),
            ("missing account_id", r#"{"tokens":{"access_token":"abc"}}"#),
            (
                "empty access_token",
                r#"{"tokens":{"access_token":"   ","account_id":"acct"}}"#,
            ),
            (
                "empty account_id",
                r#"{"tokens":{"access_token":"tok","account_id":""}}"#,
            ),
        ] {
            let dir = tempfile::tempdir()?;
            write_fixture(&dir.path().join("auth.json"), payload)?;
            let err = resolve_with(&ResolveEnv {
                codex_home: Some(dir.path().to_path_buf()),
                ..base_env()
            })
            .await
            .unwrap_err();
            assert!(
                err.to_string().contains("auth.json")
                    || err.to_string().contains("Incomplete Codex account"),
                "{name}: unexpected error {err:#}"
            );
        }
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fallback_to_codex_app_server_parses_json_rpc_and_ignores_notifications() -> Result<()>
    {
        let dir = tempfile::tempdir()?;
        let script = write_executable_script(
            dir.path(),
            "codex",
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"id":1,"result":{"codexHome":"/nonexistent/codex"}}'
      printf '%s\n' '{"method":"remoteControl/status/changed","params":{"status":"disabled"}}'
      ;;
    *'"method":"account/read"'*)
      printf '%s\n' '{"id":2,"result":{"tokens":{"access_token":"rpc-secret-tok","account_id":"rpc-acct-42"}}}'
      exit 0
      ;;
  esac
done
"#,
        )?;

        let creds = resolve_with(&ResolveEnv {
            codex_home: Some(dir.path().join("missing-home")),
            codex_bin: Some(script),
            app_server_timeout: Duration::from_secs(3),
            ..base_env()
        })
        .await?;
        assert_eq!(creds.access_token(), "rpc-secret-tok");
        assert_eq!(creds.account_id(), Some("rpc-acct-42"));
        assert_eq!(creds.source(), &AuthSource::CodexAppServer);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fallback_to_codex_app_server_can_discover_auth_json_via_codex_home() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let alt_home = dir.path().join("alt-codex-home");
        write_fixture(
            &alt_home.join("auth.json"),
            r#"{"tokens":{"access_token":"discovered-tok","account_id":"discovered-acct"}}"#,
        )?;
        let script = write_executable_script(
            dir.path(),
            "codex",
            &format!(
                r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"id":1,"result":{{"codexHome":"{}"}}}}\n'
      ;;
    *'"method":"account/read"'*)
      printf '%s\n' '{{"id":2,"result":{{"account":{{"type":"chatgpt","email":"a@example.com","planType":"pro"}},"requiresOpenaiAuth":true}}}}'
      exit 0
      ;;
  esac
done
"#,
                alt_home.display()
            ),
        )?;

        let creds = resolve_with(&ResolveEnv {
            codex_home: Some(dir.path().join("missing-home")),
            codex_bin: Some(script),
            app_server_timeout: Duration::from_secs(3),
            ..base_env()
        })
        .await?;
        assert_eq!(creds.access_token(), "discovered-tok");
        assert_eq!(creds.account_id(), Some("discovered-acct"));
        assert_eq!(creds.source(), &AuthSource::CodexAppServer);
        Ok(())
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fallback_to_codex_app_server_times_out_and_tears_down_child() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let script = write_executable_script(dir.path(), "codex", "#!/bin/sh\nsleep 10\n")?;

        let started = std::time::Instant::now();
        let err = resolve_with(&ResolveEnv {
            codex_home: Some(dir.path().join("missing-home")),
            codex_bin: Some(script),
            app_server_timeout: Duration::from_millis(150),
            ..base_env()
        })
        .await
        .unwrap_err();
        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(err.to_string().contains("timed out"), "{err:#}");
        Ok(())
    }

    #[tokio::test]
    async fn missing_auth_and_codex_gives_actionable_hint() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let err = resolve_with(&ResolveEnv {
            codex_home: Some(dir.path().join("missing")),
            ..base_env()
        })
        .await
        .unwrap_err();
        let msg = err.to_string();
        assert!(msg.starts_with("Not signed in to Freefall."), "{msg}");
        assert!(msg.contains("Codex CLI is not required"), "{msg}");
        assert!(!msg.contains("Cannot open Codex auth.json"), "{msg}");
        assert!(msg.contains("freefall --login"), "{msg}");
        assert!(msg.contains("codex login"), "{msg}");
        assert!(msg.contains(ENV_ACCESS_TOKEN), "{msg}");
        Ok(())
    }

    #[test]
    fn credentials_redact_and_debug_hide_secrets_including_edge_cases() {
        let jwt = Credentials::new(
            "eyJhbGciOiJSUzI1NiJ9.super-secret-payload.sig",
            Some("acct_123".into()),
            AuthSource::Env,
        );
        let leaked = "Authorization: Bearer eyJhbGciOiJSUzI1NiJ9.super-secret-payload.sig (copy: eyJhbGciOiJSUzI1NiJ9.super-secret-payload.sig)";
        let redacted = jwt.redact(leaked);
        assert_eq!(
            redacted,
            "Authorization: Bearer <redacted> (copy: <redacted>)"
        );
        assert!(!redacted.contains(jwt.access_token()));

        let debug = format!("{jwt:?}");
        assert!(!debug.contains(jwt.access_token()));
        assert!(debug.contains("<redacted>"));

        let stored = StoredTokens {
            id_token: "id-secret-1".into(),
            access_token: "acc-secret-2".into(),
            refresh_token: "ref-secret-3".into(),
            account_id: Some("acct_123".into()),
            email: Some("alice@example.com".into()),
            plan: Some("pro".into()),
            expires_at: 2_000_000_000,
        };
        let stored_dbg = format!("{stored:?}");
        assert!(!stored_dbg.contains("id-secret-1"));
        assert!(!stored_dbg.contains("acc-secret-2"));
        assert!(!stored_dbg.contains("ref-secret-3"));
        assert!(stored_dbg.contains("alice@example.com"));

        // Empty and whitespace-only tokens must be a no-op (never corrupt input text).
        let empty = Credentials::new("", None, AuthSource::Env);
        assert_eq!(
            empty.redact("HTTP 401 Unauthorized"),
            "HTTP 401 Unauthorized"
        );
        let spaces = Credentials::new("   ", None, AuthSource::Env);
        assert_eq!(
            spaces.redact("HTTP 401 Unauthorized"),
            "HTTP 401 Unauthorized"
        );

        // Short and multi-byte UTF-8 tokens redact cleanly without panicking.
        let short = Credentials::new("tok", None, AuthSource::Env);
        assert_eq!(
            short.redact("Bearer tok failed"),
            "Bearer <redacted> failed"
        );
        let single = Credentials::new("x", None, AuthSource::Env);
        assert_eq!(single.redact("key=x"), "key=<redacted>");
        let utf8 = Credentials::new("秘密", None, AuthSource::Env);
        assert_eq!(utf8.redact("token=秘密!"), "token=<redacted>!");

        // Invalid header characters in token must not echo the token in client() errors.
        let invalid = Credentials::new("bad\nsecret-value", None, AuthSource::Env);
        let err = invalid.client().unwrap_err().to_string();
        assert!(!err.contains("secret-value"), "{err}");
    }

    #[test]
    fn jwt_claims_and_form_encoding_and_url_validation() -> Result<()> {
        let id_token = make_jwt(&json!({
            "email": "user@example.com",
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_jwt_1",
                "chatgpt_plan_type": "plus"
            }
        }));
        let access_token = make_jwt(&json!({
            "exp": 1_800_000_000u64,
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_jwt_1"
            }
        }));
        let claims = extract_jwt_claims(&id_token, &access_token);
        assert_eq!(claims.account_id.as_deref(), Some("acct_jwt_1"));
        assert_eq!(claims.email.as_deref(), Some("user@example.com"));
        assert_eq!(claims.plan.as_deref(), Some("plus"));
        assert_eq!(claims.expires_at, Some(1_800_000_000));

        let encoded = encode_form(&[
            ("grant_type", "authorization_code"),
            (
                "redirect_uri",
                "http://localhost:1455/auth/callback?a=1&b=2",
            ),
            ("code", "abc+def/="),
        ]);
        assert_eq!(
            encoded,
            "grant_type=authorization_code&redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fauth%2Fcallback%3Fa%3D1%26b%3D2&code=abc%2Bdef%2F%3D"
        );

        assert!(validate_browser_url("https://auth.openai.com/oauth/authorize?x=1").is_ok());
        assert!(validate_browser_url("http://example.com").is_err());
        assert!(validate_browser_url("javascript:alert(1)").is_err());
        assert!(validate_browser_url("https://auth.openai.com/\nfoo").is_err());

        let pkce = Pkce::generate();
        assert!((43..=128).contains(&pkce.verifier.len()));
        assert_eq!(
            pkce.challenge,
            URL_SAFE_NO_PAD.encode(Sha256::digest(pkce.verifier.as_bytes()))
        );
        Ok(())
    }

    #[test]
    fn stored_tokens_save_with_private_permissions_and_clear_cleanly() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("freefall").join("auth.json");
        let id_token = make_jwt(&json!({
            "email": "ada@example.com",
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_ada",
                "chatgpt_plan_type": "pro"
            }
        }));
        let access_token = make_jwt(&json!({ "exp": 1_900_000_000u64 }));
        save_stored_tokens(
            &path,
            &StoredTokens {
                id_token,
                access_token: access_token.clone(),
                refresh_token: "rt_secret".into(),
                account_id: None,
                email: None,
                plan: None,
                expires_at: 0,
            },
        )?;

        #[cfg(unix)]
        {
            assert_eq!(fs::metadata(&path)?.permissions().mode() & 0o777, 0o600);
            assert_eq!(
                fs::metadata(path.parent().unwrap())?.permissions().mode() & 0o777,
                0o700
            );
        }

        let loaded = load_stored_tokens(&path)?;
        assert_eq!(loaded.access_token, access_token);
        assert_eq!(loaded.account_id.as_deref(), Some("acct_ada"));
        assert_eq!(loaded.email.as_deref(), Some("ada@example.com"));
        assert_eq!(loaded.plan.as_deref(), Some("pro"));
        assert_eq!(loaded.expires_at, 1_900_000_000);

        assert!(clear_stored_tokens_at(&path)?);
        assert!(!path.exists());
        assert!(!clear_stored_tokens_at(&path)?);
        Ok(())
    }

    #[tokio::test]
    async fn browser_pkce_oauth_flow_exchanges_code_and_persists_credentials() -> Result<()> {
        let expected_code = "auth-code-9876";
        let id_token = make_jwt(&json!({
            "email": "browser@example.com",
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_browser",
                "chatgpt_plan_type": "pro"
            }
        }));
        let access_token = make_jwt(&json!({ "exp": 1_999_000_000u64 }));

        let captured_verifier = Arc::new(Mutex::new(None::<String>));
        let captured_clone = captured_verifier.clone();
        let id_clone = id_token.clone();
        let access_clone = access_token.clone();

        let mock_issuer = Router::new().route(
            "/oauth/token",
            post(move |body: String| {
                let captured = captured_clone.clone();
                let id_t = id_clone.clone();
                let acc_t = access_clone.clone();
                async move {
                    let parsed = Url::parse(&format!("http://localhost/?{body}")).unwrap();
                    let form: std::collections::HashMap<String, String> = parsed
                        .query_pairs()
                        .map(|(k, v)| (k.into_owned(), v.into_owned()))
                        .collect();
                    assert_eq!(
                        form.get("grant_type").map(String::as_str),
                        Some("authorization_code")
                    );
                    assert_eq!(form.get("code").map(String::as_str), Some(expected_code));
                    assert_eq!(
                        form.get("client_id").map(String::as_str),
                        Some(OAUTH_CLIENT_ID)
                    );
                    let redirect_uri = form.get("redirect_uri").unwrap();
                    assert!(redirect_uri.starts_with("http://localhost:"));
                    assert!(redirect_uri.ends_with(OAUTH_REDIRECT_PATH));
                    *captured.lock().unwrap() = form.get("code_verifier").cloned();
                    Json(json!({
                        "id_token": id_t,
                        "access_token": acc_t,
                        "refresh_token": "rt_browser_1",
                    }))
                }
            }),
        );

        let issuer_listener = TcpListener::bind("127.0.0.1:0").await?;
        let issuer_addr = issuer_listener.local_addr()?;
        let issuer_task = tokio::spawn(async move {
            let _ = axum::serve(issuer_listener, mock_issuer).await;
        });

        let dir = tempfile::tempdir()?;
        let auth_path = dir.path().join("freefall").join("auth.json");
        let config = OAuthConfig {
            issuer: format!("http://{issuer_addr}"),
            allow_http: true,
            browser_timeout: Duration::from_secs(5),
            device_window_secs: 5,
            poll_override: Some(Duration::from_millis(10)),
        };

        let (url_tx, url_rx) = oneshot::channel::<String>();
        let url_tx = Arc::new(Mutex::new(Some(url_tx)));
        let cancel = CancellationToken::new();

        let sign_in_task = {
            let config = config.clone();
            let auth_path = auth_path.clone();
            let url_tx = url_tx.clone();
            tokio::spawn(async move {
                sign_in_with(
                    &config,
                    (&auth_path, &Accounts::default()),
                    SignInMethod::Browser,
                    0,
                    false,
                    cancel,
                    move |progress| {
                        if let SignInProgress::BrowserPending { auth_url } = progress
                            && let Some(tx) = url_tx.lock().unwrap().take()
                        {
                            let _ = tx.send(auth_url);
                        }
                    },
                )
                .await
            })
        };

        let auth_url = timeout(Duration::from_secs(3), url_rx).await??;
        let parsed = Url::parse(&auth_url)?;
        let params: std::collections::HashMap<String, String> = parsed
            .query_pairs()
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        assert_eq!(
            params.get("client_id").map(String::as_str),
            Some(OAUTH_CLIENT_ID)
        );
        assert_eq!(
            params.get("code_challenge_method").map(String::as_str),
            Some("S256")
        );
        let redirect_uri = params.get("redirect_uri").unwrap();
        let state = params.get("state").unwrap();
        let challenge = params.get("code_challenge").unwrap().clone();

        // Simulate browser redirect back to loopback callback.
        let callback_url = format!("{redirect_uri}?code={expected_code}&state={state}");
        let resp = Client::new().get(&callback_url).send().await?;
        assert_eq!(resp.status(), reqwest::StatusCode::OK);
        assert!(resp.text().await?.contains("Signed in to Freefall"));

        let summary = sign_in_task.await??;
        issuer_task.abort();

        assert_eq!(summary.email.as_deref(), Some("browser@example.com"));
        assert_eq!(summary.plan.as_deref(), Some("pro"));
        assert_eq!(summary.account_id.as_deref(), Some("acct_browser"));
        assert!(summary.can_sign_out);
        assert_eq!(summary.display_label(), "ChatGPT Pro · browser@example.com");

        // Verify PKCE S256 challenge matched verifier sent to /oauth/token.
        let verifier = captured_verifier.lock().unwrap().clone().unwrap();
        assert_eq!(
            challenge,
            URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
        );

        // Verify resolve_with picks up stored Freefall credentials over Codex auth.json.
        let codex_dir = tempfile::tempdir()?;
        write_fixture(
            &codex_dir.path().join("auth.json"),
            r#"{"tokens":{"access_token":"codex-fallback","account_id":"acct-codex"}}"#,
        )?;
        let creds = resolve_with(&ResolveEnv {
            freefall_auth_path: Some(auth_path.clone()),
            codex_home: Some(codex_dir.path().to_path_buf()),
            oauth: config,
            ..base_env()
        })
        .await?;
        assert_eq!(creds.access_token(), access_token);
        assert_eq!(creds.source(), &AuthSource::FreefallAuth(auth_path.clone()));

        // After signing out of Freefall, Codex fallback takes over cleanly.
        assert!(clear_stored_tokens_at(&auth_path)?);
        let fallback = resolve_with(&ResolveEnv {
            freefall_auth_path: Some(auth_path),
            codex_home: Some(codex_dir.path().to_path_buf()),
            ..base_env()
        })
        .await?;
        assert_eq!(fallback.access_token(), "codex-fallback");
        Ok(())
    }

    #[tokio::test]
    async fn device_code_flow_polls_pending_and_exchanges_tokens() -> Result<()> {
        let polls = Arc::new(AtomicUsize::new(0));
        let polls_clone = polls.clone();
        let id_token = make_jwt(&json!({
            "email": "device@example.com",
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_device",
                "chatgpt_plan_type": "plus"
            }
        }));
        let access_token = make_jwt(&json!({ "exp": 1_999_000_000u64 }));
        let id_clone = id_token.clone();
        let access_clone = access_token.clone();

        let mock_issuer = Router::new()
            .route(
                "/api/accounts/deviceauth/usercode",
                post(|| async {
                    Json(json!({
                        "user_code": "WXYZ-1234",
                        "device_auth_id": "dev-id-1",
                        "interval": "1"
                    }))
                }),
            )
            .route(
                "/api/accounts/deviceauth/token",
                post(move || {
                    let polls = polls_clone.clone();
                    async move {
                        let n = polls.fetch_add(1, Ordering::SeqCst);
                        if n < 2 {
                            (StatusCode::NOT_FOUND, Json(json!({ "error": "pending" })))
                        } else {
                            (
                                StatusCode::OK,
                                Json(json!({
                                    "authorization_code": "dev-auth-code",
                                    "code_verifier": "dev-verifier-secret"
                                })),
                            )
                        }
                    }
                }),
            )
            .route(
                "/oauth/token",
                post(move || {
                    let id_t = id_clone.clone();
                    let acc_t = access_clone.clone();
                    async move {
                        Json(json!({
                            "id_token": id_t,
                            "access_token": acc_t,
                            "refresh_token": "rt_device_1"
                        }))
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, mock_issuer).await;
        });

        let dir = tempfile::tempdir()?;
        let auth_path = dir.path().join("freefall").join("auth.json");
        let config = OAuthConfig {
            issuer: format!("http://{addr}"),
            allow_http: true,
            browser_timeout: Duration::from_secs(5),
            device_window_secs: 10,
            poll_override: Some(Duration::from_millis(15)),
        };

        let accounts = Accounts::load_at(Some(&auth_path), Some("Studio"), true)?;
        assert!(!auth_path.exists());
        let seen_code = Arc::new(Mutex::new(None::<String>));
        let seen_code_cb = seen_code.clone();
        let summary = sign_in_with(
            &config,
            (&auth_path, &accounts),
            SignInMethod::DeviceCode,
            0,
            false,
            CancellationToken::new(),
            move |progress| {
                if let SignInProgress::DeviceCode { user_code, .. } = progress {
                    *seen_code_cb.lock().unwrap() = Some(user_code);
                }
            },
        )
        .await?;
        server.abort();

        assert_eq!(seen_code.lock().unwrap().as_deref(), Some("WXYZ-1234"));
        assert_eq!(polls.load(Ordering::SeqCst), 3);
        assert_eq!(summary.email.as_deref(), Some("device@example.com"));
        assert_eq!(summary.plan.as_deref(), Some("plus"));
        assert_eq!(summary.account_id.as_deref(), Some("acct_device"));
        let selected = Accounts::load_at(Some(&auth_path), Some("Studio"), false)?;
        assert_eq!(selected.current, accounts.current);
        assert!(
            Accounts::load_at(Some(&auth_path), None, false)?
                .current
                .is_none()
        );
        let status = inspect_status_with(&ResolveEnv {
            freefall_auth_path: Some(auth_path),
            profile: selected.current,
            access_token: Some("other-token".into()),
            ..base_env()
        })
        .await;
        assert_eq!(status.summary().unwrap().email, summary.email);
        assert_eq!(status.summary().unwrap().plan, summary.plan);
        Ok(())
    }

    #[tokio::test]
    async fn auto_sign_in_falls_back_to_device_code_when_callback_port_is_busy() -> Result<()> {
        let occupied = TcpListener::bind((OAUTH_LOOPBACK_HOST, 0)).await?;
        let busy_port = occupied.local_addr()?.port();

        let id_token = make_jwt(&json!({
            "email": "fallback@example.com",
            "https://api.openai.com/auth": { "chatgpt_account_id": "acct_fb" }
        }));
        let access_token = make_jwt(&json!({ "exp": 1_999_000_000u64 }));
        let id_clone = id_token.clone();
        let access_clone = access_token.clone();

        let mock_issuer = Router::new()
            .route(
                "/api/accounts/deviceauth/usercode",
                post(|| async {
                    Json(json!({
                        "user_code": "FALL-BACK",
                        "device_auth_id": "dev-fb",
                        "interval": 1
                    }))
                }),
            )
            .route(
                "/api/accounts/deviceauth/token",
                post(|| async {
                    Json(json!({
                        "authorization_code": "fb-code",
                        "code_verifier": "fb-verifier"
                    }))
                }),
            )
            .route(
                "/oauth/token",
                post(move || {
                    let id_t = id_clone.clone();
                    let acc_t = access_clone.clone();
                    async move {
                        Json(json!({
                            "id_token": id_t,
                            "access_token": acc_t,
                            "refresh_token": "rt_fb"
                        }))
                    }
                }),
            );

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, mock_issuer).await;
        });

        let dir = tempfile::tempdir()?;
        let auth_path = dir.path().join("freefall").join("auth.json");
        let config = OAuthConfig {
            issuer: format!("http://{addr}"),
            allow_http: true,
            browser_timeout: Duration::from_secs(5),
            device_window_secs: 10,
            poll_override: Some(Duration::from_millis(10)),
        };

        let saw_device = Arc::new(AtomicUsize::new(0));
        let saw_device_cb = saw_device.clone();
        let summary = sign_in_with(
            &config,
            (&auth_path, &Accounts::default()),
            SignInMethod::Auto,
            busy_port,
            false,
            CancellationToken::new(),
            move |progress| {
                if matches!(progress, SignInProgress::DeviceCode { .. }) {
                    saw_device_cb.fetch_add(1, Ordering::SeqCst);
                }
            },
        )
        .await?;
        server.abort();
        drop(occupied);

        assert_eq!(saw_device.load(Ordering::SeqCst), 1);
        assert_eq!(summary.email.as_deref(), Some("fallback@example.com"));
        Ok(())
    }

    #[tokio::test]
    async fn expired_freefall_token_refreshes_automatically_and_updates_disk() -> Result<()> {
        check_refresh(false).await?;
        check_refresh(true).await
    }

    async fn check_refresh(named: bool) -> Result<()> {
        let old_access = make_jwt(&json!({ "exp": 1_699_999_900u64 }));
        let new_access = make_jwt(&json!({ "exp": 1_800_000_000u64 }));
        let new_id = make_jwt(&json!({
            "email": "refreshed@example.com",
            "https://api.openai.com/auth": {
                "chatgpt_account_id": "acct_ref",
                "chatgpt_plan_type": "pro"
            }
        }));
        let new_access_clone = new_access.clone();
        let new_id_clone = new_id.clone();

        let mock_issuer = Router::new().route(
            "/oauth/token",
            post(move |Json(body): Json<Value>| {
                let acc = new_access_clone.clone();
                let id = new_id_clone.clone();
                async move {
                    assert_eq!(body["grant_type"], "refresh_token");
                    assert_eq!(body["refresh_token"], "rt_old");
                    Json(json!({
                        "id_token": id,
                        "access_token": acc,
                        "refresh_token": "rt_new"
                    }))
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server = tokio::spawn(async move {
            let _ = axum::serve(listener, mock_issuer).await;
        });

        let dir = tempfile::tempdir()?;
        let auth_path = dir.path().join("freefall").join("auth.json");
        let profile = if named {
            Accounts::default()
                .edit_at(&auth_path, AccountEdit::Add("Work".into()))?
                .current
        } else {
            None
        };
        let slot = TokenSlot {
            path: &auth_path,
            profile: profile.as_ref(),
        };
        slot.save_login(
            &StoredTokens {
                id_token: String::new(),
                access_token: old_access,
                refresh_token: "rt_old".into(),
                account_id: Some("acct_ref".into()),
                email: Some("old@example.com".into()),
                plan: None,
                expires_at: 1_699_999_900,
            },
            false,
        )?;

        let config = OAuthConfig {
            issuer: format!("http://{addr}"),
            allow_http: true,
            ..OAuthConfig::default()
        };

        // Passive status reports refreshable without contacting the network.
        let status = inspect_status_with(&ResolveEnv {
            profile: profile.clone(),
            freefall_auth_path: Some(auth_path.clone()),
            oauth: config.clone(),
            now_secs: Some(1_700_000_000),
            ..base_env()
        })
        .await;
        match status {
            AuthStatus::SignedIn(summary) => {
                assert!(summary.needs_refresh);
                assert!(!summary.expired);
                assert!(summary.can_sign_out);
            }
            other => panic!("expected SignedIn, got {other:?}"),
        }

        // Active resolve refreshes and writes the new tokens to disk.
        let creds = resolve_with(&ResolveEnv {
            profile: profile.clone(),
            freefall_auth_path: Some(auth_path.clone()),
            oauth: config,
            now_secs: Some(1_700_000_000),
            ..base_env()
        })
        .await?;
        server.abort();

        assert_eq!(creds.access_token(), new_access);
        let persisted = slot.load()?.unwrap();
        assert_eq!(persisted.refresh_token, "rt_new");
        assert_eq!(persisted.email.as_deref(), Some("refreshed@example.com"));
        assert_eq!(persisted.plan.as_deref(), Some("pro"));
        Ok(())
    }

    #[tokio::test]
    async fn browser_sign_in_rejects_state_mismatch_and_supports_cancellation() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let auth_path = dir.path().join("freefall").join("auth.json");
        let config = OAuthConfig {
            issuer: "http://127.0.0.1:9".into(),
            allow_http: true,
            browser_timeout: Duration::from_secs(5),
            ..OAuthConfig::default()
        };

        // 1. State mismatch fails cleanly.
        let (url_tx, url_rx) = oneshot::channel::<String>();
        let url_tx = Arc::new(Mutex::new(Some(url_tx)));
        let task = {
            let config = config.clone();
            let auth_path = auth_path.clone();
            tokio::spawn(async move {
                sign_in_with(
                    &config,
                    (&auth_path, &Accounts::default()),
                    SignInMethod::Browser,
                    0,
                    false,
                    CancellationToken::new(),
                    move |progress| {
                        if let SignInProgress::BrowserPending { auth_url } = progress
                            && let Some(tx) = url_tx.lock().unwrap().take()
                        {
                            let _ = tx.send(auth_url);
                        }
                    },
                )
                .await
            })
        };
        let auth_url = timeout(Duration::from_secs(2), url_rx).await??;
        let parsed = Url::parse(&auth_url)?;
        let redirect_uri = parsed
            .query_pairs()
            .find(|(k, _)| k == "redirect_uri")
            .unwrap()
            .1
            .into_owned();
        let resp = Client::new()
            .get(format!("{redirect_uri}?code=abc&state=wrong-state"))
            .send()
            .await?;
        assert_eq!(resp.status(), reqwest::StatusCode::BAD_REQUEST);
        let err = task.await?.unwrap_err();
        assert!(err.to_string().contains("state mismatch"), "{err:#}");

        // 2. Cancellation tears down the listener promptly.
        let cancel = CancellationToken::new();
        let cancel_bg = cancel.clone();
        let (started_tx, started_rx) = oneshot::channel::<()>();
        let started_tx = Arc::new(Mutex::new(Some(started_tx)));
        let task = tokio::spawn(async move {
            sign_in_with(
                &config,
                (&auth_path, &Accounts::default()),
                SignInMethod::Browser,
                0,
                false,
                cancel_bg,
                move |progress| {
                    if matches!(progress, SignInProgress::BrowserPending { .. })
                        && let Some(tx) = started_tx.lock().unwrap().take()
                    {
                        let _ = tx.send(());
                    }
                },
            )
            .await
        });
        timeout(Duration::from_secs(2), started_rx).await??;
        cancel.cancel();
        let err = timeout(Duration::from_secs(2), task).await??.unwrap_err();
        assert!(err.to_string().contains("canceled"), "{err:#}");
        Ok(())
    }

    #[tokio::test]
    async fn inspect_status_reports_env_freefall_codex_and_signed_out() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let missing_status = inspect_status_with(&ResolveEnv {
            freefall_auth_path: Some(dir.path().join("missing-ff.json")),
            codex_home: Some(dir.path().join("missing-codex")),
            ..base_env()
        })
        .await;
        assert!(missing_status.is_signed_out());

        // Codex auth.json
        let codex_dir = dir.path().join("codex");
        let id_token = make_jwt(&json!({
            "email": "codex@example.com",
            "https://api.openai.com/auth": { "chatgpt_plan_type": "team" }
        }));
        write_fixture(
            &codex_dir.join("auth.json"),
            &json!({
                "tokens": {
                    "id_token": id_token,
                    "access_token": "codex-tok",
                    "account_id": "acct-codex"
                }
            })
            .to_string(),
        )?;
        let codex_status = inspect_status_with(&ResolveEnv {
            freefall_auth_path: Some(dir.path().join("missing-ff.json")),
            codex_home: Some(codex_dir.clone()),
            ..base_env()
        })
        .await;
        match codex_status {
            AuthStatus::SignedIn(s) => {
                assert!(!s.can_sign_out);
                assert_eq!(s.email.as_deref(), Some("codex@example.com"));
                assert_eq!(s.plan.as_deref(), Some("team"));
                assert_eq!(s.display_label(), "ChatGPT Team · codex@example.com");
            }
            other => panic!("expected Codex SignedIn, got {other:?}"),
        }

        // Env token overrides everything
        let env_status = inspect_status_with(&ResolveEnv {
            access_token: Some("env-tok".into()),
            account_id: Some("acct-env".into()),
            codex_home: Some(codex_dir),
            ..base_env()
        })
        .await;
        match env_status {
            AuthStatus::SignedIn(s) => {
                assert_eq!(s.source, AuthSource::Env);
                assert!(!s.can_sign_out);
            }
            other => panic!("expected Env SignedIn, got {other:?}"),
        }
        Ok(())
    }

    #[test]
    fn parse_yes_no_default_yes_handles_common_inputs() {
        assert!(parse_yes_no_default_yes(""));
        assert!(parse_yes_no_default_yes("   \n"));
        assert!(parse_yes_no_default_yes("y"));
        assert!(parse_yes_no_default_yes("Y"));
        assert!(parse_yes_no_default_yes("yes"));
        assert!(parse_yes_no_default_yes(" YES \n"));
        assert!(!parse_yes_no_default_yes("n"));
        assert!(!parse_yes_no_default_yes("no"));
        assert!(!parse_yes_no_default_yes("maybe"));
    }

    #[tokio::test]
    async fn ensure_cli_auth_handles_signed_in_prompt_and_non_interactive_flows() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let accounts = Accounts::default();

        // Already signed in: neither prompt nor login should run.
        let signed_in_env = ResolveEnv {
            access_token: Some("valid-token".into()),
            ..base_env()
        };
        let prompted = Arc::new(AtomicUsize::new(0));
        let logged_in = Arc::new(AtomicUsize::new(0));
        let p = prompted.clone();
        let l = logged_in.clone();
        ensure_cli_auth_with(
            &signed_in_env,
            &accounts,
            true,
            move |_, _| async move {
                p.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            },
            move || async move {
                l.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .await?;
        assert_eq!(prompted.load(Ordering::SeqCst), 0);
        assert_eq!(logged_in.load(Ordering::SeqCst), 0);

        let signed_out_env = ResolveEnv {
            freefall_auth_path: Some(dir.path().join("missing-ff.json")),
            codex_home: Some(dir.path().join("missing-codex")),
            ..base_env()
        };

        // Non-interactive: fails fast without prompting.
        let p = prompted.clone();
        let l = logged_in.clone();
        let err = ensure_cli_auth_with(
            &signed_out_env,
            &accounts,
            false,
            move |_, _| async move {
                p.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            },
            move || async move {
                l.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("freefall --login"), "{err:#}");
        assert_eq!(prompted.load(Ordering::SeqCst), 0);
        assert_eq!(logged_in.load(Ordering::SeqCst), 0);

        // Interactive & accepted: prompts with clear notice and runs login.
        let p = prompted.clone();
        let l = logged_in.clone();
        ensure_cli_auth_with(
            &signed_out_env,
            &accounts,
            true,
            move |notice, prompt| {
                assert!(notice.contains("Codex CLI is not required"), "{notice}");
                assert!(prompt.contains("[Y/n]"), "{prompt}");
                async move {
                    p.fetch_add(1, Ordering::SeqCst);
                    Ok(true)
                }
            },
            move || async move {
                l.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .await?;
        assert_eq!(prompted.load(Ordering::SeqCst), 1);
        assert_eq!(logged_in.load(Ordering::SeqCst), 1);

        // Interactive & declined: does not run login and returns original error.
        let l = logged_in.clone();
        let err = ensure_cli_auth_with(
            &signed_out_env,
            &accounts,
            true,
            |_, _| async { Ok(false) },
            move || async move {
                l.fetch_add(1, Ordering::SeqCst);
                Ok(())
            },
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("Not signed in to Freefall"),
            "{err:#}"
        );
        assert_eq!(logged_in.load(Ordering::SeqCst), 1);

        // Empty FREEFALL_ACCESS_TOKEN set: fails directly without prompting.
        let empty_env = ResolveEnv {
            access_token: Some("   ".into()),
            ..base_env()
        };
        let p = prompted.clone();
        let err = ensure_cli_auth_with(
            &empty_env,
            &accounts,
            true,
            move |_, _| async move {
                p.fetch_add(1, Ordering::SeqCst);
                Ok(true)
            },
            || async { Ok(()) },
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains(ENV_ACCESS_TOKEN), "{err:#}");
        assert_eq!(prompted.load(Ordering::SeqCst), 1);

        Ok(())
    }
}
