use std::collections::{HashMap, HashSet};
use std::env;
use std::error::Error;
use std::sync::{LazyLock, RwLock};
use std::time::Duration;

use a2s::A2SClient;
use futures_util::{StreamExt as _, TryFutureExt as _, TryStreamExt as _};
use tokio::task::JoinSet;
use tokio::time::interval;
use tokio_util::sync::CancellationToken;

use crate::Context;
use crate::maps::{GetMapsParams, MapState};
use crate::pagination::{Limit, Offset, Paginated};
use crate::servers::ServerId;
use crate::steam::WorkshopId;
use crate::time::Timestamp;

static MMDB: LazyLock<maxminddb::Reader<Vec<u8>>> = LazyLock::new(|| {
    let path = env::var("GEOLITE_CITY_MMDB")
        .unwrap_or_else(|err| panic!("failed to locate geolite database: {err}"));

    maxminddb::Reader::open_readfile(path)
        .unwrap_or_else(|err| panic!("failed to initialize mmdb: {err}"))
});

static INFOS: LazyLock<RwLock<HashMap<ServerId, ServerInfo>>> = LazyLock::new(Default::default);

#[derive(Debug)]
pub struct ServerInfo {
    pub a2s: a2s::info::Info,
    pub geo_info: Option<GeoInfo>,
    pub map_info: Option<MapInfo>,
    pub updated_at: Timestamp,
}

#[derive(Debug)]
pub struct GeoInfo {
    pub country_code: String,
    pub region: String,
}

#[derive(Debug)]
pub struct MapInfo {
    pub workshop_id: WorkshopId,
    pub state: MapState,
}

pub fn with_info<R>(server_id: ServerId, f: impl FnOnce(&ServerInfo) -> R) -> Option<R> {
    INFOS
        .read()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(&server_id)
        .map(f)
}

#[tracing::instrument(skip_all)]
pub async fn periodically_query_servers(cx: Context, cancellation_token: CancellationToken) {
    let mut interval = interval(Duration::from_secs(30));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    while cancellation_token
        .run_until_cancelled(interval.tick())
        .await
        .is_some()
    {
        cx.purge_disconnected_servers();

        let mut server_ids = HashSet::new();
        cx.with_connected_servers(|info| _ = server_ids.insert(info.id));

        let mut addrs = sqlx::query!("SELECT id `id: ServerId`, host, port FROM Servers")
            .fetch(cx.database().as_ref())
            .try_filter(|record| std::future::ready(server_ids.contains(&record.id)));

        let mut tasks = JoinSet::new();

        while let Some(row) = addrs.next().await {
            let Ok(row) = row else {
                continue;
            };

            tasks.spawn(async move {
                let addr = (row.host.as_str(), row.port);

                let resolved_host_ip = tokio::net::lookup_host(addr)
                    .and_then(async |mut addrs| Ok(addrs.next().map(|addr| addr.ip())))
                    .await;

                let info = A2SClient::new()
                    .and_then(async |client| client.info(addr).await)
                    .await;

                (row.id, row.host, resolved_host_ip, info)
            });
        }

        let maps = crate::maps::get(&cx, GetMapsParams {
            workshop_id: None,
            name: None,
            state: None,
            limit: Limit::new(1000),
            offset: Offset::default(),
        })
        .map_ok(|paginated| paginated.map(|map| (map.name.clone(), map)))
        .and_then(Paginated::collect::<HashMap<_, _>>)
        .map_ok(Paginated::into_inner)
        .await;

        let Ok(maps) = maps else {
            tracing::error!(error = &maps.unwrap_err() as &dyn Error, "failed to fetch maps");
            continue;
        };

        while let Some(join_result) = tasks.join_next().await {
            if let Ok((server_id, host, resolved_host_ip, a2s_info)) = join_result {
                if let Ok(a2s_info) = a2s_info {
                    let map_info = maps.get(&a2s_info.map).map(|map| MapInfo {
                        workshop_id: map.workshop_id,
                        state: map.state,
                    });

                    let geo_info = resolved_host_ip
                        .inspect_err(|error| error!(%error, "failed to lookup ip for {host:?}"))
                        .ok()
                        .flatten()
                        .and_then(|host| {
                            MMDB
                                .lookup(host)
                                .inspect_err(
                                    |error| error!(%error, "failed to lookup geo data for {host:?}"),
                                )
                                .ok()
                        })
                        .and_then(|lookup_result| {
                            Some(GeoInfo {
                                country_code: lookup_result.decode_path(&maxminddb::path!["country", "iso_code"]).unwrap()?,
                                region: lookup_result.decode_path(&maxminddb::path!["continent", "code"]).unwrap()?,
                            })
                        });

                    INFOS
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .insert(server_id, ServerInfo {
                            a2s: a2s_info,
                            geo_info,
                            map_info,
                            updated_at: Timestamp::now(),
                        });
                } else {
                    INFOS
                        .write()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .remove(&server_id);
                }
            }
        }
    }
}
