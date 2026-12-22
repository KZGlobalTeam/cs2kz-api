use std::io;
use std::net::Ipv4Addr;

use cs2kz::checksum::Checksum;
use cs2kz::maps::{CourseFilterId, CourseInfo, Map, MapId, MapInfo};
use cs2kz::mode::Mode;
use cs2kz::pagination::{Limit, Offset};
use cs2kz::players::{PlayerId, PlayerInfoWithIsBanned, Preferences as PlayerPreferences};
use cs2kz::records::{Record, RecordId, SubmittedPB};
use cs2kz::replays::ReplayUploadKey;
use cs2kz::styles::{ClientStyleInfo, Styles};
use cs2kz::time::Seconds;
use uuid::Uuid;

use crate::maps::{CourseIdentifier, MapIdentifier};
use crate::players::PlayerIdentifier;

pub(in crate::ws) type OutgoingMessage = Message<OutgoingMessageData>;
pub(in crate::ws) type IncomingMessage = Message<IncomingMessageData>;

#[derive(Debug, Display, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub(in crate::ws) struct Id(IdRepr);

#[derive(Debug, Display, Clone, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(untagged)]
enum IdRepr {
    Uuid(Uuid),
    Other(String),
}

#[derive(Debug, serde::Serialize, serde::Deserialize)]
pub(in crate::ws) struct Message<Data> {
    pub id: Id,

    #[serde(flatten)]
    pub data: Box<Data>,
}

#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "snake_case", tag = "tag", content = "data")]
pub(in crate::ws) enum OutgoingMessageData {
    Error {
        message: String,
    },

    MapInfo(Option<Map>),

    PlayerJoinAck {
        is_banned: bool,
        preferences: PlayerPreferences,
        has_prime: bool,
    },

    PlayerPreferences {
        preferences: Option<PlayerPreferences>,
    },

    WorldRecordsForCache {
        records: Vec<Record>,
    },

    CourseTop {
        map: Option<MapInfo>,
        course: Option<CourseInfo>,
        overall: Vec<Record>,
        pro: Vec<Record>,
    },

    PlayerRecords {
        records: Vec<Record>,
    },

    PersonalBest {
        player: Option<PlayerInfoWithIsBanned>,
        map: Option<MapInfo>,
        course: Option<CourseInfo>,
        overall: Option<Record>,
        pro: Option<Record>,
    },

    WorldRecords {
        map: Option<MapInfo>,
        course: Option<CourseInfo>,
        overall: Option<Record>,
        pro: Option<Record>,
    },

    NewRecordAck {
        record_id: RecordId,
        replay_upload_key: ReplayUploadKey,
        pb_data: Option<SubmittedPB>,
    },
}

#[derive(Debug, Display, Error, From)]
#[display("failed to encode message")]
pub struct EncodeError(serde_json::Error);

#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "snake_case", tag = "tag", content = "data")]
pub(in crate::ws) enum IncomingMessageData {
    MapChange(MapChange),
    WantMapInfo(WantMapInfo),
    PlayerJoin(PlayerJoin),
    PlayerPrimeConfirmed(PlayerPrimeConfirmed),
    PlayerLeave(PlayerLeave),
    WantPreferences(WantPreferences),
    WantWorldRecordsForCache(WantWorldRecordsForCache),
    WantCourseTop(WantCourseTop),
    WantPlayerRecords(WantPlayerRecords),
    WantPersonalBest(WantPersonalBest),
    WantWorldRecords(WantWorldRecords),
    NewRecord(NewRecord),
}

/// The server changed map.
#[derive(Debug, serde::Deserialize)]
pub(in crate::ws) struct MapChange {
    pub new_map: String,
}

/// The server wants information about a map.
#[derive(Debug, serde::Deserialize)]
pub(in crate::ws) struct WantMapInfo {
    pub map: MapIdentifier,
}

/// A player joined the server.
#[derive(Debug, serde::Deserialize)]
pub(in crate::ws) struct PlayerJoin {
    pub id: PlayerId,
    pub name: String,
    pub ip_address: Option<Ipv4Addr>,

    #[serde(default)] // backwards compat
    pub has_prime: bool,
}

/// A player's prime status has been confirmed (but delayed).
#[derive(Debug, serde::Deserialize)]
pub(in crate::ws) struct PlayerPrimeConfirmed {
    pub id: PlayerId,
}

/// A player left the server.
#[derive(Debug, serde::Deserialize)]
pub(in crate::ws) struct PlayerLeave {
    pub id: PlayerId,
    pub name: String,
    pub preferences: PlayerPreferences,
}

/// The server wants a player's preferences.
#[derive(Debug, serde::Deserialize)]
pub(in crate::ws) struct WantPreferences {
    pub player_id: PlayerId,
}

/// The server wants all world records for a map.
#[derive(Debug, serde::Deserialize)]
pub(in crate::ws) struct WantWorldRecordsForCache {
    pub map_id: MapId,
}

/// The server wants all world records for a map.
#[derive(Debug, serde::Deserialize)]
pub(in crate::ws) struct WantCourseTop {
    pub map_name: String,
    pub course: String,
    pub mode: Mode,
    pub limit: Limit<1000, 100>,
    pub offset: Offset,
}

/// The server wants all PBs of a player for a map.
#[derive(Debug, serde::Deserialize)]
pub(in crate::ws) struct WantPlayerRecords {
    pub map_id: MapId,
    pub player_id: PlayerId,
}

#[derive(Debug, serde::Deserialize)]
pub(in crate::ws) struct WantPersonalBest {
    pub player: PlayerIdentifier,
    pub map: MapIdentifier,
    pub course: CourseIdentifier,
    pub mode: Mode,
    pub styles: Styles,
}

#[derive(Debug, serde::Deserialize)]
pub(in crate::ws) struct WantWorldRecords {
    pub map: MapIdentifier,
    pub course: CourseIdentifier,
    pub mode: Mode,
}

#[derive(Debug, serde::Deserialize)]
pub(in crate::ws) struct NewRecord {
    pub player_id: PlayerId,
    pub filter_id: CourseFilterId,
    pub mode_md5: Checksum,
    pub styles: Vec<ClientStyleInfo>,
    pub teleports: u32,
    pub time: Seconds,
}

#[derive(Debug, Display, Error, From)]
#[display("failed to decode message")]
pub enum DecodeError {
    MissingId(MissingId),
    InvalidPayload(InvalidPayload),
}

#[derive(Debug, Display, Error, From)]
#[display("missing `id` field")]
pub struct MissingId {
    source: serde_json::Error,
}

#[derive(Debug, Display, Error, From)]
#[display("invalid `data` field")]
pub struct InvalidPayload {
    pub decoded_id: Id,
    source: serde_json::Error,
}

impl Id {
    pub fn new() -> Self {
        Self(IdRepr::Uuid(Uuid::new_v4()))
    }
}

impl<Data> Message<Data> {
    pub fn new(data: impl Into<Box<Data>>) -> Self {
        Self::with_id(Id::new(), data)
    }

    pub fn with_id(id: Id, data: impl Into<Box<Data>>) -> Self {
        Self { id, data: data.into() }
    }

    pub fn from_raw<'buf>(bytes: &'buf [u8]) -> Result<Self, DecodeError>
    where
        Data: serde::Deserialize<'buf>,
    {
        #[derive(Debug, serde::Deserialize)]
        struct JustTheId {
            id: Id,
        }

        let JustTheId { id } = serde_json::from_slice(bytes)
            .map_err(|err| DecodeError::MissingId(MissingId { source: err }))?;

        match serde_json::from_slice::<Box<Data>>(bytes) {
            Ok(data) => Ok(Self { id, data }),
            Err(err) => {
                Err(DecodeError::InvalidPayload(InvalidPayload { decoded_id: id, source: err }))
            },
        }
    }

    pub fn to_raw(&self, writer: impl io::Write) -> Result<(), EncodeError>
    where
        Data: serde::Serialize,
    {
        serde_json::to_writer(writer, self).map_err(EncodeError::from)
    }
}
