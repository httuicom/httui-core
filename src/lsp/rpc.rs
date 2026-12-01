//! JSON-RPC 2.0 client over [`LspTransport`]: id allocation, response
//! correlation, cancellation of abandoned requests, and a stream of
//! everything the server initiates.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use tokio::sync::{mpsc, oneshot};

use super::error::LspError;
use super::transport::{ExitInfo, LspSender, LspTransport, TransportEvent};

/// A JSON-RPC error object, as received in a response or sent back for a
/// server request.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, thiserror::Error)]
#[error("{message} (code {code})")]
pub struct ResponseError {
    pub code: i64,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<Value>,
}

impl ResponseError {
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
    pub const REQUEST_CANCELLED: i64 = -32800;

    pub fn new(code: i64, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            data: None,
        }
    }

    fn to_value(&self) -> Value {
        let mut error = json!({ "code": self.code, "message": self.message });
        if let Some(data) = &self.data {
            error["data"] = data.clone();
        }
        error
    }
}

/// Server-initiated traffic, in arrival order.
#[derive(Debug)]
pub enum ServerEvent {
    Notification {
        method: String,
        params: Value,
    },
    /// Must be answered with [`LspClient::respond`] using the same `id`.
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    /// Something unusable arrived (bad JSON, a non-message, an error reply
    /// without an id) or the stream broke; in the latter case `Exit`
    /// follows.
    Error(LspError),
    /// The server is gone. Always the last event; pending requests fail
    /// with [`LspError::Exited`].
    Exit(ExitInfo),
}

/// Cheap to clone; the server keeps running while any clone (or its
/// [`sender`](Self::sender)) is alive.
#[derive(Debug, Clone)]
pub struct LspClient {
    sender: LspSender,
    shared: Arc<Shared>,
}

impl LspClient {
    /// Take over a transport and start routing its messages. Must be
    /// called from inside a Tokio runtime.
    pub fn new(transport: LspTransport) -> (Self, mpsc::UnboundedReceiver<ServerEvent>) {
        let LspTransport { sender, events } = transport;
        let shared = Arc::new(Shared::default());
        let (tx, rx) = mpsc::unbounded_channel();
        tokio::spawn(dispatch(events, shared.clone(), tx));
        (Self { sender, shared }, rx)
    }

    pub fn sender(&self) -> &LspSender {
        &self.sender
    }

    /// Send a request and wait for its result. Dropping the future before
    /// the reply (a timeout, a lost `select!`) sends `$/cancelRequest`.
    /// `Value::Null` params are omitted from the message.
    pub async fn request(&self, method: &str, params: Value) -> Result<Value, LspError> {
        let (id, reply) = self.shared.register()?;
        let _in_flight = InFlight { client: self, id };
        self.sender.send(&envelope(Some(id), method, params))?;
        reply.await.unwrap_or(Err(LspError::Exited))
    }

    pub fn notify(&self, method: &str, params: Value) -> Result<(), LspError> {
        self.sender.send(&envelope(None, method, params))
    }

    /// Answer a [`ServerEvent::Request`].
    pub fn respond(&self, id: Value, result: Result<Value, ResponseError>) -> Result<(), LspError> {
        let mut message = json!({ "jsonrpc": "2.0", "id": id });
        match result {
            Ok(value) => message["result"] = value,
            Err(error) => message["error"] = error.to_value(),
        }
        self.sender.send(&message)
    }

    /// The spec's handshake: `shutdown`, wait for its reply (up to
    /// `timeout`), `exit`, then wait up to `timeout` again before killing.
    pub async fn shutdown(&self, timeout: Duration) -> ExitInfo {
        if self.sender.is_running() {
            let _ = tokio::time::timeout(timeout, self.request("shutdown", Value::Null)).await;
            let _ = self.notify("exit", Value::Null);
        }
        self.sender.wait_or_kill(timeout).await
    }
}

fn envelope(id: Option<i64>, method: &str, params: Value) -> Value {
    let mut message = Map::new();
    message.insert("jsonrpc".into(), "2.0".into());
    if let Some(id) = id {
        message.insert("id".into(), id.into());
    }
    message.insert("method".into(), method.into());
    // JSON-RPC allows only structured params; absent is the way to say none.
    if !params.is_null() {
        message.insert("params".into(), params);
    }
    Value::Object(message)
}

type Reply = Result<Value, LspError>;

#[derive(Default)]
struct Pending {
    waiters: HashMap<i64, oneshot::Sender<Reply>>,
    // Set when the server exits, under the same lock as `waiters`, so a
    // request registered afterwards fails instead of waiting forever.
    closed: bool,
}

#[derive(Debug)]
struct Shared {
    next_id: AtomicI64,
    pending: Mutex<Pending>,
}

impl std::fmt::Debug for Pending {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pending")
            .field("in_flight", &self.waiters.len())
            .field("closed", &self.closed)
            .finish()
    }
}

impl Default for Shared {
    fn default() -> Self {
        Self {
            next_id: AtomicI64::new(1),
            pending: Mutex::default(),
        }
    }
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn register(&self) -> Result<(i64, oneshot::Receiver<Reply>), LspError> {
        let mut pending = self.lock();
        if pending.closed {
            return Err(LspError::NotRunning);
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        pending.waiters.insert(id, tx);
        Ok((id, rx))
    }

    fn take(&self, id: i64) -> Option<oneshot::Sender<Reply>> {
        self.lock().waiters.remove(&id)
    }

    fn close(&self) {
        let mut pending = self.lock();
        pending.closed = true;
        pending.waiters.clear();
    }
}

struct InFlight<'a> {
    client: &'a LspClient,
    id: i64,
}

impl Drop for InFlight<'_> {
    fn drop(&mut self) {
        // Still registered means no reply arrived and the caller gave up.
        if self.client.shared.take(self.id).is_some() {
            let _ = self
                .client
                .notify("$/cancelRequest", json!({ "id": self.id }));
        }
    }
}

async fn dispatch(
    mut events: mpsc::UnboundedReceiver<TransportEvent>,
    shared: Arc<Shared>,
    out: mpsc::UnboundedSender<ServerEvent>,
) {
    while let Some(event) = events.recv().await {
        let forwarded = match event {
            TransportEvent::Message(message) => route(message, &shared),
            TransportEvent::InvalidJson(err) => Some(ServerEvent::Error(err.into())),
            TransportEvent::Failed(err) => Some(ServerEvent::Error(err.into())),
            TransportEvent::Exit(info) => {
                shared.close();
                Some(ServerEvent::Exit(info))
            }
        };
        if let Some(event) = forwarded {
            let _ = out.send(event);
        }
    }
    shared.close();
}

/// Resolve a response against `shared`, or turn the message into an event.
fn route(message: Value, shared: &Shared) -> Option<ServerEvent> {
    let Value::Object(mut message) = message else {
        return Some(ServerEvent::Error(LspError::InvalidMessage(format!(
            "expected an object, got {message}"
        ))));
    };
    let id = message.remove("id").filter(|id| !id.is_null());
    match message.remove("method") {
        Some(Value::String(method)) => {
            let params = message.remove("params").unwrap_or(Value::Null);
            Some(match id {
                Some(id) => ServerEvent::Request { id, method, params },
                None => ServerEvent::Notification { method, params },
            })
        }
        Some(other) => Some(ServerEvent::Error(LspError::InvalidMessage(format!(
            "method is not a string: {other}"
        )))),
        None => {
            let reply = match message.remove("error").filter(|e| !e.is_null()) {
                Some(error) => Err(match serde_json::from_value::<ResponseError>(error) {
                    Ok(error) => LspError::Rpc(error),
                    Err(err) => LspError::InvalidJson(err),
                }),
                None => Ok(message.remove("result").unwrap_or(Value::Null)),
            };
            match id {
                Some(id) => {
                    // Unknown ids are replies to requests the caller already
                    // abandoned; nobody is waiting for them.
                    if let Some(waiter) = id.as_i64().and_then(|id| shared.take(id)) {
                        let _ = waiter.send(reply);
                    }
                    None
                }
                // An id-less error reply means the server couldn't even
                // parse what it was sent.
                None => reply.err().map(ServerEvent::Error),
            }
        }
    }
}

#[cfg(test)]
mod tests;
