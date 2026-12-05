use std::num::NonZero;
use std::{fmt, iter};

use futures_util::{Stream, TryStreamExt};
use sqlx::{FromRow as _, Row as _};
use uuid::Uuid;

use crate::Context;
use crate::database::{self, QueryBuilder, QueryBuilderExt as _};
use crate::events::{self, Event};
use crate::maps::courses::filters::{CourseFilterState, Tier};
use crate::maps::{CourseFilterId, CourseId, CourseInfo, MapId, MapInfo};
use crate::mode::Mode;
use crate::num::AsF64;
use crate::pagination::{Limit, Offset, Paginated};
use crate::players::{CalculateRatingError, PlayerId, PlayerInfo};
use crate::plugin::PluginVersionId;
use crate::points::calculator::{
    CalculatePointsError,
    Request as CalculatePointsRequest,
    Response as CalculatePointsResponse,
};
use crate::points::{self, DistributionParameters};
use crate::servers::{ServerId, ServerInfo};
use crate::styles::{ClientStyleInfo, Styles};
use crate::time::Seconds;

define_id_type! {
    /// A unique identifier for records.
    pub struct RecordId(Uuid);
}

impl RecordId {
    #[expect(clippy::new_without_default)]
    pub fn new() -> Self {
        Self(Uuid::now_v7())
    }

    pub(crate) fn from_uuid(uuid: Uuid) -> Self {
        Self(uuid)
    }
}

impl From<RecordId> for Uuid {
    fn from(RecordId(uuid): RecordId) -> Self {
        uuid
    }
}

crate::database::impl_traits!(RecordId as [u8] => {
    fn encode<'a>(self, out: &'a [u8]) {
        let bytes = self.0.as_bytes();
        out = &bytes[..];
    }

    fn decode<'a>(bytes: &'a [u8]) -> Result<Self, BoxError> {
        uuid::Bytes::try_from(bytes)
            .map(Uuid::from_bytes)
            .map(Self)
            .map_err(Into::into)
    }
});

#[derive(Debug, serde::Serialize)]
pub struct Record {
    pub id: RecordId,
    pub player: PlayerInfo,
    pub server: ServerInfo,
    pub map: MapInfo,
    pub course: CourseInfo,
    pub mode: Mode,
    pub styles: Styles,
    pub teleports: u32,
    pub time: Seconds,
    pub nub_rank: Option<u32>,
    pub nub_max_rank: Option<u32>,
    pub nub_points: Option<f64>,
    pub pro_rank: Option<u32>,
    pub pro_max_rank: Option<u32>,
    pub pro_points: Option<f64>,
    pub replay_available: bool,
}

#[derive(Debug, Clone, Copy)]
pub struct LeaderboardEntry {
    pub record_id: RecordId,
    pub player_id: PlayerId,
    pub teleports: u32,
    pub time: Seconds,
}

impl AsF64 for LeaderboardEntry {
    fn as_f64(&self) -> f64 {
        self.time.as_f64()
    }
}

#[derive(Debug)]
pub struct NewRecord {
    pub player_id: PlayerId,
    pub server_id: ServerId,
    pub filter_id: CourseFilterId,
    pub styles: Vec<ClientStyleInfo>,
    pub teleports: u32,
    pub time: Seconds,
    pub plugin_version_id: PluginVersionId,
}

#[derive(Debug, Default)]
pub struct GetRecordsParams {
    /// Only include PBs.
    pub top: bool,

    /// Only include records set on ranked filters.
    pub ranked: bool,

    /// Only include records set by these players.
    pub player_ids: Vec<PlayerId>,

    /// Only include records set on this server.
    pub server_id: Option<ServerId>,

    /// Only include records set on this map.
    pub map_id: Option<MapId>,

    /// Only include records set on this course.
    pub course_id: Option<CourseId>,

    /// Only include records set on this mode.
    pub mode: Option<Mode>,

    /// Restrict the results to records that (do not) have teleports.
    pub has_teleports: Option<bool>,

    /// The highest rank that any record should have.
    ///
    /// This can be used, for example, to query world records only (`max_rank=1`).
    pub max_rank: Option<NonZero<u32>>,

    /// Which value to sort the results by.
    pub sort_by: SortBy,

    /// Which direction to sort the results in.
    ///
    /// Defaults to 'descending' if `sort_by` is 'submission-date'.
    /// Defaults to 'ascending' if `sort_by` is 'time'.
    pub sort_order: Option<SortOrder>,

    pub limit: Limit<1000, 100>,
    pub offset: Offset,
}

#[derive(Debug, Default, Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SortBy {
    #[default]
    SubmissionDate,
    Time,
}

impl SortBy {
    fn sql(&self) -> &'static str {
        match self {
            Self::SubmissionDate => " r.id ",
            Self::Time => " r.time ",
        }
    }
}

#[derive(Debug, Clone, Copy, serde::Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SortOrder {
    Ascending,
    Descending,
}

impl SortOrder {
    fn from_sort_by(sort_by: SortBy) -> Self {
        match sort_by {
            SortBy::SubmissionDate => Self::Descending,
            SortBy::Time => Self::Ascending,
        }
    }

    fn sql(&self) -> &'static str {
        match self {
            Self::Ascending => " ASC ",
            Self::Descending => " DESC ",
        }
    }
}

#[derive(Debug)]
pub struct SubmittedRecord {
    pub record_id: RecordId,
    pub pb_data: Option<SubmittedPB>,
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct SubmittedPB {
    pub nub_rank: Option<u32>,
    pub nub_points: Option<f64>,
    pub nub_leaderboard_size: u32,
    pub pro_rank: Option<u32>,
    pub pro_points: Option<f64>,
    pub pro_leaderboard_size: u32,
}

#[derive(Debug, Display, Error, From)]
pub enum SubmitRecordError {
    #[display("{_0}")]
    #[from]
    CalculatePoints(CalculatePointsError),

    #[display("{_0}")]
    #[from]
    CalculateRating(CalculateRatingError),

    #[display("{_0}")]
    #[from(database::Error, sqlx::Error)]
    Database(database::Error),
}

#[derive(Debug, Display, Error, From)]
#[display("failed to get records: {_0}")]
#[from(forward)]
pub struct GetRecordsError(database::Error);

#[tracing::instrument(skip(cx), ret(level = "debug"), err(level = "debug"))]
pub async fn submit(
    cx: &Context,
    NewRecord {
        player_id,
        server_id,
        filter_id,
        styles,
        teleports,
        time,
        plugin_version_id,
    }: NewRecord,
) -> Result<SubmittedRecord, SubmitRecordError> {
    let record = cx
        .database_transaction(async |conn| -> Result<_, SubmitRecordError> {
            let record_id = RecordId::new();

            sqlx::query!(
                "INSERT INTO Records (
                   id,
                   player_id,
                   server_id,
                   filter_id,
                   styles,
                   teleports,
                   time,
                   plugin_version_id
                 )
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
                 record_id,
                player_id,
                server_id,
                filter_id,
                styles
                    .iter()
                    .map(|style_info| style_info.style)
                    .collect::<Styles>(),
                teleports,
                time,
                plugin_version_id,
            )
            .execute(&mut *conn)
            .await?;

            if !styles.is_empty() {
                return Ok(SubmittedRecord { record_id, pb_data: None });
            }

            let nub_pb_time = sqlx::query_scalar!(
                "SELECT
                  `time`
                 FROM BestNubRecords
                 WHERE filter_id = ?
                 AND player_id = ?",
                filter_id,
                player_id,
            )
            .fetch_optional(&mut *conn)
            .await?;

            let pro_pb_time = sqlx::query_scalar!(
                "SELECT
                   `time`
                 FROM BestProRecords
                 WHERE filter_id = ?
                 AND player_id = ?",
                filter_id,
                player_id,
            )
            .fetch_optional(&mut *conn)
            .await?;

            let nub_dist = sqlx::query_as!(
                DistributionParameters,
                "SELECT a, b, loc, scale, top_scale
                 FROM PointDistributionData
                 WHERE filter_id = ?
                 AND (NOT is_pro_leaderboard)",
                filter_id,
            )
            .fetch_optional(&mut *conn)
            .await?;

            let nub_tier = sqlx::query_scalar!(
                "SELECT nub_tier AS `tier: Tier`
                 FROM CourseFilters
                 WHERE id = ?",
                filter_id,
            )
            .fetch_one(&mut *conn)
            .await?;

            let (nub_leaderboard_size, nub_top_time) = sqlx::query!(
                "SELECT
                   COUNT(r.id) AS size,
                   MIN(r.time) AS top_time
                 FROM Records AS r
                 JOIN BestNubRecords AS NubRecords ON NubRecords.record_id = r.id
                 WHERE r.filter_id = ?
                 GROUP BY r.filter_id",
                filter_id,
            )
            .fetch_optional(&mut *conn)
            .await
            .map(|row| row.map_or((0, None), |row| (row.size as u64, row.top_time)))?;

            let top_time = |top_time: Option<f64>, pb_time: Option<f64>| match (top_time, pb_time) {
                // first completion
                (None, None) => time.as_f64(),

                // PB is either WR or slower, so ignore it
                (Some(top_time), None | Some(_)) => top_time.min(time.as_f64()),

                // if there is a PB, there's at least one completion, so there should be a WR
                (None, Some(_)) => unreachable!(),
            };

            let nub_data = points::calculator::LeaderboardData {
                dist_params: nub_dist,
                tier: nub_tier,
                leaderboard_size: nub_leaderboard_size,
                top_time: top_time(nub_top_time, nub_pb_time),
            };

            let pro_data = if teleports == 0 {
                let pro_dist = sqlx::query_as!(
                    DistributionParameters,
                    "SELECT a, b, loc, scale, top_scale
                     FROM PointDistributionData
                     WHERE filter_id = ?
                     AND is_pro_leaderboard",
                    filter_id,
                )
                .fetch_optional(&mut *conn)
                .await?;

                let pro_tier = sqlx::query_scalar!(
                    "SELECT pro_tier AS `tier: Tier`
                     FROM CourseFilters
                     WHERE id = ?",
                    filter_id,
                )
                .fetch_one(&mut *conn)
                .await?;

                let (pro_leaderboard_size, pro_top_time) = sqlx::query!(
                    "SELECT
                       COUNT(r.id) AS size,
                       MIN(r.time) AS top_time
                     FROM Records AS r
                     JOIN BestProRecords AS ProRecords ON ProRecords.record_id = r.id
                     WHERE r.filter_id = ?
                     GROUP BY r.filter_id",
                    filter_id,
                )
                .fetch_optional(&mut *conn)
                .await
                .map(|row| {
                    row.map_or((0, None), |row| (row.size as u64, row.top_time))
                })?;

                Some(points::calculator::LeaderboardData {
                    dist_params: pro_dist,
                    tier: pro_tier,
                    leaderboard_size: pro_leaderboard_size + u64::from(pro_pb_time.is_none()),
                    top_time: top_time(pro_top_time, pro_pb_time),
                })
            } else {
                None
            };

            let points = if nub_leaderboard_size > points::SMALL_LEADERBOARD_THRESHOLD
                && nub_data.dist_params.is_some()
                && let Some(calc) = cx.points_calculator()
            {
                let request = CalculatePointsRequest {
                    time: time.as_f64(),
                    nub_data,
                    pro_data: pro_data.clone().filter(|data| data.dist_params.is_some()),
                };

                let mut response = calc.calculate(request.clone()).await?;

                if let Some(ref pro_data) = pro_data && request.pro_data.is_none() {
                    response.pro_fraction = Some(points::for_small_leaderboard(
                        pro_data.tier,
                        pro_data.top_time,
                        time.as_f64(),
                    ));
                }

                response
            } else {
                let nub_fraction =
                    points::for_small_leaderboard(nub_data.tier, nub_data.top_time, time.as_f64());

                let pro_fraction = pro_data.clone().map(|pro_data| {
                    points::for_small_leaderboard(pro_data.tier, pro_data.top_time, time.as_f64())
                });

                CalculatePointsResponse { nub_fraction, pro_fraction }
            };

            let is_nub_pb = nub_pb_time.is_none_or(|nub_pb_time| nub_pb_time > time.as_f64());

            if is_nub_pb {
                sqlx::query!(
                    "INSERT INTO BestNubRecords (
                       filter_id,
                       player_id,
                       record_id,
                       points,
                       time
                     )
                     VALUES (?, ?, ?, ?, ?)
                     ON DUPLICATE KEY
                     UPDATE record_id = VALUES(record_id),
                            points = VALUES(points),
                            time = VALUES(time)",
                    filter_id,
                    player_id,
                    record_id,
                    points.nub_fraction,
                    time.as_f64(),
                )
                .execute(&mut *conn)
                .await
                .inspect_err(|err| {
                    tracing::debug!(%filter_id, %player_id, dist_points = points.nub_fraction, %err);
                })?;
            }

            let is_pro_pb =  teleports == 0 && pro_pb_time.is_none_or(|pro_pb_time| pro_pb_time > time.as_f64());

            if is_pro_pb {
                sqlx::query!(
                    "INSERT INTO BestProRecords (
                       filter_id,
                       player_id,
                       record_id,
                       points,
                       time
                     )
                     VALUES (?, ?, ?, ?, ?)
                     ON DUPLICATE KEY
                     UPDATE record_id = VALUES(record_id),
                            points = VALUES(points),
                            time = VALUES(time)",
                    filter_id,
                    player_id,
                    record_id,
                    points.pro_fraction.unwrap_or_else(|| {
                        tracing::warn!("no pro points for pro run?");
                        points.nub_fraction
                    }),
                    time.as_f64(),
                )
                .execute(&mut *conn)
                .await
                .inspect_err(|err| {
                    tracing::debug!(%filter_id, %player_id, dist_points = points.pro_fraction, %err);
                })?;
            }

            let ranks = self::macros::select_ranks_after_submit!(filter_id, player_id)
                .fetch_one(&mut *conn)
                .await?;

            let nub_rank = ranks.nub_rank.map(|rank| rank as u32);
            let nub_leaderboard_size = ranks.nub_leaderboard_size.map_or(0, |size| size as u32);
            let pro_rank = ranks.pro_rank.map(|rank| rank as u32);
            let pro_leaderboard_size = ranks.pro_leaderboard_size.map_or(0, |size| size as u32);

	    let record = SubmittedRecord {
                record_id,
                pb_data: Some(SubmittedPB {
                    nub_rank,
                    nub_points: nub_rank.map(|rank| {
                        points::complete(nub_tier, false, rank - 1, points.nub_fraction)
                    }),
                    nub_leaderboard_size,
                    pro_rank: pro_rank.filter(|_| teleports == 0),
                    pro_points: pro_rank
                        .zip(pro_data.as_ref())
                        .zip(points.pro_fraction)
                        .map(|((rank, data), dist_points)| {
                        points::complete(data.tier, true, rank - 1, dist_points)
                    }),
                    pro_leaderboard_size,
                }),
            };

            Ok(record)
        })
        .await?;

    #[expect(clippy::collapsible_if)]
    if let Some(ref pb_data) = record.pb_data
        && (pb_data.nub_rank.is_some() || pb_data.pro_rank.is_some())
    {
        if let Err(err) = sqlx::query!(
            "INSERT INTO FiltersToRecalculate (filter_id, priority)
             VALUES (?, 1)
             ON DUPLICATE KEY UPDATE priority = priority + 1",
            filter_id,
        )
        .execute(cx.database().as_ref())
        .await
        {
            tracing::warn!(%err, record.id = %record.record_id, "failed to update FiltersToRecalculate");
        }
    }

    cx.points_daemon().notify_record_submitted();

    events::dispatch(Event::NewRecord {
        player_id,
        server_id,
        filter_id,
        styles,
        teleports,
        time,
        plugin_version_id,
        pb_data: record.pb_data,
    });

    Ok(record)
}

#[tracing::instrument(skip(cx), ret(level = "debug"), err(level = "debug"))]
pub async fn get(
    cx: &Context,
    params: GetRecordsParams,
) -> Result<Paginated<Vec<Record>>, GetRecordsError> {
    let pb_joins = " LEFT JOIN BestNubRecords AS bnr ON bnr.record_id = r.id
                     LEFT JOIN BestProRecords AS bpr ON bpr.record_id = r.id ";

    let filter_joins = " JOIN CourseFilters AS cf ON cf.id = r.filter_id
                         JOIN Courses AS c ON c.id = cf.course_id
                         JOIN Maps AS m ON m.id = c.map_id ";

    let total = {
        let mut query = QueryBuilder::new("SELECT COUNT(*) AS total FROM ");

        if params.top || params.max_rank.is_some() {
            query.push("(");

            match (params.top, params.max_rank) {
                (true, None) => {
                    let table = match params.has_teleports {
                        None | Some(true) => RankTable::BestNubRecords,
                        Some(false) => RankTable::BestProRecords,
                    };
                    select_best_record_ids(
                        &mut query,
                        table,
                        SelectBestRecordIdsMode::Single,
                        &params,
                    );
                },

                (true, Some(_max_rank)) => {
                    let table = match params.has_teleports {
                        None | Some(true) => RankTable::BestNubRecords,
                        Some(false) => RankTable::BestProRecords,
                    };

                    select_best_record_ids(
                        &mut query,
                        table,
                        SelectBestRecordIdsMode::Single,
                        &params,
                    );
                    query.push(" UNION ");
                    select_best_record_ids(
                        &mut query,
                        table.inverted(),
                        SelectBestRecordIdsMode::Both,
                        &params,
                    );
                },

                (false, _) => {
                    select_best_record_ids(
                        &mut query,
                        RankTable::BestNubRecords,
                        SelectBestRecordIdsMode::Single,
                        &params,
                    );
                    query.push(" UNION ");
                    select_best_record_ids(
                        &mut query,
                        RankTable::BestProRecords,
                        SelectBestRecordIdsMode::Single,
                        &params,
                    );
                },
            }

            query.push(") AS pbs");
        } else {
            query.push("Records AS r ");
            query.push(filter_joins);
            filter_records(&mut query, &params, "r.player_id", RankTable::all());
        }

        query
            .build_query_scalar::<i64>()
            .fetch_one(cx.database().as_ref())
            .await?
            .try_into()
            .expect("`COUNT(…)` should not return a negative value")
    };

    let sort_column = params.sort_by.sql();
    let sort_order = params
        .sort_order
        .unwrap_or_else(|| SortOrder::from_sort_by(params.sort_by))
        .sql();

    let mut query = QueryBuilder::new(format! { "
      SELECT
         r.id AS id,
         p.id AS player_id,
         p.name AS player_name,
         s.id AS server_id,
         s.name AS server_name,
         m.id AS map_id,
         m.name AS map_name,
         c.id AS course_id,
         c.name AS course_name,
         cf.mode AS mode,
         cf.nub_tier AS nub_tier,
         cf.pro_tier AS pro_tier,
         cf.state AS filter_state,
         r.styles AS styles,
         r.teleports,
         r.time AS time,
         {nub_rank} AS nub_rank,
         (SELECT COUNT(*) FROM BestNubRecords WHERE filter_id = r.filter_id) AS nub_max_rank,
         bnr.points AS nub_points,
         {pro_rank} AS pro_rank,
         (SELECT COUNT(*) FROM BestProRecords WHERE filter_id = r.filter_id) AS pro_max_rank,
         bpr.points AS pro_points,
         r.replay_available
       FROM (SELECT
    ", nub_rank = rank_of("bnr", "BestNubRecords"), pro_rank = rank_of("bpr", "BestProRecords") });

    if let Some(_max_rank) = params.max_rank {
        query.push(" r.id, r.time FROM (");

        if params.top {
            let table = match params.has_teleports {
                None | Some(true) => RankTable::BestNubRecords,
                Some(false) => RankTable::BestProRecords,
            };

            select_best_record_ids(&mut query, table, SelectBestRecordIdsMode::Single, &params);
            query.push(" UNION ");
            select_best_record_ids(
                &mut query,
                table.inverted(),
                SelectBestRecordIdsMode::Both,
                &params,
            );
        } else {
            let table = RankTable::BestNubRecords;
            let mode = SelectBestRecordIdsMode::Single;

            select_best_record_ids(&mut query, table, mode, &params);
            query.push(" UNION ");
            select_best_record_ids(&mut query, table.inverted(), mode, &params);
        }

        query.push(") AS candidates JOIN Records AS r ON r.id = candidates.record_id ");
    } else {
        if params.map_id.is_none() && params.course_id.is_none() {
            query.push(" STRAIGHT_JOIN ");
        }

        query.push(" r.id, r.time FROM Records AS r ");
        query.push(pb_joins);
        query.push(filter_joins);
        filter_records(&mut query, &params, "r.player_id", RankTable::all());
    }

    query
        .push(" ORDER BY ")
        .push(sort_column)
        .push(sort_order)
        .push(", r.id ASC ")
        .push(" LIMIT ")
        .push_bind(params.limit.value())
        .push(" OFFSET ")
        .push_bind(params.offset.value());

    query.push(") AS page JOIN Records AS r ON r.id = page.id ");
    query.push(pb_joins);
    query.push(
        " JOIN Players AS p ON p.id = r.player_id
          JOIN Servers AS s ON s.id = r.server_id ",
    );
    query.push(filter_joins);
    query
        .push(" ORDER BY page.")
        .push(sort_column.trim().trim_start_matches("r."))
        .push(sort_order)
        .push(", page.id ASC ");

    let records = query
        .build()
        .fetch(cx.database().as_ref())
        .map_err(GetRecordsError::from)
        .and_then(async move |row| {
            let mut record = Record::from_row(&row)?;
            let nub_tier = row.try_get::<Tier, _>("nub_tier")?;
            let pro_tier = row.try_get::<Tier, _>("pro_tier")?;

            record.nub_points = record.nub_rank.map(|nub_rank| {
                points::complete(
                    nub_tier,
                    false,
                    nub_rank - 1,
                    record.nub_points.unwrap_or_default(),
                )
            });

            record.pro_points = record.pro_rank.map(|pro_rank| {
                points::complete(
                    pro_tier,
                    true,
                    pro_rank - 1,
                    record.pro_points.unwrap_or_default(),
                )
            });

            Ok(record)
        })
        .try_collect()
        .await?;

    Ok(Paginated::new(total, records))
}

#[tracing::instrument(skip(cx))]
pub fn get_player_records(
    cx: &Context,
    player_id: PlayerId,
    map_id: MapId,
) -> impl Stream<Item = Result<Record, GetRecordsError>> {
    self::macros::select!(
        "WHERE m.id = ?", map_id;
        "WHERE p.id = ? AND (NubLeaderboard.rank >= 1 OR ProLeaderboard.rank >= 1)", player_id;
    )
    .fetch(cx.database().as_ref())
    .map_ok(move |row| {
        let mut record = self::macros::parse_row!(row);

        record.nub_points = record.nub_rank.map(|nub_rank| {
            points::complete(
                row.nub_tier,
                false,
                nub_rank - 1,
                record.nub_points.unwrap_or_default(),
            )
        });

        record.pro_points = record.pro_rank.map(|pro_rank| {
            points::complete(
                row.pro_tier,
                true,
                pro_rank - 1,
                record.pro_points.unwrap_or_default(),
            )
        });

        record
    })
    .map_err(GetRecordsError::from)
}

#[tracing::instrument(skip(cx))]
pub fn get_nub_leaderboard(
    cx: &Context,
    filter_id: CourseFilterId,
) -> impl Stream<Item = Result<LeaderboardEntry, GetRecordsError>> {
    sqlx::query_as!(
        LeaderboardEntry,
        "SELECT
           r.id AS `record_id: RecordId`,
           r.player_id AS `player_id: PlayerId`,
           r.teleports,
           r.time AS `time: Seconds`
         FROM Records AS r
         JOIN BestNubRecords AS NubRecords ON NubRecords.record_id = r.id
         WHERE r.filter_id = ?
         ORDER BY r.time ASC, r.id ASC",
        filter_id,
    )
    .fetch(cx.database().as_ref())
    .map_err(GetRecordsError::from)
}

#[tracing::instrument(skip(cx))]
pub fn get_pro_leaderboard(
    cx: &Context,
    filter_id: CourseFilterId,
) -> impl Stream<Item = Result<LeaderboardEntry, GetRecordsError>> {
    sqlx::query_as!(
        LeaderboardEntry,
        "SELECT
           r.id AS `record_id: RecordId`,
           r.player_id AS `player_id: PlayerId`,
           r.teleports,
           r.time AS `time: Seconds`
         FROM Records AS r
         JOIN BestProRecords AS ProRecords ON ProRecords.record_id = r.id
         WHERE r.filter_id = ?
         ORDER BY r.time ASC, r.id ASC",
        filter_id,
    )
    .fetch(cx.database().as_ref())
    .map_err(GetRecordsError::from)
}

#[tracing::instrument(skip(cx), err(level = "debug"))]
pub async fn get_by_id(
    cx: &Context,
    record_id: RecordId,
) -> Result<Option<Record>, GetRecordsError> {
    self::macros::select!("WHERE r.id = ?", record_id; "WHERE r.id = ?", record_id;)
        .fetch_optional(cx.database().as_ref())
        .await
        .map(|maybe_row| {
            maybe_row.map(|row| {
                let mut record = self::macros::parse_row!(row);

                record.nub_points = record.nub_rank.map(|nub_rank| {
                    points::complete(
                        row.nub_tier,
                        false,
                        nub_rank - 1,
                        record.nub_points.unwrap_or_default(),
                    )
                });

                record.pro_points = record.pro_rank.map(|pro_rank| {
                    points::complete(
                        row.pro_tier,
                        true,
                        pro_rank - 1,
                        record.pro_points.unwrap_or_default(),
                    )
                });

                record
            })
        })
        .map_err(GetRecordsError::from)
}

#[tracing::instrument(skip(cx), ret(level = "debug"), err(level = "debug"))]
pub async fn count_by_filter(
    cx: &Context,
    filter_id: CourseFilterId,
) -> Result<u64, GetRecordsError> {
    database::count!(cx.database().as_ref(), "Records WHERE filter_id = ?", filter_id)
        .await
        .map_err(GetRecordsError::from)
}

#[tracing::instrument(skip(cx), err(level = "debug"))]
pub async fn delete(
    cx: &Context,
    filter_id: Option<CourseFilterId>,
    starting_at: Option<RecordId>,
    count: usize,
) -> database::Result<u64> {
    sqlx::query!(
        "DELETE FROM Records
         WHERE filter_id = COALESCE(?, filter_id)
         AND id >= COALESCE(?, 1)
         LIMIT ?",
        filter_id,
        starting_at,
        count as u64,
    )
    .execute(cx.database().as_ref())
    .await
    .map(|result| result.rows_affected())
    .map_err(database::Error::from)
}

#[tracing::instrument(skip(cx), err(level = "debug"))]
pub async fn mark_replay_as_available(cx: &Context, id: RecordId) -> database::Result<()> {
    sqlx::query!("UPDATE Records SET replay_available = true WHERE id = ?", id)
        .execute(cx.database().as_ref())
        .await
        .map(drop)
        .map_err(database::Error::from)
}

#[tracing::instrument(skip(cx), err(level = "debug"))]
pub async fn mark_replays_as_unavailable(cx: &Context, ids: &[RecordId]) -> database::Result<()> {
    let mut query = QueryBuilder::new("UPDATE Records SET replay_available = false WHERE id IN");
    query.push_tuples(ids, |mut query, &id| _ = query.push_bind(id));
    query
        .build()
        .persistent(false)
        .execute(cx.database().as_ref())
        .await
        .map(drop)
        .map_err(database::Error::from)
}

#[derive(Debug, Display, Clone, Copy)]
enum RankTable {
    BestNubRecords,
    BestProRecords,
}

impl RankTable {
    fn all() -> impl Iterator<Item = Self> {
        [
            RankTable::BestNubRecords,
            RankTable::BestProRecords,
        ]
        .into_iter()
    }

    fn inverted(self) -> Self {
        match self {
            Self::BestNubRecords => Self::BestProRecords,
            Self::BestProRecords => Self::BestNubRecords,
        }
    }

    fn to_alias(self) -> &'static str {
        match self {
            Self::BestNubRecords => "bnr",
            Self::BestProRecords => "bpr",
        }
    }
}

fn filter_records(
    query: &mut QueryBuilder<'_>,
    params: &GetRecordsParams,
    player_id_ref: impl fmt::Display,
    rank_tables: impl IntoIterator<Item = RankTable>,
) {
    query.with_filter(|mut query| {
        query.filter(" m.state != -1 ");

        if !params.player_ids.is_empty() {
            query.filter(format_args!("{player_id_ref} IN "));
            query.push_tuples(&params.player_ids, |mut query, &player_id| {
                query.push_bind(player_id);
            });
        }

        if let Some(server_id) = params.server_id {
            query.filter("r.server_id = ");
            query.push_bind(server_id);
        }

        if let Some(map_id) = params.map_id {
            query.filter("m.id = ");
            query.push_bind(map_id);
        }

        if let Some(course_id) = params.course_id {
            query.filter("c.id = ");
            query.push_bind(course_id);
        }

        if let Some(mode) = params.mode {
            query.filter("cf.mode = ");
            query.push_bind(mode);
        }

        if params.ranked {
            query.filter("cf.state = ");
            query.push_bind(CourseFilterState::Ranked);
        }

        if let Some(has_teleports) = params.has_teleports {
            query.filter(if has_teleports {
                "r.teleports > 0"
            } else {
                "r.teleports = 0"
            });
        }

        if let Some(max_rank) = params.max_rank {
            query.filter("(");

            for (idx, rank_table) in rank_tables.into_iter().enumerate() {
                if idx > 0 {
                    query.push(" OR ");
                }

                query.push(within_top(rank_table.to_alias(), max_rank.get(), rank_table));
            }

            query.push(")");
        }

        if params.top {
            query.filter(match params.has_teleports {
                None | Some(true) => "bnr.record_id IS NOT NULL",
                Some(false) => "bpr.record_id IS NOT NULL",
            });
        }
    });
}

#[derive(Debug, Clone, Copy)]
enum SelectBestRecordIdsMode {
    Single,
    Both,
}

fn select_best_record_ids<'args>(
    query: &mut QueryBuilder<'args>,
    table: RankTable,
    mode: SelectBestRecordIdsMode,
    params: &'args GetRecordsParams,
) {
    let alias = table.to_alias();

    query.push(format_args!("SELECT {alias}.record_id FROM {table} AS {alias}"));

    if matches!(mode, SelectBestRecordIdsMode::Both) {
        let other_table = table.inverted();
        let other_alias = other_table.to_alias();

        query.push(format_args! { "
          JOIN {other_table} AS {other_alias}
          ON {other_alias}.record_id = {alias}.record_id
        " });
    }

    // Applying these filters requires columns from the `Records` table, not just
    // `Best{Nub,Pro}Records`
    let need_records_table_join = params.server_id.is_some() || params.has_teleports.is_some();

    if need_records_table_join {
        query.push(format_args!(" JOIN Records AS r ON r.id = {alias}.record_id "));
    }

    query.push(format_args! { "
      JOIN CourseFilters AS cf ON cf.id = {alias}.filter_id
      JOIN Courses AS c ON c.id = cf.course_id
      JOIN Maps AS m ON m.id = c.map_id
    " });

    filter_records(query, params, format_args!("{alias}.player_id"), iter::once(table))
}

/// Produces a SQL expression that computes the rank of the given `subject` row in the table
/// `table`.
fn rank_of(subject: impl fmt::Display, table: impl fmt::Display) -> impl fmt::Display {
    fmt::from_fn(move |f| {
        write! { f, "
          IF(
            {subject}.record_id IS NULL,
            NULL,
            (
              SELECT COUNT(*) + 1
              FROM {table} AS ahead
              WHERE ahead.filter_id = {subject}.filter_id
              AND (
                ahead.time < {subject}.time
                OR (
                  ahead.time = {subject}.time
                  AND ahead.record_id < {subject}.record_id
                )
              )
            )
          )
        " }
    })
}

/// Produces a SQL expression that evaluates to `TRUE` if the given `subject` row is at or below
/// (better than) the given `max_rank` in the table `table`.
fn within_top(
    subject: impl fmt::Display,
    max_rank: u32,
    table: impl fmt::Display,
) -> impl fmt::Display {
    fmt::from_fn(move |f| {
        let nth = |column| {
            let subject = &subject;
            let table = &table;
            fmt::from_fn(move |f| {
                write! { f, "
              (SELECT nth.{column} FROM {table} AS nth
               WHERE nth.filter_id = {subject}.filter_id
               ORDER BY nth.time ASC, nth.record_id ASC
               LIMIT 1 OFFSET {max_rank_minus_one})
            ", max_rank_minus_one = max_rank - 1 }
            })
        };

        write! { f, "
          (
            {subject}.record_id IS NOT NULL
            AND (
              {nth_time} IS NULL
              OR {subject}.time < {nth_time}
              OR (
                {subject}.time = {nth_time}
                AND {subject}.record_id <= {nth_record_id}
              )
            )
          )
        ", nth_time = nth("time"), nth_record_id = nth("record_id") }
    })
}

impl<'r> sqlx::FromRow<'r, database::Row> for Record {
    fn from_row(row: &'r database::Row) -> sqlx::Result<Self> {
        let teleports = row.try_get("teleports")?;

        Ok(Self {
            id: row.try_get("id")?,
            player: PlayerInfo {
                id: row.try_get("player_id")?,
                name: row.try_get("player_name")?,
            },
            server: ServerInfo {
                id: row.try_get("server_id")?,
                name: row.try_get("server_name")?,
            },
            map: MapInfo {
                id: row.try_get("map_id")?,
                name: row.try_get("map_name")?,
            },
            course: CourseInfo {
                id: row.try_get("course_id")?,
                name: row.try_get("course_name")?,
                nub_tier: row.try_get("nub_tier")?,
                pro_tier: row.try_get("pro_tier")?,
                state: row.try_get("filter_state")?,
            },
            mode: row.try_get("mode")?,
            styles: row.try_get("styles")?,
            teleports,
            time: row.try_get("time")?,
            nub_rank: match row.try_get::<Option<i64>, _>("nub_rank") {
                Ok(None) => None,
                Ok(Some(rank)) => {
                    Some(rank.try_into().map_err(|err| sqlx::Error::ColumnDecode {
                        index: String::from("nub_rank"),
                        source: Box::new(err),
                    })?)
                },
                Err(error) => return Err(error),
            },
            nub_max_rank: match row.try_get::<Option<i64>, _>("nub_max_rank") {
                Ok(None) => None,
                Ok(Some(rank)) => {
                    Some(rank.try_into().map_err(|err| sqlx::Error::ColumnDecode {
                        index: String::from("nub_max_rank"),
                        source: Box::new(err),
                    })?)
                },
                Err(error) => return Err(error),
            },
            nub_points: row.try_get("nub_points")?,
            pro_rank: match row.try_get::<Option<i64>, _>("pro_rank") {
                Ok(None) => None,
                Ok(Some(rank)) => {
                    Some(rank.try_into().map_err(|err| sqlx::Error::ColumnDecode {
                        index: String::from("pro_rank"),
                        source: Box::new(err),
                    })?)
                },
                Err(error) => return Err(error),
            },
            pro_max_rank: match row.try_get::<Option<i64>, _>("pro_max_rank") {
                Ok(None) => None,
                Ok(Some(rank)) => {
                    Some(rank.try_into().map_err(|err| sqlx::Error::ColumnDecode {
                        index: String::from("pro_max_rank"),
                        source: Box::new(err),
                    })?)
                },
                Err(error) => return Err(error),
            },
            pro_points: row.try_get("pro_points")?,
            replay_available: row.try_get("replay_available")?,
        })
    }
}

mod macros {
    macro_rules! select {
        ( $inner:literal $(, $inner_args:expr)*; $( $outer:literal $(, $outer_args:expr)*; )?) => {
            sqlx::query!(
                "WITH NubLeaderboard AS (
                   SELECT
                     r.id AS record_id,
                     r.filter_id,
                     NubRecords.points,
                     RANK() OVER (
                       PARTITION BY r.filter_id
                       ORDER BY
                         r.time ASC,
                         r.id ASC
                     ) AS rank
                   FROM Records AS r
                   JOIN BestNubRecords AS NubRecords ON NubRecords.record_id = r.id
                   JOIN Players AS p ON p.id = r.player_id
                   JOIN Servers AS s ON s.id = r.server_id
                   JOIN CourseFilters AS cf ON cf.id = r.filter_id
                   JOIN Courses AS c ON c.id = cf.course_id
                   JOIN Maps AS m ON m.id = c.map_id "
                + $inner
                + "),"
                + "ProLeaderboard AS (
                   SELECT
                     r.id AS record_id,
                     r.filter_id,
                     ProRecords.points,
                     RANK() OVER (
                       PARTITION BY r.filter_id
                       ORDER BY
                         r.time ASC,
                         r.id ASC
                     ) AS rank
                   FROM Records AS r
                   JOIN BestProRecords AS ProRecords ON ProRecords.record_id = r.id
                   JOIN Players AS p ON p.id = r.player_id
                   JOIN Servers AS s ON s.id = r.server_id
                   JOIN CourseFilters AS cf ON cf.id = r.filter_id
                   JOIN Courses AS c ON c.id = cf.course_id
                   JOIN Maps AS m ON m.id = c.map_id "
                + $inner
                + "),
                   NubMaxRanks AS (
                     SELECT
                       filter_id,
                       MAX(rank) max_rank
                     FROM NubLeaderboard
                     GROUP BY filter_id
                   ),
                   ProMaxRanks AS (
                     SELECT
                       filter_id,
                       MAX(rank) max_rank
                     FROM ProLeaderboard
                     GROUP BY filter_id
                   )
                   SELECT
                     r.id AS `id: RecordId`,
                     p.id AS `player_id: PlayerId`,
                     p.name AS player_name,
                     s.id AS `server_id: ServerId`,
                     s.name AS server_name,
                     m.id AS `map_id: MapId`,
                     m.name AS map_name,
                     c.id AS `course_id: CourseId`,
                     c.name AS course_name,
                     cf.mode AS `mode: Mode`,
                     cf.nub_tier AS `nub_tier: Tier`,
                     cf.pro_tier AS `pro_tier: Tier`,
                     cf.state AS `filter_state: CourseFilterState`,
                     r.styles AS `styles: Styles`,
                     r.teleports,
                     r.time AS `time: Seconds`,
                     NubLeaderboard.rank AS nub_rank,
                     NubMaxRanks.max_rank AS `nub_max_rank: u32`,
                     NubLeaderboard.points AS nub_points,
                     ProLeaderboard.rank AS pro_rank,
                     ProMaxRanks.max_rank AS `pro_max_rank: u32`,
                     ProLeaderboard.points AS pro_points,
                     r.replay_available AS `replay_available: bool`
                   FROM Records AS r
                   LEFT JOIN NubLeaderboard ON NubLeaderboard.record_id = r.id
                   LEFT JOIN ProLeaderboard ON ProLeaderboard.record_id = r.id
                   LEFT JOIN NubMaxRanks ON NubMaxRanks.filter_id = r.filter_id
                   LEFT JOIN ProMaxRanks ON ProMaxRanks.filter_id = r.filter_id
                   JOIN Players AS p ON p.id = r.player_id
                   JOIN Servers AS s ON s.id = r.server_id
                   JOIN CourseFilters AS cf ON cf.id = r.filter_id
                   JOIN Courses AS c ON c.id = cf.course_id
                   JOIN Maps AS m ON m.id = c.map_id "
                $( + $outer )?,
                $($inner_args,)*
                $($inner_args,)*
                $( $($outer_args,)* )?
            )
        };
    }

    macro_rules! select_ranks_after_submit {
        ($filter_id:expr, $player_id:expr $(,)?) => {
            sqlx::query!(
                "WITH NubRecords AS (
                   SELECT
                     r.id AS record_id,
                     r.player_id,
                     cf.nub_tier AS tier,
                     BestNubRecords.points,
                     RANK() OVER (
                       PARTITION BY r.filter_id
                       ORDER BY
                         r.time ASC,
                         r.id ASC
                     ) AS rank
                   FROM Records AS r
                   JOIN BestNubRecords ON BestNubRecords.record_id = r.id
                   JOIN CourseFilters AS cf ON cf.id = r.filter_id
                   WHERE cf.id = ?
                 ),
                 ProRecords AS (
                   SELECT
                     r.id AS record_id,
                     r.player_id,
                     cf.pro_tier AS tier,
                     BestProRecords.points,
                     RANK() OVER (
                       PARTITION BY r.filter_id
                       ORDER BY
                         r.time ASC,
                         r.id ASC
                     ) AS rank
                   FROM Records AS r
                   JOIN BestProRecords ON BestProRecords.record_id = r.id
                   JOIN CourseFilters AS cf ON cf.id = r.filter_id
                   WHERE cf.id = ?
                 )
                 SELECT
                   (SELECT COUNT(*) FROM BestNubRecords WHERE filter_id = ?) AS nub_leaderboard_size,
                   (SELECT COUNT(*) FROM BestProRecords WHERE filter_id = ?) AS pro_leaderboard_size,
                   NubRecords.rank AS nub_rank,
                   ProRecords.rank AS pro_rank
                 FROM Players AS p
                 LEFT JOIN NubRecords ON NubRecords.player_id = p.id
                 LEFT JOIN ProRecords ON ProRecords.player_id = p.id
                 WHERE p.id = ?",
                $filter_id,
                $filter_id,
                $filter_id,
                $filter_id,
                $player_id,
            )
        };
    }

    macro_rules! parse_row {
        ($row:expr) => {
            Record {
                id: $row.id,
                player: PlayerInfo { id: $row.player_id, name: $row.player_name },
                server: ServerInfo { id: $row.server_id, name: $row.server_name },
                map: MapInfo { id: $row.map_id, name: $row.map_name },
                course: CourseInfo {
                    id: $row.course_id,
                    name: $row.course_name,
                    nub_tier: $row.nub_tier,
                    pro_tier: $row.pro_tier,
                    state: $row.filter_state,
                },
                mode: $row.mode,
                styles: $row.styles,
                teleports: $row.teleports,
                time: $row.time,
                nub_rank: $row
                    .nub_rank
                    .map(|rank| rank.try_into().expect("rank should fit into u32")),
                nub_max_rank: $row
                    .nub_max_rank
                    .map(|rank| rank.try_into().expect("rank should fit into u32"))
                    .unwrap_or_default(),
                nub_points: $row.nub_points,
                pro_rank: $row
                    .pro_rank
                    .map(|rank| rank.try_into().expect("rank should fit into u32")),
                pro_max_rank: $row
                    .pro_max_rank
                    .map(|rank| rank.try_into().expect("rank should fit into u32"))
                    .unwrap_or_default(),
                pro_points: $row.pro_points,
                replay_available: $row.replay_available,
            }
        };
    }

    pub(super) use parse_row;
    pub(super) use select;
    pub(super) use select_ranks_after_submit;
}
