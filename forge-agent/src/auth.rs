// SPDX-License-Identifier: Apache-2.0
use anyhow::{Context, Result};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// The command line for `cmd /c` that opens `url` in the default browser.
///
/// Quoted, so that `cmd` cannot read `&` in a query string as a command
/// separator. The empty `""` comes first because `start` reads a single quoted
/// argument as the new window's title — `start "<url>"` sets a title and opens
/// nothing.
///
/// Built here rather than inline so it can be tested on any platform. The
/// defect it exists for was invisible on the two platforms this is usually
/// developed on.
// Compiled on Windows, where it is used, and under `test` everywhere, so the
// behaviour stays checked on the platforms this is developed on.
#[cfg(any(target_os = "windows", test))]
fn windows_start_command_line(url: &str) -> String {
    // A literal quote would close the quoting and hand the rest to cmd. Every
    // URL this is called with is already percent-encoded, so one cannot appear,
    // but this function does not get to assume its callers stay that way.
    format!("/c start \"\" \"{}\"", url.replace('"', "%22"))
}

/// Best-effort launch of the user's default browser at `url`.
/// Errors are ignored: every OAuth caller also prints the URL to stderr
/// so the user can copy-paste manually if the auto-open fails.
fn open_browser(url: &str) {
    #[cfg(target_os = "macos")]
    let _ = std::process::Command::new("open").arg(url).spawn();

    #[cfg(target_os = "windows")]
    {
        // `raw_arg`, not `args`. Rust quotes arguments by the C runtime's
        // rules, which only add quotes around whitespace — and `cmd.exe` does
        // not follow those rules anyway, it re-parses the line itself. A
        // percent-encoded URL contains no spaces, so it arrived bare, and `&`
        // is cmd's command separator: the browser was handed everything up to
        // the first `&` and each remaining query parameter was run as its own
        // command. An OAuth URL lost its client_id, redirect_uri,
        // code_challenge and state that way, and the authorization server
        // answered, correctly, that parameters were missing.
        use std::os::windows::process::CommandExt as _;
        let _ = std::process::Command::new("cmd")
            .raw_arg(windows_start_command_line(url))
            .spawn();
    }

    // Linux, BSD, illumos, etc. — xdg-open is the freedesktop standard.
    #[cfg(all(unix, not(target_os = "macos")))]
    let _ = std::process::Command::new("xdg-open").arg(url).spawn();
}

// Anthropic subscription (Claude Pro/Max) OAuth login is intentionally NOT
// supported. Anthropic's Terms restrict subscription OAuth credentials to its
// own applications and prohibit routing requests through Pro/Max credentials in
// third-party tools, so Forge talks to Anthropic only via a user-supplied API
// key (the `x-api-key` path in src/api/client.rs). ChatGPT Codex subscription
// OAuth (below) remains supported.

// ChatGPT/Codex OAuth client id used by the public Codex CLI.
const CHATGPT_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const CHATGPT_ISSUER: &str = "https://auth.openai.com";
const CHATGPT_REDIRECT_PORT: u16 = 1455;
const CHATGPT_REDIRECT_PATH: &str = "/auth/callback";
const CHATGPT_SCOPES: &str =
    "openid profile email offline_access api.connectors.read api.connectors.invoke";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatGptTokens {
    pub id_token: String,
    pub access_token: String,
    pub refresh_token: String,
    #[serde(default)]
    pub api_key: Option<String>,
    pub account_id: Option<String>,
    pub plan_type: Option<String>,
    pub expires_at: Option<u64>,
    /// Same as OAuthTokens::rate_limited_until.
    #[serde(default)]
    pub rate_limited_until: u64,
}

/// A model discovered from the ChatGPT Codex subscription model cache.
pub struct ChatGptCodexModel {
    pub id: String,
    pub display_name: String,
    pub context_window: usize,
    pub max_output_tokens: u32,
}

impl ChatGptTokens {
    fn is_expired(&self) -> bool {
        let Some(expires_at) = self.expires_at else {
            return false;
        };
        let now = unix_now();
        now >= expires_at.saturating_sub(60)
    }
}

/// bastion: the ChatGPT token file's fixed name, relative to the cwd (the
/// BastionFS root in-OS) — there is no HOME in an empty environment. Staged
/// with `pushfile chatgpt_auth.json`.
#[cfg(feature = "bastion")]
pub const BASTION_CHATGPT_AUTH_FILE: &str = "chatgpt_auth.json";

pub fn chatgpt_auth_path() -> Result<PathBuf> {
    #[cfg(feature = "bastion")]
    return Ok(PathBuf::from(BASTION_CHATGPT_AUTH_FILE));
    #[allow(unreachable_code)]
    let home = dirs::home_dir().context("Could not find home directory")?;
    Ok(home.join(".config").join("forge").join("chatgpt_auth.json"))
}

pub fn load_chatgpt_tokens() -> Option<ChatGptTokens> {
    let path = chatgpt_auth_path().ok()?;
    let content = std::fs::read_to_string(&path).ok()?;
    let mut tokens: ChatGptTokens = serde_json::from_str(&content).ok()?;
    // Drop a key minted by an older build.
    //
    // Forge used to exchange the id_token for an `sk-` API key on login, on
    // refresh and on every token check, then prefer it over the OAuth token
    // for one request. Nothing needs it now, and a credential nobody asked
    // for should not sit on disk — so it is dropped on load and gone from the
    // file the next time anything saves.
    tokens.api_key = None;
    Some(tokens)
}

pub async fn fetch_chatgpt_codex_models() -> Vec<ChatGptCodexModel> {
    fetch_chatgpt_codex_models_with_provenance().await.0
}

/// Like `fetch_chatgpt_codex_models`, but also reports whether the result
/// came from a genuine live backend query (`true`) or one of the offline
/// fallbacks (`false`). That distinction matters for anything that wants to
/// treat "not in this list" as "no longer offered" (e.g. pruning retired
/// models out of config.toml) — doing that off a fallback result would wipe
/// out perfectly valid entries just because the network call failed or was
/// rate-limited, not because the model is actually gone.
pub async fn fetch_chatgpt_codex_models_with_provenance() -> (Vec<ChatGptCodexModel>, bool) {
    fetch_chatgpt_codex_models_inner(true).await
}

/// The same catalog without going to the network.
///
/// For a session whose endpoint is not Codex. The list is still wanted — it
/// is what `/model` offers to switch *to* — but wanting a menu is not a
/// reason to send somebody's OAuth token anywhere. Whatever is on disk is
/// good enough to name a model, and the live call happens if and when they
/// actually switch.
pub async fn fetch_chatgpt_codex_models_cached() -> (Vec<ChatGptCodexModel>, bool) {
    fetch_chatgpt_codex_models_inner(false).await
}

async fn fetch_chatgpt_codex_models_inner(allow_network: bool) -> (Vec<ChatGptCodexModel>, bool) {
    // 1) Live backend query using the user's ChatGPT OAuth token. This is
    //    the source of truth — the codex CLI's local cache seeds from this
    //    same endpoint. We don't need the CLI installed; we just need the
    //    `client_version` query parameter the backend requires.
    if allow_network {
        if let Some(models) = fetch_chatgpt_codex_models_from_backend().await {
            return (models, true);
        }
    }

    // 2) Local Codex CLI cache, if the user happens to have it installed
    //    AND the network call above failed (offline, rate-limited, etc.).
    if let Some(models) = fetch_chatgpt_codex_models_from_cli().await {
        return (models, false);
    }
    let cached = fetch_chatgpt_codex_models_from_cache();
    if !cached.is_empty() {
        return (cached, false);
    }

    // 3) Last-ditch hardcoded fallback. Better than letting "default" reach
    //    the API and getting a 400. The agent's model picker can flip to
    //    something more current if these slugs eventually retire.
    (
        vec![
            ChatGptCodexModel {
                id: "gpt-5-codex".to_string(),
                display_name: "GPT-5 Codex".to_string(),
                context_window: 272_000,
                max_output_tokens: 16_384,
            },
            ChatGptCodexModel {
                id: "gpt-5".to_string(),
                display_name: "GPT-5".to_string(),
                context_window: 272_000,
                max_output_tokens: 16_384,
            },
        ],
        false,
    )
}

async fn fetch_chatgpt_codex_models_from_cli() -> Option<Vec<ChatGptCodexModel>> {
    // bastion: the codex CLI is not staged. Model discovery must not spawn tools.
    #[cfg(feature = "bastion")]
    return None;
    #[allow(unreachable_code)]
    let output = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        tokio::process::Command::new("codex")
            .args(["debug", "models"])
            .output(),
    )
    .await
    .ok()?
    .ok()?;

    if !output.status.success() {
        return None;
    }

    parse_chatgpt_codex_models(&output.stdout)
}

/// Resolve the `client_version` to send to the Codex backend. OpenAI's
/// model-catalog endpoint requires this query parameter and rejects
/// outdated values. Forge keeps it current automatically — no codex CLI
/// install or manual intervention required.
///
/// Resolution order (first hit wins):
///   1. Forge's own cache at `~/.config/forge/codex_client_version.json`
///      if the cached value is less than 7 days old.
///   2. Live query to `api.github.com/repos/openai/codex/releases/latest`
///      (no auth required, 60 req/hr rate limit is comfortable). Result
///      is written to the cache.
///   3. Stale cache, if the GitHub query failed (offline, rate-limited).
///   4. The codex CLI's own `~/.codex/models_cache.json` if it happens
///      to be present — bonus safety net for users who have the CLI.
///   5. Hardcoded baseline `0.140.0`.
async fn detect_codex_client_version() -> String {
    // Primary path: shared resolver (forge cache → GitHub → stale cache → fallback)
    let v = resolve_client_version("openai/codex", "codex_client_version.json", "0.140.0").await;
    // Bonus: if forge cache is missing AND GitHub failed AND we're falling back,
    // peek at the codex CLI's own cache if the user happens to have it installed.
    // We only bother when v matches the hardcoded fallback, since otherwise
    // we already have something fresher.
    if v == "0.140.0" {
        if let Some(home) = home_dir() {
            let path = home.join(".codex").join("models_cache.json");
            if let Ok(content) = std::fs::read_to_string(path) {
                if let Ok(json) = serde_json::from_str::<serde_json::Value>(&content) {
                    if let Some(s) = json.get("client_version").and_then(|v| v.as_str()) {
                        return s.to_string();
                    }
                }
            }
        }
    }
    v
}

#[derive(Serialize, Deserialize)]
struct ClientVersionCache {
    version: String,
    fetched_at: u64,
}

impl ClientVersionCache {
    fn is_stale(&self, max_age_secs: u64) -> bool {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        now.saturating_sub(self.fetched_at) > max_age_secs
    }
}

/// The home directory, for the caches that live under it. None under
/// `bastion`: there is no HOME in-OS, and musl's fallback would go reading
/// `etc/passwd` to find one. Everything that calls this already treats None
/// as "no cache".
fn home_dir() -> Option<PathBuf> {
    #[cfg(feature = "bastion")]
    return None;
    #[allow(unreachable_code)]
    dirs::home_dir()
}

fn client_version_cache_path(filename: &str) -> Option<PathBuf> {
    let home = home_dir()?;
    Some(home.join(".config").join("forge").join(filename))
}

fn read_version_cache(filename: &str) -> Option<ClientVersionCache> {
    let path = client_version_cache_path(filename)?;
    let content = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&content).ok()
}

fn write_version_cache(filename: &str, version: &str) -> std::io::Result<()> {
    let path = client_version_cache_path(filename)
        .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::Other, "no home dir"))?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let fetched_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let cache = ClientVersionCache {
        version: version.to_string(),
        fetched_at,
    };
    let content = serde_json::to_string_pretty(&cache)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
    std::fs::write(&path, content)
}

/// Query GitHub's "latest release" endpoint for a public repo. Returns the
/// version string (stripped of `rust-` and leading `v` prefixes) or None on
/// failure.
async fn fetch_latest_github_release(repo: &str) -> Option<String> {
    // bastion: the version probe is a second TLS session over a
    // single-connection network backend, for a notice nobody in-OS can act on.
    #[cfg(feature = "bastion")]
    return {
        let _ = repo;
        None
    };
    #[allow(unreachable_code)]
    let client = crate::http_client_builder()
        .timeout(std::time::Duration::from_secs(8))
        .build()
        .ok()?;
    let url = format!("https://api.github.com/repos/{}/releases/latest", repo);
    let resp = client
        .get(&url)
        .header("accept", "application/vnd.github+json")
        .header("user-agent", "forge-agent")
        .send()
        .await
        .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let body: serde_json::Value = resp.json().await.ok()?;
    // `name` is usually cleaned ("0.141.0"); `tag_name` may be prefixed
    // ("rust-v0.141.0" / "v2.1.181"). Prefer the cleaner of the two.
    let clean = |s: &str| -> String {
        s.trim()
            .trim_start_matches("rust-")
            .trim_start_matches('v')
            .to_string()
    };
    if let Some(name) = body.get("name").and_then(|v| v.as_str()) {
        let c = clean(name);
        if !c.is_empty() && c.chars().next().map_or(false, |c| c.is_ascii_digit()) {
            return Some(c);
        }
    }
    if let Some(tag) = body.get("tag_name").and_then(|v| v.as_str()) {
        let c = clean(tag);
        if !c.is_empty() {
            return Some(c);
        }
    }
    None
}

/// Generic "resolve current client version" helper for any GitHub-published
/// CLI we're impersonating. Used by both Codex and Claude detection.
///
/// Set `FORGE_NO_AUTO_VERSION_CHECK=1` in the environment to skip the GitHub
/// API call entirely. Cached values are still used; the fallback applies if
/// the cache is empty. Useful for airgapped environments or anyone auditing
/// outgoing network traffic.
/// Whether the weekly GitHub poll is allowed to happen.
///
/// `offline_mode` lives in `AppConfig`, which this module cannot see — so it is
/// mirrored here at startup. Without that, a user who ticked offline mode on a
/// ChatGPT Codex endpoint still reached api.github.com, which is precisely what
/// they asked not to happen, and the config field's own documentation said it
/// would not.
static OFFLINE_MODE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Called at startup, and again when the setting is toggled mid-session.
pub fn set_offline_mode(on: bool) {
    OFFLINE_MODE.store(on, std::sync::atomic::Ordering::Relaxed);
}

fn version_self_check_disabled() -> bool {
    std::env::var("FORGE_NO_AUTO_VERSION_CHECK").is_ok()
        || OFFLINE_MODE.load(std::sync::atomic::Ordering::Relaxed)
}

async fn resolve_client_version(repo: &str, cache_file: &str, fallback: &str) -> String {
    const CACHE_MAX_AGE_SECS: u64 = 7 * 24 * 60 * 60;
    let auto_check_disabled = version_self_check_disabled();

    if let Some(cached) = read_version_cache(cache_file) {
        // When auto-check is disabled, accept the cache regardless of age.
        if auto_check_disabled || !cached.is_stale(CACHE_MAX_AGE_SECS) {
            return cached.version;
        }
    }

    if !auto_check_disabled {
        if let Some(latest) = fetch_latest_github_release(repo).await {
            let _ = write_version_cache(cache_file, &latest);
            return latest;
        }
    }

    if let Some(cached) = read_version_cache(cache_file) {
        return cached.version;
    }
    fallback.to_string()
}

/// Describes a credential without disclosing it: enough to tell a JWT from an
/// `sk-` key, and one token from another across two runs, not enough to use.
/// The prefix is no longer than the one providers already echo back in their
/// own error bodies.
/// Opt-in tracing for credential selection. Off by default: the shape of a
/// token is not a secret, but it is noise nobody needs until something is
/// wrong.
pub(crate) fn auth_debug() -> bool {
    std::env::var("FORGE_AUTH_DEBUG").is_ok()
}

pub(crate) fn credential_shape(token: &str) -> String {
    if token.is_empty() {
        return "empty".to_string();
    }
    let kind = if token.split('.').count() == 3 && token.starts_with("ey") {
        "OAuth JWT"
    } else if token.starts_with("sk-") {
        "sk- API key"
    } else if token.starts_with("xai-") {
        "xAI key"
    } else {
        "opaque string"
    };
    let head: String = token.chars().take(6).collect();
    format!("{kind}, {} chars, starts {head}\u{2026}", token.len())
}

fn fetch_chatgpt_codex_models_from_cache() -> Vec<ChatGptCodexModel> {
    let Some(home) = home_dir() else {
        return vec![];
    };
    let path = home.join(".codex").join("models_cache.json");
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(_) => return vec![],
    };
    parse_chatgpt_codex_models(content.as_bytes()).unwrap_or_default()
}

/// Query the ChatGPT Codex backend's model catalog directly using the user's
/// OAuth tokens. The official codex CLI seeds its local cache from this same
/// endpoint, but Forge users typically don't have that CLI installed.
///
/// Forge identifies itself as Forge. It used to send `codex_cli_rs` as both
/// User-Agent and originator — presenting to OpenAI as OpenAI's own client —
/// on the assumption that the backend required it. It does not: the same
/// request with an honest User-Agent and no originator returns 200 from both
/// this endpoint and `/responses`, measured against a live account. So the
/// spoofing bought nothing and cost the one thing worth keeping, which is
/// that a service can tell who is calling it.
///
/// The OAuth authorize URL still carries OpenAI's published Codex client id
/// and `originator`, because that is how the "Sign in with ChatGPT" flow is
/// invoked at all. Using a published public client to start the flow it was
/// published for is a different act from claiming to be that client on every
/// later request.
/// How Forge identifies itself to a model provider.
///
/// `forge-search` is the crawler and says so; this is the agent talking to an
/// API, so it carries its own name. Both point at the same page, so an
/// operator who wants to know what is calling them has somewhere to go.
const API_USER_AGENT: &str = concat!(
    "forge-agent/",
    env!("CARGO_PKG_VERSION"),
    " (+https://vulkgryph.com/projects/forge/)"
);

async fn fetch_chatgpt_codex_models_from_backend() -> Option<Vec<ChatGptCodexModel>> {
    let tokens = load_chatgpt_tokens()?;
    // The OAuth token, like every other request Forge makes to this backend.
    //
    // This used to prefer a minted `sk-` key and fall back to the token. The
    // preference was the bug: nobody configures that key — Forge mints it from
    // the id_token — and the backend that accepts the OAuth token rejects it,
    // with "Incorrect API key provided: sk-svcacct…" naming a credential the
    // user never supplied and cannot find. It only broke when the mint
    // succeeded, which is why it came and went.
    let bearer = tokens.access_token.as_str();

    let http = crate::http_client_builder()
        .timeout(std::time::Duration::from_secs(8))
        .build()
        .ok()?;

    // The backend requires a `client_version` query parameter; missing it
    // returns 400 ("Field required: query.client_version"). OpenAI accepts
    // older versions for a long time but eventually drops support — so
    // we want this value to stay reasonably current.
    //
    // Strategy: if the user happens to have the official codex CLI
    // installed, read the version it last cached. That CLI auto-updates,
    // so forge auto-picks-up the latest accepted value for free. If
    // they don't have the CLI, fall back to a baseline pinned here that
    // we bump in releases as needed.
    let codex_client_version = detect_codex_client_version().await;

    // Try the most likely endpoints. /codex/models is the documented one; the
    // bare /models exists too but historically requires different params.
    // Take the first that returns a parseable list with at least one model.
    let urls = [
        format!(
            "https://chatgpt.com/backend-api/codex/models?client_version={}",
            codex_client_version
        ),
        format!(
            "https://chatgpt.com/backend-api/models?client_version={}",
            codex_client_version
        ),
    ];

    for url in urls {
        let Ok(resp) = http
            .get(&url)
            .bearer_auth(bearer)
            .header("accept", "application/json")
            .header("user-agent", API_USER_AGENT)
            .send()
            .await
        else {
            continue;
        };

        if !resp.status().is_success() {
            // Best-effort catalog fetch, so a failure is not fatal and falls
            // through to the cache. But swallowing it silently is how a bad
            // credential here stayed invisible: the catalog just looked empty.
            // An auth failure names itself now, and the shape of what was sent.
            let status = resp.status();
            if status.as_u16() == 401 || status.as_u16() == 403 || auth_debug() {
                eprintln!(
                    "forge: model catalog request failed ({status})\n\
                     \u{2514} {url}\n\
                     \u{2514} credential: {}, from chatgpt_auth.json",
                    credential_shape(bearer),
                );
            }
            continue;
        }
        let Ok(body) = resp.bytes().await else {
            continue;
        };
        if let Some(models) = parse_chatgpt_codex_models(&body) {
            if !models.is_empty() {
                return Some(models);
            }
        }
    }

    None
}

fn parse_chatgpt_codex_models(json_bytes: &[u8]) -> Option<Vec<ChatGptCodexModel>> {
    let json: serde_json::Value = match serde_json::from_slice(json_bytes) {
        Ok(json) => json,
        Err(_) => return None,
    };
    let models = match json.get("models").and_then(|v| v.as_array()) {
        Some(models) => models,
        None => return None,
    };

    // Known internal-use models that the Codex backend lists but that aren't
    // meant for general chat. `codex-auto-review` is the code-review sub-model
    // the codex CLI uses internally during reviews — it's not callable as a
    // regular chat target.
    //
    // Users who explicitly want them in the picker can set
    // `FORGE_SHOW_INTERNAL_MODELS=1` to bypass this filter.
    const INTERNAL_SLUGS: &[&str] = &["codex-auto-review"];
    let show_internal = std::env::var("FORGE_SHOW_INTERNAL_MODELS").is_ok();

    let mut discovered = Vec::new();
    for model in models {
        // ChatGPT marks some models as visibility: "hide" — these are usually
        // deprecated, internal, or otherwise hidden from the default ChatGPT
        // web UI, but they remain callable via the Codex API for users who
        // know the slug. Surface them in Forge's picker too EXCEPT for slugs
        // we know are internal sub-models (see INTERNAL_SLUGS above), unless
        // the user opted in via FORGE_SHOW_INTERNAL_MODELS.
        let _ = model.get("visibility");
        let Some(id) = model.get("slug").and_then(|v| v.as_str()) else {
            continue;
        };
        if !show_internal && INTERNAL_SLUGS.contains(&id) {
            continue;
        }
        let display_name = model
            .get("display_name")
            .and_then(|v| v.as_str())
            .unwrap_or(id)
            .to_string();
        let normal_context = model
            .get("context_window")
            .and_then(|v| v.as_u64())
            .unwrap_or(272_000);
        let max_context = model
            .get("max_context_window")
            .and_then(|v| v.as_u64())
            .unwrap_or(normal_context);
        let effective_percent = model
            .get("effective_context_window_percent")
            .and_then(|v| v.as_u64())
            .unwrap_or(100)
            .clamp(1, 100);
        let context_window = ((normal_context * effective_percent) / 100) as usize;
        let max_context_window = ((max_context * effective_percent) / 100) as usize;
        let max_output_tokens = model
            .get("max_output_tokens")
            .and_then(|v| v.as_u64())
            .unwrap_or(16_384) as u32;

        if !discovered.iter().any(|existing: &ChatGptCodexModel| {
            existing.id == id && existing.context_window == context_window
        }) {
            discovered.push(ChatGptCodexModel {
                id: id.to_string(),
                display_name: display_name.clone(),
                context_window,
                max_output_tokens,
            });
        }
        if max_context_window > context_window
            && !discovered.iter().any(|existing: &ChatGptCodexModel| {
                existing.id == id && existing.context_window == max_context_window
            })
        {
            discovered.push(ChatGptCodexModel {
                id: id.to_string(),
                display_name: format!("{} (max context)", display_name),
                context_window: max_context_window,
                max_output_tokens,
            });
        }
    }

    Some(discovered)
}

fn save_chatgpt_tokens(tokens: &ChatGptTokens) -> Result<()> {
    let path = chatgpt_auth_path()?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let content = serde_json::to_string_pretty(tokens)?;
    std::fs::write(&path, &content)?;
    restrict_to_owner(&path);
    Ok(())
}

/// Restrict a credentials file so only the current user can read or write it.
/// Unix: chmod 0o600. Windows: icacls to remove inherited ACEs and grant
/// access exclusively to the current user — the default per-user profile dir
/// ACL is usually fine, but profiles vary (junction-redirected home,
/// roaming, shared workstations), so we set it explicitly.
fn restrict_to_owner(path: &std::path::Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(windows)]
    {
        // icacls is shipped on every supported Windows version. We:
        //   /inheritance:r   — drop inherited ACEs (e.g. BUILTIN\Users)
        //   /grant:r "%USERNAME%":F — sole full-control entry for the owner
        // Failures are non-fatal: better to keep the file with default ACLs
        // than to abort the login flow if icacls is missing or fails.
        let user = std::env::var("USERNAME").unwrap_or_else(|_| "%USERNAME%".to_string());
        let _ = std::process::Command::new("icacls")
            .arg(path.as_os_str())
            .arg("/inheritance:r")
            .output();
        let _ = std::process::Command::new("icacls")
            .arg(path.as_os_str())
            .arg("/grant:r")
            .arg(format!("{}:F", user))
            .output();
    }
}

fn generate_pkce() -> (String, String) {
    let mut verifier_bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut verifier_bytes);
    let verifier = URL_SAFE_NO_PAD.encode(verifier_bytes);

    let mut hasher = Sha256::new();
    hasher.update(verifier.as_bytes());
    let hash = hasher.finalize();
    let challenge = URL_SAFE_NO_PAD.encode(hash);

    (verifier, challenge)
}

/// 256-bit random nonce for the OAuth `state` parameter (CSRF protection on
/// the redirect callback). Must be independent of the PKCE verifier.
fn generate_oauth_state() -> String {
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn unix_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

pub async fn get_valid_chatgpt_token(http: &reqwest::Client) -> Result<ChatGptTokens> {
    let mut tokens = load_chatgpt_tokens()
        .context("Not logged in to ChatGPT Codex. Run `/login --chatgpt` first.")?;

    if tokens.is_expired() {
        tokens = refresh_chatgpt_tokens(http, &tokens).await?;
        save_chatgpt_tokens(&tokens)?;
    }
    Ok(tokens)
}

pub async fn get_valid_chatgpt_token_force_refresh(
    http: &reqwest::Client,
) -> Result<ChatGptTokens> {
    let tokens = load_chatgpt_tokens()
        .context("Not logged in to ChatGPT Codex. Run `/login --chatgpt` first.")?;
    let refreshed = refresh_chatgpt_tokens(http, &tokens).await?;
    save_chatgpt_tokens(&refreshed)?;
    Ok(refreshed)
}

/// Default backoff applied to OAuth refresh attempts that hit 429 without a
/// `Retry-After` header. Anthropic's rate-limit window for this endpoint is
/// roughly 5 minutes in practice.
const DEFAULT_REFRESH_BACKOFF_SECS: u64 = 300;

/// Parse the `Retry-After` header (RFC 7231: seconds-as-integer OR HTTP-date)
/// into a number of seconds from now. Returns None if absent or unparseable;
/// the caller can apply a default backoff.
fn parse_retry_after(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    let value = headers.get("retry-after")?.to_str().ok()?;
    // Numeric form: "300"
    if let Ok(secs) = value.trim().parse::<u64>() {
        return Some(secs);
    }
    // HTTP-date form (e.g. "Wed, 21 Oct 2024 07:28:00 GMT") — best-effort,
    // not bothering with a full parser; just fall back to default.
    None
}

async fn refresh_chatgpt_tokens(
    http: &reqwest::Client,
    old_tokens: &ChatGptTokens,
) -> Result<ChatGptTokens> {
    let now = unix_now();
    if old_tokens.rate_limited_until > now {
        let secs = old_tokens.rate_limited_until - now;
        anyhow::bail!(
            "Refresh is rate-limited by the auth server. Wait ~{}s, or run forge --login-chatgpt to get fresh tokens.",
            secs
        );
    }

    let resp = http
        .post(format!("{}/oauth/token", CHATGPT_ISSUER))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!(
            "grant_type=refresh_token&client_id={}&refresh_token={}",
            urlencoding::encode(CHATGPT_CLIENT_ID),
            urlencoding::encode(&old_tokens.refresh_token),
        ))
        .send()
        .await
        .context("ChatGPT token refresh request failed")?;

    if !resp.status().is_success() {
        let status = resp.status();
        let headers = resp.headers().clone();
        let body = resp.text().await.unwrap_or_default();

        if status.as_u16() == 429 {
            let retry_after = parse_retry_after(&headers).unwrap_or(DEFAULT_REFRESH_BACKOFF_SECS);
            let until = now + retry_after;
            let mut t = old_tokens.clone();
            t.rate_limited_until = until;
            let _ = save_chatgpt_tokens(&t);
            anyhow::bail!(
                "Refresh rate-limited by the auth server (HTTP 429). Cooldown ~{}s. Wait, or run forge --login-chatgpt to get fresh tokens.",
                retry_after
            );
        }
        anyhow::bail!(parse_oauth_error_body(status.as_u16(), &body));
    }

    let tokens = parse_chatgpt_token_response(resp, Some(old_tokens)).await?;
    Ok(tokens)
}

/// Convert an OAuth error response body into a short, human-readable string.
/// Handles both the OpenAI-style `{"error": {"code": ..., "message": ...}}`
/// shape and the RFC 6749 flat `{"error": "...", "error_description": "..."}`
/// shape. Falls back to the raw body if it isn't recognizable JSON.
fn parse_oauth_error_body(status: u16, body: &str) -> String {
    if let Ok(value) = serde_json::from_str::<serde_json::Value>(body) {
        // OpenAI nested shape
        if let Some(err) = value.get("error").and_then(|e| e.as_object()) {
            let code = err.get("code").and_then(|v| v.as_str());
            let message = err.get("message").and_then(|v| v.as_str());
            if let (Some(c), Some(m)) = (code, message) {
                return format!("{} (code: {})", m, c);
            }
            if let Some(m) = message {
                return m.to_string();
            }
        }
        // RFC 6749 flat shape
        if let (Some(err), desc) = (
            value.get("error").and_then(|v| v.as_str()),
            value.get("error_description").and_then(|v| v.as_str()),
        ) {
            return match desc {
                Some(d) => format!("{} (code: {})", d, err),
                None => err.to_string(),
            };
        }
    }
    format!("HTTP {}: {}", status, body.trim())
}

async fn parse_chatgpt_token_response(
    resp: reqwest::Response,
    fallback: Option<&ChatGptTokens>,
) -> Result<ChatGptTokens> {
    let json: serde_json::Value = resp
        .json()
        .await
        .context("Failed to parse ChatGPT token response")?;

    let id_token = json["id_token"]
        .as_str()
        .or_else(|| fallback.map(|t| t.id_token.as_str()))
        .context("Missing id_token in ChatGPT token response")?
        .to_string();
    let access_token = json["access_token"]
        .as_str()
        .context("Missing access_token in ChatGPT token response")?
        .to_string();
    let refresh_token = json["refresh_token"]
        .as_str()
        .or_else(|| fallback.map(|t| t.refresh_token.as_str()))
        .context("Missing refresh_token in ChatGPT token response")?
        .to_string();

    let claims = jwt_auth_claims(&id_token);
    let account_id = claims
        .get("chatgpt_account_id")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .or_else(|| fallback.and_then(|t| t.account_id.clone()));
    let plan_type = claims
        .get("chatgpt_plan_type")
        .and_then(|v| v.as_str())
        .map(|s| s.to_ascii_lowercase())
        .or_else(|| fallback.and_then(|t| t.plan_type.clone()));
    let expires_at = jwt_exp(&access_token).or_else(|| jwt_exp(&id_token));

    Ok(ChatGptTokens {
        id_token,
        access_token,
        refresh_token,
        api_key: fallback.and_then(|t| t.api_key.clone()),
        account_id,
        plan_type,
        expires_at,
        // Fresh tokens → clear any prior rate-limit cooldown.
        rate_limited_until: 0,
    })
}

fn jwt_payload(jwt: &str) -> Option<serde_json::Value> {
    let mut parts = jwt.split('.');
    let _header = parts.next()?;
    let payload = parts.next()?;
    let _sig = parts.next()?;
    let bytes = URL_SAFE_NO_PAD.decode(payload).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn jwt_exp(jwt: &str) -> Option<u64> {
    jwt_payload(jwt)?.get("exp")?.as_u64()
}

fn jwt_auth_claims(jwt: &str) -> serde_json::Map<String, serde_json::Value> {
    jwt_payload(jwt)
        .and_then(|mut payload| {
            payload
                .get_mut("https://api.openai.com/auth")
                .and_then(|v| v.as_object_mut())
                .cloned()
        })
        .unwrap_or_default()
}

/// Run the ChatGPT/Codex OAuth login flow. This mirrors the public Codex CLI
/// browser flow and stores tokens in `~/.config/forge/chatgpt_auth.json`.
pub async fn login_chatgpt(interactive: bool) -> Result<()> {
    let (verifier, challenge) = generate_pkce();
    let state = generate_oauth_state();
    let redirect_uri = format!(
        "http://localhost:{}{}",
        CHATGPT_REDIRECT_PORT, CHATGPT_REDIRECT_PATH
    );

    let auth_url = format!(
        "{}/oauth/authorize?response_type=code&client_id={}&redirect_uri={}&scope={}&code_challenge={}&code_challenge_method=S256&id_token_add_organizations=true&codex_cli_simplified_flow=true&state={}&originator=codex_cli_rs",
        CHATGPT_ISSUER,
        urlencoding::encode(CHATGPT_CLIENT_ID),
        urlencoding::encode(&redirect_uri),
        urlencoding::encode(CHATGPT_SCOPES),
        urlencoding::encode(&challenge),
        urlencoding::encode(&state),
    );

    eprintln!("Opening browser for ChatGPT Codex authorization...");
    eprintln!("If the browser doesn't open, visit:\n\n  {}\n", auth_url);

    open_browser(&auth_url);

    let code = wait_for_callback_on(
        CHATGPT_REDIRECT_PORT,
        CHATGPT_REDIRECT_PATH,
        Some(&state),
        interactive,
    )
    .await?;

    let http = crate::http_client();
    let resp = http
        .post(format!("{}/oauth/token", CHATGPT_ISSUER))
        .header("content-type", "application/x-www-form-urlencoded")
        .body(format!(
            "grant_type=authorization_code&code={}&redirect_uri={}&client_id={}&code_verifier={}",
            urlencoding::encode(&code),
            urlencoding::encode(&redirect_uri),
            urlencoding::encode(CHATGPT_CLIENT_ID),
            urlencoding::encode(&verifier),
        ))
        .send()
        .await
        .context("ChatGPT token exchange request failed")?;

    if !resp.status().is_success() {
        let status = resp.status();
        let body = resp.text().await.unwrap_or_default();
        if body.contains("missing_codex_entitlement") {
            anyhow::bail!("ChatGPT login succeeded, but this account or workspace does not have Codex enabled.");
        }
        anyhow::bail!("ChatGPT token exchange failed ({}): {}", status, body);
    }

    let tokens = parse_chatgpt_token_response(resp, None).await?;
    save_chatgpt_tokens(&tokens)?;

    eprintln!("ChatGPT Codex login successful. Token saved to ~/.config/forge/chatgpt_auth.json");
    Ok(())
}

/// Wait for an OAuth authorization code via two parallel paths, whichever wins first:
///   1. The browser hits the localhost TCP listener (works on local machines and
///      when SSH port forwarding is set up).
///   2. The user pastes the code (or full callback URL) into stdin. This is the
///      fallback for remote machines without port forwarding, firewall-blocked
///      ports, airgapped hosts, OR when something else on the machine is already
///      using the OAuth callback port.
///
/// If the TCP bind fails (port already in use), we still proceed in paste-only
/// mode rather than aborting — the user can complete login by copying the
/// callback URL from their browser's "site can't be reached" page.
async fn wait_for_callback_on(
    port: u16,
    expected_path: &str,
    expected_state: Option<&str>,
    interactive: bool,
) -> Result<String> {
    let bind_result = TcpListener::bind(("127.0.0.1", port)).await;

    match bind_result {
        Ok(listener) => {
            eprintln!(
                "Waiting for browser callback on http://localhost:{}{} ...",
                port, expected_path
            );
            eprintln!();
            eprintln!("---");
            eprintln!(
                "If the redirect can't reach this machine (remote SSH without port forwarding,"
            );
            eprintln!("firewall, etc.), use the manual paste flow:");
            eprintln!();
            eprintln!("  1. Paste the URL ABOVE into your browser and approve the login.");
            eprintln!("  2. After approving, your browser will try to load");
            eprintln!(
                "       http://localhost:{}{}?code=...&state=...",
                port, expected_path
            );
            eprintln!("     and show \"site can't be reached\". THAT is the page you want.");
            eprintln!("  3. Copy the URL from your browser's address bar (the localhost one,");
            eprintln!("     NOT the auth.openai.com one) and paste it below.");
            eprintln!();
            eprintln!("Waiting for browser callback OR pasted URL:");
            eprintln!();

            let expected_state_owned = expected_state.map(str::to_string);
            let expected_path_owned = expected_path.to_string();

            tokio::select! {
                result = accept_oauth_callback(listener, expected_path_owned, expected_state_owned.clone()) => result,
                result = read_code_from_stdin(expected_state_owned) => result,
            }
        }
        Err(e) => {
            // Port is in use. The handling forks based on whether we have
            // exclusive access to stdin (`interactive=true`, the standalone
            // forge-agent --login path) or whether stdin is owned by the
            // headless JSON protocol reader (`interactive=false`, the
            // /login-in-TUI path).
            let holder = identify_port_holder(port);
            match holder {
                Some(ref h) => {
                    eprintln!();
                    eprintln!("Port {} is already in use ({}: {}).", port, e, h);
                    if let Some(suggestion) = suggestion_for_holder(h) {
                        eprintln!("  {}", suggestion);
                    }
                }
                None => {
                    eprintln!();
                    eprintln!("Port {} is already in use ({}).", port, e);
                    eprintln!("  To find the process holding it:");
                    if cfg!(target_os = "windows") {
                        eprintln!("    Get-NetTCPConnection -LocalPort {} -State Listen", port);
                    } else {
                        eprintln!("    lsof -nP -iTCP:{} -sTCP:LISTEN", port);
                    }
                }
            }
            eprintln!();

            if !interactive {
                // Inside the headless protocol session — stdin is owned by the
                // JSON message reader, so the paste fallback would hang
                // competing for input. Bail with a clear error instead.
                let cmd = "forge --login-chatgpt";
                anyhow::bail!(
                    "Port {} is busy and the manual paste flow isn't available from inside forge. \
                     Quit forge (/quit) and run `{}` from your shell — that path supports paste-the-URL \
                     and works even when the callback port is occupied.",
                    port,
                    cmd
                );
            }

            eprintln!("The automatic browser callback can't be received here, but you can");
            eprintln!("still complete login manually:");
            eprintln!();
            eprintln!("  1. Paste the URL ABOVE into your browser and approve the login.");
            eprintln!("  2. After approving, your browser will try to load");
            eprintln!(
                "       http://localhost:{}{}?code=...&state=...",
                port, expected_path
            );
            eprintln!("     and show \"site can't be reached\". That's expected.");
            eprintln!("  3. Copy the URL from your browser's address bar and paste it below.");
            eprintln!();

            let expected_state_owned = expected_state.map(str::to_string);
            read_code_from_stdin(expected_state_owned).await
        }
    }
}

/// Best-effort probe of what process is holding a TCP listener port. Returns
/// a short human-readable string like "PID 12345 (Code Helper)" or None if
/// the probe failed (lsof / netstat unavailable, etc.).
fn identify_port_holder(port: u16) -> Option<String> {
    #[cfg(unix)]
    {
        let output = std::process::Command::new("lsof")
            .args([
                "-nP",
                &format!("-iTCP:{}", port),
                "-sTCP:LISTEN",
                "-F",
                "pcn",
            ])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let mut pid: Option<String> = None;
        let mut command: Option<String> = None;
        for line in text.lines() {
            if let Some(rest) = line.strip_prefix('p') {
                pid = Some(rest.to_string());
            } else if let Some(rest) = line.strip_prefix('c') {
                command = Some(rest.to_string());
            }
        }
        let pid = pid?;
        // lsof escapes spaces in process names as \x20 — undo for readability.
        let cmd = command.map(|c| c.replace("\\x20", " "));
        Some(match cmd {
            Some(c) => format!("PID {} ({})", pid, c),
            None => format!("PID {}", pid),
        })
    }
    #[cfg(windows)]
    {
        // PowerShell one-liner: find the listener, look up the process name.
        let cmd = format!(
            "$c = Get-NetTCPConnection -LocalPort {} -State Listen -ErrorAction SilentlyContinue | Select-Object -First 1; if ($c) {{ $p = Get-Process -Id $c.OwningProcess -ErrorAction SilentlyContinue; if ($p) {{ \"PID $($p.Id) ($($p.ProcessName))\" }} else {{ \"PID $($c.OwningProcess)\" }} }}",
            port
        );
        let output = std::process::Command::new("powershell")
            .args(["-NoProfile", "-Command", &cmd])
            .output()
            .ok()?;
        if !output.status.success() {
            return None;
        }
        let text = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if text.is_empty() {
            None
        } else {
            Some(text)
        }
    }
}

/// If we recognize the conflicting process, suggest a specific resolution.
fn suggestion_for_holder(holder: &str) -> Option<&'static str> {
    let lower = holder.to_lowercase();
    if lower.contains("codex") {
        Some("Looks like the codex CLI is also running. Quit it for a one-click login, or use the manual flow below.")
    } else if lower.contains("code helper") || lower.contains("code\\x20h") {
        Some("VS Code is holding this port for one of its internal helpers. Quit VS Code for a one-click login, or just use the manual flow below — it's only a few extra clicks.")
    } else {
        None
    }
}

async fn accept_oauth_callback(
    listener: TcpListener,
    expected_path: String,
    expected_state: Option<String>,
) -> Result<String> {
    let (mut stream, _) = listener.accept().await?;

    let mut buf = vec![0u8; 8192];
    let n = stream.read(&mut buf).await?;
    let request = String::from_utf8_lossy(&buf[..n]);

    // Parse: "GET /callback?code=XXX&state=YYY HTTP/1.1"
    let request_path = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .context("OAuth callback was malformed")?;

    let (path, query) = request_path.split_once('?').unwrap_or((request_path, ""));
    if path != expected_path {
        anyhow::bail!(
            "OAuth callback path mismatch: expected {}, got {}",
            expected_path,
            path
        );
    }

    let code = extract_code_from_query(query, expected_state.as_deref())?;

    let html = "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\n\r\n\
        <html><body><h2>Login successful!</h2><p>You can close this window and return to forge.</p></body></html>";
    let _ = stream.write_all(html.as_bytes()).await;

    Ok(code)
}

/// Read either a bare authorization code or a full callback URL from stdin
/// and extract the code parameter from it.
async fn read_code_from_stdin(expected_state: Option<String>) -> Result<String> {
    use tokio::io::{AsyncBufReadExt, BufReader};

    #[cfg(not(feature = "bastion"))]
    let mut reader = BufReader::new(tokio::io::stdin());
    #[cfg(feature = "bastion")]
    let mut reader = BufReader::new(crate::bastion_io::stdin());
    let mut line = String::new();

    // Read lines until we get something usable. Empty lines (just Enter) are
    // ignored so the user can correct stray newlines without aborting.
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .await
            .context("Failed to read paste from stdin")?;
        if n == 0 {
            // EOF — stdin was closed without input. Let the TCP listener handle it.
            std::future::pending::<()>().await;
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        // If it looks like a full URL, pull the code out of the query string.
        if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
            let query = trimmed.split_once('?').map(|(_, q)| q).unwrap_or("");

            // Detect a common mistake: pasting the authorize URL (the one we
            // told the user to OPEN in their browser) instead of the callback
            // URL their browser ended up on after approving. The authorize URL
            // contains client_id and scope; the callback URL contains code.
            let is_authorize_url = query.contains("client_id=")
                || query.contains("response_type=")
                || trimmed.contains("/oauth/authorize")
                || trimmed.contains("auth.openai.com");
            let has_code = query.contains("code=");

            if is_authorize_url && !has_code {
                anyhow::bail!(
                    "That looks like the authorize URL (the one you were supposed to OPEN \
                     in your browser), not the callback URL.\n\n  \
                     After approving in your browser, your address bar will switch to \
                     something starting with `http://localhost:...?code=...&state=...`. \
                     That \"site can't be reached\" page IS the right one — copy its URL \
                     and paste THAT here.\n\n  \
                     Re-run forge --login-chatgpt to try again."
                );
            }

            return extract_code_from_query(query, expected_state.as_deref());
        }
        // Otherwise assume the user pasted just the code value.
        if let Some(expected) = expected_state.as_deref() {
            eprintln!(
                "(note: state was not validated — paste the full URL to verify state={})",
                expected
            );
        }
        return Ok(trimmed.to_string());
    }
}

fn extract_code_from_query(query: &str, expected_state: Option<&str>) -> Result<String> {
    let params: std::collections::HashMap<String, String> = query
        .split('&')
        .filter_map(|part| {
            let (k, v) = part.split_once('=')?;
            let key = urlencoding::decode(k).ok()?.into_owned();
            let value = urlencoding::decode(v).ok()?.into_owned();
            Some((key, value))
        })
        .collect();

    if let Some(err) = params.get("error") {
        let desc = params
            .get("error_description")
            .map(String::as_str)
            .unwrap_or("");
        anyhow::bail!("OAuth callback error: {} {}", err, desc);
    }

    if let Some(expected) = expected_state {
        let actual = params.get("state").map(String::as_str);
        if actual != Some(expected) {
            anyhow::bail!("OAuth callback state mismatch");
        }
    }

    params
        .get("code")
        .cloned()
        .context("OAuth callback did not contain a code parameter")
}

// ── xAI (Grok) model discovery ────────────────────────────────────────────
//
// Unlike ChatGPT Codex, xAI has no OAuth/login concept here — just whatever
// `api_key` the user put in `config.toml` for an `api.x.ai` endpoint. So
// there's no single "logged in" check; discovery runs per configured xAI
// endpoint, keyed by (base_url, api_key), in `main.rs`.

/// One model from xAI's live `/v1/models` catalog.
pub struct XaiModel {
    pub id: String,
    pub context_length: Option<usize>,
}

/// Query an xAI-compatible `/models` endpoint (OpenAI wire format) for the
/// models this API key currently has access to. Returns `None` on any
/// network/parse failure — callers should treat that as "couldn't refresh
/// right now" and leave existing config entries alone, not as "zero models".
pub async fn fetch_xai_models(base_url: &str, api_key: &str) -> Option<Vec<XaiModel>> {
    let client = crate::http_client();
    let url = format!("{}/models", base_url.trim_end_matches('/'));
    let resp = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        client.get(&url).bearer_auth(api_key).send(),
    )
    .await
    .ok()?
    .ok()?;
    if !resp.status().is_success() {
        return None;
    }
    let json: serde_json::Value = resp.json().await.ok()?;
    let data = json.get("data")?.as_array()?;

    let models = data
        .iter()
        .filter_map(|m| {
            let id = m.get("id")?.as_str()?.to_string();
            // Image/video generation models ("grok-imagine-*") aren't chat-
            // completions models — irrelevant to (and would error for) a
            // text/tool-calling coding agent.
            if id.contains("imagine") {
                return None;
            }
            let context_length = m
                .get("context_length")
                .and_then(|v| v.as_u64())
                .map(|v| v as usize);
            Some(XaiModel { id, context_length })
        })
        .collect();
    Some(models)
}

/// True if a hyphen-separated segment of a model id looks like a date-stamp
/// snapshot code (`0309` = MMDD, `20260309` = YYYYMMDD, etc.) rather than a
/// meaningful version number. This is the catch-all part: it doesn't know
/// any specific provider's date convention, it just relies on the one thing
/// that reliably tells them apart from real version numbers in these IDs —
/// version numbers here are written with a dot (`4.20`, `0.1`), while every
/// date-stamp convention we've seen (MMDD/YYMMDD/YYYYMMDD) is a bare run of
/// digits with no dot. A few widely-used snapshot lengths are enough to
/// catch both this xAI case and OpenAI's own `-MMDD`-style snapshot IDs,
/// without needing a per-provider list to keep updated.
fn looks_like_date_code(seg: &str) -> bool {
    matches!(seg.len(), 4 | 6 | 8) && seg.chars().all(|c| c.is_ascii_digit())
}

/// Turns an xAI model id into a readable display name: "grok-4.3" -> "Grok
/// 4.3", "grok-4.20-0309-reasoning" -> "Grok 4.20 Reasoning" (the "0309"
/// date-stamp segment is dropped — see `looks_like_date_code`). xAI's
/// `/models` response has no display-name field of its own to use instead.
pub fn xai_display_name(model_id: &str) -> String {
    model_id
        .split('-')
        .filter(|seg| !looks_like_date_code(seg))
        .map(|seg| {
            let mut chars = seg.chars();
            match chars.next() {
                Some(first) if first.is_alphabetic() => {
                    first.to_uppercase().collect::<String>() + chars.as_str()
                }
                _ => seg.to_string(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::windows_start_command_line;

    /// What a `cmd /c` line does when cmd re-parses it: `&` outside quotes
    /// separates commands. Written out so the test asserts the actual failure
    /// rather than the shape of the fix.
    fn cmd_would_split_into(line: &str) -> Vec<String> {
        let mut parts = vec![String::new()];
        let mut quoted = false;
        for c in line.chars() {
            match c {
                '"' => {
                    quoted = !quoted;
                    parts.last_mut().unwrap().push(c);
                }
                '&' if !quoted => parts.push(String::new()),
                _ => parts.last_mut().unwrap().push(c),
            }
        }
        parts
    }

    /// The reported bug: Codex login on Windows failed with a missing
    /// parameter. The URL reached `cmd` unquoted, so everything after the first
    /// `&` became a separate command and the browser got only `response_type`.
    #[test]
    fn an_oauth_url_reaches_the_browser_whole() {
        let url = "https://auth.openai.com/oauth/authorize?response_type=code\
&client_id=app_X&redirect_uri=http%3A%2F%2Flocalhost%3A1455%2Fcb\
&code_challenge=abc&code_challenge_method=S256&state=xyz";
        let line = windows_start_command_line(url);
        assert_eq!(
            cmd_would_split_into(&line).len(),
            1,
            "cmd would run this as several commands: {line}"
        );
        assert!(line.contains(url), "the URL was altered: {line}");
    }

    /// And the discriminating half: the same assertion against the old
    /// construction must fail, or it is testing nothing.
    #[test]
    fn the_unquoted_form_is_what_broke() {
        let url = "https://e.test/a?x=1&y=2&z=3";
        let broken = format!("/c start \"\" {url}");
        assert_eq!(
            cmd_would_split_into(&broken).len(),
            3,
            "the old form really did split, which is why login failed"
        );
        assert_eq!(cmd_would_split_into(&windows_start_command_line(url)).len(), 1);
    }

    /// `start` reads a single quoted argument as a window title, so the empty
    /// title has to come first or a title is set and no browser opens.
    #[test]
    fn the_empty_window_title_comes_first() {
        let line = windows_start_command_line("https://e.test/");
        assert!(line.starts_with("/c start \"\" \""), "{line}");
    }

    /// A quote in the URL would close the quoting and hand the rest to cmd.
    #[test]
    fn a_quote_in_the_url_cannot_escape_the_quoting() {
        let line = windows_start_command_line("https://e.test/?q=\"&calc");
        assert!(!line.contains("\"&"), "a bare quote survived: {line}");
        assert_eq!(cmd_would_split_into(&line).len(), 1, "{line}");
    }

    /// Forge does not present itself to a provider as that provider's own
    /// client.
    ///
    /// It used to send `codex_cli_rs` as User-Agent and originator on every
    /// API request, believing the backend required it. Measured against a
    /// live account, it does not: an honest User-Agent with no originator
    /// returns 200 from both the model catalog and `/responses`. So the
    /// spoofing bought nothing, and it sat against a test in `web.rs` that
    /// forbids the same thing for the web tools, a README saying the crawler
    /// "neither pretends to be a browser", and the reason Anthropic
    /// subscription support was dropped.
    ///
    /// The authorize URL is exempt and stays: OpenAI publishes that client id
    /// for the "Sign in with ChatGPT" flow, and starting a published flow is
    /// not the same act as claiming to be its client afterwards.
    ///
    /// Assembled, since this test reads the file it lives in.
    #[test]
    fn requests_do_not_claim_to_be_another_vendors_client() {
        let code = include_str!("auth.rs");
        let spoof = ["codex", "_cli", "_rs"].concat();

        for (n, line) in code.lines().enumerate() {
            let trimmed = line.trim_start();
            if trimmed.starts_with("//") || trimmed.starts_with("///") {
                continue; // the comments explain the history on purpose
            }
            if !line.contains(&spoof) {
                continue;
            }
            assert!(
                line.contains("oauth/authorize"),
                "line {} presents Forge as another vendor's client outside the \
                 authorize URL: {}",
                n + 1,
                line.trim()
            );
        }
    }
    use super::credential_shape;



    // A JWT and an `sk-` key must be distinguishable at a glance, because
    // telling them apart by eye in an error body is the whole point.
    #[test]
    fn credential_shape_names_the_kind_without_disclosing_the_secret() {
        let jwt = "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiIxMjM0NSJ9.c2lnbmF0dXJldmFsdWU";
        let key = "sk-svcacct-abcdefghijklmnopqrstuvwxyz0123456789";

        let jwt_shape = credential_shape(jwt);
        let key_shape = credential_shape(key);

        assert!(jwt_shape.starts_with("OAuth JWT"), "{jwt_shape}");
        assert!(key_shape.starts_with("sk- API key"), "{key_shape}");

        // The secret itself must never appear. Six characters is what the
        // provider already echoes; the rest stays out of logs the user may
        // paste into an issue.
        for (secret, shape) in [(jwt, &jwt_shape), (key, &key_shape)] {
            assert!(!shape.contains(secret), "the whole credential leaked: {shape}");
            assert!(
                !shape.contains(&secret[..12]),
                "more than a short prefix leaked: {shape}"
            );
            assert!(shape.contains(&secret[..6]), "no prefix to compare on: {shape}");
        }

        // Length is carried, so two different tokens are distinguishable
        // across runs without either being reconstructable.
        assert!(key_shape.contains(&key.len().to_string()), "{key_shape}");
    }

    #[test]
    fn credential_shape_survives_the_degenerate_cases() {
        assert_eq!(credential_shape(""), "empty");
        // Shorter than the prefix it wants to take: must not panic.
        assert!(credential_shape("sk-").starts_with("sk- API key"));
        assert!(credential_shape("ab").starts_with("opaque string"));
        // Multi-byte input must not split a character boundary.
        assert!(credential_shape("\u{1f511}\u{1f511}\u{1f511}").contains("opaque"));
    }
    /// The Codex backend is addressed with the OAuth token, never with a
    /// minted API key.
    ///
    /// Structural, because the failure is a *preference* rather than a missing
    /// branch: the old code read `tokens.api_key.or(access_token)`, so it
    /// worked whenever the mint failed and broke whenever it succeeded. That
    /// is why it came and went, and why it named a credential — an
    /// `sk-svcacct…` key — that the user had never supplied and could not find
    /// in any config.
    #[test]
    fn the_codex_backend_is_addressed_with_the_oauth_token() {
        let src = include_str!("auth.rs");
        let code: String = src
            .lines()
            .filter(|l| !l.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");

        // Whitespace collapsed first: the offending expression wraps across
        // lines, and a needle that assumed one line passed against the very
        // code it was written to catch. Checked by restoring the bug.
        let flat: String = code.split_whitespace().collect::<Vec<_>>().join(" ");

        // Assembled, since this test reads the file it lives in.
        let minted = ["tokens", " .api_key", " .as_deref()"].concat();
        assert!(
            !flat.contains(&minted),
            "a request prefers a minted API key over the OAuth token again",
        );
        // And nothing mints one at all.
        let exchange = ["obtain_chatgpt", "_api_key"].concat();
        assert!(
            !code.contains(&exchange),
            "the id_token is being exchanged for an API key again; nothing sends it",
        );
        assert!(
            !code.contains(&["requested_token=", "{}"].concat())
                || !code.contains("openai-api-key"),
            "the api-key token exchange is back",
        );
    }

    /// A key minted by an older build is dropped rather than carried forward.
    #[test]
    fn a_legacy_minted_key_is_not_kept() {
        let src = include_str!("auth.rs");
        let loader = src
            .split("pub fn load_chatgpt_tokens")
            .nth(1)
            .unwrap_or("");
        let head = &loader[..loader.len().min(700)];
        assert!(
            head.contains(&["tokens", ".api_key = None"].concat()),
            "load_chatgpt_tokens keeps a credential nobody asked for",
        );
    }

    use super::{parse_chatgpt_codex_models, xai_display_name};

    #[test]
    fn xai_display_name_formats_common_ids() {
        assert_eq!(xai_display_name("grok-4.3"), "Grok 4.3");
        assert_eq!(
            xai_display_name("grok-4.20-0309-reasoning"),
            "Grok 4.20 Reasoning"
        );
        assert_eq!(
            xai_display_name("grok-4.20-0309-non-reasoning"),
            "Grok 4.20 Non Reasoning"
        );
        assert_eq!(
            xai_display_name("grok-4.20-multi-agent-0309"),
            "Grok 4.20 Multi Agent"
        );
        assert_eq!(xai_display_name("grok-build-0.1"), "Grok Build 0.1");
        // Dotted version numbers must survive even though they contain digits —
        // only a *bare*, dot-free run of digits should ever be treated as a
        // date stamp.
        assert_eq!(xai_display_name("grok-4.5"), "Grok 4.5");
    }

    #[test]
    fn date_code_heuristic_ignores_version_numbers() {
        use super::looks_like_date_code;
        assert!(looks_like_date_code("0309")); // MMDD
        assert!(looks_like_date_code("20260309")); // YYYYMMDD
        assert!(!looks_like_date_code("4.20")); // dotted version number
        assert!(!looks_like_date_code("grok")); // not numeric at all
        assert!(!looks_like_date_code("5")); // too short to be a date
    }

    #[test]
    fn chatgpt_codex_parser_adds_metadata_max_context_variant() {
        let json = br#"{
            "models": [
                {
                    "slug": "model-a",
                    "display_name": "Model A",
                    "context_window": 1000,
                    "max_context_window": 4000,
                    "effective_context_window_percent": 50,
                    "visibility": "list"
                }
            ]
        }"#;

        let models = parse_chatgpt_codex_models(json).expect("models");

        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "model-a");
        assert_eq!(models[0].display_name, "Model A");
        assert_eq!(models[0].context_window, 500);
        assert_eq!(models[1].id, "model-a");
        assert_eq!(models[1].display_name, "Model A (max context)");
        assert_eq!(models[1].context_window, 2000);
    }

    #[test]
    fn chatgpt_codex_parser_skips_max_variant_when_not_larger() {
        let json = br#"{
            "models": [
                {
                    "slug": "model-b",
                    "display_name": "Model B",
                    "context_window": 2000,
                    "max_context_window": 2000,
                    "effective_context_window_percent": 95,
                    "visibility": "list"
                }
            ]
        }"#;

        let models = parse_chatgpt_codex_models(json).expect("models");

        assert_eq!(models.len(), 1);
        assert_eq!(models[0].display_name, "Model B");
        assert_eq!(models[0].context_window, 1900);
    }
}

#[cfg(test)]
mod offline_self_check_tests {
    use super::{set_offline_mode, version_self_check_disabled};

    /// The weekly GitHub poll keeps the Codex client version current. It is not
    /// part of making a model call, so `offline_mode` has to reach it — and it
    /// could not, because `offline_mode` lives in a config this module cannot
    /// see. A user who ticked the box on a Codex endpoint still reached
    /// api.github.com, while the field's own documentation said they would not.
    ///
    /// Serialised into one test because the flag is process-global: two tests
    /// setting it would race under the default threaded runner.
    #[test]
    fn offline_mode_stops_the_version_self_check() {
        set_offline_mode(false);
        let baseline = version_self_check_disabled();

        set_offline_mode(true);
        assert!(version_self_check_disabled(), "offline mode does not reach the poll");

        set_offline_mode(false);
        assert_eq!(version_self_check_disabled(), baseline,
            "turning it back off did not restore the previous state");
    }
}
