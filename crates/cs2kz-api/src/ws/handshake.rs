use std::collections::HashMap;
use std::ops::ControlFlow;
use std::pin::{Pin, pin};

use axum::extract::ws::{CloseFrame, Message as RawMessage, close_code};
use bytes::Bytes;
use cs2kz::Context;
use cs2kz::announcements::Announcement;
use cs2kz::checksum::Checksum;
use cs2kz::maps::Map;
use cs2kz::mode::ModeInfo;
use cs2kz::players::{PlayerId, PlayerInfo};
use cs2kz::servers::{ConnectedServerCurrentMapInfo, ConnectedServerInfo, ServerId};
use cs2kz::styles::StyleInfo;
use futures_util::{Sink, SinkExt as _, Stream, TryFutureExt as _, TryStreamExt as _};
use tokio::time::{Duration, sleep};
use tokio_util::sync::CancellationToken;

use super::message::Message;
use super::{BoxError, State};
use crate::runtime;

const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, serde::Deserialize)]
pub(in crate::ws) struct Hello {
    /// The cs2kz-metamod version the server is currently running.
    pub plugin_version: semver::Version,

    pub plugin_version_checksum: Checksum,

    /// The name of the map the server is currently hosting.
    pub map: String,

    /// Players currently on the server.
    pub players: HashMap<PlayerId, PlayerInfo>,

    /// The maximum number of players that can join the server.
    #[serde(default = "Hello::default_max_players")] // backwards compat
    pub max_players: u8,
}

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "snake_case", tag = "tag", content = "data")]
enum HelloWrapper {
    Hello(Hello),
}

#[derive(Debug, serde::Serialize)]
pub(in crate::ws) struct HelloAck {
    /// Detailed information about the map the server is currently hosting.
    pub map: Option<Map>,

    /// Checksums of all global modes.
    pub modes: Vec<ModeInfo>,

    /// Checksums of all global styles.
    pub styles: Vec<StyleInfo>,

    pub announcements: Vec<Announcement>,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "snake_case", tag = "tag", content = "data")]
enum HelloAckWrapper {
    HelloAck(HelloAck),
}

impl Hello {
    pub(self) fn default_max_players() -> u8 {
        64
    }
}

pub(in crate::ws) async fn perform<C, E>(
    cx: &Context,
    shutdown_token: &CancellationToken,
    mut conn: Pin<&mut C>,
    server_id: ServerId,
) -> Result<ControlFlow<(), State>, BoxError>
where
    C: Stream<Item = Result<RawMessage, E>> + Sink<RawMessage, Error = E>,
    E: Into<BoxError>,
{
    let mut timeout = pin!(sleep(HANDSHAKE_TIMEOUT));

    let payload: Bytes = loop {
        select! {
            biased;

            () = shutdown_token.cancelled() => {
                let close_message = RawMessage::Close(Some(CloseFrame {
                    code: close_code::AWAY,
                    reason: "shutting down".into(),
                }));
                _ = conn.send(close_message).await;
                return Ok(ControlFlow::Break(()));
            },

            () = &mut timeout => {
                let close_message = RawMessage::Close(Some(CloseFrame {
                    code: close_code::POLICY,
                    reason: "timeout waiting for hello".into(),
                }));
                _ = conn.send(close_message).await;
                return Ok(ControlFlow::Break(()));
            },

            maybe_message = conn.try_next() => match maybe_message.map_err(Into::into)? {
                None => return Ok(ControlFlow::Break(())),
                Some(RawMessage::Text(bytes)) => break bytes.into(),
                Some(RawMessage::Binary(bytes)) => break bytes,
                Some(RawMessage::Ping(payload)) => {
                    info!(payload.size = payload.len(), "PING");
                    continue;
                },
                Some(RawMessage::Pong(payload)) => {
                    info!(payload.size = payload.len(), "PONG");
                    continue;
                },
                Some(RawMessage::Close(close_frame)) => {
                    info!(?close_frame, "client closed the connection");
                    return Ok(ControlFlow::Break(()));
                },
            },
        }
    };

    if let Ok(text) = std::str::from_utf8(&payload) {
        debug!(payload = text, payload.size = text.len(), "decoding hello");
    } else {
        debug!(payload.size = payload.len(), "decoding hello");
    }

    let Ok(Message { id: hello_id, data: hello_data }) =
        Message::<HelloWrapper>::from_raw(&payload).inspect_err(|err| {
            debug!(error = err as &dyn std::error::Error, "failed to decode hello")
        })
    else {
        close_conn(conn.as_mut(), CloseFrame {
            code: close_code::POLICY,
            reason: "invalid hello".into(),
        })
        .await;

        return Ok(ControlFlow::Break(()));
    };

    let HelloWrapper::Hello(hello) = *hello_data;

    let Some(plugin_version) = cs2kz::plugin::get_version(cx, &hello.plugin_version).await? else {
        debug!(%hello.plugin_version, "unknown plugin version");

        close_conn(conn.as_mut(), CloseFrame {
            code: close_code::POLICY,
            reason: "invalid plugin version".into(),
        })
        .await;

        return Ok(ControlFlow::Break(()));
    };

    if !runtime::environment().is_local()
        && !cs2kz::plugin::is_valid_version(cx, plugin_version.id, &hello.plugin_version_checksum)
            .await?
    {
        debug!(%hello.plugin_version, "invalid plugin version");

        close_conn(conn.as_mut(), CloseFrame {
            code: close_code::POLICY,
            reason: "invalid plugin version".into(),
        })
        .await;

        return Ok(ControlFlow::Break(()));
    }

    let map = cs2kz::maps::get_by_name(cx, &hello.map).try_next().await?;

    let modes = cs2kz::mode::get_for_plugin_version(cx, plugin_version.id)
        .try_collect::<Vec<_>>()
        .await?;

    let styles = cs2kz::styles::get_for_plugin_version(cx, plugin_version.id)
        .try_collect::<Vec<_>>()
        .await?;

    let announcements = cs2kz::announcements::get_announcements(cx).await?;

    let conn_info = ConnectedServerInfo {
        id: server_id,
        current_map_name: hello.map,
        current_map_info: map.as_ref().map(|map| ConnectedServerCurrentMapInfo {
            workshop_id: map.workshop_id,
            global_state: map.state,
        }),
        num_players: hello
            .players
            .len()
            .try_into()
            .expect("number of players should be <=u8::MAX"),
        max_players: hello.max_players,
    };

    let Ok(conn_info) = cx
        .try_register_server_connection(server_id, conn_info)
        .inspect_err(|err| {
            err.with_conn_info(|conn_info| {
                warn!(%server_id, ?conn_info, "server attempted to connect multiple times?");
            })
        })
    else {
        close_conn(conn.as_mut(), CloseFrame {
            code: close_code::POLICY,
            reason: "already connected".into(),
        })
        .await;

        return Ok(ControlFlow::Break(()));
    };

    let ack = Message::with_id(
        hello_id,
        HelloAckWrapper::HelloAck(HelloAck { map, modes, styles, announcements }),
    );

    let ack = serde_json::to_string(&ack)
        .unwrap_or_else(|err| panic!("failed to encode hello ack: {err}"));

    conn.as_mut()
        .send(RawMessage::text(ack))
        .map_err(Into::into)
        .await?;

    Ok(ControlFlow::Continue(State {
        server_id,
        plugin_version_id: plugin_version.id,
        conn_info,
    }))
}

async fn close_conn<C, E>(mut conn: Pin<&mut C>, close_frame: impl Into<Option<CloseFrame>>)
where
    C: Stream<Item = Result<RawMessage, E>> + Sink<RawMessage, Error = E>,
{
    let close_message = RawMessage::Close(close_frame.into());
    _ = conn.send(close_message).await;
}
