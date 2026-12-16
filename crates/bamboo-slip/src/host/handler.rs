//! winit 的事件循环回调：开窗、翻译事件、按需重画。

use std::num::NonZeroU32;
use std::sync::Arc;
use std::time::{Duration, Instant};

use softbuffer::{Context, Surface};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::dpi::{PhysicalPosition, PhysicalSize};
use winit::event::StartCause;
use winit::event::{ElementState, Ime, MouseButton, WindowEvent};
use winit::event_loop::{ActiveEventLoop, ControlFlow};
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;
use winit::window::{Icon, Theme, Window, WindowId, WindowLevel};

use super::blit::blit;
use super::clipboard::clipboard_text;
use super::input::{event_key, modifiers, scroll};
use super::{HostError, WindowOptions};
use crate::app::{App, Runner, WindowCommand};
use crate::stage::Painted;
use crate::ui::{Event, KeyCode, KeyPress, Modifiers, TextInput};

const SLIDE_DURATION: Duration = Duration::from_millis(140);

/// 滑入时多久挪一次窗口。
const SLIDE_STEP: Duration = Duration::from_millis(8);

pub(super) struct Handler<A: App> {
    runner: Runner<A>,

    options: WindowOptions,

    /// 最近一次的修饰键，按键事件本身不带。
    modifiers: Modifiers,

    window: Option<Host>,

    /// 输入法开着（焦点在输入框里）时它的位置，与上次告诉系统的比，变了才再告诉。
    ime: Option<(f32, f32, f32, f32)>,

    /// 告诉过系统的输入法开关。
    ime_on: bool,

    /// 面板正在滑入。
    slide: Option<Slide>,

    /// 上一次画好的位图，滑入与表面失效时重贴，见 [`Self::present_again`]。
    last_frame: Option<Painted>,

    /// 表面失效了（改尺寸、换倍数、重新显示）：下一帧没有新内容也要重贴上一帧。
    surface_dirty: bool,

    /// 中途出的错，事件循环退出后交给调用方。
    pub(super) error: Option<HostError>,
}

/// 面板滑入的动画：只挪窗口，位图不用重画。
struct Slide {
    from: (i32, i32),

    to: (i32, i32),

    /// 从第一次空闲算起：显示后拿到焦点的那次重画很慢，从显示就开始算的话一帧都看不到。
    start: Option<Instant>,
}

impl Slide {
    /// 现在该在的位置与动画是否结束；缓出，先快后慢。
    fn position(&mut self, now: Instant) -> ((i32, i32), bool) {
        let start = *self.start.get_or_insert(now);
        let progress = (now - start).as_secs_f32() / SLIDE_DURATION.as_secs_f32();
        if progress >= 1.0 {
            return (self.to, true);
        }
        let eased = 1.0 - (1.0 - progress).powi(3);
        let at = |from: i32, to: i32| from + ((to - from) as f32 * eased) as i32;
        (
            (at(self.from.0, self.to.0), at(self.from.1, self.to.1)),
            false,
        )
    }
}

/// 窗口和它的贴图面；softbuffer 的面要借着窗口，两个都用 `Arc` 持有。
struct Host {
    window: Arc<Window>,

    surface: Surface<Arc<Window>, Arc<Window>>,
}

impl<A: App> Handler<A> {
    pub(super) fn new(runner: Runner<A>, options: WindowOptions) -> Self {
        Self {
            runner,
            options,
            modifiers: Modifiers::default(),
            window: None,
            ime: None,
            ime_on: false,
            slide: None,
            last_frame: None,
            surface_dirty: false,
            error: None,
        }
    }

    /// 表面失效了（改尺寸、换倍数、重新显示），下一帧要把内容重新贴满。
    fn mark_surface_dirty(&mut self) {
        self.surface_dirty = true;
    }

    /// 没有新帧时，表面失效才要重贴最后一帧；取走标志，避免每帧重复贴。
    fn replay_pending(&mut self) -> bool {
        std::mem::take(&mut self.surface_dirty)
    }

    fn open(&mut self, event_loop: &ActiveEventLoop) -> Result<(), HostError> {
        let (width, height) = self.options.size;
        let (min_width, min_height) = self.options.min_size;
        let icon = self.options.icon.as_ref().and_then(|pixmap| {
            // tiny-skia 保存预乘 alpha，窗口接口接收普通 RGBA。
            let rgba = pixmap
                .pixels()
                .iter()
                .flat_map(|pixel| {
                    let pixel = pixel.demultiply();
                    [pixel.red(), pixel.green(), pixel.blue(), pixel.alpha()]
                })
                .collect();
            Icon::from_rgba(rgba, pixmap.width(), pixmap.height()).ok()
        });
        let attributes = Window::default_attributes()
            .with_window_icon(icon)
            .with_title(self.options.title.clone())
            .with_inner_size(LogicalSize::new(width, height))
            .with_min_inner_size(LogicalSize::new(min_width, min_height));
        let attributes = if self.options.panel {
            let attributes = attributes
                .with_visible(false)
                .with_decorations(false)
                .with_window_level(WindowLevel::AlwaysOnTop);
            #[cfg(target_os = "windows")]
            let attributes = {
                use winit::platform::windows::{BackdropType, WindowAttributesExtWindows};
                let attributes = attributes.with_skip_taskbar(true);
                if self.options.acrylic {
                    attributes
                        .with_transparent(true)
                        .with_system_backdrop(BackdropType::TransientWindow)
                } else {
                    attributes
                }
            };
            attributes
        } else {
            attributes
        };
        #[cfg(target_os = "macos")]
        let attributes = {
            use winit::platform::macos::WindowAttributesExtMacOS;
            attributes
                .with_titlebar_transparent(true)
                .with_title_hidden(true)
                .with_fullsize_content_view(true)
        };
        let window = Arc::new(event_loop.create_window(attributes)?);
        let context = Context::new(window.clone())?;
        let surface = Surface::new(&context, window.clone())?;
        self.runner
            .app_mut()
            .set_system_dark(window.theme() == Some(Theme::Dark));
        self.window = Some(Host { window, surface });
        Ok(())
    }

    /// 画下一帧，返回是否还有动画要接着画。
    fn redraw(&mut self) -> Result<bool, HostError> {
        let Some(host) = self.window.as_mut() else {
            return Ok(false);
        };
        let size = host.window.inner_size();
        let (Some(width), Some(height)) =
            (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
        else {
            return Ok(false);
        };
        let scale = host.window.scale_factor() as f32;
        let start = Instant::now();
        let Some(painted) = self
            .runner
            .frame(scale, (width.get(), height.get()), start)?
        else {
            if self.replay_pending() {
                self.present_again()?;
            }
            return Ok(false);
        };
        let painted_at = Instant::now();
        host.surface.resize(width, height)?;
        let mut buffer = host.surface.buffer_mut()?;
        blit(
            &painted.pixmap,
            (painted.content_x, painted.content_y),
            &mut buffer,
            width.get(),
            height.get(),
        );
        buffer.present()?;
        tracing::debug!(
            width = width.get(),
            height = height.get(),
            paint_ms = (painted_at - start).as_secs_f64() * 1000.0,
            blit_ms = painted_at.elapsed().as_secs_f64() * 1000.0,
            "重画"
        );
        let more = painted.next_frame.is_some();
        self.last_frame = Some(painted);
        self.surface_dirty = false;
        Ok(more)
    }

    /// 把上一次画好的位图再贴一遍，不重画。滑入时窗口有一截在屏幕外，贴上去的那截不会留下，
    /// 滑进屏幕后是空的（透出没盖主题色的材质），要挪一步贴一次；一次只要几毫秒。
    fn present_again(&mut self) -> Result<(), HostError> {
        let (Some(host), Some(painted)) = (self.window.as_mut(), self.last_frame.as_ref()) else {
            return Ok(());
        };
        let size = host.window.inner_size();
        let (Some(width), Some(height)) =
            (NonZeroU32::new(size.width), NonZeroU32::new(size.height))
        else {
            return Ok(());
        };
        if painted.content_width != width.get() || painted.content_height != height.get() {
            host.window.request_redraw();
            return Ok(());
        }
        host.surface.resize(width, height)?;
        let mut buffer = host.surface.buffer_mut()?;
        blit(
            &painted.pixmap,
            (painted.content_x, painted.content_y),
            &mut buffer,
            width.get(),
            height.get(),
        );
        buffer.present()?;
        Ok(())
    }

    /// 焦点进出输入框时开关输入法，输入法的候选窗跟着输入框走；秘密输入（API 密钥这类）整段关掉，
    /// 键按原始键走，输入法组字与上报都不发生。
    fn sync_ime(&mut self, window: &Window) {
        let typing = self.runner.interaction().text_target();
        let target = typing.filter(|_| self.runner.interaction().ime_allowed());
        // 开输入法可能阻塞几百毫秒（首次要等文字服务加载）：面板藏起来时也开着，下次呼出不用再开；只有秘密输入才关
        let on = target.is_some() || (self.options.panel && typing.is_none());
        if on != self.ime_on {
            window.set_ime_allowed(on);
            self.ime_on = on;
        }
        if target == self.ime {
            return;
        }
        if let Some((x, y, width, height)) = target {
            window.set_ime_cursor_area(
                PhysicalPosition::new(x as f64, y as f64),
                PhysicalSize::new(width as f64, height as f64),
            );
        }
        self.ime = target;
    }

    /// 执行应用要窗口做的事（面板的摆放与显隐）。
    fn apply_window_commands(&mut self, window: &Window) {
        while let Some(command) = self.runner.take_window_command() {
            match command {
                WindowCommand::Show {
                    x,
                    y,
                    width,
                    height,
                    from,
                } => {
                    let (start_x, start_y) = from.unwrap_or((x, y));
                    window.set_outer_position(PhysicalPosition::new(start_x, start_y));
                    let _ = window.request_inner_size(PhysicalSize::new(width, height));
                    // 显示前先画好，否则会闪一下上次藏起来时的内容；同尺寸也要把表面重贴一遍
                    self.mark_surface_dirty();
                    if let Err(error) = self.redraw() {
                        tracing::warn!(%error, "panel paint failed");
                    }
                    window.set_visible(true);
                    window.focus_window();
                    // 显示前那次绘制发生在隐藏态；可见后的重绘仍要能重贴表面，不能把 surface_dirty 提前清掉。
                    self.mark_surface_dirty();
                    window.request_redraw();
                    self.slide = from.map(|from| Slide {
                        from,
                        to: (x, y),
                        start: None,
                    });
                }
                WindowCommand::Hide => {
                    self.slide = None;
                    self.runner.reset_input();
                    window.set_visible(false);
                }
            }
        }
    }

    /// 交给交互层；之后按要不要退出、重画收尾。
    fn dispatch(&mut self, event_loop: &ActiveEventLoop, window: &Window, input: &Event) {
        let redraw = self.runner.handle(input);
        if self.runner.quit_requested() {
            event_loop.exit();
        } else if redraw {
            window.request_redraw();
        }
        self.apply_window_commands(window);
    }

    fn fail(&mut self, event_loop: &ActiveEventLoop, error: HostError) {
        tracing::error!(%error, "窗口宿主出错，退出");
        self.error = Some(error);
        event_loop.exit();
    }
}

impl<A: App> ApplicationHandler for Handler<A> {
    fn new_events(&mut self, _: &ActiveEventLoop, cause: StartCause) {
        if let StartCause::ResumeTimeReached { .. } = cause
            && let Some(host) = &self.window
        {
            host.window.request_redraw();
        }
    }

    /// 输入框有焦点时等到光标下一次翻转再醒，别的时候干等事件。
    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        if let Some(mut slide) = self.slide.take() {
            let now = Instant::now();
            let ((x, y), done) = slide.position(now);
            self.slide = Some(slide);
            if let Some(host) = &self.window {
                host.window.set_outer_position(PhysicalPosition::new(x, y));
            }
            if let Err(error) = self.present_again() {
                tracing::warn!(%error, "panel present failed");
            }
            if done {
                self.slide = None;
            } else {
                event_loop.set_control_flow(ControlFlow::WaitUntil(now + SLIDE_STEP));
                return;
            }
        }
        event_loop.set_control_flow(match self.runner.next_blink(Instant::now()) {
            Some(at) => ControlFlow::WaitUntil(at),
            None => ControlFlow::Wait,
        });
    }

    fn user_event(&mut self, _: &ActiveEventLoop, (): ()) {
        let rebuild = self.runner.wake();
        if let Some(window) = self.window.as_ref().map(|host| host.window.clone()) {
            if rebuild {
                window.request_redraw();
            }
            self.apply_window_commands(&window);
        }
    }

    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_none()
            && let Err(error) = self.open(event_loop)
        {
            self.fail(event_loop, error);
        }
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _: WindowId, event: WindowEvent) {
        let Some(window) = self.window.as_ref().map(|host| host.window.clone()) else {
            return;
        };
        let input = match event {
            WindowEvent::CloseRequested => {
                event_loop.exit();
                return;
            }
            WindowEvent::Resized(_) | WindowEvent::ScaleFactorChanged { .. } => {
                self.mark_surface_dirty();
                window.request_redraw();
                return;
            }
            WindowEvent::Focused(focused) => {
                self.runner.set_active(focused);
                window.request_redraw();
                self.apply_window_commands(&window);
                return;
            }
            WindowEvent::ThemeChanged(theme) => {
                self.runner.app_mut().set_system_dark(theme == Theme::Dark);
                window.request_redraw();
                return;
            }
            WindowEvent::RedrawRequested => {
                match self.redraw() {
                    // 还有动画在播：按显示器的刷新节奏接着要帧
                    Ok(true) => window.request_redraw(),
                    Ok(false) => {}
                    Err(error) => self.fail(event_loop, error),
                }
                self.sync_ime(&window);
                return;
            }
            WindowEvent::Ime(Ime::Preedit(text, _)) => Event::Text(TextInput::Preedit(text)),
            WindowEvent::Ime(Ime::Commit(text)) => Event::Text(TextInput::Insert(text)),
            WindowEvent::ModifiersChanged(state) => {
                self.modifiers = modifiers(state.state());
                return;
            }
            WindowEvent::CursorMoved { position, .. } => Event::PointerMoved {
                x: position.x as f32,
                y: position.y as f32,
            },
            WindowEvent::CursorLeft { .. } => Event::PointerLeft,
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => match state {
                ElementState::Pressed => Event::PointerDown,
                ElementState::Released => Event::PointerUp,
            },
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Right,
                ..
            } => Event::SecondaryDown,
            WindowEvent::MouseWheel { delta, .. } => {
                let (dx, dy) = scroll(delta, window.scale_factor() as f32);
                Event::Scroll { dx, dy }
            }
            WindowEvent::KeyboardInput { event, .. } if event.state == ElementState::Pressed => {
                let key = event_key(&event.logical_key, &event.key_without_modifiers());
                let typing = self.runner.interaction().text_target().is_some();
                // 粘贴由宿主读剪贴板，当作打了这些字
                if typing
                    && self.modifiers.command
                    && key == Some(KeyCode::Character("v".to_owned()))
                {
                    if let Some(text) = clipboard_text() {
                        self.dispatch(event_loop, &window, &Event::Text(TextInput::Insert(text)));
                    }
                    return;
                }
                if let Some(key) = key {
                    self.dispatch(
                        event_loop,
                        &window,
                        &Event::Key(KeyPress::new(key, self.modifiers)),
                    );
                }
                // 带 ⌘ / Ctrl 的是快捷键，不算打字；回车、退格这类控制字符也不算
                let text = event
                    .text
                    .filter(|_| typing && !self.modifiers.command)
                    .map(|text| text.chars().filter(|c| !c.is_control()).collect::<String>())
                    .filter(|text| !text.is_empty());
                match text {
                    Some(text) => Event::Text(TextInput::Insert(text)),
                    None => return,
                }
            }
            _ => return,
        };
        self.dispatch(event_loop, &window, &input);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use taffy::{Dimension, NodeId, Size, Style};

    use super::{Handler, WindowOptions};
    use crate::app::{App, Runner};
    use crate::error::RenderError;
    use crate::fonts::FontLibrary;
    use crate::scene::Visual;
    use crate::ui::Ui;

    struct Empty;

    impl App for Empty {
        type Message = ();

        fn view(
            &self,
            ui: &mut Ui<()>,
            _scale: f32,
            _size: (u32, u32),
        ) -> Result<NodeId, RenderError> {
            ui.scene().node(
                Style {
                    size: Size {
                        width: Dimension::length(100.0),
                        height: Dimension::length(80.0),
                    },
                    ..Style::default()
                },
                Visual::solid(crate::Color::rgb(255, 255, 255), 0.0),
                &[],
            )
        }

        fn update(&mut self, (): ()) -> bool {
            true
        }
    }

    #[test]
    fn same_size_restore_replays_the_last_frame_instead_of_a_blank_window() {
        let library = FontLibrary::system("en-US").unwrap();
        let mut runner = Runner::new(Empty, library);
        runner.stage().set_animations(false);
        let mut handler = Handler::new(runner, WindowOptions::new("test", (100.0, 80.0)));
        let now = Instant::now();
        let first = handler
            .runner
            .frame(1.0, (100, 80), now)
            .unwrap()
            .expect("first frame");
        handler.last_frame = Some(first);
        // 同尺寸还原或 Show：表面失效，但这一帧没有新内容可画。
        handler.mark_surface_dirty();
        let again = handler.runner.frame(1.0, (100, 80), now).unwrap();
        assert!(again.is_none());
        assert!(
            handler.replay_pending(),
            "a dirty surface must replay the retained frame"
        );
        assert!(!handler.replay_pending());
        assert!(handler.last_frame.is_some());
    }
}
