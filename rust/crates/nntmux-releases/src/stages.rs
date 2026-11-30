//! The collection stages of `ProcessReleasesCommand::processReleasesForGroup()` that run
//! before releases are created: stuck cleanup and reconcile (`processIncompleteCollections`),
//! sizing (`processCollectionSizes`) and unwanted deletes (`deleteUnwantedCollections`).

use chrono::NaiveDateTime;
use nntmux_core::config::{CbpConfig, RuntimeConfig};
use nntmux_core::db::IngestionConfig;
use sqlx::MySqlPool;

use crate::cleanup::{delete_stuck_collections, stuck_cutoff};
use crate::reconcile::{ReconcileSettings, reconcile_incomplete};
use crate::sizing::promote_sized;
use crate::unwanted::{CollectionLimits, UnwantedStats, delete_unwanted};

/// Everything the three stages read from configuration, resolved once per run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CollectionStageConfig {
    pub reconcile: ReconcileSettings,
    pub limits: CollectionLimits,
    /// Cutoff for the stuck-collection cleanup, from the last binaries run.
    pub stuck_cutoff: NaiveDateTime,
    /// `CBP_SQL_CHUNK_SIZE`: ids per delete transaction.
    pub sql_chunk: usize,
}

impl CollectionStageConfig {
    /// `last_binary_run` is `processing_runtime_states.last_binary_run_at`; `now` is used
    /// for the cutoff only when there has been no binaries run.
    #[must_use]
    pub fn new(
        ingestion: &IngestionConfig,
        cbp: &CbpConfig,
        runtime: &RuntimeConfig,
        last_binary_run: Option<NaiveDateTime>,
        now: NaiveDateTime,
    ) -> Self {
        Self {
            reconcile: ReconcileSettings {
                delay_hours: ingestion.collection_delay_hours,
                batch: cbp.reconcile_batch_size,
                hold_nzbsplit: runtime.nzbsplit_require_complete_sets,
            },
            limits: CollectionLimits::from_config(ingestion),
            stuck_cutoff: stuck_cutoff(last_binary_run, now, ingestion.collection_timeout_hours),
            sql_chunk: cbp.sql_chunk_size,
        }
    }
}

/// What one group's pass did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct GroupReport {
    pub stuck_deleted: u64,
    pub reconciled: u64,
    pub promoted: u64,
    pub unwanted: UnwantedStats,
}

/// Runs stages 1-3 for one group, in PHP's order.
pub async fn process_group_collections(
    pool: &MySqlPool,
    group: u32,
    config: &CollectionStageConfig,
) -> Result<GroupReport, sqlx::Error> {
    let group = Some(group);
    let stuck_deleted =
        delete_stuck_collections(pool, group, config.stuck_cutoff, config.sql_chunk).await?;
    let reconciled = reconcile_incomplete(pool, group, &config.reconcile).await?;
    let promoted = promote_sized(pool, group, config.reconcile.batch).await?;
    let unwanted = delete_unwanted(pool, group, &config.limits, config.sql_chunk).await?;
    Ok(GroupReport {
        stuck_deleted,
        reconciled,
        promoted,
        unwanted,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn ingestion() -> IngestionConfig {
        IngestionConfig {
            binary_threads: 1,
            backfill_threads: 1,
            release_threads: 2,
            collection_delay_hours: 3,
            collection_timeout_hours: 48,
            cross_post_hours: 2,
            completion_percent: 0,
            max_headers_per_iteration: 0,
            max_messages: 0,
            max_releases_created: 1000,
            nntp_retries: 3,
            nzb_split_level: 1,
            part_retention_hours: 24,
            release_retention_days: 0,
            misc_other_retention_hours: 0,
            misc_hashed_retention_hours: 0,
            min_files_to_form_release: 4,
            min_size_to_form_release: 1_000,
            max_size_to_form_release: 9_000,
            new_group_scan_method: 0,
            new_group_days_to_scan: 3,
            new_group_messages_to_scan: 50_000,
            safe_backfill_date: NaiveDate::from_ymd_opt(2014, 1, 1).expect("valid date"),
            disable_backfill_group: false,
            part_repair: true,
            safe_part_repair: false,
            max_part_repair: 15_000,
            part_repair_max_tries: 3,
            categorize_foreign: true,
            categorize_web_dl: false,
            delete_passworded_releases: false,
            backfill_days_mode: 1,
            backfill_order: 1,
            backfill_quantity: 10_000,
        }
    }

    #[test]
    fn the_stage_config_maps_the_settings_it_reads() {
        let cbp = CbpConfig {
            header_chunk_size: 500,
            sql_chunk_size: 250,
            reconcile_batch_size: 300,
            nzb_stream_rows: 5000,
            obfuscated_enabled: false,
        };
        let runtime = RuntimeConfig {
            worker_timeout_secs: 1800,
            nzbsplit_require_complete_sets: false,
        };
        let now = NaiveDate::from_ymd_opt(2026, 11, 30)
            .and_then(|day| day.and_hms_opt(12, 0, 0))
            .expect("valid date");

        let config = CollectionStageConfig::new(&ingestion(), &cbp, &runtime, None, now);

        assert_eq!(config.reconcile.delay_hours, 3);
        assert_eq!(config.reconcile.batch, 300);
        assert!(!config.reconcile.hold_nzbsplit);
        assert_eq!(config.sql_chunk, 250);
        assert_eq!(
            config.limits,
            CollectionLimits {
                min_size: 1_000,
                max_size: 9_000,
                min_files: 4,
            }
        );
        assert_eq!(config.stuck_cutoff, now - chrono::TimeDelta::hours(48));
    }
}
