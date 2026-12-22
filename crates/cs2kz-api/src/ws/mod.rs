use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io;
use std::num::NonZero;
use std::ops::ControlFlow;
use std::pin::pin;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message as RawMessage, close_code};
use cs2kz::Context;
use cs2kz::pagination::{Limit, Offset};
use cs2kz::players::{NewPlayer, PlayerId, PlayerInfo, PlayerInfoWithIsBanned};
use cs2kz::plugin::PluginVersionId;
use cs2kz::records::{GetRecordsParams, NewRecord, SubmittedRecord};
use cs2kz::servers::{ConnectedServerCurrentMapInfo, ConnectedServerInfo, ServerId};
use futures_util::{Sink, SinkExt, Stream, TryStreamExt};
use tokio::sync::watch;
use tokio::time::{MissedTickBehavior, interval, sleep};
use tokio_util::sync::CancellationToken;

use self::message::Message;
use crate::maps::{CourseIdentifier, CourseInfo, MapIdentifier, MapInfo};
use crate::players::PlayerIdentifier;
use crate::runtime;
use crate::ws::message::DecodeMessageError;

pub mod message;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(30);
const DEBOUNCE: Duration = Duration::from_millis(100);

const REPLAY_UPLOAD_TTL: Duration = Duration::from_secs(30);

struct State {
    server_id: ServerId,
    plugin_version_id: PluginVersionId,
    players: HashMap<PlayerId, PlayerInfo>,
    conn_info_tx: watch::Sender<ConnectedServerInfo>,
}

struct DisconnectGuard<'a> {
    cx: &'a Context,
    server_id: ServerId,
}

impl Drop for DisconnectGuard<'_> {
    fn drop(&mut self) {
        self.cx.try_register_server_disconnect(self.server_id);
    }
}

/// Handles a WebSocket connection from a CS2 server.
///
/// CS2 servers are expected to send a "hello" message as their first message
/// (see [`perform_handshake`]).
///
/// Afterwards, they can send messages in the shape of [`message::Incoming`] as they please.
///
/// They also need to send pings at a [fixed interval](HEARTBEAT_INTERVAL), or we will close the
/// connection.
#[tracing::instrument(skip_all, err)]
pub async fn handle_connection<C, E>(
    cx: Context,
    shutdown_token: CancellationToken,
    server_id: ServerId,
    mut conn: C,
) -> io::Result<()>
where
    C: Stream<Item = Result<RawMessage, E>> + Sink<RawMessage, Error: Into<BoxError>> + Unpin,
    E: Into<BoxError>,
{
    let ControlFlow::Continue(mut state) =
        perform_handshake(&cx, &shutdown_token, &mut conn, server_id)
            .await
            .map_err(io::Error::other)?
    else {
        return conn
            .send(RawMessage::Close(Some(unauthorized_close_frame())))
            .await
            .map_err(io::Error::other);
    };

    let _disconnect_guard = DisconnectGuard { cx: &cx, server_id: state.server_id };

    let mut heartbeat_interval = interval(HEARTBEAT_INTERVAL);
    heartbeat_interval.set_missed_tick_behavior(MissedTickBehavior::Skip);
    heartbeat_interval.tick().await;

    let mut debounce = interval(DEBOUNCE);
    debounce.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        debounce.tick().await;

        let message = select! {
            () = shutdown_token.cancelled() => {
                debug!("server shutting down; closing connection");

                conn.send(RawMessage::Close(Some(shutdown_close_frame())))
                    .await
                    .map_err(io::Error::other)?;

                break Ok(());
            },

            _ = heartbeat_interval.tick() => {
                debug!("client exceeded heartbeat timeout; closing connection");

                conn.send(RawMessage::Close(Some(timeout_close_frame())))
                    .await
                    .map_err(io::Error::other)?;

                break Ok(());
            },

            message = conn.try_next() => match message.map_err(io::Error::other)? {
                Some(message) => message,
                None => {
                    debug!("client closed the connection");
                    break Ok(());
                },
            },
        };

        let bytes = match message {
            RawMessage::Text(text) => text.into(),
            RawMessage::Binary(bytes) => bytes,
            RawMessage::Ping(_) => {
                if server_id.into_inner().get() == 114 {
                    info!("received ping");
                } else {
                    trace!("received ping");
                }
                heartbeat_interval.reset();
                continue;
            },
            RawMessage::Pong(_) => {
                trace!("received pong (?)");
                continue;
            },
            RawMessage::Close(close_frame) => {
                debug!(?close_frame, "client closed the connection");
                break Ok(());
            },
        };

        let message = match Message::<message::Incoming>::decode(&bytes) {
            Ok(message) => message,
            Err(error) => {
                debug!(%error, "failed to decode incoming message");

                let reply = match error {
                    DecodeMessageError::MissingId(ref error) => Message::error(error),
                    DecodeMessageError::InvalidPayload { id, ref error } => {
                        Message::error_reply(id, error)
                    },
                }
                .encode()
                .map_err(io::Error::other)?;

                conn.send(reply).await.map_err(io::Error::other)?;
                continue;
            },
        };

        if let Err(error) = handle_message(&cx, &mut conn, &mut state, message).await {
            debug!(%error, "failed to handle message");

            let reply = Message::error(&*error).encode().map_err(io::Error::other)?;
            conn.send(reply).await.map_err(io::Error::other)?;
        }
    }
}

/// Performs the initial handshake.
///
/// Every connection must complete this handshake before doing anything else.
/// Clients are expected to send a "hello" message immediately after connecting, and if they fail
/// to send this message within a timeout, the connection will be closed. The [`ControlFlow`]
/// returned by this function indicates whether the handshake succeeded.
#[tracing::instrument(skip_all, err)]
async fn perform_handshake<C, E>(
    cx: &Context,
    shutdown_token: &CancellationToken,
    conn: &mut C,
    server_id: ServerId,
) -> Result<ControlFlow<(), State>, BoxError>
where
    C: Stream<Item = Result<RawMessage, E>> + Sink<RawMessage, Error: Into<BoxError>> + Unpin,
    E: Into<BoxError>,
{
    let mut timeout = pin!(sleep(HEARTBEAT_INTERVAL));

    loop {
        trace!("waiting for hello message");

        let message = select! {
            () = shutdown_token.cancelled() => {
                debug!("server shutting down; closing connection");

                conn.send(RawMessage::Close(Some(shutdown_close_frame())))
                    .await
                    .map_err(io::Error::other)?;

                break Ok(ControlFlow::Break(()));
            },

            () = &mut timeout => {
                debug!("client exceeded timeout; closing connection");

                conn.send(RawMessage::Close(Some(timeout_close_frame())))
                    .await
                    .map_err(Into::into)?;

                break Ok(ControlFlow::Break(()));
            },

            message = conn.try_next() => match message.map_err(Into::into)? {
                Some(message) => message,
                None => {
                    debug!("client closed the connection");
                    break Ok(ControlFlow::Break(()))
                },
            },
        };

        let bytes = match message {
            RawMessage::Text(text) => text.into(),
            RawMessage::Binary(bytes) => bytes,
            RawMessage::Ping(_) => {
                trace!("received ping, trying again");
                continue;
            },
            RawMessage::Pong(_) => {
                trace!("received pong (?), trying again");
                continue;
            },
            RawMessage::Close(close_frame) => {
                debug!(?close_frame, "client closed the connection");
                break Ok(ControlFlow::Break(()));
            },
        };

        let hello = match serde_json::from_slice::<message::Hello>(&bytes) {
            Ok(message) => message,
            Err(error) => {
                debug!(%error, "failed to decode `Hello`");

                let reply = Message::error(error).encode().map_err(io::Error::other)?;
                conn.send(reply).await.map_err(io::Error::other)?;
                break Ok(ControlFlow::Break(()));
            },
        };

        debug!("received `Hello`, validating plugin version");

        let Some(plugin_version) = cs2kz::plugin::get_version(cx, &hello.plugin_version).await?
        else {
            debug!(plugin_version = %hello.plugin_version, "unknown plugin version");

            let reply = Message::error("unknown plugin version")
                .encode()
                .map_err(io::Error::other)?;

            conn.send(reply).await.map_err(io::Error::other)?;
            break Ok(ControlFlow::Break(()));
        };

        if !runtime::environment().is_local()
            && !cs2kz::plugin::is_valid_version(
                cx,
                plugin_version.id,
                &hello.plugin_version_checksum,
            )
            .await?
        {
            debug!(plugin_version = %hello.plugin_version, "invalid plugin version");

            let reply = Message::error("invalid plugin version")
                .encode()
                .map_err(io::Error::other)?;

            conn.send(reply).await.map_err(io::Error::other)?;
            break Ok(ControlFlow::Break(()));
        }

        debug!(map = hello.map, "valid plugin version, getting map details");

        let map = cs2kz::maps::get_by_name(cx, &hello.map).try_next().await?;

        let modes = cs2kz::mode::get_for_plugin_version(cx, plugin_version.id)
            .try_collect::<Vec<_>>()
            .await?;

        let styles = cs2kz::styles::get_for_plugin_version(cx, plugin_version.id)
            .try_collect::<Vec<_>>()
            .await?;

        let announcements = cs2kz::announcements::get_announcements(cx).await?;

        let ack = message::HelloAck { map, modes, styles, announcements };

        let reply = serde_json::to_string(&ack).map_err(io::Error::other)?;

        conn.send(reply.into()).await.map_err(io::Error::other)?;

        match cx.try_register_server_connection(server_id, ConnectedServerInfo {
            id: server_id,
            current_map_name: hello.map,
            current_map_info: ack.map.as_ref().map(|map| ConnectedServerCurrentMapInfo {
                workshop_id: map.workshop_id,
                global_state: map.state,
            }),
            num_players: hello.players.len() as u8,
            max_players: hello.max_players,
        }) {
            Ok(conn_info_tx) => {
                debug!("handshake completed");

                break Ok(ControlFlow::Continue(State {
                    server_id,
                    plugin_version_id: plugin_version.id,
                    players: hello.players,
                    conn_info_tx,
                }));
            },

            Err(already_connected) => {
                already_connected.with_conn_info(|conn_info| {
                    warn!(%server_id, ?conn_info, "server attempted to connect multiple times");
                });

                let reply = Message::error("already connected")
                    .encode()
                    .map_err(io::Error::other)?;

                conn.send(reply).await.map_err(io::Error::other)?;
                break Ok(ControlFlow::Break(()));
            },
        }
    }
}

/// Handles a single message.
#[tracing::instrument(skip(cx, conn, state), err)]
async fn handle_message<C>(
    cx: &Context,
    conn: &mut C,
    state: &mut State,
    message: Message<message::Incoming>,
) -> Result<(), BoxError>
where
    C: Sink<RawMessage, Error: Into<BoxError>> + Unpin,
{
    use message::Incoming as P;

    match *message.payload() {
        P::MapChange { ref new_map } => {
            trace!("server changed map to '{new_map}'");

            let map = cs2kz::maps::get_by_name(cx, new_map).try_next().await?;
            let current_map_info = map.as_ref().map(|map| ConnectedServerCurrentMapInfo {
                workshop_id: map.workshop_id,
                global_state: map.state,
            });

            let reply = Message::reply(&message, message::Outgoing::MapInfo(map)).encode()?;

            conn.send(reply)
                .await
                .inspect(|&()| {
                    state.conn_info_tx.send_modify(|info| {
                        info.current_map_name = new_map.to_owned();
                        info.current_map_info = current_map_info;
                    })
                })
                .map_err(Into::into)
        },

        P::WantMapInfo { ref map } => {
            let map = match *map {
                MapIdentifier::Id(id) => cs2kz::maps::get_by_id(cx, id).await,
                MapIdentifier::Name(ref name) => {
                    cs2kz::maps::get_by_name(cx, name).try_next().await
                },
            }?;

            let reply = Message::reply(&message, message::Outgoing::MapInfo(map)).encode()?;

            conn.send(reply).await.map_err(Into::into)
        },

        P::PlayerJoin { id, ref name, ip_address, has_prime } => {
            if let Some(player) = state
                .players
                .insert(id, PlayerInfo { id, name: name.clone() })
            {
                warn!(%player.id, player.name, "double join");
            } else {
                state.conn_info_tx.send_modify(|info| {
                    info.num_players += 1;
                });
            }

            trace!("{name} joined the server");

            let player_info = cs2kz::players::register(cx, NewPlayer {
                id,
                name: Cow::Borrowed(name),
                ip_address,
                has_prime,
            })
            .await?;

            let reply = Message::reply(&message, message::Outgoing::PlayerJoinAck {
                is_banned: player_info.is_banned,
                preferences: player_info.preferences,
                has_prime: player_info.has_prime,
            })
            .encode()?;

            conn.send(reply).await.map_err(Into::into)
        },

        P::PlayerPrimeConfirmed { id } => {
            if state.players.contains_key(&id) {
                cs2kz::players::update_prime_status(cx, id, true).await?;
            }

            Ok(())
        },

        P::PlayerLeave { id, ref name, ref preferences } => {
            if let Some(player) = state.players.remove(&id) {
                trace!("{} ({}) left the server as {}", player.name, player.id, name);
                state.conn_info_tx.send_modify(|info| {
                    info.num_players -= 1;
                });
            } else {
                warn!(%id, "previously unknown player left the server as {}", name);
            }

            if !cs2kz::players::on_leave(cx, id, name, preferences).await? {
                warn!(%id, "updated non-existent player?");
            }

            Ok(())
        },

        P::WantPreferences { player_id } => {
            let preferences = cs2kz::players::get_preferences(cx, player_id).await?;
            let reply =
                Message::reply(&message, message::Outgoing::PlayerPreferences { preferences })
                    .encode()?;

            conn.send(reply).await.map_err(Into::into)
        },

        P::WantWorldRecordsForCache { map_id } => {
            let params = GetRecordsParams {
                top: true,
                map_id: Some(map_id),
                max_rank: Some(
                    const {
                        match NonZero::new(1) {
                            None => unreachable!(),
                            Some(n) => n,
                        }
                    },
                ),
                ..Default::default()
            };

            let records = cs2kz::records::get(cx, params).await?.into_inner();

            let reply =
                Message::reply(&message, message::Outgoing::WorldRecordsForCache { records })
                    .encode()?;

            conn.send(reply).await.map_err(Into::into)
        },

        P::WantCourseTop { ref map_name, ref course, mode, limit, offset } => {
            let Some(map_info) = cs2kz::maps::get_by_name(cx, map_name)
                .try_next()
                .await?
                .map(|map| MapInfo { id: map.id, name: map.name })
            else {
                let reply = Message::reply(&message, message::Outgoing::CourseTop {
                    map: None,
                    course: None,
                    overall: Vec::new(),
                    pro: Vec::new(),
                })
                .encode()?;

                return conn.send(reply).await.map_err(Into::into);
            };

            let Some(course_info) =
                cs2kz::maps::get_course_info_by_name(cx, &map_info.name, course, mode)
                    .await?
                    .map(CourseInfo::from)
            else {
                let reply = Message::reply(&message, message::Outgoing::CourseTop {
                    map: None,
                    course: None,
                    overall: Vec::new(),
                    pro: Vec::new(),
                })
                .encode()?;

                return conn.send(reply).await.map_err(Into::into);
            };

            let overall = cs2kz::records::get(cx, GetRecordsParams {
                top: true,
                ranked: false,
                player_ids: Vec::new(),
                server_id: None,
                map_id: None,
                course_id: Some(course_info.id),
                mode: Some(mode),
                has_teleports: None,
                max_rank: None,
                sort_by: cs2kz::records::SortBy::Time,
                sort_order: Some(cs2kz::records::SortOrder::Ascending),
                limit,
                offset,
            })
            .await?;

            let pro = cs2kz::records::get(cx, GetRecordsParams {
                top: true,
                ranked: false,
                player_ids: Vec::new(),
                server_id: None,
                map_id: None,
                course_id: Some(course_info.id),
                mode: Some(mode),
                has_teleports: Some(false),
                max_rank: None,
                sort_by: cs2kz::records::SortBy::Time,
                sort_order: Some(cs2kz::records::SortOrder::Ascending),
                limit,
                offset,
            })
            .await?;

            let reply = Message::reply(&message, message::Outgoing::CourseTop {
                map: Some(map_info),
                course: Some(course_info),
                overall: overall.into_inner(),
                pro: pro.into_inner(),
            })
            .encode()?;

            conn.send(reply).await.map_err(Into::into)
        },

        P::WantPlayerRecords { map_id, player_id } => {
            let records = cs2kz::records::get_player_records(cx, player_id, map_id)
                .try_collect::<Vec<_>>()
                .await?;

            let reply =
                Message::reply(&message, message::Outgoing::PlayerRecords { records }).encode()?;

            conn.send(reply).await.map_err(Into::into)
        },

        // TODO: styles
        P::WantPersonalBest {
            ref player,
            ref map,
            ref course,
            mode,
            styles: _,
        } => {
            let player = match *player {
                PlayerIdentifier::Id(id) => cs2kz::players::get_by_id(cx, id).await?,
                PlayerIdentifier::Name(ref name) => cs2kz::players::get_by_name(cx, name).await?,
            }
            .map(|player| PlayerInfoWithIsBanned {
                id: player.id,
                name: player.name,
                is_banned: player.is_banned,
            });

            let Some(map_info) = (match *map {
                MapIdentifier::Id(id) => cs2kz::maps::get_by_id(cx, id)
                    .await?
                    .map(|map| MapInfo { id: map.id, name: map.name }),
                MapIdentifier::Name(ref name) => cs2kz::maps::get_by_name(cx, name)
                    .try_next()
                    .await?
                    .map(|map| MapInfo { id: map.id, name: map.name }),
            }) else {
                let reply = Message::reply(&message, message::Outgoing::PersonalBest {
                    player: None,
                    map: None,
                    course: None,
                    overall: None,
                    pro: None,
                })
                .encode()?;

                return conn.send(reply).await.map_err(Into::into);
            };

            let Some(course_info) = (match *course {
                CourseIdentifier::Number(number) => {
                    cs2kz::maps::get_course_info_by_number(cx, map_info.id, number, mode)
                        .await?
                        .map(CourseInfo::from)
                },
                CourseIdentifier::Name(ref name) => {
                    cs2kz::maps::get_course_info_by_name(cx, &map_info.name, name, mode)
                        .await?
                        .map(CourseInfo::from)
                },
            }) else {
                let reply = Message::reply(&message, message::Outgoing::PersonalBest {
                    player: None,
                    map: None,
                    course: None,
                    overall: None,
                    pro: None,
                })
                .encode()?;

                return conn.send(reply).await.map_err(Into::into);
            };

            let overall = match player.as_ref() {
                None => None,
                Some(&PlayerInfoWithIsBanned { id, .. }) => {
                    cs2kz::records::get(cx, GetRecordsParams {
                        top: true,
                        ranked: false,
                        player_ids: vec![id],
                        server_id: None,
                        map_id: Some(map_info.id),
                        course_id: Some(course_info.id),
                        mode: Some(mode),
                        has_teleports: None,
                        max_rank: None,
                        sort_by: cs2kz::records::SortBy::Time,
                        sort_order: Some(cs2kz::records::SortOrder::Ascending),
                        limit: Limit::new(1),
                        offset: Offset::default(),
                    })
                    .await?
                    .into_inner()
                    .into_iter()
                    .next()
                },
            };

            let pro = match player.as_ref() {
                None => None,
                Some(&PlayerInfoWithIsBanned { id, .. }) => {
                    cs2kz::records::get(cx, GetRecordsParams {
                        top: true,
                        ranked: false,
                        player_ids: vec![id],
                        server_id: None,
                        map_id: Some(map_info.id),
                        course_id: Some(course_info.id),
                        mode: Some(mode),
                        has_teleports: Some(false),
                        max_rank: None,
                        sort_by: cs2kz::records::SortBy::Time,
                        sort_order: Some(cs2kz::records::SortOrder::Ascending),
                        limit: Limit::new(1),
                        offset: Offset::default(),
                    })
                    .await?
                    .into_inner()
                    .into_iter()
                    .next()
                },
            };

            let reply = Message::reply(&message, message::Outgoing::PersonalBest {
                player,
                map: Some(map_info),
                course: Some(course_info),
                overall,
                pro,
            })
            .encode()?;

            conn.send(reply).await.map_err(Into::into)
        },

        P::WantWorldRecords { ref map, ref course, mode } => {
            let Some(map_info) = (match *map {
                MapIdentifier::Id(id) => cs2kz::maps::get_by_id(cx, id)
                    .await?
                    .map(|map| MapInfo { id: map.id, name: map.name }),
                MapIdentifier::Name(ref name) => cs2kz::maps::get_by_name(cx, name)
                    .try_next()
                    .await?
                    .map(|map| MapInfo { id: map.id, name: map.name }),
            }) else {
                let reply = Message::reply(&message, message::Outgoing::WorldRecords {
                    map: None,
                    course: None,
                    overall: None,
                    pro: None,
                })
                .encode()?;

                return conn.send(reply).await.map_err(Into::into);
            };

            let Some(course_info) = (match *course {
                CourseIdentifier::Number(number) => {
                    cs2kz::maps::get_course_info_by_number(cx, map_info.id, number, mode)
                        .await?
                        .map(CourseInfo::from)
                },
                CourseIdentifier::Name(ref name) => {
                    cs2kz::maps::get_course_info_by_name(cx, &map_info.name, name, mode)
                        .await?
                        .map(CourseInfo::from)
                },
            }) else {
                let reply = Message::reply(&message, message::Outgoing::WorldRecords {
                    map: None,
                    course: None,
                    overall: None,
                    pro: None,
                })
                .encode()?;

                return conn.send(reply).await.map_err(Into::into);
            };

            let overall = cs2kz::records::get(cx, GetRecordsParams {
                top: true,
                ranked: false,
                player_ids: Vec::new(),
                server_id: None,
                map_id: Some(map_info.id),
                course_id: Some(course_info.id),
                mode: Some(mode),
                has_teleports: None,
                max_rank: None,
                sort_by: cs2kz::records::SortBy::Time,
                sort_order: Some(cs2kz::records::SortOrder::Ascending),
                limit: Limit::new(1),
                offset: Offset::default(),
            })
            .await?
            .into_inner()
            .into_iter()
            .next();

            let pro = cs2kz::records::get(cx, GetRecordsParams {
                top: true,
                ranked: false,
                player_ids: Vec::new(),
                server_id: None,
                map_id: Some(map_info.id),
                course_id: Some(course_info.id),
                mode: Some(mode),
                has_teleports: Some(false),
                max_rank: None,
                sort_by: cs2kz::records::SortBy::Time,
                sort_order: Some(cs2kz::records::SortOrder::Ascending),
                limit: Limit::new(1),
                offset: Offset::default(),
            })
            .await?
            .into_inner()
            .into_iter()
            .next();

            let reply = Message::reply(&message, message::Outgoing::WorldRecords {
                map: Some(map_info),
                course: Some(course_info),
                overall,
                pro,
            })
            .encode()?;

            conn.send(reply).await.map_err(Into::into)
        },

        P::NewRecord {
            player_id,
            filter_id,
            ref mode_md5,
            ref styles,
            teleports,
            time,
        } => {
            if !runtime::environment().is_local()
                && !cs2kz::mode::verify_checksum(cx, mode_md5, state.plugin_version_id).await?
            {
                let reply = Message::error("invalid mode checksum").encode()?;

                return conn.send(reply).await.map_err(Into::into);
            }

            let valid_styles = cs2kz::styles::get_for_plugin_version(cx, state.plugin_version_id)
                .try_fold(HashSet::new(), async |mut styles, info| {
                    styles.insert(info.linux_checksum);
                    styles.insert(info.windows_checksum);
                    Ok(styles)
                })
                .await?;

            if !runtime::environment().is_local()
                && let Some(invalid_style) = styles
                    .iter()
                    .find(|style| !valid_styles.contains(&style.checksum))
            {
                let reply = Message::error(format_args!(
                    "invalid style checksum for '{}'",
                    invalid_style.style,
                ))
                .encode()?;

                return conn.send(reply).await.map_err(Into::into);
            }

            let SubmittedRecord { record_id, pb_data } = cs2kz::records::submit(cx, NewRecord {
                player_id,
                server_id: state.server_id,
                filter_id,
                styles: styles.clone(),
                teleports,
                time,
                plugin_version_id: state.plugin_version_id,
            })
            .await?;

            let replay_upload_key =
                cs2kz::replays::create_upload_key(cx, record_id, REPLAY_UPLOAD_TTL).await?;

            let reply = Message::reply(&message, message::Outgoing::NewRecordAck {
                record_id,
                replay_upload_key,
                pb_data,
            })
            .encode()?;

            conn.send(reply).await.map_err(Into::into)
        },

        P::NewReplay { id, ref data } => {
            if cs2kz::replays::claim_upload_key_by_record_id(cx, id).await?
                && let Some(ref cfg) = cx.config().replay_storage
            {
                info!(replay.id = %id, "uploading replay");

                if let Err(error) = cx
                    .s3_client()
                    .put_object()
                    .bucket(&cfg.bucket_name)
                    .key(id.to_string())
                    .body(data.clone().into())
                    .if_none_match("*")
                    .send()
                    .await
                {
                    error!(error = &error as &dyn std::error::Error, replay.id = %id, "failed to upload replay");
                } else {
                    info!(replay.id = %id, "uploaded replay");
                    cs2kz::records::mark_replay_as_available(cx, id).await?;
                }
            } else {
                warn!("replay storage is not configured");
            }

            Ok(())
        },
    }
}

fn shutdown_close_frame() -> CloseFrame {
    CloseFrame {
        code: close_code::NORMAL,
        reason: "server is shutting down".into(),
    }
}

fn timeout_close_frame() -> CloseFrame {
    CloseFrame {
        code: close_code::POLICY,
        reason: "exceeded heartbeat timeout".into(),
    }
}

fn unauthorized_close_frame() -> CloseFrame {
    CloseFrame {
        code: close_code::POLICY,
        reason: "unauthorized".into(),
    }
}

pub(crate) fn error_close_frame() -> CloseFrame {
    CloseFrame {
        code: close_code::ERROR,
        reason: "internal server error".into(),
    }
}
