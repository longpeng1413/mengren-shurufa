//! 低级键盘钩子状态机、热路径按需修饰键查询、锁屏复位与独立专责线程启停单元测试。

use windows::Win32::UI::Input::KeyboardAndMouse::{MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN};

use super::hook::{Controller, Decision, HookSlot, HookState, KeyPhase, start_worker, stop_worker};

const VK_F12: u32 = 0x7B;
const VK_A: u32 = 0x41;

#[test]
fn bare_f12_fires_once_suppresses_repeat_and_blocks_modified_chords() {
    let mut state = HookState::new();
    state.reconfigure(&[HookSlot {
        id: 3,
        modifiers: 0,
        vk: VK_F12,
    }]);

    // 带任意修饰键（如 Ctrl+F12）不触发裸 F12，按下与抬起均原样放行
    for mods in [MOD_CONTROL.0, MOD_ALT.0, MOD_SHIFT.0, MOD_WIN.0] {
        assert_eq!(
            state.handle_lazy(VK_F12, KeyPhase::Down, false, || mods),
            Decision::Pass
        );
        assert_eq!(
            state.handle_lazy(VK_F12, KeyPhase::Up, false, || mods),
            Decision::Pass
        );
    }

    // 注入键一律放行防死循环
    assert_eq!(
        state.handle_lazy(VK_F12, KeyPhase::Down, true, || 0),
        Decision::Pass
    );

    // 裸 F12 首次按下触发并吞键；长按连发吞键但不重复触发
    assert_eq!(
        state.handle_lazy(VK_F12, KeyPhase::Down, false, || 0),
        Decision::FireAndSwallow(3)
    );
    assert_eq!(
        state.handle_lazy(VK_F12, KeyPhase::Down, false, || 0),
        Decision::SwallowOnly
    );
    // 即使抬起时额外按着修饰键，也必须清零 pressed 并吞掉成对 KeyUp
    assert_eq!(
        state.handle_lazy(VK_F12, KeyPhase::Up, false, || MOD_CONTROL.0),
        Decision::SwallowOnly
    );
    // 抬起后再次按下可重新触发
    assert_eq!(
        state.handle_lazy(VK_F12, KeyPhase::Down, false, || 0),
        Decision::FireAndSwallow(3)
    );
    assert_eq!(
        state.handle_lazy(VK_F12, KeyPhase::Up, false, || 0),
        Decision::SwallowOnly
    );
    // 未处于按下态的孤立 KeyUp 放行
    assert_eq!(
        state.handle_lazy(VK_F12, KeyPhase::Up, false, || 0),
        Decision::Pass
    );
}

#[test]
fn hot_path_skips_modifier_probe_for_non_target_keys_repeats_and_key_up() {
    let mut state = HookState::new();
    state.reconfigure(&[HookSlot {
        id: 2,
        modifiers: 0,
        vk: VK_F12,
    }]);
    let mut probes = 0u32;

    // 普通打字键与注入键绝不触发修饰键 FFI 查询
    assert_eq!(
        state.handle_lazy(VK_A, KeyPhase::Down, false, || {
            probes += 1;
            0
        }),
        Decision::Pass
    );
    assert_eq!(
        state.handle_lazy(VK_A, KeyPhase::Up, false, || {
            probes += 1;
            0
        }),
        Decision::Pass
    );
    assert_eq!(
        state.handle_lazy(VK_F12, KeyPhase::Down, true, || {
            probes += 1;
            0
        }),
        Decision::Pass
    );
    assert_eq!(probes, 0);

    // 仅首次命中目标 F12 Down 时查询一次修饰键；连发与 KeyUp 均不再查询
    assert_eq!(
        state.handle_lazy(VK_F12, KeyPhase::Down, false, || {
            probes += 1;
            0
        }),
        Decision::FireAndSwallow(2)
    );
    assert_eq!(probes, 1);
    assert_eq!(
        state.handle_lazy(VK_F12, KeyPhase::Down, false, || {
            probes += 1;
            0
        }),
        Decision::SwallowOnly
    );
    assert_eq!(
        state.handle_lazy(VK_F12, KeyPhase::Up, false, || {
            probes += 1;
            0
        }),
        Decision::SwallowOnly
    );
    assert_eq!(probes, 1);
}

#[test]
fn reset_pressed_recovers_after_missed_key_up_across_lock_or_sleep() {
    let mut state = HookState::new();
    state.reconfigure(&[HookSlot {
        id: 1,
        modifiers: 0,
        vk: VK_F12,
    }]);

    // 按下 F12 后系统锁屏/切入 UIPI 窗口漏收 WM_KEYUP
    assert_eq!(
        state.handle_lazy(VK_F12, KeyPhase::Down, false, || 0),
        Decision::FireAndSwallow(1)
    );
    // 锁屏/休眠回调清空 pressed，回到桌面首次按 F12 必须立即触发而不是被误吞
    state.reset_pressed();
    assert_eq!(
        state.handle_lazy(VK_F12, KeyPhase::Down, false, || 0),
        Decision::FireAndSwallow(1)
    );
}

#[test]
fn controller_starts_once_reuses_and_stops_cleanly_when_empty() {
    let mut controller: Controller<u32> = Controller::new();
    let mut started = 0u32;
    let mut stopped = Vec::new();

    controller
        .sync_with(
            true,
            || {
                started += 1;
                Ok::<u32, ()>(started)
            },
            |worker| stopped.push(worker),
        )
        .unwrap();
    assert_eq!(started, 1);
    assert!(controller.has_worker());
    assert!(stopped.is_empty());

    // 热重载仍需钩子时复用既有专用线程
    controller
        .sync_with(
            true,
            || {
                started += 1;
                Ok::<u32, ()>(started)
            },
            |worker| stopped.push(worker),
        )
        .unwrap();
    assert_eq!(started, 1);

    // 槽位清空或暂停时立即停线程并幂等释放
    controller
        .sync_with(false, || Ok::<u32, ()>(99), |worker| stopped.push(worker))
        .unwrap();
    assert_eq!(stopped, vec![1]);
    assert!(!controller.has_worker());
    controller.release_with(|worker| stopped.push(worker));
    assert_eq!(stopped, vec![1]);
}

#[test]
fn dedicated_hook_worker_thread_starts_and_joins_cleanly() {
    let worker = start_worker().expect("dedicated WH_KEYBOARD_LL thread should start");
    stop_worker(worker);
}
