//! A spawned language server with framed stdio.
//!
//! Three background tasks own the process: a writer draining queued
//! frames into stdin, a supervisor reading stdout and reaping the child,
//! and (with [`StderrMode::Capture`]) a stderr collector. Handles never
//! touch the pipes directly, so [`LspSender::send`] is synchronous and
//! safe to call from any thread, frames never interleave, and the event
//! stream always ends with exactly one [`TransportEvent::Exit`].

use std::collections::VecDeque;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{ExitStatus, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::{Child, ChildStdin, ChildStdout};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tokio_util::sync::CancellationToken;

use super::error::LspError;
use super::framing::{self, FrameReader, FramingError};

/// How long a server gets to exit on its own after its stdin closes or
/// its stdout ends before it is killed.
pub const DEFAULT_EXIT_GRACE: Duration = Duration::from_secs(2);

/// After the process is reaped, how long to keep reading stdout (and
/// stderr) in case a grandchild still holds the pipe open.
const DRAIN_AFTER_EXIT: Duration = Duration::from_millis(500);
const STDERR_TAIL_LINES: usize = 50;
const STDERR_LINE_MAX: usize = 2048;
// A string id can't collide with the numeric ids JSON-RPC clients
// allocate, so a caller's own request tracking never sees it as theirs.
const SHUTDOWN_REQUEST_ID: &str = "httui-transport-shutdown";

/// What happens to the server's stderr.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StderrMode {
    #[default]
    Discard,
    /// Share the host's stderr. Not for a TUI: it would draw over the UI.
    Inherit,
    /// Keep the last lines and report them in [`ExitInfo::stderr_tail`].
    Capture,
}

/// How to start the server.
#[derive(Debug, Clone)]
pub struct LspCommand {
    pub program: PathBuf,
    pub args: Vec<OsString>,
    pub current_dir: Option<PathBuf>,
    pub envs: Vec<(OsString, OsString)>,
    pub stderr: StderrMode,
    pub exit_grace: Duration,
}

impl LspCommand {
    pub fn new(program: impl Into<PathBuf>) -> Self {
        Self {
            program: program.into(),
            args: Vec::new(),
            current_dir: None,
            envs: Vec::new(),
            stderr: StderrMode::default(),
            exit_grace: DEFAULT_EXIT_GRACE,
        }
    }

    pub fn arg(mut self, arg: impl Into<OsString>) -> Self {
        self.args.push(arg.into());
        self
    }

    pub fn args<I, S>(mut self, args: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<OsString>,
    {
        self.args.extend(args.into_iter().map(Into::into));
        self
    }

    pub fn current_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.current_dir = Some(dir.into());
        self
    }

    pub fn env(mut self, key: impl Into<OsString>, value: impl Into<OsString>) -> Self {
        self.envs.push((key.into(), value.into()));
        self
    }

    pub fn stderr(mut self, mode: StderrMode) -> Self {
        self.stderr = mode;
        self
    }

    pub fn exit_grace(mut self, grace: Duration) -> Self {
        self.exit_grace = grace;
        self
    }
}

/// How the server went away.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ExitInfo {
    /// `None` when the exit status couldn't be collected.
    pub status: Option<ExitStatus>,
    /// Last stderr lines, oldest first; empty unless captured.
    pub stderr_tail: Vec<String>,
}

impl ExitInfo {
    pub fn success(&self) -> bool {
        self.status.is_some_and(|s| s.success())
    }
}

#[derive(Debug)]
pub enum TransportEvent {
    /// One complete message from the server.
    Message(Value),
    /// A correctly framed body that isn't JSON. Framing is still in sync,
    /// so reading continues.
    InvalidJson(serde_json::Error),
    /// stdout can't be read as LSP anymore; the server is killed and
    /// [`Exit`](Self::Exit) follows.
    Failed(FramingError),
    /// The process is gone. Always the last event.
    Exit(ExitInfo),
}

/// A running server: the sending half plus its event stream. Destructure
/// it to hand each half to a different owner.
#[derive(Debug)]
pub struct LspTransport {
    pub sender: LspSender,
    pub events: mpsc::UnboundedReceiver<TransportEvent>,
}

impl LspTransport {
    /// Start the server with piped stdin/stdout. Must be called from
    /// inside a Tokio runtime, which then hosts the background tasks.
    ///
    /// Dropping every [`LspSender`] clone closes the server's stdin and
    /// kills it if it hasn't exited after [`LspCommand::exit_grace`]; if
    /// the runtime shuts down first the child is killed outright.
    pub fn spawn(command: &LspCommand) -> Result<Self, LspError> {
        let program = command.program.display().to_string();
        let mut cmd = tokio::process::Command::new(&command.program);
        cmd.args(&command.args)
            .envs(command.envs.iter().map(|(k, v)| (k, v)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(match command.stderr {
                StderrMode::Discard => Stdio::null(),
                StderrMode::Inherit => Stdio::inherit(),
                StderrMode::Capture => Stdio::piped(),
            })
            .kill_on_drop(true);
        if let Some(dir) = &command.current_dir {
            cmd.current_dir(dir);
        }
        let mut child = cmd.spawn().map_err(|source| LspError::Spawn {
            program: program.clone(),
            source,
        })?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(LspError::Spawn {
                program,
                source: std::io::Error::other("stdio was not piped"),
            });
        };
        let pid = child.id();
        let stderr = child.stderr.take().map(|pipe| {
            let tail = StderrTail::default();
            (tokio::spawn(collect_stderr(pipe, tail.clone())), tail)
        });

        let (frames_tx, frames_rx) = mpsc::unbounded_channel();
        let (events_tx, events_rx) = mpsc::unbounded_channel();
        let (exit_tx, exit_rx) = watch::channel(None);
        let kill = CancellationToken::new();
        let stdin_closed = CancellationToken::new();
        let gone = CancellationToken::new();

        tokio::spawn(write_frames(
            stdin,
            frames_rx,
            stdin_closed.clone(),
            gone.clone(),
        ));
        tokio::spawn(supervise(Supervised {
            child,
            reader: FrameReader::new(stdout),
            events: events_tx,
            kill: kill.clone(),
            stdin_closed,
            gone,
            stderr,
            exit: exit_tx,
            grace: command.exit_grace,
        }));

        Ok(Self {
            sender: LspSender {
                frames: frames_tx,
                kill,
                exit: exit_rx,
                pid,
            },
            events: events_rx,
        })
    }
}

/// Writes to the server. Cheap to clone; the server keeps running while
/// any clone is alive.
#[derive(Debug, Clone)]
pub struct LspSender {
    frames: mpsc::UnboundedSender<Vec<u8>>,
    kill: CancellationToken,
    exit: watch::Receiver<Option<ExitInfo>>,
    pid: Option<u32>,
}

impl LspSender {
    /// Queue one message. Never blocks; delivery failures after this
    /// point surface as the server's exit.
    pub fn send(&self, message: &Value) -> Result<(), LspError> {
        self.send_raw(&message.to_string())
    }

    /// Queue an already-serialized JSON message as is, for hosts that
    /// relay messages they didn't build.
    pub fn send_raw(&self, json: &str) -> Result<(), LspError> {
        if self.exit.borrow().is_some() {
            return Err(LspError::NotRunning);
        }
        self.frames
            .send(framing::encode(json.as_bytes()))
            .map_err(|_| LspError::NotRunning)
    }

    /// `false` once the exit has been observed or stdin is unusable.
    pub fn is_running(&self) -> bool {
        self.exit.borrow().is_none() && !self.frames.is_closed()
    }

    pub fn exit_info(&self) -> Option<ExitInfo> {
        self.exit.borrow().clone()
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    /// Kill the server now. [`wait`](Self::wait) for it to be reaped.
    pub fn kill(&self) {
        self.kill.cancel();
    }

    /// Resolve once the process is gone.
    pub async fn wait(&self) -> ExitInfo {
        let mut exit = self.exit.clone();
        let info = match exit.wait_for(Option::is_some).await {
            Ok(info) => info.clone(),
            // The supervisor was dropped without reporting: its runtime is
            // shutting down and `kill_on_drop` took the child with it.
            Err(_) => None,
        };
        info.unwrap_or_default()
    }

    /// Wait up to `grace` for the server to exit, then kill it.
    pub async fn wait_or_kill(&self, grace: Duration) -> ExitInfo {
        match tokio::time::timeout(grace, self.wait()).await {
            Ok(info) => info,
            Err(_) => {
                self.kill();
                self.wait().await
            }
        }
    }

    /// Send `shutdown` then `exit` back to back and wait up to `grace`
    /// before killing. The `shutdown` reply still arrives on the event
    /// stream. For the spec's handshake (wait for the reply before
    /// `exit`) use [`LspClient::shutdown`](super::LspClient::shutdown).
    pub async fn shutdown(&self, grace: Duration) -> ExitInfo {
        if self.is_running() {
            let _ = self.send(&json!({
                "jsonrpc": "2.0",
                "id": SHUTDOWN_REQUEST_ID,
                "method": "shutdown",
            }));
            let _ = self.send(&json!({ "jsonrpc": "2.0", "method": "exit" }));
        }
        self.wait_or_kill(grace).await
    }
}

async fn write_frames(
    mut stdin: ChildStdin,
    mut frames: mpsc::UnboundedReceiver<Vec<u8>>,
    closed: CancellationToken,
    gone: CancellationToken,
) {
    loop {
        let frame = tokio::select! {
            frame = frames.recv() => frame,
            _ = gone.cancelled() => None,
        };
        let Some(frame) = frame else { break };
        if stdin.write_all(&frame).await.is_err() || stdin.flush().await.is_err() {
            break;
        }
    }
    // EOF on stdin is how the server learns its client is gone.
    drop(stdin);
    closed.cancel();
}

struct Supervised {
    child: Child,
    reader: FrameReader<ChildStdout>,
    events: mpsc::UnboundedSender<TransportEvent>,
    kill: CancellationToken,
    stdin_closed: CancellationToken,
    gone: CancellationToken,
    stderr: Option<(JoinHandle<()>, StderrTail)>,
    exit: watch::Sender<Option<ExitInfo>>,
    grace: Duration,
}

async fn supervise(s: Supervised) {
    let Supervised {
        mut child,
        mut reader,
        events,
        kill,
        stdin_closed,
        gone,
        stderr,
        exit,
        grace,
    } = s;
    let mut status: Option<Option<ExitStatus>> = None;
    let mut reading = true;
    let mut killed = false;
    // While the child runs: when to kill it. Once reaped: when to stop
    // waiting for stdout EOF.
    let mut deadline: Option<Instant> = None;

    while status.is_none() || reading {
        let timer = async move {
            match deadline {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            frame = reader.next_frame(), if reading => match frame {
                Ok(Some(body)) => {
                    let _ = events.send(decode(&body));
                }
                Ok(None) => {
                    reading = false;
                    if status.is_some() {
                        deadline = None;
                    } else if deadline.is_none() {
                        deadline = Some(Instant::now() + grace);
                    }
                }
                Err(err) => {
                    let _ = events.send(TransportEvent::Failed(err));
                    reading = false;
                    if status.is_none() && !killed {
                        let _ = child.start_kill();
                        killed = true;
                    }
                }
            },
            result = child.wait(), if status.is_none() => {
                status = Some(result.ok());
                deadline = reading.then(|| Instant::now() + DRAIN_AFTER_EXIT);
            }
            _ = kill.cancelled(), if status.is_none() && !killed => {
                let _ = child.start_kill();
                killed = true;
            }
            _ = stdin_closed.cancelled(), if status.is_none() && !killed && deadline.is_none() => {
                deadline = Some(Instant::now() + grace);
            }
            _ = timer, if deadline.is_some() => {
                deadline = None;
                if status.is_some() {
                    reading = false;
                } else if !killed {
                    let _ = child.start_kill();
                    killed = true;
                }
            }
        }
    }

    let stderr_tail = match stderr {
        Some((mut task, tail)) => {
            let _ = tokio::time::timeout(DRAIN_AFTER_EXIT, &mut task).await;
            task.abort();
            tail.snapshot()
        }
        None => Vec::new(),
    };
    let info = ExitInfo {
        status: status.flatten(),
        stderr_tail,
    };
    // Publish before the event so a consumer reacting to `Exit` already
    // sees `is_running() == false`.
    exit.send_replace(Some(info.clone()));
    gone.cancel();
    let _ = events.send(TransportEvent::Exit(info));
}

fn decode(body: &[u8]) -> TransportEvent {
    match serde_json::from_slice(body) {
        Ok(message) => TransportEvent::Message(message),
        Err(err) => TransportEvent::InvalidJson(err),
    }
}

#[derive(Clone, Default)]
struct StderrTail(Arc<Mutex<VecDeque<String>>>);

impl StderrTail {
    fn push(&self, line: &[u8]) {
        let text = String::from_utf8_lossy(line)
            .trim_end_matches('\r')
            .to_string();
        let mut lines = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if lines.len() == STDERR_TAIL_LINES {
            lines.pop_front();
        }
        lines.push_back(text);
    }

    fn snapshot(&self) -> Vec<String> {
        let lines = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        lines.iter().cloned().collect()
    }
}

async fn collect_stderr(mut pipe: impl AsyncRead + Unpin, tail: StderrTail) {
    let mut chunk = [0u8; 4096];
    let mut line = Vec::new();
    loop {
        let n = match pipe.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        for &byte in &chunk[..n] {
            if byte == b'\n' {
                tail.push(&line);
                line.clear();
            } else if line.len() < STDERR_LINE_MAX {
                line.push(byte);
            }
        }
    }
    if !line.is_empty() {
        tail.push(&line);
    }
}

#[cfg(test)]
mod tests;
