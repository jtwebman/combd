use crate::orders::Status;
use crate::App;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::Response;
use rust_decimal::Decimal;
use serde::Serialize;
use tokio::sync::broadcast::error::RecvError;
use uuid::Uuid;

/// What happened to an order, for everyone who's watching.
#[derive(Clone, Serialize)]
pub struct Event {
    pub order: Uuid,
    pub status: Status,
    pub total: Decimal,
}

pub async fn watch(State(app): State<App>, ws: WebSocketUpgrade) -> Response {
    let events = app.live.subscribe();
    ws.on_upgrade(move |socket| send_events(socket, events))
}

async fn send_events(mut socket: WebSocket, mut events: tokio::sync::broadcast::Receiver<Event>) {
    loop {
        tokio::select! {
            event = events.recv() => match event {
                Ok(event) => {
                    let text = serde_json::to_string(&event).unwrap();
                    if socket.send(Message::Text(text.into())).await.is_err() {
                        return;
                    }
                }
                Err(RecvError::Lagged(missed)) => tracing::warn!(missed, "a watcher is behind"),
                Err(RecvError::Closed) => return,
            },
            message = socket.recv() => match message {
                Some(Ok(Message::Text(text))) if text.as_str() == "ping" => {
                    if socket.send(Message::Text("pong".into())).await.is_err() {
                        return;
                    }
                }
                Some(Ok(_)) => {}
                _ => return,
            },
        }
    }
}
