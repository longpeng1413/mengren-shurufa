//! 语音上屏追踪：捕捉「语音上屏 → 退格删除 → 键盘改打同音/近音词」的无感自学习信号。

use std::time::{Duration, Instant};

use crate::sentence::{LanguageModel, is_han, segment_clause_spans, splits_segmented_word};

use super::CharPinyinMap;
use super::lexicon::{
    is_learned_prefix_stop, is_protected_two_letter_ascii, is_valid_learned_rule,
};

/// 语音上屏后多少秒内的退格改打才算对本次语音的纠错。
pub(crate) const VOICE_TRACE_WINDOW: Duration = Duration::from_secs(60);

const MAX_SELECTION_CHARS: usize = 10;

/// 最近一次语音上屏的追踪状态：用于捕捉用户紧接着退格删除或选区覆盖并改打的行为。
#[derive(Debug, Clone)]
pub(crate) struct VoiceCommitTrace {
    pub(crate) chars: Vec<char>,
    pub(crate) erased_chars: usize,
    pub(crate) replaced_selection: Option<String>,
    pub(crate) committed_at: Instant,
}

impl VoiceCommitTrace {
    pub(crate) fn new(text: &str) -> Self {
        Self {
            chars: text.chars().collect(),
            erased_chars: 0,
            replaced_selection: None,
            committed_at: Instant::now(),
        }
    }

    pub(crate) fn is_expired(&self) -> bool {
        self.committed_at.elapsed() > VOICE_TRACE_WINDOW
    }

    pub(crate) fn note_backspace(&mut self) {
        if self.erased_chars < self.chars.len() {
            self.erased_chars += 1;
        }
    }

    pub(crate) fn set_replaced_selection(&mut self, selected: &str) {
        self.replaced_selection = clean_selection_text(selected);
    }

    pub(crate) fn clear_replaced_selection(&mut self) {
        self.replaced_selection = None;
    }

    /// 匹配本次语音上屏后的改打纠错；无退格且无选区覆盖时不触发纯汉/纯英学习。
    pub(crate) fn match_correction(
        &mut self,
        typed_text: &str,
        pinyin: &CharPinyinMap,
        lm: &dyn LanguageModel,
    ) -> Option<(String, String)> {
        let replaced_selection = self.replaced_selection.take();
        if self.chars.is_empty() || self.is_expired() {
            return None;
        }
        let normalized_typed = normalize_inner_spaces(typed_text.trim());
        let typed_chars: Vec<char> = normalized_typed.chars().collect();
        let len = typed_chars.len();
        if len == 0 {
            return None;
        }

        let is_pure_han = (1..=6).contains(&len) && typed_chars.iter().all(|c| is_han(*c));
        let is_english_or_mixed = !is_pure_han
            && (2..=12).contains(&len)
            && typed_chars.iter().any(|c| c.is_ascii_alphabetic())
            && typed_chars
                .iter()
                .all(|c| is_han(*c) || c.is_ascii_alphanumeric() || *c == ' ');
        if !is_pure_han && !is_english_or_mixed {
            return None;
        }

        let (matched_pos, wrong_len) = if let Some(selected) = replaced_selection {
            self.match_replaced_selection(&selected, &typed_chars, is_pure_han, pinyin)?
        } else if is_english_or_mixed {
            if self.erased_chars == 0 {
                return None;
            }
            self.match_tail_english_or_mixed(&typed_chars, pinyin)
                .or_else(|| match_unique_ascii_in_sentence(&self.chars, &typed_chars))?
        } else if self.erased_chars > 0 {
            self.match_tail(&typed_chars, pinyin)
                .or_else(|| self.match_unique_in_sentence(&typed_chars, pinyin, lm))?
        } else {
            if !(2..=3).contains(&len) || self.committed_at.elapsed() > Duration::from_secs(25) {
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

    fn match_replaced_selection(
        &self,
        selected: &str,
        typed_chars: &[char],
        is_pure_han: bool,
        pinyin: &CharPinyinMap,
    ) -> Option<(usize, usize)> {
        let (pos, wrong_len) = find_unique_selection(&self.chars, selected)?;
        let wrong_slice = &self.chars[pos..pos + wrong_len];
        if wrong_slice == typed_chars {
            return None;
        }
        let valid = if is_pure_han {
            selection_matches_han_target(wrong_slice, typed_chars, pinyin)
        } else {
            matches_english_or_mixed_target(wrong_slice, typed_chars, pinyin)
        };
        valid.then_some((pos, wrong_len))
    }

    fn match_tail(&self, typed_chars: &[char], pinyin: &CharPinyinMap) -> Option<(usize, usize)> {
        let (start, slice) = self.erased_tail_slice();
        if slice.is_empty() {
            return None;
        }
        let matches = if typed_chars.len() >= 2 {
            pinyin.is_near_homophone(slice, typed_chars)
        } else {
            pinyin.is_homophone(slice, typed_chars, true)
                || (slice.len() == 1 && pinyin.is_near_char(slice[0], typed_chars[0]))
        };
        if slice.len() == typed_chars.len()
            && slice != typed_chars
            && slice.iter().all(|c| is_han(*c))
            && matches
        {
            return Some((start, slice.len()));
        }
        if (1..=8).contains(&slice.len())
            && slice != typed_chars
            && slice.iter().any(|c| c.is_ascii_alphabetic())
            && slice
                .iter()
                .all(|c| is_han(*c) || c.is_ascii_alphanumeric() || *c == ' ')
            && !is_protected_slice(slice)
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

    fn match_tail_english_or_mixed(
        &self,
        typed_chars: &[char],
        pinyin: &CharPinyinMap,
    ) -> Option<(usize, usize)> {
        let (start, slice) = self.erased_tail_slice();
        if slice.is_empty() || slice == typed_chars {
            return None;
        }
        matches_english_or_mixed_target(slice, typed_chars, pinyin).then_some((start, slice.len()))
    }

    fn erased_tail_slice(&self) -> (usize, &[char]) {
        let mut start = self.chars.len().saturating_sub(self.erased_chars);
        let mut end = self.chars.len();
        while end > start && is_trailing_punct(self.chars[end - 1]) {
            end -= 1;
        }
        while start < end && matches!(self.chars[start], ' ' | '\t') {
            start += 1;
        }
        (start, &self.chars[start..end])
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
                let has_han_neighbor = (pos > 0 && is_han(self.chars[pos - 1]))
                    || (pos + 1 < self.chars.len() && is_han(self.chars[pos + 1]));
                if !has_han_neighbor {
                    continue;
                }
            } else if splits_segmented_word(&clause_spans, pos, pos + len) {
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
        if len == 1 && count == 0 && self.erased_chars <= 2 {
            let mut near_found = None;
            let mut near_count = 0usize;
            for pos in 0..self.chars.len() {
                let ch = self.chars[pos];
                if ch == typed_chars[0] || !is_han(ch) {
                    continue;
                }
                let has_han_neighbor = (pos > 0 && is_han(self.chars[pos - 1]))
                    || (pos + 1 < self.chars.len() && is_han(self.chars[pos + 1]));
                if !has_han_neighbor {
                    continue;
                }
                if pinyin.is_near_char(ch, typed_chars[0]) {
                    near_count += 1;
                    if near_count > 1 {
                        return None;
                    }
                    near_found = Some((pos, 1));
                }
            }
            if near_count == 1 {
                return near_found;
            }
        }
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
        let pair_str: String = [chars[pos], chars[pos + 1]].iter().collect();
        if is_protected_two_letter_ascii(&pair_str) {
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

fn is_selection_edge_noise(c: char) -> bool {
    c.is_whitespace()
        || is_trailing_punct(c)
        || matches!(
            c,
            '(' | ')'
                | '（'
                | '）'
                | '['
                | ']'
                | '【'
                | '】'
                | '"'
                | '\''
                | '“'
                | '”'
                | '‘'
                | '’'
                | '「'
                | '」'
                | '『'
                | '』'
                | '《'
                | '》'
        )
}

fn normalize_inner_spaces(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut prev_space = false;
    for ch in text.chars() {
        if ch.is_whitespace() {
            if !prev_space && !out.is_empty() {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

fn clean_selection_text(selected: &str) -> Option<String> {
    let trimmed = selected.trim_matches(is_selection_edge_noise);
    let cleaned = normalize_inner_spaces(trimmed);
    let len = cleaned.chars().count();
    if !(1..=MAX_SELECTION_CHARS).contains(&len) {
        return None;
    }
    if !cleaned
        .chars()
        .any(|c| is_han(c) || c.is_ascii_alphanumeric())
    {
        return None;
    }
    Some(cleaned)
}

fn find_unique_selection(chars: &[char], selected: &str) -> Option<(usize, usize)> {
    let target: Vec<char> = selected.chars().collect();
    let tlen = target.len();
    if tlen == 0 || chars.len() < tlen {
        return None;
    }
    let starts_ascii = target[0].is_ascii_alphanumeric();
    let ends_ascii = target[tlen - 1].is_ascii_alphanumeric();
    let mut found = None;
    for pos in 0..=(chars.len() - tlen) {
        if starts_ascii && pos > 0 && chars[pos - 1].is_ascii_alphanumeric() {
            continue;
        }
        if ends_ascii && pos + tlen < chars.len() && chars[pos + tlen].is_ascii_alphanumeric() {
            continue;
        }
        let eq = chars[pos..pos + tlen]
            .iter()
            .zip(target.iter())
            .all(|(&a, &b)| {
                if a.is_ascii() && b.is_ascii() {
                    a.eq_ignore_ascii_case(&b)
                } else {
                    a == b
                }
            });
        if eq {
            if found.is_some() {
                return None;
            }
            found = Some((pos, tlen));
        }
    }
    found
}

fn is_protected_slice(slice: &[char]) -> bool {
    if slice.len() == 2 && slice.iter().all(|c| c.is_ascii_alphabetic()) {
        let s: String = slice.iter().collect();
        return is_protected_two_letter_ascii(&s);
    }
    false
}

fn selection_matches_han_target(wrong: &[char], typed: &[char], pinyin: &CharPinyinMap) -> bool {
    if wrong.iter().all(|c| is_han(*c)) {
        if wrong.len() != typed.len() {
            return false;
        }
        return if typed.len() == 1 {
            pinyin.is_homophone(wrong, typed, true) || pinyin.is_near_char(wrong[0], typed[0])
        } else {
            pinyin.is_near_homophone(wrong, typed)
        };
    }
    if (1..=8).contains(&wrong.len())
        && wrong.iter().any(|c| c.is_ascii_alphabetic())
        && wrong
            .iter()
            .all(|c| is_han(*c) || c.is_ascii_alphanumeric() || *c == ' ')
        && !is_protected_slice(wrong)
    {
        let shares_han = wrong.iter().any(|&sc| {
            is_han(sc)
                && typed.iter().any(|&tc| {
                    sc == tc
                        || pinyin.is_homophone(&[sc], &[tc], true)
                        || pinyin.is_near_char(sc, tc)
                })
        });
        let first_ascii_matches = wrong
            .iter()
            .find(|c| c.is_ascii_alphabetic())
            .is_some_and(|&ch| pinyin.first_initial_matches_ascii(typed[0], ch));
        return shares_han || first_ascii_matches;
    }
    false
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum AsciiMatchTier {
    EditDistance,
    AcousticOnset,
}

fn classify_pure_ascii_match(wrong: &[char], typed: &[char]) -> Option<AsciiMatchTier> {
    if wrong.len() < 2
        || wrong.len() > MAX_SELECTION_CHARS
        || !wrong.iter().any(|c| c.is_ascii_alphabetic())
        || !wrong.iter().all(|c| c.is_ascii_alphanumeric() || *c == ' ')
        || is_protected_slice(wrong)
    {
        return None;
    }
    let w_norm: Vec<u8> = wrong
        .iter()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase() as u8)
        .collect();
    let t_norm: Vec<u8> = typed
        .iter()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase() as u8)
        .collect();
    if w_norm.len() < 2 || t_norm.is_empty() {
        return None;
    }
    if typed.iter().any(|c| is_han(*c)) {
        if w_norm.len() > typed.len() + 3 {
            return None;
        }
        let w_first = *w_norm.iter().find(|b| b.is_ascii_alphabetic())?;
        let t_first = *t_norm.iter().find(|b| b.is_ascii_alphabetic())?;
        return ascii_onset_compatible(w_first as char, t_first as char)
            .then_some(AsciiMatchTier::AcousticOnset);
    }
    if w_norm.len() * 2 < t_norm.len() || t_norm.len() * 2 < w_norm.len() {
        return None;
    }
    let max_len = w_norm.len().max(t_norm.len());
    let dist = ascii_edit_distance(&w_norm, &t_norm);
    if dist <= (max_len / 2).max(2) {
        return Some(AsciiMatchTier::EditDistance);
    }
    let w_first = *w_norm.iter().find(|b| b.is_ascii_alphabetic())?;
    let t_first = *t_norm.iter().find(|b| b.is_ascii_alphabetic())?;
    ascii_onset_compatible(w_first as char, t_first as char)
        .then_some(AsciiMatchTier::AcousticOnset)
}

fn matches_english_or_mixed_target(wrong: &[char], typed: &[char], pinyin: &CharPinyinMap) -> bool {
    if wrong.len() < 2 || wrong.len() > MAX_SELECTION_CHARS || wrong == typed {
        return false;
    }
    if !wrong
        .iter()
        .all(|c| is_han(*c) || c.is_ascii_alphanumeric() || *c == ' ')
    {
        return false;
    }
    let wrong_has_han = wrong.iter().any(|c| is_han(*c));
    if !wrong_has_han {
        return classify_pure_ascii_match(wrong, typed).is_some();
    }
    matches_han_wrong_for_english_or_mixed(wrong, typed, pinyin)
}

fn matches_han_wrong_for_english_or_mixed(
    wrong: &[char],
    typed: &[char],
    pinyin: &CharPinyinMap,
) -> bool {
    let typed_has_han = typed.iter().any(|c| is_han(*c));
    if typed_has_han {
        let typed_han_count = typed.iter().filter(|c| is_han(**c)).count();
        if wrong.len() < typed_han_count + 1 || wrong.len() > typed.len() + 3 {
            return false;
        }
        let suffix_han_len = typed.iter().rev().take_while(|c| is_han(**c)).count();
        if suffix_han_len > 0 && wrong.len() > suffix_han_len {
            let w_tail = &wrong[wrong.len() - suffix_han_len..];
            let t_tail = &typed[typed.len() - suffix_han_len..];
            let prefix_len = wrong.len() - suffix_han_len;
            if (1..=4).contains(&prefix_len)
                && w_tail.iter().all(|c| is_han(*c))
                && han_slice_matches(w_tail, t_tail, pinyin)
            {
                return true;
            }
        }
        let prefix_han_len = typed.iter().take_while(|c| is_han(**c)).count();
        if prefix_han_len > 0 && wrong.len() > prefix_han_len {
            let w_head = &wrong[..prefix_han_len];
            let t_head = &typed[..prefix_han_len];
            let suffix_len = wrong.len() - prefix_han_len;
            if (1..=4).contains(&suffix_len)
                && w_head.iter().all(|c| is_han(*c))
                && han_slice_matches(w_head, t_head, pinyin)
            {
                return true;
            }
        }
        return false;
    }

    let han_count = wrong.iter().filter(|c| is_han(**c)).count();
    if !(2..=6).contains(&wrong.len()) || han_count == 0 || wrong.len() > typed.len().max(2) {
        return false;
    }
    let Some(first_ascii) = typed.iter().copied().find(|c| c.is_ascii_alphabetic()) else {
        return false;
    };
    let first_wrong = wrong[0];
    if is_han(first_wrong) {
        han_initial_matches_ascii_acoustic(pinyin, first_wrong, first_ascii)
    } else if first_wrong.is_ascii_alphabetic() {
        ascii_onset_compatible(first_wrong, first_ascii)
    } else {
        false
    }
}

fn han_slice_matches(a: &[char], b: &[char], pinyin: &CharPinyinMap) -> bool {
    if a.len() != b.len() || a.is_empty() {
        return false;
    }
    if a.len() == 1 {
        a[0] == b[0] || pinyin.is_homophone(a, b, true) || pinyin.is_near_char(a[0], b[0])
    } else {
        pinyin.is_near_homophone(a, b)
    }
}

fn match_unique_ascii_in_sentence(chars: &[char], typed_chars: &[char]) -> Option<(usize, usize)> {
    if typed_chars.iter().any(|c| is_han(*c)) {
        return None;
    }
    let n = chars.len();
    let mut edit_found = None;
    let mut edit_count = 0usize;
    let mut onset_found = None;
    let mut onset_count = 0usize;

    let mut i = 0;
    while i < n {
        if !chars[i].is_ascii_alphanumeric() {
            i += 1;
            continue;
        }
        let start = i;
        while i < n && chars[i].is_ascii_alphanumeric() {
            i += 1;
        }
        let window = &chars[start..i];
        if window == typed_chars {
            continue;
        }
        match classify_pure_ascii_match(window, typed_chars) {
            Some(AsciiMatchTier::EditDistance) => {
                edit_count += 1;
                edit_found = Some((start, i - start));
            }
            Some(AsciiMatchTier::AcousticOnset) => {
                onset_count += 1;
                onset_found = Some((start, i - start));
            }
            None => {}
        }
    }

    if edit_count == 1 {
        return edit_found;
    }
    if edit_count > 1 {
        return None;
    }
    if onset_count == 1 {
        return onset_found;
    }
    None
}

fn ascii_onset_compatible(a: char, b: char) -> bool {
    let a = a.to_ascii_lowercase();
    let b = b.to_ascii_lowercase();
    if a == b {
        return true;
    }
    let pair = if a < b { (a, b) } else { (b, a) };
    matches!(
        pair,
        ('c', 'g')
            | ('c', 'k')
            | ('c', 'q')
            | ('g', 'k')
            | ('g', 'q')
            | ('k', 'q')
            | ('d', 't')
            | ('b', 'p')
            | ('f', 'v')
            | ('c', 's')
            | ('c', 'z')
            | ('s', 'z')
            | ('m', 'n')
            | ('l', 'r')
    )
}

fn han_initial_matches_ascii_acoustic(
    pinyin: &CharPinyinMap,
    han: char,
    ascii_letter: char,
) -> bool {
    if pinyin.first_initial_matches_ascii(han, ascii_letter) {
        return true;
    }
    let target = ascii_letter.to_ascii_lowercase();
    pinyin.exact_readings(han).iter().any(|syllable| {
        let Some(&first) = syllable.as_bytes().first() else {
            return false;
        };
        let first = first as char;
        ascii_onset_compatible(first, target)
            || matches!(
                (first, target),
                ('j', 'g') | ('g', 'j') | ('w', 'v') | ('y', 'u') | ('y', 'i')
            )
    })
}

fn ascii_edit_distance(a: &[u8], b: &[u8]) -> usize {
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut curr = vec![0; b.len() + 1];
    for (i, &ca) in a.iter().enumerate() {
        curr[0] = i + 1;
        for (j, &cb) in b.iter().enumerate() {
            let cost = usize::from(ca != cb);
            curr[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(curr[j] + 1);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    prev[b.len()]
}
