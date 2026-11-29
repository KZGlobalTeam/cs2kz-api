use std::collections::{HashMap, HashSet};
use std::env;
use std::sync::{LazyLock, RwLock};
use std::time::Duration;

use futures_util::{StreamExt as _, TryFutureExt as _, TryStreamExt as _};
use tokio::task::JoinSet;
use tokio::time::interval;
use tokio_util::sync::CancellationToken;

use crate::Context;
use crate::servers::ServerId;
use crate::time::Timestamp;

static MMDB: LazyLock<maxminddb::Reader<Vec<u8>>> = LazyLock::new(|| {
    let path = env::var("GEOLITE_CITY_MMDB")
        .unwrap_or_else(|err| panic!("failed to locate geolite database: {err}"));

    maxminddb::Reader::open_readfile(path)
        .unwrap_or_else(|err| panic!("failed to initialize mmdb: {err}"))
});

static GEO_INFOS: LazyLock<RwLock<HashMap<ServerId, GeoInfo>>> = LazyLock::new(Default::default);

#[derive(Debug)]
pub struct GeoInfo {
    pub country_code: String,
    pub region: String,
    pub updated_at: Timestamp,
}

pub fn with_geo_info<R>(server_id: ServerId, f: impl FnOnce(&GeoInfo) -> R) -> Option<R> {
    GEO_INFOS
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

                let geo_info = resolved_host_ip
                    .inspect_err(|error| error!(%error, "failed to lookup ip for {:?}", row.host))
                    .ok()
                    .flatten()
                    .and_then(|host| {
                        MMDB.lookup(host)
                            .inspect_err(
                                |error| error!(%error, "failed to lookup geo data for {:?}", row.host),
                            )
                            .ok()
                    })
                    .and_then(|lookup_result| {
                        Some(GeoInfo {
                            country_code: lookup_result
                                .decode_path(&maxminddb::path!["country", "iso_code"])
                                .unwrap()?,
                            region: lookup_result
                                .decode_path(&maxminddb::path!["continent", "code"])
                                .unwrap()?,
                            updated_at: Timestamp::now(),
                        })
                    });

                (row.id, geo_info)
            });
        }

        GEO_INFOS
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();

        while let Some(join_result) = tasks.join_next().await {
            if let Ok((server_id, Some(geo_info))) = join_result {
                GEO_INFOS
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .insert(server_id, geo_info);
            }
        }
    }
}
