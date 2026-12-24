//! Server 进程内的 UI 线程：候选窗口、符号面板与悬浮状态条都在这条线程上自绘（普通置顶窗会被商店 / 任务栏搜索
//! 这些高 z-band 宿主盖住，只有本进程配合 uiAccess 签名才能盖过）。
//!
//! HWND 线程亲和：Router 在工人线程上产出内容，经通道 + `PostThreadMessageW` 唤醒交给 UI 线程应用。
//! 线程句柄是 `UiHandle`，命令在 `command`，候选窗口在 `candidates`，符号面板在 `panel`，状态条在 `status`，
//! 分层窗口合成在 `layered`。

mod candidate_editor;
mod candidates;
mod command;
mod layered;
mod monitor;
mod painter;
mod panel;
mod status;
mod taskbar_icon;
mod voice;
mod window_class;

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use windows::Win32::Foundation::{E_FAIL, HINSTANCE, LPARAM, RECT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    ASFW_ANY, AllowSetForegroundWindow, DispatchMessageW, GetMessageW, MSG, PostThreadMessageW,
    TranslateMessage, WM_APP,
};
use windows::core::{Error, Result};

use qingjian_platform::protocol::{Frame, ScreenRect};
use qingjian_render::Mode;

pub use self::candidates::CandidateClicks;
use self::candidates::CandidateWindow;
use self::command::UiCommand;
use self::painter::{Painter, SharedPainter};
pub use self::panel::PanelEvents;
use self::panel::PanelWindow;
use self::status::StatusBar;
use self::voice::VoiceView;
use self::voice::VoiceWindow;
use crate::dispatch::{
    CandidateMenu, CandidateSink, KeyHintView, PanelFrame, RenderSettings, StatusEvent, StatusSink,
    StatusView, TranslatorOpen, VoiceSink,
};

/// 状态条上的操作（点格子 / 拖动结束）回给 Router 的回调，UI 线程上调。
pub type StatusEvents = Box<dyn Fn(StatusEvent) + Send>;

/// UI 线程起来后、进消息循环前跑的一次性初始化（如安装低级键盘钩子，必须在有消息循环的线程上装）。
pub type UiStartHook = Box<dyn FnOnce() + Send>;

/// 唤醒 UI 线程去排空命令队列的线程消息。
const WM_WAKE: u32 = WM_APP;

/// 系统深浅色切换：候选窗收到广播后请 UI 线程把可见窗口重画一遍。
const WM_THEME: u32 = WM_APP + 2;

/// 线程消息在模态循环里可能被系统丢掉，用这个标志在每轮消息循环兜底补做主题刷新。
static THEME_DIRTY: AtomicBool = AtomicBool::new(false);

fn is_wake(msg: &MSG) -> bool {
    msg.hwnd.is_invalid() && msg.message == WM_WAKE
}

fn is_theme(msg: &MSG) -> bool {
    msg.hwnd.is_invalid() && msg.message == WM_THEME
}

fn take_theme_refresh() -> bool {
    THEME_DIRTY.swap(false, Ordering::AcqRel)
}

/// 从 UI 线程的窗口过程请求一次外观刷新。
pub(super) fn request_theme_refresh() {
    THEME_DIRTY.store(true, Ordering::Release);
    let thread = unsafe { GetCurrentThreadId() };
    if let Err(error) = unsafe { PostThreadMessageW(thread, WM_THEME, WPARAM(0), LPARAM(0)) } {
        tracing::warn!(%error, "failed to post theme refresh");
    }
}

/// 外观变了：候选窗、右键菜单、状态条、面板与语音浮窗都换新外观。
fn refresh_theme(
    window: &CandidateWindow,
    panel: Option<&PanelWindow>,
    status: Option<&StatusBar>,
    voice: Option<&VoiceWindow>,
) {
    window.theme_changed();
    if let Some(panel) = panel {
        panel.theme_changed();
    }
    if let Some(status) = status {
        status.theme_changed();
    }
    if let Some(voice) = voice {
        voice.theme_changed();
    }
}

/// UI 线程句柄：发命令 = 投进通道 + 一条 `WM_WAKE`。线程 detached，随进程存活。
#[derive(Clone)]
pub struct UiHandle {
    /// 命令通道的发送端。
    sender: Sender<UiCommand>,

    /// UI 线程 id，`PostThreadMessageW` 用。
    thread_id: u32,
}

impl UiHandle {
    /// 起 UI 线程并等它建好候选窗口。失败返回 `Err`，调用方退化为不画。
    pub fn spawn(
        on_status: StatusEvents,
        on_click: CandidateClicks,
        on_panel: PanelEvents,
        start_hook: UiStartHook,
    ) -> Result<Self> {
        // 用 Option<u32> 而非 Result 回报，免得 windows Error 跨线程。
        let (ready_tx, ready_rx) = mpsc::channel::<Option<u32>>();
        let (command_tx, command_rx) = mpsc::channel::<UiCommand>();
        thread::Builder::new()
            .name("qingjian-candidates".to_owned())
            .spawn(move || {
                run(
                    command_rx, &ready_tx, on_status, on_click, on_panel, start_hook,
                )
            })
            .map_err(|_| Error::from(E_FAIL))?;
        match ready_rx.recv() {
            Ok(Some(thread_id)) => Ok(Self {
                sender: command_tx,
                thread_id,
            }),
            _ => Err(Error::from(E_FAIL)),
        }
    }

    /// 线程已退出（通道断）时静默丢弃。
    fn post(&self, command: UiCommand) {
        if self.sender.send(command).is_ok() {
            let _ = unsafe { PostThreadMessageW(self.thread_id, WM_WAKE, WPARAM(0), LPARAM(0)) };
        }
    }
}

impl CandidateSink for UiHandle {
    fn show(&self, frame: Frame, mode: Mode, rect: ScreenRect, key_hint: Option<KeyHintView>) {
        self.post(UiCommand::Show(Box::new((frame, mode, rect, key_hint))));
    }

    fn hide(&self) {
        self.post(UiCommand::Hide);
    }

    fn show_panel(&self, frame: PanelFrame, rect: Option<ScreenRect>) {
        self.post(UiCommand::PanelShow(Box::new((frame, rect))));
    }

    fn hide_panel(&self) {
        self.post(UiCommand::PanelHide);
    }

    fn configure(&self, settings: RenderSettings) {
        self.post(UiCommand::Configure(settings));
    }

    fn show_menu(&self, menu: CandidateMenu) {
        self.post(UiCommand::Menu(menu));
    }

    fn edit_translation(&self, offset: usize, current: String) {
        self.post(UiCommand::TranslationEditor { offset, current });
    }

    fn close_menu(&self) {
        self.post(UiCommand::MenuClose);
    }
}

impl VoiceSink for UiHandle {
    fn listening(&self, text: &str, level: f32, hint: &str) {
        self.post(UiCommand::VoiceShow(Box::new(VoiceView {
            state: qingjian_platform::windows_text::tr("listen").to_owned(),
            hint: hint.to_owned(),
            text: text.to_owned(),
            level,
            history: Vec::new(),
        })));
    }

    fn recognizing(&self, text: &str, hint: &str) {
        self.post(UiCommand::VoiceShow(Box::new(VoiceView {
            state: qingjian_platform::windows_text::tr("recognize").to_owned(),
            hint: hint.to_owned(),
            text: text.to_owned(),
            level: 0.0,
            history: Vec::new(),
        })));
    }

    fn error(&self, message: &str) {
        self.post(UiCommand::VoiceShow(Box::new(VoiceView {
            state: qingjian_platform::windows_text::tr("error").to_owned(),
            hint: String::new(),
            text: message.to_owned(),
            level: 0.0,
            history: Vec::new(),
        })));
    }

    fn hide(&self) {
        self.post(UiCommand::VoiceHide);
    }
}

impl StatusSink for UiHandle {
    fn open_translator(&self, open: TranslatorOpen) {
        match open {
            TranslatorOpen::Text(text) => launch_translator_with(text),
            TranslatorOpen::Plain => launch_sibling("qingjian-translator.exe"),
            // 辅助接口与模拟复制会等应用回话、等用户松开修饰键，放后台线程，不卡 UI 与工人循环
            TranslatorOpen::Probe => {
                let spawned = std::thread::Builder::new()
                    .name("qingjian-translator-probe".to_owned())
                    .spawn(move || {
                        let text = (!crate::selection::translator_in_front())
                            .then(crate::selection::read)
                            .flatten();
                        match text {
                            Some(text) => launch_translator_with(text),
                            None => launch_sibling("qingjian-translator.exe"),
                        }
                    });
                if spawned.is_err() {
                    launch_sibling("qingjian-translator.exe");
                }
            }
        }
    }
    fn show_status(&self, view: StatusView) {
        self.post(UiCommand::StatusShow(Box::new(view)));
    }

    fn hide_status(&self) {
        self.post(UiCommand::StatusHide);
    }

    fn open_settings(&self) {
        open_settings();
    }

    fn open_download(&self) {
        let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
        spawn_detached("qingjian-open-download", || {
            let opened = std::process::Command::new("explorer")
                .arg(qingjian_update::DOWNLOAD_URL)
                .spawn();
            if let Err(error) = opened {
                tracing::warn!(%error, "打开下载页失败");
            }
        });
    }
}

fn spawn_detached(name: &str, task: impl FnOnce() + Send + 'static) {
    if let Err(error) = thread::Builder::new().name(name.to_owned()).spawn(task) {
        tracing::warn!(%error, thread = name, "cannot spawn background launcher thread");
    }
}

pub(crate) fn open_settings() {
    launch_sibling("qingjian-settings.exe");
}

fn launch_sibling(name: &str) {
    let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    let name = name.to_owned();
    spawn_detached("qingjian-launch-sibling", move || {
        let exe = std::env::current_exe().map(|exe| exe.with_file_name(&name));
        let spawned = exe.and_then(|exe| std::process::Command::new(exe).spawn());
        if let Err(error) = spawned {
            tracing::warn!(%error, name, "打开程序失败");
        }
    });
}

fn launch_translator_with(text: String) {
    launch_translator(&[], Some(text));
}

pub fn launch_translator(args: &[String], text: Option<String>) {
    use std::io::Write;
    let _ = unsafe { AllowSetForegroundWindow(ASFW_ANY) };
    let args = args.to_vec();
    spawn_detached("qingjian-launch-translator", move || {
        let exe = std::env::current_exe().map(|exe| exe.with_file_name("qingjian-translator.exe"));
        let spawned = exe.and_then(|exe| {
            let mut command = std::process::Command::new(exe);
            command.args(&args);
            if text.is_some() {
                command.arg("--stdin").stdin(std::process::Stdio::piped());
            }
            command.spawn()
        });
        match spawned {
            Ok(mut child) => {
                if let (Some(text), Some(mut stdin)) = (text, child.stdin.take())
                    && let Err(error) = stdin.write_all(text.as_bytes())
                {
                    tracing::warn!(%error, "cannot pass the selection to the translator");
                }
            }
            Err(error) => tracing::warn!(%error, "cannot start the translator"),
        }
    });
}

/// 本进程 exe 的模块句柄（注册窗口类 / 建窗口用）。
pub(super) fn module_handle() -> HINSTANCE {
    let module = unsafe { GetModuleHandleW(None) }.unwrap_or_default();
    HINSTANCE(module.0)
}

/// UI 线程主体：建窗口、报回线程 id、跑消息循环。
fn run(
    commands: Receiver<UiCommand>,
    ready: &Sender<Option<u32>>,
    on_status: StatusEvents,
    on_click: CandidateClicks,
    on_panel: PanelEvents,
    start_hook: UiStartHook,
) {
    // 按物理像素定位，与应用报来的组句屏幕矩形对齐；已设过会失败，忽略。
    let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    let thread_id = unsafe { GetCurrentThreadId() };
    // 低级键盘钩子必须装在带消息循环的线程上；这里循环还没起，但线程消息队列已随建窗口建立。
    start_hook();
    // 装上时随 Configure 命令建。
    let painter: SharedPainter = Rc::new(RefCell::new(None));
    // 先建窗口再报 id：建窗口顺带建起本线程的消息队列，之后 PostThreadMessageW 才有处可投。
    let window = match CandidateWindow::new(painter.clone(), on_click) {
        Ok(window) => window,
        Err(error) => {
            tracing::error!(%error, "建候选窗口失败，Server 将不显示候选框");
            let _ = ready.send(None);
            return;
        }
    };
    let panel = match PanelWindow::new(on_panel, painter.clone()) {
        Ok(panel) => Some(panel),
        Err(error) => {
            tracing::error!(%error, "建符号面板窗口失败，将不显示符号面板");
            None
        }
    };
    let status = match StatusBar::new(on_status, painter.clone()) {
        Ok(status) => Some(status),
        Err(error) => {
            tracing::error!(%error, "建悬浮状态条失败，将不显示状态条");
            None
        }
    };
    let voice = match VoiceWindow::new() {
        Ok(voice) => Some(voice),
        Err(error) => {
            tracing::error!(%error, "建语音面板失败，将不显示语音面板");
            None
        }
    };
    taskbar_icon::sync();
    if ready.send(Some(thread_id)).is_err() {
        return;
    }
    let mut msg = MSG::default();
    loop {
        if take_theme_refresh() {
            refresh_theme(&window, panel.as_ref(), status.as_deref(), voice.as_ref());
        }
        let got = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if got.0 <= 0 {
            if got.0 < 0 {
                tracing::error!(error = %std::io::Error::last_os_error(), "UI message loop failed");
            } else {
                tracing::info!(reason = "wm_quit", "UI message loop stopped");
            }
            break;
        }
        if window.is_animation_timer(&msg) {
            window.animation_frame();
            continue;
        }
        if is_wake(&msg) {
            // 一次唤醒排空整个队列，保住 Hide→Show 的先后。
            while let Ok(command) = commands.try_recv() {
                apply(
                    &window,
                    panel.as_ref(),
                    status.as_deref(),
                    voice.as_ref(),
                    &painter,
                    command,
                );
            }
            continue;
        }
        if is_theme(&msg) {
            if take_theme_refresh() {
                refresh_theme(&window, panel.as_ref(), status.as_deref(), voice.as_ref());
            }
            continue;
        }
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

fn apply(
    window: &CandidateWindow,
    panel: Option<&PanelWindow>,
    status: Option<&StatusBar>,
    voice: Option<&VoiceWindow>,
    painter: &SharedPainter,
    command: UiCommand,
) {
    match command {
        UiCommand::Show(payload) => {
            let (frame, mode, rect, key_hint) = *payload;
            window.set_content(&frame, mode, key_hint);
            window.show(to_win_rect(rect));
        }
        UiCommand::Hide => window.hide(),
        UiCommand::Menu(menu) => window.show_menu(menu),
        UiCommand::TranslationEditor { offset, current } => {
            candidate_editor::open(offset, &current)
        }
        UiCommand::MenuClose => window.close_menu(),
        UiCommand::PanelShow(payload) => {
            let (frame, rect) = *payload;
            if let Some(panel) = panel {
                panel.show(frame, rect.map(to_win_rect));
            }
        }
        UiCommand::PanelHide => {
            if let Some(panel) = panel {
                panel.hide();
            }
        }
        UiCommand::StatusShow(view) => {
            if let Some(status) = status {
                status.update(*view);
            }
        }
        UiCommand::StatusHide => {
            if let Some(status) = status {
                status.hide();
            }
        }
        UiCommand::VoiceShow(view) => {
            if let Some(voice) = voice {
                voice.show(*view);
            }
        }
        UiCommand::VoiceHide => {
            if let Some(voice) = voice {
                voice.hide();
            }
        }
        UiCommand::Configure(settings) => {
            Painter::configure(painter, &settings);
            refresh_theme(window, panel, status, voice);
        }
    }
}

fn to_win_rect(rect: ScreenRect) -> RECT {
    RECT {
        left: rect.left,
        top: rect.top,
        right: rect.right,
        bottom: rect.bottom,
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::c_void;

    use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
    use windows::Win32::UI::WindowsAndMessaging::MSG;

    use super::status::DPI_REDRAW;
    use super::{WM_THEME, WM_WAKE, is_theme, is_wake};

    fn message(hwnd: HWND, message: u32) -> MSG {
        MSG {
            hwnd,
            message,
            wParam: WPARAM(0),
            lParam: LPARAM(0),
            ..MSG::default()
        }
    }

    #[test]
    fn thread_messages_are_distinct_and_never_match_window_messages() {
        assert_ne!(WM_WAKE, WM_THEME);
        assert_ne!(WM_WAKE, DPI_REDRAW);
        assert_ne!(WM_THEME, DPI_REDRAW);

        assert!(is_wake(&message(HWND::default(), WM_WAKE)));
        assert!(is_theme(&message(HWND::default(), WM_THEME)));

        let window = HWND(std::ptr::dangling_mut::<c_void>());
        assert!(!is_wake(&message(window, WM_WAKE)));
        assert!(!is_theme(&message(window, WM_THEME)));
    }
}
