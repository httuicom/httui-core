use serde::Serialize;
use std::path::PathBuf;

/// Everything needed to run one shell block. Built by the caller after it
/// resolved the block's `{{refs}}` (see [`super::script::rewrite_refs`])
/// and its `cwd` (see [`super::script::resolve_cwd`]).
#[derive(Debug, Clone)]
pub struct ShellParams {
    /// The command after ref rewriting; refs read their values from `env`.
    pub script: String,
    pub cwd: PathBuf,
    /// `None` runs until the command exits or is cancelled.
    pub timeout_ms: Option<u64>,
    /// Added to the inherited environment: the rewritten refs' values.
    pub env: Vec<(String, String)>,
    /// Values replaced by [`SECRET_MASK`] in every chunk and in the result.
    pub secrets: Vec<String>,
    /// Program run as `<shell> [-i] -c <script>`; `$SHELL` when `None`,
    /// `/bin/sh` when that is unset too.
    pub shell: Option<String>,
    /// Pass `-i` so the shell reads its rc file (aliases, functions).
    pub interactive: bool,
    /// `"json"` / `"text"` forces how stdout is read; `None` detects it.
    pub output: Option<String>,
}

pub const SECRET_MASK: &str = "••••••";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum ShellStream {
    Stdout,
    Stderr,
}

/// Output as it arrives, already masked. Sent for live display only; the
/// final [`ShellResponse`] carries the full text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellChunk {
    pub stream: ShellStream,
    pub text: String,
}

/// How a run ended. Cancellation is an error of the executor instead,
/// matching the HTTP and DB executors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ShellResponse {
    /// `None` when the process was killed by a signal or by the timeout.
    pub exit_code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    /// Both streams interleaved in arrival order, ANSI codes kept.
    pub raw: String,
    pub duration_ms: u64,
    /// A stream passed [`super::output::MAX_STREAM_BYTES`]; the rest was
    /// read and dropped.
    pub truncated: bool,
    pub timed_out: bool,
    /// `"json"` when stdout is a JSON object or array, else `"text"`.
    pub format: String,
}
