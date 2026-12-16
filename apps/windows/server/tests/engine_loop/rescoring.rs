//! 本地模型重排与隐私会话。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use qingjian_windows_server::dispatch::VISUAL_FREEZE_WINDOW;

use crate::support::*;

struct ManualClock {
    base: Instant,
    offset_ms: AtomicU64,
}

impl ManualClock {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            base: Instant::now(),
            offset_ms: AtomicU64::new(0),
        })
    }

    fn advance_ms(&self, delta_ms: u64) {
        self.offset_ms.fetch_add(delta_ms, Ordering::SeqCst);
    }

    fn now(&self) -> Instant {
        self.base + Duration::from_millis(self.offset_ms.load(Ordering::SeqCst))
    }
}

fn poll_frame(router: &mut Router) -> Frame {
    match router.handle(ClientMessage::Poll { session: SESSION }) {
        Some(ServerMessage::Update { frame, .. }) => frame,
        other => panic!("expected Update, got {other:?}"),
    }
}

#[test]
fn fast_rescore_within_120ms_replaces_first_candidate_deterministically() {
    let clock = ManualClock::new();
    let mut router = router_with_scorer("你它");
    let clock_ref = Arc::clone(&clock);
    router.set_rescore_clock(Arc::new(move || clock_ref.now()));
    let (wake_tx, wake_rx) = mpsc::channel();
    router.set_rescoring_wake(Arc::new(move || {
        let _ = wake_tx.send(());
    }));

    let (_, _, frame) = type_letters(&mut router, "nita");
    assert_eq!(candidate_texts(&frame).first(), Some(&"你他"));

    // 推进 30ms 跨过防抖阈值并发起后台打分，不用 sleep
    clock.advance_ms(30);
    router.tick();
    wake_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("scorer worker should signal completion");

    // 停键 90ms（处于 30ms~120ms 快速重排窗口内）收到结果：允许替换第 1 候选
    clock.advance_ms(60);
    assert!(Duration::from_millis(90) <= VISUAL_FREEZE_WINDOW);
    router.tick();
    let frame = poll_frame(&mut router);
    assert_eq!(candidate_texts(&frame).first(), Some(&"你它"));
}

#[test]
fn late_rescore_after_120ms_freezes_first_and_updates_following_candidates() {
    let clock = ManualClock::new();
    let mut router = router_with_scorer("你它");
    let clock_ref = Arc::clone(&clock);
    router.set_rescore_clock(Arc::new(move || clock_ref.now()));
    let (wake_tx, wake_rx) = mpsc::channel();
    router.set_rescoring_wake(Arc::new(move || {
        let _ = wake_tx.send(());
    }));

    let (_, _, frame) = type_letters(&mut router, "nita");
    assert_eq!(candidate_texts(&frame).first(), Some(&"你他"));

    // 30ms 触发请求，但重排结果在 150ms（超过 120ms 视觉冻结窗）才被主循环消费
    clock.advance_ms(30);
    router.tick();
    wake_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("scorer worker should signal completion");
    clock.advance_ms(120);
    router.tick();

    let frame = poll_frame(&mut router);
    let texts = candidate_texts(&frame);
    assert_eq!(
        texts.first(),
        Some(&"你他"),
        "超过 120ms 视觉冻结窗后第 1 候选必须冻结，防止眼看 A 敲空格上屏 B: {texts:?}"
    );
    assert_eq!(
        texts.get(1),
        Some(&"你它"),
        "重排偏爱的整句应更新到第 2 候选供数字键选择: {texts:?}"
    );

    // 此时按空格（0x20）上屏的必须是用户眼看的第 1 候选「你他」
    let (outcome, commit, _) = press(&mut router, KeyEvent::new(0x20, Some(' '), Default::default()));
    assert_eq!(outcome, KeyOutcome::Consumed);
    assert_eq!(commit.as_deref(), Some("你他"));
}

#[test]
fn next_keystroke_resets_120ms_freeze_window_for_new_composition() {
    let clock = ManualClock::new();
    let mut router = router_with_scorer("你它");
    let clock_ref = Arc::clone(&clock);
    router.set_rescore_clock(Arc::new(move || clock_ref.now()));
    let (wake_tx, wake_rx) = mpsc::channel();
    router.set_rescoring_wake(Arc::new(move || {
        let _ = wake_tx.send(());
    }));

    // 先敲前半截并停顿 250ms（远超 120ms）
    type_letters(&mut router, "ni");
    clock.advance_ms(250);

    // 再继续敲后半截：新击键刷新屏幕首选，重置 120ms 窗口
    let (_, _, frame) = type_letters(&mut router, "ta");
    assert_eq!(candidate_texts(&frame).first(), Some(&"你他"));
    while wake_rx.try_recv().is_ok() {}

    clock.advance_ms(30);
    router.tick();
    wake_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("scorer worker should signal completion");

    // 距离最新击键仅 70ms（<= 120ms）：快速重排正常生效替换第 1 候选
    clock.advance_ms(40);
    router.tick();
    let frame = poll_frame(&mut router);
    assert_eq!(candidate_texts(&frame).first(), Some(&"你它"));
}

#[test]
fn local_model_rescoring_reorders_sentence_after_pause() {
    // k 优路径按末词分状态，几条路径要在末词上不同才都留下来：ni + ta → 你他 / 你她 / 你它
    let mut router = router_with_scorer("你它");
    let (_, _, frame) = type_letters(&mut router, "nita");
    // 按键时只按词级模型：他 的词频高，首选是「你他」
    assert_eq!(candidate_texts(&frame).first(), Some(&"你他"));
    // 在等防抖，工人循环该在 80 ms 内醒来
    assert!(router.next_tick() <= std::time::Duration::from_millis(80));

    let frame = tick_until_first(&mut router, "你它", std::time::Duration::from_secs(3));
    assert_eq!(
        candidate_texts(&frame).first(),
        Some(&"你它"),
        "停顿后模型偏爱的整句应换到首位，实际：{:?}",
        candidate_texts(&frame)
    );
    // 换完不再等；空闲节拍回到看配置文件的一秒
    assert_eq!(router.next_tick(), std::time::Duration::from_secs(1));
}

#[test]
fn local_model_does_not_touch_a_navigated_page() {
    let mut router = router_with_scorer("你它");
    type_letters(&mut router, "nita");
    // 用户动过高亮：模型的结果只留在缓存里，不换正在看的这页
    let (_, _, frame) = press(&mut router, KeyEvent::new(0x28, None, Default::default())); // VK_DOWN
    assert_eq!(candidate_texts(&frame).first(), Some(&"你他"));
    // 防抖 80 ms + 假模型立即回分，300 ms 足够等到结果；首选仍是原来的
    let frame = tick_until_first(&mut router, "你它", std::time::Duration::from_millis(300));
    assert_eq!(candidate_texts(&frame).first(), Some(&"你他"));
}

#[test]
fn surrounding_text_arriving_after_the_first_key_still_rescoring() {
    let mut router = router_with_scorer("你它");
    type_letters(&mut router, "nita");
    // DLL 在起组句的编辑会话里读到前文、按键之后才送来：前文换了，缓存按旧前文记的作废，要能重新排期
    assert_eq!(
        router.handle(ClientMessage::Surrounding {
            session: SESSION,
            text: "今天".to_owned(),
        }),
        None
    );
    assert!(router.next_tick() <= std::time::Duration::from_millis(80));
    let frame = tick_until_first(&mut router, "你它", std::time::Duration::from_secs(3));
    assert_eq!(candidate_texts(&frame).first(), Some(&"你它"));
    // 别的会话送来的前文不影响聚焦会话
    assert_eq!(
        router.handle(ClientMessage::Surrounding {
            session: SessionId(9),
            text: "无关".to_owned(),
        }),
        None
    );
}

/// DLL 报来「私密输入框」：Engine 进私密（不学不记不发云端），焦点换到别的会话按那个会话的状态重设，切回来再进。
#[test]
fn privacy_follows_the_focused_session() {
    let mut router = router();
    // 真实顺序：第一键起组句，DLL 在那次编辑会话里判出私密再报来
    let (outcome, commit, _) = type_letters(&mut router, "kaifa");
    assert_eq!(outcome, KeyOutcome::Consumed);
    assert_eq!(commit, None);
    assert!(!router.is_private());
    assert_eq!(
        router.handle(ClientMessage::Privacy {
            session: SESSION,
            private: true,
        }),
        None
    );
    assert!(router.is_private());
    // 隐私边界丢弃原组句，随后在私密框重新输入仍可上屏。
    let (_, commit, _) = press(&mut router, digit(1));
    assert!(commit.is_none());
    type_letters(&mut router, "kaifa");
    let (_, commit, _) = press(&mut router, digit(1));
    assert!(commit.is_some());
    // 另一个会话开进来拿焦点：它不私密
    open_session(&mut router, SessionId(2), None);
    press_in(&mut router, SessionId(2), letter('k'));
    assert!(!router.is_private());
    // 焦点回到第一个会话：仍是私密
    press_in(&mut router, SESSION, letter('k'));
    assert!(router.is_private());
    // 报不私密了
    assert_eq!(
        router.handle(ClientMessage::Privacy {
            session: SESSION,
            private: false,
        }),
        None
    );
    assert!(!router.is_private());
    // 别的会话的私密状态不影响聚焦会话
    assert_eq!(
        router.handle(ClientMessage::Privacy {
            session: SessionId(9),
            private: true,
        }),
        None
    );
    assert!(!router.is_private());
}

#[test]
fn asynchronous_public_confirmation_keeps_the_first_key() {
    let mut router = router();
    let (_, commit, _) = press(&mut router, letter('k'));
    assert!(commit.is_none());
    assert!(!router.is_private());
    router.handle(ClientMessage::Privacy {
        session: SESSION,
        private: false,
    });
    type_letters(&mut router, "aifa");
    let (_, commit, _) = press(&mut router, digit(1));
    assert_eq!(commit.as_deref(), Some("开发"));
}

#[test]
fn closing_private_session_and_switching_ime_reset_engine_privacy() {
    let mut router = router();
    press(&mut router, letter('k'));
    router.handle(ClientMessage::Privacy {
        session: SESSION,
        private: true,
    });
    assert!(router.is_private());

    router.handle(ClientMessage::ImeSwitched {
        session: SessionId(9),
    });
    assert!(router.is_private());
    router.handle(ClientMessage::CloseSession { session: SESSION });
    assert!(!router.is_private());
    router.handle(ClientMessage::ImeSwitched { session: SESSION });
    assert!(!router.is_private());
}

#[test]
fn reopening_or_switching_the_focused_private_session_resets_engine_privacy() {
    let mut router = router();
    for reopen in [true, false] {
        press(&mut router, letter('k'));
        router.handle(ClientMessage::Privacy {
            session: SESSION,
            private: true,
        });
        assert!(router.is_private());
        if reopen {
            open_session(&mut router, SESSION, None);
        } else {
            router.handle(ClientMessage::ImeSwitched { session: SESSION });
        }
        assert!(!router.is_private());
    }
}
