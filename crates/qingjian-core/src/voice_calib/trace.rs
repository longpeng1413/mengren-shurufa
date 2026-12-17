//! 语音上屏追踪：捕捉「语音上屏 → 退格删除 → 键盘改打同音/近音词」的无感自学习信号。

use std::time::{Duration, Instant};

use crate::sentence::{LanguageModel, is_han, segment_clause_spans, splits_segmented_word};

use super::CharPinyinMap;
use super::lexicon::{is_learned_prefix_stop, is_valid_learned_rule};

/// 语音上屏后多少秒内的退格改打才算对本次语音的纠错。
pub(crate) const VOICE_TRACE_WINDOW: Duration = Duration::from_secs(60);

/// 常见高频 2 字母真实英文缩写，绝不作为句中错词被自动学习覆盖。
const PROTECTED_TWO_LETTER_ASCII: [&str; 26] = [
    "ai", "ok", "ui", "ux", "os", "ip", "id", "tv", "pc", "vr", "ar", "it", "pr", "hr", "pm", "qa",
    "ci", "cd", "db", "js", "ts", "go", "vs", "qq", "wx", "io",
];

/// 最近一次语音上屏的追踪状态：用于捕捉用户紧接着退格删除并改打同音词的行为。
#[derive(Debug, Clone)]
pub(crate) struct VoiceCommitTrace {
    pub(crate) chars: Vec<char>,
    pub(crate) erased_chars: usize,
    pub(crate) committed_at: Instant,
}

impl VoiceCommitTrace {
    pub(crate) fn new(text: &str) -> Self {
        Self {
            chars: text.chars().collect(),
            erased_chars: 0,
            committed_at: Instant::now(),
        }
    }

    pub(crate) fn is_expired(&self) -> bool {
        self.committed_at.elapsed() > VOICE_TRACE_WINDOW
    }

    /// 记一次退格（最多退到这段语音上屏的字数）。
    pub(crate) fn note_backspace(&mut self) {
        if self.erased_chars < self.chars.len() {
            self.erased_chars += 1;
        }
    }

    /// 匹配用户刚改打的纠错词：支持句尾删改、句中单字/词改错，以及 25 秒内无退格的纯中英混排唯一覆盖。
    /// `erased_chars == 0` 绝不触发 `match_unique_two_letter_prefix`，杜绝不退格打字把 `AI` 误学成 `安装`。
    pub(crate) fn match_correction(
        &mut self,
        typed_text: &str,
        pinyin: &CharPinyinMap,
        lm: &dyn LanguageModel,
    ) -> Option<(String, String)> {
        if self.chars.is_empty() || self.is_expired() {
            return None;
        }
        let typed_chars: Vec<char> = typed_text.chars().collect();
        let len = typed_chars.len();
        if !(1..=6).contains(&len) || !typed_chars.iter().all(|c| is_han(*c)) {
            return None;
        }
        if self.erased_chars == 0
            && (len > 3 || self.committed_at.elapsed() > Duration::from_secs(25))
        {
            return None;
        }

        let (matched_pos, wrong_len) = if self.erased_chars > 0 {
            self.match_tail(&typed_chars, pinyin)
                .or_else(|| self.match_unique_in_sentence(&typed_chars, pinyin, lm))?
        } else {
            // 未按退格直接覆盖时，只允许中英混排唯一匹配（如 B安 -> 币安），严禁匹配纯英文词或纯汉字
            if len < 2 {
                return None;
            }
            match_unique_mixed_ascii_han(&self.chars, &typed_chars, pinyin)?
        };

        let (wrong, right) =
            build_contextual_rule(&self.chars, matched_pos, wrong_len, &typed_chars, lm)?;
        if !is_valid_learned_rule(&wrong, &right) {
            return None;
        }
        self.chars
            .splice(matched_pos..matched_pos + wrong_len, typed_chars);
        self.erased_chars = 0;
        Some((wrong, right))
    }

    fn match_tail(&self, typed_chars: &[char], pinyin: &CharPinyinMap) -> Option<(usize, usize)> {
        let start = self.chars.len().saturating_sub(self.erased_chars);
        let mut slice = &self.chars[start..];
        while let Some(&last) = slice.last() {
            if is_trailing_punct(last) {
                slice = &slice[..slice.len() - 1];
            } else {
                break;
            }
        }
        let matches = if typed_chars.len() >= 2 {
            pinyin.is_near_homophone(slice, typed_chars)
        } else {
            pinyin.is_homophone(slice, typed_chars, true)
        };
        if slice.len() == typed_chars.len()
            && slice != typed_chars
            && slice.iter().all(|c| is_han(*c))
            && matches
        {
            return Some((start, slice.len()));
        }
        // 中英混排/英文错词退格匹配（如删掉 B安 / be安 / BM / Bon 再打 币安）
        if (1..=8).contains(&slice.len())
            && slice != typed_chars
            && slice.iter().any(|c| c.is_ascii_alphabetic())
            && slice
                .iter()
                .all(|c| is_han(*c) || c.is_ascii_alphanumeric() || *c == ' ')
        {
            let shares_han = slice.iter().any(|&sc| {
                is_han(sc)
                    && typed_chars.iter().any(|&tc| {
                        sc == tc
                            || pinyin.is_homophone(&[sc], &[tc], true)
                            || pinyin.is_near_char(sc, tc)
                    })
            });
            let first_ascii_matches = slice
                .iter()
                .find(|c| c.is_ascii_alphabetic())
                .is_some_and(|&ch| pinyin.first_initial_matches_ascii(typed_chars[0], ch));
            if shares_han || first_ascii_matches {
                return Some((start, slice.len()));
            }
        }
        None
    }

    fn match_unique_in_sentence(
        &self,
        typed_chars: &[char],
        pinyin: &CharPinyinMap,
        lm: &dyn LanguageModel,
    ) -> Option<(usize, usize)> {
        let len = typed_chars.len();
        if self.chars.len() < len {
            return None;
        }
        // 退格过多却只重打 1 个字，通常是大段删改后的新句，不再猜句中单字
        if len == 1 && self.erased_chars > 3 {
            return None;
        }

        let clause_spans = collect_clause_word_spans(&self.chars, lm);
        let mut found = None;
        let mut count = 0usize;
        for pos in 0..=(self.chars.len() - len) {
            let window = &self.chars[pos..pos + len];
            if window == typed_chars || !window.iter().all(|c| is_han(*c)) {
                continue;
            }
            if len == 1 {
                // 单字句中改错：必须左右至少有一侧紧邻汉字（不能是夹在标点间的孤立单字）
                let has_han_neighbor = (pos > 0 && is_han(self.chars[pos - 1]))
                    || (pos + 1 < self.chars.len() && is_han(self.chars[pos + 1]));
                if !has_han_neighbor {
                    continue;
                }
            } else if splits_segmented_word(&clause_spans, pos, pos + len) {
                // 多字句中匹配：不得拦腰切开原句高频多字整词
                continue;
            }
            let matches = if len >= 2 {
                pinyin.is_near_homophone(window, typed_chars)
            } else {
                pinyin.is_homophone(window, typed_chars, true)
            };
            if matches {
                count += 1;
                if count > 1 {
                    return None;
                }
                found = Some((pos, len));
            }
        }
        if count == 1 {
            return found;
        }
        // 2 字以上纠错（且已经发生退格）：补充中英混排与 2 字母独立错词唯一匹配
        match_unique_mixed_ascii_han(&self.chars, typed_chars, pinyin)
            .or_else(|| match_unique_two_letter_prefix(&self.chars, typed_chars, pinyin))
    }
}

/// 扫描全句唯一的中英混排错词（必须同时含 ASCII 字母与汉字，防止误伤 BTC/OKX 等纯英文缩写）。
fn match_unique_mixed_ascii_han(
    chars: &[char],
    typed_chars: &[char],
    pinyin: &CharPinyinMap,
) -> Option<(usize, usize)> {
    let n = chars.len();
    let tlen = typed_chars.len();
    if tlen < 2 || n < 2 {
        return None;
    }
    let mut found: Option<(usize, usize)> = None;
    for pos in 0..n {
        if pos > 0 && chars[pos].is_ascii_alphabetic() && chars[pos - 1].is_ascii_alphanumeric() {
            continue;
        }
        // 形式 A：1..=4 个 ASCII 字母（可选 1 个空格）+ 汉字尾（长度 = tlen - 1）
        if chars[pos].is_ascii_alphabetic() {
            let mut ascii_end = pos;
            while ascii_end < n && ascii_end - pos < 4 && chars[ascii_end].is_ascii_alphabetic() {
                ascii_end += 1;
            }
            if ascii_end < n && chars[ascii_end].is_ascii_alphanumeric() {
                continue;
            }
            let mut han_start = ascii_end;
            if han_start < n && chars[han_start] == ' ' {
                han_start += 1;
            }
            let han_need = tlen - 1;
            if han_start + han_need <= n {
                let han_slice = &chars[han_start..han_start + han_need];
                if han_slice.iter().all(|c| is_han(*c))
                    && pinyin.first_initial_matches_ascii(typed_chars[0], chars[pos])
                    && han_slice
                        .iter()
                        .zip(typed_chars[1..].iter())
                        .all(|(&sc, &tc)| {
                            sc == tc
                                || pinyin.is_homophone(&[sc], &[tc], true)
                                || pinyin.is_near_char(sc, tc)
                        })
                {
                    if found.is_some() {
                        return None;
                    }
                    found = Some((pos, han_start + han_need - pos));
                    continue;
                }
            }
        }
        // 形式 B：汉字头（长度 = tlen - 1）+（可选 1 个空格）+ 1..=4 个 ASCII 字母
        let han_need = tlen - 1;
        if pos + han_need < n && chars[pos..pos + han_need].iter().all(|c| is_han(*c)) {
            let mut ascii_start = pos + han_need;
            if ascii_start < n && chars[ascii_start] == ' ' {
                ascii_start += 1;
            }
            if ascii_start < n && chars[ascii_start].is_ascii_alphabetic() {
                let mut ascii_end = ascii_start;
                while ascii_end < n
                    && ascii_end - ascii_start < 4
                    && chars[ascii_end].is_ascii_alphabetic()
                {
                    ascii_end += 1;
                }
                let boundary_ok = ascii_end == n || !chars[ascii_end].is_ascii_alphanumeric();
                if boundary_ok
                    && pinyin.first_initial_matches_ascii(typed_chars[tlen - 1], chars[ascii_start])
                    && chars[pos..pos + han_need]
                        .iter()
                        .zip(typed_chars[..han_need].iter())
                        .all(|(&sc, &tc)| {
                            sc == tc
                                || pinyin.is_homophone(&[sc], &[tc], true)
                                || pinyin.is_near_char(sc, tc)
                        })
                {
                    if found.is_some() {
                        return None;
                    }
                    found = Some((pos, ascii_end - pos));
                }
            }
        }
    }
    found
}

/// 扫描全句唯一的「2 字母独立英文词紧邻汉字」错词（仅在退格后启用，避开 AI/OK 等常用缩写与 BTC/OKX）。
fn match_unique_two_letter_prefix(
    chars: &[char],
    typed_chars: &[char],
    pinyin: &CharPinyinMap,
) -> Option<(usize, usize)> {
    let n = chars.len();
    if typed_chars.len() < 2 || n < 3 {
        return None;
    }
    let mut found: Option<(usize, usize)> = None;
    for pos in 0..=n.saturating_sub(2) {
        if !(chars[pos].is_ascii_alphabetic() && chars[pos + 1].is_ascii_alphabetic()) {
            continue;
        }
        let left_ok = pos == 0 || !chars[pos - 1].is_ascii_alphanumeric();
        let right_ok = pos + 2 == n || !chars[pos + 2].is_ascii_alphanumeric();
        if !left_ok || !right_ok {
            continue;
        }
        let pair_lower = [
            chars[pos].to_ascii_lowercase(),
            chars[pos + 1].to_ascii_lowercase(),
        ];
        let pair_str: String = pair_lower.iter().collect();
        if PROTECTED_TWO_LETTER_ASCII.contains(&pair_str.as_str()) {
            continue;
        }
        let right_han = (pos + 2 < n && is_han(chars[pos + 2]))
            || (pos + 3 < n && chars[pos + 2] == ' ' && is_han(chars[pos + 3]));
        let left_han = (pos > 0 && is_han(chars[pos - 1]))
            || (pos >= 2 && chars[pos - 1] == ' ' && is_han(chars[pos - 2]));
        if !(right_han || left_han) {
            continue;
        }
        if !pinyin.first_initial_matches_ascii(typed_chars[0], chars[pos]) {
            continue;
        }
        if found.is_some() {
            return None;
        }
        found = Some((pos, 2));
    }
    found
}

fn collect_clause_word_spans(chars: &[char], lm: &dyn LanguageModel) -> Vec<(usize, usize)> {
    if lm.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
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
        if let Some((spans, _)) = segment_clause_spans(&chars[start..i], lm) {
            for (ws, we) in spans {
                if we - ws >= 2 {
                    out.push((start + ws, start + we));
                }
            }
        }
    }
    out
}

fn build_contextual_rule(
    chars: &[char],
    pos: usize,
    wrong_len: usize,
    typed_chars: &[char],
    lm: &dyn LanguageModel,
) -> Option<(String, String)> {
    if typed_chars.len() >= 2 || wrong_len >= 2 {
        let wrong: String = chars[pos..pos + wrong_len].iter().collect();
        let wrong = wrong.trim().to_owned();
        let right: String = typed_chars.iter().collect();
        return (!wrong.is_empty() && wrong != right).then_some((wrong, right));
    }

    // 单字纠错：定位当前连续纯汉字子句，严禁跨越标点边界。
    let mut clause_start = pos;
    while clause_start > 0 && is_han(chars[clause_start - 1]) {
        clause_start -= 1;
    }
    let mut clause_end = pos + wrong_len;
    while clause_end < chars.len() && is_han(chars[clause_end]) {
        clause_end += 1;
    }

    let (left, right_end) =
        pick_single_char_context(chars, clause_start, clause_end, pos, pos + wrong_len, lm)?;

    if right_end - left < 2 {
        return None;
    }
    let wrong: String = chars[left..right_end].iter().collect();
    let mut right = String::new();
    for ch in &chars[left..pos] {
        right.push(*ch);
    }
    for ch in typed_chars {
        right.push(*ch);
    }
    for ch in &chars[pos + wrong_len..right_end] {
        right.push(*ch);
    }
    (wrong != right).then_some((wrong, right))
}

fn pick_single_char_context(
    chars: &[char],
    clause_start: usize,
    clause_end: usize,
    pos: usize,
    pos_end: usize,
    lm: &dyn LanguageModel,
) -> Option<(usize, usize)> {
    // 1. 若语言模型可用，优先按当前子句的词边界对齐，绝不从长词中间硬切，也不吞孤立虚词前缀。
    if !lm.is_empty()
        && let Some((spans, _)) = segment_clause_spans(&chars[clause_start..clause_end], lm)
    {
        let rel = pos - clause_start;
        if let Some((idx, &(ws, we))) = spans
            .iter()
            .enumerate()
            .find(|&(_, &(ws, we))| ws <= rel && rel < we)
        {
            // 若该单字本身落在 2..=3 字词内部，直接按这个词边界建规；
            // 首字为孤立虚词且去掉后剩余长度 >= 2（如 `的是别` 改第 2 字 `是` -> `是别 => 识别`）时自动收缩。
            if (2..=3).contains(&(we - ws)) {
                let left = clause_start + ws;
                let right = clause_start + we;
                if left < pos && is_learned_prefix_stop(chars[left]) && right - (left + 1) >= 2 {
                    return Some((left + 1, right));
                }
                return Some((left, right));
            }
            // 该单字是独立切出的单字（如 `交易 | 时`）：优先拼左侧 1..=2 字词
            if we - ws == 1 {
                if idx > 0 {
                    let (pws, pwe) = spans[idx - 1];
                    let plen = pwe - pws;
                    if (1..=2).contains(&plen) {
                        let left = clause_start + pws;
                        if !is_learned_prefix_stop(chars[left]) {
                            return Some((left, pos_end));
                        }
                        if plen == 2 && !is_learned_prefix_stop(chars[left + 1]) {
                            return Some((left + 1, pos_end));
                        }
                    }
                }
                // 左侧无合适短词或位于子句开头：尝试拼右侧 1 字
                if pos_end < clause_end {
                    return Some((pos, pos_end + 1));
                }
            }
        }
    }

    // 2. 兜底启发式：向左最多取 2 个汉字，收缩掉开头的孤立虚词/量词；无左邻时向右取 1 字。
    let mut left = pos;
    while left > clause_start && pos - left < 2 {
        left -= 1;
    }
    while left < pos && is_learned_prefix_stop(chars[left]) {
        left += 1;
    }
    let mut right_end = pos_end;
    if left == pos && right_end < clause_end {
        right_end += 1;
    }
    (right_end - left >= 2).then_some((left, right_end))
}

fn is_trailing_punct(c: char) -> bool {
    matches!(
        c,
        '，' | '。'
            | '！'
            | '？'
            | '、'
            | '；'
            | '：'
            | ','
            | '.'
            | '!'
            | '?'
            | ';'
            | ':'
            | ' '
            | '\t'
    )
}
