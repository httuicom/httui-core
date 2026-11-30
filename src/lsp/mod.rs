//! Client side of the stdio connection to the `httui-lsp` language
//! server, shared by every frontend that hosts it.
//!
//! Layers, each usable on its own:
//! - [`binary`] — where the executable is.
//! - [`framing`] — `Content-Length` message framing: a sans-IO decoder
//!   plus an async reader.
//! - [`LspTransport`] — the spawned process: queue framed JSON, receive
//!   parsed messages and a final exit event. Enough for a host that relays
//!   raw messages to another client (the desktop webview).
//! - [`LspClient`] — JSON-RPC on top: request ids, response correlation,
//!   cancellation, server-initiated messages as events.

pub mod binary;
mod error;
pub mod framing;
mod rpc;
mod transport;

#[cfg(all(test, unix))]
mod fake_server;

pub use binary::{
    bundled_exe_dir, resolve_lsp_binary, resolve_lsp_binary_from, LSP_BIN_ENV, LSP_BIN_NAME,
};
pub use error::LspError;
pub use framing::{FrameDecoder, FrameReader, FramingError};
pub use rpc::{LspClient, ResponseError, ServerEvent};
pub use transport::{
    ExitInfo, LspCommand, LspSender, LspTransport, StderrMode, TransportEvent, DEFAULT_EXIT_GRACE,
};
