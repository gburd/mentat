//! The WebSocket endpoint, `/ws`: many requests over one connection.
//!
//! A text message holds a request in Transit+JSON or EDN, a binary message one
//! in Transit+MessagePack. The server answers them one at a time, in order,
//! with Transit+JSON text; a reply repeats the request's `:request-id`. The
//! first message, from the server, is a greeting. A connection with no
//! message for five minutes is closed.

use crate::protocol::{transit_serializer::serialize_transit_json, Format};
use crate::protocol::{Anomaly, AnomalyCategory, Response, ResponseValue};
use crate::server::{answer, AppState, MAX_BODY_SIZE};
use axum::extract::ws::{Message, WebSocket};
use axum::extract::{State, WebSocketUpgrade};
use axum::response::IntoResponse;
use std::time::Duration;
use tracing::{debug, info};
use uuid::Uuid;

const IDLE_TIMEOUT: Duration = Duration::from_secs(300);

/// Upgrade the request; `create_router` has checked the API key and origin.
pub async fn ws_upgrade(ws: WebSocketUpgrade, State(state): State<AppState>) -> impl IntoResponse {
    ws.max_message_size(MAX_BODY_SIZE)
        .on_upgrade(move |socket| handle_connection(socket, state))
}

async fn handle_connection(mut socket: WebSocket, state: AppState) {
    let session_id = Uuid::new_v4();
    info!("WebSocket opened: {session_id}");
    if let Err(e) = converse(&mut socket, session_id, &state).await {
        debug!("WebSocket {session_id}: {e}");
    }
    info!("WebSocket closed: {session_id}");
}

/// Greet the client, then answer its messages until it leaves.
async fn converse(
    socket: &mut WebSocket,
    session_id: Uuid,
    state: &AppState,
) -> Result<(), axum::Error> {
    let keyword = |k: &str| ResponseValue::Keyword(k.to_string());
    let greeting = Response::Success {
        result: ResponseValue::Map(vec![
            (keyword("type"), keyword("datomic.client/session")),
            (
                keyword("session-id"),
                ResponseValue::String(session_id.to_string()),
            ),
            (keyword("protocol-version"), ResponseValue::Integer(1)),
        ]),
    };
    send(socket, &greeting).await?;

    loop {
        let Ok(received) = tokio::time::timeout(IDLE_TIMEOUT, socket.recv()).await else {
            let timeout = Response::Error {
                anomaly: Anomaly {
                    category: AnomalyCategory::Interrupted,
                    message: "Connection idle timeout".to_string(),
                    db_error: Some("db.error/timeout".to_string()),
                },
            };
            send(socket, &timeout).await?;
            return socket.send(Message::Close(None)).await;
        };
        let reply = match received.transpose()? {
            None | Some(Message::Close(_)) => return Ok(()),
            // axum answers pings itself.
            Some(Message::Ping(_) | Message::Pong(_)) => continue,
            Some(Message::Text(text)) => {
                let format = text_format(&text);
                answer(text.as_bytes(), format, Format::TransitJson, state).await
            }
            Some(Message::Binary(data)) => {
                answer(&data, Format::TransitMsgpack, Format::TransitJson, state).await
            }
        };
        let reply = String::from_utf8_lossy(&reply).into_owned();
        socket.send(Message::Text(reply.into())).await?;
    }
}

/// Transit+JSON maps are arrays (or, in the verbose form, objects with string
/// keys); an EDN request map starts with `{:`.
fn text_format(text: &str) -> Format {
    let text = text.trim_start();
    let is_object = text
        .strip_prefix('{')
        .is_some_and(|rest| rest.trim_start().starts_with('"'));
    if text.starts_with('[') || is_object {
        Format::TransitJson
    } else {
        Format::Edn
    }
}

async fn send(socket: &mut WebSocket, response: &Response) -> Result<(), axum::Error> {
    let text = serialize_transit_json(response, None);
    socket.send(Message::Text(text.into())).await
}
