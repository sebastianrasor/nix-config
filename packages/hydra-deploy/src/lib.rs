//! Publish NixOS deployments from Hydra to GitHub Deployments and Check Runs via NATS.

pub mod format;
pub mod github;
pub mod log_server;
pub mod models;
pub mod nats;
pub mod notify;
pub mod status;
