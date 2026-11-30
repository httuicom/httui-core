//! Runs a shell block: `<shell> [-i] -c <script>` in its own session with no
//! stdin and no controlling terminal, so an interactive shell can't take
//! over the caller's terminal and a program asking for `/dev/tty` fails
//! instead of hanging. stdout and stderr stream out as they arrive;
//! cancel and timeout kill the whole process group.

pub mod output;
pub mod script;
pub mod types;

use std::process::Stdio;
use std::time::{Duration, Instant};

use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::ExecutorError;
use output::{detect_format, mask, OutputBuffer, Utf8Decoder};
pub use script::{resolve_cwd, rewrite_refs, PreparedScript};
pub use types::{ShellChunk, ShellParams, ShellResponse, ShellStream, SECRET_MASK};

/// Time between the polite and the forced kill of a process group.
const KILL_GRACE: Duration = Duration::from_millis(500);

pub struct ShellExecutor;

impl ShellExecutor {
    /// Run `params`, calling `on_chunk` with each piece of output. Returns
    /// once the process exits or the timeout fires (`timed_out` set, the
    /// output so far kept); `Err` mentioning "cancelled" when `cancel`
    /// fires, or when the process can't start.
    pub async fn execute_streamed<F>(
        &self,
        params: ShellParams,
        cancel: CancellationToken,
        on_chunk: F,
    ) -> Result<ShellResponse, ExecutorError>
    where
        F: Fn(ShellChunk) + Send,
    {
        if !params.cwd.is_dir() {
            return Err(ExecutorError(format!(
                "cwd not found: {}",
                params.cwd.display()
            )));
        }
        let started = Instant::now();
        let mut child = spawn(&params)?;
        let pid = child.id();
        let (tx, mut rx) = mpsc::unbounded_channel();
        if let Some(stdout) = child.stdout.take() {
            tokio::spawn(pump(stdout, ShellStream::Stdout, tx.clone()));
        }
        if let Some(stderr) = child.stderr.take() {
            tokio::spawn(pump(stderr, ShellStream::Stderr, tx.clone()));
        }
        drop(tx);

        let deadline = params
            .timeout_ms
            .map(|ms| tokio::time::Instant::now() + Duration::from_millis(ms));
        let timeout = async {
            match deadline {
                Some(at) => tokio::time::sleep_until(at).await,
                None => std::future::pending().await,
            }
        };
        tokio::pin!(timeout);

        let mut out = OutputBuffer::default();
        let mut timed_out = false;
        let mut streams_open = true;
        let mut exit = None;
        loop {
            tokio::select! {
                chunk = rx.recv(), if streams_open => match chunk {
                    Some((stream, text)) => {
                        let text = mask(&text, &params.secrets);
                        out.append(stream, &text);
                        on_chunk(ShellChunk { stream, text });
                    }
                    None => streams_open = false,
                },
                status = child.wait(), if exit.is_none() => {
                    exit = Some(status.map_err(|e| ExecutorError(format!("wait failed: {e}")))?);
                }
                _ = cancel.cancelled() => {
                    kill_group(&mut child, pid).await;
                    return Err(ExecutorError("command cancelled".into()));
                }
                _ = &mut timeout => {
                    kill_group(&mut child, pid).await;
                    timed_out = true;
                    break;
                }
            }
            if exit.is_some() && !streams_open {
                break;
            }
        }
        // After a kill, take what the readers still flush.
        while let Ok((stream, text)) = rx.try_recv() {
            out.append(stream, &mask(&text, &params.secrets));
        }
        out.mask_all(&params.secrets);
        let format = detect_format(&out.stdout, params.output.as_deref()).to_string();
        Ok(ShellResponse {
            exit_code: if timed_out {
                None
            } else {
                exit.and_then(|s| s.code())
            },
            stdout: out.stdout,
            stderr: out.stderr,
            raw: out.raw,
            duration_ms: started.elapsed().as_millis() as u64,
            truncated: out.truncated,
            timed_out,
            format,
        })
    }
}

fn spawn(params: &ShellParams) -> Result<tokio::process::Child, ExecutorError> {
    let shell = params
        .shell
        .clone()
        .or_else(|| std::env::var("SHELL").ok().filter(|s| !s.is_empty()))
        .unwrap_or_else(|| "/bin/sh".into());
    let mut cmd = tokio::process::Command::new(&shell);
    if params.interactive {
        cmd.arg("-i");
    }
    cmd.arg("-c")
        .arg(&params.script)
        .current_dir(&params.cwd)
        .envs(params.env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    // SAFETY: `setsid` is async-signal-safe and touches no Rust state; it
    // detaches the child from the caller's terminal and makes it the
    // leader of a new process group that `kill_group` can signal.
    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    cmd.spawn()
        .map_err(|e| ExecutorError(format!("could not start {shell}: {e}")))
}

/// Read one stream until EOF, sending decoded text as it arrives.
async fn pump<R>(
    mut reader: R,
    stream: ShellStream,
    tx: mpsc::UnboundedSender<(ShellStream, String)>,
) where
    R: tokio::io::AsyncRead + Unpin,
{
    let mut decoder = Utf8Decoder::default();
    let mut buf = [0u8; 8192];
    loop {
        match reader.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let text = decoder.push(&buf[..n]);
                if !text.is_empty() && tx.send((stream, text)).is_err() {
                    return;
                }
            }
        }
    }
    let tail = decoder.finish();
    if !tail.is_empty() {
        let _ = tx.send((stream, tail));
    }
}

/// SIGTERM the process group, then SIGKILL whatever is left after a grace
/// period, so pipelines and background children go too.
async fn kill_group(child: &mut tokio::process::Child, pid: Option<u32>) {
    #[cfg(unix)]
    if let Some(pid) = pid.and_then(|p| i32::try_from(p).ok()) {
        // SAFETY: plain syscalls on the group the child leads (see `spawn`).
        unsafe {
            libc::killpg(pid, libc::SIGTERM);
        }
        if tokio::time::timeout(KILL_GRACE, child.wait()).await.is_ok() {
            unsafe {
                libc::killpg(pid, libc::SIGKILL);
            }
            return;
        }
        unsafe {
            libc::killpg(pid, libc::SIGKILL);
        }
    }
    #[cfg(not(unix))]
    let _ = pid;
    let _ = child.kill().await;
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    fn params(script: &str) -> ShellParams {
        ShellParams {
            script: script.into(),
            cwd: std::env::temp_dir(),
            timeout_ms: None,
            env: Vec::new(),
            secrets: Vec::new(),
            shell: Some("/bin/sh".into()),
            interactive: false,
            output: None,
        }
    }

    async fn run(p: ShellParams) -> Result<ShellResponse, ExecutorError> {
        ShellExecutor
            .execute_streamed(p, CancellationToken::new(), |_| {})
            .await
    }

    #[tokio::test]
    async fn captures_both_streams_and_the_exit_code() {
        let r = run(params("echo out; echo err >&2; exit 3")).await.unwrap();
        assert_eq!(r.exit_code, Some(3));
        assert_eq!(r.stdout, "out\n");
        assert_eq!(r.stderr, "err\n");
        assert!(r.raw.contains("out\n") && r.raw.contains("err\n"));
        assert_eq!(r.format, "text");
        assert!(!r.timed_out && !r.truncated);
    }

    #[tokio::test]
    async fn refs_arrive_through_the_environment_untouched() {
        let prepared = rewrite_refs("printf '%s|' {{V}} \"in {{V}}\" '{{V}}'", |_| {
            Ok("a b; $(touch /tmp/httui-nope)".into())
        })
        .unwrap();
        let mut p = params(&prepared.script);
        p.env = prepared.env;
        let r = run(p).await.unwrap();
        assert_eq!(
            r.stdout,
            "a b; $(touch /tmp/httui-nope)|in a b; $(touch /tmp/httui-nope)|a b; $(touch /tmp/httui-nope)|"
        );
    }

    #[tokio::test]
    async fn runs_in_the_cwd_and_detects_json() {
        let dir = tempfile::tempdir().unwrap();
        let mut p = params("pwd >/dev/null; printf '{\"ok\": true}'");
        p.cwd = dir.path().to_path_buf();
        let r = run(p).await.unwrap();
        assert_eq!(r.format, "json");
        let mut p = params("pwd");
        p.cwd = dir.path().to_path_buf();
        let r = run(p).await.unwrap();
        let canonical = std::fs::canonicalize(dir.path()).unwrap();
        assert_eq!(r.stdout.trim(), canonical.to_string_lossy());
    }

    #[tokio::test]
    async fn a_missing_cwd_or_shell_is_an_error() {
        let mut p = params("true");
        p.cwd = "/definitely/not/here".into();
        let err = run(p).await.unwrap_err();
        assert!(err.0.contains("cwd not found"), "{err}");
        let mut p = params("true");
        p.shell = Some("/no/such/shell".into());
        let err = run(p).await.unwrap_err();
        assert!(err.0.contains("could not start"), "{err}");
    }

    #[tokio::test]
    async fn secrets_are_masked_in_chunks_and_result() {
        let seen = Arc::new(Mutex::new(String::new()));
        let sink = seen.clone();
        let mut p = params("echo token=hunter2-secret");
        p.secrets = vec!["hunter2-secret".into()];
        let r = ShellExecutor
            .execute_streamed(p, CancellationToken::new(), move |c| {
                sink.lock().unwrap().push_str(&c.text)
            })
            .await
            .unwrap();
        assert_eq!(r.stdout, format!("token={SECRET_MASK}\n"));
        assert!(!seen.lock().unwrap().contains("hunter2"));
    }

    #[tokio::test]
    async fn the_timeout_kills_the_group_and_keeps_partial_output() {
        let mut p = params("echo started; sleep 30 | cat");
        p.timeout_ms = Some(300);
        let started = Instant::now();
        let r = run(p).await.unwrap();
        assert!(r.timed_out);
        assert_eq!(r.exit_code, None);
        assert_eq!(r.stdout, "started\n");
        assert!(started.elapsed() < Duration::from_secs(5), "group killed");
    }

    #[tokio::test]
    async fn cancelling_stops_the_command() {
        let cancel = CancellationToken::new();
        let trigger = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(200)).await;
            trigger.cancel();
        });
        let started = Instant::now();
        let err = ShellExecutor
            .execute_streamed(params("sleep 30"), cancel, |_| {})
            .await
            .unwrap_err();
        assert!(err.0.contains("cancelled"));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[tokio::test]
    async fn the_shell_has_no_terminal_and_no_stdin() {
        let r = run(params("cat; test -t 0 || echo no-tty")).await.unwrap();
        assert_eq!(r.stdout, "no-tty\n");
        assert_eq!(r.exit_code, Some(0));
    }
}
