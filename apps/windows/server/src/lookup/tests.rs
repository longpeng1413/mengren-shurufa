use super::gesture::Gesture;

fn gesture() -> Gesture {
    Gesture::new(8, 500, 4)
}

#[test]
fn a_drag_shows_the_icon_but_a_plain_click_does_not() {
    let mut g = gesture();
    g.down(100, 100, 1_000);
    assert!(g.up(160, 104, false));
    g.down(300, 300, 5_000);
    assert!(!g.up(302, 301, false));
}

#[test]
fn dragging_a_window_does_not_count() {
    let mut g = gesture();
    g.down(100, 100, 1_000);
    assert!(!g.up(400, 300, true));
}

#[test]
fn a_double_click_counts_only_when_close_in_time_and_place() {
    let mut g = gesture();
    g.down(50, 50, 1_000);
    assert!(!g.up(50, 50, false));
    g.down(51, 50, 1_200);
    assert!(g.up(51, 50, false), "double click selects a word");
    g.down(51, 50, 1_400);
    assert!(g.up(51, 50, false), "triple click selects a line");
    g.down(51, 50, 3_000);
    assert!(!g.up(51, 50, false), "too late");
    g.down(90, 50, 3_100);
    assert!(!g.up(90, 50, false), "too far");
}

#[test]
fn a_release_without_a_press_is_ignored() {
    let mut g = gesture();
    assert!(!g.up(10, 10, false));
}

#[test]
fn the_tick_count_may_wrap() {
    let mut g = gesture();
    g.down(5, 5, u32::MAX - 100);
    assert!(!g.up(5, 5, false));
    g.down(5, 5, 100);
    assert!(g.up(5, 5, false));
}

#[test]
fn screen_points_survive_packing_including_negative_monitors() {
    for (x, y) in [(0, 0), (1920, 1080), (-1280, 300), (3839, -200)] {
        assert_eq!(super::unpack(super::pack(x, y)), (x, y));
    }
}

mod hover {
    use std::time::{Duration, Instant};

    use qingjian_platform::HoverMode;

    use super::super::hover::{Dwell, Sample};

    fn at(x: i32, y: i32, ctrl: bool) -> Sample {
        Sample {
            x,
            y,
            ctrl,
            button: false,
        }
    }

    fn ms(start: Instant, value: u64) -> Instant {
        start + Duration::from_millis(value)
    }

    #[test]
    fn ctrl_mode_fires_once_after_a_short_rest_with_ctrl_held() {
        let mut dwell = Dwell::default();
        dwell.set_mode(HoverMode::Ctrl);
        let t = Instant::now();
        assert_eq!(dwell.tick(at(100, 100, false), ms(t, 0)), None);
        assert_eq!(dwell.tick(at(100, 100, false), ms(t, 900)), None, "no ctrl");
        assert_eq!(dwell.tick(at(100, 100, true), ms(t, 1000)), None);
        assert_eq!(dwell.tick(at(101, 102, true), ms(t, 1100)), None);
        assert_eq!(
            dwell.tick(at(101, 101, true), ms(t, 1300)),
            None,
            "Ctrl+C 常在按下 Ctrl 后 0.3 秒内按 C，这时还不弹"
        );
        assert_eq!(
            dwell.tick(at(101, 101, true), ms(t, 1500)),
            Some((100, 100))
        );
        assert_eq!(
            dwell.tick(at(101, 101, true), ms(t, 1800)),
            None,
            "once per rest"
        );
        assert_eq!(
            dwell.tick(at(160, 101, true), ms(t, 1900)),
            None,
            "moved away"
        );
        assert_eq!(
            dwell.tick(at(160, 101, true), ms(t, 2400)),
            Some((160, 101))
        );
    }

    #[test]
    fn always_mode_waits_longer_and_buttons_cancel() {
        let mut dwell = Dwell::default();
        dwell.set_mode(HoverMode::Always);
        let t = Instant::now();
        assert_eq!(dwell.tick(at(5, 5, false), ms(t, 0)), None);
        assert_eq!(dwell.tick(at(5, 5, false), ms(t, 300)), None);
        let mut pressed = at(5, 5, false);
        pressed.button = true;
        assert_eq!(dwell.tick(pressed, ms(t, 600)), None, "dragging");
        assert_eq!(dwell.tick(at(5, 5, false), ms(t, 700)), None);
        assert_eq!(dwell.tick(at(5, 5, false), ms(t, 1250)), Some((5, 5)));
    }

    #[test]
    fn off_never_fires() {
        let mut dwell = Dwell::default();
        let t = Instant::now();
        for step in 0..20 {
            assert_eq!(dwell.tick(at(1, 1, true), ms(t, step * 100)), None);
        }
    }
}

mod gate {
    use std::time::{Duration, Instant};

    use qingjian_platform::HoverMode;
    use windows::Win32::UI::WindowsAndMessaging::{WM_LBUTTONDOWN, WM_MOUSEWHEEL};

    use super::super::gate::{
        CancelDispatch, CancelScope, HoverGate, InputSnapshot, KEY_COOLDOWN_MS,
        POINTER_OR_FOCUS_COOLDOWN_MS, is_hover_noise,
    };
    use super::super::hover::{Dwell, SLOP, Sample};
    use super::super::watch;

    const VK_LCONTROL: u32 = 0xA2;
    const VK_V: u32 = 0x56;

    fn snap(ctrl: bool, other_modifier: bool, fg: isize) -> InputSnapshot {
        InputSnapshot {
            x: 200,
            y: 300,
            ctrl,
            other_modifier,
            mouse_button: false,
            foreground: fg,
            root: fg,
        }
    }

    #[test]
    fn inflight_v_key_cancels_ctrl_hover_and_dispatches_all_hover() {
        let gate = HoverGate::new();
        let s = snap(true, false, 100);
        assert!(gate.armed(HoverMode::Ctrl, s, 1000));
        let ticket = gate.issue_ticket(HoverMode::Ctrl, s);

        assert_eq!(gate.on_key_down(VK_V, false, 1100), None);
        assert!(!gate.can_commit(ticket, HoverMode::Ctrl, s, 1150, SLOP));

        let gate2 = HoverGate::new();
        let ticket2 = gate2.issue_ticket(HoverMode::Ctrl, s);
        gate2.mark_sent(ticket2.epoch);
        assert_eq!(
            gate2.on_key_down(VK_V, false, 2000),
            Some(CancelDispatch {
                epoch: ticket2.epoch,
                scope: CancelScope::AllHover,
            })
        );
        assert_eq!(gate2.on_key_down(VK_V, false, 2050), None);
    }

    #[test]
    fn inflight_ctrl_release_cancels_pending_only() {
        let gate = HoverGate::new();
        let s = snap(true, false, 100);
        let ticket = gate.issue_ticket(HoverMode::Ctrl, s);

        assert_eq!(gate.on_key_up(VK_LCONTROL, true), None);
        assert!(gate.can_commit(ticket, HoverMode::Ctrl, s, 1060, SLOP));

        gate.mark_sent(ticket.epoch);
        assert_eq!(
            gate.on_key_up(VK_LCONTROL, false),
            Some(CancelDispatch {
                epoch: ticket.epoch,
                scope: CancelScope::PendingOnly,
            })
        );
        assert!(!gate.can_commit(ticket, HoverMode::Ctrl, s, 1110, SLOP));
        assert_eq!(
            gate.on_key_down(VK_V, false, 1120),
            Some(CancelDispatch {
                epoch: ticket.epoch,
                scope: CancelScope::AllHover,
            })
        );
    }

    #[test]
    fn mutually_exclusive_modifiers_never_arm() {
        let gate = HoverGate::new();
        let shift_ctrl = snap(true, true, 100);
        assert!(!gate.armed(HoverMode::Ctrl, shift_ctrl, 1000));
        assert!(!gate.armed(HoverMode::Always, shift_ctrl, 1000));

        let clean_ctrl = snap(true, false, 100);
        let ticket = gate.issue_ticket(HoverMode::Ctrl, clean_ctrl);
        gate.mark_sent(ticket.epoch);
        assert_eq!(
            gate.on_key_down(VK_LCONTROL, true, 1200),
            Some(CancelDispatch {
                epoch: ticket.epoch,
                scope: CancelScope::AllHover,
            })
        );
        assert!(!gate.armed(HoverMode::Ctrl, clean_ctrl, 1300));
    }

    #[test]
    fn pointer_activity_cancels_hover_even_when_selection_is_disabled() {
        let gate = HoverGate::new();
        let s = snap(false, false, 100);
        let ticket = gate.issue_ticket(HoverMode::Always, s);
        gate.mark_sent(ticket.epoch);
        assert_eq!(
            gate.on_pointer_activity(500),
            Some(CancelDispatch {
                epoch: ticket.epoch,
                scope: CancelScope::PendingOnly,
            })
        );
        assert_eq!(gate.on_pointer_activity(550), None);
        assert!(!gate.armed(HoverMode::Always, s, 550 + POINTER_OR_FOCUS_COOLDOWN_MS - 1));
        assert!(gate.armed(HoverMode::Always, s, 550 + POINTER_OR_FOCUS_COOLDOWN_MS));

        super::super::set_enabled(false);
        super::super::set_hover(HoverMode::Always);
        let before = watch::test_gate().epoch();
        super::super::mouse(WM_LBUTTONDOWN, 10, 10, 100);
        let after_click = watch::test_gate().epoch();
        assert!(after_click > before);

        super::super::mouse(WM_MOUSEWHEEL, 10, 10, 120);
        let after_wheel = watch::test_gate().epoch();
        assert!(after_wheel > after_click);
        assert!(!watch::test_gate().armed(HoverMode::Always, s, watch::test_now_ms()));

        super::super::set_hover(HoverMode::Off);
    }

    #[test]
    fn injected_ctrl_v_cooldown_blocks_both_modes_until_elapsed() {
        let gate = HoverGate::new();
        let t = 5_000;
        assert_eq!(gate.on_key_down(VK_LCONTROL, false, t), None);
        assert_eq!(gate.on_key_down(VK_V, false, t + 10), None);
        assert_eq!(gate.on_key_up(VK_V, true), None);
        assert_eq!(gate.on_key_up(VK_LCONTROL, false), None);

        let always_snap = snap(false, false, 100);
        let ctrl_snap = snap(true, false, 100);
        assert!(!gate.armed(HoverMode::Always, always_snap, t + 10 + KEY_COOLDOWN_MS - 1));
        assert!(!gate.armed(HoverMode::Ctrl, ctrl_snap, t + 10 + KEY_COOLDOWN_MS - 1));

        assert!(gate.armed(HoverMode::Always, always_snap, t + 10 + KEY_COOLDOWN_MS));
        assert!(gate.armed(HoverMode::Ctrl, ctrl_snap, t + 10 + KEY_COOLDOWN_MS));

        assert_eq!(gate.on_key_down(VK_V, false, t + 2000), None);
        assert!(!gate.armed(HoverMode::Ctrl, ctrl_snap, t + 2000 + KEY_COOLDOWN_MS + 500));
        assert_eq!(gate.on_key_up(VK_LCONTROL, false), None);
        assert!(gate.armed(HoverMode::Ctrl, ctrl_snap, t + 4010));
    }

    #[test]
    fn foreground_switch_resets_dwell_and_applies_cooldown() {
        let gate = HoverGate::new();
        let mut dwell = Dwell::default();
        dwell.set_mode(HoverMode::Always);
        let start = Instant::now();
        let sample = Sample {
            x: 200,
            y: 300,
            ctrl: false,
            button: false,
        };
        assert_eq!(dwell.tick(sample, start), None);
        assert_eq!(dwell.tick(sample, start + Duration::from_millis(350)), None);

        let fg1 = snap(false, false, 100);
        let fg2 = snap(false, false, 200);
        let ticket = gate.issue_ticket(HoverMode::Always, fg1);
        assert!(!gate.can_commit(ticket, HoverMode::Always, fg2, 1000, SLOP));

        gate.mark_sent(ticket.epoch);
        assert_eq!(
            gate.invalidate(1000, true),
            Some(CancelDispatch {
                epoch: ticket.epoch,
                scope: CancelScope::AllHover,
            })
        );
        dwell.reset();
        assert_eq!(
            dwell.tick(sample, start + Duration::from_millis(600)),
            None,
            "reset clears prior dwell progress"
        );
        assert!(!gate.armed(
            HoverMode::Always,
            fg2,
            1000 + POINTER_OR_FOCUS_COOLDOWN_MS - 1
        ));
        assert!(gate.armed(HoverMode::Always, fg2, 1000 + POINTER_OR_FOCUS_COOLDOWN_MS));
    }

    #[test]
    fn hover_noise_filter_blocks_ocr_fragments_and_allows_real_words() {
        for noise in ["", "   ", "a", "I", "x", "V", "123", "0", "---"] {
            assert!(is_hover_noise(noise), "expected noise: {noise:?}");
        }
        for valid in ["go", "hello", "好", "粘贴", "AI"] {
            assert!(!is_hover_noise(valid), "expected valid word: {valid:?}");
        }
    }
}

/// 手动跑：`MENGREN_PROBE=x,y cargo test -p qingjian-windows-server --lib probe_word_at -- --ignored --nocapture`，
/// 看屏幕上这一点取到的词（辅助接口优先、只用截图识字两种）。
#[test]
#[ignore = "reads the live screen at MENGREN_PROBE=x,y"]
fn probe_word_at() {
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
    let point = std::env::var("MENGREN_PROBE").expect("MENGREN_PROBE=x,y");
    let (x, y) = point.split_once(',').expect("x,y");
    let (x, y): (i32, i32) = (x.trim().parse().unwrap(), y.trim().parse().unwrap());
    println!("automation or OCR: {:?}", super::point::word_at(x, y));
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    println!("OCR only: {:?}", super::ocr::word_at(x, y));
}
