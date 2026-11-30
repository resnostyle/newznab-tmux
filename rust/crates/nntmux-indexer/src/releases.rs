//! `multiprocessing:releases`, so far only the collection stages (1-3): stuck cleanup,
//! reconcile, sizing and unwanted deletes for every group that has collections, at most
//! `release_threads` groups at a time. Release creation is not ported yet, so this runs
//! only when asked for with `releases --collection-stages-only`.

use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use chrono::{DateTime, NaiveDateTime};
use nntmux_core::config::{CbpConfig, DbConfig, RuntimeConfig};
use nntmux_core::db::{self, IngestionConfig};
use nntmux_releases::collections::groups_with_collections;
use nntmux_releases::stages::{CollectionStageConfig, process_group_collections};
use sqlx::MySqlPool;
use tokio::sync::Semaphore;
use tracing::{info, warn};

pub async fn run_collection_stages(pool: &MySqlPool) -> Result<()> {
    let cbp = CbpConfig::from_env()?;
    if cbp.obfuscated_enabled {
        bail!(
            "CBP_OBFUSCATED_ENABLED=true: the Rust releases job will not run until the \
             obfuscated-upload assembler is ported; keep the PHP CronJob for this role"
        );
    }
    let runtime = RuntimeConfig::from_env()?;
    let ingestion = IngestionConfig::load(pool).await?;
    let last_binary_run = db::last_binary_run_at(pool).await?;
    let config =
        CollectionStageConfig::new(&ingestion, &cbp, &runtime, last_binary_run, now_naive());

    let groups = groups_with_collections(pool).await?;
    if groups.is_empty() {
        info!("no groups with collections");
        return Ok(());
    }

    // One database connection per group in flight; the pool the role started with has one.
    let threads = usize::from(ingestion.release_threads).max(1);
    let workers = db::connect(
        &DbConfig::from_env()?,
        u32::try_from(threads).unwrap_or(u32::MAX),
    )
    .await
    .context("could not connect the release workers to the database")?;
    info!(groups = groups.len(), threads, "collection stages starting");

    let permits = Arc::new(Semaphore::new(threads));
    let mut running = Vec::new();
    for (group_id, name) in groups {
        let permit = permits.clone().acquire_owned().await?;
        let workers = workers.clone();
        running.push(tokio::spawn(async move {
            let _permit = permit;
            let result = process_group_collections(&workers, group_id, &config).await;
            (group_id, name, result)
        }));
    }

    let mut failed = 0usize;
    for task in running {
        let (group_id, name, result) = task.await?;
        match result {
            Ok(report) => info!(
                group_id,
                group = %name,
                stuck_deleted = report.stuck_deleted,
                reconciled = report.reconciled,
                promoted = report.promoted,
                par2_only = report.unwanted.par2_only,
                empty = report.unwanted.empty,
                min_size = report.unwanted.min_size,
                max_size = report.unwanted.max_size,
                min_files = report.unwanted.min_files,
                "collection stages done"
            ),
            Err(err) => {
                failed += 1;
                warn!(group_id, group = %name, error = %err, "collection stages failed");
            }
        }
    }
    if failed > 0 {
        bail!("{failed} group(s) failed their collection stages");
    }
    Ok(())
}

/// The current UTC time, used only when no binaries run is recorded.
fn now_naive() -> NaiveDateTime {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| i64::try_from(elapsed.as_secs()).unwrap_or(0));
    DateTime::from_timestamp(seconds, 0)
        .map(|time| time.naive_utc())
        .unwrap_or_default()
}
