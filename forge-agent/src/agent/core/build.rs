// SPDX-License-Identifier: Apache-2.0
use super::*;

impl Agent {
    pub(super) async fn handle_build(&mut self, tc: &ToolCall) -> Result<String> {
        let disabled = self.app_config.agent.effective_disabled_tools();
        if disabled.iter().any(|d| d == "build" || d == "shell_exec") {
            return Ok("BLOCKED: build requires both build and shell_exec enabled".into());
        }
        let stages = match self.app_config.toolchain.plan(&tc.function.arguments) {
            Ok(plan) => plan,
            Err(e) => return Ok(format!("Tool error: build configuration or arguments: {e}")),
        };
        let mut report = String::new();
        for mut stage in stages {
            let child = ToolCall {
                id: uuid::Uuid::new_v4().to_string(),
                call_type: "function".into(),
                function: crate::api::types::FunctionCall {
                    name: "shell_exec".into(),
                    arguments: stage.args.to_string(),
                },
            };
            let _ = self
                .log
                .log_tool_proposed(&child.id, "shell_exec", &child.function.arguments);
            let result = self.handle_single_tool(&child, Some(&mut stage)).await?;
            if result == "Cancelled by user" || result.starts_with("CANCELLED:") {
                return Ok("Cancelled by user".into());
            }
            report.push_str(&format!("=== {} ===\n{result}\n", stage.name));
            if !stage.passed {
                report.push_str(&format!("Build stopped at {}.", stage.name));
                return Ok(report);
            }
        }
        report.push_str("Build succeeded.");
        Ok(report)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};
    use std::{fs, os::unix::fs::PermissionsExt};

    async fn exercise(case: &str, expected: &[&str]) -> String {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let source = root.join("hello ;*.vg");
        let object = root.join("hello ;*.o");
        let image = root.join("hello ;*");
        fs::write(&source, "source").unwrap();
        for (name, body) in [
            (
                "compiler",
                r#"
test "$1" = "$PWD/hello ;*.vg" && test "$2" = -o && test "$3" = "$PWD/hello ;*.o" || exit 12
test "$(/bin/cat "$1")" = source
case "$CASE" in
error) echo 'Exit code: 0'; echo 'bad.vg:3: unexpected *' >&2; exit 23 ;;
missing) exit 0 ;;
timeout) exec /bin/sleep 10 ;;
noisy) /usr/bin/head -c 100000 /dev/zero | /usr/bin/tr '\000' X; /usr/bin/head -c 100000 /dev/zero | /usr/bin/tr '\000' Y >&2 ;;
esac
echo object > "$3"
"#,
            ),
            (
                "linker",
                r#"
test "$1" = "$PWD/hello ;*.o" && test "$2" = "$PWD/hello ;*" || exit 13
test "$(/bin/cat "$1")" = object
if test "$CASE" = linkerror; then echo 'undefined symbol' >&2; exit 7; fi
echo image > "$2"
"#,
            ),
            (
                "bsh",
                r#"
test "$1" = run && test "$2" = "$PWD/hello ;*" || exit 14
test "$(/bin/cat "$2")" = image
echo 'hello from image'
"#,
            ),
        ] {
            let path = root.join(name);
            fs::write(&path, format!("#!/bin/sh\nset -eu\ntest -z \"${{GLUE_SENTINEL-}}\"\necho {name} >> order\necho {name}-out\necho {name}-err >&2\n{body}")).unwrap();
            fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
        }
        let mut config = AppConfig::default();
        config.toolchain = toml::from_str(&format!(
            r#"
[compile]
program = "{root}/compiler"
argv = ["{{source}}", "-o", "{{object}}"]
working_dir = "{root}"
env = {{ CASE = "{case}" }}
timeout_secs = 1
[link]
program = "{link}"
argv = ["{{object}}", "{{image}}"]
working_dir = "{root}"
env = {{ CASE = "{case}" }}
[run]
program = "{root}/bsh"
argv = ["run", "{{image}}"]
working_dir = "{root}"
stdout_contains = "{marker}"
"#,
            root = root.display(),
            link = if case == "unconfigured" {
                String::new()
            } else {
                root.join("linker").display().to_string()
            },
            marker = if case == "marker" {
                "missing"
            } else {
                "hello from image"
            }
        ))
        .unwrap();
        if case == "disabled" {
            config.agent.disabled_tools.push("shell_exec".into());
        }
        let (tx, mut events) = mpsc::unbounded_channel();
        let (actions, rx) = mpsc::unbounded_channel();
        let mut agent = Agent::new(
            ApiClient::from_endpoint(&config.models.endpoints[0], None),
            ToolExecutor::new(root.clone()),
            config.agent.clone(),
            "mock".into(),
            ConversationLog::discard(&root),
            32768,
            tx,
            actions.clone(),
            rx,
            vec![],
            config,
            true,
            "mock".into(),
            root.clone(),
        );
        agent.auto_mode = true;
        let tc = ToolCall {
            id: "parent".into(),
            call_type: "function".into(),
            function: crate::api::types::FunctionCall {
                name: "build".into(),
                arguments:
                    json!({"source":source,"object":object,"image":image,"run":case!="norun"})
                        .to_string(),
            },
        };
        let approve = async {
            let mut ids = std::collections::HashSet::new();
            for name in expected {
                loop {
                    if let AgentEvent::ToolRequest {
                        tool_name,
                        tool_args,
                        tool_id,
                        needs_approval,
                        ..
                    } = events.recv().await.unwrap()
                    {
                        assert_eq!(tool_name, "shell_exec");
                        assert!(needs_approval && ids.insert(tool_id.clone()) && tool_id != tc.id);
                        let args: Value = serde_json::from_str(&tool_args).unwrap();
                        assert_eq!(args["command"], json!(root.join(name)));
                        assert_eq!(args["working_dir"], json!(root));
                        assert_eq!(
                            args["env"],
                            if *name == "bsh" {
                                json!({})
                            } else {
                                json!({"CASE":case})
                            }
                        );
                        assert!(args["argv"].is_array() && args["timeout_secs"].is_number());
                        if case == "deny" && *name == "linker" {
                            actions
                                .send(UserAction::DenyAction {
                                    tool_id,
                                    reason: "stop".into(),
                                })
                                .unwrap();
                        } else {
                            actions.send(UserAction::ApproveAction(tool_id)).unwrap();
                        }
                        break;
                    }
                }
            }
        };
        let (result, ()) = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            tokio::join!(agent.handle_tool_call(&tc), approve)
        })
        .await
        .unwrap();
        while let Ok(e) = events.try_recv() {
            assert!(!matches!(e, AgentEvent::ToolRequest { .. }));
        }
        let order = fs::read_to_string(root.join("order")).unwrap_or_default();
        let launched = if case == "deny" {
            &expected[..1]
        } else {
            expected
        };
        assert_eq!(order.lines().collect::<Vec<_>>(), launched);
        result.unwrap()
    }

    const ALL: &[&str] = &["compiler", "linker", "bsh"];

    #[tokio::test]
    async fn approved_pipeline() {
        let result = exercise("ok", ALL).await;
        assert!(result.ends_with("Build succeeded.") && result.contains("hello from image"));
        assert_eq!(result.matches("Exit code: 0").count(), 3);
        for name in ALL {
            assert!(
                result.contains(&format!("{name}-out")) && result.contains(&format!("{name}-err"))
            );
        }
        assert!(exercise("norun", &ALL[..2])
            .await
            .ends_with("Build succeeded."));
    }

    #[tokio::test]
    async fn stops_on_failure() {
        let result = exercise("error", &ALL[..1]).await;
        assert!(result.contains("Exit code: 23") && result.contains("bad.vg:3: unexpected *"));
        assert!(exercise("linkerror", &ALL[..2])
            .await
            .contains("undefined symbol"));
        assert!(exercise("missing", &ALL[..1])
            .await
            .contains("nonempty regular"));
        assert!(exercise("marker", ALL).await.contains("marker missing"));
        assert!(exercise("deny", &ALL[..2]).await.contains("DENIED: stop"));
    }

    #[tokio::test]
    async fn preflight() {
        assert!(exercise("unconfigured", &[])
            .await
            .contains("toolchain.link.program"));
        assert!(exercise("disabled", &[]).await.contains("BLOCKED"));
    }

    #[tokio::test]
    async fn limits() {
        let result = exercise("noisy", ALL).await;
        assert_eq!(result.matches("(truncated)").count(), 2);
        assert!(result.len() < 8000 && result.ends_with("Build succeeded."));
        assert!(exercise("timeout", &ALL[..1]).await.contains("TIMEOUT"));
    }
}
