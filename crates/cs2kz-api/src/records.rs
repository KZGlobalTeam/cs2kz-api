use std::num::NonZero;

use axum::body::Body;
use axum::extract::{FromRef, State};
use axum::routing::{self, Router};
use cs2kz::Context;
use cs2kz::mode::Mode;
use cs2kz::pagination::{Limit, Offset, Paginated};
use cs2kz::records::RecordId;
use cs2kz::replays::ReplayUploadKey;
use cs2kz::styles::Styles;
use cs2kz::time::Seconds;
use futures_util::TryStreamExt as _;
use headers::authorization::Bearer;
use headers::{Authorization, ContentLength};
use http_body_util::BodyExt as _;
use sync_wrapper::SyncStream;

use crate::extract::{Header, Json, Path, Query};
use crate::maps::{CourseInfo, MapIdentifier, MapInfo};
use crate::players::{PlayerIdentifier, PlayerInfo};
use crate::response::{Created, ErrorResponse};
use crate::servers::{ServerIdentifier, ServerInfo};

const REPLAY_SIZE_LIMIT: usize = 1024 * 1024 * 1024;

pub fn router<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    Context: FromRef<S>,
{
    Router::new()
        .route("/", routing::get(get_records))
        .route("/{record_id}", routing::get(get_record))
        .route("/{record_id}/replay", routing::post(upload_replay))
}

#[derive(Debug, serde::Serialize, utoipa::ToSchema)]
pub struct Record {
    #[schema(value_type = String, format = Uuid, minimum = 1)]
    id: RecordId,

    player: PlayerInfo,
    server: ServerInfo,
    map: MapInfo,
    course: CourseInfo,

    #[schema(value_type = crate::openapi::shims::Mode)]
    mode: Mode,

    #[schema(value_type = crate::openapi::shims::Styles)]
    styles: Styles,

    teleports: u32,

    /// Time in seconds.
    #[schema(value_type = f64)]
    time: Seconds,

    nub_rank: Option<u32>,
    nub_points: Option<f64>,
    pro_rank: Option<u32>,
    pro_points: Option<f64>,

    replay_available: bool,
}

#[derive(Debug, serde::Deserialize, utoipa::IntoParams)]
#[into_params(parameter_in = Query)]
pub struct GetRecordsQuery {
    /// Only include PBs.
    #[serde(default)]
    top: bool,

    /// Only include records set on ranked filters.
    #[serde(default)]
    ranked: bool,

    /// Only include records set by this player.
    player: Option<PlayerIdentifier>,

    /// Only include records set on this server.
    server: Option<ServerIdentifier>,

    /// Only include records set on this map.
    map: Option<MapIdentifier>,

    /// Only include records set on this course.
    course: Option<String>,

    /// Only include records set on this mode.
    #[param(value_type = Option<crate::openapi::shims::Mode>)]
    mode: Option<Mode>,

    /// Restrict the results to records that (do not) have teleports.
    has_teleports: Option<bool>,

    /// The highest rank that any record should have.
    ///
    /// This can be used, for example, to query world records only (`max_rank=1`).
    #[param(value_type = Option<u32>, minimum = 1)]
    max_rank: Option<NonZero<u32>>,

    /// Which value to sort the results by.
    ///
    /// Defaults to 'submission-date'.
    #[serde(default)]
    #[param(value_type = Option<crate::openapi::shims::Records_SortBy>)]
    sort_by: cs2kz::records::SortBy,

    /// Which direction to sort the results in.
    #[serde(default)]
    #[param(value_type = Option<crate::openapi::shims::Records_SortOrder>)]
    sort_order: Option<cs2kz::records::SortOrder>,

    #[serde(default)]
    #[param(value_type = crate::openapi::shims::Limit)]
    limit: Limit<1000, 100>,

    #[serde(default)]
    #[param(value_type = crate::openapi::shims::Offset)]
    offset: Offset,
}

/// Returns the latest records.
#[tracing::instrument(skip(cx))]
#[utoipa::path(
    get,
    path = "/records",
    tag = "Records",
    params(GetRecordsQuery),
    responses(
        (status = 200, body = crate::openapi::shims::Paginated<Record>),
        (status = 400, description = "invalid query parameters"),
    ),
)]
async fn get_records(
    State(cx): State<Context>,
    Query(GetRecordsQuery {
        top,
        ranked,
        player,
        server,
        map,
        course,
        mode,
        has_teleports,
        max_rank,
        sort_by,
        sort_order,
        limit,
        offset,
    }): Query<GetRecordsQuery>,
) -> Result<Json<Paginated<Vec<Record>>>, ErrorResponse> {
    let player_ids = match player {
        None => Vec::new(),
        Some(PlayerIdentifier::Id(id)) => vec![id],
        Some(PlayerIdentifier::Name(ref name)) => {
            match cs2kz::players::get_ids_by_name(&cx, name, 10).await {
                Ok(ids) if ids.is_empty() => {
                    return Ok(Json(Paginated::new(0, Vec::new())));
                },
                Ok(ids) => ids,
                Err(error) => return Err(ErrorResponse::internal_server_error(error)),
            }
        },
    };

    let server_id = match server {
        None => None,
        Some(ServerIdentifier::Id(id)) => Some(id),
        Some(ServerIdentifier::Name(ref name)) => {
            match cs2kz::servers::get_by_name(&cx, name).await {
                Ok(Some(server)) => Some(server.id),
                Ok(None) => return Ok(Json(Paginated::new(0, Vec::new()))),
                Err(error) => return Err(ErrorResponse::internal_server_error(error)),
            }
        },
    };

    let (map_id, map) = match map {
        None => (None, None),
        Some(MapIdentifier::Id(map_id)) => (Some(map_id), None),
        Some(MapIdentifier::Name(ref map_name)) => {
            match cs2kz::maps::get_by_name(&cx, map_name).try_next().await {
                Ok(Some(map)) => (Some(map.id), Some(map)),
                Ok(None) => return Ok(Json(Paginated::new(0, Vec::new()))),
                Err(error) => return Err(ErrorResponse::internal_server_error(error)),
            }
        },
    };

    let course_id = match course {
        None => None,
        Some(ref course) => match (map_id, map) {
            (_, Some(ref map)) => match map.find_course_by_name(course).map(|course| course.id) {
                Some(course_id) => Some(course_id),
                None => return Ok(Json(Paginated::new(0, Vec::new()))),
            },
            (Some(map_id), None) => match cs2kz::maps::get_by_id(&cx, map_id).await {
                Ok(Some(map)) => match map.find_course_by_name(course).map(|course| course.id) {
                    Some(course_id) => Some(course_id),
                    None => return Ok(Json(Paginated::new(0, Vec::new()))),
                },
                Ok(None) => return Ok(Json(Paginated::new(0, Vec::new()))),
                Err(error) => return Err(ErrorResponse::internal_server_error(error)),
            },
            (None, None) => match cs2kz::maps::get_course_id_by_name(&cx, None, course).await {
                Ok(Some(course_id)) => Some(course_id),
                Ok(None) => return Ok(Json(Paginated::new(0, Vec::new()))),
                Err(error) => return Err(ErrorResponse::internal_server_error(error)),
            },
        },
    };

    let params = cs2kz::records::GetRecordsParams {
        top,
        ranked,
        player_ids,
        server_id,
        map_id,
        course_id,
        mode,
        has_teleports,
        max_rank,
        sort_by,
        sort_order,
        limit,
        offset,
    };

    let records = cs2kz::records::get(&cx, params)
        .await
        .map_err(|err| ErrorResponse::internal_server_error(err))?
        .map_values(Into::into);

    Ok(Json(records))
}

/// Returns the record with the specified ID.
#[tracing::instrument(skip(cx))]
#[utoipa::path(
    get,
    path = "/records/{record_id}",
    tag = "Records",
    params(("record_id" = String, Path)),
    responses(
        (status = 200, body = Record),
        (status = 400, description = "invalid path parameters"),
        (status = 404,),
    ),
)]
async fn get_record(
    State(cx): State<Context>,
    Path(record_id): Path<RecordId>,
) -> Result<Json<Record>, ErrorResponse> {
    let record = cs2kz::records::get_by_id(&cx, record_id)
        .await
        .map_err(|err| ErrorResponse::internal_server_error(err))?
        .ok_or_else(ErrorResponse::not_found)?;

    Ok(Json(record.into()))
}

impl From<cs2kz::records::Record> for Record {
    fn from(record: cs2kz::records::Record) -> Self {
        Self {
            id: record.id,
            player: record.player.into(),
            server: record.server.into(),
            map: record.map.into(),
            course: record.course.into(),
            mode: record.mode,
            styles: record.styles,
            teleports: record.teleports,
            time: record.time,
            nub_rank: record.nub_rank,
            pro_rank: record.pro_rank,
            nub_points: record.nub_points,
            pro_points: record.pro_points,
            replay_available: record.replay_available,
        }
    }
}

#[tracing::instrument(skip(cx))]
async fn upload_replay(
    State(cx): State<Context>,
    Header(Authorization(bearer)): Header<Authorization<Bearer>>,
    Header(ContentLength(content_length)): Header<ContentLength>,
    Path(record_id): Path<RecordId>,
    body: Body,
) -> Result<Created<()>, ErrorResponse> {
    if content_length > (REPLAY_SIZE_LIMIT as u64) {
        return Err(ErrorResponse::failed_to_buffer_body());
    }

    let replay_storage_cfg = cx.config().replay_storage.as_ref().ok_or_else(|| {
        warn!("replay storage is not configured");
        ErrorResponse::service_unavailable()
    })?;

    let key = bearer.token().parse::<ReplayUploadKey>().map_err(|err| {
        debug!(%err, "failed to parse access key");
        ErrorResponse::unauthorized()
    })?;

    cs2kz::replays::claim_upload_key(&cx, key, async |claimed_record_id| {
        if claimed_record_id != record_id {
            return Err(ErrorResponse::unauthorized());
        }

        info!(replay.id = %record_id, "uploading replay");

        let body = http_body_util::Limited::new(body, REPLAY_SIZE_LIMIT);
        let stream = SyncStream::new(body.into_data_stream().map_ok(http_body::Frame::data));
        let body = http_body_util::StreamBody::new(stream);
        let body = aws_smithy_types::byte_stream::ByteStream::from_body_1_x(body);

        if let Err(error) = cx
            .s3_client()
            .put_object()
            .bucket(&replay_storage_cfg.bucket_name)
            .key(record_id.to_string())
            .content_length(content_length as i64)
            .body(body)
            .if_none_match("*")
            .send()
            .await
        {
            error!(error = &error as &dyn std::error::Error, replay.id = %record_id, "failed to upload replay");
            Err(ErrorResponse::internal_server_error(error))
        } else {
            info!(replay.id = %record_id, "uploaded replay");
            cs2kz::records::mark_replay_as_available(&cx, record_id)
                .await
                .map_err(|err| ErrorResponse::internal_server_error(err))?;

            Ok(Created(()))
        }
    })
    .await?
    .ok_or_else(|| ErrorResponse::unauthorized())
}
