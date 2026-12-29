// SPDX-License-Identifier: Apache-2.0
use crate::agent::agent_def::AgentDefinition;
use crate::api::types::{FunctionDefinition, ToolDefinition};
use serde_json::json;

pub fn get_tool_definitions() -> Vec<ToolDefinition> {
    vec![
        ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionDefinition {
                name: "read_file".to_string(),
                description: "Read the contents of a file. Returns the file content with line numbers.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Path to the file to read, relative to the project root"
                        },
                        "start_line": {
                            "type": "integer",
                            "description": "Optional starting line number (1-indexed). Omit to read from the beginning."
                        },
                        "end_line": {
                            "type": "integer",
                            "description": "Optional ending line number (1-indexed). Omit to read to the end."
                        }
                    },
                    "required": ["path"]
                }),
            },
        },
        ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionDefinition {
                name: "list_directory".to_string(),
                description: "List files and directories at a given path. Shows file sizes and directory item counts.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Path to the directory, relative to the project root. Use '.' for root."
                        },
                        "max_depth": {
                            "type": "integer",
                            "description": "Maximum depth to recurse. Default is 1 (immediate children only)."
                        }
                    },
                    "required": ["path"]
                }),
            },
        },
        ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionDefinition {
                name: "search_code".to_string(),
                description: "Search for a pattern in the codebase using regex or literal string matching. Returns matching lines with file paths and line numbers.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "The search pattern (regex by default)"
                        },
                        "path": {
                            "type": "string",
                            "description": "Optional directory or file to search in, relative to project root. Defaults to entire project."
                        },
                        "file_pattern": {
                            "type": "string",
                            "description": "Optional glob pattern to filter files, e.g. '*.rs' or '*.py'"
                        },
                        "fixed_string": {
                            "type": "boolean",
                            "description": "If true, treat query as a literal string instead of regex. Default false."
                        },
                        "max_results": {
                            "type": "integer",
                            "description": "Maximum number of results to return. Default 30."
                        }
                    },
                    "required": ["query"]
                }),
            },
        },
        ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionDefinition {
                name: "apply_patch".to_string(),
                description: "Apply a valid git-style unified diff to modify files. Use this for larger or multi-file changes only when you can produce a complete diff with ---/+++ file headers and @@ hunks. For small targeted edits, prefer edit_file.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "unified_diff": {
                            "type": "string",
                            "description": "A complete unified diff in the format produced by 'git diff'. Must include --- and +++ file headers plus @@ hunk headers with valid line counts. Do not pass partial snippets or informal patches."
                        }
                    },
                    "required": ["unified_diff"]
                }),
            },
        },
        ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionDefinition {
                name: "write_file".to_string(),
                description: "Create a new file or overwrite an existing file with the given content.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Path to the file to write, relative to the project root"
                        },
                        "content": {
                            "type": "string",
                            "description": "The full content to write to the file"
                        }
                    },
                    "required": ["path", "content"]
                }),
            },
        },
        ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionDefinition {
                name: "edit_file".to_string(),
                description: "Replace a unique string in a file with new content. Prefer this for small, targeted edits because it avoids malformed unified diffs. The old_string must appear exactly once in the file.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": {
                            "type": "string",
                            "description": "Path to the file to edit, relative to the project root"
                        },
                        "old_string": {
                            "type": "string",
                            "description": "The exact string to find and replace (must be unique in the file)"
                        },
                        "new_string": {
                            "type": "string",
                            "description": "The replacement string"
                        }
                    },
                    "required": ["path", "old_string", "new_string"]
                }),
            },
        },
        ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionDefinition {
                name: "glob_files".to_string(),
                description: "Find files matching a glob pattern. Fast file discovery by name/extension.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "pattern": {
                            "type": "string",
                            "description": "Glob pattern like \"**/*.rs\", \"src/**/*.ts\", \"*.json\""
                        },
                        "path": {
                            "type": "string",
                            "description": "Optional directory to search in, relative to project root. Defaults to project root."
                        }
                    },
                    "required": ["pattern"]
                }),
            },
        },
        ToolDefinition {
                tool_type: "function".to_string(),
                function: FunctionDefinition {
                    name: "workspace_status".to_string(),
                    description: "Where things stand right now: commits not pushed, files not \
                        committed, and the notes you have recorded. Ask when it matters — \
                        before saying work is finished, or after a compaction when you want \
                        the position confirmed rather than assumed. You are deliberately not \
                        told this every turn: being told the same thing repeatedly is noise \
                        that crowds out the work.".to_string(),
                    parameters: json!({
                        "type": "object",
                        "properties": {},
                        "required": []
                    }),
                },
            },
            ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionDefinition {
                name: "remember".to_string(),
                description: "Record a short note that survives into later requests, with a                     lifetime you choose. Everything you record expires — that is deliberate,                     because a note that outlives the thing it describes is worse than no note.                     Pick the shortest lifetime that covers the need: an hour to carry a decision                     across a context compaction, a day for something true of this task, weeks                     for a fact about the codebase that cost real work to establish. The store is                     small and capped, so a note is one sentence that would change a decision, not                     a place to put findings — put those in a file and remember where it is.                     Writing the same name again replaces that note and restarts its clock, which                     is how you re-affirm something after checking it is still true.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "key": {
                            "type": "string",
                            "description": "Short name for this note, letters/digits/-/_ only. Reusing a name replaces that note."
                        },
                        "note": {
                            "type": "string",
                            "description": "The note itself. One or two sentences; there is a hard size limit."
                        },
                        "hours": {
                            "type": "number",
                            "description": "How many hours it should live. Defaults to a week; the ceiling is 90 days. Use 1 for something that only needs to survive compaction."
                        }
                    },
                    "required": ["key", "note"]
                }),
            },
        },
        ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionDefinition {
                name: "forget".to_string(),
                description: "Drop a note you recorded, by name. Use this when you find out a                     note is wrong — leaving it to expire on its own means acting on something                     false until it does.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "key": { "type": "string", "description": "The note's name." }
                    },
                    "required": ["key"]
                }),
            },
        },
        ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionDefinition {
                name: "todo_write".to_string(),
                description: "Manage your task list. Use to track progress on multi-step work. \
                    Mark an item done as soon as it is done, and call clear_done once a batch of \
                    work is finished — a list that is mostly completed items no longer shows what \
                    is left, which is the only thing it is for. A task is identified by its own \
                    text, so pass the task text to update it; there are no numbers to track.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "action": {
                            "type": "string",
                            "enum": ["add", "update", "list", "clear_done"],
                            "description": "Action to perform: add a task, update a task's status, list all tasks, or clear_done to remove the completed ones"
                        },
                        "text": {
                            "type": "string",
                            "description": "The task itself — required for both 'add' and 'update'. A task is identified by its text, so for 'update' pass the task's text as it appears in the list. Enough of it to be unambiguous is sufficient."
                        },
                        "status": {
                            "type": "string",
                            "enum": ["pending", "in_progress", "done"],
                            "description": "New status (required for 'update')"
                        }
                    },
                    "required": ["action"]
                }),
            },
        },
        ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionDefinition {
                name: "web_search".to_string(),
                description: "Read websites and search what was read. This is not a web search \
                    engine and cannot find a site for you: it has no index of the web and no way \
                    to discover one, so it only ever knows the sites it has been pointed at. \
                    Point it at them in `sites` — the official documentation, the project's own \
                    site, the forum where the subject is discussed — and it crawls them, keeps a \
                    local index, and returns the passages that answer the query plus where the \
                    sources agree or differ. \
                    Deciding where to look is your job and you are good at it; guessing is fine, \
                    and a site that turns out to be wrong costs one call. \
                    A first call on a new site takes a couple of minutes; every later query \
                    against it is instant and offline, because the pages are kept. \
                    Naming `sites` also narrows the answer to those sites, so results cannot come \
                    from something unrelated that was read earlier. \
                    Without `sites` nothing is fetched: it searches everything already read, and \
                    if that finds nothing it tells you which sites it holds so you can pick one. \
                    After a site has been read, query it again here rather than guessing page URLs \
                    for web_fetch — the index already holds the pages. \
                    For biomedical or life-sciences literature use search_papers instead.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "What to look for. Supports quoted phrases and -excluded terms."
                        },
                        "sites": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Sites to read, as URLs — the homepage or a relevant section is \
                                enough, it crawls from there. Name the places that would actually carry the \
                                answer: official documentation, a project's own site, the forum where the \
                                subject is discussed. These also scope the search, so name every site whose \
                                pages should be allowed to answer. Omit only when the answer should already \
                                be in the index."
                        }
                    },
                    "required": ["query"]
                }),
            },
        },
        ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionDefinition {
                name: "search_documents".to_string(),
                description: "Ranked search over a directory of documents on this machine. \
                    Pass `paths` with a folder and it reads every prose document under it \
                    (.md, .txt, .rst, .org, .html), keeps a local index, and returns the \
                    passages that answer the query; pass only `query` to search what is \
                    already indexed and read nothing. Re-reading is cheap — files unchanged \
                    since they were last read are skipped. \
                    Use this when the question is which of many documents answers something: \
                    a folder of reports, runbooks, notes, papers or exported write-ups. It \
                    ranks by relevance, weighs phrases, and returns the passage rather than \
                    every line that matched. \
                    Do NOT use it for source code — search_code greps, which is exact, needs \
                    no index and is the better tool for an identifier or an error string. \
                    Do not use it for one file you can name either: read_file is better. \
                    Tabular and record formats (.csv, .json) are not read, because a file of \
                    fifty thousand rows is fifty thousand documents rather than one. \
                    This index is separate from web_search's, so your own documents are not \
                    ranked against crawled pages.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "What to look for. Supports quoted phrases and -excluded terms."
                        },
                        "paths": {
                            "type": "array",
                            "items": { "type": "string" },
                            "description": "Directories or single files to read, absolute or relative to \
                                the project root. Read once and kept, so omit this on later queries \
                                against the same documents. Name the narrowest directory that holds \
                                them: pointing at a home directory works but reads a great deal that \
                                is not the corpus."
                        }
                    },
                    "required": ["query"]
                }),
            },
        },
        ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionDefinition {
                name: "search_papers".to_string(),
                description: "Search the biomedical and life-sciences literature through Europe PMC \
                    and search the full text of what it returns. Use this for a measured value, a \
                    method, or a result that would be stated in a paper — recording temperatures, \
                    concentrations, cell types, assay conditions — none of which are on pages \
                    web_search can crawl: this uses Europe PMC's published API, which is \
                    better than crawling even where crawling is allowed. \
                    Only open-access articles have their text indexed; anything else comes back as a \
                    citation and a link, and the result says so. Every result reports the licence its \
                    text is held under: quote it with that attribution, and note that cc by-nc \
                    excludes commercial use. \
                    The query goes to Europe PMC as written, so its syntax works: quoted phrases, \
                    AND/OR, and field prefixes such as AUTH:, JOURNAL:, METHODS:. A first call on a \
                    topic fetches articles and takes a few seconds; later ones are instant.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "query": {
                            "type": "string",
                            "description": "The query, in Europe PMC syntax. Prefer a few specific terms \
                                over a sentence — e.g. '\"pyramidal neuron\" AND \"patch clamp\" AND temperature'."
                        }
                    },
                    "required": ["query"]
                }),
            },
        },
        ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionDefinition {
                name: "web_fetch".to_string(),
                description: "Read one page and extract what you ask for. Requires a prompt \
                    describing what to look for; returns a focused answer rather than raw page \
                    text. \
                    Use it on a URL you were GIVEN — one the user supplied, or one web_search \
                    returned. Do not guess or construct a URL from a site's name and a plausible \
                    filename: guessed paths are the usual reason this call fails, and a failed \
                    call costs as much as a successful one. If you want a page on a site and do \
                    not have its URL, call web_search with that site in `sites` and use the URLs \
                    it returns.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "url": {
                            "type": "string",
                            "description": "The URL to read. Use one you were given or that web_search \
                                returned, not one you constructed."
                        },
                        "prompt": {
                            "type": "string",
                            "description": "What information to extract from the page"
                        }
                    },
                    "required": ["url", "prompt"]
                }),
            },
        },
        #[cfg(feature = "bastion")]
        ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionDefinition {
                name: "shell_exec".to_string(),
                description: "Run an approved foreground program by absolute path. argv excludes argv[0]. No PATH lookup or implicit shell. For an explicit shell pass the script as one argument. Empty environment by default. Use only non-secret arguments and environment values.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "command": {"type": "string", "description": "Absolute executable path"},
                        "argv": {"type": "array", "items": {"type": "string"}},
                        "env": {"type": "object", "additionalProperties": {"type": "string"}},
                        "working_dir": {"type": "string", "description": "Absolute or relative to project root (default)"},
                        "timeout_secs": {"type": "integer", "minimum": 1, "maximum": 300, "default": 300}
                    },
                    "required": ["command"],
                    "additionalProperties": false
                }),
            },
        },
        #[cfg(not(feature = "bastion"))]
        ToolDefinition {
            tool_type: "function".to_string(),
            function: FunctionDefinition {
                name: "shell_exec".to_string(),
                description: "Execute a shell command in the project directory. Commands still running after 120s are automatically backgrounded unless wait=true. Regardless of wait/timeout_secs, any command still running after agent.forced_shell_background_secs (default 300s / 5 minutes) is force-moved to the background as bg-N so the turn cannot stay stuck — poll with background_id or stop with background_action=kill; completion is delivered automatically. Forge emits progress heartbeats every 5 minutes while a foreground command is still running. Set wait=true for commands that must complete before you continue (builds, tests, compilers); set a high timeout_secs for legitimate long audits (still subject to the forced-background ceiling). Set run_in_background=true for long-running services, watchers, daemons. Do not run interactive/full-screen terminal apps inline (forge, vim, less, top, ssh, REPLs, etc.); run them manually or use non-interactive alternatives. Do not run `forge` or `./forge` from inside Forge; use `forge --version`, wrapper inspection commands, or `forge-agent --headless` for protocol tests.".to_string(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "command": {
                            "type": "string",
                            "description": "The shell command to execute"
                        },
                        "working_dir": {
                            "type": "string",
                            "description": "Optional working directory relative to project root. Defaults to project root."
                        },
                        "wait": {
                            "type": "boolean",
                            "description": "If true, wait for the command to complete instead of the normal 120s auto-background. Still subject to agent.forced_shell_background_secs (default 300s), which force-backgrounds rather than killing. Use for builds, compilers, test runners, installs."
                        },
                        "run_in_background": {
                            "type": "boolean",
                            "description": "If true, start the command and immediately background it without waiting for output. Use for long-running services, dev servers, watchers, and daemons. Returns a background ID and PID."
                        },
                        "timeout_secs": {
                            "type": "integer",
                            "description": "Timeout in seconds. With wait=true: kills the command if exceeded before the forced-background ceiling (default 300s). Without wait: overrides the auto-background threshold (default 120s). Cannot prevent force-background at agent.forced_shell_background_secs."
                        },
                        "background_id": {
                            "type": "string",
                            "description": "Check on a background command by its ID (e.g. 'bg-1'). Ignored when 'command' is present. Empty strings are treated as absent."
                        },
                        "background_action": {
                            "type": "string",
                            "enum": ["status", "kill"],
                            "description": "Action for background command: 'status' (default) to check output, 'kill' to stop it. Ignored when 'command' is present."
                        }
                    }
                }),
            },
        },
    ]
}

/// The tool the parent uses to pass something on to a subagent that is still
/// running.
///
/// Offered only while a delegation is in flight, and only to the parent. A
/// message the user sends mid-delegation goes to the parent alone — it is the
/// one that knows what each subagent is for and whether the news changes
/// anything — so this is how it acts on that judgement. Without it the choice
/// did not exist: the only way into a running subagent's mailbox was a relay
/// that sent to all of them at once, which is what it replaced.
///
/// `running` is the subagents it may address, named so the model cannot
/// invent one.
pub fn message_subagent_definition(running: &[(String, String)]) -> ToolDefinition {
    let who = running
        .iter()
        .map(|(id, kind)| format!("{id} (a {kind} agent)"))
        .collect::<Vec<_>>()
        .join(", ");
    ToolDefinition {
        tool_type: "function".to_string(),
        function: FunctionDefinition {
            name: "message_subagent".to_string(),
            description: format!(
                "Pass a message to one subagent that is still running. Use it when something \
                 the user just said changes what that subagent should do, or answers a question \
                 it is blocked on. The message is queued at the subagent's next turn boundary \
                 and never interrupts a call in flight, and it arrives labelled as coming from \
                 the user. Do not relay things that do not affect its task — a subagent reading \
                 an irrelevant message spends its own context on it. Currently running: {who}."
            ),
            parameters: json!({
                "type": "object",
                "properties": {
                    "subagent": {
                        "type": "string",
                        "description": "Which subagent to reach: its id, or the kind of agent it is"
                    },
                    "message": {
                        "type": "string",
                        "description": "What to tell it"
                    }
                },
                "required": ["subagent", "message"]
            }),
        },
    }
}

/// Build the delegate_task tool definition, dynamically listing available agents.
pub fn delegate_task_definition(available_agents: &[AgentDefinition]) -> ToolDefinition {
    let agent_list: Vec<String> = available_agents
        .iter()
        .map(|a| {
            format!(
                "{}: {} (tools: {})",
                a.name,
                a.description,
                a.tools.join(", ")
            )
        })
        .collect();
    let agent_desc = format!(
        "Pre-defined agent to use, or 'custom' for a fully custom agent. Available agents:\n{}\n\n\
         IMPORTANT: Choose the right agent for the task based on its tools. For example, 'bash' only has \
         shell_exec and read_file — it CANNOT write or edit files. Use 'general' for tasks that need file \
         writing (apply_patch, shell_exec, read_file, etc.), or use tools_override to give any agent the \
         specific tools it needs.",
        agent_list.join("\n")
    );

    ToolDefinition {
        tool_type: "function".to_string(),
        function: FunctionDefinition {
            name: "delegate_task".to_string(),
            description: "Delegate a task to a specialized subagent that runs autonomously with its own context window. \
                For complex multi-step work with independent subtasks, you can call this multiple times in one response \
                to run subagents in parallel. The subagent runs to completion and returns its findings/results. \
                Parent waits are bounded by agent.subagents.max_delegate_secs (default 1800s); subagent shell_exec \
                calls themselves hard-timeout (default 300s) so a stuck command cannot freeze the chat.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "agent_type": {
                        "type": "string",
                        "description": agent_desc
                    },
                    "prompt": {
                        "type": "string",
                        "description": "The task for the subagent to perform"
                    },
                    "tools_override": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional. Override the tool allowlist. If omitted, uses the agent's default tools."
                    },
                    "system_prompt_override": {
                        "type": "string",
                        "description": "Optional. Override the system prompt. If omitted, uses the agent's default."
                    },
                    "model_override": {
                        "type": "string",
                        "description": "Optional. Endpoint name from config to use instead of the agent's default model. Omit this field to inherit the current/default subagent model; do not use raw model ids or values like default."
                    },
                    "max_turns_override": {
                        "type": "integer",
                        "description": "Optional. Set a turn limit for this invocation."
                    }
                },
                "required": ["agent_type", "prompt"]
            }),
        },
    }
}

pub fn ask_question_definition() -> ToolDefinition {
    ToolDefinition {
        tool_type: "function".to_string(),
        function: FunctionDefinition {
            name: "ask_question".to_string(),
            description: "Ask the user a question and wait for their response. Use this when you need clarification, \
                want to confirm an approach before proceeding, or need the user to make a decision. \
                Supports plain text (\"question\") or structured multi-question format (\"questions\" array) with \
                selectable options. An \"Other\" free-text option is automatically appended to each question. \
                Execution pauses until the user responds.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "question": {
                        "type": "string",
                        "description": "A plain-text question to ask the user (simple mode). Mutually exclusive with 'questions'."
                    },
                    "questions": {
                        "type": "array",
                        "description": "Structured questions with selectable options (1-4 questions). Mutually exclusive with 'question'.",
                        "items": {
                            "type": "object",
                            "properties": {
                                "question": {
                                    "type": "string",
                                    "description": "The question text"
                                },
                                "header": {
                                    "type": "string",
                                    "description": "Short label displayed as a tag (max 12 chars), e.g. 'Auth method'"
                                },
                                "options": {
                                    "type": "array",
                                    "description": "2-4 selectable options",
                                    "items": {
                                        "type": "object",
                                        "properties": {
                                            "label": {
                                                "type": "string",
                                                "description": "Display text for this option (1-5 words)"
                                            },
                                            "description": {
                                                "type": "string",
                                                "description": "Explanation of what this option means"
                                            }
                                        },
                                        "required": ["label", "description"]
                                    }
                                },
                                "multiSelect": {
                                    "type": "boolean",
                                    "description": "If true, allow multiple options to be selected. Default false."
                                }
                            },
                            "required": ["question", "header", "options"]
                        }
                    }
                }
            }),
        },
    }
}

pub fn enter_plan_mode_definition() -> ToolDefinition {
    ToolDefinition {
        tool_type: "function".to_string(),
        function: FunctionDefinition {
            name: "enter_plan_mode".to_string(),
            description: "Enter planning mode. In plan mode you can only read and explore, and write a plan; \
                you cannot change anything until the plan is approved, so this stops the work and hands it back. \
                \
                If the user asked for a plan, enter plan mode whatever the size of the task. \
                \
                On your own initiative, enter it ONLY when all three of these are already true: \
                you have read the relevant code, you already know roughly what needs doing, and the work is long \
                enough that you need one central plan to keep track of it across a long session. The plan is a \
                document you will work from and keep updated, not a way to decide what to do. \
                \
                So it comes AFTER the reading, never instead of it. Not knowing what the code does means go and \
                read it; that is the alternative to planning, not the first step of one. A task is not a plan \
                because it has several steps — if you know what to do and can just do it, do it. \
                \
                Once in plan mode, use write_plan to draft your plan and exit_plan_mode to submit it for approval.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {},
                "required": []
            }),
        },
    }
}

pub fn write_plan_definition() -> ToolDefinition {
    ToolDefinition {
        tool_type: "function".to_string(),
        function: FunctionDefinition {
            name: "write_plan".to_string(),
            description: "Write or update your implementation plan. This is the only write operation allowed in plan mode. \
                Structure your plan with: Goal, Files to modify, Implementation steps, Verification.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "content": {
                        "type": "string",
                        "description": "The full plan content in markdown format"
                    }
                },
                "required": ["content"]
            }),
        },
    }
}

pub fn exit_plan_mode_definition() -> ToolDefinition {
    ToolDefinition {
        tool_type: "function".to_string(),
        function: FunctionDefinition {
            name: "exit_plan_mode".to_string(),
            description: "Submit your plan for user approval. Call this when your plan is complete and ready for review. \
                The user will be able to approve the plan (letting you proceed with implementation) or request revisions.".to_string(),
            parameters: json!({
                "type": "object",
                "properties": {},
                "required": []
            }),
        },
    }
}

/// Returns the tool definitions available during plan mode:
/// read tools + write_plan + exit_plan_mode (NOT enter_plan_mode since we're already in it).
pub fn get_plan_mode_tools() -> Vec<ToolDefinition> {
    let all = get_tool_definitions();
    let mut plan_tools: Vec<ToolDefinition> = all
        .into_iter()
        .filter(|td| {
            matches!(
                td.function.name.as_str(),
                "read_file" | "list_directory" | "search_code" | "glob_files"
            )
        })
        .collect();
    plan_tools.push(write_plan_definition());
    plan_tools.push(exit_plan_mode_definition());
    plan_tools
}

/// Return only tool definitions whose names are in the allowlist.
/// All tool names that can be toggled via disabled_tools config.
/// Excludes internal tools (enter_plan_mode, write_plan, exit_plan_mode, ask_question).
pub fn get_toggleable_tool_names() -> Vec<&'static str> {
    vec![
        "read_file",
        "list_directory",
        "search_code",
        "apply_patch",
        "write_file",
        "edit_file",
        "glob_files",
        "todo_write",
        "web_search",
        "web_fetch",
        "search_papers",
        // Was missing, so it could not be turned off from either client's
        // tools menu while the model could still call it. It reads and indexes
        // whatever prose files it is pointed at, which is exactly the kind of
        // tool someone wants a switch for.
        "search_documents",
        "remember",
        "forget",
        // Reads the repository position and your own notes. Toggleable like the
        // rest: a tool the model can call is a tool someone can switch off, and
        // the coverage test exists to make that non-optional.
        "workspace_status",
        "shell_exec",
        "delegate_task",
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A tool that can be toggled but has no definition is wired only halfway:
    /// turning it on does nothing, and the two halves live in different files.
    ///
    /// `delegate_task` is the one exception, and a real one rather than an
    /// oversight — its definition is built from whichever subagents are
    /// available, so it cannot be a constant. It is named here so the
    /// exception is a decision rather than a hole in the check.
    #[test]
    fn every_toggleable_tool_is_actually_defined() {
        const BUILT_PER_SESSION: &[&str] = &["delegate_task"];
        let defined: Vec<String> = get_tool_definitions()
            .into_iter()
            .map(|t| t.function.name)
            .collect();
        for name in get_toggleable_tool_names() {
            if BUILT_PER_SESSION.contains(&name) {
                continue;
            }
            assert!(
                defined.iter().any(|d| d == name),
                "{name} can be toggled but has no definition, so turning it on does nothing",
            );
        }
        // And the exception really is built, rather than missing everywhere.
        assert_eq!(delegate_task_definition(&[]).function.name, "delegate_task");
    }

    #[test]
    fn the_literature_tool_is_offered() {
        let defs = get_tool_definitions();
        let papers = defs
            .iter()
            .find(|t| t.function.name == "search_papers")
            .expect("search_papers is not in the tool list");
        // The licence obligation has to reach the model, since it is what
        // decides whether a passage may be quoted or used commercially.
        let described = &papers.function.description;
        assert!(described.contains("licence"), "the description does not mention licensing: {described}");
        assert!(
            described.contains("open-access") || described.contains("open access"),
            "the description does not say what is and is not kept: {described}",
        );
        // One argument. Every setting a tool exposes is a decision the model
        // has to make correctly, and a count of articles to fetch is one it
        // has no basis for.
        let props = &papers.function.parameters["properties"];
        assert!(props.get("query").is_some());
        assert_eq!(
            props.as_object().map(|o| o.len()),
            Some(1),
            "search_papers grew arguments: {props:?}",
        );
        assert!(get_toggleable_tool_names().contains(&"search_papers"));
    }

    /// The old description told the model the tool was unreliable and not to
    /// retry, which was true of a DuckDuckGo scrape and is not true of an
    /// index Forge crawls itself. Left in place it steers the model away from
    /// a tool that works.
    #[test]
    fn web_search_no_longer_describes_itself_as_a_scrape() {
        let defs = get_tool_definitions();
        let web = defs.iter().find(|t| t.function.name == "web_search").expect("web_search");
        let described = &web.function.description;
        assert!(!described.contains("DuckDuckGo"), "{described}");
        assert!(!described.contains("UNRELIABLE"), "{described}");
    }

    /// The search tools take what the model can reason about and nothing else.
    ///
    /// A query, and where to look. Not a page budget, not a result count, not
    /// a crawl depth — a real headless run picked page budgets of 120, 150 and
    /// 200 on consecutive calls with no reason to prefer any of them, and 200
    /// pages is over three minutes of crawling it did not need. The tools this
    /// is modelled on take a query and optional domain filters; everything
    /// else is the implementation's business.
    ///
    /// Stated as a test because the pressure is always toward one more knob.
    #[test]
    fn the_search_tools_expose_no_knobs_the_model_cannot_reason_about() {
        let defs = get_tool_definitions();
        let web = defs.iter().find(|t| t.function.name == "web_search").expect("web_search");
        let props = web.function.parameters["properties"].as_object().expect("properties");
        assert!(props.contains_key("query"));
        assert!(
            props.contains_key("sites"),
            "the model has to be able to say where to look",
        );
        for knob in ["max_pages", "max_results", "max_depth", "politeness", "timeout"] {
            assert!(
                !props.contains_key(knob),
                "web_search exposes {knob}, which the model has no basis to choose",
            );
        }
        assert_eq!(props.len(), 2, "web_search grew arguments: {:?}", props.keys().collect::<Vec<_>>());
        assert_eq!(
            web.function.parameters["required"].as_array().map(|a| a.len()),
            Some(1),
            "only the query should be required",
        );
    }
}
#[cfg(test)]
mod toggleable_coverage_tests {
    use super::*;

    /// Every tool the model is given must be one the user can turn off.
    ///
    /// The opposite direction — every toggleable name has a definition — is
    /// already covered by `every_toggleable_tool_is_actually_defined` above,
    /// including its `delegate_task` exception. This is the half that was
    /// missing.
    ///
    /// `search_documents` was not. It has a full definition and the executor
    /// dispatches it, so the model could call it, but it was absent from the
    /// toggle list — so it never appeared in `available_tools`, never showed in
    /// either client's tools menu, and the README's "disable selected tools
    /// from the UI/settings" did not hold for it. Only an edit to
    /// `disabled_tools` in the config file could stop it.
    #[test]
    fn every_model_facing_tool_can_be_toggled() {
        // Tools the model never sees: the plan-mode machinery and the
        // question channel, which are protocol rather than capability.
        const INTERNAL: [&str; 4] = [
            "enter_plan_mode",
            "write_plan",
            "exit_plan_mode",
            "ask_question",
        ];

        let toggleable = get_toggleable_tool_names();
        let mut missing = Vec::new();
        for def in get_tool_definitions() {
            let name = def.function.name.as_str();
            if INTERNAL.contains(&name) {
                continue;
            }
            if !toggleable.contains(&name) {
                missing.push(name.to_string());
            }
        }
        assert!(
            missing.is_empty(),
            "the model is offered tools the user cannot disable: {missing:?}"
        );
    }

}

