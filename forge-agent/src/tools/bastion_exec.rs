// SPDX-License-Identifier: Apache-2.0
//! Foreground-only executor. Both agent paths request approval before dispatch.
use super::{ToolExecutor, DEFAULT_SHELL_WAIT_TIMEOUT_SECS};
use anyhow::{ensure, Context, Result};
use serde::Deserialize;
use std::{collections::BTreeMap, path::PathBuf, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt},
    process::Command,
    time::timeout,
};

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Invocation {
    command: PathBuf,
    #[serde(default)]
    argv: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    working_dir: Option<String>,
    timeout_secs: Option<u64>,
}

// Keep draining after the limit so a full pipe cannot block the child.
// One extra byte distinguishes truncation from an exact fit.
async fn drain(
    mut pipe: impl AsyncRead + Unpin,
    saved: &mut Vec<u8>,
    limit: usize,
) -> std::io::Result<()> {
    let mut buf = [0; 4096];
    loop {
        let n = pipe.read(&mut buf).await?;
        if n == 0 {
            return Ok(());
        }
        saved.extend_from_slice(&buf[..n.min(limit + 1 - saved.len())]);
        tokio::task::yield_now().await;
    }
}

fn append(result: &mut String, label: &str, bytes: &[u8], limit: usize) {
    if bytes.is_empty() {
        return;
    }
    result.push_str(&format!(
        "--- {label} ---\n{}\n",
        String::from_utf8_lossy(&bytes[..bytes.len().min(limit)])
    ));
    if bytes.len() > limit {
        result.push_str("... (truncated)\n");
    }
}

pub(crate) struct Foreground {
    pub text: String,
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
}

impl ToolExecutor {
    pub(super) async fn run_command(&self, args: &serde_json::Value) -> Result<String> {
        Ok(self.run_foreground(args).await?.text)
    }

    pub(crate) async fn run_foreground(&self, args: &serde_json::Value) -> Result<Foreground> {
        const OUT: usize = 4000;
        const ERR: usize = 2000;
        let call = Invocation::deserialize(args)?;
        ensure!(
            call.command.is_absolute(),
            "Bastion requires an absolute executable path (no PATH lookup)"
        );
        ensure!(
            call.env.keys().all(|k| !k.is_empty() && !k.contains('=')),
            "Invalid environment name"
        );
        let secs = call.timeout_secs.unwrap_or(DEFAULT_SHELL_WAIT_TIMEOUT_SECS);
        ensure!(
            (1..=DEFAULT_SHELL_WAIT_TIMEOUT_SECS).contains(&secs),
            "timeout_secs must be 1..=300"
        );
        let cwd = self.resolve_path(call.working_dir.as_deref().unwrap_or("."))?;
        let mut child = Command::new(&call.command)
            .args(&call.argv)
            .env_clear()
            .envs(call.env)
            .current_dir(cwd)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| {
                format!(
                    "Failed to execute {} (check program and working directory)",
                    call.command.display()
                )
            })?;
        drop(child.stdin.take()); // EOF without /dev/null or access to protocol input
        let stdout = child.stdout.take().context("missing stdout pipe")?;
        let stderr = child.stderr.take().context("missing stderr pipe")?;
        let (mut out, mut err) = (Vec::new(), Vec::new());
        // Include pipe EOF in the deadline, even if a descendant retains a writer.
        let done = timeout(Duration::from_secs(secs), async {
            tokio::try_join!(
                child.wait(),
                drain(stdout, &mut out, OUT),
                drain(stderr, &mut err, ERR)
            )
        })
        .await;
        let mut result = format!("$ {}", call.command.display());
        if !call.argv.is_empty() {
            result.push_str(&format!(" {:?}", call.argv));
        }
        let code = match done {
            Ok(status) => {
                let code = status?.0.code();
                result.push_str(&format!("\nExit code: {}\n", code.unwrap_or(-1)));
                code
            }
            Err(_) => {
                if child.try_wait()?.is_none() {
                    child
                        .start_kill()
                        .context("Failed to kill timed-out child")?;
                    timeout(Duration::from_secs(1), child.wait())
                        .await
                        .context("Timed out reaping killed child")??;
                }
                result.push_str(&format!(
                    "\nTIMEOUT: Command or output exceeded {secs}s limit.\n"
                ));
                None
            }
        };
        append(&mut result, "stdout", &out, OUT);
        append(&mut result, "stderr", &err, ERR);
        out.truncate(OUT);
        Ok(Foreground { text: result, code, stdout: out })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[tokio::test]
    async fn mock_build() {
        let root = tempfile::tempdir().unwrap();
        let work = root.path().join("build");
        std::fs::create_dir(&work).unwrap();
        let executor = ToolExecutor::new(root.path().into());
        assert_eq!(
            executor.classify_tool_name("shell_exec"),
            crate::tools::ToolKind::Execute
        );
        let arg = "a b; $(exit 91) *";
        let result = executor.execute("shell_exec", &json!({
            "command": "/bin/sh",
            "argv": ["-c", r#"printf '%s|%s|%s|%s|%s' "$#" "$1" "$MODE" "$PWD" "${FORGE_TEST_SENTINEL-unset}"; printf warning >&2; exit 23"#, "mock-build", arg],
            "working_dir": "build", "env": {"MODE":"release"}
        }), None).await.unwrap();
        assert!(result.ends_with(&format!("\nExit code: 23\n--- stdout ---\n1|{arg}|release|{}|unset\n--- stderr ---\nwarning\n",work.display())), "{result}");
    }

    #[tokio::test]
    async fn drains_both_pipes_with_fixed_limits() {
        let executor = ToolExecutor::new("/".into());
        let result = executor.execute("shell_exec", &json!({
            "command":"/bin/sh", "argv":["-c","printf '%0100000d' 0; printf '%0100000d' 0 >&2"], "timeout_secs":5
        }),None).await.unwrap();
        assert!(result.ends_with(&format!("Exit code: 0\n--- stdout ---\n{}\n... (truncated)\n--- stderr ---\n{}\n... (truncated)\n", "0".repeat(4000), "0".repeat(2000))));
    }

    #[tokio::test]
    async fn timeout_reaps_child_and_services_timer() {
        let executor = ToolExecutor::new("/".into());
        let call = json!({"command":"/bin/sh","argv":["-c","echo $$; while :; do :; done"], "timeout_secs":1});
        let start = std::time::Instant::now();
        let (result, tick) = tokio::join!(executor.execute("shell_exec", &call, None), async {
            tokio::time::sleep(Duration::from_millis(50)).await;
            start.elapsed()
        });
        let result = result.unwrap();
        assert!(tick < Duration::from_millis(900));
        assert!(start.elapsed() < Duration::from_secs(4));
        assert!(result.contains("TIMEOUT:"));
        let pid = result
            .trim_end()
            .lines()
            .last()
            .unwrap()
            .parse::<u32>()
            .unwrap();
        assert!(!PathBuf::from(format!("/proc/{pid}")).exists());
    }

    #[tokio::test]
    async fn pipe_held_open_by_descendant_is_bounded() {
        let executor = ToolExecutor::new("/".into());
        let call =
            json!({"command":"/bin/sh","argv":["-c","/bin/sleep 4 & exit 0"],"timeout_secs":1});
        let result = timeout(
            Duration::from_secs(3),
            executor.execute("shell_exec", &call, None),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(result.contains("TIMEOUT:"));
    }

    #[tokio::test]
    async fn cancellation_kills_child() {
        let root = tempfile::tempdir().unwrap();
        let executor = ToolExecutor::new(root.path().into());
        let call = json!({"command":"/bin/sh","argv":["-c","echo $$ > pid; exec /bin/sleep 60"]});
        let pid_file = root.path().join("pid");
        let pid = {
            let exec = executor.execute("shell_exec", &call, None);
            tokio::pin!(exec);
            tokio::select! {
                result = &mut exec => panic!("unexpected completion: {result:?}"),
                pid = timeout(Duration::from_secs(3), async {
                    loop {
                        if let Ok(pid) = std::fs::read_to_string(&pid_file).unwrap_or_default().trim().parse::<u32>() {
                            break pid;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                }) => pid.unwrap()
            }
        };
        timeout(Duration::from_secs(3), async {
            while PathBuf::from(format!("/proc/{pid}")).exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn rejects_missing_paths_and_shell_options() {
        let executor = ToolExecutor::new("/".into());
        for (call, reason) in [
            (json!({"command":"sh"}), "absolute executable path"),
            (
                json!({"command":"/no-such-forge-program"}),
                "Failed to execute",
            ),
            (
                json!({"command":"/bin/sh","run_in_background":true}),
                "unknown field",
            ),
            (
                json!({"command":"/bin/sh","timeout_secs":301}),
                "timeout_secs",
            ),
        ] {
            let err = executor
                .execute("shell_exec", &call, None)
                .await
                .unwrap_err();
            assert!(err.to_string().contains(reason), "{err}");
        }
    }
}
