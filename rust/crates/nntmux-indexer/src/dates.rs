//! The NNTP and database side of `BinariesService::postdate()` and `daytopost()`.
//! The stepping and search arithmetic lives in `nntmux_binaries::dates`.

use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;
use nntmux_binaries::dates::{self, DateSearch, POSTDATE_TRIES, Rng};
use nntmux_binaries::db;
use nntmux_nntp::NntpClient;
use sqlx::MySqlPool;

/// Article dates for one group. `client` must already have selected the group.
pub struct ArticleDates<'a> {
    pool: &'a MySqlPool,
    client: &'a mut NntpClient,
    group_id: u32,
    first: i64,
    last: i64,
    rng: Rng,
}

impl<'a> ArticleDates<'a> {
    /// `first` and `last` are the server's `GROUP` span, as `BinariesService` uses them.
    pub fn new(
        pool: &'a MySqlPool,
        client: &'a mut NntpClient,
        group_id: u32,
        first: i64,
        last: i64,
    ) -> Self {
        Self {
            pool,
            client,
            group_id,
            first,
            last,
            rng: Rng::from_clock(),
        }
    }

    /// `postdate()`. Looks for a stored part first, then walks the article numbers
    /// with single-article XOVER requests. Returns now when nothing has a date.
    pub async fn postdate(&mut self, article: i64) -> Result<i64> {
        let mut current = article;
        let mut found: Option<Option<i64>> = None;
        for _ in 0..POSTDATE_TRIES {
            if let Some(local) = db::local_article_date(self.pool, self.group_id, current).await? {
                found = Some(local);
                break;
            }
            match self.client.xover(&format!("{current}-{current}")).await {
                Ok(records) => {
                    let date = records
                        .first()
                        .and_then(|record| record.get("Date"))
                        .filter(|date| !date.is_empty());
                    if let Some(date) = date {
                        found = Some(dates::parse_article_date(date));
                        break;
                    }
                }
                Err(err) if err.is_connection_lost() => return Err(err.into()),
                // Any other error means this article is not there, as in PHP.
                Err(_) => {}
            }
            let factor = self.rng.between(1005, 1012);
            match dates::next_article_to_try(current, self.first, self.last, factor) {
                Some(next) => current = next,
                None => break,
            }
        }
        Ok(found.flatten().unwrap_or_else(now_unix))
    }

    /// `daytopost()`: the article number about `days` back from now. The answer
    /// is the server's first or last article when the goal lies outside the span.
    pub async fn daytopost(&mut self, days: i64) -> Result<i64> {
        let goal = now_unix() - days.saturating_mul(86_400);
        let first_date = self.postdate(self.first).await?;
        if goal < first_date {
            return Ok(self.first);
        }
        let last_date = self.postdate(self.last).await?;
        if goal > last_date {
            return Ok(self.last);
        }
        let mut search = DateSearch::new(goal, self.first, self.last, self.rng.clone());
        while let Some(article) = search.probe() {
            let article_time = self.postdate(article).await?;
            search.observe(article_time);
        }
        Ok(search.result())
    }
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
