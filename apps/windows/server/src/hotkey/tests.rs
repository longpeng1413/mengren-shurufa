//! 全局键盘鼠标钩子与语音注入状态机测试。

use super::*;
use crate::dispatch::VoiceInsertResult;
use qingjian_platform::foreground::InputFocus;
use std::sync::mpsc::{Receiver, channel};

fn test_state(voice: VoiceHotkey, hold_ms: u64) -> (State, Receiver<Work>) {
    let (work, rx) = channel();
    let state = State {
        work,
        voice,
        hold: Duration::from_millis(hold_ms),
        speak: None,
        translate: None,
        modifiers: 0,
        modifier_pressed_at: [None; 8],
        pending: None,
        held_voice: None,
        swallowed: Vec::new(),
        mask: false,
        double_ctrl: false,
        double_shift: false,
        tap_press: None,
        last_tap: None,
    };
    (state, rx)
}

fn press_actual(
    state: &mut State,
    vk: u32,
    down: bool,
    now: Instant,
    actual_modifiers: u8,
    listening: bool,
) -> bool {
    state.key_with_actual(KeyInput {
        vk,
        down,
        injected: false,
        now,
        actual_modifiers,
        listening,
    })
}

/// 需要交互桌面。只在本测试拥有前台焦点的 EDIT 内发送，退出即销毁。
#[test]
#[ignore = "requires an interactive Windows desktop"]
fn unicode_delivery_reaches_the_native_caret() {
    use windows::Win32::Foundation::HWND;
    use windows::Win32::UI::Input::KeyboardAndMouse::SetFocus;
    use windows::Win32::UI::WindowsAndMessaging::*;
    use windows::core::w;
    struct TestWindow(HWND);
    impl Drop for TestWindow {
        fn drop(&mut self) {
            let _ = unsafe { DestroyWindow(self.0) };
        }
    }
    unsafe {
        let edit = TestWindow(
            CreateWindowExW(
                Default::default(),
                w!("EDIT"),
                w!("AB"),
                WS_OVERLAPPEDWINDOW | WS_VISIBLE,
                50,
                50,
                230,
                90,
                None,
                None,
                None,
                None,
            )
            .unwrap(),
        );
        let _ = SetForegroundWindow(edit.0);
        let _ = SetFocus(Some(edit.0));
        let target = InputFocus::current().expect("interactive keyboard focus");
        assert_eq!(
            target.window, edit.0.0 as isize,
            "test window must own focus before sending"
        );
        SendMessageW(edit.0, 0xb1, Some(WPARAM(1)), Some(LPARAM(1)));
        assert_eq!(insert_voice(target, "语音🙂"), VoiceInsertResult::Sent);
        let until = Instant::now() + Duration::from_secs(2);
        let mut msg = MSG::default();
        let mut result = String::new();
        while Instant::now() < until {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let mut buf = [0; 32];
            let len = GetWindowTextW(edit.0, &mut buf);
            result = String::from_utf16_lossy(&buf[..len as usize]);
            if result == "A语音🙂B" {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(result, "A语音🙂B");
    }
}

#[test]
fn voice_trigger_flow() {
    let (mut s, rx) = test_state(VoiceHotkey::RightAlt, 400);
    s.translate = Some((3, 70));
    s.double_ctrl = true;
    s.double_shift = true;
    let now = Instant::now();
    let later = now + s.hold;
    assert!(!s.key(0xa5, true, true, now));
    assert!(!s.tick(later));
    assert!(!s.key(0xa5, true, false, now));
    assert!(!s.key(0xa5, false, false, now));
    assert!(!s.tick(later));
    s.key(0xa5, true, false, now);
    s.key(9, true, false, now);
    assert!(!s.tick(later));
    s.key(0xa5, false, false, now);
    s.key(0xa5, true, false, now);
    assert!(s.tick(later));
    assert!(!s.tick(later));
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceKey { down: true })));
    assert!(s.key(0xa5, true, false, later));
    assert!(s.key(0xa5, true, false, later));
    assert!(!s.key(0xa5, false, false, later));
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceKey { down: false })));
    s.key(0xa5, true, false, now);
    s.key(0xa2, true, false, now);
    assert!(s.key(70, true, false, now));
    assert!(s.key(70, true, false, now));
    assert!(s.key(70, false, false, now));
    assert!(matches!(rx.try_recv(), Ok(Work::OpenTranslator)));
    LISTENING.store(true, Ordering::Release);
    assert!(s.key(27, true, false, now));
    assert!(s.key(27, false, false, now));
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceCancel)));
    LISTENING.store(false, Ordering::Release);
    assert!(rx.try_recv().is_err());
}

#[test]
fn another_key_during_the_hold_cancels_the_recording() {
    let (mut s, rx) = test_state(VoiceHotkey::RightAlt, 150);
    let now = Instant::now();
    s.key(0xa5, true, false, now);
    assert!(s.tick(now + s.hold));
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceKey { down: true })));
    assert!(!s.key(0x56, true, false, now));
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceCancel)));
    s.key(0xa5, false, false, now);
    assert!(rx.try_recv().is_err(), "松开时不该再发一次结束");
    s.key(0xa5, true, false, now);
    assert!(s.tick(now + s.hold));
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceKey { down: true })));
    assert!(!s.key(0xa0, true, false, now));
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceCancel)));
    s.key(0xa0, false, false, now);
    s.key(0xa5, false, false, now);
    assert!(rx.try_recv().is_err());
    s.key(0xa5, true, false, now);
    assert!(s.tick(now + s.hold));
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceKey { down: true })));
    s.mouse();
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceCancel)));
    s.key(0xa5, false, false, now);
    assert!(rx.try_recv().is_err());
}

#[test]
fn hold_is_voided_by_other_modifiers_and_mouse_and_win_combos_are_masked() {
    let (mut s, rx) = test_state(VoiceHotkey::Win, 400);
    s.translate = Some((MOD_WIN | 4, 70));
    s.double_ctrl = true;
    s.double_shift = true;
    let now = Instant::now();
    let later = now + s.hold;
    s.key(0x5b, true, false, now);
    s.key(0x5b, true, false, now);
    assert!(s.pending.is_some());
    s.key(0xa0, true, false, now);
    assert!(!s.tick(later));
    s.key(0xa0, false, false, now);
    s.key(0x5b, false, false, now);
    s.key(0x5b, true, false, now);
    s.mouse();
    assert!(!s.tick(later));
    s.key(0xa0, true, false, now);
    assert!(s.key(70, true, false, now));
    assert!(std::mem::take(&mut s.mask));
    assert!(s.key(70, false, false, now));
    assert!(matches!(rx.try_recv(), Ok(Work::OpenTranslator)));
    assert!(rx.try_recv().is_err());
}

#[test]
fn double_tap_right_ctrl_opens_the_translator() {
    let (mut s, rx) = test_state(VoiceHotkey::RightAlt, 400);
    s.double_ctrl = true;
    s.double_shift = true;
    let t0 = Instant::now();
    let at = |ms: u64| t0 + Duration::from_millis(ms);
    let tap = |s: &mut State, down: u64, up: u64| {
        assert!(
            !s.key(VK_RCONTROL, true, false, at(down)),
            "right Ctrl is never swallowed"
        );
        assert!(!s.key(VK_RCONTROL, false, false, at(up)));
    };
    tap(&mut s, 0, 80);
    tap(&mut s, 200, 260);
    assert!(matches!(rx.try_recv(), Ok(Work::OpenTranslator)));
    tap(&mut s, 330, 380);
    assert!(rx.try_recv().is_err());
    tap(&mut s, 2_000, 2_050);
    tap(&mut s, 2_600, 2_650);
    assert!(rx.try_recv().is_err());
    tap(&mut s, 4_000, 4_500);
    tap(&mut s, 4_600, 4_650);
    assert!(rx.try_recv().is_err());
    tap(&mut s, 6_000, 6_050);
    s.key(0x43, true, false, at(6_100));
    s.key(0x43, false, false, at(6_120));
    tap(&mut s, 6_200, 6_250);
    assert!(rx.try_recv().is_err());
    tap(&mut s, 8_000, 8_050);
    s.mouse();
    tap(&mut s, 8_200, 8_250);
    assert!(rx.try_recv().is_err());
    s.key(0xA0, true, false, at(10_000));
    tap(&mut s, 10_010, 10_050);
    tap(&mut s, 10_100, 10_150);
    s.key(0xA0, false, false, at(10_200));
    assert!(rx.try_recv().is_err());
    s.double_ctrl = false;
    tap(&mut s, 12_000, 12_050);
    tap(&mut s, 12_200, 12_250);
    assert!(rx.try_recv().is_err());
    let shift = |s: &mut State, down: u64, up: u64| {
        assert!(
            !s.key(VK_RSHIFT, true, false, at(down)),
            "right Shift is never swallowed"
        );
        assert!(!s.key(VK_RSHIFT, false, false, at(up)));
    };
    shift(&mut s, 14_000, 14_050);
    shift(&mut s, 14_200, 14_250);
    assert!(matches!(rx.try_recv(), Ok(Work::TranslateInPlace)));
    s.double_ctrl = true;
    tap(&mut s, 16_000, 16_050);
    shift(&mut s, 16_200, 16_250);
    assert!(rx.try_recv().is_err());
    s.double_shift = false;
    shift(&mut s, 18_000, 18_050);
    shift(&mut s, 18_200, 18_250);
    assert!(rx.try_recv().is_err());
}

#[test]
fn bare_f11_and_f12_shortcuts_fire_and_swallow_without_modifiers() {
    let (mut s, rx) = test_state(VoiceHotkey::Shortcut, 400);
    s.speak = combo("f11".parse().ok());
    s.translate = combo("f12".parse().ok());
    let now = Instant::now();
    assert!(s.key(0x7B, true, false, now));
    assert!(!s.mask);
    assert!(s.key(0x7B, false, false, now));
    assert!(matches!(rx.try_recv(), Ok(Work::OpenTranslator)));
    assert!(!s.key(0xA2, true, false, now));
    assert!(!s.key(0x7B, true, false, now));
    assert!(!s.key(0x7B, false, false, now));
    assert!(!s.key(0xA2, false, false, now));
    assert!(rx.try_recv().is_err());
    assert!(s.key(0x7A, true, false, now));
    assert!(s.key(0x7A, true, false, now));
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceKey { down: true })));
    assert!(rx.try_recv().is_err());
    assert!(s.key(0x7A, false, false, now));
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceKey { down: false })));
}

#[test]
fn lost_ctrl_alt_keyup_does_not_swallow_plain_f_into_translator() {
    let (mut s, rx) = test_state(VoiceHotkey::RightAlt, 400);
    s.translate = Some((3, 70));
    let now = Instant::now();
    assert!(!press_actual(&mut s, 0xA2, true, now, 0, false));
    assert!(!press_actual(
        &mut s,
        0xA5,
        true,
        now,
        physical_bit(0xA2),
        false
    ));
    assert_eq!(s.modifiers, physical_bit(0xA2) | physical_bit(0xA5));
    assert!(!press_actual(&mut s, 70, true, now, 0, false));
    assert_eq!(s.modifiers, 0);
    assert!(s.swallowed.is_empty());
    assert!(rx.try_recv().is_err());
    assert!(!press_actual(&mut s, 70, false, now, 0, true));
    assert!(rx.try_recv().is_err());
}

#[test]
fn lost_swallowed_keyup_does_not_block_next_fresh_f_press() {
    let (mut s, rx) = test_state(VoiceHotkey::RightAlt, 400);
    s.translate = Some((3, 70));
    let now = Instant::now();
    let ctrl_alt = physical_bit(0xA2) | physical_bit(0xA5);
    assert!(!press_actual(&mut s, 0xA2, true, now, 0, false));
    assert!(!press_actual(
        &mut s,
        0xA5,
        true,
        now,
        physical_bit(0xA2),
        false
    ));
    assert!(press_actual(&mut s, 70, true, now, ctrl_alt, false));
    assert!(matches!(rx.try_recv(), Ok(Work::OpenTranslator)));
    assert_eq!(s.swallowed.len(), 1);
    assert_eq!(s.swallowed[0].vk, 70);
    assert!(!press_actual(&mut s, 70, true, now, 0, false));
    assert!(s.swallowed.is_empty());
    assert_eq!(s.modifiers, 0);
    assert!(rx.try_recv().is_err());
    assert!(!press_actual(&mut s, 70, false, now, 0, false));
    assert!(rx.try_recv().is_err());
}

#[test]
fn lost_voice_hold_keyup_releases_stuck_recording_on_tick() {
    let (mut s, rx) = test_state(VoiceHotkey::RightAlt, 200);
    let now = Instant::now();
    let ralt = physical_bit(0xA5);
    assert!(!press_actual(&mut s, 0xA5, true, now, 0, false));
    assert!(s.tick_with_actual(now + s.hold, ralt));
    assert_eq!(s.held_voice, Some(0xA5));
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceKey { down: true })));
    assert!(!s.tick_with_actual(now + s.hold + Duration::from_millis(50), 0));
    assert_eq!(s.modifiers, 0);
    assert!(s.held_voice.is_none());
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceKey { down: false })));
    assert!(rx.try_recv().is_err());

    let t2 = now + Duration::from_secs(1);
    assert!(!press_actual(&mut s, 0xA5, true, t2, 0, false));
    assert!(s.pending.is_some());
    assert!(!s.tick_with_actual(t2 + s.hold, 0));
    assert!(s.pending.is_none());
    assert_eq!(s.modifiers, 0);
    assert!(rx.try_recv().is_err());
}

#[test]
fn active_ctrl_alt_f_still_triggers_translator_and_swallows_repeat() {
    let (mut s, rx) = test_state(VoiceHotkey::RightAlt, 400);
    s.translate = Some((3, 70));
    let now = Instant::now();
    let ctrl = physical_bit(0xA2);
    let ctrl_alt = ctrl | physical_bit(0xA5);
    assert!(!press_actual(&mut s, 0xA2, true, now, 0, false));
    assert!(!press_actual(&mut s, 0xA5, true, now, ctrl, false));
    assert!(press_actual(&mut s, 70, true, now, ctrl_alt, false));
    assert!(std::mem::take(&mut s.mask));
    assert!(matches!(rx.try_recv(), Ok(Work::OpenTranslator)));
    assert!(press_actual(
        &mut s,
        70,
        true,
        now + Duration::from_millis(500),
        ctrl_alt,
        false
    ));
    assert!(rx.try_recv().is_err());
    assert!(press_actual(
        &mut s,
        70,
        false,
        now + Duration::from_millis(600),
        ctrl_alt,
        false
    ));
    assert!(s.swallowed.is_empty());
    assert!(!press_actual(&mut s, 0xA5, false, now, ctrl_alt, false));
    assert!(!press_actual(&mut s, 0xA2, false, now, ctrl, false));
    assert_eq!(s.modifiers, 0);
    assert!(!press_actual(&mut s, 70, true, now, 0, false));
    assert!(rx.try_recv().is_err());
}

#[test]
fn next_hold_wait_parks_when_idle_and_wakes_while_holding() {
    let (mut s, _rx) = test_state(VoiceHotkey::RightAlt, 300);
    let t0 = Instant::now();
    assert_eq!(s.next_hold_wait(t0), None);

    s.key(0xA5, true, false, t0);
    assert_eq!(s.next_hold_wait(t0), Some(Duration::from_millis(25)));
    assert_eq!(
        s.next_hold_wait(t0 + Duration::from_millis(290)),
        Some(Duration::from_millis(10))
    );
    assert_eq!(
        s.next_hold_wait(t0 + Duration::from_millis(300)),
        Some(Duration::ZERO)
    );

    assert!(s.tick(t0 + Duration::from_millis(300)));
    assert_eq!(
        s.next_hold_wait(t0 + Duration::from_millis(310)),
        Some(Duration::from_millis(50))
    );

    s.key(0xA5, false, false, t0 + Duration::from_millis(500));
    assert_eq!(s.next_hold_wait(t0 + Duration::from_millis(500)), None);
}

#[test]
fn fresh_voice_hold_survives_immediate_tick_before_async_key_state_updates() {
    let (mut s, rx) = test_state(VoiceHotkey::RightAlt, 300);
    let t0 = Instant::now();
    assert!(!press_actual(&mut s, 0xA5, true, t0, 0, false));
    assert!(!s.tick_with_actual(t0, 0));
    assert!(
        s.pending.is_some(),
        "0ms tick must not drop fresh voice hold"
    );
    assert!(!s.tick_with_actual(t0 + Duration::from_millis(10), 0));
    assert!(
        s.pending.is_some(),
        "tick within reconcile grace must not drop fresh voice hold"
    );
    assert!(s.tick_with_actual(t0 + s.hold, physical_bit(0xA5)));
    assert_eq!(s.held_voice, Some(0xA5));
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceKey { down: true })));

    let (mut s0, rx0) = test_state(VoiceHotkey::RightAlt, 0);
    assert!(!press_actual(&mut s0, 0xA5, true, t0, 0, false));
    assert!(s0.tick_with_actual(t0, 0));
    assert_eq!(s0.held_voice, Some(0xA5));
    assert!(matches!(rx0.try_recv(), Ok(Work::VoiceKey { down: true })));
}

#[test]
fn swallowed_f11_voice_hold_survives_ticks_and_repeats_without_async_key_state() {
    let (mut s, rx) = test_state(VoiceHotkey::Shortcut, 300);
    s.speak = combo("f11".parse().ok());
    let t0 = Instant::now();
    assert!(press_actual(&mut s, 0x7A, true, t0, 0, false));
    assert_eq!(s.held_voice, Some(0x7A));
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceKey { down: true })));

    assert!(!s.tick_with_actual_listening(t0 + Duration::from_millis(50), 0, false));
    assert_eq!(s.held_voice, Some(0x7A));
    assert_eq!(s.swallowed.len(), 1);
    assert!(rx.try_recv().is_err());

    assert!(press_actual(
        &mut s,
        0x7A,
        true,
        t0 + Duration::from_millis(500),
        0,
        true
    ));
    assert!(!s.tick_with_actual_listening(t0 + Duration::from_millis(2600), 0, true));
    assert!(press_actual(
        &mut s,
        0x7A,
        true,
        t0 + Duration::from_millis(3500),
        0,
        true
    ));
    assert_eq!(s.held_voice, Some(0x7A));
    assert!(rx.try_recv().is_err());

    assert_eq!(
        s.next_hold_wait_with_listening(t0 + Duration::from_millis(6000), true),
        Some(Duration::from_millis(50))
    );

    let t_up = t0 + Duration::from_millis(4000);
    assert!(press_actual(&mut s, 0x7A, false, t_up, 0, true));
    assert!(s.swallowed.is_empty());
    assert!(s.held_voice.is_none());
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceKey { down: false })));
    assert_eq!(s.next_hold_wait(t_up), None);

    let t2 = t_up + Duration::from_secs(1);
    assert!(press_actual(&mut s, 0x7A, true, t2, 0, false));
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceKey { down: true })));
    let t_stale = t2 + SWALLOWED_STALE_TIMEOUT;
    assert_eq!(
        s.next_hold_wait_with_listening(t_stale, false),
        Some(Duration::ZERO)
    );
    assert!(!s.tick_with_actual_listening(t_stale, 0, false));
    assert!(s.swallowed.is_empty());
    assert!(s.held_voice.is_none());
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceKey { down: false })));
    assert_eq!(s.next_hold_wait(t_stale), None);
}

#[test]
fn modifier_voice_chord_lost_keyup_recovers_after_modifiers_released() {
    let (mut s, rx) = test_state(VoiceHotkey::Shortcut, 300);
    s.speak = Some((3, 0x56)); // Ctrl + Alt + V
    let t0 = Instant::now();
    let ctrl = physical_bit(0xA2);
    let ctrl_alt = ctrl | physical_bit(0xA5);

    assert!(!press_actual(&mut s, 0xA2, true, t0, 0, false));
    assert!(!press_actual(&mut s, 0xA5, true, t0, ctrl, false));
    assert!(press_actual(&mut s, 0x56, true, t0, ctrl_alt, false));
    assert_eq!(s.held_voice, Some(0x56));
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceKey { down: true })));

    let t_repeat = t0 + Duration::from_millis(400);
    assert!(!press_actual(&mut s, 0xA5, false, t_repeat, ctrl, true));
    assert!(!press_actual(&mut s, 0xA2, false, t_repeat, 0, true));
    assert!(press_actual(
        &mut s,
        0x56,
        true,
        t_repeat + Duration::from_millis(300),
        0,
        true
    ));
    assert_eq!(s.held_voice, Some(0x56));
    assert!(rx.try_recv().is_err());

    let t_fresh =
        t_repeat + Duration::from_millis(300) + SWALLOWED_REPEAT_TIMEOUT + Duration::from_millis(1);
    assert!(!press_actual(&mut s, 0x56, true, t_fresh, 0, true));
    assert!(s.swallowed.is_empty());
    assert!(s.held_voice.is_none());
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceKey { down: false })));
    assert!(rx.try_recv().is_err());

    let t2 = t_fresh + Duration::from_secs(1);
    assert!(!press_actual(&mut s, 0xA2, true, t2, 0, false));
    assert!(!press_actual(&mut s, 0xA5, true, t2, ctrl, false));
    assert!(press_actual(&mut s, 0x56, true, t2, ctrl_alt, false));
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceKey { down: true })));
    assert!(!press_actual(&mut s, 0xA5, false, t2, ctrl, true));
    assert!(!press_actual(&mut s, 0xA2, false, t2, 0, true));
    let t_stale = t2 + SWALLOWED_STALE_TIMEOUT;
    assert_eq!(
        s.next_hold_wait_with_listening(t_stale, true),
        Some(Duration::ZERO)
    );
    assert!(!s.tick_with_actual_listening(t_stale, 0, true));
    assert!(s.swallowed.is_empty());
    assert!(s.held_voice.is_none());
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceKey { down: false })));
}

#[test]
fn wait_until_hold_due_is_not_starved_by_rapid_unrelated_wakes() {
    use std::sync::Arc;
    use std::sync::atomic::AtomicBool;

    assert!(should_wake_hold(None, Some(Duration::from_millis(50))));
    assert!(should_wake_hold(
        Some(Duration::from_millis(500)),
        Some(Duration::from_millis(25))
    ));
    assert!(!should_wake_hold(
        Some(Duration::from_millis(50)),
        Some(Duration::from_millis(50))
    ));
    assert!(!should_wake_hold(Some(Duration::from_millis(50)), None));

    let (mut s, rx) = test_state(VoiceHotkey::Shortcut, 300);
    s.speak = combo("f11".parse().ok());
    let created = Instant::now() - (SWALLOWED_STALE_TIMEOUT - Duration::from_millis(120));
    assert!(press_actual(&mut s, 0x7A, true, created, 0, false));
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceKey { down: true })));

    let shared_state = Arc::new(Mutex::new(Some(s)));
    let wake = Arc::new(Condvar::new());
    let done = Arc::new(AtomicBool::new(false));

    let state_w = Arc::clone(&shared_state);
    let wake_w = Arc::clone(&wake);
    let done_w = Arc::clone(&done);
    let started = Instant::now();
    let handle = std::thread::spawn(move || {
        loop {
            wait_until_hold_due(&state_w, &wake_w, || false);
            let mut guard = state_w.lock().unwrap();
            let s = guard.as_mut().unwrap();
            s.tick_with_actual_listening(Instant::now(), 0, false);
            if s.swallowed.is_empty() {
                break;
            }
        }
        done_w.store(true, Ordering::Release);
    });

    while !done.load(Ordering::Acquire) {
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "wait_until_hold_due starved under rapid 30ms wakes"
        );
        std::thread::sleep(Duration::from_millis(30));
        wake.notify_one();
    }
    handle.join().unwrap();

    let guard = shared_state.lock().unwrap();
    let s = guard.as_ref().unwrap();
    assert!(s.swallowed.is_empty());
    assert!(s.held_voice.is_none());
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceKey { down: false })));

    let (mut overdue, _rx2) = test_state(VoiceHotkey::RightAlt, 300);
    overdue.translate = combo("f12".parse().ok());
    let old = Instant::now() - SWALLOWED_STALE_TIMEOUT - Duration::from_millis(50);
    assert!(press_actual(&mut overdue, 0x7B, true, old, 0, false));
    assert_eq!(
        overdue.next_hold_wait_with_listening(Instant::now(), false),
        Some(Duration::ZERO)
    );
    let overdue_state = Arc::new(Mutex::new(Some(overdue)));
    let overdue_wake = Arc::new(Condvar::new());
    let t0 = Instant::now();
    wait_until_hold_due(&overdue_state, &overdue_wake, || false);
    assert!(t0.elapsed() < Duration::from_millis(40));
}

#[test]
fn releasing_modifier_before_main_key_still_swallows_paired_keyup_then_reconciles_orphan() {
    let (mut s, rx) = test_state(VoiceHotkey::RightAlt, 400);
    s.translate = Some((3, 70)); // Ctrl + Alt + F
    let t0 = Instant::now();
    let ctrl = physical_bit(0xA2);
    let ctrl_alt = ctrl | physical_bit(0xA5);

    assert!(!press_actual(&mut s, 0xA2, true, t0, 0, false));
    assert!(!press_actual(&mut s, 0xA5, true, t0, ctrl, false));
    assert!(press_actual(&mut s, 70, true, t0, ctrl_alt, false));
    assert!(matches!(rx.try_recv(), Ok(Work::OpenTranslator)));

    let t_mod_up = t0 + Duration::from_millis(30);
    assert!(!press_actual(&mut s, 0xA5, false, t_mod_up, ctrl, false));
    assert!(!press_actual(&mut s, 0xA2, false, t_mod_up, 0, false));
    assert!(!s.tick_with_actual(t0 + Duration::from_millis(50), 0));
    assert_eq!(s.swallowed.len(), 1);
    assert!(press_actual(
        &mut s,
        70,
        false,
        t0 + Duration::from_millis(60),
        0,
        false
    ));
    assert!(s.swallowed.is_empty());

    let t2 = t0 + Duration::from_secs(1);
    assert!(!press_actual(&mut s, 0xA2, true, t2, 0, false));
    assert!(!press_actual(&mut s, 0xA5, true, t2, ctrl, false));
    assert!(press_actual(&mut s, 70, true, t2, ctrl_alt, false));
    assert!(matches!(rx.try_recv(), Ok(Work::OpenTranslator)));
    assert!(!press_actual(&mut s, 0xA5, false, t2, ctrl, false));
    assert!(!press_actual(&mut s, 0xA2, false, t2, 0, false));
    let t_expired = t2 + MOD_RELEASE_KEYUP_GRACE;
    assert_eq!(s.next_hold_wait(t_expired), Some(Duration::ZERO));
    assert!(!s.tick_with_actual(t_expired, 0));
    assert!(s.swallowed.is_empty());
}

#[test]
fn long_text_splits_into_64_event_chunks_and_aborts_on_focus_loss() {
    let keys = encode_unicode_inputs(&"中".repeat(70));
    assert_eq!(keys.len(), 140);

    let mut sizes = Vec::new();
    let mut pauses = 0usize;
    let ok = deliver_chunks_with(
        &keys,
        || true,
        |chunk| {
            sizes.push(chunk.len());
            true
        },
        || pauses += 1,
    );
    assert!(ok);
    assert_eq!(sizes, vec![VOICE_SEND_CHUNK, VOICE_SEND_CHUNK, 12]);
    assert_eq!(pauses, 2);

    let mut checks = 0usize;
    let mut sent_before_abort = 0usize;
    let aborted = deliver_chunks_with(
        &keys,
        || {
            checks += 1;
            checks <= 2
        },
        |_| {
            sent_before_abort += 1;
            true
        },
        || {},
    );
    assert!(!aborted);
    assert_eq!(sent_before_abort, 2);
}
