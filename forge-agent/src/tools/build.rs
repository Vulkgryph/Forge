// SPDX-License-Identifier: Apache-2.0
//! Bastion build plans contain data only. The main agent gates each invocation.
use super::bastion_exec::Foreground;
use crate::api::types::{FunctionDefinition, ToolDefinition};
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::{collections::BTreeMap, path::Path};

pub fn definition() -> ToolDefinition {
    ToolDefinition {
        tool_type: "function".into(),
        function: FunctionDefinition {
            name: "build".into(),
            description: "Compile and link an existing .vg using the configured Bastion toolchain. Supply absolute paths and fresh object and image names. Set run=true only to execute the image. Each shell_exec stage needs separate approval. Stops on first failure.".into(),
            parameters: json!({
                "type":"object",
                "properties":{
                    "source":{"type":"string"},
                    "object":{"type":"string"},
                    "image":{"type":"string"},
                    "run":{"type":"boolean","default":false}
                },
                "required":["source","object","image"],
                "additionalProperties":false
            }),
        },
    }
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Toolchain {
    compile: Program,
    link: Program,
    run: Program,
}

#[derive(Default, Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Program {
    program: String,
    argv: Vec<String>,
    env: BTreeMap<String, String>,
    working_dir: Option<String>,
    timeout_secs: Option<u64>,
    stdout_contains: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    source: String,
    object: String,
    image: String,
    #[serde(default)]
    run: bool,
}

pub struct Stage {
    pub name: &'static str,
    pub args: Value,
    artifact: Option<String>,
    marker: Option<String>,
    pub passed: bool,
}

impl Stage {
    // Check after approval, immediately before spawning. Never accept stale output.
    pub fn check_destination(&self) -> Result<()> {
        if let Some(path) = &self.artifact {
            match std::fs::symlink_metadata(path) {
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
                Err(e) => return Err(e).context("cannot inspect output path"),
                Ok(_) => anyhow::bail!("output already exists: {path}"),
            }
        }
        Ok(())
    }

    pub fn finish(&mut self, output: Foreground) -> String {
        let failure = if output.code != Some(0) {
            Some("stage did not exit successfully")
        } else if self.artifact.as_ref().is_some_and(|p| {
            !std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file() && m.len() > 0)
        }) {
            Some("expected a nonempty regular output file")
        } else if self
            .marker
            .as_ref()
            .is_some_and(|m| !output.stdout.windows(m.len()).any(|w| w == m.as_bytes()))
        {
            Some("expected marker missing from captured stdout")
        } else {
            None
        };
        if let Some(reason) = failure {
            format!("Tool error: {reason}\n{}", output.text)
        } else {
            self.passed = true;
            output.text
        }
    }
}

impl Toolchain {
    pub fn plan(&self, arguments: &str) -> Result<Vec<Stage>> {
        let req: Request = serde_json::from_str(arguments)?;
        for path in [&req.source, &req.object, &req.image] {
            ensure!(
                Path::new(path).is_absolute(),
                "build requires absolute paths"
            );
        }
        ensure!(req.source.ends_with(".vg"), "expected a .vg source");
        ensure!(
            req.object != req.image && req.source != req.object && req.source != req.image,
            "source, object and image must be distinct"
        );
        let expand = |arg: &str| match arg {
            "{source}" => req.source.clone(),
            "{object}" => req.object.clone(),
            "{image}" => req.image.clone(),
            _ => arg.to_owned(),
        };
        let mut stages = Vec::new();
        for (name, spec, artifact, required) in [
            (
                "compile",
                &self.compile,
                Some(&req.object),
                &["{source}", "{object}"][..],
            ),
            (
                "link",
                &self.link,
                Some(&req.image),
                &["{object}", "{image}"][..],
            ),
            ("run", &self.run, None, &["{image}"][..]),
        ] {
            if name == "run" && !req.run {
                break;
            }
            let command = if name == "run" && spec.program == "{image}" {
                &req.image
            } else {
                &spec.program
            };
            ensure!(
                Path::new(command).is_absolute(),
                "configure an absolute toolchain.{name}.program"
            );
            for &token in required {
                ensure!(
                    spec.argv.iter().any(|s| s == token)
                        || (name == "run" && spec.program == token),
                    "toolchain.{name} needs {token} as a separate argument or run program"
                );
            }
            let cwd = spec.working_dir.as_deref().unwrap_or("/");
            let secs = spec.timeout_secs.unwrap_or(120);
            ensure!(
                Path::new(cwd).is_absolute(),
                "{name}: expected absolute working_dir"
            );
            ensure!(
                (1..=300).contains(&secs),
                "{name}: timeout_secs must be 1..=300"
            );
            ensure!(
                spec.stdout_contains.as_deref() != Some(""),
                "{name}: empty stdout marker"
            );
            ensure!(
                spec.env
                    .keys()
                    .all(|key| !key.is_empty() && !key.contains('=')),
                "{name}: invalid environment name"
            );
            stages.push(Stage {
                name,
                args: json!({
                    "command": command,
                    "argv": spec.argv.iter().map(|s| expand(s)).collect::<Vec<_>>(),
                    "env": spec.env,
                    "working_dir": cwd,
                    "timeout_secs": secs
                }),
                artifact: artifact.cloned(),
                marker: spec.stdout_contains.clone(),
                passed: false,
            });
        }
        Ok(stages)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_image_and_fresh_destinations() {
        let toolchain: Toolchain = toml::from_str(
            r#"
[compile]
program = "/compiler"
argv = ["{source}", "{object}"]
[link]
program = "/link"
argv = ["{object}", "{image}"]
[run]
program = "{image}"
"#,
        )
        .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let obj = dir.path().join("existing.o");
        std::fs::write(&obj, "stale").unwrap();
        let mut args = json!({"source":"/hello.vg","object":obj,"image":"/hello"});
        let plan = toolchain.plan(&args.to_string()).unwrap();
        assert_eq!(plan.len(), 2);
        assert!(plan[0].check_destination().is_err());
        args["run"] = json!(true);
        let plan = toolchain.plan(&args.to_string()).unwrap();
        assert_eq!(
            plan[2].args,
            json!({"command":"/hello","argv":[],"env":{},"working_dir":"/","timeout_secs":120})
        );
    }
}
