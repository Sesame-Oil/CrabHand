//! Shared runtime for the CLI, editor adapter, terminal, and browser.
//! Front ends translate input and events; this crate owns provider calls, transcripts, and workspace operations.

pub mod agent;
pub mod attachments;
pub mod auth;
pub mod commands;
pub mod config;
pub mod connections;
pub mod context;
pub mod copilot;
mod hooks;
pub mod image_blobs;
pub mod instructions;
pub mod mcp;
pub mod models;
mod progress;
pub mod provider;
pub mod services;
pub mod session;
pub mod snapshots;
pub mod suggestion;
mod tool;
pub mod usage;
pub mod vertex;
pub mod wire;
pub mod worktree;

pub mod questions;
