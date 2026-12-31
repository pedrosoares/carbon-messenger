//! Carbonis server library: the HTTP API, WebSocket endpoint, storage and
//! permission checks. The binary in `main.rs` wires this up and listens.

pub mod announcements;
pub mod audit;
pub mod auth;
pub mod automod;
pub mod avatars;
pub mod bots;
pub mod commands;
pub mod error;
pub mod events;
pub mod forum;
pub mod github;
pub mod onboarding;
pub mod permissions;
pub mod routes;
pub mod search;
pub mod stage;
pub mod state;
pub mod threads;
pub mod uploads;
pub mod verification;
pub mod voice;
pub mod voice_cloudflare;
pub mod webhooks;
pub mod welcome;
pub mod ws;

pub mod activities;

pub use state::{open_db, AppState, Hub, SharedHub};
