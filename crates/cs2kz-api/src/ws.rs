use std::collections::HashSet;
use std::num::NonZero;
use std::ops::ControlFlow;
use std::pin::pin;
use std::time::Duration;

use axum::extract::ws::{CloseFrame, Message as RawMessage, close_code};
use cs2kz::Context;
use cs2kz::maps::MapInfo;
use cs2kz::pagination::Limit;
use cs2kz::players::PlayerInfoWithIsBanned;
use cs2kz::plugin::PluginVersionId;
use cs2kz::records::GetRecordsParams;
use cs2kz::servers::{ConnectedServerCurrentMapInfo, ConnectedServerInfo, ServerId};
use cs2kz::styles::ClientStyleInfo;
use futures_util::{Sink, Stream, TryStreamExt as _};
use tokio::sync::watch;
use tokio::task;
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tokio_util::task::{AbortOnDropHandle, JoinMap};

use self::connection::{Connection, ConnectionHandle};
use self::message::{
    IncomingMessage,
    IncomingMessageData,
    MapChange,
    Message,
    NewRecord,
    OutgoingMessage,
    OutgoingMessageData,
    PlayerJoin,
    PlayerLeave,
    PlayerPrimeConfirmed,
    WantCourseTop,
    WantMapInfo,
    WantPersonalBest,
    WantPlayerRecords,
    WantPreferences,
    WantWorldRecords,
    WantWorldRecordsForCache,
};
use crate::maps::{CourseIdentifier, MapIdentifier};
use crate::players::PlayerIdentifier;
use crate::runtime;

mod connection;
mod handshake;
mod heartbeat_timer;
mod message;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

type HandleMessageTasks = JoinMap<
    message::Id,
    Result<Result<HandleMessageTaskResult, BoxError>, tokio::time::error::Elapsed>,
>;

const HANDLE_MESSAGE_TIMEOUT: Duration = Duration::from_secs(60);

const REPLAY_UPLOAD_TTL: Duration = Duration::from_secs(60);

const ONE: NonZero<u8> = match NonZero::new(1) {
    None => unreachable!(),
    Some(n) => n,
};

#[derive(Debug)]
struct State {
    server_id: ServerId,
    plugin_version_id: PluginVersionId,

    #[debug(skip)]
    conn_info: watch::Sender<ConnectedServerInfo>,
}

#[derive(Debug)]
enum HandleMessageTaskResult {
    Reply(Box<OutgoingMessageData>),
    NoReply,
}

impl HandleMessageTaskResult {
    fn reply(data: impl Into<Box<OutgoingMessageData>>) -> Self {
        Self::Reply(data.into())
    }

    fn noreply() -> Self {
        Self::NoReply
    }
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

#[tracing::instrument(skip(cx, shutdown_token, socket))]
pub async fn handle_connection<S, E>(
    cx: Context,
    shutdown_token: CancellationToken,
    socket: S,
    server_id: ServerId,
) -> Result<(), BoxError>
where
    S: Stream<Item = Result<RawMessage, E>> + Sink<RawMessage, Error = E>,
    E: Into<BoxError>,
{
    let _disconnect_guard = DisconnectGuard { cx: &cx, server_id };

    let mut socket = pin!(socket);

    let ControlFlow::Continue(state) =
        handshake::perform(&cx, &shutdown_token, socket.as_mut(), server_id).await?
    else {
        return Ok(());
    };

    let (mut conn, conn_handle) = Connection::new(socket);
    let processing_task_shutdown_token = shutdown_token.child_token();

    let mut processing_task_handle = AbortOnDropHandle::new(task::spawn(handle_messages(
        cx.clone(),
        processing_task_shutdown_token.clone(),
        conn_handle,
        state,
    )));

    let result = loop {
        select! {
            biased;

            join_result = &mut processing_task_handle => match join_result {
                Ok(Ok(())) => unreachable!(),
                Ok(Err(error)) => {
                    conn.close(Some(CloseFrame { code: close_code::ERROR, reason: "".into() }))
                        .await;
                    return Err(error);
                },
                Err(join_error) => {
                    if join_error.is_panic() {
                        conn.close(Some(CloseFrame { code: close_code::ERROR, reason: "".into() }))
                            .await;
                    } else {
                        conn.close(Some(CloseFrame { code: close_code::NORMAL, reason: "".into() }))
                            .await;
                    }

                    return Err(join_error.into());
                },
            },

            result = conn.poll(&shutdown_token) => match result {
                Ok(ControlFlow::Break(())) => break Ok(()),
                Ok(ControlFlow::Continue(())) => continue,
                Err(err) => break Err(err.into()),
            },
        }
    };

    processing_task_shutdown_token.cancel();

    match processing_task_handle.await {
        Ok(Ok(())) => info!("processing task exited normally"),
        Ok(Err(error)) => error!(error, "processing task encountered an error"),
        Err(join_error) => {
            if join_error.is_panic() {
                error!("processing task panicked");
            } else {
                warn!("processing task aborted?");
            }
        },
    }

    result
}

#[tracing::instrument(skip(cx, shutdown_token, conn))]
async fn handle_messages(
    cx: Context,
    shutdown_token: CancellationToken,
    mut conn: ConnectionHandle,
    mut state: State,
) -> Result<(), BoxError> {
    let mut tasks = HandleMessageTasks::new();

    loop {
        select! {
            biased;

            () = shutdown_token.cancelled() =>
                break Ok(()),

            Some((message_id, join_result)) = tasks.join_next() => match join_result {
                Ok(Ok(Ok(HandleMessageTaskResult::Reply(data)))) =>
                    conn.send_message(Message::with_id(message_id, data)).await,

                Ok(Ok(Ok(HandleMessageTaskResult::NoReply))) =>
                    continue,

                Ok(Ok(Err(error))) => {
                    error!(error, "failed to process message");
                    let data = OutgoingMessageData::Error { message: "encountered unexpected error".into() };
                    conn.send_message(Message::with_id(message_id, data)).await;
                },

                Ok(Err(_elapsed)) => {
                    error!("timed out while processing message");
                    let data = OutgoingMessageData::Error { message: "timeout".into() };
                    conn.send_message(Message::with_id(message_id, data)).await;
                },

                Err(join_error) => {
                    if join_error.is_panic() {
                        error!("panicked while processing message");
                        let data = OutgoingMessageData::Error { message: "encountered unexpected error".into() };
                        conn.send_message(Message::with_id(message_id, data)).await;
                    } else {
                        warn!("aborted?");
                        let data = OutgoingMessageData::Error { message: "cancelled".into() };
                        conn.send_message(Message::with_id(message_id, data)).await;
                    }
                },
            },

            maybe_message = conn.recv_message() => {
                let Some(message) = maybe_message else {
                    break Ok(());
                };

                handle_message(&cx, &conn, &mut state, &mut tasks, message).await?;
            },
        }
    }
}

#[tracing::instrument(skip(cx, conn, tasks))]
async fn handle_message(
    cx: &Context,
    conn: &ConnectionHandle,
    state: &mut State,
    tasks: &mut HandleMessageTasks,
    IncomingMessage { id: message_id, data }: IncomingMessage,
) -> Result<(), BoxError> {
    match *data {
        IncomingMessageData::MapChange(data) => {
            on_map_change(cx, conn, state, message_id, data).await
        },

        IncomingMessageData::WantMapInfo(data) => {
            let task = on_want_map_info(cx.clone(), data);
            tasks.spawn(message_id, timeout(HANDLE_MESSAGE_TIMEOUT, task));
            Ok(())
        },

        IncomingMessageData::PlayerJoin(data) => {
            on_player_join(cx, conn, state, message_id, data).await
        },

        IncomingMessageData::PlayerPrimeConfirmed(data) => {
            let task = on_player_prime_confirmed(cx.clone(), data);
            tasks.spawn(message_id, timeout(HANDLE_MESSAGE_TIMEOUT, task));
            Ok(())
        },

        IncomingMessageData::PlayerLeave(data) => {
            on_player_leave(cx, conn, state, message_id, data).await
        },

        IncomingMessageData::WantPreferences(data) => {
            let task = on_want_preferences(cx.clone(), data);
            tasks.spawn(message_id, timeout(HANDLE_MESSAGE_TIMEOUT, task));
            Ok(())
        },

        IncomingMessageData::WantWorldRecordsForCache(data) => {
            let task = on_want_world_records_for_cache(cx.clone(), data);
            tasks.spawn(message_id, timeout(HANDLE_MESSAGE_TIMEOUT, task));
            Ok(())
        },

        IncomingMessageData::WantCourseTop(data) => {
            let task = on_want_course_top(cx.clone(), data);
            tasks.spawn(message_id, timeout(HANDLE_MESSAGE_TIMEOUT, task));
            Ok(())
        },

        IncomingMessageData::WantPlayerRecords(data) => {
            let task = on_want_player_records(cx.clone(), data);
            tasks.spawn(message_id, timeout(HANDLE_MESSAGE_TIMEOUT, task));
            Ok(())
        },

        IncomingMessageData::WantPersonalBest(data) => {
            let task = on_want_personal_best(cx.clone(), data);
            tasks.spawn(message_id, timeout(HANDLE_MESSAGE_TIMEOUT, task));
            Ok(())
        },

        IncomingMessageData::WantWorldRecords(data) => {
            let task = on_want_world_records(cx.clone(), data);
            tasks.spawn(message_id, timeout(HANDLE_MESSAGE_TIMEOUT, task));
            Ok(())
        },

        IncomingMessageData::NewRecord(data) => {
            let task = on_new_record(cx.clone(), state.server_id, state.plugin_version_id, data);
            tasks.spawn(message_id, timeout(HANDLE_MESSAGE_TIMEOUT, task));
            Ok(())
        },
    }
}

#[tracing::instrument(skip(cx, conn))]
async fn on_map_change(
    cx: &Context,
    conn: &ConnectionHandle,
    state: &mut State,
    message_id: message::Id,
    MapChange { new_map }: MapChange,
) -> Result<(), BoxError> {
    debug!("changed map to {new_map}");

    let map = cs2kz::maps::get_by_name(cx, &new_map).try_next().await?;

    state.conn_info.send_modify(|conn_info| {
        conn_info.current_map_name = map.as_ref().map_or(new_map, |map| map.name.clone());
        conn_info.current_map_info = map.as_ref().map(|map| ConnectedServerCurrentMapInfo {
            workshop_id: map.workshop_id,
            global_state: map.state,
        });
    });

    let reply = OutgoingMessage::with_id(message_id, OutgoingMessageData::MapInfo(map));

    conn.send_message(reply).await;

    Ok(())
}

#[tracing::instrument(skip(cx))]
async fn on_want_map_info(
    cx: Context,
    WantMapInfo { map }: WantMapInfo,
) -> Result<HandleMessageTaskResult, BoxError> {
    let map = match map {
        MapIdentifier::Id(id) => cs2kz::maps::get_by_id(&cx, id).await?,
        MapIdentifier::Name(ref name) => cs2kz::maps::get_by_name(&cx, name).try_next().await?,
    };

    Ok(HandleMessageTaskResult::reply(OutgoingMessageData::MapInfo(map)))
}

#[tracing::instrument(skip(cx, conn))]
async fn on_player_join(
    cx: &Context,
    conn: &ConnectionHandle,
    state: &mut State,
    message_id: message::Id,
    PlayerJoin { id, name, ip_address, has_prime }: PlayerJoin,
) -> Result<(), BoxError> {
    debug!("{name} ({id}) joined the server");

    let player = cs2kz::players::register(cx, cs2kz::players::NewPlayer {
        id,
        name: std::borrow::Cow::Borrowed(&name),
        ip_address,
        has_prime,
    })
    .await?;

    state.conn_info.send_modify(|conn_info| {
        conn_info.num_players = conn_info.num_players.saturating_add(1);
    });

    let reply = OutgoingMessage::with_id(message_id, OutgoingMessageData::PlayerJoinAck {
        is_banned: player.is_banned,
        preferences: player.preferences,
        has_prime: player.has_prime,
    });

    conn.send_message(reply).await;

    Ok(())
}

#[tracing::instrument(skip(cx))]
async fn on_player_prime_confirmed(
    cx: Context,
    PlayerPrimeConfirmed { id }: PlayerPrimeConfirmed,
) -> Result<HandleMessageTaskResult, BoxError> {
    cs2kz::players::update_prime_status(&cx, id, true).await?;

    Ok(HandleMessageTaskResult::noreply())
}

#[tracing::instrument(skip(cx, _conn))]
async fn on_player_leave(
    cx: &Context,
    _conn: &ConnectionHandle,
    state: &mut State,
    message_id: message::Id,
    PlayerLeave { id, name, preferences }: PlayerLeave,
) -> Result<(), BoxError> {
    debug!("{name} ({id}) left the server");

    state.conn_info.send_modify(|conn_info| {
        conn_info.num_players = conn_info.num_players.saturating_sub(1);
    });

    if !cs2kz::players::on_leave(cx, id, &name, &preferences).await? {
        warn!(%id, "updated non-existent player?");
    }

    Ok(())
}

#[tracing::instrument(skip(cx))]
async fn on_want_preferences(
    cx: Context,
    WantPreferences { player_id }: WantPreferences,
) -> Result<HandleMessageTaskResult, BoxError> {
    let preferences = cs2kz::players::get_preferences(&cx, player_id).await?;

    Ok(HandleMessageTaskResult::reply(OutgoingMessageData::PlayerPreferences { preferences }))
}

#[tracing::instrument(skip(cx))]
async fn on_want_world_records_for_cache(
    cx: Context,
    WantWorldRecordsForCache { map_id }: WantWorldRecordsForCache,
) -> Result<HandleMessageTaskResult, BoxError> {
    let records = cs2kz::records::get(&cx, GetRecordsParams {
        top: true,
        map_id: Some(map_id),
        max_rank: Some(ONE.into()),
        ..Default::default()
    })
    .await?
    .into_inner();

    Ok(HandleMessageTaskResult::reply(OutgoingMessageData::WorldRecordsForCache { records }))
}

#[tracing::instrument(skip(cx))]
async fn on_want_course_top(
    cx: Context,
    WantCourseTop { map_name, course, mode, limit, offset }: WantCourseTop,
) -> Result<HandleMessageTaskResult, BoxError> {
    let Some(map) = cs2kz::maps::get_by_name(&cx, &map_name).try_next().await? else {
        return Ok(HandleMessageTaskResult::reply(OutgoingMessageData::CourseTop {
            map: None,
            course: None,
            overall: Default::default(),
            pro: Default::default(),
        }));
    };

    let Some(course_info) =
        cs2kz::maps::get_course_info_by_name(&cx, map.id, &course, mode).await?
    else {
        return Ok(HandleMessageTaskResult::reply(OutgoingMessageData::CourseTop {
            map: None,
            course: None,
            overall: Default::default(),
            pro: Default::default(),
        }));
    };

    let nub = cs2kz::records::get(&cx, GetRecordsParams {
        top: true,
        ranked: false,
        course_id: Some(course_info.id),
        mode: Some(mode),
        sort_by: cs2kz::records::SortBy::Time,
        sort_order: Some(cs2kz::records::SortOrder::Ascending),
        limit,
        offset,
        ..Default::default()
    })
    .await?
    .into_inner();

    let pro = cs2kz::records::get(&cx, GetRecordsParams {
        top: true,
        ranked: false,
        course_id: Some(course_info.id),
        mode: Some(mode),
        has_teleports: Some(false),
        sort_by: cs2kz::records::SortBy::Time,
        sort_order: Some(cs2kz::records::SortOrder::Ascending),
        limit,
        offset,
        ..Default::default()
    })
    .await?
    .into_inner();

    Ok(HandleMessageTaskResult::reply(OutgoingMessageData::CourseTop {
        map: Some(MapInfo { id: map.id, name: map.name }),
        course: Some(course_info),
        overall: nub,
        pro,
    }))
}

#[tracing::instrument(skip(cx))]
async fn on_want_player_records(
    cx: Context,
    WantPlayerRecords { map_id, player_id }: WantPlayerRecords,
) -> Result<HandleMessageTaskResult, BoxError> {
    let records = cs2kz::records::get(&cx, GetRecordsParams {
        top: true,
        ranked: false,
        player_ids: vec![player_id],
        map_id: Some(map_id),
        sort_by: cs2kz::records::SortBy::Time,
        sort_order: Some(cs2kz::records::SortOrder::Ascending),
        ..Default::default()
    })
    .await?
    .into_inner();

    Ok(HandleMessageTaskResult::reply(OutgoingMessageData::PlayerRecords { records }))
}

#[tracing::instrument(skip(cx))]
async fn on_want_personal_best(
    cx: Context,
    WantPersonalBest { player, map, course, mode, styles }: WantPersonalBest,
) -> Result<HandleMessageTaskResult, BoxError> {
    let player = match player {
        PlayerIdentifier::Name(ref name) => cs2kz::players::get_by_name(&cx, name).await?,
        PlayerIdentifier::Id(id) => cs2kz::players::get_by_id(&cx, id).await?,
    };

    let Some(map) = (match map {
        MapIdentifier::Name(ref name) => cs2kz::maps::get_by_name(&cx, name).try_next().await?,
        MapIdentifier::Id(id) => cs2kz::maps::get_by_id(&cx, id).await?,
    }) else {
        return Ok(HandleMessageTaskResult::reply(OutgoingMessageData::PersonalBest {
            player: None,
            map: None,
            course: None,
            overall: None,
            pro: None,
        }));
    };

    let Some(course_info) = (match course {
        CourseIdentifier::Name(ref name) => {
            cs2kz::maps::get_course_info_by_name(&cx, map.id, name, mode).await?
        },
        CourseIdentifier::Number(number) => {
            cs2kz::maps::get_course_info_by_number(&cx, map.id, number, mode).await?
        },
    }) else {
        return Ok(HandleMessageTaskResult::reply(OutgoingMessageData::PersonalBest {
            player: None,
            map: None,
            course: None,
            overall: None,
            pro: None,
        }));
    };

    // TODO: styles

    let nub = cs2kz::records::get(&cx, GetRecordsParams {
        top: true,
        ranked: false,
        player_ids: if let Some(ref player) = player {
            vec![player.id]
        } else {
            vec![]
        },
        course_id: Some(course_info.id),
        mode: Some(mode),
        sort_by: cs2kz::records::SortBy::Time,
        sort_order: Some(cs2kz::records::SortOrder::Ascending),
        limit: Limit::new(1),
        ..Default::default()
    })
    .await?
    .into_inner()
    .into_iter()
    .next();

    let pro = cs2kz::records::get(&cx, GetRecordsParams {
        top: true,
        ranked: false,
        player_ids: if let Some(ref player) = player {
            vec![player.id]
        } else {
            vec![]
        },
        course_id: Some(course_info.id),
        mode: Some(mode),
        has_teleports: Some(false),
        sort_by: cs2kz::records::SortBy::Time,
        sort_order: Some(cs2kz::records::SortOrder::Ascending),
        limit: Limit::new(1),
        ..Default::default()
    })
    .await?
    .into_inner()
    .into_iter()
    .next();

    Ok(HandleMessageTaskResult::reply(OutgoingMessageData::PersonalBest {
        player: player.map(|player| PlayerInfoWithIsBanned {
            id: player.id,
            name: player.name,
            is_banned: player.is_banned,
        }),
        map: Some(MapInfo { id: map.id, name: map.name }),
        course: Some(course_info),
        overall: nub,
        pro,
    }))
}

#[tracing::instrument(skip(cx))]
async fn on_want_world_records(
    cx: Context,
    WantWorldRecords { map, course, mode }: WantWorldRecords,
) -> Result<HandleMessageTaskResult, BoxError> {
    let Some(map) = (match map {
        MapIdentifier::Name(ref name) => cs2kz::maps::get_by_name(&cx, name).try_next().await?,
        MapIdentifier::Id(id) => cs2kz::maps::get_by_id(&cx, id).await?,
    }) else {
        return Ok(HandleMessageTaskResult::reply(OutgoingMessageData::WorldRecords {
            map: None,
            course: None,
            overall: None,
            pro: None,
        }));
    };

    let Some(course_info) = (match course {
        CourseIdentifier::Name(ref name) => {
            cs2kz::maps::get_course_info_by_name(&cx, map.id, name, mode).await?
        },
        CourseIdentifier::Number(number) => {
            cs2kz::maps::get_course_info_by_number(&cx, map.id, number, mode).await?
        },
    }) else {
        return Ok(HandleMessageTaskResult::reply(OutgoingMessageData::WorldRecords {
            map: None,
            course: None,
            overall: None,
            pro: None,
        }));
    };

    let nub = cs2kz::records::get(&cx, GetRecordsParams {
        top: true,
        ranked: false,
        course_id: Some(course_info.id),
        mode: Some(mode),
        sort_by: cs2kz::records::SortBy::Time,
        sort_order: Some(cs2kz::records::SortOrder::Ascending),
        limit: Limit::new(1),
        ..Default::default()
    })
    .await?
    .into_inner()
    .into_iter()
    .next();

    let pro = cs2kz::records::get(&cx, GetRecordsParams {
        top: true,
        ranked: false,
        course_id: Some(course_info.id),
        mode: Some(mode),
        has_teleports: Some(false),
        sort_by: cs2kz::records::SortBy::Time,
        sort_order: Some(cs2kz::records::SortOrder::Ascending),
        limit: Limit::new(1),
        ..Default::default()
    })
    .await?
    .into_inner()
    .into_iter()
    .next();

    Ok(HandleMessageTaskResult::reply(OutgoingMessageData::WorldRecords {
        map: Some(MapInfo { id: map.id, name: map.name }),
        course: Some(course_info),
        overall: nub,
        pro,
    }))
}

#[tracing::instrument(skip(cx))]
async fn on_new_record(
    cx: Context,
    server_id: ServerId,
    plugin_version_id: PluginVersionId,
    NewRecord {
        player_id,
        filter_id,
        mode_md5,
        styles,
        teleports,
        time,
    }: NewRecord,
) -> Result<HandleMessageTaskResult, BoxError> {
    if !runtime::environment().is_local()
        && !cs2kz::mode::verify_checksum(&cx, &mode_md5, plugin_version_id).await?
    {
        return Ok(HandleMessageTaskResult::reply(OutgoingMessageData::Error {
            message: "invalid mode checksum".into(),
        }));
    }

    let valid_styles = cs2kz::styles::get_for_plugin_version(&cx, plugin_version_id)
        .try_fold(HashSet::new(), async |mut styles, info| {
            styles.insert(info.linux_checksum);
            styles.insert(info.windows_checksum);
            Ok(styles)
        })
        .await?;

    if !runtime::environment().is_local()
        && let Some(ClientStyleInfo { style: invalid_style, .. }) = styles
            .iter()
            .find(|style| !valid_styles.contains(&style.checksum))
    {
        return Ok(HandleMessageTaskResult::reply(OutgoingMessageData::Error {
            message: format!("invalid style checksum for '{invalid_style}'"),
        }));
    }

    let cs2kz::records::SubmittedRecord { record_id, pb_data } =
        cs2kz::records::submit(&cx, cs2kz::records::NewRecord {
            player_id,
            server_id,
            filter_id,
            styles: styles.clone(),
            teleports,
            time,
            plugin_version_id,
        })
        .await?;

    let replay_upload_key =
        cs2kz::replays::create_upload_key(&cx, record_id, REPLAY_UPLOAD_TTL).await?;

    Ok(HandleMessageTaskResult::reply(OutgoingMessageData::NewRecordAck {
        record_id,
        replay_upload_key,
        pb_data,
    }))
}
