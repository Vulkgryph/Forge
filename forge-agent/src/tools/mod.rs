// SPDX-License-Identifier: Apache-2.0
pub mod botauth;
pub mod custom;
pub mod documents;
#[cfg(feature = "bastion")]
mod bastion_exec;
#[cfg(feature = "bastion")]
pub(crate) mod build;
mod definitions;
mod executor;
pub mod papers;
pub mod patch;
pub mod refused;
pub mod search;
pub mod scratchpad;
pub mod web;

pub use definitions::{
    ask_question_definition, delegate_task_definition, enter_plan_mode_definition,
    message_subagent_definition,
};
pub use executor::{terminate_child, SpawnedCommand, ToolExecutor, ToolKind, DEFAULT_SHELL_WAIT_TIMEOUT_SECS};
pub use scratchpad::Scratchpad;
