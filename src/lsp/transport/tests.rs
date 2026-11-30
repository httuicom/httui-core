use super::*;

#[test]
fn command_builder_collects_settings() {
    let cmd = LspCommand::new("httui-lsp")
        .arg("--db")
        .args(["/tmp/notes.db", "--verbose"])
        .current_dir("/work")
        .env("RUST_LOG", "debug")
        .stderr(StderrMode::Capture)
        .exit_grace(Duration::from_millis(250));
    assert_eq!(cmd.program, PathBuf::from("httui-lsp"));
    assert_eq!(cmd.args, ["--db", "/tmp/notes.db", "--verbose"]);
    assert_eq!(cmd.current_dir, Some(PathBuf::from("/work")));
    assert_eq!(
        cmd.envs,
        [(OsString::from("RUST_LOG"), OsString::from("debug"))]
    );
    assert_eq!(cmd.stderr, StderrMode::Capture);
    assert_eq!(cmd.exit_grace, Duration::from_millis(250));
    assert_eq!(LspCommand::new("x").exit_grace, DEFAULT_EXIT_GRACE);
}

#[test]
fn stderr_tail_keeps_the_last_lines() {
    let tail = StderrTail::default();
    for i in 0..STDERR_TAIL_LINES + 5 {
        tail.push(format!("line {i}\r").as_bytes());
    }
    let lines = tail.snapshot();
    assert_eq!(lines.len(), STDERR_TAIL_LINES);
    assert_eq!(lines[0], "line 5");
    assert_eq!(
        lines.last().unwrap(),
        &format!("line {}", STDERR_TAIL_LINES + 4)
    );
}

#[tokio::test]
async fn collect_stderr_splits_lines_and_keeps_an_unterminated_tail() {
    let tail = StderrTail::default();
    let long = "x".repeat(STDERR_LINE_MAX + 10);
    let input = format!("first\nsecond\r\n{long}\nlast");
    collect_stderr(input.as_bytes(), tail.clone()).await;
    let lines = tail.snapshot();
    assert_eq!(lines[..2], ["first", "second"]);
    assert_eq!(lines[2].len(), STDERR_LINE_MAX, "long lines are truncated");
    assert_eq!(lines[3], "last");
}

#[tokio::test]
async fn spawn_failure_names_the_program() {
    let err = LspTransport::spawn(&LspCommand::new("/nonexistent/dir/httui-lsp")).unwrap_err();
    assert!(matches!(err, LspError::Spawn { .. }), "{err:?}");
    assert!(
        err.to_string().contains("/nonexistent/dir/httui-lsp"),
        "{err}"
    );
}

#[cfg(unix)]
mod process {
    use super::super::*;
    use crate::lsp::fake_server::{fake_server, next_event, next_message, WAIT};

    #[tokio::test]
    async fn round_trips_requests_responses_and_notifications() {
        let fake = fake_server();
        let LspTransport { sender, mut events } = LspTransport::spawn(&fake.command).unwrap();
        assert!(sender.is_running());
        assert!(sender.pid().is_some());

        sender
            .send(&json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {} }))
            .unwrap();
        let reply = next_message(&mut events).await;
        assert_eq!(reply["id"], 1);
        assert_eq!(reply["result"], json!({ "capabilities": {} }));
        let note = next_message(&mut events).await;
        assert_eq!(note["method"], "window/logMessage");
        assert_eq!(note["params"]["message"], "ready");

        sender
            .send_raw(r#"{"jsonrpc":"2.0","id":2,"method":"fail"}"#)
            .unwrap();
        let reply = next_message(&mut events).await;
        assert_eq!(reply["id"], 2);
        assert_eq!(reply["error"]["code"], -32601);

        let info = tokio::time::timeout(WAIT, sender.shutdown(WAIT))
            .await
            .unwrap();
        assert!(info.success(), "{info:?}");
        let reply = next_message(&mut events).await;
        assert_eq!(reply["id"], SHUTDOWN_REQUEST_ID);
        assert!(
            matches!(next_event(&mut events).await, TransportEvent::Exit(ref i) if i.success())
        );
        assert!(events.recv().await.is_none(), "Exit is the last event");

        assert!(!sender.is_running());
        assert_eq!(sender.exit_info(), Some(info));
        assert!(matches!(sender.send(&json!({})), Err(LspError::NotRunning)));
    }

    #[tokio::test]
    async fn broken_framing_kills_the_server_and_reports_stderr() {
        let fake = fake_server();
        let LspTransport { sender, mut events } = LspTransport::spawn(&fake.command).unwrap();
        sender
            .send(&json!({ "jsonrpc": "2.0", "method": "boom" }))
            .unwrap();

        match next_event(&mut events).await {
            TransportEvent::Failed(FramingError::MalformedHeader(line)) => {
                assert_eq!(line, "this is not a header");
            }
            other => panic!("expected a framing failure, got {other:?}"),
        }
        let TransportEvent::Exit(info) = next_event(&mut events).await else {
            panic!("expected Exit after a framing failure");
        };
        assert!(!info.success(), "killed, not a clean exit: {info:?}");
        assert_eq!(info.stderr_tail, ["boom: breaking the framing"]);
        assert!(!sender.is_running());
    }

    #[tokio::test]
    async fn server_exit_is_detected() {
        let fake = fake_server();
        let LspTransport { sender, mut events } = LspTransport::spawn(&fake.command).unwrap();
        sender
            .send(&json!({ "jsonrpc": "2.0", "method": "die" }))
            .unwrap();
        let TransportEvent::Exit(info) = next_event(&mut events).await else {
            panic!("expected Exit");
        };
        assert_eq!(info.status.and_then(|s| s.code()), Some(3));
        assert_eq!(
            tokio::time::timeout(WAIT, sender.wait()).await.unwrap(),
            info
        );
    }

    #[tokio::test]
    async fn dropping_every_sender_closes_stdin() {
        let fake = fake_server();
        let LspTransport { sender, mut events } = LspTransport::spawn(&fake.command).unwrap();
        let clone = sender.clone();
        drop(sender);
        drop(clone);
        // The fake's read loop ends on EOF and the script exits 0.
        assert!(
            matches!(next_event(&mut events).await, TransportEvent::Exit(ref i) if i.success())
        );
    }

    #[tokio::test]
    async fn a_server_ignoring_stdin_eof_is_killed_after_the_grace() {
        let command = LspCommand::new("/bin/sh")
            .args(["-c", "exec sleep 30"])
            .exit_grace(Duration::from_millis(100));
        let LspTransport { sender, mut events } = LspTransport::spawn(&command).unwrap();
        drop(sender);
        let TransportEvent::Exit(info) = next_event(&mut events).await else {
            panic!("expected Exit");
        };
        assert!(!info.success(), "{info:?}");
    }

    #[tokio::test]
    async fn kill_stops_the_server() {
        let command = LspCommand::new("/bin/sh").args(["-c", "exec sleep 30"]);
        let LspTransport { sender, mut events } = LspTransport::spawn(&command).unwrap();
        sender.kill();
        let info = tokio::time::timeout(WAIT, sender.wait()).await.unwrap();
        assert!(!info.success(), "{info:?}");
        assert!(matches!(
            next_event(&mut events).await,
            TransportEvent::Exit(_)
        ));
    }

    #[tokio::test]
    async fn shutdown_kills_a_server_that_does_not_exit() {
        let command = LspCommand::new("/bin/sh").args(["-c", "exec sleep 30"]);
        let LspTransport { sender, .. } = LspTransport::spawn(&command).unwrap();
        let info = tokio::time::timeout(WAIT, sender.shutdown(Duration::from_millis(100)))
            .await
            .unwrap();
        assert!(!info.success(), "{info:?}");
    }
}
