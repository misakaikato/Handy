//! Achievement badges, worked out from the metric rows on every read.
//!
//! Nothing is stored on purpose: a badge says what the current statistics show,
//! so removing those statistics takes the badge with them. Clearing
//! `transcription_history` doesn't affect them, as they only read
//! `dictation_metrics`.

use super::{local_time, time_saved, DictationKind, DictationMetric};
use chrono::{NaiveDate, Timelike};
use serde::Serialize;
use specta::Type;

const STREAK_DAYS: u64 = 7;
const TOTAL_CHARS: u64 = 100_000;
const TOTAL_DICTATIONS: u64 = 1_000;
const NIGHT_DICTATIONS: u64 = 20;
const CLEAN_DICTATIONS: u64 = 10;
const SAVED_MINUTES: u64 = 60;

/// The small hours end at this local hour.
const NIGHT_ENDS_AT_HOUR: u32 = 5;
/// A short phrase being free of filler words proves nothing.
const CLEAN_MIN_CHARS: u64 = 20;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum BadgeId {
    WeekStreak,
    HundredThousandChars,
    ThousandDictations,
    NightOwl,
    CleanTalker,
    HourSaved,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Type)]
pub struct Badge {
    pub id: BadgeId,
    /// How far along, stopping at `target`.
    pub progress: u64,
    pub target: u64,
    pub unlocked: bool,
}

impl Badge {
    fn new(id: BadgeId, value: u64, target: u64) -> Self {
        Self {
            id,
            progress: value.min(target),
            target,
            unlocked: value >= target,
        }
    }
}

/// Most consecutive calendar days among `dates`, in any order and with repeats.
/// Counting calendar days keeps a daylight-saving change from breaking a streak.
pub fn longest_streak(mut dates: Vec<NaiveDate>) -> u64 {
    dates.sort_unstable();
    dates.dedup();
    let mut longest = 0;
    let mut current = 0;
    let mut previous: Option<NaiveDate> = None;
    for date in dates {
        current = match previous.and_then(|day| day.succ_opt()) {
            Some(next_day) if next_day == date => current + 1,
            _ => 1,
        };
        longest = longest.max(current);
        previous = Some(date);
    }
    longest
}

/// Every badge, unlocked or not, from all of the user's metric rows.
pub fn badges(metrics: &[DictationMetric]) -> Vec<Badge> {
    let streak = longest_streak(
        metrics
            .iter()
            .filter_map(|m| local_time(m.timestamp))
            .map(|local| local.date_naive())
            .collect(),
    );
    let chars: u64 = metrics.iter().map(|m| m.char_count).sum();
    let at_night = metrics
        .iter()
        .filter_map(|m| local_time(m.timestamp))
        .filter(|local| local.hour() < NIGHT_ENDS_AT_HOUR)
        .count() as u64;
    let clean = metrics
        .iter()
        .filter(|m| {
            m.kind == DictationKind::Dictation
                && m.char_count >= CLEAN_MIN_CHARS
                && m.filler_removals.as_ref().is_some_and(|f| f.is_empty())
        })
        .count() as u64;
    let saved_minutes = time_saved(metrics.iter()).saved_ms / 60_000;

    vec![
        Badge::new(BadgeId::WeekStreak, streak, STREAK_DAYS),
        Badge::new(BadgeId::HundredThousandChars, chars, TOTAL_CHARS),
        Badge::new(
            BadgeId::ThousandDictations,
            metrics.len() as u64,
            TOTAL_DICTATIONS,
        ),
        Badge::new(BadgeId::NightOwl, at_night, NIGHT_DICTATIONS),
        Badge::new(BadgeId::CleanTalker, clean, CLEAN_DICTATIONS),
        Badge::new(BadgeId::HourSaved, saved_minutes, SAVED_MINUTES),
    ]
}

#[cfg(test)]
mod tests {
    use super::super::{local_midnight_unix, TypedChars, TypingBasis};
    use super::*;

    fn day(number: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 7, number).expect("valid date")
    }

    fn metric(timestamp: i64, char_count: u64) -> DictationMetric {
        DictationMetric {
            timestamp,
            app_name: None,
            kind: DictationKind::Dictation,
            char_count,
            transcribe_ms: 100,
            post_process_ms: 0,
            first_token_ms: None,
            output_ms: 10,
            total_ms: 200,
            streamed: false,
            post_processed: false,
            typing_basis: None,
            filler_removals: None,
        }
    }

    /// Noon on the given day of July, away from any midnight boundary.
    fn noon(number: u32) -> i64 {
        local_midnight_unix(day(number)) + 12 * 3600
    }

    fn badge(metrics: &[DictationMetric], id: BadgeId) -> Badge {
        badges(metrics)
            .into_iter()
            .find(|b| b.id == id)
            .expect("every badge is listed")
    }

    #[test]
    fn no_data_lists_every_badge_locked_at_zero() {
        let all = badges(&[]);
        assert_eq!(all.len(), 6);
        assert!(all.iter().all(|b| !b.unlocked && b.progress == 0));
    }

    #[test]
    fn streak_counts_consecutive_days_in_any_order_with_repeats() {
        assert_eq!(longest_streak(vec![]), 0);
        assert_eq!(longest_streak(vec![day(3)]), 1);
        assert_eq!(longest_streak(vec![day(3), day(3), day(3)]), 1);
        assert_eq!(longest_streak(vec![day(5), day(3), day(4)]), 3);
        // A gap restarts it; the longest run wins, wherever it falls.
        assert_eq!(
            longest_streak(vec![day(1), day(2), day(4), day(5), day(6), day(9)]),
            3
        );
    }

    #[test]
    fn streak_crosses_a_month_boundary() {
        let june_30 = NaiveDate::from_ymd_opt(2026, 6, 30).expect("valid date");
        assert_eq!(longest_streak(vec![june_30, day(1)]), 2);
    }

    #[test]
    fn streak_badge_unlocks_at_exactly_seven_days() {
        let six: Vec<DictationMetric> = (1..=6).map(|d| metric(noon(d), 1)).collect();
        let locked = badge(&six, BadgeId::WeekStreak);
        assert_eq!(locked.progress, 6);
        assert!(!locked.unlocked);

        let seven: Vec<DictationMetric> = (1..=7).map(|d| metric(noon(d), 1)).collect();
        let unlocked = badge(&seven, BadgeId::WeekStreak);
        assert_eq!(unlocked.progress, 7);
        assert!(unlocked.unlocked);
    }

    #[test]
    fn streak_goes_by_local_date_not_elapsed_time() {
        // A minute apart, on either side of local midnight: two days.
        let midnight = local_midnight_unix(day(10));
        let metrics = [metric(midnight - 30, 1), metric(midnight + 30, 1)];
        assert_eq!(badge(&metrics, BadgeId::WeekStreak).progress, 2);
        // Almost a whole day apart within one local day: one.
        let metrics = [metric(midnight + 30, 1), metric(midnight + 86_000, 1)];
        assert_eq!(badge(&metrics, BadgeId::WeekStreak).progress, 1);
    }

    #[test]
    fn characters_badge_checks_its_boundary_and_stops_at_the_target() {
        let below = badge(
            &[metric(noon(1), TOTAL_CHARS - 1)],
            BadgeId::HundredThousandChars,
        );
        assert_eq!(below.progress, TOTAL_CHARS - 1);
        assert!(!below.unlocked);

        let exact = badge(
            &[metric(noon(1), TOTAL_CHARS)],
            BadgeId::HundredThousandChars,
        );
        assert!(exact.unlocked);

        let past = badge(
            &[metric(noon(1), TOTAL_CHARS * 3)],
            BadgeId::HundredThousandChars,
        );
        assert_eq!(past.progress, TOTAL_CHARS);
        assert!(past.unlocked);
    }

    #[test]
    fn dictations_badge_counts_every_kind() {
        let mut edit = metric(noon(1), 1);
        edit.kind = DictationKind::VoiceEdit;
        let metrics = [metric(noon(1), 1), edit];
        assert_eq!(badge(&metrics, BadgeId::ThousandDictations).progress, 2);
    }

    #[test]
    fn night_owl_covers_local_midnight_up_to_five() {
        let midnight = local_midnight_unix(day(10));
        let metrics = [
            metric(midnight, 1),                // 00:00 counts
            metric(midnight + 5 * 3600 - 1, 1), // 04:59:59 counts
            metric(midnight + 5 * 3600, 1),     // 05:00 doesn't
            metric(midnight - 1, 1),            // 23:59:59 doesn't
        ];
        assert_eq!(badge(&metrics, BadgeId::NightOwl).progress, 2);
    }

    #[test]
    fn clean_talker_needs_a_long_cleaned_dictation_without_fillers() {
        let mut clean = metric(noon(1), CLEAN_MIN_CHARS);
        clean.filler_removals = Some(Default::default());
        let mut too_short = metric(noon(1), CLEAN_MIN_CHARS - 1);
        too_short.filler_removals = Some(Default::default());
        let mut had_fillers = metric(noon(1), 50);
        had_fillers.filler_removals = Some([("那个".to_string(), 1)].into_iter().collect());
        // Without post-processing there's no telling, so it doesn't count.
        let not_compared = metric(noon(1), 50);
        let mut voice_edit = clean.clone();
        voice_edit.kind = DictationKind::VoiceEdit;

        let metrics = [clean, too_short, had_fillers, not_compared, voice_edit];
        assert_eq!(badge(&metrics, BadgeId::CleanTalker).progress, 1);
    }

    #[test]
    fn hour_saved_uses_the_time_saved_estimate_in_whole_minutes() {
        let mut metric_saving = metric(noon(1), 0);
        metric_saving.total_ms = 0;
        metric_saving.typing_basis = Some(TypingBasis {
            recording_ms: 30_000,
            typed: TypedChars {
                cjk: 80 * 3, // three minutes to type
                other: 0,
            },
        });
        // 3 min to type - 30 s spent = 2.5 min, shown as 2.
        assert_eq!(badge(&[metric_saving], BadgeId::HourSaved).progress, 2);
        // Older dictations can't add to it.
        assert_eq!(
            badge(&[metric(noon(1), 5_000)], BadgeId::HourSaved).progress,
            0
        );
    }
}
