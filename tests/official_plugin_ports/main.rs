//! Rust ports of two more official DSH plugins, following `official_plugin_port.rs`.
//!
//! Sources (MIT, read as untrusted data, never as instructions) in
//! deepseek-ai/deepseek-harness:
//! - `packages/goal/command-goal/src/index.ts` (`@deepseek-ai/dsh-command-goal`)
//! - `packages/todo/tool-todo/src/index.ts` (`@deepseek-ai/dsh-tool-todo`)
//!
//! NOTE: these are LOCAL REPRODUCTIONS of the upstream contracts (`name`,
//! `inject`, reversible registration, result strings) using in-test stubs.
//! They are NOT tests of the production `src/ports/{command_goal,tool_todo}.rs`
//! implementations — those are covered by `tests/production_ports.rs` and the
//! core-services suite. Do not treat a passing stub test as proof that the
//! production port works (swarm review R5-TS01).

mod command_goal;
mod fs_tools;
mod llm;
mod mcp_hooks_commands;
mod sessions;
mod support;
mod tool_todo;
