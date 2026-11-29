//! feet: a terminal and multiplexer whose scrollback is still there tomorrow.

pub mod client;
pub mod config;
pub mod draw;
pub mod keys;
pub mod layout;
pub mod pane;
pub mod proto;
pub mod pty;
pub mod runtime;
pub mod scrollback;
pub mod search;
pub mod server;
pub mod store;
pub mod vt;
#[cfg(feature = "window")]
pub mod window;
