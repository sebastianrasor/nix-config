//! Automatic Jujutsu workspace pool and Antigravity lifecycle hooks.
//!
//! Manages an auto-growing pool of Jujutsu (`jj`) workspaces under
//! `<workspace_root>/.worktrees/<repo>/slot-<N>`, coordinated via exclusive
//! per-repository file locks, and implements Antigravity's `SessionStart`,
//! `PreInvocation`, `PreToolUse`, and `Stop` lifecycle hooks.

pub mod hook;
pub mod pool;
