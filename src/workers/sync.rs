use crate::{
    models::City, routes::catalog::CITY_FIELDS, routes::sync::sync_city_record, state::AppState,
};
use std::time::Duration;

const SYNC_ADVISORY_LOCK_ID: i64 = 8125602;
const SYNC_INTERVAL_SECS: u64 = 300;
const INITIAL_DELAY_SECS: u64 = 30;

async fn pick_next_city(pool: &sqlx::PgPool) -> anyhow::Result<Option<City>> {
    let sql = format!(
        r#"SELECT {CITY_FIELDS}
           FROM cities
           WHERE is_active
           ORDER BY sync_count ASC, last_synced_at ASC NULLS FIRST, tier ASC, id ASC
           LIMIT 1"#
    );
    Ok(sqlx::query_as::<_, City>(&sql).fetch_optional(pool).await?)
}

pub async fn cycle(s: &AppState) -> anyhow::Result<()> {
    let mut lock = s.pool.acquire().await?;
    let acquired: bool = sqlx::query_scalar("SELECT pg_try_advisory_lock($1)")
        .bind(SYNC_ADVISORY_LOCK_ID)
        .fetch_one(&mut *lock)
        .await?;
    if !acquired {
        return Ok(());
    }

    let result = async {
        let Some(city) = pick_next_city(&s.pool).await? else {
            return Ok(());
        };
        match sync_city_record(s, &city).await {
            Ok(outcome) => {
                tracing::info!(
                    city_id = %outcome.city_id,
                    city_slug = %outcome.city_slug,
                    sync_count = outcome.sync_count,
                    synced_places = outcome.synced_places,
                    upstream_candidates = outcome.upstream_candidates,
                    status = %outcome.status,
                    "Background city sync completed"
                );
            }
            Err(err) => {
                tracing::warn!(
                    city_id = %city.id,
                    city_slug = %city.slug,
                    error = ?err,
                    "Background city sync failed"
                );
            }
        }
        Ok::<_, anyhow::Error>(())
    }
    .await;

    let _ = sqlx::query("SELECT pg_advisory_unlock($1)")
        .bind(SYNC_ADVISORY_LOCK_ID)
        .execute(&mut *lock)
        .await;
    result
}

pub async fn run(s: AppState) {
    let start = tokio::time::Instant::now() + Duration::from_secs(INITIAL_DELAY_SECS);
    let mut timer = tokio::time::interval_at(start, Duration::from_secs(SYNC_INTERVAL_SECS));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        if let Err(e) = cycle(&s).await {
            tracing::warn!(error = %e, "Background city sync cycle failed");
        }
    }
}
