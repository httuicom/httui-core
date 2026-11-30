//! A shell-script LSP peer for the transport and client tests. It reads
//! Content-Length frames and reacts by method name:
//!
//! - `initialize` → result, then a `window/logMessage` notification
//! - `fail` → error reply (-32601)
//! - `ping` → a `workspace/configuration` request with id `"srv-1"`
//! - any message without a method (a client reply) → `test/responseReceived`
//! - `$/cancelRequest` → `test/cancelled`
//! - `shutdown` → null result; `exit` → exit 0; `die` → exit 3
//! - `boom` → a stderr line, then non-protocol output on stdout
//! - `hang` → nothing

use std::time::Duration;

use serde_json::Value;
use tempfile::TempDir;
use tokio::sync::mpsc;

use super::transport::{LspCommand, StderrMode, TransportEvent};

const SCRIPT: &str = r##"
send() { printf 'Content-Length: %s\r\n\r\n%s' "${#1}" "$1"; }
len=0
while IFS= read -r line; do
  line=$(printf '%s' "$line" | tr -d '\r')
  case "$line" in
    [Cc]ontent-[Ll]ength:*) len=$(printf '%s' "${line#*:}" | tr -d ' ') ;;
    '')
      body=$(dd bs=1 count="$len" 2>/dev/null)
      id=$(printf '%s' "$body" | sed -nE 's/.*"id":("[^"]*"|[0-9]+).*/\1/p')
      method=$(printf '%s' "$body" | sed -nE 's/.*"method":"([^"]*)".*/\1/p')
      case "$method" in
        initialize)
          send '{"jsonrpc":"2.0","id":'"$id"',"result":{"capabilities":{}}}'
          send '{"jsonrpc":"2.0","method":"window/logMessage","params":{"type":3,"message":"ready"}}' ;;
        fail)
          send '{"jsonrpc":"2.0","id":'"$id"',"error":{"code":-32601,"message":"no such method"}}' ;;
        ping)
          send '{"jsonrpc":"2.0","id":"srv-1","method":"workspace/configuration","params":{"items":[]}}' ;;
        '')
          send '{"jsonrpc":"2.0","method":"test/responseReceived","params":{}}' ;;
        '$/cancelRequest')
          send '{"jsonrpc":"2.0","method":"test/cancelled","params":{}}' ;;
        shutdown)
          send '{"jsonrpc":"2.0","id":'"$id"',"result":null}' ;;
        exit) exit 0 ;;
        die) exit 3 ;;
        boom)
          echo 'boom: breaking the framing' >&2
          printf 'this is not a header\r\n\r\n' ;;
        hang) ;;
      esac ;;
  esac
done
"##;

/// Upper bound for any single wait in these tests, so a broken fake fails
/// the test instead of hanging CI.
pub(crate) const WAIT: Duration = Duration::from_secs(10);

pub(crate) struct FakeServer {
    // Keeps the script on disk for the server's lifetime.
    _dir: TempDir,
    pub(crate) command: LspCommand,
}

pub(crate) fn fake_server() -> FakeServer {
    let dir = tempfile::tempdir().unwrap();
    let script = dir.path().join("fake-lsp.sh");
    std::fs::write(&script, SCRIPT).unwrap();
    // Run through `sh` rather than exec'ing the file: exec'ing a script
    // that was just written races with concurrent test forks (ETXTBSY).
    let command = LspCommand::new("/bin/sh")
        .arg(&script)
        .stderr(StderrMode::Capture);
    FakeServer { _dir: dir, command }
}

pub(crate) async fn next_event(
    events: &mut mpsc::UnboundedReceiver<TransportEvent>,
) -> TransportEvent {
    tokio::time::timeout(WAIT, events.recv())
        .await
        .expect("timed out waiting for a transport event")
        .expect("event stream ended without Exit")
}

pub(crate) async fn next_message(events: &mut mpsc::UnboundedReceiver<TransportEvent>) -> Value {
    match next_event(events).await {
        TransportEvent::Message(message) => message,
        other => panic!("expected a message, got {other:?}"),
    }
}
