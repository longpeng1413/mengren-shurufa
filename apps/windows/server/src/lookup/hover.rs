//! 认悬停：鼠标停住够久（按住 Ctrl 方式要一直按着 Ctrl、期间没按别的键）就在停住的地方取词，
//! 同一个停留点只取一次，挪开再停才再取。按着鼠标键时不算（拖选、拖窗口）。

use std::time::{Duration, Instant};

use qingjian_platform::HoverMode;

/// 鼠标挪动多少像素以内还算停着（物理像素）。
pub(super) const SLOP: i32 = 4;

/// 按住 Ctrl 时停多久取词：避免与 Ctrl+C 等快捷键冲突。
const CTRL_DELAY: Duration = Duration::from_millis(500);

/// 不按 Ctrl 时停多久取词：短了鼠标随手一停就弹。
const REST_DELAY: Duration = Duration::from_millis(500);

#[derive(Debug, Clone, Copy)]
pub(super) struct Sample {
    pub(super) x: i32,

    pub(super) y: i32,

    pub(super) ctrl: bool,

    pub(super) button: bool,
}

#[derive(Debug, Default)]
pub(super) struct Dwell {
    mode: HoverMode,

    rest: Option<(i32, i32, Instant)>,

    fired: bool,
}

impl Dwell {
    pub(super) fn set_mode(&mut self, mode: HoverMode) {
        self.mode = mode;
        self.reset();
    }

    pub(super) fn reset(&mut self) {
        self.rest = None;
        self.fired = false;
    }

    pub(super) fn mode(&self) -> HoverMode {
        self.mode
    }

    pub(super) fn tick(&mut self, sample: Sample, now: Instant) -> Option<(i32, i32)> {
        let armed = match self.mode {
            HoverMode::Off => false,
            HoverMode::Ctrl => sample.ctrl,
            HoverMode::Always => true,
        };
        if !armed || sample.button {
            self.rest = None;
            self.fired = false;
            return None;
        }
        let moved = self
            .rest
            .is_none_or(|(x, y, _)| (sample.x - x).abs() > SLOP || (sample.y - y).abs() > SLOP);
        if moved {
            self.rest = Some((sample.x, sample.y, now));
            self.fired = false;
            return None;
        }
        let (x, y, since) = self.rest?;
        let delay = if self.mode == HoverMode::Ctrl {
            CTRL_DELAY
        } else {
            REST_DELAY
        };
        if self.fired || now.duration_since(since) < delay {
            return None;
        }
        self.fired = true;
        Some((x, y))
    }
}
