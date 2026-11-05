//! Dictation statistics: pure aggregation over per-dictation metrics.
//!
//! The pipeline records one [`DictationMetric`] per completed dictation (see
//! `actions::PipelineTimings`); this module turns rows into the summaries the
//! Stats page renders — counts, characters, per-stage average/p50/p90, and
//! per-day buckets — plus the CSV export. Everything here is pure so it can
//! be unit-tested without a database; persistence lives in
//! `managers::history` and the platform glue (frontmost-app name) stays at
//! the call sites.

use chrono::{DateTime, Local, NaiveDate};
use serde::{Deserialize, Serialize};
use specta::Type;
use std::collections::BTreeMap;

pub mod badges;
pub mod habits;

/// Assumed typing speed for Chinese, Japanese and Korean text. Together with
/// [`TYPING_OTHER_CHARS_PER_MINUTE`] it sits at the quick end of ordinary typing,
/// so the time-saved estimate errs low.
pub const TYPING_CJK_CHARS_PER_MINUTE: u32 = 80;
/// Assumed typing speed for everything else: about 50 words per minute.
pub const TYPING_OTHER_CHARS_PER_MINUTE: u32 = 250;

/// Filler words post-processing removed from one dictation, by word.
pub type FillerCounts = BTreeMap<String, u64>;

/// What the user invoked with this recording. Plain dictations, voice
/// edits (rewrite the selected text per a spoken instruction) and voice
/// commands (speech turned into a shell command) are counted separately on
/// the Stats page.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
#[serde(rename_all = "snake_case")]
pub enum DictationKind {
    #[default]
    Dictation,
    VoiceEdit,
    VoiceCommand,
}

impl DictationKind {
    /// Stable string form used in the database and the CSV export.
    pub fn as_str(self) -> &'static str {
        match self {
            DictationKind::Dictation => "dictation",
            DictationKind::VoiceEdit => "voice_edit",
            DictationKind::VoiceCommand => "voice_command",
        }
    }

    /// Parses the database/CSV form; unknown values (future formats) fall
    /// back to a plain dictation rather than failing the whole row.
    pub fn parse(value: &str) -> Self {
        match value {
            "voice_edit" => DictationKind::VoiceEdit,
            "voice_command" => DictationKind::VoiceCommand,
            _ => DictationKind::Dictation,
        }
    }
}

/// How much typing a text would take, split by how fast each part is typed.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct TypedChars {
    pub cjk: u64,
    pub other: u64,
}

impl TypedChars {
    pub fn count(text: &str) -> Self {
        let cjk = text.chars().filter(|c| is_cjk(*c)).count() as u64;
        Self {
            cjk,
            other: text.chars().count() as u64 - cjk,
        }
    }

    /// Estimated time to type this many characters.
    pub fn typing_ms(self) -> u64 {
        self.cjk * 60_000 / TYPING_CJK_CHARS_PER_MINUTE as u64
            + self.other * 60_000 / TYPING_OTHER_CHARS_PER_MINUTE as u64
    }

    /// Whichever takes less time to type. A rewrite can turn a few spoken words
    /// into a long text or a translation, and only the shorter of the two is
    /// typing the user was really spared.
    pub fn cheaper(self, other: Self) -> Self {
        if other.typing_ms() < self.typing_ms() {
            other
        } else {
            self
        }
    }
}

/// Ideographs, kana and hangul. Punctuation, even full-width, is one keystroke
/// and is typed at the speed of everything else.
fn is_cjk(c: char) -> bool {
    matches!(c,
        '\u{2E80}'..='\u{2FDF}'
            | '\u{3040}'..='\u{30FF}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{AC00}'..='\u{D7AF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{FF66}'..='\u{FF9D}'
            | '\u{20000}'..='\u{323AF}')
}

/// What a plain dictation's time-saved estimate is worked out from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Type)]
pub struct TypingBasis {
    /// How long the microphone was recording. This is clock time, not the
    /// sample count: voice activity detection drops the pauses from the
    /// samples, and leaving them out would overstate the time saved.
    pub recording_ms: u64,
    pub typed: TypedChars,
}

/// One completed dictation, as persisted in `dictation_metrics`.
#[derive(Clone, Debug, Serialize, Deserialize, Type)]
pub struct DictationMetric {
    /// Unix timestamp (seconds) of the dictation.
    pub timestamp: i64,
    /// Frontmost application at output time, when it could be read.
    pub app_name: Option<String>,
    /// What the user invoked (plain dictation, voice edit, voice command).
    pub kind: DictationKind,
    /// Characters of the final output text.
    pub char_count: u64,
    /// Model run duration (including any model-load wait).
    pub transcribe_ms: u64,
    /// LLM post-processing call duration (near zero when disabled).
    pub post_process_ms: u64,
    /// Streamed rewrite: time to the first visible token.
    pub first_token_ms: Option<u64>,
    /// Output stage: paste (keystroke path) or typing window (streamed).
    pub output_ms: u64,
    /// Whole stop-to-output pipeline.
    pub total_ms: u64,
    /// Whether the output was typed as it streamed (vs. pasted at the end).
    pub streamed: bool,
    /// Whether post-processing was requested for this dictation.
    pub post_processed: bool,
    /// Only plain dictations have one, and not those recorded before it existed.
    pub typing_basis: Option<TypingBasis>,
    /// Filler words its cleanup removed; empty when there were none. `None` when
    /// there's no cleanup to compare against, see [`habits::removed_fillers`].
    pub filler_removals: Option<FillerCounts>,
}

/// Average and percentile latencies of one pipeline stage.
#[derive(Clone, Copy, Debug, Default, Serialize, Type)]
pub struct StageStats {
    /// Number of dictations contributing to this stage.
    pub count: u64,
    pub avg_ms: f64,
    pub p50_ms: u64,
    pub p90_ms: u64,
}

/// One day of activity, bucketed in the user's local timezone.
#[derive(Clone, Debug, Serialize, Type)]
pub struct DailyStat {
    /// Local date, `YYYY-MM-DD`.
    pub date: String,
    pub dictations: u64,
    pub characters: u64,
    pub avg_total_ms: f64,
}

/// Typing time plain dictations saved compared with typing the same text.
#[derive(Clone, Copy, Debug, Serialize, Type)]
pub struct TimeSavedStats {
    /// Typing time minus time spent, across every counted dictation. Never
    /// below zero.
    pub saved_ms: u64,
    /// Estimated time to type what the counted dictations produced.
    pub typing_ms: u64,
    /// Time the counted dictations took: recording plus processing.
    pub spent_ms: u64,
    pub counted: u64,
    /// Plain dictations recorded before their recording length was tracked.
    pub uncounted: u64,
    pub cjk_chars_per_minute: u32,
    pub other_chars_per_minute: u32,
}

/// Everything the Stats page shows for one range.
#[derive(Clone, Debug, Serialize, Type)]
pub struct StatsSummary {
    pub range_days: u32,
    /// Total runs of every kind.
    pub dictations: u64,
    pub characters: u64,
    pub streamed: u64,
    pub post_processed: u64,
    /// Runs that rewrote the selected text from a spoken instruction.
    pub voice_edits: u64,
    /// Runs that were interpreted as (and possibly executed as) a command.
    pub voice_commands: u64,
    pub transcribe: StageStats,
    pub post_process: StageStats,
    pub first_token: StageStats,
    pub output: StageStats,
    pub total: StageStats,
    pub time_saved: TimeSavedStats,
    pub habits: habits::SpeechHabits,
    /// One bucket per day of the range, oldest first (empty days included).
    pub daily: Vec<DailyStat>,
}

/// A learned-words event row, for the "recently learned" list.
#[derive(Clone, Debug, Serialize, Type)]
pub struct LearnedWordEvent {
    pub word: String,
    /// Unix timestamp (seconds) when the word was learned.
    pub timestamp: i64,
}

/// Linear-interpolation percentile (the common "type 7" estimate, matching
/// numpy's default). `p` is 0–100. Returns 0 for an empty slice; `values`
/// does not need to be sorted.
pub fn percentile(mut values: Vec<u64>, p: f64) -> u64 {
    if values.is_empty() {
        return 0;
    }
    values.sort_unstable();
    let p = p.clamp(0.0, 100.0);
    if values.len() == 1 {
        return values[0];
    }
    let rank = (p / 100.0) * (values.len() - 1) as f64;
    let low = rank.floor() as usize;
    let high = (low + 1).min(values.len() - 1);
    let frac = rank - low as f64;
    let interpolated = values[low] as f64 + (values[high] as f64 - values[low] as f64) * frac;
    interpolated.round() as u64
}

fn stage_stats(values: Vec<u64>) -> StageStats {
    if values.is_empty() {
        return StageStats::default();
    }
    let count = values.len() as u64;
    let sum: u64 = values.iter().sum();
    let avg = sum as f64 / count as f64;
    let p50 = percentile(values.clone(), 50.0);
    let p90 = percentile(values, 90.0);
    StageStats {
        count,
        avg_ms: avg,
        p50_ms: p50,
        p90_ms: p90,
    }
}

/// A unix timestamp in the user's timezone.
fn local_time(timestamp: i64) -> Option<DateTime<Local>> {
    DateTime::from_timestamp(timestamp, 0).map(|utc| utc.with_timezone(&Local))
}

/// Local calendar date (`YYYY-MM-DD`) of a unix timestamp.
pub fn local_date_string(timestamp: i64) -> String {
    local_time(timestamp)
        .map(|local| local.date_naive().to_string())
        .unwrap_or_default()
}

/// Unix timestamp of the start of `date` in the local timezone; ambiguous
/// DST midnights resolve to the earlier interpretation.
pub fn local_midnight_unix(date: NaiveDate) -> i64 {
    use chrono::TimeZone;
    date.and_hms_opt(0, 0, 0)
        .and_then(|naive| Local.from_local_datetime(&naive).earliest())
        .map(|dt| dt.timestamp())
        .unwrap_or_else(|| {
            date.and_hms_opt(0, 0, 0)
                .map_or(0, |n| n.and_utc().timestamp())
        })
}

fn pick_values<'a>(
    in_range: &[&'a DictationMetric],
    f: impl Fn(&'a DictationMetric) -> u64,
) -> Vec<u64> {
    in_range.iter().map(|m| f(m)).collect()
}

/// Adds up the whole set before flooring at zero: flooring each dictation would
/// keep the wins and drop the losses, such as a short word that was quicker to
/// type, and overstate the result.
fn time_saved<'a>(metrics: impl Iterator<Item = &'a DictationMetric>) -> TimeSavedStats {
    let mut stats = TimeSavedStats {
        saved_ms: 0,
        typing_ms: 0,
        spent_ms: 0,
        counted: 0,
        uncounted: 0,
        cjk_chars_per_minute: TYPING_CJK_CHARS_PER_MINUTE,
        other_chars_per_minute: TYPING_OTHER_CHARS_PER_MINUTE,
    };
    for metric in metrics.filter(|m| m.kind == DictationKind::Dictation) {
        match metric.typing_basis {
            Some(basis) => {
                stats.counted += 1;
                stats.typing_ms += basis.typed.typing_ms();
                stats.spent_ms += basis.recording_ms + metric.total_ms;
            }
            None => stats.uncounted += 1,
        }
    }
    stats.saved_ms = stats.typing_ms.saturating_sub(stats.spent_ms);
    stats
}

/// Aggregates `metrics` (any timestamps; they are filtered by local date)
/// into a summary covering the `range_days` calendar days ending on `today`.
pub fn summarize(metrics: &[DictationMetric], range_days: u32, today: NaiveDate) -> StatsSummary {
    let range_days = range_days.max(1);
    let first_day = today - chrono::Days::new(range_days as u64 - 1);

    let in_range: Vec<&DictationMetric> = metrics
        .iter()
        .filter(|m| {
            let Some(utc) = DateTime::from_timestamp(m.timestamp, 0) else {
                return false;
            };
            let date = utc.with_timezone(&Local).date_naive();
            date >= first_day && date <= today
        })
        .collect();

    let mut daily: Vec<DailyStat> = Vec::with_capacity(range_days as usize);
    for i in 0..range_days {
        let day = first_day + chrono::Days::new(i as u64);
        let day_key = day.to_string();
        let buckets: Vec<&&DictationMetric> = in_range
            .iter()
            .filter(|m| local_date_string(m.timestamp) == day_key)
            .collect();
        let totals: Vec<u64> = buckets.iter().map(|m| m.total_ms).collect();
        daily.push(DailyStat {
            date: day_key,
            dictations: buckets.len() as u64,
            characters: buckets.iter().map(|m| m.char_count).sum(),
            avg_total_ms: if totals.is_empty() {
                0.0
            } else {
                totals.iter().sum::<u64>() as f64 / totals.len() as f64
            },
        });
    }

    StatsSummary {
        range_days,
        dictations: in_range.len() as u64,
        characters: in_range.iter().map(|m| m.char_count).sum(),
        streamed: in_range.iter().filter(|m| m.streamed).count() as u64,
        post_processed: in_range.iter().filter(|m| m.post_processed).count() as u64,
        voice_edits: in_range
            .iter()
            .filter(|m| m.kind == DictationKind::VoiceEdit)
            .count() as u64,
        voice_commands: in_range
            .iter()
            .filter(|m| m.kind == DictationKind::VoiceCommand)
            .count() as u64,
        transcribe: stage_stats(pick_values(&in_range, |m| m.transcribe_ms)),
        post_process: stage_stats(pick_values(&in_range, |m| m.post_process_ms)),
        // First-token latency only exists for streamed rewrites; skipped
        // entries must not drag the average down as zeros.
        first_token: stage_stats(in_range.iter().filter_map(|m| m.first_token_ms).collect()),
        output: stage_stats(pick_values(&in_range, |m| m.output_ms)),
        total: stage_stats(pick_values(&in_range, |m| m.total_ms)),
        time_saved: time_saved(in_range.iter().copied()),
        habits: habits::speech_habits(&in_range),
        daily,
    }
}

/// Renders metrics as CSV, oldest first: one header row plus one row per
/// dictation. Timestamps are rendered in the user's timezone; fields are
/// escaped with the usual RFC 4180 rules.
pub fn metrics_to_csv(metrics: &mut [DictationMetric]) -> String {
    metrics.sort_by_key(|m| m.timestamp);
    let mut out =
        String::from("timestamp,app,kind,characters,transcribe_ms,post_process_ms,first_token_ms,output_ms,total_ms,streamed,post_processed\n");
    for m in metrics.iter() {
        let ts = DateTime::from_timestamp(m.timestamp, 0)
            .map(|utc| utc.with_timezone(&Local).to_rfc3339())
            .unwrap_or_default();
        let app = csv_field(m.app_name.as_deref().unwrap_or(""));
        out.push_str(&format!(
            "{},{},{},{},{},{},{},{},{},{},{}\n",
            csv_field(&ts),
            app,
            m.kind.as_str(),
            m.char_count,
            m.transcribe_ms,
            m.post_process_ms,
            m.first_token_ms.map(|v| v.to_string()).unwrap_or_default(),
            m.output_ms,
            m.total_ms,
            m.streamed,
            m.post_processed,
        ));
    }
    out
}

/// Escapes one CSV field (RFC 4180: quote when needed, double the quotes).
pub fn csv_field(value: &str) -> String {
    if value.contains(',') || value.contains('"') || value.contains('\n') || value.contains('\r') {
        format!("\"{}\"", value.replace('"', "\"\""))
    } else {
        value.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::NaiveDate;

    fn metric(ts: i64, chars: u64, total: u64) -> DictationMetric {
        DictationMetric {
            timestamp: ts,
            app_name: Some("TestApp".to_string()),
            kind: DictationKind::Dictation,
            char_count: chars,
            transcribe_ms: total / 2,
            post_process_ms: 10,
            first_token_ms: None,
            output_ms: 50,
            total_ms: total,
            streamed: false,
            post_processed: false,
            typing_basis: None,
            filler_removals: None,
        }
    }

    /// A plain dictation today that recorded for `recording_ms` and took
    /// `total_ms` to process, with `text` as what it typed.
    fn timed(text: &str, recording_ms: u64, total_ms: u64) -> DictationMetric {
        let mut m = metric(
            local_midnight_unix(date("2026-07-10")) + 60,
            text.chars().count() as u64,
            total_ms,
        );
        m.typing_basis = Some(TypingBasis {
            recording_ms,
            typed: TypedChars::count(text),
        });
        m
    }

    fn date(s: &str) -> NaiveDate {
        NaiveDate::parse_from_str(s, "%Y-%m-%d").expect("valid date")
    }

    #[test]
    fn percentile_interpolates_linearly() {
        // rank 0.5·(5-1)=2 → exact element
        assert_eq!(percentile(vec![10, 20, 30, 40, 50], 50.0), 30);
        // rank 0.9·4=3.6 → 40 + 0.6·(50-40) = 46
        assert_eq!(percentile(vec![10, 20, 30, 40, 50], 90.0), 46);
        // unsorted input is sorted first
        assert_eq!(percentile(vec![50, 10, 40, 20, 30], 50.0), 30);
    }

    #[test]
    fn percentile_handles_edges() {
        assert_eq!(percentile(vec![], 90.0), 0);
        assert_eq!(percentile(vec![7], 10.0), 7);
        assert_eq!(percentile(vec![7], 99.0), 7);
        assert_eq!(percentile(vec![1, 2], 0.0), 1);
        assert_eq!(percentile(vec![1, 2], 100.0), 2);
    }

    #[test]
    fn summarize_counts_only_days_inside_the_range() {
        let today = date("2026-07-10");
        let metrics = vec![
            metric(local_midnight_unix(date("2026-07-10")) + 3600, 10, 100),
            metric(local_midnight_unix(date("2026-07-09")) + 3600, 20, 200),
            metric(local_midnight_unix(date("2026-07-01")) + 3600, 99, 999),
        ];

        let week = summarize(&metrics, 7, today);
        assert_eq!(week.dictations, 2);
        assert_eq!(week.characters, 30);
        assert_eq!(week.daily.len(), 7);
        // oldest bucket first, empty days included
        assert_eq!(
            week.daily.first().map(|d| d.date.as_str()),
            Some("2026-07-04")
        );
        let last = week.daily.last().expect("non-empty");
        assert_eq!(last.date, "2026-07-10");
        assert_eq!(last.dictations, 1);
        assert_eq!(last.characters, 10);
        assert_eq!(last.avg_total_ms, 100.0);
    }

    #[test]
    fn summarize_today_range_has_one_bucket() {
        let today = date("2026-07-10");
        let metrics = vec![metric(local_midnight_unix(today) + 60, 5, 40)];

        let s = summarize(&metrics, 1, today);
        assert_eq!(s.range_days, 1);
        assert_eq!(s.daily.len(), 1);
        assert_eq!(s.dictations, 1);
    }

    #[test]
    fn summarize_aggregates_stage_stats() {
        let today = date("2026-07-10");
        let mut m1 = metric(local_midnight_unix(today) + 60, 1, 100);
        m1.transcribe_ms = 100;
        m1.streamed = true;
        m1.first_token_ms = Some(30);
        let mut m2 = metric(local_midnight_unix(today) + 120, 2, 200);
        m2.transcribe_ms = 300;
        m2.post_processed = true;

        let s = summarize(&[m1, m2], 1, today);
        assert_eq!(s.transcribe.count, 2);
        assert_eq!(s.transcribe.avg_ms, 200.0);
        // p50 of [100, 300] = 200; p90 = 280
        assert_eq!(s.transcribe.p50_ms, 200);
        assert_eq!(s.transcribe.p90_ms, 280);
        // first token only counts streamed entries
        assert_eq!(s.first_token.count, 1);
        assert_eq!(s.first_token.p50_ms, 30);
        assert_eq!(s.streamed, 1);
        assert_eq!(s.post_processed, 1);
        assert_eq!(s.total.count, 2);
    }

    #[test]
    fn summarize_counts_kinds_separately() {
        let today = date("2026-07-10");
        let mut edit = metric(local_midnight_unix(today) + 60, 5, 100);
        edit.kind = DictationKind::VoiceEdit;
        edit.post_processed = true;
        let mut command = metric(local_midnight_unix(today) + 120, 3, 80);
        command.kind = DictationKind::VoiceCommand;

        let s = summarize(
            &[metric(local_midnight_unix(today), 9, 90), edit, command],
            1,
            today,
        );

        // `dictations` stays the total across kinds.
        assert_eq!(s.dictations, 3);
        assert_eq!(s.voice_edits, 1);
        assert_eq!(s.voice_commands, 1);
    }

    #[test]
    fn kind_roundtrips_through_strings() {
        for kind in [
            DictationKind::Dictation,
            DictationKind::VoiceEdit,
            DictationKind::VoiceCommand,
        ] {
            assert_eq!(DictationKind::parse(kind.as_str()), kind);
        }
        // Unknown values degrade to a plain dictation instead of failing.
        assert_eq!(DictationKind::parse("telepathy"), DictationKind::Dictation);
        assert_eq!(DictationKind::parse(""), DictationKind::Dictation);
    }

    #[test]
    fn summarize_with_no_metrics_returns_zeroed_summary() {
        let s = summarize(&[], 30, date("2026-07-10"));
        assert_eq!(s.dictations, 0);
        assert_eq!(s.characters, 0);
        assert_eq!(s.daily.len(), 30);
        assert!(s.daily.iter().all(|d| d.dictations == 0));
        assert_eq!(s.transcribe.avg_ms, 0.0);
        assert_eq!(s.transcribe.p90_ms, 0);
    }

    #[test]
    fn typed_chars_splits_by_typing_speed() {
        assert_eq!(TypedChars::count(""), TypedChars { cjk: 0, other: 0 });
        assert_eq!(
            TypedChars::count("你好世界"),
            TypedChars { cjk: 4, other: 0 }
        );
        assert_eq!(TypedChars::count("hello"), TypedChars { cjk: 0, other: 5 });
        assert_eq!(
            TypedChars::count("用 Rust 写"),
            TypedChars { cjk: 2, other: 6 }
        );
        // Punctuation is one keystroke, full-width or not.
        assert_eq!(
            TypedChars::count("好，好。a,"),
            TypedChars { cjk: 2, other: 4 }
        );
        // Kana and hangul count with ideographs.
        assert_eq!(
            TypedChars::count("かなカナ한글"),
            TypedChars { cjk: 6, other: 0 }
        );
    }

    #[test]
    fn typing_time_uses_each_scripts_speed() {
        let one_minute_each = TypedChars {
            cjk: TYPING_CJK_CHARS_PER_MINUTE as u64,
            other: 0,
        };
        assert_eq!(one_minute_each.typing_ms(), 60_000);
        let one_minute_each = TypedChars {
            cjk: 0,
            other: TYPING_OTHER_CHARS_PER_MINUTE as u64,
        };
        assert_eq!(one_minute_each.typing_ms(), 60_000);
        assert_eq!(TypedChars::default().typing_ms(), 0);
    }

    #[test]
    fn cheaper_keeps_the_text_that_is_quicker_to_type() {
        let spoken = TypedChars::count("帮我写封邮件");
        let expanded = TypedChars::count(&"很长的邮件正文".repeat(50));
        assert_eq!(spoken.cheaper(expanded), spoken);
        assert_eq!(expanded.cheaper(spoken), spoken);
        // Across scripts it compares time, not length: 4 ideographs take longer
        // than 10 Latin characters.
        let chinese = TypedChars::count("你好世界");
        let english = TypedChars::count("hello word");
        assert_eq!(chinese.cheaper(english), english);
    }

    #[test]
    fn time_saved_weighs_chinese_and_english_at_their_own_speed() {
        let today = date("2026-07-10");
        let chinese = "字".repeat(80); // one minute to type
        let english = "a".repeat(250); // one minute to type

        let s = summarize(&[timed(&chinese, 10_000, 2_000)], 1, today).time_saved;
        assert_eq!(s.typing_ms, 60_000);
        assert_eq!(s.spent_ms, 12_000);
        assert_eq!(s.saved_ms, 48_000);
        assert_eq!(s.counted, 1);

        let s = summarize(&[timed(&english, 10_000, 2_000)], 1, today).time_saved;
        assert_eq!(s.typing_ms, 60_000);
        assert_eq!(s.saved_ms, 48_000);
    }

    #[test]
    fn time_saved_leaves_out_older_dictations_and_says_how_many() {
        let today = date("2026-07-10");
        let older = metric(local_midnight_unix(today) + 60, 5_000, 100);

        let s = summarize(std::slice::from_ref(&older), 1, today).time_saved;
        assert_eq!(s.counted, 0);
        assert_eq!(s.uncounted, 1);
        assert_eq!(s.saved_ms, 0);
        assert_eq!(s.typing_ms, 0);

        let newer = timed(&"字".repeat(80), 10_000, 2_000);
        let s = summarize(&[older, newer], 1, today).time_saved;
        assert_eq!(s.counted, 1);
        assert_eq!(s.uncounted, 1);
        assert_eq!(s.saved_ms, 48_000);
    }

    #[test]
    fn time_saved_only_counts_plain_dictations() {
        let today = date("2026-07-10");
        let mut edit = timed(&"字".repeat(80), 1_000, 1_000);
        edit.kind = DictationKind::VoiceEdit;
        let mut command = metric(local_midnight_unix(today) + 60, 80, 100);
        command.kind = DictationKind::VoiceCommand;

        let s = summarize(&[edit, command], 1, today).time_saved;
        assert_eq!(s.counted, 0);
        assert_eq!(s.uncounted, 0);
        assert_eq!(s.saved_ms, 0);
    }

    #[test]
    fn time_saved_lets_slow_dictations_offset_quick_ones() {
        let today = date("2026-07-10");
        let quick = timed(&"字".repeat(80), 10_000, 2_000); // +48s
        let slow = timed("好", 20_000, 2_000); // 0.75s to type, -21.25s

        let s = summarize(&[quick, slow], 1, today).time_saved;
        assert_eq!(s.typing_ms, 60_750);
        assert_eq!(s.spent_ms, 34_000);
        assert_eq!(s.saved_ms, 26_750);
    }

    #[test]
    fn time_saved_stops_at_zero_but_reports_both_sides() {
        let today = date("2026-07-10");
        let s = summarize(&[timed("好", 20_000, 2_000)], 1, today).time_saved;
        assert_eq!(s.saved_ms, 0);
        assert_eq!(s.typing_ms, 750);
        assert_eq!(s.spent_ms, 22_000);
    }

    #[test]
    fn time_saved_follows_the_range() {
        let today = date("2026-07-10");
        let mut last_month = timed(&"字".repeat(80), 10_000, 2_000);
        last_month.timestamp = local_midnight_unix(date("2026-06-20")) + 60;

        assert_eq!(
            summarize(std::slice::from_ref(&last_month), 7, today)
                .time_saved
                .counted,
            0
        );
        assert_eq!(summarize(&[last_month], 30, today).time_saved.counted, 1);
    }

    #[test]
    fn time_saved_is_zero_without_data_and_still_states_its_speeds() {
        let s = summarize(&[], 7, date("2026-07-10")).time_saved;
        assert_eq!(s.saved_ms, 0);
        assert_eq!(s.counted, 0);
        assert_eq!(s.uncounted, 0);
        assert_eq!(s.cjk_chars_per_minute, TYPING_CJK_CHARS_PER_MINUTE);
        assert_eq!(s.other_chars_per_minute, TYPING_OTHER_CHARS_PER_MINUTE);
    }

    #[test]
    fn csv_escapes_and_orders_rows() {
        let today = date("2026-07-10");
        let mut m1 = metric(local_midnight_unix(today) + 60, 3, 120);
        m1.app_name = Some("Editor, \"Pro\"".to_string());
        m1.first_token_ms = Some(45);
        m1.streamed = true;
        let m2 = metric(local_midnight_unix(today) + 120, 4, 80);

        let csv = metrics_to_csv(&mut [m1, m2]);
        let lines: Vec<&str> = csv.lines().collect();
        assert_eq!(
            lines[0],
            "timestamp,app,kind,characters,transcribe_ms,post_process_ms,first_token_ms,output_ms,total_ms,streamed,post_processed"
        );
        assert_eq!(lines.len(), 3);
        assert!(lines[1].contains("\"Editor, \"\"Pro\"\"\""));
        assert!(lines[1].ends_with("dictation,3,60,10,45,50,120,true,false"));
        assert!(lines[2].ends_with("dictation,4,40,10,,50,80,false,false"));
    }

    #[test]
    fn csv_field_quotes_only_when_needed() {
        assert_eq!(csv_field("plain"), "plain");
        assert_eq!(csv_field("a,b"), "\"a,b\"");
        assert_eq!(csv_field("say \"hi\""), "\"say \"\"hi\"\"\"");
        assert_eq!(csv_field("line\nbreak"), "\"line\nbreak\"");
    }

    #[test]
    fn local_date_string_uses_local_calendar_day() {
        // 2026-07-10T00:30Z is still July 9 in the Americas.
        let ts = DateTime::parse_from_rfc3339("2026-07-10T00:30:00Z")
            .expect("valid ts")
            .timestamp();
        let day = local_date_string(ts);
        assert!(day == "2026-07-10" || day == "2026-07-09");
    }
}
