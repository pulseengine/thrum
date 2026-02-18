//! WebSocket endpoint for bidirectional pipeline communication.
//!
//! Provides a WebSocket upgrade at `GET /ws` that:
//! - **Server -> Client**: streams all `PipelineEvent`s from the `EventBus` as JSON
//! - **Client -> Server**: accepts JSON command messages for chat injection, agent abort, etc.
//!
//! The existing SSE endpoint at `/api/v1/events/stream` is preserved for backwards
//! compatibility. Dashboard JS connects via WebSocket first and falls back to SSE
//! if WebSocket is unavailable.
//!
//! ## Wire protocol
//!
//! Server-to-client messages are JSON objects:
//! ```json
//! { "type": "event", "data": { "timestamp": "...", "kind": { ... } } }
//! ```
//!
//! Client-to-server messages are JSON objects:
//! ```json
//! { "type": "command", "command": "<name>", "payload": { ... } }
//! ```
//!
//! Currently recognised commands:
//! - `ping` — server responds with `{ "type": "pong" }`

use axum::{
    extract::{
        State,
        ws::{Message, WebSocket, WebSocketUpgrade},
    },
    response::IntoResponse,
};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use tokio_stream::wrappers::BroadcastStream;

use crate::ApiState;

/// Envelope for server-to-client WebSocket messages.
#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum WsOutgoing {
    /// A pipeline event broadcast.
    Event {
        data: thrum_core::event::PipelineEvent,
    },
    /// Response to a `ping` command.
    Pong,
    /// Notification that the client lagged and events were skipped.
    Lagged { skipped: u64 },
    /// Error response to an invalid command.
    Error { message: String },
    /// Acknowledgement of a recognised command.
    Ack { command: String },
}

/// Envelope for client-to-server WebSocket messages.
#[derive(Deserialize)]
struct WsIncoming {
    /// The command name (e.g. "ping").
    command: String,
    /// Optional command-specific payload.
    #[serde(default)]
    #[allow(dead_code)]
    payload: serde_json::Value,
}

/// `GET /ws` — upgrade to a WebSocket connection.
///
/// The handler subscribes to the shared `EventBus` and forwards every
/// `PipelineEvent` as a JSON text frame. Incoming text frames are parsed
/// as `WsIncoming` commands.
pub async fn ws_handler(
    ws: WebSocketUpgrade,
    State(state): State<Arc<ApiState>>,
) -> impl IntoResponse {
    ws.on_upgrade(move |socket| handle_socket(socket, state))
}

/// Run the WebSocket connection: two concurrent loops for send and receive.
///
/// Uses an internal `mpsc` channel so that command responses from the receive
/// loop flow back through the send loop to the single `SplitSink`.
async fn handle_socket(socket: WebSocket, state: Arc<ApiState>) {
    let (mut sender, mut receiver) = socket.split();

    // Channel for command responses: recv loop -> send loop
    let (resp_tx, mut resp_rx) = tokio::sync::mpsc::channel::<WsOutgoing>(64);

    // Subscribe to the event bus
    let rx = state.event_bus.subscribe();
    let mut event_stream = BroadcastStream::new(rx);

    // Send loop: multiplex EventBus events and command responses onto the socket
    let send_task = tokio::spawn(async move {
        loop {
            let msg: Option<WsOutgoing> = tokio::select! {
                Some(result) = event_stream.next() => {
                    Some(match result {
                        Ok(event) => WsOutgoing::Event { data: event },
                        Err(tokio_stream::wrappers::errors::BroadcastStreamRecvError::Lagged(n)) => {
                            tracing::debug!(skipped = n, "WebSocket client lagged, skipping events");
                            WsOutgoing::Lagged { skipped: n }
                        }
                    })
                }
                Some(response) = resp_rx.recv() => {
                    Some(response)
                }
                else => None,
            };

            let Some(outgoing) = msg else {
                break;
            };

            let json = match serde_json::to_string(&outgoing) {
                Ok(j) => j,
                Err(e) => {
                    tracing::warn!("failed to serialize WS message: {e}");
                    continue;
                }
            };

            if sender.send(Message::Text(json.into())).await.is_err() {
                // Client disconnected
                break;
            }
        }
    });

    // Receive loop: read commands from the client and send responses via the channel
    let recv_task = tokio::spawn(async move {
        while let Some(Ok(msg)) = receiver.next().await {
            match msg {
                Message::Text(text) => {
                    let response = match serde_json::from_str::<WsIncoming>(&text) {
                        Ok(cmd) => handle_command(cmd),
                        Err(e) => WsOutgoing::Error {
                            message: format!("invalid command JSON: {e}"),
                        },
                    };
                    if resp_tx.send(response).await.is_err() {
                        // Send loop has exited
                        break;
                    }
                }
                Message::Close(_) => break,
                // Ignore binary/ping/pong frames — axum handles protocol-level pings
                _ => {}
            }
        }
    });

    // Wait for either task to finish (client disconnect or bus closure)
    tokio::select! {
        _ = send_task => {},
        _ = recv_task => {},
    }
}

/// Route an incoming command to the appropriate handler.
fn handle_command(cmd: WsIncoming) -> WsOutgoing {
    match cmd.command.as_str() {
        "ping" => WsOutgoing::Pong,
        other => WsOutgoing::Ack {
            command: other.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use thrum_core::event::{EventKind, LogLevel};
    use tower::ServiceExt;

    fn test_state() -> (Arc<ApiState>, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("test.redb");
        let state = Arc::new(ApiState::new(&db_path, dir.path().join("traces"), None).unwrap());
        (state, dir)
    }

    #[tokio::test]
    async fn ws_upgrade_requires_upgrade_header() {
        // A plain GET to /ws without WebSocket headers should fail with 400 or similar
        let (state, _dir) = test_state();
        let app = crate::api_router(state);

        let response = app
            .oneshot(Request::builder().uri("/ws").body(Body::empty()).unwrap())
            .await
            .unwrap();

        // Without proper upgrade headers, axum returns an error
        assert_ne!(response.status(), 200);
    }

    #[tokio::test]
    async fn ws_endpoint_available_on_real_server() {
        // Verify the WebSocket endpoint is wired into the router by checking
        // that a real TCP connection can reach it (upgrade requires a real connection).
        let (state, _dir) = test_state();
        let event_bus = state.event_bus.clone();

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let server = tokio::spawn(async move {
            let app = crate::api_router(state);
            axum::serve(listener, app).await.unwrap();
        });

        // Give the server time to start
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;

        // Connect with a WebSocket client
        let url = format!("ws://127.0.0.1:{}/ws", addr.port());
        let (mut ws, _resp) = tokio_tungstenite::connect_async(&url).await.unwrap();

        // Send a ping command
        use tokio_tungstenite::tungstenite;
        ws.send(tungstenite::Message::Text(
            serde_json::json!({"command": "ping"}).to_string().into(),
        ))
        .await
        .unwrap();

        // Emit an event on the bus
        event_bus.emit(EventKind::EngineLog {
            level: LogLevel::Info,
            message: "hello from ws test".into(),
        });

        // Read messages (we should get pong + event in some order)
        let mut got_pong = false;
        let mut got_event = false;

        for _ in 0..10 {
            let timeout =
                tokio::time::timeout(std::time::Duration::from_millis(500), ws.next()).await;
            match timeout {
                Ok(Some(Ok(tungstenite::Message::Text(text)))) => {
                    let val: serde_json::Value = serde_json::from_str(&text).unwrap();
                    match val["type"].as_str() {
                        Some("pong") => got_pong = true,
                        Some("event") => got_event = true,
                        _ => {}
                    }
                    if got_pong && got_event {
                        break;
                    }
                }
                _ => break,
            }
        }

        assert!(got_pong, "should have received pong response");
        assert!(got_event, "should have received event via WebSocket");

        server.abort();
    }

    #[test]
    fn handle_ping_command() {
        let cmd = WsIncoming {
            command: "ping".into(),
            payload: serde_json::Value::Null,
        };
        let result = handle_command(cmd);
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["type"], "pong");
    }

    #[test]
    fn handle_unknown_command_returns_ack() {
        let cmd = WsIncoming {
            command: "future_feature".into(),
            payload: serde_json::json!({"task_id": 42}),
        };
        let result = handle_command(cmd);
        let json = serde_json::to_value(&result).unwrap();
        assert_eq!(json["type"], "ack");
        assert_eq!(json["command"], "future_feature");
    }

    #[test]
    fn ws_outgoing_event_serializes() {
        let event = thrum_core::event::PipelineEvent::new(EventKind::EngineLog {
            level: LogLevel::Info,
            message: "test".into(),
        });
        let msg = WsOutgoing::Event { data: event };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"type\":\"event\""));
        assert!(json.contains("\"data\""));
    }

    #[test]
    fn ws_outgoing_lagged_serializes() {
        let msg = WsOutgoing::Lagged { skipped: 42 };
        let json = serde_json::to_string(&msg).unwrap();
        assert!(json.contains("\"type\":\"lagged\""));
        assert!(json.contains("\"skipped\":42"));
    }

    #[test]
    fn ws_incoming_deserializes_with_payload() {
        let json = r#"{"command":"abort","payload":{"task_id":5}}"#;
        let cmd: WsIncoming = serde_json::from_str(json).unwrap();
        assert_eq!(cmd.command, "abort");
        assert_eq!(cmd.payload["task_id"], 5);
    }

    #[test]
    fn ws_incoming_deserializes_without_payload() {
        let json = r#"{"command":"ping"}"#;
        let cmd: WsIncoming = serde_json::from_str(json).unwrap();
        assert_eq!(cmd.command, "ping");
        assert!(cmd.payload.is_null());
    }
}
