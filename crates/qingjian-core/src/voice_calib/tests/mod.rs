//! 语音校准与自学习测试夹具。

mod calibration;
mod hotwords;
mod itn;
mod learning;
mod regressions;

use std::sync::{Arc, Mutex};

use qingjian_dictionary::Dictionary;

use super::VoiceLearner;
use crate::sentence::LanguageModel;
use crate::{Candidate, CandidateKind, Learner};

pub(super) struct MockLm;

impl LanguageModel for MockLm {
    fn log_prob(&self, previous: Option<&str>, word: &str) -> Option<f64> {
        let base = match word {
            "的" => -3.2,
            "了" => -3.5,
            "打开" => -7.5,
            "地方" => -7.8,
            "问题" => -6.8,
            "意思" => -8.2,
            "提升" => -8.9,
            "原版" => -10.8,
            "输入法" => -5.0,
            "别" => -5.2,
            "蒙人" => -8.0,
            "交易" => -6.5,
            "时间段" => -8.0,
            "交易时间" => -8.8,
            "时段" => -8.2,
            "时间" => -6.2,
            "第一" => -6.4,
            "第一版" => -9.2,
            "版" => -9.5,
            "段" => -9.5,
            "精准" => -7.8,
            "识别" => -7.2,
            "怎么办" => -7.0,
            "级别" => -8.5,
            "猛" | "梦" | "仁" | "人" | "蒙" | "周" | "轴" | "走" | "底" | "时" | "是" => {
                -9.0
            }
            _ => return None,
        };
        let bonus = match (previous, word) {
            (Some("别"), "蒙人") => 2.5,
            (Some("蒙人"), "了") => 1.5,
            (Some("精准"), "的") => 1.2,
            (Some("的"), "识别") => 1.5,
            (Some("交易"), "时间段") => 1.5,
            (Some("交易"), "时段") => 1.5,
            (Some("第一"), "版") => 1.2,
            _ => 0.0,
        };
        Some(base + bonus)
    }

    fn is_empty(&self) -> bool {
        false
    }
}

#[derive(Default)]
pub(super) struct MemoryVoiceLearner {
    pub(super) rules: Arc<Mutex<Vec<(String, String, u32)>>>,
}

impl VoiceLearner for MemoryVoiceLearner {
    fn record_correction(&mut self, wrong: &str, right: &str) -> u32 {
        let mut rules = self.rules.lock().unwrap();
        if let Some(entry) = rules.iter_mut().find(|(w, r, _)| w == wrong && r == right) {
            entry.2 += 1;
            entry.2
        } else {
            rules.push((wrong.to_owned(), right.to_owned(), 1));
            1
        }
    }

    fn active_rules(&self) -> Vec<(String, String)> {
        self.rules
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, _, c)| *c >= 2)
            .map(|(w, r, _)| (w.clone(), r.clone()))
            .collect()
    }
}

pub(super) struct WeightedUserWordLearner {
    pub(super) words: Dictionary,
    pub(super) weights: Vec<(String, u32)>,
}

impl Learner for WeightedUserWordLearner {
    fn record(&mut self, _candidate: &Candidate) {}

    fn weight(&self, text: &str) -> u32 {
        self.weights
            .iter()
            .find(|(w, _)| w == text)
            .map_or(0, |(_, weight)| *weight)
    }

    fn user_words(&self) -> Option<&Dictionary> {
        Some(&self.words)
    }
}

pub(super) fn han_candidate(text: &str, syllables: &[&str]) -> Candidate {
    Candidate {
        text: text.to_owned(),
        kind: CandidateKind::Chinese,
        syllables: syllables.iter().map(|s| (*s).to_owned()).collect(),
        reading: None,
        translation: None,
        aux_code: None,
    }
}

pub(super) fn english_candidate(text: &str) -> Candidate {
    Candidate {
        text: text.to_owned(),
        kind: CandidateKind::English,
        syllables: Vec::new(),
        reading: None,
        translation: None,
        aux_code: None,
    }
}

pub(super) fn test_dict() -> Dictionary {
    Dictionary::parse(
        "猛\tmeng\t500\n\
         梦\tmeng\t500\n\
         蒙\tmeng\t400\n\
         某\tmou\t400\n\
         人\tren\t900\n\
         仁\tren\t300\n\
         输\tshu\t600\n\
         入\tru\t600\n\
         法\tfa\t600\n\
         发\tfa\t700\n\
         风\tfeng\t700\n\
         福\tfu\t600\n\
         湖\thu\t600\n\
         南\tnan\t600\n\
         兰\tlan\t600\n\
         青\tqing\t600\n\
         简\tjian\t600\n\
         清\tqing\t600\n\
         减\tjian\t400\n\
         张\tzhang\t700\n\
         脏\tzang\t300\n\
         三\tsan\t800\n\
         山\tshan\t800\n\
         长\tchang\t700\n\
         长\tzhang\t500\n\
         常\tchang\t700\n\
         安\tan\t600\n\
         装\tzhuang\t600\n\
         币\tbi\t600\n\
         啊\ta\t500\n\
         暗\tan\t300\n\
         打\tda\t800\n\
         开\tkai\t800\n\
         别\tbie\t800\n\
         了\tle\t900\n\
         克\tke\t500\n\
         劳\tlao\t500\n\
         德\tde\t500\n\
         客\tke\t500\n\
         老\tlao\t600\n\
         得\tde\t800\n\
         交\tjiao\t700\n\
         易\tyi\t700\n\
         时\tshi\t800\n\
         是\tshi\t900\n\
         识\tshi\t700\n\
         最\tzui\t800\n\
         牛\tniu\t600\n\
         逼\tbi\t400\n\
         的\tde\t900\n\
         的\tdi\t20\n\
         底\tdi\t600\n\
         走\tzou\t800\n\
         周\tzhou\t700\n\
         轴\tzhou\t400\n\
         级\tji\t700\n\
         机\tji\t700\n\
         本\tben\t800\n\
         精\tjing\t700\n\
         准\tzhun\t700\n\
         怎\tzen\t800\n\
         么\tme\t800\n\
         办\tban\t700\n\
         版\tban\t700\n\
         段\tduan\t700\n\
         第\tdi\t800\n\
         一\tyi\t900\n\
         原\tyuan\t700\n\
         软\truan\t700\n\
         件\tjian\t700\n\
         间\tjian\t700\n\
         反\tfan\t700\n\
         返\tfan\t700\n\
         攻\tgong\t700\n\
         工\tgong\t700\n\
         站\tzhan\t700\n\
         式\tshi\t700\n\
         扣\tkou\t700\n\
         黑\thei\t700\n\
         线\txian\t700\n\
         悠\tyou\t700\n\
         远\tyuan\t700\n\
         程\tcheng\t700\n",
    )
    .unwrap()
}
