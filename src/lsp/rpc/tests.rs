use super::*;

#[test]
fn envelope_omits_null_params_and_id_for_notifications() {
    assert_eq!(
        envelope(Some(7), "shutdown", Value::Null),
        json!({ "jsonrpc": "2.0", "id": 7, "method": "shutdown" })
    );
    assert_eq!(
        envelope(None, "initialized", json!({})),
        json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} })
    );
}

#[test]
fn response_error_serializes_without_empty_data() {
    let error = ResponseError::new(ResponseError::METHOD_NOT_FOUND, "nope");
    assert_eq!(
        error.to_value(),
        json!({ "code": -32601, "message": "nope" })
    );
    let with_data = ResponseError {
        data: Some(json!({ "why": 1 })),
        ..error.clone()
    };
    assert_eq!(with_data.to_value()["data"], json!({ "why": 1 }));
    assert_eq!(error.to_string(), "nope (code -32601)");
}

#[test]
fn route_resolves_results_and_errors_for_pending_ids() {
    let shared = Shared::default();
    let (ok_id, mut ok_rx) = shared.register().unwrap();
    let (err_id, mut err_rx) = shared.register().unwrap();
    assert_eq!((ok_id, err_id), (1, 2));

    let routed = route(
        json!({ "jsonrpc": "2.0", "id": ok_id, "result": [1] }),
        &shared,
    );
    assert!(routed.is_none());
    assert_eq!(ok_rx.try_recv().unwrap().unwrap(), json!([1]));

    let error = json!({ "code": -32602, "message": "bad", "data": null });
    route(json!({ "id": err_id, "error": error }), &shared);
    match err_rx.try_recv().unwrap() {
        Err(LspError::Rpc(e)) => assert_eq!(e, ResponseError::new(-32602, "bad")),
        other => panic!("expected an rpc error, got {other:?}"),
    }
    assert!(shared.lock().waiters.is_empty());
}

#[test]
fn route_defaults_a_missing_result_to_null() {
    let shared = Shared::default();
    let (id, mut rx) = shared.register().unwrap();
    route(json!({ "jsonrpc": "2.0", "id": id }), &shared);
    assert_eq!(rx.try_recv().unwrap().unwrap(), Value::Null);
}

#[test]
fn route_drops_replies_nobody_waits_for() {
    let shared = Shared::default();
    assert!(route(json!({ "id": 99, "result": 1 }), &shared).is_none());
    assert!(route(json!({ "id": "other", "result": 1 }), &shared).is_none());
}

#[test]
fn route_classifies_server_initiated_messages() {
    let shared = Shared::default();
    match route(
        json!({ "method": "window/logMessage", "params": { "m": 1 } }),
        &shared,
    ) {
        Some(ServerEvent::Notification { method, params }) => {
            assert_eq!(method, "window/logMessage");
            assert_eq!(params, json!({ "m": 1 }));
        }
        other => panic!("expected a notification, got {other:?}"),
    }
    match route(
        json!({ "id": "a", "method": "client/registerCapability" }),
        &shared,
    ) {
        Some(ServerEvent::Request { id, method, params }) => {
            assert_eq!(id, "a");
            assert_eq!(method, "client/registerCapability");
            assert_eq!(params, Value::Null);
        }
        other => panic!("expected a request, got {other:?}"),
    }
    assert!(matches!(
        route(json!({ "id": null, "method": "x" }), &shared),
        Some(ServerEvent::Notification { .. })
    ));
}

#[test]
fn route_reports_unusable_messages() {
    let shared = Shared::default();
    for message in [json!([1, 2]), json!({ "method": 5 })] {
        assert!(matches!(
            route(message, &shared),
            Some(ServerEvent::Error(LspError::InvalidMessage(_)))
        ));
    }
    assert!(matches!(
        route(
            json!({ "id": null, "error": { "code": -32700, "message": "parse" } }),
            &shared
        ),
        Some(ServerEvent::Error(LspError::Rpc(_)))
    ));
}

#[test]
fn closing_fails_waiters_and_later_registrations() {
    let shared = Shared::default();
    let (_, mut rx) = shared.register().unwrap();
    shared.close();
    assert!(rx.try_recv().is_err(), "waiter dropped");
    assert!(matches!(shared.register(), Err(LspError::NotRunning)));
}

#[cfg(unix)]
mod process {
    use super::super::*;
    use crate::lsp::fake_server::{fake_server, WAIT};

    async fn next(events: &mut mpsc::UnboundedReceiver<ServerEvent>) -> ServerEvent {
        tokio::time::timeout(WAIT, events.recv())
            .await
            .expect("timed out waiting for a server event")
            .expect("event stream ended without Exit")
    }

    async fn expect_notification(events: &mut mpsc::UnboundedReceiver<ServerEvent>, want: &str) {
        match next(events).await {
            ServerEvent::Notification { method, .. } => assert_eq!(method, want),
            other => panic!("expected {want}, got {other:?}"),
        }
    }

    fn start() -> (
        crate::lsp::fake_server::FakeServer,
        LspClient,
        mpsc::UnboundedReceiver<ServerEvent>,
    ) {
        let fake = fake_server();
        let transport = LspTransport::spawn(&fake.command).unwrap();
        let (client, events) = LspClient::new(transport);
        (fake, client, events)
    }

    #[tokio::test]
    async fn request_resolves_and_notifications_stream() {
        let (_fake, client, mut events) = start();
        let result = tokio::time::timeout(WAIT, client.request("initialize", json!({})))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(result, json!({ "capabilities": {} }));
        expect_notification(&mut events, "window/logMessage").await;

        let info = tokio::time::timeout(WAIT, client.shutdown(WAIT))
            .await
            .unwrap();
        assert!(info.success(), "{info:?}");
        assert!(matches!(next(&mut events).await, ServerEvent::Exit(_)));
        assert!(matches!(
            client.request("initialize", json!({})).await,
            Err(LspError::NotRunning)
        ));
    }

    #[tokio::test]
    async fn error_replies_become_rpc_errors() {
        let (_fake, client, _events) = start();
        let err = tokio::time::timeout(WAIT, client.request("fail", Value::Null))
            .await
            .unwrap()
            .unwrap_err();
        match err {
            LspError::Rpc(e) => {
                assert_eq!(e.code, ResponseError::METHOD_NOT_FOUND);
                assert_eq!(e.message, "no such method");
            }
            other => panic!("expected an rpc error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn server_requests_can_be_answered() {
        let (_fake, client, mut events) = start();
        client.notify("ping", Value::Null).unwrap();
        let ServerEvent::Request { id, method, params } = next(&mut events).await else {
            panic!("expected a server request");
        };
        assert_eq!(id, "srv-1");
        assert_eq!(method, "workspace/configuration");
        assert_eq!(params, json!({ "items": [] }));
        client.respond(id, Ok(json!([]))).unwrap();
        expect_notification(&mut events, "test/responseReceived").await;
    }

    #[tokio::test]
    async fn abandoned_requests_are_cancelled() {
        let (_fake, client, mut events) = start();
        let gave_up = tokio::time::timeout(
            Duration::from_millis(100),
            client.request("hang", Value::Null),
        )
        .await;
        assert!(gave_up.is_err(), "the fake never answers `hang`");
        expect_notification(&mut events, "test/cancelled").await;
        assert!(client.shared.lock().waiters.is_empty());
    }

    #[tokio::test]
    async fn pending_requests_fail_when_the_server_exits() {
        let (_fake, client, mut events) = start();
        let err = tokio::time::timeout(WAIT, client.request("die", Value::Null))
            .await
            .unwrap()
            .unwrap_err();
        assert!(matches!(err, LspError::Exited), "{err:?}");
        let ServerEvent::Exit(info) = next(&mut events).await else {
            panic!("expected Exit");
        };
        assert_eq!(info.status.and_then(|s| s.code()), Some(3));
    }
}
