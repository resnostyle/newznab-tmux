//! `multiprocessing:safe backfill`: pick one group and walk its oldest articles
//! backwards with `get-range backfill` slices. Mirrors `BackfillRunner::safeBackfill()`.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use chrono::NaiveDate;
use nntmux_binaries::dates::backfill_slices;
use nntmux_binaries::db::{self, BackfillWindow};
use nntmux_binaries::schedule::{self, BinaryJob};
use nntmux_core::config::{CbpConfig, NntpConfig, TlsConfig};
use nntmux_core::db::IngestionConfig;
use sqlx::MySqlPool;
use tracing::info;

use crate::binaries;

pub async fn run(pool: &MySqlPool) -> Result<()> {
    let ingestion = IngestionConfig::load(pool).await?;
    let nntp = NntpConfig::from_env()?;
    let tls = TlsConfig::from_env()?;
    let cbp = CbpConfig::from_env()?;

    binaries::groups_update(pool, &nntp, &tls, ingestion.nntp_retries).await?;

    let window = backfill_window(
        ingestion.backfill_days_mode,
        ingestion.safe_backfill_date,
        now_unix(),
    );
    let Some(candidate) = db::backfill_candidate(pool, ingestion.backfill_order, window).await?
    else {
        info!("no backfill needed");
        return Ok(());
    };

    let count = candidate.our_first - candidate.their_first;
    if count <= 0 {
        info!(group = %candidate.name, "no backfill needed");
        return Ok(());
    }

    let threads = i64::from(ingestion.backfill_threads).max(1);
    let max_messages = i64::try_from(ingestion.max_messages)
        .unwrap_or(schedule::DEFAULT_MAX_MESSAGES)
        .max(1);
    let slices = backfill_slices(
        candidate.our_first,
        candidate.their_first,
        max_messages,
        i64::try_from(ingestion.backfill_quantity).unwrap_or(i64::MAX),
        threads,
    );
    info!(group = %candidate.name, slices = slices.len(), "backfill queue built");

    let jobs = backfill_jobs(&candidate.name, slices);
    binaries::run_jobs(
        pool,
        &nntp,
        &tls,
        &ingestion,
        &cbp,
        jobs,
        usize::try_from(threads).unwrap_or(1),
    )
    .await
}

/// `$backfilldays`. Mode 1 uses each group's own target. Mode 2 uses the whole
/// days between now and the safe backfill date. Any other mode uses `0`, as PHP does.
#[must_use]
pub fn backfill_window(mode: u32, safe_date: NaiveDate, now: i64) -> BackfillWindow {
    match mode {
        1 => BackfillWindow::PerGroupTarget,
        2 => {
            let safe_unix = safe_date
                .and_hms_opt(0, 0, 0)
                .map(|midnight| midnight.and_utc().timestamp())
                .unwrap_or(now);
            BackfillWindow::Days((now - safe_unix).abs() / 86_400)
        }
        _ => BackfillWindow::Days(0),
    }
}

/// Newest slice first. Only that slice asks for part repair.
#[must_use]
pub fn backfill_jobs(group: &str, slices: Vec<(i64, i64)>) -> Vec<BinaryJob> {
    slices
        .into_iter()
        .enumerate()
        .map(|(index, (first, last))| BinaryJob::BackfillRange {
            group: group.to_owned(),
            first,
            last,
            repair: index == 0,
        })
        .collect()
}

fn now_unix() -> i64 {
    i64::try_from(
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or(0),
    )
    .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_one_defers_to_each_groups_target() {
        let date = NaiveDate::from_ymd_opt(2012, 8, 14).expect("date");
        assert_eq!(backfill_window(1, date, 0), BackfillWindow::PerGroupTarget);
    }

    #[test]
    fn mode_two_counts_whole_days_to_the_safe_date_in_either_direction() {
        let date = NaiveDate::from_ymd_opt(2012, 8, 14).expect("date");
        let safe = date
            .and_hms_opt(0, 0, 0)
            .expect("time")
            .and_utc()
            .timestamp();
        assert_eq!(
            backfill_window(2, date, safe + 3 * 86_400 + 500),
            BackfillWindow::Days(3)
        );
        assert_eq!(
            backfill_window(2, date, safe - 2 * 86_400),
            BackfillWindow::Days(2)
        );
    }

    #[test]
    fn only_the_newest_slice_asks_for_part_repair() {
        let jobs = backfill_jobs("alt.binaries.test", vec![(81, 100), (61, 80)]);
        match &jobs[..] {
            [
                BinaryJob::BackfillRange {
                    repair: true,
                    first: 81,
                    last: 100,
                    ..
                },
                BinaryJob::BackfillRange {
                    repair: false,
                    first: 61,
                    last: 80,
                    ..
                },
            ] => {}
            other => panic!("unexpected jobs: {other:?}"),
        }
    }

    #[test]
    fn other_modes_look_back_zero_days_like_php() {
        let date = NaiveDate::from_ymd_opt(2012, 8, 14).expect("date");
        assert_eq!(backfill_window(0, date, 0), BackfillWindow::Days(0));
        assert_eq!(backfill_window(9, date, 0), BackfillWindow::Days(0));
    }
}
