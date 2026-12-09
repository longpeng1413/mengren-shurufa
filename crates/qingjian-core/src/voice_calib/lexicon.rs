//! 语音专属词库解析：同时支持「纯热词（同音校准）」和「显式替换（错词 => 正词）」。

use std::collections::HashSet;

use crate::sentence::is_han;

/// 热词最小/最大字数。
pub const MIN_HOTWORD_CHARS: usize = 2;
pub const MAX_HOTWORD_CHARS: usize = 12;

/// 解析后的语音专属词库。
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct VoiceLexicon {
    /// 纯汉字热词（按同音/近音校准），保留写入顺序并去重。
    pub hotwords: Vec<String>,
    /// 显式替换规则 `(wrong, right)`，按 `wrong` 字符长度降序排列。
    pub replacements: Vec<(String, String)>,
}

impl VoiceLexicon {
    /// 从词库文本解析：
    /// - 忽略空行与 `#` 注释行；
    /// - 含 `=>`、`->`、`→` 或 `\t` 的行按显式替换 `(错词, 正词)` 解析；
    /// - 其余 2..=12 字的纯汉字行作为同音热词。
    pub fn parse(source: &str) -> Self {
        let mut hotwords = Vec::new();
        let mut seen_hotwords = HashSet::new();
        let mut replacements: Vec<(String, String)> = Vec::new();
        let mut seen_wrong = HashSet::new();

        for raw_line in source.lines() {
            let line = raw_line.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            if let Some((wrong, right)) = split_replacement(line) {
                if !wrong.is_empty()
                    && !right.is_empty()
                    && wrong != right
                    && seen_wrong.insert(wrong.to_owned())
                {
                    replacements.push((wrong.to_owned(), right.to_owned()));
                }
                continue;
            }
            let count = line.chars().count();
            if (MIN_HOTWORD_CHARS..=MAX_HOTWORD_CHARS).contains(&count)
                && line.chars().all(is_han)
                && seen_hotwords.insert(line.to_owned())
            {
                hotwords.push(line.to_owned());
            }
        }

        // 长错词优先匹配，避免短规则先截断长规则。
        replacements.sort_by(|a, b| {
            b.0.chars()
                .count()
                .cmp(&a.0.chars().count())
                .then_with(|| a.0.cmp(&b.0))
        });

        Self {
            hotwords,
            replacements,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.hotwords.is_empty() && self.replacements.is_empty()
    }

    /// 把单条自定义短语文本（可包含多行或单行，支持热词与 `错词 => 正词`）并入当前词库。
    pub fn extend_from_phrase_text(&mut self, source: &str) {
        let parsed = Self::parse(source);
        if parsed.is_empty() {
            return;
        }
        for word in parsed.hotwords {
            if !self.hotwords.contains(&word) {
                self.hotwords.push(word);
            }
        }
        let mut changed = false;
        for (wrong, right) in parsed.replacements {
            if !self.replacements.iter().any(|(w, _)| w == &wrong) {
                self.replacements.push((wrong, right));
                changed = true;
            }
        }
        if changed {
            self.replacements.sort_by(|a, b| {
                b.0.chars()
                    .count()
                    .cmp(&a.0.chars().count())
                    .then_with(|| a.0.cmp(&b.0))
            });
        }
    }
}

fn split_replacement(line: &str) -> Option<(&str, &str)> {
    for sep in ["=>", "->", "→", "\t"] {
        if let Some((left, right)) = line.split_once(sep) {
            return Some((left.trim(), right.trim()));
        }
    }
    None
}
