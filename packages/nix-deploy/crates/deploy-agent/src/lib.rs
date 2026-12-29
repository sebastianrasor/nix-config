//! Pull-based NixOS deployment agent over Iroh with Harmonia proxy and auto-rollback.

pub mod cache_proxy;
pub mod daemon;
pub mod recovery;
pub mod state;
pub mod switch;
