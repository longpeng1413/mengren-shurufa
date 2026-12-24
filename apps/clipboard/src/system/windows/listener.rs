//! 消息窗口线程：`AddClipboardFormatListener` 收复制，`RegisterHotKey` 收呼出快捷键，读好内容后送给面板；
//! 定时看配置文件变了没有，快捷键换了就重新注册。

use std::cell::RefCell;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicIsize, AtomicU32, AtomicU64, Ordering};
use std::sync::mpsc::Sender;
use std::time::{Duration, Instant, SystemTime};

use bamboo_slip::Waker;
use qingjian_clipboard::{ClipSettings, Hotkey, WorkArea};
use qingjian_platform::global_hotkey::{CLIPBOARD_LISTENER_CLASS, WM_APP_SUSPEND_HOTKEYS};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint,
};
use windows::Win32::System::DataExchange::{AddClipboardFormatListener, COPYDATASTRUCT};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_NOREPEAT, RegisterHotKey, UnregisterHotKey,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GW_HWNDNEXT, GWL_EXSTYLE, GetCursorPos,
    GetForegroundWindow, GetMessageW, GetTopWindow, GetWindow, GetWindowLongPtrW,
    GetWindowThreadProcessId, HWND_MESSAGE, IsWindowVisible, KillTimer, MSG, RegisterClassW,
    RegisterWindowMessageW, SetTimer, TranslateMessage, WINDOW_EX_STYLE, WINDOW_STYLE,
    WM_CLIPBOARDUPDATE, WM_COPYDATA, WM_HOTKEY, WM_LBUTTONUP, WM_RBUTTONUP, WM_SETTINGCHANGE,
    WM_TIMER, WNDCLASSW, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{PCWSTR, w};

use super::clipboard::{read_capture, set_owner};
use super::hotkey::{
    self, HookGuard, HookSlot, SUSPEND_TIMEOUT, SuspendAction, SuspendState, WM_APP_HOOK_HOTKEY,
};
use super::tray::{self, Choice};
use crate::system::Signal;

/// 窗口过程拿不到闭包，发送端放这里；进程里只有一个监听线程。
static OUTBOX: OnceLock<(Sender<Signal>, Waker)> = OnceLock::new();

const HOTKEY_ID: i32 = 1;

const PRIVATE_HOTKEY_ID: i32 = 2;

const SEND_HOTKEY_ID: i32 = 3;

const VOICE_CAST_MAGIC: usize = 0x514A_5643;

const WATCH_TIMER: usize = 1;

const SUSPEND_TIMER: usize = 2;

/// 注册剪贴板监听与热键的隐藏消息窗口。
static LISTENER_WINDOW: AtomicIsize = AtomicIsize::new(0);

/// 托盘图标挂的窗口。
static TRAY_WINDOW: AtomicIsize = AtomicIsize::new(0);

/// 资源管理器重启时广播的消息，托盘图标要重新加。
static TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);

/// 多久看一次配置文件。
const WATCH_INTERVAL: Duration = Duration::from_secs(1);

const RECONNECT_DEBOUNCE_MS: u64 = 2000;

static MONOTONIC_ORIGIN: OnceLock<Instant> = OnceLock::new();
static LAST_RECONNECT_MS: AtomicU64 = AtomicU64::new(0);

/// 配置文件与它现在的样子。
pub struct Watch {
    /// `None` 时不看（命令行指定了数据、没有配置文件这类），一直用 `settings`。
    pub path: Option<PathBuf>,

    pub settings: ClipSettings,

    /// 由输入法 Server 拉起的：配置里关掉剪贴板就退出。
    pub managed: bool,
}

thread_local! {
    /// 窗口过程拿不到参数，监听线程自己的状态放这里。
    static WATCH: RefCell<Option<(Watch, Option<SystemTime>)>> = const { RefCell::new(None) };

    /// 当前已通过 `RegisterHotKey` 注册的槽位 ID，重配与退出时精确注销。
    static REGISTERED_HOTKEYS: RefCell<Vec<i32>> = const { RefCell::new(Vec::new()) };

    /// 设置页录制快捷键期间临时暂停全局热键的状态。
    static SUSPEND_STATE: RefCell<SuspendState> = const { RefCell::new(SuspendState::new()) };
}

pub fn spawn_listener(watch: Watch, sender: Sender<Signal>, waker: Waker) {
    if OUTBOX.set((sender, waker)).is_err() {
        return;
    }
    let spawned = std::thread::Builder::new()
        .name("clipboard-listener".to_owned())
        .spawn(move || {
            if let Err(error) = run(watch) {
                tracing::error!(%error, "clipboard listener failed");
                eprintln!("clipboard listener failed: {error}");
                std::process::exit(1);
            }
        });
    if let Err(error) = spawned {
        tracing::error!(%error, "cannot start clipboard listener");
    }
}

fn modified(path: Option<&PathBuf>) -> Option<SystemTime> {
    std::fs::metadata(path?)
        .and_then(|meta| meta.modified())
        .ok()
}

fn to_platform_key(key: qingjian_clipboard::HotkeyKey) -> qingjian_platform::HotkeyKey {
    match key {
        qingjian_clipboard::HotkeyKey::Char(ch) => qingjian_platform::HotkeyKey::Char(ch),
        qingjian_clipboard::HotkeyKey::Function(number) => {
            qingjian_platform::HotkeyKey::Function(number)
        }
    }
}

fn binding(hotkey: Hotkey) -> Option<(HOT_KEY_MODIFIERS, u32)> {
    qingjian_platform::global_hotkey::binding(
        to_platform_key(hotkey.key),
        hotkey.control,
        hotkey.shift,
        hotkey.alt,
        hotkey.win,
    )
}

fn equivalent(first: Hotkey, second: Hotkey) -> bool {
    binding(first).is_some_and(|first| Some(first) == binding(second))
}

fn virtual_key(hotkey: Hotkey) -> u32 {
    binding(hotkey).map_or(0, |(_, key)| key)
}

fn register_id(window: HWND, hotkey: Hotkey, id: i32, hook_slots: &mut Vec<HookSlot>) {
    let Some((modifiers, key)) = binding(hotkey) else {
        notice("private.hotkey_taken");
        return;
    };
    if qingjian_platform::global_hotkey::is_system_reserved_bare_f12(modifiers, key) {
        hook_slots.push(HookSlot {
            id,
            modifiers: modifiers.0,
            vk: key,
        });
        return;
    }
    match unsafe { RegisterHotKey(Some(window), id, modifiers | MOD_NOREPEAT, key) } {
        Ok(()) => REGISTERED_HOTKEYS.with_borrow_mut(|ids| ids.push(id)),
        Err(error) => {
            tracing::warn!(%error, ?hotkey, "clipboard hotkey is taken");
            notice("private.hotkey_taken");
        }
    }
}

fn unregister_native_hotkeys(window: HWND) {
    let ids = REGISTERED_HOTKEYS.with_borrow_mut(std::mem::take);
    for id in ids {
        if let Err(error) = unsafe { UnregisterHotKey(Some(window), id) } {
            tracing::debug!(%error, id, "unregister clipboard hotkey failed");
        }
    }
}

fn register_all(window: HWND, settings: &ClipSettings) {
    unregister_native_hotkeys(window);
    let mut hook_slots = Vec::new();
    register_id(window, settings.hotkey, HOTKEY_ID, &mut hook_slots);
    if !equivalent(settings.private_hotkey, settings.hotkey) {
        register_id(
            window,
            settings.private_hotkey,
            PRIVATE_HOTKEY_ID,
            &mut hook_slots,
        );
    }
    if settings.sync_enabled
        && settings.private_send_mode != "off"
        && !equivalent(settings.private_send_hotkey, settings.hotkey)
        && !equivalent(settings.private_send_hotkey, settings.private_hotkey)
    {
        register_id(
            window,
            settings.private_send_hotkey,
            SEND_HOTKEY_ID,
            &mut hook_slots,
        );
    } else if settings.sync_enabled && settings.private_send_mode != "off" {
        notice("private.hotkey_taken");
    }
    if !hotkey::sync(window, &hook_slots) {
        notice("private.hotkey_taken");
    }
}

fn listener_window(fallback: HWND) -> HWND {
    let raw = LISTENER_WINDOW.load(Ordering::Relaxed);
    if raw != 0 {
        HWND(raw as *mut _)
    } else {
        fallback
    }
}

fn apply_suspend_action(window: HWND, action: SuspendAction, reason: &'static str) {
    let target = listener_window(window);
    match action {
        SuspendAction::SuspendAndArmTimer => {
            unregister_native_hotkeys(target);
            hotkey::uninstall();
            unsafe {
                SetTimer(
                    Some(target),
                    SUSPEND_TIMER,
                    SUSPEND_TIMEOUT.as_millis() as u32,
                    None,
                );
            }
            tracing::info!(reason, "clipboard global hotkeys suspended");
        }
        SuspendAction::ResumeAndClearTimer => {
            if let Err(error) = unsafe { KillTimer(Some(target), SUSPEND_TIMER) } {
                tracing::debug!(%error, "kill clipboard hotkey suspend timer skipped");
            }
            let reregistered = check_config(target);
            if !reregistered {
                let current = WATCH
                    .with_borrow(|state| state.as_ref().map(|(watch, _)| watch.settings.clone()));
                if let Some(settings) = current {
                    register_all(target, &settings);
                }
            }
            tracing::info!(reason, "clipboard global hotkeys resumed");
        }
        SuspendAction::Noop => {}
    }
}

fn send_private(manual: bool) {
    let mode = WATCH.with_borrow(|state| {
        state.as_ref().map_or_else(
            || "off".to_owned(),
            |(watch, _)| {
                if watch.settings.sync_enabled && (manual || !watch.settings.paused) {
                    watch.settings.private_send_mode.clone()
                } else {
                    "off".into()
                }
            },
        )
    });
    if mode == "off" {
        if manual {
            notice("private.send_disabled");
        }
        return;
    }
    if manual || mode == "auto" {
        super::private::send_current(!manual);
    }
}

/// 配置文件变了就读：关了退出，快捷键换了重新注册，别的交给面板；返回是否已执行重新注册。
fn check_config(window: HWND) -> bool {
    let changed = WATCH.with_borrow_mut(|state| {
        let (watch, stamp) = state.as_mut()?;
        let now = modified(watch.path.as_ref());
        if now == *stamp {
            return None;
        }
        // 读成功才记下时刻：别的程序正写着时读不了、读到一半，下一秒要再读，不能当成看过了。
        // 写到一半的空文件也一样，按缺省算就成了「没开启」，进程会自己退出
        let text = std::fs::read_to_string(watch.path.as_ref()?).ok()?;
        if text.trim().is_empty() {
            return None;
        }
        let next = ClipSettings::parse(&text)?;
        *stamp = now;
        if watch.managed && !next.enabled {
            quit_now();
        }
        let previous = std::mem::replace(&mut watch.settings, next.clone());
        Some((previous, next.clone()))
    });
    let Some((previous, next)) = changed else {
        return false;
    };
    let hotkeys_changed = previous.hotkey != next.hotkey
        || previous.private_send_mode != next.private_send_mode
        || previous.sync_enabled != next.sync_enabled
        || previous.private_hotkey != next.private_hotkey
        || previous.private_send_hotkey != next.private_send_hotkey;
    let suspended = SUSPEND_STATE.with_borrow(SuspendState::is_suspended);
    let reregistered = hotkeys_changed && !suspended;
    if reregistered {
        register_all(window, &next);
    }
    send(Signal::Settings(next));
    reregistered
}

/// 收掉托盘图标并卸载兜底键盘钩子再退出，不然图标要等鼠标划过才消失。
fn quit_now() -> ! {
    let listener = HWND(LISTENER_WINDOW.load(Ordering::Relaxed) as *mut _);
    if !listener.is_invalid() {
        unregister_native_hotkeys(listener);
    }
    hotkey::uninstall();
    super::private::lock();
    let icon = HWND(TRAY_WINDOW.load(Ordering::Relaxed) as *mut _);
    if !icon.is_invalid() {
        tray::remove(icon);
    }
    std::process::exit(0);
}

/// 从托盘打开面板：点托盘时前台已是任务栏，要粘贴回去的是它下面第一个真正的窗口。
fn window_under_taskbar() -> isize {
    let own = std::process::id();
    let mut current = unsafe { GetTopWindow(None) }.ok();
    while let Some(window) = current {
        let mut process = 0;
        unsafe { GetWindowThreadProcessId(window, Some(&mut process)) };
        let style = unsafe { GetWindowLongPtrW(window, GWL_EXSTYLE) } as u32;
        if process != own
            && unsafe { IsWindowVisible(window) }.as_bool()
            && style & WS_EX_TOOLWINDOW.0 == 0
        {
            return window.0 as isize;
        }
        current = unsafe { GetWindow(window, GW_HWNDNEXT) }.ok();
    }
    0
}

fn open_from_tray() {
    let (area, scale) = cursor_monitor();
    send(Signal::Hotkey {
        target: window_under_taskbar(),
        area,
        scale,
        held_key: None,
    });
}

/// 托盘菜单改配置：写完马上读回来，菜单下次打开就是新状态。
fn write_flag(window: HWND, key: &str, value: bool) {
    let path = WATCH.with_borrow(|state| state.as_ref().and_then(|(watch, _)| watch.path.clone()));
    let Some(path) = path else {
        return;
    };
    match ClipSettings::write_flag(&path, key, value) {
        Ok(()) => {
            check_config(window);
        }
        Err(error) => tracing::warn!(%error, key, "cannot write clipboard setting"),
    }
}

fn settings_program() -> Option<PathBuf> {
    let program = std::env::current_exe()
        .ok()?
        .with_file_name("qingjian-settings.exe");
    program.is_file().then_some(program)
}

fn tray_menu(window: HWND) {
    let (paused, managed) = WATCH.with_borrow(|state| {
        state.as_ref().map_or((false, false), |(watch, _)| {
            (watch.settings.paused, watch.managed)
        })
    });
    let state = tray::MenuState {
        paused,
        has_settings: settings_program().is_some(),
        standalone: !managed,
    };
    match tray::show_menu(window, &state) {
        Some(Choice::Open) => open_from_tray(),
        Some(Choice::PrivateSend) => send_private(true),
        Some(Choice::PrivateInput) => {
            let target = window_under_taskbar();
            super::paste::refocus(target);
            super::private::input_target(target);
        }
        Some(Choice::TogglePause) => write_flag(window, "paused", !paused),
        Some(Choice::OpenSettings) => {
            if let Some(program) = settings_program()
                && let Err(error) = std::process::Command::new(program).spawn()
            {
                tracing::warn!(%error, "cannot open settings");
            }
        }
        Some(Choice::ToggleAutostart) => tray::set_autostart(!tray::autostart_enabled()),
        Some(Choice::Quit) => {
            // 由输入法拉起的：退出就是关掉，不然下次开机又起来，设置里的开关也对不上
            if managed {
                turn_off();
            }
            quit_now();
        }
        None => {}
    }
}

fn turn_off() {
    let path = WATCH.with_borrow(|state| state.as_ref().and_then(|(watch, _)| watch.path.clone()));
    if let Some(path) = path
        && let Err(error) = ClipSettings::write_flag(&path, "enabled", false)
    {
        tracing::warn!(%error, "cannot turn the clipboard off");
    }
}

fn run(watch: Watch) -> windows::core::Result<()> {
    let _hook_guard = HookGuard;
    unsafe {
        let instance = GetModuleHandleW(None)?;
        let class = CLIPBOARD_LISTENER_CLASS;
        let description = WNDCLASSW {
            lpfnWndProc: Some(procedure),
            hInstance: instance.into(),
            lpszClassName: class,
            ..WNDCLASSW::default()
        };
        RegisterClassW(&description);
        let window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            PCWSTR::null(),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(instance.into()),
            None,
        )?;
        LISTENER_WINDOW.store(window.0 as isize, Ordering::Relaxed);
        // 托盘要真窗口：纯消息窗口弹不了菜单。不显示
        let icon_window = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            class,
            PCWSTR::null(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            None,
            None,
            Some(instance.into()),
            None,
        )?;
        TRAY_WINDOW.store(icon_window.0 as isize, Ordering::Relaxed);
        use windows::Win32::System::RemoteDesktop::{
            NOTIFY_FOR_THIS_SESSION, WTSRegisterSessionNotification,
        };
        if WTSRegisterSessionNotification(icon_window, NOTIFY_FOR_THIS_SESSION).is_err() {
            super::private::lock();
            tracing::warn!("Private input disabled: session notifications unavailable");
        } else if super::private::session_unlocked() {
            super::private::unlock();
        } else {
            super::private::lock();
        }
        TASKBAR_CREATED.store(
            RegisterWindowMessageW(w!("TaskbarCreated")),
            Ordering::Relaxed,
        );
        tray::add(icon_window);
        set_owner(window);
        AddClipboardFormatListener(window)?;
        register_all(window, &watch.settings);
        if watch.path.is_some() {
            SetTimer(
                Some(window),
                WATCH_TIMER,
                WATCH_INTERVAL.as_millis() as u32,
                None,
            );
        }
        let stamp = modified(watch.path.as_ref());
        WATCH.set(Some((watch, stamp)));
        let mut message = MSG::default();
        while GetMessageW(&mut message, None, 0, 0).as_bool() {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    Ok(())
}

unsafe extern "system" fn procedure(
    window: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    qingjian_ipc::ffi::guard(LRESULT(0), || {
        if message != 0 && message == TASKBAR_CREATED.load(Ordering::Relaxed) {
            tray::add(window);
            return LRESULT(0);
        }
        match message {
            tray::CALLBACK => {
                match lparam.0 as u32 {
                    WM_LBUTTONUP => open_from_tray(),
                    WM_RBUTTONUP => tray_menu(window),
                    _ => {}
                }
                LRESULT(0)
            }
            WM_COPYDATA => {
                let cds = lparam.0 as *const COPYDATASTRUCT;
                if cds.is_null() || !cds.is_aligned() {
                    return LRESULT(0);
                }
                let cds = unsafe { &*cds };
                if cds.dwData == VOICE_CAST_MAGIC
                    && cds.cbData > 0
                    && cds.cbData <= 16 * 1024
                    && !cds.lpData.is_null()
                {
                    let bytes = unsafe {
                        std::slice::from_raw_parts(cds.lpData.cast::<u8>(), cds.cbData as usize)
                    };
                    if let Ok(text) = std::str::from_utf8(bytes)
                        && !text.trim().is_empty()
                    {
                        send(Signal::VoiceCast(text.to_owned()));
                        return LRESULT(1);
                    }
                }
                LRESULT(0)
            }
            WM_CLIPBOARDUPDATE => {
                use windows::Win32::System::DataExchange::GetClipboardSequenceNumber;
                let sequence = unsafe { GetClipboardSequenceNumber() };
                static LAST_SEQUENCE: AtomicU32 = AtomicU32::new(0);
                if sequence != 0 && LAST_SEQUENCE.swap(sequence, Ordering::Relaxed) == sequence {
                    return LRESULT(0);
                }
                send_private(false);
                let capture = WATCH.with_borrow(|state| {
                    read_capture(
                        |source| {
                            state
                                .as_ref()
                                .is_none_or(|(watch, _)| watch.settings.records(source))
                        },
                        |paths| {
                            if unsafe { GetClipboardSequenceNumber() } == sequence {
                                send(Signal::FileCopy(paths));
                            }
                        },
                    )
                });
                if let Some(capture) = capture
                    && unsafe { GetClipboardSequenceNumber() } == sequence
                {
                    send(Signal::Copied(capture));
                }
                LRESULT(0)
            }
            // 消息窗口收不到广播，这条只有托盘窗口会收到
            WM_SETTINGCHANGE if setting_notification(wparam, lparam) => {
                tray::refresh(window);
                LRESULT(0)
            }
            WM_TIMER => {
                match wparam.0 {
                    WATCH_TIMER => {
                        check_config(window);
                    }
                    SUSPEND_TIMER => {
                        let action = SUSPEND_STATE.with_borrow_mut(SuspendState::on_timeout);
                        apply_suspend_action(window, action, "timeout");
                    }
                    _ => {}
                }
                LRESULT(0)
            }
            WM_APP_SUSPEND_HOTKEYS => {
                let suspend = wparam.0 != 0;
                let action = SUSPEND_STATE.with_borrow_mut(|state| state.on_request(suspend));
                apply_suspend_action(
                    window,
                    action,
                    if suspend {
                        "recording_start"
                    } else {
                        "recording_end"
                    },
                );
                LRESULT(0)
            }
            WM_HOTKEY | WM_APP_HOOK_HOTKEY => {
                handle_hotkey(wparam.0);
                LRESULT(0)
            }
            0x02B1 => {
                hotkey::reset_pressed();
                if apply_wts_session_change(wparam.0, super::private::session_unlocked) {
                    send_reconnect_debounced();
                }
                LRESULT(0)
            }
            0x0218 => {
                if !is_tray_window(window) {
                    return LRESULT(1);
                }
                hotkey::reset_pressed();
                match wparam.0 {
                    4 => super::private::suspend(),
                    7 | 18 => {
                        if !super::private::session_unlocked() {
                            super::private::lock();
                        }
                        super::private::resume();
                        send_reconnect_debounced();
                    }
                    _ => {}
                }
                LRESULT(1)
            }
            0x0011 | 0x0016 => {
                hotkey::reset_pressed();
                super::private::lock();
                LRESULT(1)
            }
            _ => unsafe { DefWindowProcW(window, message, wparam, lparam) },
        }
    })
}

/// 主题变动时重新读系统设置；消息里的字符串地址不可当作可信内存。
fn setting_notification(wparam: WPARAM, lparam: LPARAM) -> bool {
    wparam.0 == 0 && lparam.0 as usize >= 0x10000 && (lparam.0 as *const u16).is_aligned()
}

/// 统一处理原生 `WM_HOTKEY` 与兜底低级钩子 `WM_APP_HOOK_HOTKEY` 的热键分流。
fn handle_hotkey(id: usize) {
    let (shared, panel_vk, private_vk) = WATCH.with_borrow(|state| {
        state.as_ref().map_or((false, None, None), |(watch, _)| {
            let panel = virtual_key(watch.settings.hotkey);
            let private = virtual_key(watch.settings.private_hotkey);
            (
                equivalent(watch.settings.private_hotkey, watch.settings.hotkey),
                (panel != 0).then_some(panel),
                (private != 0).then_some(private),
            )
        })
    });
    if id == SEND_HOTKEY_ID as usize {
        send_private(true);
    } else if id == PRIVATE_HOTKEY_ID as usize {
        super::private::input_current(private_vk);
    } else if !shared || !super::private::input(panel_vk) {
        send(hotkey_signal());
    }
}

fn send(signal: Signal) {
    if let Some((sender, waker)) = OUTBOX.get()
        && sender.send(signal).is_ok()
    {
        waker.wake();
    }
}

fn monotonic_millis() -> u64 {
    let origin = *MONOTONIC_ORIGIN.get_or_init(Instant::now);
    origin.elapsed().as_millis().min(u64::MAX as u128 - 1) as u64 + 1
}

fn should_emit_reconnect(last_ms: &AtomicU64, now_ms: u64) -> bool {
    let mut prev = last_ms.load(Ordering::Relaxed);
    loop {
        if prev != 0 && now_ms.saturating_sub(prev) < RECONNECT_DEBOUNCE_MS {
            return false;
        }
        match last_ms.compare_exchange_weak(prev, now_ms, Ordering::AcqRel, Ordering::Relaxed) {
            Ok(_) => return true,
            Err(actual) => prev = actual,
        }
    }
}

fn send_reconnect_debounced() {
    if should_emit_reconnect(&LAST_RECONNECT_MS, monotonic_millis()) {
        send(Signal::Reconnect);
    }
}

fn is_tray_window(window: HWND) -> bool {
    let tray = TRAY_WINDOW.load(Ordering::Relaxed);
    tray != 0 && window.0 as isize == tray
}

pub(crate) fn notice(key: &'static str) {
    notice_text(crate::i18n::tr(key));
}

pub(crate) fn notice_text(message: &str) {
    let window = HWND(TRAY_WINDOW.load(Ordering::Relaxed) as *mut _);
    if !window.is_invalid() {
        tray::notice(window, message);
    }
}

fn hotkey_signal() -> Signal {
    let target = unsafe { GetForegroundWindow() }.0 as isize;
    let (area, scale) = cursor_monitor();
    let held_key = WATCH.with_borrow(|state| {
        state
            .as_ref()
            .map(|(watch, _)| virtual_key(watch.settings.hotkey))
    });
    Signal::Hotkey {
        target,
        area,
        scale,
        held_key,
    }
}

/// 光标所在显示器的工作区与倍数；取不到时按 1920×1080、100% 兜底。
fn cursor_monitor() -> (WorkArea, f32) {
    let mut area = WorkArea {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    };
    let mut scale = 1.0;
    unsafe {
        let mut cursor = POINT::default();
        let _ = GetCursorPos(&mut cursor);
        let monitor = MonitorFromPoint(cursor, MONITOR_DEFAULTTOPRIMARY);
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..MONITORINFO::default()
        };
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            area = WorkArea {
                left: info.rcWork.left,
                top: info.rcWork.top,
                right: info.rcWork.right,
                bottom: info.rcWork.bottom,
            };
        }
        let (mut dpi_x, mut dpi_y) = (96, 96);
        if GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y).is_ok() {
            scale = dpi_x as f32 / 96.0;
        }
    }
    (area, scale)
}

/// 处理 `WM_WTSSESSION_CHANGE` 会话状态迁移；返回是否已确认解锁并需要触发重连。
fn apply_wts_session_change(event: usize, mut is_session_unlocked: impl FnMut() -> bool) -> bool {
    match event {
        // WTS_CONSOLE_DISCONNECT (2) | WTS_REMOTE_DISCONNECT (4) | WTS_SESSION_LOGOFF (6) | WTS_SESSION_LOCK (7)
        2 | 4 | 6 | 7 => {
            super::private::lock();
            false
        }
        // WTS_CONSOLE_CONNECT (1) | WTS_REMOTE_CONNECT (3) | WTS_SESSION_LOGON (5) | WTS_SESSION_UNLOCK (8)
        1 | 3 | 5 | 8 if is_session_unlocked() => {
            super::private::unlock();
            true
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicU64, Ordering};
    use windows::Win32::Foundation::HWND;

    use super::{
        RECONNECT_DEBOUNCE_MS, TRAY_WINDOW, apply_wts_session_change, is_tray_window,
        should_emit_reconnect,
    };
    use crate::system::windows::private;

    #[test]
    fn wts_remote_and_console_connect_unlock_when_session_is_active() {
        let _guard = private::TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for disconnect_event in [2usize, 4, 6, 7] {
            private::unlock();
            assert!(!private::is_locked());
            assert!(!apply_wts_session_change(disconnect_event, || true));
            assert!(
                private::is_locked(),
                "event {disconnect_event} must lock private input"
            );
        }

        // 会话仍处于锁屏态时，连入事件不得误解锁
        for connect_event in [1usize, 3, 5, 8] {
            private::lock();
            assert!(!apply_wts_session_change(connect_event, || false));
            assert!(
                private::is_locked(),
                "event {connect_event} must keep locked when session is still locked"
            );

            // 会话确认已解锁（例如 RDP / 远控连入或切回物理控制台）时，立即解锁并请求重连
            assert!(apply_wts_session_change(connect_event, || true));
            assert!(
                !private::is_locked(),
                "event {connect_event} must unlock when session is unlocked"
            );
        }
        private::lock();
    }

    #[test]
    fn reconnect_debounce_merges_same_millisecond_and_within_window() {
        let last_ms = AtomicU64::new(0);
        assert!(should_emit_reconnect(&last_ms, 10_000));
        assert!(!should_emit_reconnect(&last_ms, 10_000));
        assert!(!should_emit_reconnect(
            &last_ms,
            10_000 + RECONNECT_DEBOUNCE_MS - 1,
        ));
        assert!(should_emit_reconnect(
            &last_ms,
            10_000 + RECONNECT_DEBOUNCE_MS,
        ));
        assert!(!should_emit_reconnect(
            &last_ms,
            10_000 + RECONNECT_DEBOUNCE_MS + 500,
        ));
    }

    #[test]
    fn power_broadcast_matches_only_tray_window() {
        let _guard = private::TEST_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let prev = TRAY_WINDOW.swap(0x2000, Ordering::SeqCst);
        assert!(is_tray_window(HWND(0x2000 as *mut _)));
        assert!(!is_tray_window(HWND(0x1000 as *mut _)));
        TRAY_WINDOW.store(prev, Ordering::SeqCst);
    }
}
