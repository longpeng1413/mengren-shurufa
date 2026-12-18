//! 语音识别结果防误杀校准流水线：
//! 1. 标点归一化 → 口语顺滑（开关）→ 多点版本号 ITN；
//! 2. 阶段 A：显式正词全量金钟罩 + 显式替换 + 带词边界守门的自学习替换 + ASCII 专有词规范化 + 锁定区间排序合并；
//! 3. 阶段 B（[`homophone`]）：同音热词滑动窗口 + 原句词边界护栏 + 整子句语言模型校验 + 锁定区间同步维护；
//! 4. 阶段 C（[`super::itn`]）：非锁定区间的工业级中文数字 ITN（逆文本正则化）。

mod homophone;

use std::collections::HashSet;

use qingjian_dictionary::Dictionary;

use crate::sentence::{LanguageModel, is_han, segment_clause_spans, splits_segmented_word};

use super::itn::normalize_chinese_numbers;
use super::lexicon::{MIN_HOTWORD_CHARS, VoiceLexicon};
use super::normalize::{
    normalize_dotted_versions, normalize_punctuation, strip_colloquial_fillers,
};
use super::{CharPinyinMap, VoiceCalibrationConfig};
use homophone::{apply_homophone_hotwords, collect_hotwords};

/// 自学习规则启用词边界守门的最大字符数。
const LEARNED_BOUNDARY_GUARD_MAX_CHARS: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RuleSource {
    Explicit,
    Learned,
}

#[derive(Debug, Clone)]
enum StageAAction {
    Protect,
    Replace { right: String, source: RuleSource },
}

#[derive(Debug, Clone)]
struct StageAEntry {
    pattern_chars: Vec<char>,
    pattern_text: String,
    action: StageAAction,
}

/// 对语音识别文本执行防误杀校准。
#[allow(clippy::too_many_arguments)]
pub fn calibrate_text(
    text: &str,
    config: VoiceCalibrationConfig,
    lexicon: &VoiceLexicon,
    learned_rules: &[(String, String)],
    extra_hotwords: &[String],
    pinyin: &CharPinyinMap,
    _dictionary: &Dictionary,
    lm: &dyn LanguageModel,
) -> String {
    if !config.enabled || text.is_empty() {
        return text.to_owned();
    }

    // 先归一化标点（如把「嗯，，你好」压成「嗯，你好」），再执行口语顺滑与兜底去句首孤立标点。
    let prepared = normalize_punctuation(text);
    let prepared = if config.smooth_colloquial {
        normalize_punctuation(&strip_colloquial_fillers(&prepared))
    } else {
        prepared
    };
    let prepared = normalize_dotted_versions(&prepared);

    // 阶段 A：正词全量金钟罩 + 显式替换 + 带词边界守门的自学习替换。
    let stage_a = collect_stage_a_entries(lexicon, learned_rules);
    let (after_explicit, mut locked_ranges) = apply_stage_a(&prepared, &stage_a, lm);
    let after_ascii = if lexicon.ascii_hotwords.is_empty() {
        after_explicit
    } else {
        apply_ascii_hotwords(&after_explicit, &lexicon.ascii_hotwords, &mut locked_ranges)
    };
    lock_explicit_rights(&after_ascii, lexicon, &mut locked_ranges);
    normalize_locked_ranges(&mut locked_ranges, after_ascii.len());

    // 阶段 B：对未被锁定的连续纯汉字片段执行同音热词校准。
    let blocked_wrongs = collect_blocked_wrongs(lexicon, learned_rules);
    let hotwords = collect_hotwords(
        lexicon,
        extra_hotwords,
        &blocked_wrongs,
        config.use_user_words,
    );
    let (after_homophone, mut final_locked_ranges) = if hotwords.is_empty() {
        (after_ascii, locked_ranges)
    } else {
        apply_homophone_hotwords(&after_ascii, &locked_ranges, &hotwords, pinyin, lm)
    };
    normalize_locked_ranges(&mut final_locked_ranges, after_homophone.len());

    // 阶段 C：仅对非锁定区间执行中文数字 ITN，阶段 A/B 锁定正词与替换结果天然免疫。
    normalize_chinese_numbers(&after_homophone, &final_locked_ranges, lm)
}

fn collect_blocked_wrongs<'a>(
    lexicon: &'a VoiceLexicon,
    learned_rules: &'a [(String, String)],
) -> HashSet<&'a str> {
    let mut blocked = HashSet::new();
    for (wrong, _) in lexicon.replacements.iter().chain(learned_rules.iter()) {
        if !wrong.is_empty() {
            blocked.insert(wrong.as_str());
        }
    }
    blocked
}

fn collect_stage_a_entries(
    lexicon: &VoiceLexicon,
    learned_rules: &[(String, String)],
) -> Vec<StageAEntry> {
    let mut entries = Vec::new();
    let explicit_wrongs: HashSet<&str> = lexicon
        .replacements
        .iter()
        .map(|(w, _)| w.as_str())
        .filter(|w| !w.is_empty())
        .collect();
    let mut protected_set: HashSet<String> = HashSet::new();

    // 显式规则的目标正词与显式纯语音热词全部进入正词金钟罩，但排除显式规则左侧 `wrong`，
    // 防止残留旧热词 `X` 锁死显式规则 `X => Y`。
    for right in lexicon
        .replacements
        .iter()
        .map(|(_, r)| r)
        .chain(lexicon.hotwords.iter())
    {
        if right.chars().count() >= MIN_HOTWORD_CHARS
            && !explicit_wrongs.contains(right.as_str())
            && protected_set.insert(right.clone())
        {
            entries.push(StageAEntry {
                pattern_chars: right.chars().collect(),
                pattern_text: right.clone(),
                action: StageAAction::Protect,
            });
        }
    }

    let mut seen_wrong = HashSet::new();
    for (wrong, right) in &lexicon.replacements {
        if !wrong.is_empty()
            && !right.is_empty()
            && wrong != right
            && seen_wrong.insert(wrong.clone())
        {
            entries.push(StageAEntry {
                pattern_chars: wrong.chars().collect(),
                pattern_text: wrong.clone(),
                action: StageAAction::Replace {
                    right: right.clone(),
                    source: RuleSource::Explicit,
                },
            });
        }
    }

    for (wrong, right) in learned_rules {
        // 自学习规则绝不允许反向覆盖用户显式正词或显式规则。
        if !wrong.is_empty()
            && !right.is_empty()
            && wrong != right
            && !protected_set.contains(wrong)
            && seen_wrong.insert(wrong.clone())
        {
            entries.push(StageAEntry {
                pattern_chars: wrong.chars().collect(),
                pattern_text: wrong.clone(),
                action: StageAAction::Replace {
                    right: right.clone(),
                    source: RuleSource::Learned,
                },
            });
        }
    }

    // 长模式优先；同长度时：显式正词保护 > 显式替换 > 自学习替换。
    entries.sort_by(|a, b| {
        b.pattern_chars
            .len()
            .cmp(&a.pattern_chars.len())
            .then_with(|| action_priority(&a.action).cmp(&action_priority(&b.action)))
            .then_with(|| a.pattern_text.cmp(&b.pattern_text))
    });
    entries
}

fn action_priority(action: &StageAAction) -> u8 {
    match action {
        StageAAction::Protect => 0,
        StageAAction::Replace {
            source: RuleSource::Explicit,
            ..
        } => 1,
        StageAAction::Replace {
            source: RuleSource::Learned,
            ..
        } => 2,
    }
}

/// 在 `text` 上执行正词金钟罩与显式/自学习替换，返回结果文本及锁定字节区间。
fn apply_stage_a(
    text: &str,
    entries: &[StageAEntry],
    lm: &dyn LanguageModel,
) -> (String, Vec<(usize, usize)>) {
    if entries.is_empty() {
        return (text.to_owned(), Vec::new());
    }
    let chars: Vec<char> = text.chars().collect();
    let n = chars.len();
    let has_short_learned = entries.iter().any(|entry| {
        matches!(
            entry.action,
            StageAAction::Replace {
                source: RuleSource::Learned,
                ..
            }
        ) && entry.pattern_chars.len() <= LEARNED_BOUNDARY_GUARD_MAX_CHARS
    });
    let word_spans = if has_short_learned {
        collect_global_han_spans(&chars, lm)
    } else {
        Vec::new()
    };

    #[derive(Clone, Copy)]
    enum Planned<'a> {
        Protect(usize),
        Replace(usize, &'a str),
    }

    let mut plan: Vec<Option<Planned<'_>>> = vec![None; n];
    let mut locked = vec![false; n];

    for entry in entries {
        let wlen = entry.pattern_chars.len();
        if wlen == 0 || wlen > n {
            continue;
        }
        let mut i = 0;
        while i < n {
            let Some(consume) = match_rule_at(&chars, i, &entry.pattern_chars) else {
                i += 1;
                continue;
            };
            if locked[i..i + consume].iter().any(|&b| b) {
                i += 1;
                continue;
            }
            match &entry.action {
                StageAAction::Protect => {
                    plan[i] = Some(Planned::Protect(consume));
                    for flag in &mut locked[i..i + consume] {
                        *flag = true;
                    }
                    i += consume;
                }
                StageAAction::Replace { right, source } => {
                    if *source == RuleSource::Learned
                        && wlen <= LEARNED_BOUNDARY_GUARD_MAX_CHARS
                        && splits_segmented_word(&word_spans, i, i + consume)
                    {
                        i += 1;
                        continue;
                    }
                    plan[i] = Some(Planned::Replace(consume, right.as_str()));
                    for flag in &mut locked[i..i + consume] {
                        *flag = true;
                    }
                    i += consume;
                }
            }
        }
    }

    let mut out = String::with_capacity(text.len());
    let mut locked_bytes = Vec::new();
    let mut i = 0;
    while i < n {
        match plan[i] {
            Some(Planned::Replace(consume, right)) => {
                let start = out.len();
                out.push_str(right);
                locked_bytes.push((start, out.len()));
                i += consume;
            }
            Some(Planned::Protect(consume)) => {
                let start = out.len();
                for &ch in &chars[i..i + consume] {
                    out.push(ch);
                }
                locked_bytes.push((start, out.len()));
                i += consume;
            }
            None => {
                out.push(chars[i]);
                i += 1;
            }
        }
    }
    (out, locked_bytes)
}

fn collect_global_han_spans(chars: &[char], lm: &dyn LanguageModel) -> Vec<(usize, usize)> {
    if lm.is_empty() {
        return Vec::new();
    }
    let mut spans = Vec::new();
    let n = chars.len();
    let mut i = 0;
    while i < n {
        if !is_han(chars[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < n && is_han(chars[i]) {
            i += 1;
        }
        if let Some((clause_spans, _)) = segment_clause_spans(&chars[start..i], lm) {
            for (ws, we) in clause_spans {
                if we - ws >= 2 {
                    spans.push((start + ws, start + we));
                }
            }
        }
    }
    spans
}

fn apply_ascii_hotwords(
    text: &str,
    hotwords: &[String],
    locked_ranges: &mut Vec<(usize, usize)>,
) -> String {
    let mut out = text.to_owned();
    for target in hotwords {
        let tlen = target.len();
        if tlen == 0 {
            continue;
        }
        let mut idx = 0;
        while idx + tlen <= out.len() {
            if !out.is_char_boundary(idx) || !out.is_char_boundary(idx + tlen) {
                idx += 1;
                continue;
            }
            let slice = &out[idx..idx + tlen];
            let locked = locked_ranges
                .iter()
                .any(|&(s, e)| idx < e && idx + tlen > s);
            let left_ok = idx == 0
                || !out[..idx]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_alphanumeric());
            let right_ok = idx + tlen == out.len()
                || !out[idx + tlen..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric());
            if !locked && left_ok && right_ok && slice.eq_ignore_ascii_case(target) {
                if slice != target {
                    out.replace_range(idx..idx + tlen, target);
                }
                locked_ranges.push((idx, idx + tlen));
                idx += tlen;
            } else {
                idx += 1;
            }
        }
    }
    out
}

/// 替换后兜底补锁文本中所有已正确出现的显式正词与显式热词（最长匹配优先，排除显式规则左侧错词）。
fn lock_explicit_rights(
    text: &str,
    lexicon: &VoiceLexicon,
    locked_ranges: &mut Vec<(usize, usize)>,
) {
    let explicit_wrongs: HashSet<&str> = lexicon
        .replacements
        .iter()
        .map(|(w, _)| w.as_str())
        .collect();
    let mut rights: Vec<&str> = lexicon
        .replacements
        .iter()
        .map(|(_, right)| right.as_str())
        .chain(lexicon.hotwords.iter().map(String::as_str))
        .filter(|word| {
            word.chars().count() >= MIN_HOTWORD_CHARS && !explicit_wrongs.contains(*word)
        })
        .collect();
    if rights.is_empty() {
        return;
    }
    rights.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a.cmp(b)));
    rights.dedup();

    for word in rights {
        let mut offset = 0;
        while let Some(rel) = text.get(offset..).and_then(|s| s.find(word)) {
            let start = offset + rel;
            let end = start + word.len();
            let ascii_left_ok = !word
                .as_bytes()
                .first()
                .is_some_and(u8::is_ascii_alphanumeric)
                || start == 0
                || !text[..start]
                    .chars()
                    .next_back()
                    .is_some_and(|c| c.is_ascii_alphanumeric());
            let ascii_right_ok = !word
                .as_bytes()
                .last()
                .is_some_and(u8::is_ascii_alphanumeric)
                || end == text.len()
                || !text[end..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_alphanumeric());
            if ascii_left_ok && ascii_right_ok {
                locked_ranges.push((start, end));
                offset = end;
            } else {
                offset = start + word.chars().next().map_or(1, char::len_utf8);
            }
        }
    }
}

/// 统一排序并合并所有重叠/相邻的锁定字节区间，确保阶段 B 单指针扫描绝不击穿或拆单字。
fn normalize_locked_ranges(ranges: &mut Vec<(usize, usize)>, text_len: usize) {
    ranges.retain(|&(start, end)| start < end && end <= text_len);
    if ranges.len() <= 1 {
        return;
    }
    ranges.sort_unstable_by_key(|&(start, end)| (start, end));
    let mut write = 0;
    for read in 1..ranges.len() {
        let (start, end) = ranges[read];
        if start <= ranges[write].1 {
            ranges[write].1 = ranges[write].1.max(end);
        } else {
            write += 1;
            ranges[write] = (start, end);
        }
    }
    ranges.truncate(write + 1);
}

/// 在 `chars[start..]` 处匹配 `wrong_chars`：
/// ASCII 字符忽略大小写，且允许中英文交界处多出或缺少一个空格；
/// 返回在 `chars` 中实际消耗的字符长度。
fn match_rule_at(chars: &[char], start: usize, wrong_chars: &[char]) -> Option<usize> {
    if wrong_chars.is_empty() || start >= chars.len() {
        return None;
    }
    if wrong_chars
        .first()
        .is_some_and(|c| c.is_ascii_alphanumeric())
        && start > 0
        && chars[start - 1].is_ascii_alphanumeric()
    {
        return None;
    }
    let mut ti = start;
    let mut wi = 0;
    while wi < wrong_chars.len() {
        let wc = wrong_chars[wi];
        if wc == ' ' && wi > 0 && wi + 1 < wrong_chars.len() {
            if ti < chars.len() && chars[ti] == ' ' {
                ti += 1;
            }
            wi += 1;
            continue;
        }
        if ti >= chars.len() {
            return None;
        }
        if chars[ti] == ' '
            && wc != ' '
            && wi > 0
            && (wrong_chars[wi - 1].is_ascii() != wc.is_ascii())
        {
            ti += 1;
            if ti >= chars.len() {
                return None;
            }
        }
        let tc = chars[ti];
        let eq = if wc.is_ascii() && tc.is_ascii() {
            wc.eq_ignore_ascii_case(&tc)
        } else {
            wc == tc
        };
        if !eq {
            return None;
        }
        ti += 1;
        wi += 1;
    }
    if wrong_chars
        .last()
        .is_some_and(|c| c.is_ascii_alphanumeric())
        && ti < chars.len()
        && chars[ti].is_ascii_alphanumeric()
    {
        return None;
    }
    Some(ti - start)
}
