//! Speech habits: filler words, when they cluster, and the fastest dictation.
//!
//! A filler word is only counted when post-processing removed it. Matching the
//! raw transcript alone would also count the ordinary uses, such as the 那个 in
//! 那个文件, and a cleanup leaves those in place. Only the counts are stored,
//! never the text, and they go in `dictation_metrics` because
//! `transcription_history` keeps just the last few dictations by default.

use super::{local_time, DictationKind, DictationMetric, FillerCounts};
use chrono::Timelike;
use serde::Serialize;
use specta::Type;
use std::collections::{BTreeMap, HashMap};

/// The filler words counted, longest first so 就是说 isn't also read as 就是.
const FILLER_WORDS: &[&str] = &[
    "basically",
    "literally",
    "you know",
    "actually",
    "kind of",
    "sort of",
    "i mean",
    "like",
    "怎么说呢",
    "就是说",
    "然后呢",
    "你知道",
    "那个",
    "这个",
    "就是",
    "然后",
    "对吧",
    "um",
    "uh",
    "嗯",
    "啊",
    "呃",
];

/// Below this share of its words surviving, the output is a rewrite or a
/// translation rather than a cleanup, and whatever went missing says nothing
/// about filler words.
const MIN_RETAINED_SHARE: f64 = 0.5;

const TOP_FILLERS: usize = 5;

/// Shorter takes make the speed mostly a measure of when the key was pressed.
const FASTEST_MIN_RECORDING_MS: u64 = 3_000;
const FASTEST_MIN_CHARS: u64 = 10;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Type)]
pub struct FillerCount {
    pub word: String,
    pub count: u64,
}

/// Speech habits over one range.
#[derive(Clone, Debug, Default, Serialize, Type)]
pub struct SpeechHabits {
    /// Filler words removed across the compared dictations.
    pub fillers_removed: u64,
    /// The most frequent, most frequent first.
    pub top_fillers: Vec<FillerCount>,
    /// Plain dictations with a cleanup to compare against.
    pub compared: u64,
    /// Plain dictations without one: no post-processing, a rewrite beyond
    /// comparison, or recorded before filler words were counted.
    pub not_compared: u64,
    /// Local hour (0-23) with the most filler words; `None` without any.
    pub peak_hour: Option<u8>,
    /// Characters per minute of recording, fastest dictation of the range.
    pub fastest_chars_per_minute: Option<u64>,
}

/// Filler words in `text`, each occurrence counted once.
fn count_fillers(text: &str) -> BTreeMap<&'static str, u64> {
    let chars: Vec<char> = text.to_lowercase().chars().collect();
    let mut counts = BTreeMap::new();
    let mut at = 0;
    while at < chars.len() {
        match FILLER_WORDS.iter().find(|word| filler_at(&chars, at, word)) {
            Some(word) => {
                *counts.entry(*word).or_insert(0) += 1;
                at += word.chars().count();
            }
            None => at += 1,
        }
    }
    counts
}

/// Latin words have to stand alone, so "um" doesn't match in "umbrella". Chinese
/// has no word boundaries to check.
fn filler_at(chars: &[char], at: usize, word: &str) -> bool {
    let word: Vec<char> = word.chars().collect();
    let end = at + word.len();
    if end > chars.len() || chars[at..end] != word[..] {
        return false;
    }
    !word[0].is_ascii_alphanumeric()
        || (!(at > 0 && chars[at - 1].is_ascii_alphanumeric())
            && !chars.get(end).is_some_and(char::is_ascii_alphanumeric))
}

/// Words to compare two texts by: Latin runs whole, everything else one character
/// at a time, without spacing or punctuation.
fn words(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut latin = String::new();
    for c in text.to_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            latin.push(c);
            continue;
        }
        if !latin.is_empty() {
            words.push(std::mem::take(&mut latin));
        }
        if c.is_alphanumeric() {
            words.push(c.to_string());
        }
    }
    if !latin.is_empty() {
        words.push(latin);
    }
    words
}

fn is_cleanup_of(spoken: &str, cleaned: &str) -> bool {
    let spoken = words(spoken);
    if spoken.is_empty() {
        return false;
    }
    let mut available: HashMap<String, u64> = HashMap::new();
    for word in words(cleaned) {
        *available.entry(word).or_insert(0) += 1;
    }
    let retained = spoken
        .iter()
        .filter(|word| match available.get_mut(*word) {
            Some(left) if *left > 0 => {
                *left -= 1;
                true
            }
            _ => false,
        })
        .count();
    retained as f64 / spoken.len() as f64 >= MIN_RETAINED_SHARE
}

/// The filler words in `spoken` that are gone from `cleaned`. Empty when none
/// were; `None` when `cleaned` isn't a cleanup of `spoken` at all.
pub fn removed_fillers(spoken: &str, cleaned: &str) -> Option<FillerCounts> {
    if !is_cleanup_of(spoken, cleaned) {
        return None;
    }
    let kept = count_fillers(cleaned);
    Some(
        count_fillers(spoken)
            .into_iter()
            .filter_map(|(word, count)| {
                let removed = count.saturating_sub(kept.get(word).copied().unwrap_or(0));
                (removed > 0).then(|| (word.to_string(), removed))
            })
            .collect(),
    )
}

/// `metrics` are already narrowed to one range.
pub fn speech_habits(metrics: &[&DictationMetric]) -> SpeechHabits {
    let mut habits = SpeechHabits::default();
    let mut by_word: BTreeMap<&str, u64> = BTreeMap::new();
    let mut by_hour = [0u64; 24];

    for metric in metrics
        .iter()
        .filter(|m| m.kind == DictationKind::Dictation)
    {
        habits.fastest_chars_per_minute = habits
            .fastest_chars_per_minute
            .max(chars_per_minute(metric));

        let Some(removals) = &metric.filler_removals else {
            habits.not_compared += 1;
            continue;
        };
        habits.compared += 1;
        let removed: u64 = removals.values().sum();
        habits.fillers_removed += removed;
        for (word, count) in removals {
            *by_word.entry(word).or_insert(0) += count;
        }
        if let Some(local) = local_time(metric.timestamp) {
            by_hour[local.hour() as usize] += removed;
        }
    }

    let mut top: Vec<FillerCount> = by_word
        .into_iter()
        .map(|(word, count)| FillerCount {
            word: word.to_string(),
            count,
        })
        .collect();
    top.sort_by(|a, b| b.count.cmp(&a.count).then_with(|| a.word.cmp(&b.word)));
    top.truncate(TOP_FILLERS);
    habits.top_fillers = top;

    // Earliest hour wins a tie.
    habits.peak_hour = (0..24u8)
        .filter(|hour| by_hour[*hour as usize] > 0)
        .max_by_key(|hour| (by_hour[*hour as usize], std::cmp::Reverse(*hour)));
    habits
}

fn chars_per_minute(metric: &DictationMetric) -> Option<u64> {
    let basis = metric.typing_basis?;
    let chars = basis.typed.cjk + basis.typed.other;
    (basis.recording_ms >= FASTEST_MIN_RECORDING_MS && chars >= FASTEST_MIN_CHARS)
        .then(|| chars * 60_000 / basis.recording_ms)
}

#[cfg(test)]
mod tests {
    use super::super::{local_midnight_unix, TypedChars, TypingBasis};
    use super::*;
    use chrono::NaiveDate;

    fn at_hour(hour: i64) -> i64 {
        let day = NaiveDate::from_ymd_opt(2026, 7, 10).expect("valid date");
        local_midnight_unix(day) + hour * 3600
    }

    fn plain(hour: i64, removals: Option<&[(&str, u64)]>) -> DictationMetric {
        DictationMetric {
            timestamp: at_hour(hour),
            app_name: None,
            kind: DictationKind::Dictation,
            char_count: 30,
            transcribe_ms: 100,
            post_process_ms: 10,
            first_token_ms: None,
            output_ms: 10,
            total_ms: 200,
            streamed: false,
            post_processed: removals.is_some(),
            typing_basis: None,
            filler_removals: removals.map(|list| {
                list.iter()
                    .map(|(word, count)| (word.to_string(), *count))
                    .collect()
            }),
        }
    }

    fn removed(spoken: &str, cleaned: &str) -> Vec<(String, u64)> {
        removed_fillers(spoken, cleaned)
            .expect("a cleanup")
            .into_iter()
            .collect()
    }

    fn pair(word: &str, count: u64) -> (String, u64) {
        (word.to_string(), count)
    }

    #[test]
    fn filler_words_are_listed_longest_first() {
        let lengths: Vec<usize> = FILLER_WORDS.iter().map(|w| w.chars().count()).collect();
        assert!(lengths.windows(2).all(|pair| pair[0] >= pair[1]));
    }

    #[test]
    fn only_what_the_cleanup_removed_counts() {
        // The first 那个 is a filler, the second a real word that stays.
        assert_eq!(
            removed("那个把那个文件发给他", "把那个文件发给他"),
            vec![pair("那个", 1)]
        );
    }

    #[test]
    fn nothing_removed_is_an_empty_result_not_none() {
        assert_eq!(removed("把文件发给他", "把文件发给他。"), vec![]);
        assert_eq!(removed("那个文件发给他", "那个文件发给他"), vec![]);
    }

    #[test]
    fn a_longer_filler_is_not_also_counted_as_the_shorter_one() {
        assert_eq!(
            removed("就是说今天开会", "今天开会"),
            vec![pair("就是说", 1)]
        );
    }

    #[test]
    fn mixed_chinese_and_english_are_both_counted() {
        assert_eq!(
            removed(
                "嗯我们 basically 要改 API, you know 那个接口",
                "我们要改 API，接口"
            ),
            vec![
                pair("basically", 1),
                pair("you know", 1),
                pair("嗯", 1),
                pair("那个", 1)
            ]
        );
    }

    #[test]
    fn latin_fillers_match_whole_words_in_any_case() {
        assert_eq!(
            removed(
                "Um the umbrella is, LIKE, likely here",
                "the umbrella is likely here"
            ),
            vec![pair("like", 1), pair("um", 1)]
        );
        // A Latin word next to Chinese still stands alone.
        assert_eq!(removed("um这个项目", "这个项目"), vec![pair("um", 1)]);
    }

    #[test]
    fn a_rewrite_or_translation_is_not_a_cleanup() {
        assert_eq!(
            removed_fillers("那个今天开会吗", "Is the meeting today?"),
            None
        );
        assert_eq!(
            removed_fillers("um is the meeting today", "今天开会吗"),
            None
        );
        assert_eq!(
            removed_fillers("um is the meeting today", "la reunion es hoy"),
            None
        );
        assert_eq!(removed_fillers("", "什么"), None);
        assert_eq!(removed_fillers("，。", "什么"), None);
    }

    #[test]
    fn dictations_without_a_cleanup_are_not_compared() {
        let metrics = [plain(9, None), plain(9, Some(&[("那个", 2)]))];
        let refs: Vec<&DictationMetric> = metrics.iter().collect();

        let habits = speech_habits(&refs);
        assert_eq!(habits.compared, 1);
        assert_eq!(habits.not_compared, 1);
        assert_eq!(habits.fillers_removed, 2);
    }

    #[test]
    fn nothing_to_compare_says_so_rather_than_zero_fillers_found() {
        let metrics = [plain(9, None)];
        let refs: Vec<&DictationMetric> = metrics.iter().collect();

        let habits = speech_habits(&refs);
        assert_eq!(habits.compared, 0);
        assert_eq!(habits.not_compared, 1);
        assert_eq!(habits.fillers_removed, 0);
        assert_eq!(habits.peak_hour, None);
    }

    #[test]
    fn no_data_gives_empty_habits() {
        let habits = speech_habits(&[]);
        assert_eq!(habits.compared, 0);
        assert_eq!(habits.not_compared, 0);
        assert!(habits.top_fillers.is_empty());
        assert_eq!(habits.peak_hour, None);
        assert_eq!(habits.fastest_chars_per_minute, None);
    }

    #[test]
    fn top_fillers_sort_by_count_then_word_and_stop_at_five() {
        let metrics = [
            plain(9, Some(&[("就是", 1), ("那个", 3), ("嗯", 2)])),
            plain(
                10,
                Some(&[("那个", 2), ("啊", 2), ("呃", 1), ("um", 1), ("uh", 1)]),
            ),
        ];
        let refs: Vec<&DictationMetric> = metrics.iter().collect();

        let top = speech_habits(&refs).top_fillers;
        assert_eq!(top.len(), TOP_FILLERS);
        assert_eq!(top[0].word, "那个");
        assert_eq!(top[0].count, 5);
        assert_eq!(top[1].word, "啊");
        assert_eq!(top[2].word, "嗯");
    }

    #[test]
    fn peak_hour_is_the_local_hour_with_the_most_fillers() {
        let metrics = [
            plain(9, Some(&[("那个", 1)])),
            plain(22, Some(&[("那个", 2)])),
            plain(22, Some(&[("嗯", 2)])),
            plain(23, Some(&[])),
        ];
        let refs: Vec<&DictationMetric> = metrics.iter().collect();
        assert_eq!(speech_habits(&refs).peak_hour, Some(22));

        // A tie goes to the earlier hour.
        let metrics = [
            plain(9, Some(&[("那个", 1)])),
            plain(22, Some(&[("嗯", 1)])),
        ];
        let refs: Vec<&DictationMetric> = metrics.iter().collect();
        assert_eq!(speech_habits(&refs).peak_hour, Some(9));
    }

    #[test]
    fn voice_edits_and_commands_are_left_out() {
        let mut edit = plain(9, Some(&[("那个", 9)]));
        edit.kind = DictationKind::VoiceEdit;
        let mut command = plain(9, None);
        command.kind = DictationKind::VoiceCommand;
        let metrics = [edit, command];
        let refs: Vec<&DictationMetric> = metrics.iter().collect();

        let habits = speech_habits(&refs);
        assert_eq!(habits.compared, 0);
        assert_eq!(habits.not_compared, 0);
        assert_eq!(habits.fillers_removed, 0);
    }

    fn spoken_in(recording_ms: u64, chars: u64) -> DictationMetric {
        let mut metric = plain(9, None);
        metric.typing_basis = Some(TypingBasis {
            recording_ms,
            typed: TypedChars {
                cjk: chars,
                other: 0,
            },
        });
        metric
    }

    #[test]
    fn fastest_ignores_older_rows_and_takes_too_short_to_judge() {
        let metrics = [
            plain(9, None),
            spoken_in(10_000, 50),                        // 300 per minute
            spoken_in(20_000, 150),                       // 450 per minute
            spoken_in(FASTEST_MIN_RECORDING_MS - 1, 500), // too short a take
            spoken_in(10_000, FASTEST_MIN_CHARS - 1),     // too little text
        ];
        let refs: Vec<&DictationMetric> = metrics.iter().collect();
        assert_eq!(speech_habits(&refs).fastest_chars_per_minute, Some(450));

        let metrics = [plain(9, None)];
        let refs: Vec<&DictationMetric> = metrics.iter().collect();
        assert_eq!(speech_habits(&refs).fastest_chars_per_minute, None);
    }
}
