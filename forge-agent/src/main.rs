// SPDX-License-Identifier: Apache-2.0
use clap::Parser;
use std::path::PathBuf;
use tokio::sync::mpsc;

use crate::agent::agent_def;
use crate::agent::conversation_log::{self, ConversationLog};
use crate::agent::Agent;

mod agent;
mod api;
mod auth;
#[cfg(feature = "bastion")]
mod bastion_io;
mod config;
mod headless;
mod tools;
mod workdir;

/// Every reqwest client goes through here, so the `bastion` feature can swap
/// in the inline DNS resolver and single-connection pool. reqwest's default
/// resolver runs getaddrinfo on the blocking pool, which is a thread.
pub(crate) fn http_client_builder() -> reqwest::ClientBuilder {
    #[cfg(feature = "bastion")]
    return crate::bastion_io::client_builder();
    #[cfg(not(feature = "bastion"))]
    return reqwest::Client::builder();
}

pub(crate) fn http_client() -> reqwest::Client {
    http_client_builder()
        .build()
        .unwrap_or_else(|_| reqwest::Client::new())
}

/// Format an OAuth token-refresh failure into a clean multi-line message.
/// The underlying error has already been distilled to "<message> (code: X)" by
/// auth::parse_oauth_error_body — we just decide what next-step advice to give
/// based on common codes, and frame it nicely.
fn print_oauth_refresh_error(provider: &str, error: &str, relogin_command: &str) {
    eprintln!();
    eprintln!("forge: cannot use saved {} credentials.", provider);

    // Pull out a human-readable cause based on the parsed error code.
    let cause = if error.contains("rate-limited") || error.contains("HTTP 429") {
        "The auth server is rate-limiting refresh attempts. forge will not retry until the cooldown lifts; you can wait it out, or skip the wait by getting fresh tokens via a full re-login."
    } else if error.contains("refresh_token_reused") {
        "Your refresh token was already used elsewhere (another login replaced it)."
    } else if error.contains("invalid_grant") || error.contains("expired_token") {
        "Your saved session has expired or been revoked."
    } else if error.contains("invalid_client") || error.contains("unauthorized_client") {
        "The OAuth client is no longer authorized."
    } else if error.contains("HTTP 5") {
        "The auth server is temporarily unavailable. Try again in a moment."
    } else {
        // Fall back to whatever the server told us.
        error
    };

    eprintln!("        {}", cause);
    eprintln!("        Re-authenticate: {}", relogin_command);
    eprintln!();
}

#[derive(Parser)]
#[command(name = "forge-agent", version = env!("CARGO_PKG_VERSION"))]
struct Cli {
    /// Bypass all tool approval prompts (dangerous!)
    #[arg(long)]
    dangerously_allow_all: bool,

    /// Run in headless mode: JSON-newline protocol on stdin/stdout
    #[arg(long)]
    headless: bool,

    /// Resume a specific session by ID (used by headless/UI)
    #[arg(long)]
    resume_session: Option<String>,

    /// The client can open a web page for a person to look at, and hand the
    /// result back. Declared by the host, because only the host knows.
    ///
    /// A flag rather than a message, and the reason is ordering: a capability
    /// that arrives over the protocol can arrive *after* the agent has already
    /// been refused a page, and then the advice it gave was based on not
    /// knowing. Spawn time is the one moment this is certainly known and
    /// cannot change.
    ///
    /// Named for the capability rather than the client. The agent has no
    /// business knowing whether it is talking to an editor or a terminal; it
    /// needs to know whether asking somebody to open a page is a real option
    /// or a dead end. Forge IDE passes this; the terminal client does not,
    /// because a terminal cannot show a page and cannot read one back.
    #[arg(long)]
    host_can_browse: bool,

    /// Log in to ChatGPT Codex via OAuth (for ChatGPT subscription Codex)
    #[arg(long)]
    login_chatgpt: bool,

    /// Print the JSON to publish at
    /// `/.well-known/http-message-signatures-directory`, and exit.
    ///
    /// Signed crawler requests are only verifiable once this is served from
    /// the origin named by `agent.web_bot_auth_directory`. Printed from the
    /// key that actually signs, rather than written by hand, because a
    /// directory that disagrees with the key produces signatures nobody can
    /// check and nothing on this side would report it.
    #[arg(long)]
    print_bot_auth_directory: bool,

    /// Generate an Ed25519 signing key for Web Bot Auth, and exit.
    ///
    /// Written here rather than delegated to `openssl`, which is not present
    /// everywhere and on macOS is LibreSSL, which cannot generate this kind
    /// of key at all. A tool that needs a key can make a key.
    #[arg(long, value_name = "PATH")]
    generate_bot_auth_key: Option<String>,

    /// (bastion) Serve the headless input from this file instead of fd 0.
    #[cfg(feature = "bastion")]
    #[arg(long, value_name = "PATH")]
    input_file: Option<String>,
}

#[cfg(not(feature = "bastion"))]
#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    forge_main().await
}

/// bastion: one thread, so a current_thread runtime. Bastion compat processes
/// get a 2 MiB stack (Linux gives 8), so the large top-level future is kept on
/// the heap, and a panic is surfaced on fd 2 in a form that fits the trace.
#[cfg(feature = "bastion")]
#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    std::panic::set_hook(Box::new(|p| {
        let loc = p
            .location()
            .map(|l| format!("{}:{}", l.file().rsplit('/').next().unwrap_or(""), l.line()))
            .unwrap_or_default();
        let msg = p
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| p.payload().downcast_ref::<String>().cloned())
            .unwrap_or_default();
        bastion_io::mark(&format!("panic {} {}", loc, msg.chars().take(120).collect::<String>()));
    }));
    Box::pin(forge_main()).await
}

async fn forge_main() -> Result<(), Box<dyn std::error::Error>> {
    let cli = Cli::parse();
    #[cfg(feature = "bastion")]
    bastion_io::set_input_file(cli.input_file.clone());

    if let Some(path) = &cli.generate_bot_auth_key {
        let path = std::path::PathBuf::from(path);
        match tools::botauth::generate_key(&path) {
            Ok(keyid) => {
                println!("Wrote {} (owner-only).", path.display());
                println!("Key id: {keyid}");
                println!();
                println!("Add to ~/.config/forge/config.toml:");
                println!();
                println!("  [agent]");
                println!("  web_bot_auth_key = \"{}\"", path.display());
                println!("  web_bot_auth_directory = \"https://your-domain.example\"");
                println!();
                println!(
                    "Then `forge-agent --print-bot-auth-directory` gives the JSON to \
                     publish at\n  \
                     https://your-domain.example/.well-known/http-message-signatures-directory"
                );
                println!();
                println!("Keep the key file. Replacing it orphans every signature published against it.");
            }
            Err(e) => {
                eprintln!("forge: {e}");
                std::process::exit(1);
            }
        }
        return Ok(());
    }

    if cli.print_bot_auth_directory {
        // Reported, not defaulted. Falling back to defaults here would print
        // "set these keys first" at somebody who had set them and whose file
        // failed to parse for an unrelated reason.
        let app_config = config::AppConfig::load()
            .map_err(|e| format!("cannot read the config: {e}"))?;
        match (
            app_config.agent.web_bot_auth_key.as_deref(),
            app_config.agent.web_bot_auth_directory.as_deref(),
        ) {
            (Some(path), Some(dir)) => {
                let pem = std::fs::read(path)
                    .map_err(|e| format!("cannot read {path}: {e}"))?;
                let der = tools::botauth::pkcs8_from_pem(&pem)
                    .ok_or_else(|| format!("{path} is not a PEM private key"))?;
                let signer = tools::botauth::Signer::new(&der, dir)
                    .map_err(|e| e.to_string())?;
                println!("{}", signer.directory_json());
            }
            _ => {
                eprintln!(
                    "Set agent.web_bot_auth_key and agent.web_bot_auth_directory in \
                     ~/.config/forge/config.toml first.\n\
                     \n\
                     Generate a key with:\n\
                     \x20 forge-agent --generate-bot-auth-key ~/.config/forge/bot-auth.pem"
                );
                std::process::exit(1);
            }
        }
        return Ok(());
    }

    // Handle --login-chatgpt before anything else.
    if cli.login_chatgpt {
        // Standalone forge-agent --login-chatgpt. We own stdin, so the paste
        // fallback is available if the localhost callback port is busy.
        //
        // wait_for_callback_on races the TCP listener against a tokio stdin
        // reader. When the listener wins, the stdin future is dropped but the
        // underlying blocking worker thread keeps holding stdin, preventing
        // tokio's runtime from shutting down cleanly. Explicit exit bypasses
        // the hang.
        auth::login_chatgpt(true).await?;
        std::process::exit(0);
    }

    // What the client can do, before anything can be refused a page. See
    // `--host-can-browse` and `tools::refused`.
    tools::refused::set_host_can_browse(cli.host_can_browse);

    // Load configuration
    let mut app_config = config::AppConfig::load()?;

    // bastion: the in-OS launcher may exec with no argv, so flags cannot be
    // relied on; a bastion build is always headless.
    #[cfg(feature = "bastion")]
    let cli = Cli { headless: true, ..cli };

    if !cli.headless {
        eprintln!(
            "forge-agent: only headless mode is supported. Use --headless or run via the UI."
        );
        eprintln!(
            "Usage: forge-agent --headless [--resume-session <id>] [--dangerously-allow-all]"
        );
        eprintln!("       forge-agent --login-chatgpt   (log in to ChatGPT Codex subscription)");
        std::process::exit(1);
    }

    // Owned rather than borrowed: the ChatGPT Codex discovery block below
    // needs `&mut app_config.models.endpoints` (to persist newly discovered
    // and pruned models), which can't coexist with a borrow of one of its
    // own elements held across that point.
    let mut fell_back_to = None;
    // Startup decisions worth putting in front of the user. See
    // `HeadlessInit::startup_notices`.
    let mut startup_notices: Vec<String> = Vec::new();
    let endpoint = match app_config.resolve_default() {
        Some((ep, note)) => {
            // A note means the endpoint is not the one named — see
            // `AppConfig::resolve_default`. Loud, on stderr, and the run
            // continues: a working model the user did not pick beats an agent
            // that will not launch over one line of config.
            if let Some(note) = note {
                eprintln!("forge-agent: {note}");
                startup_notices.push(format!("[{note}]"));
                // Kept so the named endpoint can be tried again once
                // discovery has run — see below.
                fell_back_to = Some(ep.name.clone());
            }
            ep.clone()
        }
        None => {
            // No endpoints at all, which no amount of falling back can fix.
            let err = serde_json::json!({
                "type": "error",
                "message": format!(
                    "No model endpoints are configured (the default is '{}'). Edit \
                     ~/.config/forge/config.toml or re-run ./install.sh to reconfigure.",
                    app_config.models.default
                )
            });
            println!("{}", err);
            return Ok(());
        }
    };
    // Resolve "auto" model ID. The strategy differs by endpoint:
    //   - OpenAI-compatible / Anthropic: query /v1/models and pick the first.
    //   - ChatGPT Codex: there's no usable /v1/models endpoint, so query the
    //     Codex subscription model catalog (cached locally by the CLI) and
    //     pick the first.
    let model_id = if endpoint.model_id == "auto" {
        let resolved = match endpoint.endpoint_type {
            config::EndpointType::ChatGptCodex => {
                let models = auth::fetch_chatgpt_codex_models().await;
                models.first().map(|m| m.id.clone())
            }
            _ => {
                let probe_client = api::ApiClient::from_endpoint(&endpoint, None);
                probe_client.resolve_auto_model_id().await
            }
        };
        match resolved {
            Some(id) => {
                eprintln!(
                    "forge: auto-detected model '{}' from {}",
                    id, endpoint.base_url
                );
                id
            }
            None => {
                eprintln!("forge: warning — model_id = \"auto\" but no models could be discovered; using \"default\"");
                "default".to_string()
            }
        }
    } else {
        endpoint.model_id.clone()
    };
    let mut max_context_tokens = endpoint.max_context_tokens;

    // Anthropic and OpenAI-compatible endpoints authenticate with the endpoint's
    // API key (carried in config). Only the ChatGPT Codex subscription uses an
    // OAuth access token, loaded here.
    let oauth_token = match endpoint.endpoint_type {
        config::EndpointType::ChatGptCodex => {
            let http = crate::http_client();
            match auth::get_valid_chatgpt_token(&http).await {
                Ok(t) => Some(t.access_token),
                Err(e) => {
                    print_oauth_refresh_error(
                        "ChatGPT Codex",
                        &e.to_string(),
                        "forge --login-chatgpt",
                    );
                    None
                }
            }
        }
        config::EndpointType::Anthropic | config::EndpointType::OpenAi => None,
    };

    // bastion: say which config and credential were found. In-OS there is no
    // other way to tell "loaded the staged file" from "fell back to something".
    #[cfg(feature = "bastion")]
    {
        bastion_io::mark(&format!(
            "config {} endpoint {} ({:?}) {} model {}",
            config::AppConfig::config_path()?.display(),
            endpoint.name,
            endpoint.endpoint_type,
            endpoint.base_url,
            model_id
        ));
        if endpoint.endpoint_type == config::EndpointType::ChatGptCodex {
            match oauth_token.as_deref() {
                Some(t) => bastion_io::mark(&format!(
                    "token {} ({})",
                    auth::BASTION_CHATGPT_AUTH_FILE,
                    auth::credential_shape(t)
                )),
                // No login flow in-OS, and nothing else to fall back to:
                // stop here rather than send an empty bearer.
                None if endpoint.api_key.as_deref().unwrap_or("").is_empty() => {
                    return Err(format!(
                        "endpoint '{}' is ChatGPT Codex but no usable {} (BastionFS root): \
                         stage one with `pushfile {}`",
                        endpoint.name,
                        auth::BASTION_CHATGPT_AUTH_FILE,
                        auth::BASTION_CHATGPT_AUTH_FILE
                    )
                    .into());
                }
                None => bastion_io::mark("token: endpoint api_key"),
            }
        }
    }

    let client = api::ApiClient::from_endpoint(&endpoint, oauth_token.clone());

    let mut all_endpoints = app_config.models.endpoints.clone();

    // Mirrored into auth before anything there can reach the network: the
    // version self-check is not part of a model call and has no business
    // running when the user asked for no incidental traffic.
    auth::set_offline_mode(app_config.agent.offline_mode);

    // Load the crawler's signing key, if one is configured. Set once here for
    // the same reason as the line above: the crawler is reached through
    // several paths that have no business carrying configuration.
    tools::botauth::set_send_etag(app_config.agent.send_etag);
    tools::botauth::configure(
        app_config.agent.web_bot_auth_key.as_deref(),
        app_config.agent.web_bot_auth_directory.as_deref(),
    );

    // Two credential-bearing calls used to happen here for anyone with Codex
    // tokens on disk, whatever endpoint they were actually using: a token
    // refresh to auth.openai.com, and a catalog fetch carrying the OAuth
    // bearer. `offline_mode` suppressed both, but that is a setting somebody
    // has to know to find — so the default for a user pointed at a local
    // model was a startup that phoned OpenAI twice about a provider they were
    // not using.
    //
    // The catalog is still wanted when Codex is inactive, because `/model`
    // lists what you could switch *to*. Wanting a menu is not a reason to
    // send a token, so that case now reads the local cache and sends nothing.
    // The live call happens when Codex is the endpoint in use — which is the
    // moment it is actually about to matter.
    let chatgpt_logged_in = auth::load_chatgpt_tokens().is_some();
    let codex_is_active = endpoint.endpoint_type == config::EndpointType::ChatGptCodex;
    if chatgpt_logged_in && (!app_config.agent.offline_mode || codex_is_active) {
        let (mut discovered, is_live) = if codex_is_active {
            let http = crate::http_client();
            let _ = auth::get_valid_chatgpt_token(&http).await;
            auth::fetch_chatgpt_codex_models_with_provenance().await
        } else {
            auth::fetch_chatgpt_codex_models_cached().await
        };
        // Only a genuine, non-empty live response is trustworthy enough to
        // prune by — an empty *live* result is more likely a transient
        // parsing/API hiccup than "you now have zero Codex models", and any
        // offline fallback (cache/CLI/hardcoded) is by definition not
        // current, so "missing from it" doesn't mean "no longer offered".
        let can_prune = is_live && !discovered.is_empty();
        let live_ids: std::collections::HashSet<String> =
            discovered.iter().map(|m| m.id.clone()).collect();
        if discovered.is_empty() {
            discovered.push(auth::ChatGptCodexModel {
                id: "gpt-5.4".to_string(),
                display_name: "gpt-5.4".to_string(),
                context_window: 258_400,
                max_output_tokens: 16_384,
            });
        }

        for model in discovered {
            if endpoint.endpoint_type == config::EndpointType::ChatGptCodex
                && endpoint.model_id == model.id
            {
                max_context_tokens = model.context_window;
            }

            if let Some(existing) = all_endpoints.iter_mut().find(|e| {
                e.endpoint_type == config::EndpointType::ChatGptCodex && e.model_id == model.id
            }) {
                existing.base_url = "https://chatgpt.com/backend-api/codex".to_string();
                existing.max_context_tokens = model.context_window;
                existing.max_output_tokens = model.max_output_tokens;
                existing.request_timeout_secs = config::default_request_timeout_secs();
                existing.endpoint_type = config::EndpointType::ChatGptCodex;
            } else {
                all_endpoints.push(config::ModelEndpoint {
                    name: model.display_name,
                    base_url: "https://chatgpt.com/backend-api/codex".to_string(),
                    model_id: model.id,
                    api_key: None,
                    max_context_tokens: model.context_window,
                    max_output_tokens: model.max_output_tokens,
                    request_timeout_secs: config::default_request_timeout_secs(),
                    endpoint_type: config::EndpointType::ChatGptCodex,
                    reasoning: config::EndpointReasoningConfig::default(),
                    xai_priority_tier: false,
                });
            }
        }

        // Remove ChatGPT Codex endpoints that are no longer offered — e.g. a
        // retired model like an old "gpt-5.4" entry once superseded models
        // take over. Scoped to ChatGPT Codex only: it's the only provider
        // here with a live catalog to check against; Anthropic, real
        // OpenAI, OpenRouter, and self-hosted/local endpoints have no
        // equivalent live discovery and are never touched by this.
        if can_prune {
            let before = all_endpoints.len();
            all_endpoints.retain(|e| {
                e.endpoint_type != config::EndpointType::ChatGptCodex
                    || live_ids.contains(&e.model_id)
            });
            if all_endpoints.len() != before {
                eprintln!(
                    "forge: removed {} ChatGPT Codex model(s) no longer offered",
                    before - all_endpoints.len()
                );
            }
        }
    }

    // ── xAI (Grok) model auto-discovery ──────────────────────────────────
    // Same idea as the Codex block above, but there's no login/OAuth concept
    // here — just whatever `api_key` a configured `api.x.ai` endpoint
    // already has. Grouped by (base_url, api_key) so multiple xAI accounts
    // would each get their own discovery pass, though in practice there's
    // usually just one. A failed/empty live query leaves that account's
    // entries untouched rather than deleting them.
    {
        let mut seen: std::collections::HashSet<(String, String)> =
            std::collections::HashSet::new();
        let xai_accounts: Vec<(String, String)> = all_endpoints
            .iter()
            .filter(|e| {
                e.endpoint_type == config::EndpointType::OpenAi
                    && e.base_url.contains("api.x.ai")
                    && e.api_key.as_ref().is_some_and(|k| !k.is_empty())
            })
            .filter_map(|e| {
                let key = (e.base_url.clone(), e.api_key.clone().unwrap());
                seen.insert(key.clone()).then_some(key)
            })
            .collect();

        for (xai_base_url, xai_api_key) in xai_accounts {
            let Some(discovered) = auth::fetch_xai_models(&xai_base_url, &xai_api_key).await else {
                continue; // couldn't reach xAI right now — leave existing entries alone
            };
            if discovered.is_empty() {
                continue; // more likely a transient hiccup than "zero models available"
            }

            let live_ids: std::collections::HashSet<String> =
                discovered.iter().map(|m| m.id.clone()).collect();

            for model in &discovered {
                if endpoint.endpoint_type == config::EndpointType::OpenAi
                    && endpoint.base_url == xai_base_url
                    && endpoint.model_id == model.id
                {
                    if let Some(ctx) = model.context_length {
                        max_context_tokens = ctx;
                    }
                }

                if let Some(existing) = all_endpoints.iter_mut().find(|e| {
                    e.endpoint_type == config::EndpointType::OpenAi
                        && e.base_url == xai_base_url
                        && e.model_id == model.id
                }) {
                    if let Some(ctx) = model.context_length {
                        existing.max_context_tokens = ctx;
                    }
                    existing.api_key = Some(xai_api_key.clone());
                } else {
                    all_endpoints.push(config::ModelEndpoint {
                        name: auth::xai_display_name(&model.id),
                        base_url: xai_base_url.clone(),
                        model_id: model.id.clone(),
                        api_key: Some(xai_api_key.clone()),
                        max_context_tokens: model.context_length.unwrap_or(131_072),
                        max_output_tokens: 16_384,
                        request_timeout_secs: config::default_request_timeout_secs(),
                        endpoint_type: config::EndpointType::OpenAi,
                        reasoning: config::EndpointReasoningConfig::default(),
                        xai_priority_tier: false,
                    });
                }
            }

            let before = all_endpoints.len();
            all_endpoints.retain(|e| {
                !(e.endpoint_type == config::EndpointType::OpenAi && e.base_url == xai_base_url)
                    || live_ids.contains(&e.model_id)
            });
            if all_endpoints.len() != before {
                eprintln!(
                    "forge: removed {} xAI model(s) no longer offered",
                    before - all_endpoints.len()
                );
            }
        }
    }

    // Persist additions/updates/removals from both discovery passes above so
    // they don't have to be rediscovered (and re-pruned) fresh every launch.
    app_config.models.endpoints = all_endpoints.clone();
    let _ = app_config.save();

    // The named default is resolved before this point, and the list it names
    // is populated after it — so a Codex model can be unavailable at
    // resolution and present moments later. That ordering is why this failed
    // intermittently: whether the default resolved depended on whether the
    // *previous* run happened to leave it in the file.
    //
    // Observed within one session: a config listing 37 endpoints with
    // `GPT-6-Astra` as its default and no such endpoint in the file, so Forge
    // refused to start — then the next run's discovery rewrote the file with
    // 21 endpoints including `GPT-6-Astra`, and it worked again.
    //
    // Resolution is not moved after discovery, because the offline-mode guard
    // above needs to know whether the active endpoint is Codex before deciding
    // whether to fetch the catalog at all. Asking again is enough, and only
    // when the first answer was a fallback.
    let endpoint = match fell_back_to {
        Some(_) => match app_config.resolve_default() {
            Some((named, None)) => {
                eprintln!(
                    "forge-agent: '{}' is available after model discovery; using it after all",
                    named.name,
                );
                // The substitution notice is withdrawn, and nothing replaces
                // it. No model was actually substituted — resolution happened
                // to run a moment before discovery — so there is nothing the
                // user needs to know, and announcing the ordinary case is how
                // a warning stops being read. The stderr line stays for
                // anyone debugging the ordering.
                startup_notices.clear();
                named.clone()
            }
            _ => endpoint,
        },
        None => endpoint,
    };

    // Channels
    let (event_tx, event_rx) = mpsc::unbounded_channel();
    let (action_tx, action_rx) = mpsc::unbounded_channel();

    let workspace_root = std::env::current_dir()?.to_string_lossy().to_string();
    let workspace_root_path = PathBuf::from(&workspace_root);
    let mut executor = tools::ToolExecutor::new(workspace_root.clone().into());
    let available_tools: Vec<headless::ToolInfo> = executor
        .toggleable_tool_names()
        .into_iter()
        .map(|name| headless::ToolInfo {
            enabled: !app_config.agent.disabled_tools.contains(&name),
            name,
        })
        .collect();

    // Context window detection happens in the background after the UI is up.
    // Doing it here would block the Init message and leave the UI blank.
    // The agent uses the configured value initially; if the server reports
    // a different value it will be used from the first model call onward.

    // Load agent definitions
    let agent_definitions = agent_def::load_agent_definitions(&workspace_root_path)?;
    let agent_defs_for_state = agent_definitions.clone();

    // Check if resuming a specific session
    let (hl_session_id, hl_log_path, hl_resume_meta) = if let Some(ref resume_id) =
        cli.resume_session
    {
        let sessions = conversation_log::scan_sessions(&workspace_root_path)?;
        let meta = sessions.into_iter().find(|m| m.id == *resume_id);
        match meta {
            Some(m) => {
                let lp = conversation_log::session_log_path(&workspace_root_path, &m.id);
                let id = m.id.clone();
                (id, lp, Some(m))
            }
            None => {
                // Send error as JSON so the UI can display it
                let err_msg = serde_json::json!({"type": "error", "message": format!("Session not found: {}. Searched in {}", resume_id, workspace_root_path.display())});
                println!("{}", err_msg);
                eprintln!(
                    "Session not found: {} (searched {}/.forge/sessions/)",
                    resume_id,
                    workspace_root_path.display()
                );
                return Ok(());
            }
        }
    } else {
        let session_id = conversation_log::generate_session_id();
        let log_path = conversation_log::session_log_path(&workspace_root_path, &session_id);
        (session_id, log_path, None)
    };

    // ── The agent's own working area ────────────────────────────────────
    // Created once the session has an id, since the lab is named after it.
    // Everything here is best-effort: a machine with an unwritable temporary
    // directory should still run an agent, just without a scratchpad.
    if app_config.agent.scratchpad.enabled {
        // Sweep first. Sessions end in every way a process can, so labs are
        // cleaned up by age at startup rather than on the way out — a lab that
        // is only deleted on a clean exit is a lab that accumulates.
        if let Some(keep) = app_config.agent.scratchpad.keep() {
            let removed = tools::scratchpad::sweep(
                &tools::scratchpad::base_dir(),
                keep,
                std::time::SystemTime::now(),
            );
            if removed > 0 {
                tracing::debug!("swept {removed} stale scratchpad(s)");
            }
        }
        match tools::Scratchpad::create(&hl_session_id) {
            Ok(pad) => {
                tracing::debug!("scratchpad at {}", pad.root().display());
                executor.set_scratchpad(Some(pad));
            }
            Err(e) => tracing::warn!("no scratchpad this session: {e}"),
        }
    }

    // On resume, prefer the session's stored model over the global default.
    let (client, model_id, max_context_tokens) = if let Some(ref meta) = hl_resume_meta {
        if let Some(ep) = all_endpoints
            .iter()
            .find(|e| e.name == meta.model || e.model_id == meta.model)
        {
            let token = match ep.endpoint_type {
                config::EndpointType::ChatGptCodex => {
                    auth::load_chatgpt_tokens().map(|t| t.access_token)
                }
                config::EndpointType::Anthropic | config::EndpointType::OpenAi => None,
            };
            let c = api::ApiClient::from_endpoint(ep, token);
            (c, ep.model_id.clone(), ep.max_context_tokens)
        } else {
            (client, model_id, max_context_tokens)
        }
    } else {
        (client, model_id, max_context_tokens)
    };

    // bastion: a session log that cannot be opened costs the record, not the
    // turn. Elsewhere it stays an error.
    #[cfg(feature = "bastion")]
    let log = ConversationLog::open(&hl_log_path).unwrap_or_else(|e| {
        bastion_io::mark(&format!("no session log this run: {e:#}"));
        ConversationLog::discard(&hl_log_path)
    });
    #[cfg(not(feature = "bastion"))]
    let log = ConversationLog::open(&hl_log_path)?;

    // Tag the client with the Forge session ID so Oxide can scope its KV
    // cache to this conversation and invalidate on session change.
    let mut client = client;
    client.forge_session_id = Some(hl_session_id.clone());

    let mut agent = if let Some(ref meta) = hl_resume_meta {
        Agent::resume(
            client,
            executor,
            app_config.agent.clone(),
            model_id.clone(),
            log,
            max_context_tokens,
            event_tx.clone(),
            action_tx.clone(),
            action_rx,
            agent_definitions,
            app_config.clone(),
            cli.dangerously_allow_all,
            hl_session_id.clone(),
            workspace_root_path.clone(),
            meta,
        )?
    } else {
        Agent::new(
            client,
            executor,
            app_config.agent.clone(),
            model_id.clone(),
            log,
            max_context_tokens,
            event_tx.clone(),
            action_tx.clone(),
            action_rx,
            agent_definitions,
            app_config.clone(),
            cli.dangerously_allow_all,
            hl_session_id.clone(),
            workspace_root_path.clone(),
        )
    };

    // Probe context window in background — updates the agent once resolved.
    // This must not block the main thread since Init hasn't been sent yet.
    {
        let probe_client = api::ApiClient::from_endpoint(&endpoint, oauth_token);
        let probe_model = model_id.clone();
        let probe_tx = action_tx.clone();
        let configured = max_context_tokens;
        tokio::spawn(async move {
            if let Some(detected) = probe_client.fetch_context_length(&probe_model).await {
                if detected != configured {
                    eprintln!(
                        "Context window: {} tokens (config: {})",
                        detected, configured
                    );
                    let _ = probe_tx.send(crate::agent::UserAction::UpdateContextWindow(detected));
                }
            }
        });
    }

    let agent_handle = tokio::spawn(async move { agent.run().await });

    // Build replay entries if resuming
    let replay_entries = if hl_resume_meta.is_some() {
        let replay_log = ConversationLog::open(&hl_log_path)?;
        match replay_log.replay_for_display() {
            Ok((entries, _, _)) => entries
                .iter()
                .map(|e| {
                    use conversation_log::DisplayEntry;
                    match e {
                        DisplayEntry::User(content) => headless::ReplayEntryJson {
                            kind: "user".into(),
                            content: content.clone(),
                            tool_name: None,
                            success: None,
                        },
                        DisplayEntry::Assistant(content) => headless::ReplayEntryJson {
                            kind: "assistant".into(),
                            content: content.clone(),
                            tool_name: None,
                            success: None,
                        },
                        DisplayEntry::ToolCall(name) => headless::ReplayEntryJson {
                            kind: "tool_call".into(),
                            content: name.clone(),
                            tool_name: Some(name.clone()),
                            success: None,
                        },
                        DisplayEntry::ToolResult {
                            tool_name,
                            output,
                            success,
                        } => headless::ReplayEntryJson {
                            kind: "tool_result".into(),
                            content: output.clone(),
                            tool_name: Some(tool_name.clone()),
                            success: Some(*success),
                        },
                    }
                })
                .collect(),
            Err(_) => Vec::new(),
        }
    } else {
        Vec::new()
    };
    // Kept inside the frame cap — see `fit_replay_entries`. Without this a long
    // session's transcript was written uncapped and the client refused it, so
    // the resume came back empty.
    let replay_entries =
        headless::fit_replay_entries(replay_entries, headless::REPLAY_BUDGET_BYTES);

    let rewind_checkpoints = if hl_resume_meta.is_some() {
        let replay_log = ConversationLog::open(&hl_log_path)?;
        match replay_log.rewind_checkpoints_for_resume() {
            Ok(checkpoints) => checkpoints
                .into_iter()
                .map(|item| headless::RewindCheckpointJson {
                    id: item.checkpoint.id,
                    preview: item.checkpoint.preview,
                    message_count: item.checkpoint.message_count,
                    display_index: item.display_index,
                    keep_on_restore: item.checkpoint.keep_on_restore,
                })
                .collect(),
            Err(_) => Vec::new(),
        }
    } else {
        Vec::new()
    };

    let init = headless::HeadlessInit {
        startup_notices,
        project_root: workspace_root.clone(),
        model_name: endpoint.name.clone(),
        model_id: model_id.clone(),
        max_context_tokens,
        log_path: hl_log_path.to_string_lossy().to_string(),
        dangerously_allow_all: cli.dangerously_allow_all,
        agent_definitions: headless::HeadlessInit::make_agent_def_info(&agent_defs_for_state),
        endpoints: all_endpoints.iter().map(|ep| ep.into()).collect(),
        session_id: Some(hl_session_id),
        resume_meta: hl_resume_meta,
        replay_entries,
        rewind_checkpoints,
        available_tools,
        context_strategy: match app_config.agent.context_strategy {
            crate::config::ContextStrategy::RollingWindow => "rolling_window".to_string(),
            crate::config::ContextStrategy::Compaction => "compaction".to_string(),
        },
        chatgpt_logged_in,
        offline_mode: app_config.agent.offline_mode,
    };
    headless::run_headless(event_rx, action_tx, init, app_config.clone()).await?;
    let _ = agent_handle.await;
    Ok(())
}
#[cfg(test)]
mod startup_traffic_tests {
    /// A session that is not using Codex must not make Codex network calls at
    /// startup, whatever tokens happen to be on disk.
    ///
    /// Two used to fire for anyone who had ever logged in: a refresh to
    /// auth.openai.com and a catalog fetch carrying the OAuth bearer. Both
    /// ran on the default configuration, so someone pointed at a local model
    /// — the setup the README describes as having no outgoing traffic — was
    /// telling OpenAI when they started Forge.
    ///
    /// Structural, because the alternative is asserting on a socket that must
    /// not be opened, and "no packet was sent" is not something a unit test
    /// can observe. Assembled, since this test reads the file it lives in,
    /// and whitespace-collapsed because the real expression wraps.
    #[test]
    fn codex_is_only_contacted_when_codex_is_the_endpoint_in_use() {
        let code = include_str!("main.rs");
        let flat: String = code.split_whitespace().collect::<Vec<_>>().join(" ");

        let refresh = ["auth", "::get_valid_chatgpt_token"].concat();
        let live = ["auth", "::fetch_chatgpt_codex_models_with_provenance"].concat();

        // Both live calls sit inside the `codex_is_active` arm. The cached
        // variant is the one reachable otherwise.
        let guarded = flat.find("if codex_is_active {").expect("the guard is gone");
        let arm_end = flat[guarded..].find("} else {").expect("the guard lost its else") + guarded;
        let arm = &flat[guarded..arm_end];

        assert!(arm.contains(&refresh), "the token refresh left the guarded arm");
        assert!(arm.contains(&live), "the live catalog fetch left the guarded arm");

        // And nothing outside it reaches the network for a catalog.
        let after = &flat[arm_end..];
        assert!(
            !after.contains(&live),
            "a live Codex fetch runs outside the arm that checks the endpoint"
        );
    }
}

