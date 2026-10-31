// SPDX-License-Identifier: Apache-2.0
use anyhow::Result;

use super::conversation_log::ConversationLog;
use super::log_types::CompactionSummary;
use crate::api::{ApiClient, Message};

/// Default number of recent messages to keep after compaction.
const ROLLING_WINDOW_SIZE: usize = 20;

/// Told to the model immediately after a compaction.
///
/// Addressed to the specific way compaction used to end a turn: the summary
/// reads as a report, and a report invites another report.
/// Said after a compaction, with the path to the full record filled in.
///
/// The path is the part that was missing. A summary is lossy by construction,
/// and the thing it replaced is still sitting on disk — so an agent that needs
/// an exact error message, a command's output, or something the user said
/// three hours ago can go and read it instead of guessing or asking. Nothing
/// told it that, and nothing told it where. The log has always known its own
/// path; it was simply never passed on.
fn continue_after_compaction(log_path: &str) -> String {
    format!(
        "[System: The conversation above was condensed to free up context. This is the \
         middle of your work, not the end of it, and nobody has asked you for a status \
         update.\n\
         \n\
         Carry on from \"Current state\" toward \"Next actions\" by calling the tools you \
         need. Do not restate the summary, do not describe what you were doing, and do \
         not ask whether to continue — the summary exists so that you can continue \
         without being told again. Reply to the user only when the work is finished or \
         you are genuinely blocked.\n\
         \n\
         The summary is lossy; the conversation it replaced is not gone. The full \
         record of this session, every message and every tool result verbatim, is at \
         {log_path} — one JSON object per line. If you need an exact error, a command's \
         output, or something the user said earlier, read that file rather than \
         reconstructing it from the summary or asking them to repeat it.]"
    )
}
const ROLLING_PLAN_MARKER: &str = "[Forge rolling-window approved plan]";

/// Perform compaction: call the LLM to summarize messages, write JSONL markers,
/// and return the new in-memory history (system + policy + summary + rolling window).
///
/// When `keep_rolling_window` is true (default for same-model compaction), the
/// last ROLLING_WINDOW_SIZE messages are appended after the summary. When false
/// (used when switching to a small-context model), only the system prompt and
/// compaction summary are kept so the result fits tight context budgets.
/// Marks a handoff the agent wrote itself, so the log and the UI can tell it
/// apart from a summariser's structured output.
pub(crate) const HANDOFF_MARKER: &str = "[Handoff, written by me before my context was replaced]";

/// Ask the agent to write its own handoff, in its own conversation.
///
/// `Ok(None)` when it declined to produce usable prose, which is the signal to
/// fall back to the external summariser rather than compact on nothing.
///
/// The history is sent as it is — no rendering, no truncation. That is the
/// point, and it is also why this only works when the history still fits: the
/// caller checks that before asking. A conversation already past the window
/// cannot ask itself anything, and that is exactly what the chunked
/// summariser is for.
pub(crate) async fn write_own_handoff(
    client: &ApiClient,
    model_id: &str,
    history: &[Message],
) -> Result<Option<String>> {
    let mut asked: Vec<Message> = history.to_vec();
    asked.push(Message::system(HANDOFF_REQUEST));

    // No tools. The instruction is "write this"; a model holding tools will
    // sometimes go and do more work first, which is sensible of it and the
    // wrong moment.
    let response = client
        .chat(model_id, &asked, &[])
        .await
        .map_err(|e| anyhow::anyhow!("handoff call failed: {e}"))?;

    let text = response
        .choices
        .first()
        .and_then(|c| c.message.content.clone())
        .unwrap_or_default();

    // Short enough to be an acknowledgement rather than a handoff — "Okay, I
    // will continue" is not a record of anything, and compacting onto it would
    // throw the session away for nothing.
    let trimmed = text.trim();
    if trimmed.chars().count() < 200 {
        return Ok(None);
    }
    Ok(Some(format!("{HANDOFF_MARKER}\n\n{trimmed}")))
}

/// What the agent is asked, in its own conversation, when it is time to compact.
///
/// This is the whole of the continuation approach. Rather than rendering the
/// history into text and handing it to a stranger — a second call whose system
/// prompt is "You are a helpful assistant", with no tools, no notes, and a
/// transcript truncated to 500 characters a message — the agent is asked to
/// write its own handoff, in the conversation it is already having.
///
/// Three failure classes stop existing rather than being mitigated:
///
///   * No transcript rendering, so no per-message truncation. It sees the
///     actual messages, because they are its own.
///   * No summariser schema, so there is nothing to echo back. A model that
///     parroted the requested JSON had that stored as the session's record.
///   * Prose rather than JSON, so there is no parse to fail. An otherwise
///     excellent summary was being discarded over one field's shape.
///
/// And it knows what it was doing, because it is the thing that was doing it:
/// its own system prompt, its notes, its todo list, and the actual decisions
/// rather than a paraphrase of a truncated rendering of them.
///
/// Tools are withheld for this one call. Asked to write a handoff with tools
/// available, a model will sometimes go and do more work instead — which is
/// reasonable behaviour and the wrong moment for it.
const HANDOFF_REQUEST: &str = "\
[System: Your context is nearly full, so this conversation is about to be \
replaced by a shorter one. Before that happens, write the handoff that your \
own continuation will wake up to. Everything not in your handoff and not in \
the last few messages is gone from your context — though the full transcript \
stays on disk and you will be told where.\n\
\n\
Write it for yourself, not as a report for the user. Nobody is reading this \
but you. Include, in whatever shape serves it:\n\
\n\
- What you are trying to accomplish, and any constraint or rule the user \
  stated — in their words, not paraphrased. A rule you paraphrase is a rule \
  you will break.\n\
- Exact things: file paths, identifiers, commands, numbers, versions. A \
  path you approximate is a path you cannot open.\n\
- What you have already established, and what you tried that did not work \
  and why. The second is the more valuable: without it you will repeat the \
  attempt and mistake it for progress.\n\
- Decisions taken and the reasoning, so they are not relitigated.\n\
- Anything still undecided, marked as undecided rather than silently \
  resolved.\n\
- What you were in the middle of, precisely enough to resume mid-step.\n\
\n\
Be as long as the material needs. Do not call any tool; write the handoff as \
your reply. Do not address the user, do not ask whether to continue, and do \
not treat this as a stopping point — it is not one.]";

/// What a compaction produced, and whether its summary is trustworthy.
pub struct CompactionOutcome {
    pub history: Vec<Message>,
    /// The summary could not be parsed, so what it holds is the model's prose
    /// rather than a structured record. Carried out so the caller does not
    /// report a clean compaction over a degraded one.
    pub degraded: bool,
}

pub async fn perform_compaction(
    client: &ApiClient,
    model_id: &str,
    history: &[Message],
    system_prompt: &str,
    log: &mut ConversationLog,
    keep_rolling_window: bool,
) -> Result<CompactionOutcome> {
    let messages_before = history.len();

    // Write compaction_start marker
    log.log_compaction_start(messages_before)?;

    // Build the summarizer prompt from the messages being compacted
    let summary = generate_structured_summary(client, model_id, history).await?;

    // Write the summary to the log
    log.log_compaction_summary(summary.clone())?;

    let degraded = summary_is_degraded(&summary);
    let log_path = log.path().to_string_lossy().to_string();
    let new_history =
        rebuild_history(
            system_prompt,
            &summary.to_context_string(),
            history,
            keep_rolling_window,
            &log_path,
        );

    let messages_after = new_history.len();
    // The window is whatever came after the system prompt and the summary.
    let rolling_window = messages_after.saturating_sub(2);

    // Write compaction_commit marker
    log.log_compaction_commit(messages_after, rolling_window)?;

    Ok(CompactionOutcome { history: new_history, degraded })
}

/// Assemble what the model sees after a compaction.
///
/// Separate from `perform_compaction` so it can be tested without a model
/// call — the ordering here is the whole behaviour, and it was wrong.
pub(crate) fn rebuild_history(
    system_prompt: &str,
    summary_text: &str,
    history: &[Message],
    keep_rolling_window: bool,
    log_path: &str,
) -> Vec<Message> {
    let mut new_history = Vec::new();

    // 1. System prompt (static)
    new_history.push(Message::system(system_prompt));

    // 2. The summary, as something the model said.
    new_history.push(Message::assistant(summary_text));

    // 3. Rolling window of recent messages (skip system prompt)
    if keep_rolling_window {
        let non_system: Vec<&Message> = history.iter().filter(|m| m.role != "system").collect();
        new_history.extend(valid_recent_window(&non_system, ROLLING_WINDOW_SIZE));
    }

    // 4. What to do next, said plainly, and last so it is the most recent
    //    instruction in the window.
    //
    //    Compaction happens mid-turn, between model calls, and the very next
    //    thing that happens is the model being asked for its next move. What
    //    it had just "said" was a status report — goal, work completed,
    //    current state, next actions — and the natural continuation of a
    //    status report is more talking. So a compaction could end the work:
    //    the model would describe what it had been doing and stop, having
    //    been interrupted by its own summary and read it as a handoff.
    //
    //    Nothing about the summary is wrong; it is the wrong *last word*.
    //    This is the last word instead.
    new_history.push(Message::system(&continue_after_compaction(log_path)));

    new_history
}

/// Use the LLM to generate a structured summary of the conversation so far.
/// This calls the model with tools disabled and a specific summarizer prompt.
pub(crate) async fn generate_structured_summary(
    client: &ApiClient,
    model_id: &str,
    history: &[Message],
) -> Result<CompactionSummary> {
    // Build a condensed transcript of the conversation for the summarizer
    let transcript = build_transcript(history);

    let chunks = split_transcript(&transcript, CHUNK_CHARS, MAX_CHUNKS);
    if chunks.len() > 1 {
        return summarize_in_chunks(client, model_id, &chunks).await;
    }

    let summarizer_prompt = format!(
        r#"You are a conversation summarizer for a coding agent. Below is a transcript of a coding session.
Your job is to produce a structured JSON summary that will replace the old messages in the agent's context.

The summary MUST be valid JSON with exactly these fields:
{{
  "goal": "what the user is trying to accomplish",
  "repo_map": ["key files and what they do"],
  "work_completed": ["list of completed work items"],
  "current_state": "what's working, what's failing, what's next",
  "commands_run": ["commands and their outcomes"],
  "decisions": ["architectural or implementation decisions made"],
  "next_actions": ["what should happen next"],
  "pitfalls": ["things to avoid or known issues"]
}}

Respond with ONLY the JSON object, no markdown fences, no explanation.

TRANSCRIPT:
{}"#,
        transcript
    );

    // Call the model with no tools (pure text generation)
    let response = client
        .chat_simple(model_id, &summarizer_prompt)
        .await
        .map_err(|e| anyhow::anyhow!("Summarizer LLM call failed: {}", e))?;

    // Parse the JSON response
    parse_summary_response(&response)
}

/// Summarize a transcript too large for one call: summarize each piece, then
/// merge the pieces into one summary.
///
/// Every chunk is seen by the model. That is the whole point — the previous
/// implementation made exactly one call and simply deleted whatever did not
/// fit, so a decision taken in the middle of a session was not condensed, it
/// was gone, and the model was left to infer the gap. Observed inventing a
/// range of results it had never been shown.
async fn summarize_in_chunks(
    client: &ApiClient,
    model_id: &str,
    chunks: &[String],
) -> Result<CompactionSummary> {
    let total = chunks.len();
    let mut parts: Vec<CompactionSummary> = Vec::new();
    let mut failed = 0usize;

    for (i, chunk) in chunks.iter().enumerate() {
        let prompt = format!(
            r#"You are summarizing part {} of {} of a coding session transcript, in order.
This part will be merged with the others, so summarize only what is in it and do
not speculate about what came before or after.

Preserve verbatim, wherever they appear: decisions and the reasoning behind
them, constraints and rules the user stated, exact file paths, identifiers,
commands, and numeric results. These are what the agent will have left.

The summary MUST be valid JSON with exactly these fields:
{{
  "goal": "what the user is trying to accomplish, as far as this part shows",
  "repo_map": ["key files and what they do"],
  "work_completed": ["completed work items"],
  "current_state": "what is working, what is failing",
  "commands_run": ["commands and their outcomes"],
  "decisions": ["decisions made, and why"],
  "next_actions": ["what should happen next"],
  "pitfalls": ["things to avoid or known issues"]
}}

Respond with ONLY the JSON object, no markdown fences, no explanation.

TRANSCRIPT PART {} OF {}:
{}"#,
            i + 1,
            total,
            i + 1,
            total,
            chunk
        );
        match client.chat_simple(model_id, &prompt).await {
            Ok(response) => match parse_summary_response(&response) {
                Ok(summary) => parts.push(summary),
                Err(_) => failed += 1,
            },
            // One bad chunk must not lose the rest: a failure here costs the
            // detail of one part, where returning early would cost the whole
            // conversation and leave the caller running unsummarized.
            Err(_) => failed += 1,
        }
    }

    if parts.is_empty() {
        anyhow::bail!("every summarizer call failed ({total} parts)");
    }
    let mut merged = merge_summaries(parts);
    if failed > 0 {
        merged.pitfalls.push(format!(
            "{failed} of {total} parts of this conversation could not be summarized; \
             detail from those parts is missing"
        ));
    }
    Ok(merged)
}

/// Fold per-chunk summaries into one, in order.
///
/// Deliberately mechanical rather than another model call: the list fields are
/// the facts worth keeping, and a second pass over them is another chance to
/// drop one. Duplicates are removed because chunks overlap in subject matter,
/// not because either copy is wrong.
fn merge_summaries(parts: Vec<CompactionSummary>) -> CompactionSummary {
    fn dedup(items: Vec<String>) -> Vec<String> {
        let mut seen = std::collections::HashSet::new();
        items
            .into_iter()
            .filter(|s| !s.trim().is_empty() && seen.insert(s.trim().to_lowercase()))
            .collect()
    }

    let goal = parts
        .iter()
        .map(|p| p.goal.trim())
        .find(|g| !g.is_empty())
        .unwrap_or_default()
        .to_string();
    // The last part that said anything: state is the one field where the newest
    // account supersedes the older ones rather than adding to them.
    let current_state = parts
        .iter()
        .rev()
        .map(|p| p.current_state.trim())
        .find(|s| !s.is_empty())
        .unwrap_or_default()
        .to_string();
    // Likewise next actions: what to do next is whatever was outstanding at the
    // end, not everything that was ever outstanding.
    let next_actions = parts
        .iter()
        .rev()
        .find(|p| !p.next_actions.is_empty())
        .map(|p| p.next_actions.clone())
        .unwrap_or_default();

    CompactionSummary {
        goal,
        repo_map: dedup(parts.iter().flat_map(|p| p.repo_map.clone()).collect()),
        work_completed: dedup(parts.iter().flat_map(|p| p.work_completed.clone()).collect()),
        current_state,
        commands_run: dedup(parts.iter().flat_map(|p| p.commands_run.clone()).collect()),
        decisions: dedup(parts.iter().flat_map(|p| p.decisions.clone()).collect()),
        next_actions: dedup(next_actions),
        pitfalls: dedup(parts.iter().flat_map(|p| p.pitfalls.clone()).collect()),
    }
}

/// Build a condensed text transcript from the message history.
/// The conversation, rendered for a summariser that cannot see the real
/// messages.
///
/// Nothing is truncated here any more. Every message used to be cut to 500
/// characters, tool results to 300 and tool-call arguments to 200 — which
/// meant the summariser could not see most of what it was summarising, and
/// hit hardest exactly where the information lives in a coding session. A
/// compiler error, a file's contents, a test's output: all three are longer
/// than 300 characters and all three were arriving as their first sentence.
///
/// Those limits predate chunking. They come from the initial release, when
/// this was one call with one prompt and the only way to bound it was to cut
/// each message. `split_transcript` bounds it properly now, by splitting
/// across calls and *growing* the chunks rather than dropping material — so
/// the per-message cut stopped being the thing holding the prompt down and
/// became a second, invisible lossy step underneath the fix that was supposed
/// to have removed the first. The commit that added chunking is called
/// "summarize the whole conversation, not 12,000 characters of it"; this is
/// the rest of that.
fn build_transcript(history: &[Message]) -> String {
    let mut transcript = String::new();

    for msg in history {
        let role = &msg.role;
        let content = msg.content.as_deref().unwrap_or("");

        match role.as_str() {
            "system" => {
                // Skip system prompt in transcript (it's static)
                continue;
            }
            "user" => {
                transcript.push_str(&format!("[USER]: {content}\n"));
            }
            "assistant" => {
                if let Some(ref tool_calls) = msg.tool_calls {
                    for tc in tool_calls {
                        transcript.push_str(&format!(
                            "[ASSISTANT calls {}]: {}\n",
                            tc.function.name, tc.function.arguments
                        ));
                    }
                }
                if !content.is_empty() {
                    transcript.push_str(&format!("[ASSISTANT]: {content}\n"));
                }
            }
            "tool" => {
                let name = msg.name.as_deref().unwrap_or("unknown");
                transcript.push_str(&format!("[TOOL {name}]: {content}\n"));
            }
            _ => {}
        }
    }

    // Returned whole. This used to keep only the first and last 6,000
    // characters and delete everything between, which for a long session meant
    // the summarizer saw well under 1% of the conversation — measured at
    // 12,000 characters out of 1,750,130 on a real 44 MB session. Anything
    // decided in the middle was not summarized, it was discarded, and the
    // summary that replaced the conversation was written by a model that had
    // never seen it. Splitting the work is `split_transcript`'s job now.
    transcript
}

/// Characters of transcript per summarizer call.
///
/// Each chunk plus the prompt around it has to fit comfortably in the
/// summarizer's own context — that call is made when the conversation is
/// already near the limit, so it cannot be generous. At roughly four
/// characters per token this is about 30k tokens of transcript per call.
const CHUNK_CHARS: usize = 120_000;

/// Most summarizer calls one compaction will make.
///
/// A bound is needed or a huge session would fan out into an unbounded number
/// of requests. When it is hit the chunks are made bigger rather than dropped,
/// so coverage stays complete and only resolution suffers — the opposite of
/// the previous behaviour, which kept full resolution over 0.7% of the
/// material and silently lost the rest.
const MAX_CHUNKS: usize = 12;

/// Split a transcript into summarizable pieces, on line boundaries so a
/// message is never cut in half between chunks.
fn split_transcript(transcript: &str, chunk_chars: usize, max_chunks: usize) -> Vec<String> {
    if transcript.is_empty() {
        return Vec::new();
    }
    // Grow the chunk rather than drop material once the call budget is reached.
    let needed = transcript.len().div_ceil(chunk_chars.max(1));
    let size = if needed > max_chunks {
        // Plus the longest line: chunks are packed on line boundaries, so each
        // one stops a little short of the target and an even division would
        // spill into one extra chunk.
        let longest = transcript.lines().map(|l| l.len() + 1).max().unwrap_or(0);
        transcript.len().div_ceil(max_chunks.max(1)) + longest
    } else {
        chunk_chars
    };

    let mut out = Vec::new();
    let mut current = String::new();
    for line in transcript.lines() {
        // A single line longer than the chunk still goes in on its own rather
        // than being split: the per-message caps above already bound it.
        if !current.is_empty() && current.len() + line.len() + 1 > size {
            out.push(std::mem::take(&mut current));
        }
        current.push_str(line);
        current.push('\n');
    }
    if !current.is_empty() {
        out.push(current);
    }
    out
}

/// Parse the LLM's JSON response into a CompactionSummary.
/// Handles cases where the model wraps JSON in markdown fences.
/// The placeholder text in the summariser prompts.
///
/// A model that does not understand the instruction sometimes echoes the
/// schema back instead of filling it in — and because the schema shown in the
/// prompt is itself valid JSON, that parses cleanly and is accepted as the
/// session's record. Observed against a local 16B model, which produced
/// exactly this and had it committed to the log:
///
///   decisions:      ["architectural or implementation decisions made"]
///   next_actions:   ["what should happen next"]
///   work_completed: ["list of completed work items"]
///
/// Nothing caught it, because a parroted schema is well-formed. These are the
/// strings to recognise, trimmed and lowercased at the comparison.
const PLACEHOLDERS: [&str; 12] = [
    "what the user is trying to accomplish",
    "what the user is trying to accomplish, as far as this part shows",
    "key files and what they do",
    "list of completed work items",
    "what's working, what's failing, what's next",
    "what is working, what is failing",
    "commands and their outcomes",
    "architectural or implementation decisions made",
    "what should happen next",
    "things to avoid or known issues",
    "completed work items",
    "decisions made",
];

fn is_placeholder(value: &str) -> bool {
    let v = value.trim().trim_matches('"').to_lowercase();
    PLACEHOLDERS.iter().any(|p| v == *p)
}

/// Strip echoed schema text, and say whether anything of substance was left.
///
/// Returns `false` when the summary was *only* the schema — at which point it
/// is not a thin summary, it is no summary, and treating it as one puts a
/// conversation's record beyond recovery while reporting success.
fn strip_placeholders(summary: &mut CompactionSummary) -> bool {
    if is_placeholder(&summary.goal) {
        summary.goal.clear();
    }
    if is_placeholder(&summary.current_state) {
        summary.current_state.clear();
    }
    for list in [
        &mut summary.repo_map,
        &mut summary.work_completed,
        &mut summary.commands_run,
        &mut summary.decisions,
        &mut summary.next_actions,
        &mut summary.pitfalls,
    ] {
        list.retain(|item| !is_placeholder(item));
    }
    !summary.goal.trim().is_empty()
        || !summary.current_state.trim().is_empty()
        || !summary.work_completed.is_empty()
        || !summary.decisions.is_empty()
        || !summary.next_actions.is_empty()
}

fn parse_summary_response(response: &str) -> Result<CompactionSummary> {
    let cleaned = response.trim();

    // Strip markdown code fences if present
    let json_str = if cleaned.starts_with("```") {
        let inner = cleaned
            .trim_start_matches("```json")
            .trim_start_matches("```")
            .trim_end_matches("```")
            .trim();
        inner
    } else {
        cleaned
    };

    // Try to parse as CompactionSummary
    match serde_json::from_str::<CompactionSummary>(json_str) {
        Ok(mut summary) => {
            // Well-formed is not the same as useful. The schema in the prompt
            // is valid JSON, so a model that echoes it back parses perfectly
            // and would be stored as the conversation's record.
            if strip_placeholders(&mut summary) {
                Ok(summary)
            } else {
                Ok(CompactionSummary {
                    goal: "The summariser returned the requested schema rather than a \
                           summary of the conversation, so there is no usable record of \
                           what came before this point."
                        .to_string(),
                    repo_map: Vec::new(),
                    work_completed: Vec::new(),
                    // The raw reply is deliberately *not* kept here, unlike the
                    // unparseable case below. There it is prose about the
                    // session and worth everything; here it is the schema, so
                    // embedding it would put "architectural or implementation
                    // decisions made" in front of the agent as though it were
                    // a decision someone took.
                    current_state: "(unstructured summary, the model echoed the schema \
                                     back instead of summarising; nothing was recorded)"
                        .to_string(),
                    commands_run: Vec::new(),
                    decisions: Vec::new(),
                    next_actions: Vec::new(),
                    pitfalls: vec![
                        "The previous compaction produced no summary. Treat everything \
                         before this point as unknown rather than as not having happened, \
                         and read the session log if you need it."
                            .to_string(),
                    ],
                })
            }
        }
        Err(e) => {
            // The summary is the only record of everything it replaces, so a
            // parse failure must not quietly become an empty one.
            //
            // It used to: the fallback kept 500 characters of the raw reply in
            // `current_state`, emptied every other field, and returned `Ok` —
            // so the caller reported "[Context compacted to save tokens]" over
            // a summary that had thrown the session away. The usual cause is
            // the reply being cut off by the output budget, which is why the
            // budget is now raised for these calls, but a model can also
            // simply not produce the JSON asked for.
            //
            // So: keep the whole reply rather than a fragment. Unparsed prose
            // describing the session is worth far more than a well-formed
            // record of having lost it, and `fit_history_to_window` will
            // shorten it if it is genuinely too large.
            Ok(CompactionSummary {
                goal: "A summary was produced but could not be read as structured JSON. \
                       Its text is under `current_state`; treat that as the record of \
                       the conversation so far."
                    .to_string(),
                repo_map: Vec::new(),
                work_completed: Vec::new(),
                current_state: format!("(unstructured summary, parse error: {e})\n\n{json_str}"),
                commands_run: Vec::new(),
                decisions: Vec::new(),
                next_actions: Vec::new(),
                pitfalls: vec![
                    "The previous compaction summary could not be parsed. What is in \
                     `current_state` is the model's own prose, not a structured record, \
                     so treat gaps in it as unknown rather than as nothing having \
                     happened."
                        .to_string(),
                ],
            })
        }
    }
}

/// Whether a summary is the degraded form produced when the reply could not be
/// parsed, so the caller can say so instead of reporting a clean compaction.
pub(crate) fn summary_is_degraded(summary: &CompactionSummary) -> bool {
    summary.current_state.starts_with("(unstructured summary")
}

/// Check if compaction should be triggered based on context saturation.
/// Triggers when prompt tokens reach 100% of max context window.
/// The user is warned at 85% and encouraged to manually /compact before this.
/// Whether the conversation should be compacted before the next request.
///
/// `at_percent` is a fraction of the context window, not a ceiling. This used
/// to be `>= max_context_tokens`, i.e. 100%, which is an overflow rather than
/// a threshold: compaction only ran after a request had already been built
/// oversized, and the summarizer call that follows — which needs context of
/// its own — was made at the exact moment there was none left.
/// A compaction failure in one readable clause.
///
/// The raw error is a provider message with a JSON body inside it. Interpolated
/// into a notice it came to 278 characters and wrapped to four lines of
/// `{"error":{"code":...}}` — the same unreadable shape as the `{"type":"resp…`
/// error that was fixed a day earlier, reintroduced by putting an error
/// straight into a sentence. The body goes to the log; the notice gets the
/// reason.
pub fn short_failure_reason(error: &str) -> String {
    if let Some(code) = crate::api::client::provider_refusal(error) {
        return format!("the provider refused the request ({code})");
    }
    // Otherwise the first clause, without the JSON. Providers put the useful
    // part first and the payload after a colon.
    let head = error
        .split(&['{', '\n'][..])
        .next()
        .unwrap_or(error)
        .trim()
        .trim_end_matches(':')
        .trim();
    const LIMIT: usize = 90;
    if head.chars().count() <= LIMIT {
        return head.to_string();
    }
    let cut: String = head.chars().take(LIMIT).collect();
    format!("{}…", cut.trim_end())
}

pub fn should_compact(last_prompt_tokens: u32, max_context_tokens: usize, at_percent: u8) -> bool {
    if max_context_tokens == 0 {
        return false;
    }
    // A nonsensical setting should not disable compaction entirely, so it is
    // clamped rather than trusted: 0 would compact on every turn, and anything
    // over 100 restores the overflow behaviour this replaced.
    let pct = at_percent.clamp(10, 95) as u64;
    let limit = (max_context_tokens as u64 * pct) / 100;
    last_prompt_tokens as u64 >= limit
}

/// Emergency rolling window: drop oldest non-system messages until the estimated
/// token count is under the target. Uses the actual reported token count as the
/// starting point so it handles sudden jumps above the limit correctly.
/// Returns the number of messages dropped.
pub fn apply_rolling_window(
    history: &mut Vec<Message>,
    max_context_tokens: usize,
    actual_prompt_tokens: u32,
    tokens_per_message: u32,
) -> usize {
    let target_tokens = (max_context_tokens as f64 * 0.80) as usize;
    let mut dropped = 0;

    // A message with no text still costs something on the wire (a tool call is
    // its name and arguments), so an absent body is charged a nominal size
    // rather than nothing.
    let msg_chars = |m: &Message| m.content.as_ref().map_or(400, |c| c.len());
    let total_chars: usize = history.iter().map(&msg_chars).sum();

    // Use server-reported token count as ground truth; fall back to char estimate
    let mut current_tokens = if actual_prompt_tokens > 0 {
        actual_prompt_tokens as usize
    } else {
        total_chars / 4
    };

    // What one dropped message is worth, in the same units as `current_tokens`.
    //
    // This used to subtract `tokens_per_message` — the *marginal* cost measured
    // across the last two turns — from a total that is the server's real count.
    // Those are not the same measure. A session that has just exchanged a few
    // short messages reports a small marginal cost, while the messages at the
    // front of the history, which are the ones dropped, are the large ones:
    // tool results and file dumps. Shedding 20k tokens then looked like it
    // needed hundreds of drops, and the loop emptied the transcript instead of
    // trimming it — observed as context falling from about 90% to about 11% in
    // one step, with the agent left no memory of what it had been doing.
    //
    // So each message is charged its own size, converted at the ratio the real
    // total implies, with the marginal figure kept only as a floor.
    let per_msg_floor = tokens_per_message.max(50) as usize;
    let tokens_per_char = if total_chars > 0 && actual_prompt_tokens > 0 {
        actual_prompt_tokens as f64 / total_chars as f64
    } else {
        0.25 // the usual English rule of thumb, when there is nothing better
    };
    let cost_of = |m: &Message| {
        ((msg_chars(m) as f64 * tokens_per_char).ceil() as usize).max(per_msg_floor)
    };

    loop {
        if current_tokens <= target_tokens || history.len() <= 2 {
            break;
        }
        if let Some(idx) = history.iter().position(|m| m.role != "system") {
            if history[idx].role != "tool" && conversational_anchor_count(history) <= 1 {
                break;
            }
            let end = context_unit_end(history, idx);
            let removed = end.saturating_sub(idx).max(1);
            let cost: usize = history[idx..end].iter().map(&cost_of).sum();
            history.drain(idx..end);
            current_tokens = current_tokens.saturating_sub(cost);
            dropped += removed;
        } else {
            break;
        }
    }

    dropped
}

/// Shorten a single tool result to `max_tokens`, keeping both ends.
///
/// Applied as the result enters the conversation, so no one call can put the
/// history over the window on its own. Returns the text unchanged when it
/// already fits, which is the overwhelming majority of results.
pub fn clamp_tool_result(tool_name: &str, result: &str, max_tokens: usize) -> String {
    let max_bytes = max_tokens.saturating_mul(4);
    if max_bytes == 0 || result.len() <= max_bytes {
        return result.to_string();
    }
    // The notice counts against the budget too, or the result comes back over
    // the cap it was supposed to be brought under.
    let notice = format!(
        "[{tool_name} returned {} bytes; shortened to fit the context window. \
         Read a specific range if you need the rest.]\n",
        result.len()
    );
    let room = max_bytes.saturating_sub(notice.len());
    format!("{notice}{}", elide_middle(result, room))
}

/// What `fit_history_to_window` had to do.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct FitReport {
    /// Messages removed from the front.
    pub dropped: usize,
    /// Messages whose content was shortened because dropping was not enough.
    pub truncated: usize,
}

impl FitReport {
    /// Whether the history is any smaller than it was. A retry is only worth
    /// making if something actually came off.
    pub fn changed(&self) -> bool {
        self.dropped > 0 || self.truncated > 0
    }
}

/// Roughly what a message costs, from its own text.
///
/// Deliberately independent of anything the server reported. This is used when
/// the server's number cannot be trusted — either because the request it
/// described was rejected, or because history has grown since — so taking that
/// number as the starting point is the mistake being corrected.
fn estimated_tokens(msg: &Message) -> usize {
    let content = msg.content.as_ref().map_or(0, |c| c.len());
    let calls = msg.tool_calls.as_ref().map_or(0, |cs| {
        cs.iter()
            .map(|tc| tc.function.name.len() + tc.function.arguments.len() + 32)
            .sum::<usize>()
    });
    // Four characters to a token, and never free: an empty tool message still
    // costs its role and id on the wire.
    ((content + calls) / 4).max(8)
}

/// The whole history's estimated cost.
pub fn estimate_history_tokens(history: &[Message]) -> usize {
    history.iter().map(estimated_tokens).sum()
}

/// Bring `history` down to `budget_tokens`, however far over it is.
///
/// Oldest context units go first, so what survives is the most recent
/// conversation — the part still being worked on. When dropping is not enough
/// on its own, the largest message left is shortened rather than the history
/// emptied: a single tool result can be many times the whole window (a
/// `read_file` on a large file has no cap), and no amount of dropping fixes
/// that when the oversized message is also the newest one.
///
/// Sized from the history's own text rather than from a reported token count.
/// The emergency path used to pass the count from the last *successful*
/// request, which is by definition the size before the thing that overflowed:
/// at 14x the window it read as comfortably under budget and shed nothing at
/// all, so the turn failed and the oversized message stayed in history, and
/// every turn after it failed the same way.
/// What `CompactionSummary::to_context_string` opens with.
///
/// Recognised here so the recovery trim does not throw the summary away.
/// Matching on text is not elegant; the alternative is a flag on `Message`,
/// which is a wire type shared with both clients.
pub(crate) const COMPACTION_SUMMARY_MARKER: &str = "[Compaction Summary]";

fn is_compaction_summary(message: &Message) -> bool {
    message
        .content
        .as_deref()
        .is_some_and(|c| c.starts_with(COMPACTION_SUMMARY_MARKER))
}

pub fn fit_history_to_window(history: &mut Vec<Message>, budget_tokens: usize) -> FitReport {
    let mut report = FitReport::default();
    if budget_tokens == 0 {
        return report;
    }

    // Drop oldest whole units while there is something droppable left.
    //
    // The compaction summary is not droppable. It sits immediately after the
    // system prompt, which made it the oldest non-system message and therefore
    // the *first* thing this loop threw away — so a compaction whose rolling
    // window was itself over budget paid for the summariser call and then
    // discarded its result, keeping raw recent messages instead. The agent was
    // left with the note saying the conversation had been condensed and none of
    // the condensation, which is strictly worse than not having compacted.
    //
    // It is also the wrong trade on its own terms: the summary is the
    // compressed form of everything this loop is about to delete, so of all
    // the messages here it is the one carrying the most per token.
    while estimate_history_tokens(history) > budget_tokens {
        let Some(idx) = history
            .iter()
            .position(|m| m.role != "system" && !is_compaction_summary(m))
        else {
            break;
        };
        // Keep the last user turn: an agent that cannot see what it was asked
        // is worse than one with a shortened transcript.
        if history[idx].role != "tool" && conversational_anchor_count(history) <= 1 {
            break;
        }
        let end = context_unit_end(history, idx);
        report.dropped += end.saturating_sub(idx).max(1);
        history.drain(idx..end);
    }

    // Still over: shorten the biggest thing left, repeatedly, since a history
    // can hold more than one oversized message.
    while estimate_history_tokens(history) > budget_tokens {
        let Some((idx, _)) = history
            .iter()
            .enumerate()
            .filter(|(_, m)| m.role != "system" && m.content.is_some())
            .max_by_key(|(_, m)| estimated_tokens(m))
        else {
            break;
        };

        let others: usize = history
            .iter()
            .enumerate()
            .filter(|(i, _)| *i != idx)
            .map(|(_, m)| estimated_tokens(m))
            .sum();
        let allowance = budget_tokens.saturating_sub(others);
        let before = estimated_tokens(&history[idx]);
        let content = history[idx].content.as_ref().expect("filtered on is_some");
        let shortened = elide_middle(content, allowance.saturating_mul(4));
        if shortened.len() >= content.len() {
            // Nothing more to give: the fixed costs alone exceed the budget.
            break;
        }
        history[idx].content = Some(shortened);
        report.truncated += 1;
        if estimated_tokens(&history[idx]) >= before {
            break;
        }
    }

    report
}

/// Shorten `text` to about `max_bytes`, keeping both ends.
///
/// The head and the tail are both worth keeping and for different reasons: a
/// file or a diff identifies itself at the top, while a command's verdict —
/// the error, the test count — is at the bottom. Cutting from one end only
/// would reliably lose one of the two. What was removed is said plainly, so
/// the model treats what it has as a fragment rather than the whole.
fn elide_middle(text: &str, max_bytes: usize) -> String {
    if text.len() <= max_bytes {
        return text.to_string();
    }
    let marker_room = 96;
    let keep = max_bytes.saturating_sub(marker_room);
    if keep < 200 {
        // No room to keep anything useful from both ends; say so and stop.
        return format!("[{} bytes of output omitted: no room left in context]", text.len());
    }
    let head_len = keep * 2 / 5;
    let tail_len = keep - head_len;
    let head_end = floor_char_boundary(text, head_len);
    let tail_start = ceil_char_boundary(text, text.len().saturating_sub(tail_len));
    let omitted = tail_start.saturating_sub(head_end);
    format!(
        "{}\n\n[... {} bytes omitted to fit the context window ...]\n\n{}",
        &text[..head_end],
        omitted,
        &text[tail_start..]
    )
}

/// `str::floor_char_boundary` is unstable, and slicing a multi-byte character
/// in half panics.
fn floor_char_boundary(s: &str, mut i: usize) -> usize {
    if i >= s.len() {
        return s.len();
    }
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn ceil_char_boundary(s: &str, mut i: usize) -> usize {
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i.min(s.len())
}

/// Retain the user-approved plan as non-droppable rolling-window context.
///
/// Unlike the old heuristic working-state anchor, this preserves only the plan
/// the model wrote and the user approved. Completed checklist/task lines are
/// pruned so the retained plan stays focused as the transcript rolls forward.
pub fn ensure_rolling_plan_context(history: &mut Vec<Message>, plan: &str) {
    let plan = prune_completed_plan_lines(plan, history);
    if plan.trim().is_empty() {
        remove_rolling_plan_context(history);
        return;
    }

    // Named, not numbered. A todo is identified by its own text now, so there
    // is one way to refer to it and it is the way a person would.
    let completion_instruction =
        "When every remaining plan task is complete, mark the todo named \"plan completed\" as done. \
         That marks this rolling-window session complete.";

    let state = format!(
        "{ROLLING_PLAN_MARKER}\n\
         Rolling-window continuity is driven by this approved plan. Follow the remaining tasks until complete or blocked. \
         Completed tasks may be omitted from this retained copy.\n\
         {completion_instruction}\n\n\
         Plan:\n{plan}"
    );

    if let Some(existing_idx) = history.iter().position(is_rolling_plan_context) {
        history[existing_idx] = Message::system(&state);
        return;
    }
    let insert_at = history
        .iter()
        .rposition(|msg| msg.role == "system")
        .map(|idx| idx + 1)
        .unwrap_or(0);
    history.insert(insert_at, Message::system(&state));
}

/// The planning-mode directive, matched by its opening words.
///
/// It is a system message inside the transcript rather than part of the system
/// prompt, so leaving plan mode has to take it back out. The flag alone is not
/// enough: the flag decides which tools are offered, the directive is what the
/// model actually reads, and clearing only the flag leaves the model told it
/// may not write anything while the one tool that would let it say so —
/// `exit_plan_mode` — is no longer on offer. That is a dead end with no move
/// out of it, and it is what a user hit.
pub const PLAN_MODE_DIRECTIVE_MARKER: &str = "PLAN MODE ACTIVE";

pub fn is_plan_mode_directive(msg: &Message) -> bool {
    msg.role == "system"
        && msg
            .content
            .as_deref()
            .is_some_and(|c| c.trim_start().starts_with(PLAN_MODE_DIRECTIVE_MARKER))
}

pub fn remove_plan_mode_directive(history: &mut Vec<Message>) {
    history.retain(|msg| !is_plan_mode_directive(msg));
}

pub fn remove_rolling_plan_context(history: &mut Vec<Message>) {
    history.retain(|msg| !is_rolling_plan_context(msg));
}

pub fn extract_rolling_plan_context(history: &[Message]) -> Option<String> {
    let content = history
        .iter()
        .find(|msg| is_rolling_plan_context(msg))?
        .content
        .as_deref()?;
    content
        .split_once("\nPlan:\n")
        .map(|(_, plan)| plan.trim().to_string())
        .filter(|plan| !plan.is_empty())
}

fn is_rolling_plan_context(msg: &Message) -> bool {
    msg.role == "system"
        && msg
            .content
            .as_deref()
            .is_some_and(|content| content.starts_with(ROLLING_PLAN_MARKER))
}

fn prune_completed_plan_lines(plan: &str, history: &[Message]) -> String {
    let completed = completed_task_texts(history);
    plan.lines()
        .filter(|line| !is_completed_plan_line(line, &completed))
        .collect::<Vec<_>>()
        .join("\n")
}

fn is_completed_plan_line(line: &str, completed: &[String]) -> bool {
    let trimmed = line.trim_start();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("- [x]")
        || lower.starts_with("* [x]")
        || lower.starts_with("+ [x]")
        || lower.contains(" status: done")
        || lower.contains(" status: completed")
    {
        return true;
    }

    let normalized_line = normalize_task_text(trimmed);
    completed.iter().any(|task| {
        !task.is_empty() && normalized_line.len() >= task.len() && normalized_line.contains(task)
    })
}

fn completed_task_texts(history: &[Message]) -> Vec<String> {
    let mut completed = Vec::new();
    for msg in history {
        if msg.role != "tool" || msg.name.as_deref() != Some("todo_write") {
            continue;
        }
        let Some(content) = msg.content.as_deref() else {
            continue;
        };
        for line in content.lines() {
            if let Some(task) = completed_todo_line_text(line) {
                let task = normalize_task_text(&task);
                if !task.is_empty() && !completed.contains(&task) {
                    completed.push(task);
                }
            }
        }
    }
    completed
}

fn completed_todo_line_text(line: &str) -> Option<String> {
    let lower = line.to_ascii_lowercase();
    if !(lower.contains(" done") || lower.contains("done:") || lower.contains("→ done")) {
        return None;
    }
    if let Some((_, task)) = line.split_once("done:") {
        return Some(task.trim().to_string());
    }
    if let Some((task, _)) = line.split_once("→ done") {
        return Some(task.trim().to_string());
    }
    Some(line.trim().to_string())
}

fn normalize_task_text(value: &str) -> String {
    value
        .chars()
        .map(|ch| {
            if ch.is_ascii_alphanumeric() {
                ch.to_ascii_lowercase()
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn conversational_anchor_count(history: &[Message]) -> usize {
    history
        .iter()
        .filter(|msg| msg.role != "system" && msg.role != "tool")
        .count()
}

fn valid_recent_window(non_system: &[&Message], max_messages: usize) -> Vec<Message> {
    let mut start = non_system.len().saturating_sub(max_messages);

    // Anthropic requires tool_result blocks to directly follow their matching
    // assistant tool_use blocks. If the rolling window starts in the middle of
    // that exchange, drop the orphaned tool results from the window.
    while start < non_system.len() && non_system[start].role == "tool" {
        start += 1;
    }

    non_system[start..]
        .iter()
        .map(|msg| (*msg).clone())
        .collect()
}

fn context_unit_end(history: &[Message], start: usize) -> usize {
    let mut end = start + 1;
    if history
        .get(start)
        .and_then(|msg| msg.tool_calls.as_ref())
        .is_some_and(|tool_calls| !tool_calls.is_empty())
    {
        while end < history.len() && history[end].role == "tool" {
            end += 1;
        }
    } else if history.get(start).is_some_and(|msg| msg.role == "tool") {
        while end < history.len() && history[end].role == "tool" {
            end += 1;
        }
    }
    end
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::types::{FunctionCall, ToolCall};

    fn tool_call(id: &str) -> ToolCall {
        ToolCall {
            id: id.to_string(),
            call_type: "function".to_string(),
            function: FunctionCall {
                name: "search".to_string(),
                arguments: "{}".to_string(),
            },
        }
    }

    /// Build a history a given percentage over the window.
    fn oversized_history(window: usize, percent: usize) -> Vec<Message> {
        // Enough conversation to be worth keeping some of, plus one tool result
        // large enough to put the whole thing `percent` of the way over.
        let mut history = vec![Message::system("sys")];
        for i in 0..30 {
            history.push(Message::user(&format!("turn {i}")));
            history.push(Message::assistant(&format!("reply {i}")));
        }
        history.push(Message::user("read the big file and tell me what it does"));
        let target_tokens = window * percent / 100;
        let have: usize = estimate_history_tokens(&history);
        let need_chars = target_tokens.saturating_sub(have) * 4;
        history.push(Message::tool_result("t1", "read_file", &"x".repeat(need_chars)));
        history
    }

    /// An ordinary result is passed through untouched — the cap must not tax
    /// the common case.
    #[test]
    fn a_normal_tool_result_is_not_touched() {
        let body = "File: src/lib.rs (240 lines total)\n".to_string() + &"line\n".repeat(240);
        assert_eq!(clamp_tool_result("read_file", &body, 50_000), body);
    }

    /// A whole-file read of something enormous is bounded before it can put the
    /// conversation over the window.
    #[test]
    fn an_enormous_tool_result_is_capped_on_the_way_in() {
        let window = 200_000usize;
        let cap = window / 4;
        let body = format!("FIRST\n{}\nLAST", "junk\n".repeat(2_000_000));
        let out = clamp_tool_result("read_file", &body, cap);

        assert!(out.len() < body.len() / 10, "barely shortened: {} bytes", out.len());
        assert!(estimate_history_tokens(&[Message::tool_result("t", "read_file", &out)]) <= cap);
        // The model is told, so it does not mistake a fragment for the file.
        assert!(out.contains("shortened to fit the context window"));
        assert!(out.contains("Read a specific range"));
        assert!(out.contains("FIRST") && out.contains("LAST"), "both ends kept");
    }

    /// Why the size has to come from the history and not from the last bill.
    ///
    /// `apply_rolling_window` believes the token count it is given. Handed the
    /// figure from the last *successful* request — which describes the
    /// conversation before the thing that overflowed it — it decides a history
    /// 14x over the window is comfortably under budget and sheds nothing. That
    /// is what left a session unable to make any request at all: the turn
    /// failed, the oversized message stayed, and every turn after it failed the
    /// same way.
    #[test]
    fn a_stale_token_count_sheds_nothing() {
        let window = 200_000usize;

        let mut history = oversized_history(window, 1432);
        let stale = (window / 4) as u32; // last good request: a quarter full
        let dropped = apply_rolling_window(&mut history, window, stale, 500);
        assert_eq!(dropped, 0, "the stale figure is supposed to look harmless");
        assert!(
            estimate_history_tokens(&history) > window,
            "history should still be over the window"
        );

        // The same history, sized from its own text, comes back under.
        let mut history = oversized_history(window, 1432);
        let report = fit_history_to_window(&mut history, (window as f64 * 0.80) as usize);
        assert!(report.changed());
        assert!(estimate_history_tokens(&history) <= (window as f64 * 0.80) as usize);
    }

    /// The case this was written for: a conversation 1432% of the window.
    ///
    /// Dropping messages cannot fix it on its own — the oversized message is
    /// the newest one — so the largest remaining message is shortened until the
    /// history fits.
    #[test]
    fn a_history_far_over_the_window_is_brought_back_under_it() {
        let window = 200_000usize;
        let mut history = oversized_history(window, 1432);
        let before = estimate_history_tokens(&history);
        assert!(before > window * 14, "fixture is only {}% of the window", before * 100 / window);

        let budget = (window as f64 * 0.80) as usize;
        let report = fit_history_to_window(&mut history, budget);

        assert!(report.changed(), "nothing was shed from a history 14x over");
        let after = estimate_history_tokens(&history);
        assert!(after <= budget, "still {after} tokens against a budget of {budget}");
        // The conversation survives: this is a trim, not a reset.
        assert!(history.len() > 2, "history was emptied: {} left", history.len());
        assert_eq!(history[0].role, "system", "the system prompt must be kept");
        assert!(
            history.iter().any(|m| m.role == "user"),
            "no user turn left — the agent cannot see what it was asked"
        );
    }

    /// What survives is the *recent* conversation, since that is what is still
    /// being worked on.
    #[test]
    fn the_newest_turns_are_the_ones_kept() {
        let window = 100_000usize;
        let mut history = oversized_history(window, 400);
        fit_history_to_window(&mut history, (window as f64 * 0.80) as usize);

        let text: String = history
            .iter()
            .filter_map(|m| m.content.clone())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(text.contains("read the big file"), "the latest request was dropped");
        assert!(!text.contains("turn 0"), "the oldest turn was kept: {}", &text[..80.min(text.len())]);
    }

    /// A single message bigger than the whole window is the shape that used to
    /// wedge a session permanently, because there was nothing left to drop.
    #[test]
    fn one_message_larger_than_the_window_is_shortened() {
        let window = 50_000usize;
        let mut history = vec![
            Message::system("sys"),
            Message::user("read it"),
            Message::tool_result("t1", "read_file", &"y".repeat(window * 4 * 8)),
        ];
        let budget = (window as f64 * 0.80) as usize;
        let report = fit_history_to_window(&mut history, budget);

        assert_eq!(report.truncated, 1, "the oversized message was not shortened");
        assert!(estimate_history_tokens(&history) <= budget);
        let kept = history.last().unwrap().content.as_ref().unwrap();
        assert!(kept.contains("omitted to fit the context window"), "the cut is not declared");
    }

    /// Both ends are kept: a file says what it is at the top, a command run
    /// says whether it passed at the bottom.
    #[test]
    fn shortening_keeps_the_head_and_the_tail() {
        let body = format!("FIRST LINE\n{}\nLAST LINE", "middle\n".repeat(50_000));
        let out = elide_middle(&body, 4_000);
        assert!(out.starts_with("FIRST LINE"), "head lost");
        assert!(out.ends_with("LAST LINE"), "tail lost");
        assert!(out.len() <= 4_000, "still {} bytes", out.len());
    }

    /// A history that already fits is left exactly as it is.
    #[test]
    fn a_history_within_budget_is_untouched() {
        let mut history = vec![
            Message::system("sys"),
            Message::user("hello"),
            Message::assistant("hi"),
        ];
        let before = history.clone();
        let report = fit_history_to_window(&mut history, 100_000);
        assert!(!report.changed());
        assert_eq!(history.len(), before.len());
        assert_eq!(history[1].content, before[1].content);
    }

    /// Multi-byte text must not be sliced through a character.
    #[test]
    fn shortening_does_not_split_a_character() {
        let body = "日本語のテキスト".repeat(5_000);
        let out = elide_middle(&body, 1_000);
        assert!(out.len() <= 1_000);
        assert!(std::str::from_utf8(out.as_bytes()).is_ok());
    }

    #[test]
    fn rolling_window_drops_tool_exchange_as_a_unit() {
        let mut history = vec![
            Message::system("system"),
            Message::assistant_with_tools(None, vec![tool_call("tool-1")]),
            Message::tool_result("tool-1", "search", "result"),
            Message::user("next"),
        ];

        let dropped = apply_rolling_window(&mut history, 100, 1_000, 100);

        assert_eq!(dropped, 2);
        assert_eq!(history.len(), 2);
        assert_eq!(history[1].role, "user");
    }

    /// A real session lost almost its whole transcript at once: context usage
    /// fell from about 90% to about 11% in a single step and the agent had no
    /// memory of what it was doing.
    ///
    /// The cause is a unit mismatch. `current_tokens` starts as the server's
    /// real prompt total, but each dropped message subtracts
    /// `tokens_per_message` — a *marginal* figure measured from the last two
    /// turns. A conversation that has just exchanged a few short messages
    /// reports a small marginal cost, while the messages at the front of the
    /// history are the large ones (tool results, file dumps). Shedding 20k
    /// tokens then looks like it needs hundreds of drops, so the loop runs
    /// until the history is empty rather than until the budget is met.
    #[test]
    fn rolling_window_stops_when_the_budget_is_met_not_when_history_runs_out() {
        // 200k window, sitting at 90% — needs to shed roughly 20k to reach 80%.
        let max_context = 200_000;
        let actual = 180_000u32;

        // Twenty turns, each with a large tool result: dropping one or two
        // units is enough to get under the target.
        let big = "x".repeat(40_000); // ~10k tokens
        let mut history = vec![Message::system("system")];
        for i in 0..20 {
            history.push(Message::assistant_with_tools(None, vec![tool_call(&format!("t{i}"))]));
            history.push(Message::tool_result(&format!("t{i}"), "read_file", &big));
        }
        history.push(Message::user("carry on with the plan"));
        let before = history.len();

        // The recent marginal cost: two short messages were just exchanged.
        let tokens_per_message = 50;
        let dropped = apply_rolling_window(&mut history, max_context, actual, tokens_per_message);

        // Each turn is worth roughly 10k tokens, so shedding 20k should cost
        // two or three of them — not the whole conversation.
        assert!(
            dropped <= 8,
            "dropped {dropped} of {before} messages, leaving {} — the transcript was \
             emptied rather than trimmed",
            history.len()
        );
        // And it has to actually trim: leaving the prompt over budget would
        // just move the failure to the provider.
        assert!(dropped >= 2, "dropped only {dropped}, which cannot have freed 20k tokens");
        assert!(
            history.iter().any(|m| m.role == "user"),
            "the pending request itself was dropped"
        );
        assert_eq!(history[0].role, "system", "the system prompt must survive");
    }

    #[test]
    fn rolling_window_preserves_last_user_anchor() {
        let mut history = vec![Message::system("system"), Message::user("current request")];

        let dropped = apply_rolling_window(&mut history, 100, 1_000, 100);

        assert_eq!(dropped, 0);
        assert_eq!(history.len(), 2);
        assert_eq!(history[1].content.as_deref(), Some("current request"));
    }

    #[test]
    fn rolling_window_can_drop_leading_orphan_tools_before_last_user() {
        let mut history = vec![
            Message::system("system"),
            Message::tool_result("orphan", "search", "result"),
            Message::user("current request"),
        ];

        let dropped = apply_rolling_window(&mut history, 100, 1_000, 100);

        assert_eq!(dropped, 1);
        assert_eq!(history.len(), 2);
        assert_eq!(history[1].role, "user");
    }

    #[test]
    fn valid_recent_window_skips_leading_orphan_tool_results() {
        let messages = [
            Message::assistant_with_tools(None, vec![tool_call("tool-1")]),
            Message::tool_result("tool-1", "search", "result"),
            Message::user("next"),
        ];
        let refs: Vec<&Message> = messages.iter().collect();

        let window = valid_recent_window(&refs, 2);

        assert_eq!(window.len(), 1);
        assert_eq!(window[0].role, "user");
    }

    #[test]
    fn rolling_plan_context_preserves_approved_plan_and_prunes_done_tasks() {
        let mut history = vec![
            Message::system("system"),
            Message::tool_result(
                "todo-2",
                "todo_write",
                "Updated todo [0] done: inspect state",
            ),
        ];
        let plan = "- [ ] Inspect state\n- [ ] Implement fix\n- [x] Update docs";

        ensure_rolling_plan_context(&mut history, plan);

        let state = history
            .iter()
            .find(|msg| is_rolling_plan_context(msg))
            .and_then(|msg| msg.content.as_deref())
            .unwrap();
        assert!(state.contains(ROLLING_PLAN_MARKER));
        // Named, not numbered: the todo is identified by its own text now.
        assert!(state.contains("\"plan completed\""), "got {state}");
        assert!(!state.contains("Inspect state"));
        assert!(state.contains("Implement fix"));
        assert!(!state.contains("Update docs"));
    }

    #[test]
    fn rolling_plan_context_is_replaced_not_duplicated() {
        let mut history = vec![Message::system("system")];

        ensure_rolling_plan_context(&mut history, "- [ ] First");
        ensure_rolling_plan_context(&mut history, "- [ ] Second");

        let states: Vec<_> = history
            .iter()
            .filter(|msg| is_rolling_plan_context(msg))
            .collect();
        assert_eq!(states.len(), 1);
        assert!(states[0].content.as_deref().unwrap().contains("Second"));
        assert!(!states[0].content.as_deref().unwrap().contains("First"));
    }

    // ── When compaction triggers ──────────────────────────────────────────

    #[test]
    fn compaction_happens_with_headroom_left() {
        // The point of a threshold: fire while a summarizer call still fits.
        assert!(should_compact(80_000, 100_000, 80), "at the threshold");
        assert!(should_compact(95_000, 100_000, 80), "past it");
        assert!(!should_compact(79_999, 100_000, 80), "below it");
    }

    #[test]
    fn the_old_behaviour_was_an_overflow_not_a_threshold() {
        // 79% of a 500k window is nearly 400k tokens of conversation that the
        // previous `>= max` test would have let through untouched.
        assert!(should_compact(400_000, 500_000, 80));
        assert!(!should_compact(400_000, 500_000, 100), "what it used to do");
    }

    #[test]
    fn a_nonsensical_percentage_cannot_disable_or_thrash_compaction() {
        // 0 would compact every turn; over 100 restores the overflow.
        assert!(!should_compact(0, 100_000, 0), "clamped up, not compacting at zero");
        assert!(should_compact(95_000, 100_000, 250), "clamped down to 95%");
    }

    #[test]
    fn an_unknown_context_window_never_triggers_compaction() {
        // Some endpoints report nothing; guessing would compact constantly.
        assert!(!should_compact(1_000_000, 0, 80));
    }

    // ── Splitting a long transcript instead of deleting its middle ────────

    fn summary_with(decisions: &[&str], state: &str) -> CompactionSummary {
        CompactionSummary {
            goal: "port the study".into(),
            repo_map: vec![],
            work_completed: vec![],
            current_state: state.into(),
            commands_run: vec![],
            decisions: decisions.iter().map(|s| s.to_string()).collect(),
            next_actions: vec![],
            pitfalls: vec![],
        }
    }

    #[test]
    fn every_line_of_a_long_transcript_ends_up_in_some_chunk() {
        // The property the old code broke: it kept the head and tail and
        // deleted the middle, so most lines reached the summarizer nowhere.
        let transcript: String = (0..500).map(|i| format!("[USER]: line {i}\n")).collect();
        let chunks = split_transcript(&transcript, 1_000, 12);
        assert!(chunks.len() > 1, "this should have been split");
        let rejoined: String = chunks.concat();
        for i in 0..500 {
            assert!(rejoined.contains(&format!("line {i}\n")), "line {i} was lost");
        }
    }

    #[test]
    fn a_message_is_never_cut_in_half_between_chunks() {
        let transcript: String = (0..200).map(|i| format!("[USER]: message {i}\n")).collect();
        for chunk in split_transcript(&transcript, 300, 12) {
            for line in chunk.lines() {
                assert!(line.starts_with("[USER]: message"), "split line: {line:?}");
            }
        }
    }

    #[test]
    fn a_huge_transcript_grows_its_chunks_rather_than_dropping_material() {
        // Coverage is what matters; resolution is what gives. The bound is on
        // how many calls are made, never on how much is seen.
        let transcript: String = (0..20_000).map(|i| format!("[USER]: line {i}\n")).collect();
        let chunks = split_transcript(&transcript, 1_000, 12);
        assert!(chunks.len() <= 12, "made {} calls", chunks.len());
        assert_eq!(chunks.concat().len(), transcript.len(), "material was dropped");
    }

    #[test]
    fn a_short_transcript_is_left_as_one_piece() {
        // One call, exactly as before — the chunked path is for long sessions.
        let chunks = split_transcript("[USER]: hello\n", 1_000, 12);
        assert_eq!(chunks.len(), 1);
    }

    #[test]
    fn merging_keeps_a_decision_from_every_part() {
        // The failure this whole change is about: a decision taken in the
        // middle of a session must survive into the merged summary.
        let merged = merge_summaries(vec![
            summary_with(&["no third-party crates"], "starting"),
            summary_with(&["chose a hash index over a B-tree"], "midway"),
            summary_with(&["cap the frame at 6 MB"], "finished"),
        ]);
        assert!(merged.decisions.iter().any(|d| d.contains("hash index")), "{:?}", merged.decisions);
        assert_eq!(merged.decisions.len(), 3);
    }

    #[test]
    fn merging_takes_the_latest_account_of_the_current_state() {
        // State supersedes; a list of every state the session passed through
        // would describe the past as if it were the present.
        let merged = merge_summaries(vec![
            summary_with(&[], "tests failing"),
            summary_with(&[], "tests passing"),
        ]);
        assert_eq!(merged.current_state, "tests passing");
    }

    #[test]
    fn merging_drops_repeats_between_parts() {
        // Chunks overlap in subject matter; the same rule restated is noise.
        let merged = merge_summaries(vec![
            summary_with(&["No third-party crates"], "a"),
            summary_with(&["no third-party crates"], "b"),
        ]);
        assert_eq!(merged.decisions.len(), 1);
    }

    #[test]
    fn leaving_plan_mode_takes_the_directive_out_of_the_transcript() {
        let directive = "PLAN MODE ACTIVE \u{2014} You are in planning mode.\n\
                         - You CANNOT modify files, run commands, or make any changes";
        let mut history = vec![
            Message::system("sys"),
            Message::system(directive),
            Message::user("write the thing"),
        ];

        remove_plan_mode_directive(&mut history);

        assert_eq!(history.len(), 2, "only the directive should go");
        assert!(
            !history.iter().any(is_plan_mode_directive),
            "the model still reads that it may not write anything",
        );
        assert_eq!(history[0].content.as_deref(), Some("sys"));
        assert_eq!(history[1].content.as_deref(), Some("write the thing"));
    }

    #[test]
    fn the_directive_is_told_apart_from_other_system_messages() {
        // A plan's own text may quote the directive; only a system message
        // that opens with it is the directive itself.
        let quoting = Message::user("PLAN MODE ACTIVE is what it said");
        let summary = Message::system("Summary: the user asked about PLAN MODE ACTIVE");
        assert!(!is_plan_mode_directive(&quoting), "a user message is not the directive");
        assert!(!is_plan_mode_directive(&summary), "a mention is not the directive");

        let real = Message::system("PLAN MODE ACTIVE \u{2014} You are in planning mode.");
        assert!(is_plan_mode_directive(&real));

        // Removing it twice is not an error; exit paths may overlap.
        let mut history = vec![real];
        remove_plan_mode_directive(&mut history);
        remove_plan_mode_directive(&mut history);
        assert!(history.is_empty());
    }
}
#[cfg(test)]
mod continuation_tests {
    use super::*;

    fn summary() -> crate::agent::log_types::CompactionSummary {
        crate::agent::log_types::CompactionSummary {
            goal: "port the fault matrix".to_string(),
            current_state: "three cases left".to_string(),
            next_actions: vec!["finish the cancel case".to_string()],
            repo_map: Vec::new(),
            work_completed: Vec::new(),
            commands_run: Vec::new(),
            decisions: Vec::new(),
            pitfalls: Vec::new(),
        }
    }

    /// The last thing in a compacted history must be an instruction, not a
    /// report.
    ///
    /// Compaction runs mid-turn and the model is asked for its next move
    /// immediately afterwards. What it had just "said" was its own summary —
    /// goal, work completed, current state, next actions — and the natural
    /// continuation of a status report is another status report. So a
    /// compaction could end the work: the agent described what it had been
    /// doing and stopped, interrupted by its own summary and reading it as a
    /// handoff. Reported from a live session.
    #[test]
    fn a_compacted_history_ends_by_saying_to_carry_on() {
        let rebuilt = rebuild_history("sys", &summary().to_context_string(), &[], false, "/tmp/fixture/conversation.jsonl");

        let last = rebuilt.last().expect("a rebuilt history is never empty");
        assert_eq!(last.role, "system", "the last word came from the model, not the harness");
        let text = last.content.as_deref().unwrap_or_default();
        assert!(text.contains("not the end of it"), "{text}");
        assert!(text.contains("Next actions"), "{text}");
        assert!(
            text.contains("nobody has asked you for a status update"),
            "the instruction that addresses the actual failure is missing: {text}"
        );
    }

    /// And it stays last when recent messages are kept, or it is buried
    /// under an old message and stops being the most recent instruction.
    #[test]
    fn the_directive_is_last_even_when_recent_messages_are_kept() {
        let history = vec![
            Message::system("sys"),
            Message::user("do the thing"),
            Message::assistant("part way through"),
        ];
        let rebuilt = rebuild_history("sys", &summary().to_context_string(), &history, true, "/tmp/fixture/conversation.jsonl");

        assert!(
            rebuilt.len() > 3,
            "the rolling window was dropped, so this proves nothing: {}",
            rebuilt.len()
        );
        let last = rebuilt.last().unwrap();
        assert_eq!(last.role, "system");
        assert!(
            last.content.as_deref().unwrap_or_default().contains("not the end of it"),
            "the window was appended after the directive, burying it"
        );
    }
}
#[cfg(test)]
mod summary_survives_the_trim {
    use super::*;

    fn msg(role: &str, body: &str) -> Message {
        match role {
            "system" => Message::system(body),
            "assistant" => Message::assistant(body),
            _ => Message::user(body),
        }
    }

    /// The recovery trim must not discard the compaction summary.
    ///
    /// It used to. The summary is pushed immediately after the system prompt,
    /// so it was the oldest non-system message and the first thing dropped —
    /// which meant a compaction whose rolling window was still over budget
    /// paid for the summariser call and threw the result away, leaving the
    /// agent the note saying its context had been condensed and nothing of the
    /// condensation. Caught by driving the real binary; see
    /// `tests/compaction_over_window.rs`.
    #[test]
    fn the_compaction_summary_is_not_dropped_to_make_room() {
        let big = "x".repeat(8_000);
        let mut history = vec![
            msg("system", "the system prompt"),
            msg("assistant", "[Compaction Summary]\nGoal: finish the loader\nDecisions: little-endian only"),
            msg("user", &big),
            msg("assistant", &big),
            msg("user", &big),
            msg("user", "the newest thing asked"),
        ];

        // A budget that cannot hold the raw messages, so something must go.
        let report = fit_history_to_window(&mut history, 600);
        assert!(report.changed(), "nothing was trimmed, so this proves nothing");

        let kept: String = history
            .iter()
            .filter_map(|m| m.content.as_deref())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            kept.contains(COMPACTION_SUMMARY_MARKER),
            "the summary was dropped to make room for raw messages"
        );
        assert!(
            kept.contains("little-endian only"),
            "the summary survived as a header with its content shortened away"
        );
        assert!(
            kept.contains("the newest thing asked"),
            "the most recent turn was dropped"
        );
    }

    /// And it is still the oldest *ordinary* messages that go.
    #[test]
    fn the_oldest_ordinary_messages_are_still_what_goes() {
        let big = "y".repeat(8_000);
        let mut history = vec![
            msg("system", "prompt"),
            msg("assistant", "[Compaction Summary]\nsummary body"),
            msg("user", &format!("OLDEST {big}")),
            msg("assistant", &format!("MIDDLE {big}")),
            msg("user", "NEWEST"),
        ];
        fit_history_to_window(&mut history, 600);
        let kept: String = history
            .iter()
            .filter_map(|m| m.content.as_deref())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(kept.contains("NEWEST"), "the newest turn went");
        assert!(
            !kept.contains("OLDEST"),
            "the oldest ordinary message survived, so protecting the summary \
             stopped the trim working at all"
        );
    }
}
#[cfg(test)]
mod degraded_summary_tests {
    use super::*;

    /// A summary cut off mid-JSON keeps the text it did produce.
    ///
    /// The old fallback kept 500 characters of it in `current_state`, emptied
    /// every other field, and returned `Ok` — so a long session was replaced
    /// by a well-formed record of having lost it, and the caller reported a
    /// clean compaction. The usual cause is the output budget cutting the
    /// reply off, which is why compaction now asks for a larger one, but a
    /// model can also just not produce the JSON.
    #[test]
    fn a_truncated_summary_keeps_what_it_managed_to_say() {
        // A reply that starts well and stops mid-field, as a budget cut-off
        // produces.
        let truncated = r#"{"goal": "port the loader to the new ABI",
          "repo_map": ["src/loader.rs — header parsing", "src/abi.rs — the new layout"],
          "work_completed": ["moved the header parse", "fixed the endianness assumption"],
          "decisions": ["little-endian only, agreed with the user"],
          "current_state": "the segment walk is half conv"#;

        let summary = parse_summary_response(truncated).expect("degrades rather than failing");
        assert!(summary_is_degraded(&summary), "not flagged as degraded");

        let text = summary.to_context_string();
        for kept in [
            "port the loader to the new ABI",
            "src/loader.rs",
            "fixed the endianness assumption",
            "little-endian only",
            "the segment walk is half conv",
        ] {
            assert!(
                text.contains(kept),
                "{kept:?} was in the reply and is not in the summary — the \
                 conversation was thrown away rather than kept unparsed"
            );
        }
        assert!(
            !text.contains("Unable to parse structured summary"),
            "the summary still reports only that it failed: {text}"
        );
    }

    /// A summary that parses is not flagged, so the caller reports normally.
    #[test]
    fn a_clean_summary_is_not_flagged() {
        let good = r#"{"goal":"g","repo_map":[],"work_completed":[],
          "current_state":"s","commands_run":[],"decisions":[],
          "next_actions":[],"pitfalls":[]}"#;
        let summary = parse_summary_response(good).expect("parses");
        assert!(!summary_is_degraded(&summary));
        assert_eq!(summary.goal, "g");
    }

    /// The degraded summary says what it is, so the agent reads the prose as
    /// an imprecise record rather than as the whole truth.
    #[test]
    fn the_degraded_summary_says_what_it_is() {
        let summary = parse_summary_response("not json at all, just prose about the session")
            .expect("degrades");
        let text = summary.to_context_string();
        assert!(text.contains("could not be read as structured"), "{text}");
        assert!(
            text.contains("treat gaps in it as unknown"),
            "nothing warns the agent not to read absence as nothing having happened: {text}"
        );
        assert!(text.contains("just prose about the session"), "the prose was dropped");
    }
}
#[cfg(test)]
mod transcript_pointer_tests {
    use super::*;

    fn summary() -> crate::agent::log_types::CompactionSummary {
        crate::agent::log_types::CompactionSummary {
            goal: "g".into(),
            repo_map: vec![],
            work_completed: vec![],
            current_state: "s".into(),
            commands_run: vec![],
            decisions: vec![],
            next_actions: vec![],
            pitfalls: vec![],
        }
    }

    /// After compacting, the agent is told where the full record is.
    ///
    /// A summary is lossy by construction and the conversation it replaced is
    /// still on disk, so an agent needing an exact error or something the user
    /// said earlier can read it rather than guess or ask again. Nothing told
    /// it that and nothing told it where — the log has always known its own
    /// path and it was simply never passed on.
    #[test]
    fn the_rebuilt_history_says_where_the_transcript_is() {
        let path = "/work/.forge/sessions/20260101_000000_000/conversation.jsonl";
        let rebuilt = rebuild_history("sys", &summary().to_context_string(), &[], false, path);
        let text: String = rebuilt
            .iter()
            .filter_map(|m| m.content.as_deref())
            .collect::<Vec<_>>()
            .join("\n");

        assert!(text.contains(path), "the transcript path is not in the rebuilt history");
        assert!(
            text.contains("one JSON object per line"),
            "nothing says what the file is, so the agent has to guess how to read it"
        );
        assert!(
            text.contains("rather than reconstructing it"),
            "nothing tells the agent to prefer reading it over guessing: {text}"
        );
    }

    /// And the instruction not to stop is still the last word, since that was
    /// the reason this message exists at all.
    #[test]
    fn the_carry_on_instruction_is_still_last() {
        let rebuilt = rebuild_history("sys", &summary().to_context_string(), &[], false, "/tmp/x.jsonl");
        let last = rebuilt.last().and_then(|m| m.content.as_deref()).unwrap_or_default();
        assert!(
            last.contains("middle of your work"),
            "the carry-on instruction is no longer the last message: {last}"
        );
    }
}
#[cfg(test)]
mod schema_echo_tests {
    use super::*;

    /// The exact reply a local 16B model produced, which was committed to a
    /// session log as that conversation's permanent record.
    ///
    /// The schema in the summariser prompt is valid JSON, so echoing it back
    /// parses cleanly — well-formed and completely empty of the conversation.
    /// Found by the retention harness — now `compaction-quality retention` in
    /// `scripts/fixtures` —
    /// not by any test, because nothing had ever looked at whether a summary
    /// was *about* anything.
    #[test]
    fn a_parroted_schema_is_not_accepted_as_a_summary() {
        let echoed = r#"{
          "goal": "what the user is trying to accomplish",
          "repo_map": ["key files and what they do"],
          "work_completed": ["list of completed work items"],
          "current_state": "what's working, what's failing, what's next",
          "commands_run": ["commands and their outcomes"],
          "decisions": ["architectural or implementation decisions made"],
          "next_actions": ["what should happen next"],
          "pitfalls": ["things to avoid or known issues"]
        }"#;
        let summary = parse_summary_response(echoed).expect("parses");
        assert!(
            summary_is_degraded(&summary),
            "an echoed schema was accepted as a real summary"
        );
        let text = summary.to_context_string();
        assert!(
            !text.contains("architectural or implementation decisions made"),
            "the placeholder text is still being presented as a decision: {text}"
        );
        assert!(
            text.contains("echoed the schema") || text.contains("rather than a summary"),
            "nothing says why there is no summary: {text}"
        );
        assert!(
            text.contains("unknown rather than as not having happened"),
            "the agent is not warned to treat the gap as unknown: {text}"
        );
    }

    /// A real summary that happens to contain one placeholder-looking line
    /// keeps everything else.
    #[test]
    fn a_real_summary_with_one_echoed_line_keeps_the_rest() {
        let mixed = r#"{
          "goal": "port the loader to the new ABI",
          "repo_map": ["src/loader/header.rs — header parsing"],
          "work_completed": ["list of completed work items"],
          "current_state": "the segment walk is half converted",
          "commands_run": ["cargo test -p loader"],
          "decisions": ["little-endian only"],
          "next_actions": ["wire it into the ELF oracle"],
          "pitfalls": []
        }"#;
        let summary = parse_summary_response(mixed).expect("parses");
        assert!(!summary_is_degraded(&summary), "a real summary was rejected");
        assert_eq!(summary.goal, "port the loader to the new ABI");
        assert!(
            summary.work_completed.is_empty(),
            "the echoed line survived: {:?}",
            summary.work_completed
        );
        assert_eq!(summary.decisions, vec!["little-endian only"]);
        assert!(summary.next_actions.iter().any(|n| n.contains("oracle")));
    }

    /// Case and surrounding whitespace must not let an echo through.
    #[test]
    fn an_echo_is_caught_regardless_of_case_or_padding() {
        for variant in [
            "  What Should Happen Next  ",
            "WHAT SHOULD HAPPEN NEXT",
            " what should happen next",
        ] {
            assert!(is_placeholder(variant), "{variant:?} was not recognised");
        }
        assert!(!is_placeholder("wire it into the ELF oracle"));
        assert!(!is_placeholder("what should happen next is the oracle work"));
    }
}
#[cfg(test)]
mod transcript_truncation_tests {
    use super::*;

    /// The summariser sees whole messages.
    ///
    /// Every message used to be cut to 500 characters, tool results to 300,
    /// tool-call arguments to 200 — so a compiler error, a file's contents or
    /// a test's output all arrived as their first sentence, which is the
    /// material a coding session actually turns on. Those limits predate
    /// chunking and were a second lossy step underneath the fix that removed
    /// the first.
    #[test]
    fn nothing_in_the_transcript_is_truncated() {
        let long_user = "U".repeat(4_000);
        let long_tool = format!("error[E0599]: {}", "T".repeat(4_000));
        let long_args = format!("{{\"path\": \"{}\"}}", "A".repeat(2_000));

        let mut assistant = Message::assistant("");
        assistant.tool_calls = Some(vec![crate::api::types::ToolCall {
            id: "call-1".into(),
            call_type: "function".into(),
            function: crate::api::types::FunctionCall {
                name: "read_file".into(),
                arguments: long_args.clone(),
            },
        }]);

        let mut tool = Message::user(&long_tool);
        tool.role = "tool".into();
        tool.name = Some("read_file".into());

        let history = vec![
            Message::system("the system prompt, which is skipped"),
            Message::user(&long_user),
            assistant,
            tool,
        ];

        let transcript = build_transcript(&history);

        assert!(
            transcript.contains(&long_user),
            "a {}-character user message was cut",
            long_user.len()
        );
        assert!(
            transcript.contains(&long_tool),
            "a tool result was cut — this is where a compiler error lives"
        );
        assert!(
            transcript.contains(&long_args),
            "tool-call arguments were cut"
        );
        // The system prompt is still skipped: it is static and the agent's
        // own, not part of what happened.
        assert!(!transcript.contains("the system prompt, which is skipped"));
    }

    /// Size is bounded by chunking, which is what replaced the per-message
    /// cut — and it grows the chunks rather than dropping material.
    #[test]
    fn a_huge_transcript_is_split_rather_than_shortened() {
        let transcript = "a line of some length\n".repeat(200_000);
        let chunks = split_transcript(&transcript, CHUNK_CHARS, MAX_CHUNKS);
        assert!(chunks.len() > 1, "a transcript this size should be split");
        assert!(chunks.len() <= MAX_CHUNKS, "more chunks than the call budget allows");
        let total: usize = chunks.iter().map(|c| c.len()).sum();
        assert!(
            total >= transcript.len() - chunks.len(),
            "splitting lost {} characters; it is supposed to grow chunks, not drop text",
            transcript.len() - total
        );
    }
}








#[cfg(test)]
mod failure_reason_tests {
    use super::short_failure_reason;

    /// The reported shape. The raw error carried a JSON body and the notice came
    /// to 278 characters across four wrapped lines; a reader needs the reason.
    #[test]
    fn a_refusal_is_one_clause_not_a_payload() {
        let raw = "Summarizer LLM call failed: API error (400 Bad Request): \
                   {\"error\":{\"code\":\"cyber_policy\",\"message\":\"This content was \
                   flagged for possible cybersecurity risk.\"}}";
        let out = short_failure_reason(raw);
        assert!(out.contains("refused"), "{out}");
        assert!(out.contains("cyber_policy"), "the code is what to search for: {out}");
        assert!(!out.contains('{'), "the JSON body survived: {out}");
        assert!(out.chars().count() < 70, "still too long to read: {out:?} ({} chars)", out.chars().count());
    }

    /// An ordinary failure keeps its own words rather than being called a refusal.
    #[test]
    fn a_transport_failure_says_what_it_was() {
        let out = short_failure_reason("error sending request for url: connection reset by peer");
        assert!(out.contains("connection reset"), "{out}");
        assert!(!out.contains("refused the request"), "mislabelled as a refusal: {out}");
    }

    /// And something enormous is cut rather than wrapped across the screen.
    #[test]
    fn a_long_message_is_trimmed() {
        let out = short_failure_reason(&"a very long provider complaint ".repeat(20));
        assert!(out.chars().count() <= 91, "{} chars", out.chars().count());
        assert!(out.ends_with('…'), "{out}");
    }
}
