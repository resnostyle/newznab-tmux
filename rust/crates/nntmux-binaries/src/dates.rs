//! Article dates for `BinariesService::postdate()`, `getNextArticleToTry()`,
//! `binarySearchArticleByDate()` and `daytopost()`, plus the slice arithmetic
//! of `BackfillRunner::safeBackfill()`.
//!
//! The NNTP and database lookups live in the indexer. This module holds the
//! arithmetic (rounding, stepping and the search state) so it can be tested
//! against a simulated timeline.

use chrono::{DateTime, NaiveDateTime};

/// `postdate()` runs its PHP `do { } while (attempts++ <= 20)` body 22 times.
pub const POSTDATE_TRIES: u32 = 22;

/// PHP's binary search has no cap. This one stops after 64 probes: a search over
/// the whole article range needs about 31, so the cap only stops a stuck search.
pub const MAX_SEARCH_STEPS: u32 = 64;

/// Small deterministic generator (SplitMix64) for the random probes PHP makes
/// with `random_int()`. Not for anything security-sensitive.
#[derive(Debug, Clone)]
pub struct Rng(u64);

impl Rng {
    #[must_use]
    pub fn new(seed: u64) -> Self {
        Self(seed)
    }

    #[must_use]
    pub fn from_clock() -> Self {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_nanos())
            .unwrap_or(0);
        Self(u64::try_from(nanos & u128::from(u64::MAX)).unwrap_or(1))
    }

    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut value = self.0;
        value = (value ^ (value >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        value = (value ^ (value >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        value ^ (value >> 31)
    }

    /// Inclusive on both ends, like PHP's `random_int()`.
    pub fn between(&mut self, low: i64, high: i64) -> i64 {
        let (low, high) = if low <= high {
            (low, high)
        } else {
            (high, low)
        };
        let span = high.abs_diff(low).saturating_add(1);
        low.wrapping_add(i64::try_from(self.next_u64() % span).unwrap_or(0))
    }
}

/// PHP's `round($value)`. It rounds to 15 significant digits before it rounds
/// half away from zero, so `1.005 * 100` (stored as `100.49999999999999`) gives 101.
fn php_round(value: f64) -> i64 {
    let fifteen_digits = format!("{value:.14e}").parse::<f64>().unwrap_or(value);
    fifteen_digits.round() as i64
}

#[must_use]
pub fn midpoint(low: i64, high: i64) -> i64 {
    php_round((low + high) as f64 / 2.0)
}

/// `getNextArticleToTry()`. `factor_thousandths` is `random_int(1005, 1012)`, so
/// each step moves the probe by about 0.5% to 1.2%. Returns `None` when the step
/// lands on the article it started from.
#[must_use]
pub fn next_article_to_try(
    current: i64,
    first: i64,
    last: i64,
    factor_thousandths: i64,
) -> Option<i64> {
    let factor = factor_thousandths as f64 / 1000.0;
    let next = if (current - first).abs() > (last - current).abs() {
        php_round(current as f64 / factor).max(first)
    } else {
        php_round(factor * current as f64).min(last)
    };
    (next != current).then_some(next)
}

/// The Unix time of an overview `Date`, including an all-digit value. PHP treated
/// an all-digit header as the timestamp itself (`is_numeric`) before `strtotime`.
#[must_use]
pub fn header_time(date: &str) -> Option<i64> {
    let text = date.trim();
    if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) {
        return text.parse().ok();
    }
    parse_article_date(text)
}

/// `strtotime` for the date shapes news servers send. Times without a zone are
/// UTC, which is the application timezone. The obsolete `UT` zone is rejected:
/// `strtotime` does not accept it, though RFC 2822 does.
///
/// The extra formats come from the PHP-generated parse fixtures in
/// `xbmc4lyfe/newznab-tmux` (`rust/crates/ingest/tests/fixtures/parse`, GPL-3).
#[must_use]
pub fn parse_article_date(text: &str) -> Option<i64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if !text.ends_with(" UT")
        && let Ok(parsed) = DateTime::parse_from_rfc2822(text)
    {
        return Some(parsed.timestamp());
    }
    for format in ["%d %B %Y %I:%M:%S %p GMT", "%d %b %Y %H:%M GMT"] {
        if let Ok(parsed) = NaiveDateTime::parse_from_str(text, format) {
            return Some(parsed.and_utc().timestamp());
        }
    }
    for format in [
        "%d %b %Y %H:%M %z",
        "%a, %d %b %Y %H:%M %z",
        "%d %b %Y %H:%M:%S %z",
        "%a, %d %b %Y %H:%M:%S %z",
    ] {
        if let Ok(parsed) = DateTime::parse_from_str(text, format) {
            return Some(parsed.timestamp());
        }
    }
    for format in ["%Y-%m-%d %H:%M:%S", "%Y-%m-%dT%H:%M:%S"] {
        if let Ok(parsed) = NaiveDateTime::parse_from_str(text, format) {
            return Some(parsed.and_utc().timestamp());
        }
    }
    DateTime::parse_from_rfc3339(text)
        .ok()
        .map(|parsed| parsed.timestamp())
}

/// `binarySearchArticleByDate()` as a state machine. The caller asks which
/// article to date, reports its date with `observe`, and repeats until `probe`
/// returns `None`. `result` is the article number the search settled on.
#[derive(Debug, Clone)]
pub struct DateSearch {
    goal: i64,
    first: i64,
    last: i64,
    wanted: i64,
    low: i64,
    high: i64,
    old: Option<i64>,
    really_old: Option<i64>,
    steps: u32,
    state: SearchState,
    rng: Rng,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SearchState {
    Idle,
    Awaiting { may_retry: bool },
    Finished,
}

impl DateSearch {
    #[must_use]
    pub fn new(goal: i64, first: i64, last: i64, rng: Rng) -> Self {
        Self {
            goal,
            first,
            last,
            wanted: midpoint(last, first),
            low: first,
            high: last,
            old: None,
            really_old: None,
            steps: 0,
            state: SearchState::Idle,
            rng,
        }
    }

    /// The article whose date is needed next, or `None` once the search is done.
    pub fn probe(&mut self) -> Option<i64> {
        match self.state {
            SearchState::Finished => None,
            SearchState::Awaiting { .. } => Some(self.wanted),
            SearchState::Idle => {
                if self.steps >= MAX_SEARCH_STEPS
                    || self.wanted <= self.first
                    || self.wanted >= self.last
                {
                    self.state = SearchState::Finished;
                    return None;
                }
                self.steps += 1;
                self.really_old = self.old;
                self.old = Some(self.wanted);
                self.state = SearchState::Awaiting { may_retry: true };
                Some(self.wanted)
            }
        }
    }

    /// Report the Unix date of the article from the last `probe`. A zero date
    /// re-rolls a random article in the current window, once.
    pub fn observe(&mut self, article_time: i64) {
        let SearchState::Awaiting { may_retry } = self.state else {
            return;
        };
        if article_time == 0 && may_retry {
            self.wanted = self.rng.between(self.low, self.high);
            self.state = SearchState::Awaiting { may_retry: false };
            return;
        }
        let old = self.old.unwrap_or(self.wanted);
        if article_time < self.goal {
            self.low = old;
            self.wanted = midpoint(self.high, old);
        } else if article_time > self.goal {
            self.high = old;
            self.wanted = midpoint(self.low, old);
        } else {
            self.state = SearchState::Finished;
            return;
        }
        if self.really_old == Some(self.wanted) && self.goal - article_time <= 0 {
            self.state = SearchState::Finished;
            return;
        }
        self.state = SearchState::Idle;
    }

    #[must_use]
    pub fn result(&self) -> i64 {
        self.wanted
    }
}

/// One `get-range backfill` slice of a safe backfill, newest first.
///
/// `BackfillRunner::safeBackfill()` queues `ceil(min(count, quantity * threads) /
/// max_messages)` slices counted down from `our_first`. A slice that reaches below
/// the server's oldest article is clipped to it, and a slice entirely below it is
/// dropped, so no job asks the server for numbers that do not exist.
#[must_use]
pub fn backfill_slices(
    our_first: i64,
    their_first: i64,
    max_messages: i64,
    quantity: i64,
    threads: i64,
) -> Vec<(i64, i64)> {
    let count = our_first - their_first;
    if count <= 0 || max_messages < 1 {
        return Vec::new();
    }
    let budget = quantity.saturating_mul(threads).max(0);
    let window = if count > budget { budget } else { count };
    let slices = (window + max_messages - 1) / max_messages;
    (0..slices)
        .filter_map(|index| {
            let last = our_first - index * max_messages - 1;
            let first = (last - max_messages + 1).max(their_first);
            (first <= last).then_some((first, last))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Article `n` was posted at `BASE + 60 * n` seconds.
    const BASE: i64 = 1_000_000;

    fn time_of(article: i64) -> i64 {
        BASE + 60 * article
    }

    #[test]
    fn next_article_steps_by_the_factor_on_the_nearer_side() {
        // 100 is nearer the bottom (|99| <= |900|), so it grows: 100 * 1.005 = 100.5 -> 101.
        assert_eq!(next_article_to_try(100, 1, 1000, 1005), Some(101));
        // 900 is nearer the top, so it shrinks: 900 / 1.005 = 895.5 -> 896.
        assert_eq!(next_article_to_try(900, 1, 1000, 1005), Some(896));
    }

    #[test]
    fn next_article_gives_up_when_the_step_is_a_no_op() {
        assert_eq!(next_article_to_try(1, 1, 10, 1005), None);
    }

    #[test]
    fn next_article_stays_inside_the_server_span() {
        assert_eq!(next_article_to_try(2, 1, 2, 1012), None);
        assert_eq!(next_article_to_try(999, 1, 1000, 1005), Some(994));
    }

    #[test]
    fn midpoint_rounds_halves_up_like_php() {
        assert_eq!(midpoint(1, 10), 6);
        assert_eq!(midpoint(1, 4), 3);
    }

    #[test]
    fn php_round_treats_the_decimal_value_as_exact() {
        assert_eq!(php_round(100.49999999999999), 101);
        assert_eq!(php_round(100.4), 100);
    }

    #[test]
    fn article_dates_parse_as_rfc2822_then_rfc3339() {
        assert_eq!(
            parse_article_date("Tue, 14 Nov 2023 22:13:20 +0000"),
            Some(1_700_000_000)
        );
        assert_eq!(
            parse_article_date("2023-11-14T22:13:20+00:00"),
            Some(1_700_000_000)
        );
        assert_eq!(parse_article_date("not a date"), None);
        // News-server shapes `strtotime` accepts and RFC 2822 alone does not.
        assert_eq!(
            parse_article_date("26 Jun 2014 13:08:22 GMT"),
            Some(1_403_788_102)
        );
        assert_eq!(
            parse_article_date("2014-06-26 13:08:22"),
            Some(1_403_788_102)
        );
        assert_eq!(parse_article_date("Wed, 01 Jan 2020 00:00:00 UT"), None);
        assert_eq!(header_time("1403788102"), Some(1_403_788_102));
    }

    #[test]
    fn the_search_settles_on_the_article_nearest_the_goal() {
        let goal = time_of(4_000);
        let mut search = DateSearch::new(goal, 1, 10_000, Rng::new(7));
        while let Some(article) = search.probe() {
            search.observe(time_of(article));
        }
        let found = search.result();
        assert!(
            (time_of(found) - goal).abs() <= 60,
            "found {found}, which is {} seconds from the goal",
            (time_of(found) - goal).abs()
        );
    }

    #[test]
    fn a_zero_date_retries_one_random_article_in_the_window() {
        let goal = time_of(4_000);
        let mut search = DateSearch::new(goal, 1, 10_000, Rng::new(3));
        let first_probe = search.probe().expect("first probe");
        assert_eq!(first_probe, 5_001);
        search.observe(0);
        let retry = search.probe().expect("retry probe");
        assert!((1..=10_000).contains(&retry));
        assert_ne!(retry, first_probe);
        search.observe(time_of(retry));
        // The retry does not repeat itself: the next probe is a normal step.
        assert_eq!(search.state, SearchState::Idle);
    }

    #[test]
    fn slices_run_newest_first_and_cover_the_budget() {
        // 100 articles behind our first, 20 per slice, budget 1000: five slices.
        assert_eq!(
            backfill_slices(101, 1, 20, 1_000, 1),
            vec![(81, 100), (61, 80), (41, 60), (21, 40), (1, 20)]
        );
    }

    #[test]
    fn slices_stop_at_the_budget_when_it_is_smaller_than_the_gap() {
        assert_eq!(backfill_slices(101, 1, 20, 20, 1), vec![(81, 100)]);
    }

    #[test]
    fn slices_are_clipped_to_the_server_oldest_article() {
        assert_eq!(backfill_slices(10, 5, 20, 1_000, 1), vec![(5, 9)]);
        assert!(backfill_slices(5, 5, 20, 1_000, 1).is_empty());
    }
}
