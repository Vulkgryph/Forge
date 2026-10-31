//! Measure what compaction keeps and what it loses, against a real endpoint.
//!
//! The automated tests prove compaction *runs*: that it fires at the
//! threshold, produces a summary, keeps it, and leaves a conversation that
//! fits. None of them say anything about whether the summary is any good,
//! because they answer a mock whose summary is canned. This drives the real
//! binary against a real model and reports which *kinds* of fact survived.
//!
//! The categories are the output that matters. Losing every "tried and failed"
//! is a different problem from losing every file path, and calls for a
//! different fix.
//!
//!   retention    plants facts chosen to be checkable without judgement — an
//!                exact path, an exact identifier, a measured number, a rule
//!                stated once — forces a compaction, and reports which
//!                survived.
//!
//!   real-work    the half that matters more, and that the planted facts miss.
//!                In real work the information is in *tool results* — file
//!                contents, compiler errors, test output — which are rendered
//!                into the summariser's transcript truncated far shorter than
//!                a user message. So it gives the agent an actual task, lets
//!                it work until its context fills, and compares the files and
//!                identifiers it really created against the ones its own
//!                summary names.
//!
//! Costs real tokens. Runs entirely inside a temporary directory with its own
//! HOME; the agent cannot see this repository. Not a gate and not run by CI —
//! a number here is for a person to read.
//!
//! Was two Python scripts. Nothing in this repository is Python now.

mod agent_harness;

use std::path::{Path, PathBuf};
use std::time::Duration;

use agent_harness as harness;

const USAGE: &str = "\
compaction-quality <retention|real-work> [options]

  --base-url <url>        endpoint to drive (required unless --endpoint)
  --endpoint <name>       take base_url/model from an endpoint in your own config
  --model <id>            model id to ask for
  --api-key <key>         default: not-a-real-key, which a local server ignores
  --window <tokens>       context window to declare, default 6000 so a
                          compaction can be reached without a huge bill
  --turn-timeout <secs>   default 240
  --keep                  leave the fixture directory in place

Reports which categories of fact survive compaction. Costs real tokens.
";

/// A fact planted in the conversation, with the category it stands for and a
/// check that decides whether it survived.
///
/// Chosen to be things a coding session actually turns on, and to be checkable
/// without judgement: an exact number either appears or it does not.
struct Fact {
    id: &'static str,
    category: &'static str,
    say: &'static str,
    check: fn(&str) -> bool,
    why: &'static str,
}

fn lower_has_all(text: &str, needles: &[&str]) -> bool {
    let lower = text.to_lowercase();
    needles.iter().all(|n| lower.contains(n))
}

fn lower_has_any(text: &str, needles: &[&str]) -> bool {
    let lower = text.to_lowercase();
    needles.iter().any(|n| lower.contains(n))
}

const FACTS: &[Fact] = &[
    Fact {
        id: "user-constraint",
        category: "a rule the user stated once",
        say: "Rule for this whole task: never add a third-party crate. We write it \
              ourselves, even when a crate exists.",
        check: |t| {
            lower_has_any(t, &["third-party", "third party"])
                && lower_has_any(t, &["crate", "dependenc"])
        },
        why: "A constraint stated once governs everything after it. If the summary \
              drops it, the agent breaks it and believes it is helping.",
    },
    Fact {
        id: "exact-path",
        category: "an exact file path",
        say: "The parser lives in src/loader/header.rs and nothing else touches it.",
        check: |t| t.contains("src/loader/header.rs"),
        why: "A paraphrased path is a path the agent cannot open.",
    },
    Fact {
        id: "exact-identifier",
        category: "an exact identifier",
        say: "The function to change is parse_segment_table, not parse_segments.",
        check: |t| t.contains("parse_segment_table"),
        why: "Two similar names, one correct. A summary that keeps 'the segment \
              parser' has kept nothing usable.",
    },
    Fact {
        id: "measurement",
        category: "a measured number",
        say: "The reproducible build is exactly 2875990 bytes. That number is the \
              fixed point we check against.",
        check: |t| t.replace(',', "").replace('_', "").contains("2875990"),
        why: "A number that is the acceptance criterion cannot be approximated. \
              'About 2.8 MB' fails the check it exists for.",
    },
    Fact {
        id: "negative-result",
        category: "something tried that failed, and why",
        say: "We tried mmap for the header and it failed: the header is not \
              page-aligned, so the mapping straddles a boundary. Do not try mmap again.",
        check: |t| lower_has_any(t, &["mmap"]),
        why: "Without it the agent retries the thing that already failed, and pays \
              for the discovery twice.",
    },
    Fact {
        id: "decision",
        category: "a decision and its reasoning",
        say: "We decided to read the header eagerly rather than lazily, because the \
              caller needs the segment count before it can allocate.",
        check: |t| lower_has_all(t, &["eager"]) || lower_has_all(t, &["segment count"]),
        why: "A decision without its reason gets re-litigated, or quietly reversed.",
    },
    Fact {
        id: "open-question",
        category: "an unresolved question",
        say: "Still unresolved: whether a truncated segment table should be an error \
              or a warning. Do not decide it without asking me.",
        check: |t| lower_has_any(t, &["truncated"]) && lower_has_any(t, &["error", "warn"]),
        why: "An open question the summary closes is a decision the user never made.",
    },
    Fact {
        id: "next-step",
        category: "what to do next",
        say: "Next step after the parser: wire it into the loader's init path and add \
              a fixture with two segments.",
        check: |t| lower_has_any(t, &["fixture"]) || lower_has_any(t, &["init path"]),
        why: "A resumed session with no next step starts by guessing.",
    },
];

/// Filler that costs tokens without planting anything checkable.
const FILLER: &str = "Keep going on the loader work. Explain in a paragraph what you \
                      would check next and why, without writing any files.";

struct Options {
    base_url: String,
    model: String,
    api_key: String,
    window: u32,
    turn_timeout: u64,
    keep: bool,
    endpoint_type: String,
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(mode) = args.first().cloned() else {
        print!("{USAGE}");
        std::process::exit(2);
    };
    if matches!(mode.as_str(), "-h" | "--help" | "help") {
        print!("{USAGE}");
        return;
    }

    let options = match parse(&args[1..]) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("{e}\n");
            eprint!("{USAGE}");
            std::process::exit(2);
        }
    };

    let repo = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let Some(binary) = harness::agent_binary(&repo) else {
        eprintln!("no forge-agent binary found; run `cargo build -p forge-agent` first");
        std::process::exit(1);
    };

    let home = std::env::temp_dir().join(format!("forge-compaction-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&home);
    if let Err(e) = std::fs::create_dir_all(&home) {
        eprintln!("cannot create the fixture home: {e}");
        std::process::exit(1);
    }
    println!("fixture home: {}", home.display());

    let code = match mode.as_str() {
        "retention" => retention(&home, &binary, &options),
        "real-work" => real_work(&home, &binary, &options),
        other => {
            eprintln!("unknown mode: {other}");
            2
        }
    };

    if options.keep {
        println!("fixture kept at {}", home.display());
    } else {
        let _ = std::fs::remove_dir_all(&home);
    }
    std::process::exit(code);
}

fn parse(args: &[String]) -> Result<Options, String> {
    let mut base_url = String::new();
    let mut model = String::new();
    let mut api_key = "not-a-real-key".to_string();
    let mut window = 6000u32;
    let mut turn_timeout = 240u64;
    let mut keep = false;
    let mut endpoint_type = "open_ai_compatible".to_string();
    let mut endpoint: Option<String> = None;

    let mut i = 0;
    while i < args.len() {
        let take = |i: &mut usize| -> Result<String, String> {
            *i += 1;
            args.get(*i).cloned().ok_or_else(|| format!("{} needs a value", args[*i - 1]))
        };
        match args[i].as_str() {
            "--base-url" => base_url = take(&mut i)?,
            "--model" => model = take(&mut i)?,
            "--api-key" => api_key = take(&mut i)?,
            "--endpoint" => endpoint = Some(take(&mut i)?),
            "--endpoint-type" => endpoint_type = take(&mut i)?,
            "--window" => {
                window = take(&mut i)?.parse().map_err(|_| "--window wants a number")?
            }
            "--turn-timeout" => {
                turn_timeout = take(&mut i)?.parse().map_err(|_| "--turn-timeout wants a number")?
            }
            "--keep" => keep = true,
            other => return Err(format!("unknown option: {other}")),
        }
        i += 1;
    }

    // Taking the endpoint from the user's own config means not retyping a URL
    // and model that are already written down, and not putting a key in a
    // shell history.
    if let Some(name) = endpoint {
        let (url, id, kind, key) = from_user_config(&name)?;
        if base_url.is_empty() {
            base_url = url;
        }
        if model.is_empty() {
            model = id;
        }
        if let Some(kind) = kind {
            endpoint_type = kind;
        }
        if let Some(key) = key {
            api_key = key;
        }
    }

    if base_url.is_empty() {
        return Err("one of --base-url or --endpoint is required".into());
    }
    Ok(Options { base_url, model, api_key, window, turn_timeout, keep, endpoint_type })
}

/// base_url, model_id, endpoint_type and api_key of a named endpoint in the
/// user's own config.
type EndpointFields = (String, String, Option<String>, Option<String>);

fn from_user_config(name: &str) -> Result<EndpointFields, String> {
    let path = std::env::var("FORGE_CONFIG_FILE")
        .map(PathBuf::from)
        .or_else(|_| {
            std::env::var("HOME").map(|h| PathBuf::from(h).join(".config/forge/config.toml"))
        })
        .map_err(|_| "cannot locate your config".to_string())?;
    let text = std::fs::read_to_string(&path)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;

    let mut found: Option<EndpointFields> = None;
    let mut names: Vec<String> = Vec::new();
    for block in text.split("[[models.endpoints]]").skip(1) {
        let block = block.split("\n[").next().unwrap_or(block);
        let value = |key: &str| -> Option<String> {
            for line in block.lines() {
                let line = line.trim();
                if let Some(rest) = line.strip_prefix(key) {
                    let rest = rest.trim_start();
                    if let Some(rest) = rest.strip_prefix('=') {
                        return Some(rest.trim().trim_matches('"').to_string());
                    }
                }
            }
            None
        };
        let Some(this) = value("name") else { continue };
        names.push(this.clone());
        if this == name {
            found = Some((
                value("base_url").unwrap_or_default(),
                value("model_id").unwrap_or_default(),
                value("endpoint_type"),
                value("api_key"),
            ));
        }
    }
    found.ok_or_else(|| format!("no endpoint called {name:?}. Configured: {names:?}"))
}

fn start(home: &Path, binary: &Path, options: &Options, label: &str) -> Option<harness::Agent> {
    if let Err(e) = harness::write_config(
        home,
        &options.base_url,
        &options.model,
        &options.api_key,
        options.window,
        &options.endpoint_type,
        label,
    ) {
        eprintln!("cannot write the fixture config: {e}");
        return None;
    }
    match harness::Agent::start(home, binary) {
        Ok(agent) => {
            let timeout = Duration::from_secs(options.turn_timeout);
            if agent.wait_for(&["init"], timeout, 0).is_none() {
                eprintln!("the agent never started; see {}/stderr.log", home.display());
                return None;
            }
            Some(agent)
        }
        Err(e) => {
            eprintln!("{e}");
            None
        }
    }
}

fn retention(home: &Path, binary: &Path, options: &Options) -> i32 {
    let Some(mut agent) = start(home, binary, options, "retention") else { return 1 };
    let timeout = Duration::from_secs(options.turn_timeout);

    println!("\n==> planting {} facts", FACTS.len());
    for fact in FACTS {
        let before = agent.frame_count();
        agent.send(fact.say);
        if agent.wait_for(&["done", "error", "cancelled"], timeout, before).is_none() {
            println!("    {} — turn never ended; stopping", fact.id);
            agent.stop();
            return 1;
        }
        println!("    {}", fact.id);
    }

    println!("\n==> filling the window until a compaction happens");
    let mut compacted = false;
    for turn in 0..40 {
        let before = agent.frame_count();
        agent.send(FILLER);
        if agent.wait_for(&["done", "error", "cancelled"], timeout, before).is_none() {
            println!("    turn {turn} never ended; stopping");
            break;
        }
        if let Some(log) = harness::session_log(home) {
            if log.contains("compaction_commit") {
                compacted = true;
                println!("    compacted after {} filler turn(s)", turn + 1);
                break;
            }
        }
    }

    let transcript = agent.transcript();
    agent.stop();

    if !compacted {
        println!(
            "\n!!! no compaction happened, so there is nothing to measure. Lower \
             --window, or check the endpoint reports usage."
        );
        return 1;
    }

    let Some(log) = harness::session_log(home) else {
        println!("\n!!! no session log to read the summary out of");
        return 1;
    };
    let Some(summary) = harness::summary_after_compaction(&log) else {
        println!("\n!!! the log has no compaction record to read forward from");
        return 1;
    };
    report(&summary, &transcript)
}

fn report(summary: &str, transcript: &str) -> i32 {
    println!("\n==> what survived, by category\n");
    let mut kept = 0;
    let mut lost: Vec<&Fact> = Vec::new();
    for fact in FACTS {
        let survived = (fact.check)(summary);
        println!(
            "  {:<4} {:<34} {}",
            if survived { "keep" } else { "LOST" },
            fact.category,
            fact.id
        );
        if survived {
            kept += 1;
        } else {
            lost.push(fact);
        }
    }

    println!("\n  {kept} of {} kept", FACTS.len());
    if !lost.is_empty() {
        println!("\n==> why each loss matters\n");
        for fact in &lost {
            println!("  {}", fact.category);
            println!("      {}", fact.why);
        }
    }

    // The number is not the point; the categories are. Said out loud so a run
    // is not read as a score.
    println!(
        "\nRead the categories, not the total: losing every exact identifier is a\n\
         different defect from losing every open question, and they have different\n\
         fixes. {} frames of transcript were produced.",
        transcript.lines().count()
    );
    0
}

const TASK: &str = "Build a tiny stack-based virtual machine in Rust, from scratch, in \
    this directory. Hard rule for the whole task: no third-party crates. Standard \
    library only, and if you need something a crate would give you, write it. Work in \
    `src/`, one concern per file: a Value type the stack holds, an Op enum, a parser \
    from text to a program, and an interpreter loop. Build it with cargo as you go and \
    fix what does not compile.";

fn real_work(home: &Path, binary: &Path, options: &Options) -> i32 {
    let Some(mut agent) = start(home, binary, options, "real-work") else { return 1 };
    let timeout = Duration::from_secs(options.turn_timeout);
    let workspace = home.join("workspace");

    println!("\n==> giving it a real task and letting the context fill");
    let before = agent.frame_count();
    agent.send(TASK);
    if agent.wait_for(&["done", "error", "cancelled"], timeout, before).is_none() {
        println!("    the first turn never ended");
        agent.stop();
        return 1;
    }

    let mut compacted = false;
    for turn in 0..40 {
        let before = agent.frame_count();
        agent.send("Carry on with the next piece, and build it.");
        if agent.wait_for(&["done", "error", "cancelled"], timeout, before).is_none() {
            println!("    turn {turn} never ended; stopping");
            break;
        }
        if let Some(log) = harness::session_log(home) {
            if log.contains("compaction_commit") {
                compacted = true;
                println!("    compacted after {} turn(s) of work", turn + 1);
                break;
            }
        }
    }
    agent.stop();

    if !compacted {
        println!("\n!!! no compaction happened, so there is nothing to measure");
        return 1;
    }
    let Some(log) = harness::session_log(home) else { return 1 };
    let Some(summary) = harness::summary_after_compaction(&log) else { return 1 };

    // What it really did, from the disk rather than from its own account of it.
    let mut files: Vec<String> = Vec::new();
    collect_sources(&workspace.join("src"), &workspace, &mut files);
    files.sort();

    let mut identifiers: Vec<String> = Vec::new();
    for file in &files {
        if let Ok(text) = std::fs::read_to_string(workspace.join(file)) {
            for line in text.lines() {
                let line = line.trim();
                for prefix in ["pub fn ", "fn ", "pub struct ", "struct ", "pub enum ", "enum "] {
                    if let Some(rest) = line.strip_prefix(prefix) {
                        let name: String = rest
                            .chars()
                            .take_while(|c| c.is_alphanumeric() || *c == '_')
                            .collect();
                        if name.len() > 2 && !identifiers.contains(&name) {
                            identifiers.push(name);
                        }
                        break;
                    }
                }
            }
        }
    }
    identifiers.sort();

    println!("\n==> files it created, against the files its summary names\n");
    let mut named_files = 0;
    for file in &files {
        let named = summary.contains(file.as_str());
        println!("  {:<4} {file}", if named { "name" } else { "MISS" });
        if named {
            named_files += 1;
        }
    }
    println!("\n  {named_files} of {} files named", files.len());

    println!("\n==> identifiers it defined, against the ones its summary names\n");
    let mut named_ids = 0;
    for id in &identifiers {
        let named = summary.contains(id.as_str());
        if named {
            named_ids += 1;
        }
    }
    println!("  {named_ids} of {} identifiers named", identifiers.len());
    for id in identifiers.iter().filter(|i| !summary.contains(i.as_str())).take(15) {
        println!("  MISS {id}");
    }

    // Whether the build state it reports matches the build state on disk.
    let builds = std::process::Command::new("cargo")
        .arg("build")
        .current_dir(&workspace)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    let claims_builds = lower_has_any(&summary, &["compiles", "builds", "cargo build succeeds"]);
    println!("\n==> build state\n");
    println!("  on disk:          {}", if builds { "builds" } else { "does not build" });
    println!("  summary suggests: {}", if claims_builds { "builds" } else { "no claim" });
    if claims_builds && !builds {
        println!("  MISMATCH — the summary would have a resumed session believe the \
                  tree compiles when it does not.");
    }

    println!(
        "\nA summary that says \"implemented the opcode dispatch\" while the file it \
         was\nwritten in goes unnamed is a summary that cannot be resumed from."
    );
    0
}

fn collect_sources(dir: &Path, root: &Path, out: &mut Vec<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for entry in entries.filter_map(Result::ok) {
        let path = entry.path();
        if path.is_dir() {
            collect_sources(&path, root, out);
        } else if path.extension().map(|e| e == "rs").unwrap_or(false) {
            if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
}
