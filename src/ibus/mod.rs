//! IBus integration layer
//!
//! Implements the org.freedesktop.IBus.Engine D-Bus interface
//! using the zbus crate for pure-Rust D-Bus communication.
//!
//! Architecture:
//! - BonolithEngine: implements org.freedesktop.IBus.Engine (key events, preedit, commit)
//! - BonolithFactory: implements org.freedesktop.IBus.Factory (engine creation)
//! - Component XML: registration file for IBus daemon

mod config;
mod engine_impl;
mod factory;
pub mod keymap;

pub use factory::start_ibus_service;

/// Turn any error into the D-Bus `org.freedesktop.DBus.Error.Failed` reply
/// that the IBus methods return.
fn dbus_failed(e: impl std::fmt::Display) -> zbus::fdo::Error {
    zbus::fdo::Error::Failed(e.to_string())
}
