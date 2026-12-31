//! 本地整句模型（与 macOS 壳的 `host/model.rs` 对齐）：后台加载、停键后请求重排、结果到了重画当前页。
//!
//! 按键回调里永远只跑词级模型；模型的意见在停键 30 毫秒后请求、几十毫秒后到，只换候选窗口里的整句候选，
//! 用户翻过页或动过高亮就不打扰。前文优先用应用里光标前的文字（DLL 起组句时随 `ClientMessage::Surrounding` 送来），没有退回本会话历史。
//! 节拍由工人循环驱动：[`Router::next_tick`] 说下次多久来一次 [`Router::tick`]；DLL 组句期间每 80 ms 的 `Poll` 也顺带 tick。
//! 找模型在 [`models`]，加载在 [`loader`]，进行态在 [`state`]。

mod loader;
mod models;
mod state;

use std::time::Duration;

use qingjian_core::{Candidate, CandidateKind, CandidateLayout};
use qingjian_platform::LocalModelConfig;
use qingjian_platform::protocol::SessionId;

pub(crate) use self::loader::ModelLoader;
use self::loader::{Loaded, LoadedModel};
pub use self::models::{ModelDirs, find_model};
pub(crate) use self::state::RescoreState;
pub use self::state::{RescoreClock, VISUAL_FREEZE_WINDOW};
use super::Router;
use super::composed::{Composed, marked_parts};

impl Router {
    /// 启动时：记下去哪找模型，按 `[model] enabled` 决定要不要加载。
    pub fn configure_local_model(&mut self, dirs: ModelDirs, config: &LocalModelConfig) {
        self.model_dirs = dirs;
        self.applied_model = config.clone();
        self.apply_choice_tier();
        if config.enabled {
            self.load_local_model();
        }
    }

    /// 热加载：开关或选的模型变了才重载 / 卸载，档位每次都套。
    pub(super) fn apply_model_config(&mut self, config: &LocalModelConfig) {
        let changed =
            (config.enabled, config.name) != (self.applied_model.enabled, self.applied_model.name);
        self.applied_model = config.clone();
        self.apply_choice_tier();
        if !changed {
            return;
        }
        self.unload_local_model();
        if config.enabled {
            self.load_local_model();
        }
    }

    fn apply_choice_tier(&mut self) {
        self.engine
            .set_choice_tier(self.applied_model.zhiyi_tier.choice_tier());
    }

    /// 在后台线程加载选的模型；没有模型文件就什么都不做。
    fn load_local_model(&mut self) {
        if self.model_loader.is_some()
            || self.engine.has_sentence_scorer()
            || self.engine.has_choice_model()
        {
            return;
        }
        let Some(files) = self.model_dirs.resolve(self.applied_model.name) else {
            tracing::info!("没有本地模型文件，不重排");
            return;
        };
        self.model_loader = ModelLoader::spawn(files);
    }

    /// 卸掉模型（配置关掉或换了模型）。
    fn unload_local_model(&mut self) {
        self.model_loader = None;
        self.engine.set_async_sentence_scorer(None);
        self.engine.set_choice_model(None);
        self.rescore.stop();
    }

    /// 加载线程有结果了就接到 Engine 上；每次按键 / tick 顺手看一眼，不阻塞。
    pub(super) fn attach_loaded_model(&mut self) {
        let Some(loader) = &self.model_loader else {
            return;
        };
        match loader.poll() {
            Loaded::Pending => {}
            Loaded::Done(result) => {
                match result {
                    Ok(loaded) => {
                        match loaded {
                            LoadedModel::Sentence(scorer) => {
                                self.engine.set_async_sentence_scorer(Some(scorer));
                            }
                            LoadedModel::Choice(model) => {
                                self.engine.set_choice_model(Some(model));
                            }
                        }
                        // 模型上线了：日志里补一条会话信息，之后的条目知道重排开着
                        self.engine
                            .log_session(env!("CARGO_PKG_VERSION"), "windows");
                    }
                    Err(error) => tracing::warn!(%error, "本地模型加载失败，不重排"),
                }
                self.model_loader = None;
            }
            Loaded::Gone => self.model_loader = None,
        }
    }

    /// 后台模型交了结果就调 `wake`（往工人循环投一条 [`crate::ipc::Work::Wake`]），收结果不必等轮询那一拍。
    pub fn set_rescoring_wake(&self, wake: qingjian_core::Wake) {
        self.engine.set_rescoring_wake(Some(wake));
    }

    /// 注入重排时钟（供确定性测试控制防抖与 120ms 视觉冻结窗，生产缺省为 `Instant::now`）。
    pub fn set_rescore_clock(&mut self, clock: RescoreClock) {
        self.rescore.set_clock(clock);
    }

    /// 组句结束：什么都不等了；应用前文也作废（下一段组句 DLL 会再送）。
    pub(super) fn stop_rescoring(&mut self) {
        self.rescore.stop();
        self.rescore.clear_composition_shown();
        self.surrounding_before.clear();
        self.engine.set_rescoring_context(None);
    }

    /// DLL 送来聚焦会话的光标前文：给 Engine 当前文，缓存里按旧前文记的「要打分的」作废，重新攒一次并重新计时。
    /// 组句已经结束 / 不是聚焦会话的丢掉。
    pub(super) fn set_surrounding(
        &mut self,
        session: SessionId,
        text: String,
        selected: Option<String>,
    ) {
        let session_private = self.sessions.get(&session).is_some_and(|info| info.private);
        if self.is_private() || session_private {
            return;
        }
        let owns_focus = self.focused == Some(session)
            || (self.focused.is_none() && self.sessions.contains_key(&session));
        if let Some(sel) = selected.as_deref().filter(|s| !s.is_empty())
            && owns_focus
        {
            self.engine.note_selection_replace(sel);
        }
        if self.focused != Some(session) || self.engine.composition().is_empty() {
            return;
        }
        let context_changed = self.surrounding_before != text;
        self.surrounding_before = text.clone();
        self.engine
            .set_rescoring_context((!text.is_empty()).then_some(text));
        if matches!(self.composed, Some(Composed::Candidates { .. })) {
            if context_changed
                && (self.engine.has_choice_model() || self.engine.has_sentence_scorer())
            {
                let _ = self.engine.query();
            }
            self.schedule_rescoring();
            self.refresh_prediction();
        }
    }

    /// 缓冲变化之后：有整句路径等着打分就起防抖计时，否则停下。
    pub(super) fn schedule_rescoring(&mut self) {
        if self.engine.rescoring_pending() {
            self.rescore.schedule();
        } else {
            self.rescore.stop();
        }
    }

    /// 工人循环下次该多久后来一次 [`Self::tick`]：在等重排、键位提示在等停顿就按它们的节拍，
    /// 语音识别进行中要 30 ms 一拍尽快取异步结果，否则按配置热加载的一秒。
    pub fn next_tick(&self) -> Duration {
        let mut due = [self.rescore.next_deadline(), self.key_hint.next_deadline()]
            .into_iter()
            .flatten()
            .fold(super::reload::CONFIG_POLL_INTERVAL, Duration::min);
        if self.voice_active() {
            due = due.min(Duration::from_millis(30));
        }
        if self.translator_window_waiting() || self.in_place_waiting() {
            due = due.min(Duration::from_millis(50));
        }
        due
    }

    /// 到点了：接上加载好的模型、推进重排、键位提示停顿到点就弹出、看一眼配置文件。工人循环超时与 DLL 的 `Poll` 都会调。
    pub fn tick(&mut self) {
        self.attach_loaded_model();
        self.advance_rescoring();
        self.advance_key_hint();
        self.voice_advance();
        self.advance_translator_window();
        self.advance_in_place();
        self.poll_config_reload();
        if self.last_flush.elapsed() >= super::LEARNING_FLUSH_INTERVAL {
            self.flush_learning();
        }
    }

    /// 防抖到点就发请求；在等结果就收一次，收到了重查并重画当前页。
    fn advance_rescoring(&mut self) {
        if self.engine.composition().is_empty() || self.translation.is_some() {
            self.rescore.stop();
            return;
        }
        if self.rescore.debounce_elapsed() {
            if self.engine.request_rescoring() {
                self.rescore.start_polling();
            } else {
                self.rescore.stop();
            }
        }
        if !self.rescore.polling() {
            return;
        }
        if !self.engine.poll_rescoring() {
            // 等太久多半是前文变了（上屏后接着打下一段）、结果作废；真卡住也只是这轮不重排
            if self.rescore.expired() {
                tracing::debug!("等本地整句模型超时，本轮不重排");
                self.rescore.stop();
            }
            return;
        }
        self.rescore.stop();
        if self.highlight >= self.config.page_size || self.navigated {
            return;
        }
        self.requery_rescored();
    }

    /// 分回来了：按重排后的顺序重建候选布局，云端词与整句补全留着，重画当前页。
    /// 若当前第 1 候选展示已超过 120ms 视觉冻结保护窗，则冻结第 1 候选不变、仅更新第 2 及后续候选。
    fn requery_rescored(&mut self) {
        let freeze_first = self.rescore.first_frozen();
        let Ok(mut query) = self.engine.query() else {
            return;
        };
        let Some(Composed::Candidates {
            preedit,
            cursor,
            typed_keys,
            layout,
            spelling,
            ..
        }) = self.composed.as_mut()
        else {
            return;
        };
        let old_lead = layout
            .local()
            .iter()
            .find(|c| !matches!(c.kind, CandidateKind::Custom(_)))
            .cloned();
        let mut items = std::mem::take(&mut query.candidates.items);
        if freeze_first && let Some(pinned) = old_lead.clone() {
            freeze_leading_candidate(&mut items, pinned);
        }
        let cloud = layout.cloud().to_vec();
        let mut rebuilt =
            CandidateLayout::new(items, self.config.page_size, self.config.cloud_slots);
        if !cloud.is_empty() {
            if layout.cloud_first() {
                rebuilt.set_cloud_first(cloud);
            } else {
                rebuilt.set_cloud(cloud);
            }
        }
        *layout = rebuilt;
        (*preedit, *cursor, *typed_keys) = marked_parts(&query);
        **spelling = query;
        let frame = self.self_drawn_frame();
        self.reconcile_candidates(&frame);
        // 这次查询又记下了一批要算的（字分布回来后整句变了，新的一页还要选词打分；或者前文在结果回来之前换过）：
        // 用户还停着，不再等防抖，直接再来一轮
        if self.engine.rescoring_pending() && self.engine.request_rescoring() {
            self.rescore.start_polling();
        } else {
            self.rescore.stop();
        }
    }
}

/// 超过 120ms 视觉冻结窗时，保留原第 1 个非自定义候选 `pinned` 在首位不变，后续候选按新重排结果排列。
fn freeze_leading_candidate(items: &mut Vec<Candidate>, pinned: Candidate) {
    if items
        .iter()
        .any(|item| item.text == pinned.text && matches!(item.kind, CandidateKind::Custom(_)))
    {
        return;
    }
    let Some(lead_slot) = items
        .iter()
        .position(|c| !matches!(c.kind, CandidateKind::Custom(_)))
    else {
        items.push(pinned);
        return;
    };
    if items[lead_slot].text == pinned.text {
        return;
    }
    if let Some(found) = items[lead_slot + 1..]
        .iter()
        .position(|c| c.text == pinned.text && !matches!(c.kind, CandidateKind::Custom(_)))
    {
        let candidate = items.remove(lead_slot + 1 + found);
        items.insert(lead_slot, candidate);
    } else {
        items.insert(lead_slot, pinned);
    }
}

#[cfg(test)]
#[test]
fn freezing_lead_does_not_duplicate_a_custom_candidate() {
    let pinned = Candidate {
        text: "同文".to_owned(),
        kind: CandidateKind::Chinese,
        syllables: Vec::new(),
        reading: None,
        translation: None,
        aux_code: None,
    };
    let custom = Candidate {
        kind: CandidateKind::Custom(1),
        ..pinned.clone()
    };
    let mut items = vec![custom.clone()];
    freeze_leading_candidate(&mut items, pinned);
    assert_eq!(items, [custom]);
}

#[cfg(test)]
#[test]
fn requery_preserves_the_deadline_from_the_user_edit() {
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };
    use std::time::{Duration, Instant};

    let dictionary =
        qingjian_dictionary::Dictionary::parse("你\tni\t300\n尼\tni\t10\n").expect("fixture");
    let engine = qingjian_core::Engine::new(dictionary);
    let mut router = Router::new(engine, crate::dispatch::RouterConfig::default());
    let elapsed = Arc::new(AtomicU64::new(0));
    let clock = Arc::clone(&elapsed);
    let started = Instant::now();
    router.rescore.set_clock(Arc::new(move || {
        started + Duration::from_millis(clock.load(Ordering::Relaxed))
    }));
    router.engine.set_input("ni");
    router.recompose();
    // 模拟首轮查询改变了显示首位，确保旧实现会重置时间戳。
    if let Some(Composed::Candidates { layout, .. }) = &mut router.composed {
        layout.local_mut().swap(0, 1);
    } else {
        panic!("expected candidate composition");
    }
    elapsed.store(90, Ordering::Relaxed);
    router.requery_rescored();
    elapsed.store(150, Ordering::Relaxed);
    assert!(router.rescore.first_frozen());
}
