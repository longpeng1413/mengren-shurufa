//! 全局键盘鼠标钩子与语音注入状态机测试。

use super::*;
use std::sync::mpsc::channel;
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
    let (work, rx) = channel();
    let mut s = State {
        work,
        voice: VoiceHotkey::RightAlt,
        hold: Duration::from_millis(400),
        speak: None,
        translate: Some((3, 70)),
        modifiers: 0,
        pending: None,
        held_voice: None,
        swallowed: vec![],
        mask: false,
        double_ctrl: true,
        double_shift: true,
        tap_press: None,
        last_tap: None,
    };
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
    // 说话期间触发键的自动连发吞掉，松开照常放行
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
    let (work, rx) = channel();
    let mut s = State {
        work,
        voice: VoiceHotkey::RightAlt,
        hold: Duration::from_millis(150),
        speak: None,
        translate: None,
        modifiers: 0,
        pending: None,
        held_voice: None,
        swallowed: vec![],
        mask: false,
        double_ctrl: false,
        double_shift: false,
        tap_press: None,
        last_tap: None,
    };
    let now = Instant::now();
    // 按住右 Alt 到阈值开录；随后按 V（Ctrl+Alt+V 呼出剪贴板）——这段不是听写
    s.key(0xa5, true, false, now);
    assert!(s.tick(now + s.hold));
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceKey { down: true })));
    assert!(!s.key(0x56, true, false, now));
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceCancel)));
    s.key(0xa5, false, false, now);
    assert!(rx.try_recv().is_err(), "松开时不该再发一次结束");
    // 开录后再按别的修饰键（右 Alt 后接 Shift）同样作废
    s.key(0xa5, true, false, now);
    assert!(s.tick(now + s.hold));
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceKey { down: true })));
    assert!(!s.key(0xa0, true, false, now));
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceCancel)));
    s.key(0xa0, false, false, now);
    s.key(0xa5, false, false, now);
    assert!(rx.try_recv().is_err());
    // 开录后点鼠标（右 Alt 没松开）同样作废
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
    let (work, rx) = channel();
    let mut s = State {
        work,
        voice: VoiceHotkey::Win,
        hold: Duration::from_millis(400),
        speak: None,
        translate: Some((MOD_WIN | 4, 70)),
        modifiers: 0,
        pending: None,
        held_voice: None,
        swallowed: vec![],
        mask: false,
        double_ctrl: true,
        double_shift: true,
        tap_press: None,
        last_tap: None,
    };
    let now = Instant::now();
    let later = now + s.hold;
    // Win 按住后加 Shift：作废；Win 自动重复不算新按下
    s.key(0x5b, true, false, now);
    s.key(0x5b, true, false, now);
    assert!(s.pending.is_some());
    s.key(0xa0, true, false, now);
    assert!(!s.tick(later));
    s.key(0xa0, false, false, now);
    s.key(0x5b, false, false, now);
    // 按住时点鼠标：作废
    s.key(0x5b, true, false, now);
    s.mouse();
    assert!(!s.tick(later));
    // Win + Shift + F 命中翻译组合：吞掉主键，并要求补发遮罩键
    s.key(0xa0, true, false, now);
    assert!(s.key(70, true, false, now));
    assert!(std::mem::take(&mut s.mask));
    assert!(s.key(70, false, false, now));
    assert!(matches!(rx.try_recv(), Ok(Work::OpenTranslator)));
    assert!(rx.try_recv().is_err());
}

#[test]
fn double_tap_right_ctrl_opens_the_translator() {
    let (work, rx) = channel();
    let mut s = State {
        work,
        voice: VoiceHotkey::RightAlt,
        hold: Duration::from_millis(400),
        speak: None,
        translate: None,
        modifiers: 0,
        pending: None,
        held_voice: None,
        swallowed: vec![],
        mask: false,
        double_ctrl: true,
        double_shift: true,
        tap_press: None,
        last_tap: None,
    };
    let t0 = Instant::now();
    let at = |ms: u64| t0 + Duration::from_millis(ms);
    let tap = |s: &mut State, down: u64, up: u64| {
        assert!(
            !s.key(VK_RCONTROL, true, false, at(down)),
            "right Ctrl is never swallowed"
        );
        assert!(!s.key(VK_RCONTROL, false, false, at(up)));
    };
    // 两下快速轻点：打开
    tap(&mut s, 0, 80);
    tap(&mut s, 200, 260);
    assert!(matches!(rx.try_recv(), Ok(Work::OpenTranslator)));
    // 第三下不连着算
    tap(&mut s, 330, 380);
    assert!(rx.try_recv().is_err());
    // 间隔太长：不算
    tap(&mut s, 2_000, 2_050);
    tap(&mut s, 2_600, 2_650);
    assert!(rx.try_recv().is_err());
    // 按太久（Ctrl+滚轮之类）：不算
    tap(&mut s, 4_000, 4_500);
    tap(&mut s, 4_600, 4_650);
    assert!(rx.try_recv().is_err());
    // 中间按了别的键（Ctrl+C 后再按 Ctrl）：不算
    tap(&mut s, 6_000, 6_050);
    s.key(0x43, true, false, at(6_100));
    s.key(0x43, false, false, at(6_120));
    tap(&mut s, 6_200, 6_250);
    assert!(rx.try_recv().is_err());
    // 中间点了鼠标：不算
    tap(&mut s, 8_000, 8_050);
    s.mouse();
    tap(&mut s, 8_200, 8_250);
    assert!(rx.try_recv().is_err());
    // 按着别的修饰键时的右 Ctrl：不算
    s.key(0xA0, true, false, at(10_000));
    tap(&mut s, 10_010, 10_050);
    tap(&mut s, 10_100, 10_150);
    s.key(0xA0, false, false, at(10_200));
    assert!(rx.try_recv().is_err());
    // 关掉开关：不算
    s.double_ctrl = false;
    tap(&mut s, 12_000, 12_050);
    tap(&mut s, 12_200, 12_250);
    assert!(rx.try_recv().is_err());
    // 右 Shift 双击：原地翻译；右 Ctrl 接右 Shift 不算双击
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
    let (work, rx) = channel();
    let mut s = State {
        work,
        voice: VoiceHotkey::Shortcut,
        hold: Duration::from_millis(400),
        speak: combo("f11".parse().ok()),
        translate: combo("f12".parse().ok()),
        modifiers: 0,
        pending: None,
        held_voice: None,
        swallowed: vec![],
        mask: false,
        double_ctrl: false,
        double_shift: false,
        tap_press: None,
        last_tap: None,
    };
    let now = Instant::now();
    // 裸 F12 打开翻译并吞掉按下与抬起，不补发修饰遮罩键
    assert!(s.key(0x7B, true, false, now));
    assert!(!s.mask);
    assert!(s.key(0x7B, false, false, now));
    assert!(matches!(rx.try_recv(), Ok(Work::OpenTranslator)));
    // 按住 Ctrl 再按 F12 不命中裸 F12
    assert!(!s.key(0xA2, true, false, now));
    assert!(!s.key(0x7B, true, false, now));
    assert!(!s.key(0x7B, false, false, now));
    assert!(!s.key(0xA2, false, false, now));
    assert!(rx.try_recv().is_err());
    // 裸 F11 按下开始语音、连发吞掉不重复发、抬起结束语音
    assert!(s.key(0x7A, true, false, now));
    assert!(s.key(0x7A, true, false, now));
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceKey { down: true })));
    assert!(rx.try_recv().is_err());
    assert!(s.key(0x7A, false, false, now));
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceKey { down: false })));
}

#[test]
fn lost_ctrl_alt_keyup_does_not_swallow_plain_f_into_translator() {
    let (work, rx) = channel();
    let mut s = State {
        work,
        voice: VoiceHotkey::RightAlt,
        hold: Duration::from_millis(400),
        speak: None,
        translate: Some((3, 70)),
        modifiers: 0,
        pending: None,
        held_voice: None,
        swallowed: vec![],
        mask: false,
        double_ctrl: false,
        double_shift: false,
        tap_press: None,
        last_tap: None,
    };
    let now = Instant::now();
    assert!(!s.key_with_actual(0xA2, true, false, now, 0, false));
    assert!(!s.key_with_actual(0xA5, true, false, now, physical_bit(0xA2), false));
    assert_eq!(s.modifiers, physical_bit(0xA2) | physical_bit(0xA5));
    assert!(!s.key_with_actual(70, true, false, now, 0, false));
    assert_eq!(s.modifiers, 0);
    assert!(s.swallowed.is_empty());
    assert!(rx.try_recv().is_err());
    assert!(!s.key_with_actual(70, false, false, now, 0, true));
    assert!(rx.try_recv().is_err());
}

#[test]
fn lost_swallowed_keyup_does_not_block_next_fresh_f_press() {
    let (work, rx) = channel();
    let mut s = State {
        work,
        voice: VoiceHotkey::RightAlt,
        hold: Duration::from_millis(400),
        speak: None,
        translate: Some((3, 70)),
        modifiers: 0,
        pending: None,
        held_voice: None,
        swallowed: vec![],
        mask: false,
        double_ctrl: false,
        double_shift: false,
        tap_press: None,
        last_tap: None,
    };
    let now = Instant::now();
    let ctrl_alt = physical_bit(0xA2) | physical_bit(0xA5);
    assert!(!s.key_with_actual(0xA2, true, false, now, 0, false));
    assert!(!s.key_with_actual(0xA5, true, false, now, physical_bit(0xA2), false));
    assert!(s.key_with_actual(70, true, false, now, ctrl_alt, false));
    assert!(matches!(rx.try_recv(), Ok(Work::OpenTranslator)));
    assert_eq!(s.swallowed, vec![70]);
    assert!(!s.key_with_actual(70, true, false, now, 0, false));
    assert!(s.swallowed.is_empty());
    assert_eq!(s.modifiers, 0);
    assert!(rx.try_recv().is_err());
    assert!(!s.key_with_actual(70, false, false, now, 0, true));
    assert!(rx.try_recv().is_err());
}

#[test]
fn lost_voice_hold_keyup_releases_stuck_recording_on_tick() {
    let (work, rx) = channel();
    let mut s = State {
        work,
        voice: VoiceHotkey::RightAlt,
        hold: Duration::from_millis(200),
        speak: None,
        translate: None,
        modifiers: 0,
        pending: None,
        held_voice: None,
        swallowed: vec![],
        mask: false,
        double_ctrl: false,
        double_shift: false,
        tap_press: None,
        last_tap: None,
    };
    let now = Instant::now();
    let ralt = physical_bit(0xA5);
    assert!(!s.key_with_actual(0xA5, true, false, now, 0, false));
    assert!(s.tick_with_actual(now + s.hold, ralt));
    assert_eq!(s.held_voice, Some(0xA5));
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceKey { down: true })));
    assert!(!s.tick_with_actual(now + s.hold + Duration::from_millis(50), 0));
    assert_eq!(s.modifiers, 0);
    assert!(s.held_voice.is_none());
    assert!(matches!(rx.try_recv(), Ok(Work::VoiceKey { down: false })));
    assert!(rx.try_recv().is_err());

    let t2 = now + Duration::from_secs(1);
    assert!(!s.key_with_actual(0xA5, true, false, t2, 0, false));
    assert!(s.pending.is_some());
    assert!(!s.tick_with_actual(t2 + s.hold, 0));
    assert!(s.pending.is_none());
    assert_eq!(s.modifiers, 0);
    assert!(rx.try_recv().is_err());
}

#[test]
fn active_ctrl_alt_f_still_triggers_translator_and_swallows_repeat() {
    let (work, rx) = channel();
    let mut s = State {
        work,
        voice: VoiceHotkey::RightAlt,
        hold: Duration::from_millis(400),
        speak: None,
        translate: Some((3, 70)),
        modifiers: 0,
        pending: None,
        held_voice: None,
        swallowed: vec![],
        mask: false,
        double_ctrl: false,
        double_shift: false,
        tap_press: None,
        last_tap: None,
    };
    let now = Instant::now();
    let ctrl = physical_bit(0xA2);
    let ctrl_alt = ctrl | physical_bit(0xA5);
    assert!(!s.key_with_actual(0xA2, true, false, now, 0, false));
    assert!(!s.key_with_actual(0xA5, true, false, now, ctrl, false));
    assert!(s.key_with_actual(70, true, false, now, ctrl_alt, false));
    assert!(std::mem::take(&mut s.mask));
    assert!(matches!(rx.try_recv(), Ok(Work::OpenTranslator)));
    assert!(s.key_with_actual(70, true, false, now, ctrl_alt, true));
    assert!(rx.try_recv().is_err());
    assert!(s.key_with_actual(70, false, false, now, ctrl_alt, true));
    assert!(s.swallowed.is_empty());
    assert!(!s.key_with_actual(0xA5, false, false, now, ctrl_alt, true));
    assert!(!s.key_with_actual(0xA2, false, false, now, ctrl, true));
    assert_eq!(s.modifiers, 0);
    assert!(!s.key_with_actual(70, true, false, now, 0, false));
    assert!(rx.try_recv().is_err());
}
