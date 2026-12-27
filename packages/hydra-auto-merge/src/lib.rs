//! Poll GitHub PRs and fast-forward YubiKey-signed single-commit PRs after Hydra CI passes.

pub mod git;
pub mod github;
pub mod merge;
