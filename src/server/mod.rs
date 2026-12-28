//! The TCP server (ADR 0017): accepts connections, runs the handshake of
//! ADR 0018 and answers requests.
//!
//! This module only emits `tracing` events and spans. It never installs a
//! subscriber (the binary does), and events never carry document values.

mod config;
mod conn;
mod dispatch;
mod listener;
mod session;
mod stream;

pub use config::{FaultHook, ServerConfig};
pub use listener::{Server, ServerError, ServerHandle, ShutdownReport};
