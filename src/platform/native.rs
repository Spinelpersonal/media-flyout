use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    rc::{Rc, Weak},
    sync::{
        Arc, Mutex,
        atomic::{AtomicIsize, Ordering},
    },
    time::{Duration, Instant},
};

use slint::{
    LogicalPosition, LogicalSize, PhysicalPosition, PhysicalSize, PlatformError, Window,
    WindowPosition, WindowSize,
    platform::{
        EventLoopProxy, Platform, PointerEventButton, Renderer, WindowAdapter, WindowEvent,
        software_renderer::{
            PremultipliedRgbaColor, RepaintBufferType, SoftwareRenderer, TargetPixel,
        },
    },
};
use windows::{
    Win32::{
        Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM},
        Graphics::Gdi::*,
        System::LibraryLoader::GetModuleHandleW,
        UI::{
            Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
            Controls::WM_MOUSELEAVE,
            HiDpi::*,
            Input::KeyboardAndMouse::*,
            WindowsAndMessaging::*,
        },
    },
    core::w,
};

use super::capture;
use crate::{
    config::GlassMode,
    ui::glass::{self, Pixel},
};

const PROXY_MESSAGE: u32 = WM_APP + 1;
const QUIT_MESSAGE: u32 = WM_APP + 2;
const REPOSITION_MESSAGE: u32 = WM_APP + 3;
const TIMER: usize = 1;
const VISIBLE_INPUT_TIMER: usize = 2;
const FADE_TIMER: usize = 3;
type Task = Box<dyn FnOnce() + Send>;
type EventHandler = Rc<dyn Fn(NativeEvent)>;

#[derive(Clone, Copy)]
struct Fade {
    started: Instant,
    from: u8,
    to: u8,
}

struct LiquidCache {
    width: u16,
    height: u16,
    radius: u16,
    strength: u16,
    light: bool,
    layers: glass::LiquidLayers,
}

struct GlassState {
    blurred: glass::Blurred,
    margin: f32,
    style: glass::Style,
    liquid: bool,
    light: bool,
}

/// The lyrics panel can grow the window below its collapsed height. Capture
/// this logical maximum once so resizing can reuse the same static snapshot.
const GLASS_MAX_HEIGHT: f32 = 340.0;

#[derive(Clone, Copy)]
pub enum NativeEvent {
    ManualLaunch,
    Toggle,
    Shortcut,
    Escape,
    Show,
    OutsideClick,
    Exit,
    TrayMenu,
    TrayCreated,
    Interaction,
    CancelInteraction,
    Resume,
    SettingsChanged,
    Reload,
}

#[derive(Default)]
struct Shared {
    hwnd: AtomicIsize,
    queue: Mutex<VecDeque<Task>>,
}

impl Shared {
    fn post(&self, message: u32) -> Result<(), slint::EventLoopError> {
        let hwnd = HWND(self.hwnd.load(Ordering::Acquire) as *mut _);
        if hwnd.is_invalid() {
            return Err(slint::EventLoopError::EventLoopTerminated);
        }
        // SAFETY: The handle is published only while the UI window exists. A concurrent
        // shutdown makes PostMessage fail safely; no pointers are transferred in messages.
        unsafe { PostMessageW(Some(hwnd), message, WPARAM(0), LPARAM(0)) }
            .map_err(|_| slint::EventLoopError::EventLoopTerminated)
    }

    fn drain(&self) {
        loop {
            let task = self
                .queue
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .pop_front();
            match task {
                Some(task) => task(),
                None => break,
            }
        }
    }
}

struct Proxy(Arc<Shared>);

impl EventLoopProxy for Proxy {
    fn quit_event_loop(&self) -> Result<(), slint::EventLoopError> {
        self.0.post(QUIT_MESSAGE)
    }
    fn invoke_from_event_loop(&self, event: Task) -> Result<(), slint::EventLoopError> {
        self.0
            .queue
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .push_back(event);
        self.0.post(PROXY_MESSAGE)
    }
}

pub struct BackendState {
    window: RefCell<Option<Rc<NativeWindow>>>,
    notification: RefCell<Weak<NativeWindow>>,
    shared: Arc<Shared>,
}

impl BackendState {
    pub fn window(&self) -> Option<Rc<NativeWindow>> {
        self.window.borrow().clone()
    }

    pub(crate) fn notification(&self) -> Option<Rc<NativeWindow>> {
        self.notification.borrow().upgrade()
    }
}

struct Backend(Rc<BackendState>);

impl Platform for Backend {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        let notification = self.0.window.borrow().is_some();
        if notification && self.0.notification().is_some() {
            return Err("Both flyout windows already exist".into());
        }
        let window = NativeWindow::new(self.0.shared.clone(), notification)
            .map_err(|e| PlatformError::Other(e.to_string()))?;
        if notification {
            *self.0.notification.borrow_mut() = Rc::downgrade(&window);
        } else {
            *self.0.window.borrow_mut() = Some(window.clone());
        }
        Ok(window)
    }

    fn new_event_loop_proxy(&self) -> Option<Box<dyn EventLoopProxy>> {
        Some(Box::new(Proxy(self.0.shared.clone())))
    }

    fn run_event_loop(&self) -> Result<(), PlatformError> {
        let window = self
            .0
            .window
            .borrow()
            .clone()
            .ok_or_else(|| PlatformError::Other("No flyout window".into()))?;
        loop {
            slint::platform::update_timers_and_animations();
            let delay = slint::platform::duration_until_next_timer_update();
            let delay = if window.visible.get() && window.window.has_active_animations() {
                window.request_redraw();
                Some(
                    delay
                        .unwrap_or(Duration::from_millis(16))
                        .min(Duration::from_millis(16)),
                )
            } else {
                delay
            };
            // SAFETY: The message pump and its timer belong to the current UI thread.
            unsafe {
                let _ = KillTimer(Some(window.hwnd.get()), TIMER);
                if let Some(delay) = delay {
                    SetTimer(
                        Some(window.hwnd.get()),
                        TIMER,
                        delay.as_millis().clamp(1, u128::from(u32::MAX)) as u32,
                        None,
                    );
                }
                let mut message = MSG::default();
                let result = GetMessageW(&mut message, None, 0, 0).0;
                if result == -1 {
                    return Err(PlatformError::Other(
                        windows::core::Error::from_thread().to_string(),
                    ));
                }
                if result == 0 {
                    break;
                }
                // Refresh Slint's cached monotonic clock after an arbitrarily long
                // blocking wait, before callbacks create timers from this message.
                slint::platform::update_timers_and_animations();
                if super::welcome::handle_message(&message)
                    || super::settings_dialog::handle_message(&message)
                    || super::history_dialog::handle_message(&message)
                {
                    continue;
                }
                let _ = TranslateMessage(&message);
                DispatchMessageW(&message);
            }
        }
        Ok(())
    }
}

pub fn initialize() -> Result<Rc<BackendState>, Box<dyn std::error::Error>> {
    // SAFETY: Called before creating any HWND on the main thread. Failure is benign
    // if a manifest or host has already selected per-monitor awareness.
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
    let state = Rc::new(BackendState {
        window: RefCell::new(None),
        notification: RefCell::default(),
        shared: Arc::new(Shared::default()),
    });
    slint::platform::set_platform(Box::new(Backend(state.clone())))?;
    Ok(state)
}

/// Native 32-bit BGR pixels let GDI display Slint's retained buffer without a copy.
#[repr(transparent)]
#[derive(Clone, Copy, Default)]
struct Bgra(u32);

impl TargetPixel for Bgra {
    fn from_rgb(red: u8, green: u8, blue: u8) -> Self {
        Self(u32::from_le_bytes([blue, green, red, 0]))
    }
    fn blend(&mut self, color: PremultipliedRgbaColor) {
        let [blue, green, red, _] = self.0.to_le_bytes();
        let inverse = 255 - u32::from(color.alpha);
        let blend = |old: u8, new: u8| {
            (u32::from(new) + (u32::from(old) * inverse + 127) / 255).min(255) as u8
        };
        *self = Self::from_rgb(
            blend(red, color.red),
            blend(green, color.green),
            blend(blue, color.blue),
        );
    }
}

fn compose_ui(ui: &[PremultipliedRgbaColor], layer: &[Pixel], output: &mut [Bgra]) {
    for ((pixel, top), base) in output.iter_mut().zip(ui).zip(layer) {
        let inverse = 255 - u32::from(top.alpha);
        let blend = |old: u8, new: u8| {
            (u32::from(new) + (u32::from(old) * inverse + 127) / 255).min(255) as u8
        };
        *pixel = Bgra::from_rgb(
            blend(base.r, top.red),
            blend(base.g, top.green),
            blend(base.b, top.blue),
        );
    }
}

pub struct NativeWindow {
    notification: bool,
    window: Window,
    renderer: SoftwareRenderer,
    hwnd: Cell<HWND>,
    size: Cell<PhysicalSize>,
    visible: Cell<bool>,
    dirty: Cell<bool>,
    tracking_mouse: Cell<bool>,
    pixels: RefCell<Vec<Bgra>>,
    shared: Arc<Shared>,
    event_handler: RefCell<Option<EventHandler>>,
    mouse_was_down: Cell<bool>,
    escape_was_down: Cell<bool>,
    previous_foreground: Cell<HWND>,
    pointer_down: Cell<bool>,
    taskbar_created: Cell<u32>,
    placement: Cell<(crate::config::Position, crate::config::Monitor, u16)>,
    outside_click: Cell<bool>,
    animation_enabled: Cell<bool>,
    opacity: Cell<u8>,
    fade: Cell<Option<Fade>>,
    glass_layer: RefCell<Option<Vec<Pixel>>>,
    glass_state: RefCell<Option<GlassState>>,
    glass_ui: RefCell<Vec<PremultipliedRgbaColor>>,
    glass_cache: RefCell<Option<LiquidCache>>,
    glass_active: Cell<bool>,
    force_full_redraw: Cell<bool>,
    glass_warned: Cell<bool>,
}

impl NativeWindow {
    fn new(shared: Arc<Shared>, notification: bool) -> windows::core::Result<Rc<Self>> {
        let initial = if notification {
            PhysicalSize::new(328, 78)
        } else {
            PhysicalSize::new(452, 196)
        };
        let native = Rc::new_cyclic(|weak| Self {
            notification,
            window: Window::new(weak.clone()),
            renderer: SoftwareRenderer::new_with_repaint_buffer_type(
                RepaintBufferType::ReusedBuffer,
            ),
            hwnd: Cell::new(HWND::default()),
            size: Cell::new(initial),
            visible: Cell::new(false),
            dirty: Cell::new(true),
            tracking_mouse: Cell::new(false),
            pixels: RefCell::new(Vec::new()),
            shared,
            event_handler: RefCell::new(None),
            mouse_was_down: Cell::new(false),
            escape_was_down: Cell::new(false),
            previous_foreground: Cell::default(),
            pointer_down: Cell::new(false),
            taskbar_created: Cell::new(0),
            placement: Cell::new((
                crate::config::Position::TopCenter,
                crate::config::Monitor::Active,
                20,
            )),
            outside_click: Cell::new(true),
            animation_enabled: Cell::new(true),
            opacity: Cell::new(255),
            fade: Cell::new(None),
            glass_layer: RefCell::default(),
            glass_state: RefCell::default(),
            glass_ui: RefCell::default(),
            glass_cache: RefCell::default(),
            glass_active: Cell::new(false),
            force_full_redraw: Cell::new(false),
            glass_warned: Cell::new(false),
        });
        // SAFETY: The registered procedure is valid for the process lifetime. The
        // stable Rc allocation outlives the HWND, and only its UI thread accesses it.
        unsafe {
            let instance = GetModuleHandleW(None)?;
            let class_name = if notification {
                w!("MediaFlyoutNotification")
            } else {
                w!("MediaFlyoutWindow")
            };
            let class = WNDCLASSW {
                lpfnWndProc: Some(window_proc),
                hInstance: instance.into(),
                hCursor: LoadCursorW(None, IDC_ARROW)?,
                lpszClassName: class_name,
                ..Default::default()
            };
            if RegisterClassW(&class) == 0 {
                let error = windows::core::Error::from_thread();
                if error.code()
                    != windows::core::HRESULT::from_win32(
                        windows::Win32::Foundation::ERROR_CLASS_ALREADY_EXISTS.0,
                    )
                {
                    return Err(error);
                }
            }
            let mut extended_style = WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED;
            if notification {
                extended_style |= WS_EX_TRANSPARENT;
            }
            let hwnd = CreateWindowExW(
                extended_style,
                class_name,
                if notification {
                    w!("Now playing")
                } else {
                    w!("Media Flyout")
                },
                WS_POPUP,
                0,
                0,
                initial.width as i32,
                initial.height as i32,
                None,
                None,
                Some(instance.into()),
                Some(Rc::as_ptr(&native).cast()),
            )?;
            native.hwnd.set(hwnd);
            SetLayeredWindowAttributes(
                hwnd,
                windows::Win32::Foundation::COLORREF(0),
                255,
                LWA_ALPHA,
            )?;
            if !notification {
                native
                    .taskbar_created
                    .set(RegisterWindowMessageW(w!("TaskbarCreated")));
                native.shared.hwnd.store(hwnd.0 as isize, Ordering::Release);
            }
            let scale = GetDpiForWindow(hwnd).max(96) as f32 / 96.0;
            native.dispatch(WindowEvent::ScaleFactorChanged {
                scale_factor: scale,
            });
            native.resize(
                LogicalSize::new(initial.width as f32, initial.height as f32).to_physical(scale),
            );
        }
        Ok(native)
    }

    pub fn handle(&self) -> HWND {
        self.hwnd.get()
    }

    pub fn focus_for_shortcut(&self) -> bool {
        let hwnd = self.handle();
        // SAFETY: Only the shortcut path explicitly activates our UI-thread window.
        unsafe {
            let previous = GetForegroundWindow();
            if !SetForegroundWindow(hwnd).as_bool() {
                return false;
            }
            let _ = SetFocus(Some(hwnd));
            self.previous_foreground.set(previous);
            GetFocus() == hwnd
        }
    }

    pub fn restore_focus(&self) {
        let previous = self.previous_foreground.take();
        // SAFETY: Only return activation if the user hasn't already switched away.
        unsafe {
            if GetForegroundWindow() == self.handle() && IsWindow(Some(previous)).as_bool() {
                let _ = SetForegroundWindow(previous);
            }
        }
    }

    pub fn set_event_handler(&self, handler: impl Fn(NativeEvent) + 'static) {
        *self.event_handler.borrow_mut() = Some(Rc::new(handler));
    }

    pub fn configure(&self, settings: &crate::config::Settings) {
        self.placement
            .set((settings.position, settings.monitor, settings.margin));
        self.outside_click.set(settings.dismiss_on_outside_click);
        let mut animation = windows::core::BOOL::from(true);
        // SAFETY: SPI_GETCLIENTAREAANIMATION writes one initialized BOOL. This
        // respects Windows' animation preference in addition to the app setting.
        unsafe {
            let _ = SystemParametersInfoW(
                SPI_GETCLIENTAREAANIMATION,
                0,
                Some((&mut animation as *mut windows::core::BOOL).cast()),
                SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
            );
        }
        self.animation_enabled
            .set(settings.animations && animation.as_bool());
        if !self.animation_enabled.get() {
            self.finish_transition();
        }
        if self.visible.get() {
            self.position_at_top();
        }
        if !settings.glass.is_on() || high_contrast() {
            self.clear_glass();
        }
    }

    /// Capture, blur, and compose the backdrop for the next show.
    ///
    /// Called while the window is still hidden so the flyout cannot capture
    /// itself. Returns false when the flat surface must be used instead.
    pub fn prepare_glass(&self, mode: GlassMode, tint: [u8; 3]) -> bool {
        if self.notification || !mode.is_on() || high_contrast() {
            self.clear_glass();
            return false;
        }
        self.release_glass_buffers();
        if mode == GlassMode::Frosted {
            *self.glass_cache.borrow_mut() = None;
        }
        let size = self.size.get();
        let scale = self.window.scale_factor();
        let margin = (16.0 * scale).round() as i32;
        let mut rect = RECT::default();
        // SAFETY: rect is an initialized output buffer for this live HWND.
        if unsafe { GetWindowRect(self.hwnd.get(), &mut rect) }.is_err() {
            return self.glass_failed("cannot read the flyout rectangle");
        }
        let width = size.width as usize;
        let height = size.height as usize;
        let capture_width = width.saturating_add(margin as usize * 2);
        let capture_height = ((GLASS_MAX_HEIGHT * scale).round() as usize)
            .max(height)
            .saturating_add(margin as usize * 2);
        let snapshot = match capture::capture(
            rect.left - margin,
            rect.top - margin,
            capture_width,
            capture_height,
        ) {
            Ok(snapshot) => snapshot,
            Err(error) => return self.glass_failed(&error),
        };
        let blurred = glass::blur_snapshot(&snapshot, capture_width, capture_height);
        let light =
            (u32::from(tint[0]) * 299 + u32::from(tint[1]) * 587 + u32::from(tint[2]) * 114) / 1000
                > 128;
        *self.glass_state.borrow_mut() = Some(GlassState {
            blurred,
            margin: margin as f32,
            style: glass::Style {
                tint,
                tint_amount: if light { 0.64 } else { 0.72 },
                chromatic: if mode == GlassMode::Liquid { 0.07 } else { 0.0 },
            },
            liquid: mode == GlassMode::Liquid,
            light,
        });
        let Some(layer) = self.compose_glass_layer(width, height) else {
            return self.glass_failed("cannot compose the glass layer");
        };
        *self.glass_layer.borrow_mut() = Some(layer);
        let mut ui = self.glass_ui.borrow_mut();
        ui.clear();
        ui.resize(
            width * height,
            PremultipliedRgbaColor {
                red: 0,
                green: 0,
                blue: 0,
                alpha: 0,
            },
        );
        drop(ui);
        self.renderer
            .set_repaint_buffer_type(RepaintBufferType::NewBuffer);
        self.glass_active.set(true);
        self.force_full_redraw.set(false);
        self.dirty.set(true);
        true
    }

    /// Rebuild the composited layer from the retained blurred snapshot.
    fn compose_glass_layer(&self, width: usize, height: usize) -> Option<Vec<Pixel>> {
        let state = self.glass_state.borrow();
        let state = state.as_ref()?;
        if state.liquid {
            let scale = self.window.scale_factor();
            let radius = (16.0 * scale).round().max(1.0) as u16;
            let strength = (6.0 * scale).round().max(1.0) as u16;
            let mut cache = self.glass_cache.borrow_mut();
            let stale = cache.as_ref().is_none_or(|cached| {
                cached.width != width as u16
                    || cached.height != height as u16
                    || cached.radius != radius
                    || cached.strength != strength
                    || cached.light != state.light
            });
            if stale {
                *cache = Some(LiquidCache {
                    width: width as u16,
                    height: height as u16,
                    radius,
                    strength,
                    light: state.light,
                    layers: glass::LiquidLayers {
                        displacement: glass::displacement_table(
                            width,
                            height,
                            f32::from(radius),
                            f32::from(strength),
                        ),
                        rim: glass::rim_overlay(width, height, f32::from(radius), state.light),
                    },
                });
            }
            Some(glass::compose(
                &state.blurred,
                width,
                height,
                state.margin,
                state.style,
                cache.as_ref().map(|cached| &cached.layers),
            ))
        } else {
            Some(glass::compose(
                &state.blurred,
                width,
                height,
                state.margin,
                state.style,
                None,
            ))
        }
    }

    pub fn clear_glass(&self) {
        self.release_glass_buffers();
        *self.glass_cache.borrow_mut() = None;
    }

    pub fn glass_active(&self) -> bool {
        self.glass_active.get()
    }

    fn glass_failed(&self, error: &str) -> bool {
        if !self.glass_warned.replace(true) {
            eprintln!("Media Flyout: glass background unavailable: {error}");
        }
        self.release_glass_buffers();
        false
    }

    fn release_glass_buffers(&self) {
        let was_active = self.glass_active.replace(false);
        *self.glass_layer.borrow_mut() = None;
        *self.glass_state.borrow_mut() = None;
        *self.glass_ui.borrow_mut() = Vec::new();
        if was_active {
            self.renderer
                .set_repaint_buffer_type(RepaintBufferType::ReusedBuffer);
            self.force_full_redraw.set(true);
            self.dirty.set(true);
        }
    }

    pub fn finish_transition(&self) {
        self.fade.set(None);
        // SAFETY: Both timer and layered window belong to this UI thread.
        unsafe {
            let _ = KillTimer(Some(self.hwnd.get()), FADE_TIMER);
            if !self.visible.get() {
                let _ = ShowWindow(self.hwnd.get(), SW_HIDE);
            }
            self.opacity.set(255);
            let _ = SetLayeredWindowAttributes(
                self.hwnd.get(),
                windows::Win32::Foundation::COLORREF(0),
                255,
                LWA_ALPHA,
            );
        }
        if !self.visible.get() {
            self.release_glass_buffers();
        }
    }

    fn advance_fade(&self) {
        let Some(fade) = self.fade.get() else {
            return;
        };
        let progress = (fade.started.elapsed().as_secs_f32() / 0.12).min(1.0);
        let eased = 1.0 - (1.0 - progress).powi(3);
        let opacity = (f32::from(fade.from) + (f32::from(fade.to) - f32::from(fade.from)) * eased)
            .round() as u8;
        self.opacity.set(opacity);
        // SAFETY: Alpha changes reuse the already rendered window surface.
        unsafe {
            let _ = SetLayeredWindowAttributes(
                self.hwnd.get(),
                windows::Win32::Foundation::COLORREF(0),
                opacity,
                LWA_ALPHA,
            );
        }
        if progress >= 1.0 {
            self.finish_transition();
        }
    }

    fn emit(&self, event: NativeEvent) {
        let handler = self.event_handler.borrow().clone();
        if let Some(handler) = handler {
            handler(event);
        }
    }

    fn check_visible_input(&self) {
        if !self.visible.get() {
            return;
        }
        // SAFETY: These read-only input queries require no pointers other than our
        // initialized POINT/RECT. They run only while the flyout is visible.
        unsafe {
            let escape = GetAsyncKeyState(i32::from(VK_ESCAPE.0)) < 0;
            if escape && !self.escape_was_down.replace(escape) && GetFocus() != self.handle() {
                self.emit(NativeEvent::Escape);
                return;
            }
            self.escape_was_down.set(escape);
            let down = GetAsyncKeyState(i32::from(VK_LBUTTON.0)) < 0
                || GetAsyncKeyState(i32::from(VK_RBUTTON.0)) < 0;
            if down && !self.mouse_was_down.replace(down) && self.outside_click.get() {
                let mut point = windows::Win32::Foundation::POINT::default();
                let mut rect = RECT::default();
                if GetCursorPos(&mut point).is_ok()
                    && GetWindowRect(self.hwnd.get(), &mut rect).is_ok()
                    && (point.x < rect.left
                        || point.x >= rect.right
                        || point.y < rect.top
                        || point.y >= rect.bottom)
                {
                    self.emit(NativeEvent::OutsideClick);
                }
            } else {
                self.mouse_was_down.set(down);
            }
        }
    }

    pub fn position_at_top(&self) {
        let (position, monitor, margin) = self.placement.get();
        self.place_on_monitor(super::monitor::target(monitor), position, margin);
    }

    pub(crate) fn position_notification(
        &self,
        monitor: HMONITOR,
        settings: &crate::config::Settings,
    ) {
        let old_size = self.size.get();
        self.place_on_monitor(monitor, settings.notification_position, settings.margin);
        if self.size.get() != old_size {
            self.place_on_monitor(monitor, settings.notification_position, settings.margin);
        }
    }

    pub(crate) fn monitor(&self) -> HMONITOR {
        // SAFETY: Queries the monitor associated with our live HWND.
        unsafe { MonitorFromWindow(self.hwnd.get(), MONITOR_DEFAULTTOPRIMARY) }
    }

    fn place_on_monitor(&self, monitor: HMONITOR, position: crate::config::Position, margin: u16) {
        // SAFETY: Both the monitor info buffer and the HWND are valid for these calls.
        unsafe {
            let mut info = MONITORINFO {
                cbSize: std::mem::size_of::<MONITORINFO>() as u32,
                ..Default::default()
            };
            if GetMonitorInfoW(monitor, &mut info).as_bool() {
                let size = self.size.get();
                let (left, top) = super::geometry::place(
                    (
                        info.rcWork.left,
                        info.rcWork.top,
                        info.rcWork.right,
                        info.rcWork.bottom,
                    ),
                    (size.width as i32, size.height as i32),
                    (f32::from(margin) * self.window.scale_factor()) as i32,
                    position,
                );
                let _ = SetWindowPos(
                    self.hwnd.get(),
                    Some(HWND_TOPMOST),
                    left,
                    top,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
        }
    }

    fn dispatch(&self, event: WindowEvent) {
        let _ = self.window.dispatch_event_with_result(event);
    }

    fn resize(&self, size: PhysicalSize) {
        let size = PhysicalSize::new(size.width.clamp(1, 4096), size.height.clamp(1, 4096));
        let resized = size != self.size.get();
        // SAFETY: The HWND belongs to this thread. No activation is requested.
        unsafe {
            let _ = SetWindowPos(
                self.hwnd.get(),
                None,
                0,
                0,
                size.width as i32,
                size.height as i32,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
        self.size.set(size);
        if resized && self.glass_active.get() {
            // The retained snapshot is taller than the collapsed window, so the
            // layer is recomposed at the new size without another capture.
            self.dirty.set(true);
        }
        let scale = self.window.scale_factor();
        self.dispatch(WindowEvent::Resized {
            size: LogicalSize::new(size.width as f32 / scale, size.height as f32 / scale),
        });
        self.round_corners();
        self.request_redraw();
    }

    fn round_corners(&self) {
        let size = self.size.get();
        let radius = (32.0 * self.window.scale_factor()) as i32;
        // SAFETY: A successful SetWindowRgn transfers region ownership to Windows.
        unsafe {
            let region = CreateRoundRectRgn(
                0,
                0,
                size.width as i32 + 1,
                size.height as i32 + 1,
                radius,
                radius,
            );
            if !region.is_invalid() && SetWindowRgn(self.hwnd.get(), Some(region), true) == 0 {
                let _ = DeleteObject(region.into());
            }
        }
    }

    fn paint(&self) {
        // SAFETY: WM_PAINT is balanced with BeginPaint/EndPaint. The buffer is a
        // contiguous repr(transparent) array of 32-bit pixels and stays borrowed
        // until synchronous SetDIBitsToDevice returns. Negative height is top-down.
        unsafe {
            let mut paint = PAINTSTRUCT::default();
            let dc = BeginPaint(self.hwnd.get(), &mut paint);
            if self.visible.get() {
                let size = self.size.get();
                let width = size.width as usize;
                let height = size.height as usize;
                let length = width * height;
                let mut pixels = self.pixels.borrow_mut();
                let glass = self.glass_active.get() && self.glass_layer.borrow().is_some();
                if glass {
                    let mut ui = self.glass_ui.borrow_mut();
                    if ui.len() != length {
                        ui.clear();
                        ui.resize(
                            length,
                            PremultipliedRgbaColor {
                                red: 0,
                                green: 0,
                                blue: 0,
                                alpha: 0,
                            },
                        );
                        self.dirty.set(true);
                    }
                    if self.dirty.replace(false) {
                        self.renderer.render(ui.as_mut_slice(), width);
                    }
                    if pixels.len() != length {
                        pixels.resize(length, Bgra::default());
                    }
                    let stale_layer = self
                        .glass_layer
                        .borrow()
                        .as_ref()
                        .is_none_or(|layer| layer.len() != length);
                    if stale_layer && let Some(layer) = self.compose_glass_layer(width, height) {
                        *self.glass_layer.borrow_mut() = Some(layer);
                    }
                    if let Some(layer) = self.glass_layer.borrow().as_deref() {
                        compose_ui(&ui, layer, &mut pixels);
                    }
                } else {
                    if pixels.len() != length {
                        pixels.resize(length, Bgra::default());
                        self.dirty.set(true);
                    }
                    let full = self.force_full_redraw.replace(false);
                    if full {
                        self.renderer
                            .set_repaint_buffer_type(RepaintBufferType::NewBuffer);
                    }
                    if full || self.dirty.replace(false) {
                        self.renderer.render(&mut pixels, width);
                    }
                    if full {
                        self.renderer
                            .set_repaint_buffer_type(RepaintBufferType::ReusedBuffer);
                    }
                }
                let bitmap = BITMAPINFO {
                    bmiHeader: BITMAPINFOHEADER {
                        biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                        biWidth: size.width as i32,
                        biHeight: -(size.height as i32),
                        biPlanes: 1,
                        biBitCount: 32,
                        biCompression: BI_RGB.0,
                        ..Default::default()
                    },
                    ..Default::default()
                };
                SetDIBitsToDevice(
                    dc,
                    0,
                    0,
                    size.width,
                    size.height,
                    0,
                    0,
                    0,
                    size.height,
                    pixels.as_ptr().cast(),
                    &bitmap,
                    DIB_RGB_COLORS,
                );
            }
            let _ = EndPaint(self.hwnd.get(), &paint);
        }
    }

    fn pointer_position(&self, parameter: LPARAM) -> LogicalPosition {
        let x = (parameter.0 as u16) as i16;
        let y = ((parameter.0 >> 16) as u16) as i16;
        LogicalPosition::new(
            f32::from(x) / self.window.scale_factor(),
            f32::from(y) / self.window.scale_factor(),
        )
    }
}

impl WindowAdapter for NativeWindow {
    fn window(&self) -> &Window {
        &self.window
    }
    fn size(&self) -> PhysicalSize {
        self.size.get()
    }
    fn renderer(&self) -> &dyn Renderer {
        &self.renderer
    }
    fn set_visible(&self, visible: bool) -> Result<(), PlatformError> {
        let was_visible = self.visible.replace(visible);
        if self.notification {
            let visibility = if visible {
                SWP_SHOWWINDOW
            } else {
                SWP_HIDEWINDOW
            };
            // SAFETY: SetWindowPos changes visibility on the owning thread without
            // activating the window or inheriting the launcher’s show command.
            if let Err(error) = unsafe {
                SetWindowPos(
                    self.handle(),
                    None,
                    0,
                    0,
                    0,
                    0,
                    visibility | SWP_NOACTIVATE | SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER,
                )
            } {
                self.visible.set(was_visible);
                return Err(PlatformError::Other(error.to_string()));
            }
            self.request_redraw();
            return Ok(());
        }
        if visible {
            self.position_at_top();
            self.request_redraw();
        }
        // SAFETY: The HWND is valid and the window is deliberately shown without focus.
        unsafe {
            if visible {
                self.escape_was_down
                    .set(GetAsyncKeyState(i32::from(VK_ESCAPE.0)) < 0);
                self.mouse_was_down.set(
                    GetAsyncKeyState(i32::from(VK_LBUTTON.0)) < 0
                        || GetAsyncKeyState(i32::from(VK_RBUTTON.0)) < 0,
                );
                SetTimer(Some(self.hwnd.get()), VISIBLE_INPUT_TIMER, 50, None);
            } else {
                let _ = KillTimer(Some(self.hwnd.get()), VISIBLE_INPUT_TIMER);
                if self.pointer_down.replace(false) {
                    self.dispatch(WindowEvent::PointerReleased {
                        position: LogicalPosition::new(-1.0, -1.0),
                        button: PointerEventButton::Left,
                    });
                    if GetCapture() == self.hwnd.get() {
                        let _ = ReleaseCapture();
                    }
                }
            }
            if self.animation_enabled.get() && (was_visible != visible || self.fade.get().is_some())
            {
                let from = if visible && !was_visible && self.fade.get().is_none() {
                    0
                } else {
                    self.opacity.get()
                };
                self.fade.set(Some(Fade {
                    started: Instant::now(),
                    from,
                    to: if visible { 255 } else { 0 },
                }));
                self.opacity.set(from);
                let _ = SetLayeredWindowAttributes(
                    self.hwnd.get(),
                    windows::Win32::Foundation::COLORREF(0),
                    from,
                    LWA_ALPHA,
                );
                if visible {
                    let _ = ShowWindow(self.hwnd.get(), SW_SHOWNOACTIVATE);
                }
                SetTimer(Some(self.hwnd.get()), FADE_TIMER, 16, None);
            } else {
                self.finish_transition();
                let _ = ShowWindow(
                    self.hwnd.get(),
                    if visible { SW_SHOWNOACTIVATE } else { SW_HIDE },
                );
            }
        }
        Ok(())
    }
    fn request_redraw(&self) {
        self.dirty.set(true);
        if self.visible.get() {
            // SAFETY: Invalidation posts a paint request; no Slint properties are read.
            unsafe {
                let _ = InvalidateRect(Some(self.hwnd.get()), None, false);
            }
        }
    }
    fn set_size(&self, size: WindowSize) {
        self.resize(size.to_physical(self.window.scale_factor()));
    }
    fn position(&self) -> Option<PhysicalPosition> {
        let mut rect = RECT::default();
        // SAFETY: rect is an initialized output structure and HWND is valid.
        unsafe {
            GetWindowRect(self.hwnd.get(), &mut rect).ok()?;
        }
        Some(PhysicalPosition::new(rect.left, rect.top))
    }
    fn set_position(&self, position: WindowPosition) {
        let position = position.to_physical(self.window.scale_factor());
        // SAFETY: This changes only the position of our window without activation.
        unsafe {
            let _ = SetWindowPos(
                self.hwnd.get(),
                None,
                position.x,
                position.y,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }
}

fn high_contrast() -> bool {
    let mut info = HIGHCONTRASTW {
        cbSize: std::mem::size_of::<HIGHCONTRASTW>() as u32,
        ..Default::default()
    };
    // SAFETY: SPI_GETHIGHCONTRAST writes one initialized HIGHCONTRASTW whose
    // cbSize is supplied exactly; no pointers escape the call.
    let result = unsafe {
        SystemParametersInfoW(
            SPI_GETHIGHCONTRAST,
            info.cbSize,
            Some((&mut info as *mut HIGHCONTRASTW).cast()),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
    };
    result.is_ok() && info.dwFlags.contains(HCF_HIGHCONTRASTON)
}

impl Drop for NativeWindow {
    fn drop(&mut self) {
        if !self.notification && !self.hwnd.get().is_invalid() {
            self.shared.hwnd.store(0, Ordering::Release);
        }
        // SAFETY: Clear the borrowed userdata pointer before destroying the window;
        // subsequent destroy messages fall through to DefWindowProc.
        unsafe {
            SetWindowLongPtrW(self.hwnd.get(), GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.hwnd.get());
        }
    }
}

unsafe extern "system" fn window_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    // SAFETY: WM_NCCREATE supplies CREATESTRUCTW. Its lpCreateParams points to a
    // stable NativeWindow Rc allocation alive until userdata is cleared in Drop.
    // Messages execute serially on its owning thread; all mutation uses Cell/RefCell.
    unsafe {
        if message == WM_NCCREATE {
            let create = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
        }
        let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const NativeWindow;
        let Some(window) = pointer.as_ref() else {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        };
        if window.notification && message == WM_NCHITTEST {
            return LRESULT(HTTRANSPARENT as isize);
        }
        if message == window.taskbar_created.get() && message != 0 {
            window.emit(NativeEvent::TrayCreated);
            return LRESULT(0);
        }
        match message {
            WM_ERASEBKGND => return LRESULT(1),
            WM_PAINT => {
                window.paint();
                return LRESULT(0);
            }
            WM_CLOSE => {
                window.dispatch(WindowEvent::CloseRequested);
                return LRESULT(0);
            }
            WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
            WM_SETFOCUS | WM_KILLFOCUS => {
                window.dispatch(WindowEvent::WindowActiveChanged(message == WM_SETFOCUS));
            }
            WM_KEYDOWN | WM_KEYUP if window.visible.get() => {
                use slint::platform::Key;
                let key = VIRTUAL_KEY(wparam.0 as u16);
                let repeat = message == WM_KEYDOWN && (lparam.0 & (1 << 30)) != 0;
                if key == VK_ESCAPE {
                    window.escape_was_down.set(message == WM_KEYDOWN);
                    if message == WM_KEYDOWN && !repeat {
                        window.emit(NativeEvent::Escape);
                    }
                    return LRESULT(0);
                }
                let text = match key {
                    VK_TAB if GetKeyState(i32::from(VK_SHIFT.0)) < 0 => Key::Backtab.into(),
                    VK_TAB => Key::Tab.into(),
                    VK_RETURN => Key::Return.into(),
                    VK_SPACE => " ".into(),
                    VK_LEFT => Key::LeftArrow.into(),
                    VK_RIGHT => Key::RightArrow.into(),
                    VK_UP => Key::UpArrow.into(),
                    VK_DOWN => Key::DownArrow.into(),
                    _ => return DefWindowProcW(hwnd, message, wparam, lparam),
                };
                if repeat && matches!(key, VK_RETURN | VK_SPACE) {
                    return LRESULT(0);
                }
                if message == WM_KEYDOWN {
                    window.emit(NativeEvent::Interaction);
                    window.dispatch(WindowEvent::KeyPressed { text });
                } else {
                    window.dispatch(WindowEvent::KeyReleased { text });
                }
            }
            WM_MOUSEMOVE => {
                if !window.tracking_mouse.replace(true) {
                    let mut tracking = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        ..Default::default()
                    };
                    let _ = TrackMouseEvent(&mut tracking);
                }
                window.dispatch(WindowEvent::PointerMoved {
                    position: window.pointer_position(lparam),
                });
            }
            WM_MOUSELEAVE => {
                window.tracking_mouse.set(false);
                window.dispatch(WindowEvent::PointerExited);
            }
            WM_LBUTTONDOWN => {
                window.emit(NativeEvent::Interaction);
                window.pointer_down.set(true);
                SetCapture(hwnd);
                window.dispatch(WindowEvent::PointerPressed {
                    position: window.pointer_position(lparam),
                    button: PointerEventButton::Left,
                });
            }
            WM_LBUTTONUP => {
                window.pointer_down.set(false);
                let _ = ReleaseCapture();
                window.dispatch(WindowEvent::PointerReleased {
                    position: window.pointer_position(lparam),
                    button: PointerEventButton::Left,
                });
            }
            WM_CAPTURECHANGED | WM_CANCELMODE => {
                if window.pointer_down.replace(false) {
                    window.emit(NativeEvent::CancelInteraction);
                    // Reset Slint's pressed state without activating a control.
                    window.dispatch(WindowEvent::PointerReleased {
                        position: LogicalPosition::new(-1.0, -1.0),
                        button: PointerEventButton::Left,
                    });
                    if GetCapture() == hwnd {
                        let _ = ReleaseCapture();
                    }
                }
            }
            WM_MOUSEWHEEL => {
                let mut point = windows::Win32::Foundation::POINT {
                    x: (lparam.0 as u16) as i16 as i32,
                    y: ((lparam.0 >> 16) as u16) as i16 as i32,
                };
                if ScreenToClient(hwnd, &mut point).as_bool() {
                    window.emit(NativeEvent::Interaction);
                    window.dispatch(WindowEvent::PointerScrolled {
                        position: LogicalPosition::new(
                            point.x as f32 / window.window.scale_factor(),
                            point.y as f32 / window.window.scale_factor(),
                        ),
                        delta_x: 0.0,
                        delta_y: ((wparam.0 >> 16) as u16) as i16 as f32 / 120.0 * 102.0,
                    });
                }
            }
            WM_DPICHANGED => {
                let size = window.size.get().to_logical(window.window.scale_factor());
                let scale = (wparam.0 as u16) as f32 / 96.0;
                window.dispatch(WindowEvent::ScaleFactorChanged {
                    scale_factor: scale,
                });
                window.resize(size.to_physical(scale));
                if !window.notification {
                    let _ = PostMessageW(Some(hwnd), REPOSITION_MESSAGE, WPARAM(0), LPARAM(0));
                }
            }
            WM_TIMER if wparam.0 == TIMER => {
                let _ = KillTimer(Some(hwnd), TIMER);
            }
            WM_TIMER if wparam.0 == VISIBLE_INPUT_TIMER => {
                window.check_visible_input();
            }
            WM_TIMER if wparam.0 == FADE_TIMER => {
                window.advance_fade();
            }
            WM_HOTKEY if wparam.0 == 1 || wparam.0 == 2 => {
                window.emit(NativeEvent::Shortcut);
            }
            super::instance::SHOW_MESSAGE => {
                window.emit(if wparam.0 == 1 {
                    NativeEvent::ManualLaunch
                } else {
                    NativeEvent::Show
                });
            }
            super::instance::EXIT_MESSAGE => {
                window.emit(NativeEvent::Exit);
            }
            super::instance::RELOAD_MESSAGE => {
                window.emit(NativeEvent::Reload);
            }
            crate::tray::CALLBACK_MESSAGE => match lparam.0 as u32 & 0xFFFF {
                windows::Win32::UI::Shell::NIN_SELECT | crate::tray::KEY_SELECT => {
                    window.emit(NativeEvent::Toggle)
                }
                WM_CONTEXTMENU => window.emit(NativeEvent::TrayMenu),
                _ => {}
            },
            WM_DISPLAYCHANGE => {
                if !window.notification && window.visible.get() {
                    window.position_at_top();
                }
            }
            WM_SETTINGCHANGE => {
                if !window.notification && window.visible.get() {
                    window.position_at_top();
                }
                if !window.notification {
                    window.emit(NativeEvent::SettingsChanged);
                }
            }
            REPOSITION_MESSAGE => {
                if window.visible.get() {
                    window.position_at_top();
                }
            }
            WM_POWERBROADCAST if wparam.0 == 0x12 || wparam.0 == 0x07 => {
                window.emit(NativeEvent::Resume);
            }
            PROXY_MESSAGE => {
                window.shared.drain();
                return LRESULT(0);
            }
            QUIT_MESSAGE => {
                PostQuitMessage(0);
                return LRESULT(0);
            }
            _ => return DefWindowProcW(hwnd, message, wparam, lparam),
        }
        LRESULT(0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_pixel_blends_premultiplied_color() {
        let mut pixel = Bgra::from_rgb(100, 80, 60);
        pixel.blend(PremultipliedRgbaColor {
            red: 100,
            green: 0,
            blue: 0,
            alpha: 128,
        });
        assert_eq!(pixel.0.to_le_bytes(), [30, 40, 150, 0]);
        pixel.blend(PremultipliedRgbaColor {
            red: 1,
            green: 2,
            blue: 3,
            alpha: 255,
        });
        assert_eq!(pixel.0.to_le_bytes(), [3, 2, 1, 0]);
    }
}
