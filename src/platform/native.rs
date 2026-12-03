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
        Graphics::{
            Dwm::{
                DWM_WINDOW_CORNER_PREFERENCE, DWMWA_BORDER_COLOR, DWMWA_WINDOW_CORNER_PREFERENCE,
                DWMWCP_DEFAULT, DWMWCP_ROUND, DwmSetWindowAttribute,
            },
            Gdi::*,
        },
        System::LibraryLoader::{GetModuleHandleW, GetProcAddress},
        UI::{
            Accessibility::{HCF_HIGHCONTRASTON, HIGHCONTRASTW},
            Controls::WM_MOUSELEAVE,
            HiDpi::*,
            Input::KeyboardAndMouse::*,
            WindowsAndMessaging::*,
        },
    },
    core::{s, w},
};

use crate::config::GlassMode;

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

/// `ACCENT_DISABLED` and `ACCENT_ENABLE_ACRYLICBLURBEHIND` from the
/// undocumented `ACCENT_STATE` enum used by `SetWindowCompositionAttribute`.
const ACCENT_DISABLED: u32 = 0;
const ACCENT_ENABLE_ACRYLICBLURBEHIND: u32 = 4;
/// `WCA_ACCENT_POLICY` from the undocumented `WINDOWCOMPOSITIONATTRIB` enum.
const WCA_ACCENT_POLICY: u32 = 19;

#[repr(C)]
struct AccentPolicy {
    state: u32,
    flags: u32,
    /// Tint colour as `0xAABBGGRR`.
    gradient_color: u32,
    animation_id: u32,
}

#[repr(C)]
struct CompositionAttributeData {
    attribute: u32,
    data: *mut std::ffi::c_void,
    size: usize,
}

type SetWindowCompositionAttribute =
    unsafe extern "system" fn(HWND, *mut CompositionAttributeData) -> windows::core::BOOL;

/// `DWMWA_COLOR_DEFAULT` for `DWMWA_BORDER_COLOR`: the system border colour.
const DWMWA_COLOR_DEFAULT: u32 = 0xFFFF_FFFF;
/// `DWMWA_COLOR_NONE` for `DWMWA_BORDER_COLOR`: no border at all.
const DWMWA_COLOR_NONE: u32 = 0xFFFF_FFFE;

/// Set the Windows 11 corner style and border colour (`0x00BBGGRR`). Earlier
/// Windows versions reject both attributes, leaving square acrylic corners.
fn set_dwm_corners(hwnd: HWND, corners: DWM_WINDOW_CORNER_PREFERENCE, border: u32) {
    // SAFETY: Both attribute values are live 4-byte values for the duration of
    // each call, matching the sizes DWM expects for these attributes.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            (&corners as *const DWM_WINDOW_CORNER_PREFERENCE).cast(),
            std::mem::size_of::<DWM_WINDOW_CORNER_PREFERENCE>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR,
            (&border as *const u32).cast(),
            std::mem::size_of::<u32>() as u32,
        );
    }
}

/// Pack an RGB tint and its opacity into the accent policy's `0xAABBGGRR` colour.
fn accent_color([red, green, blue]: [u8; 3], alpha: u8) -> u32 {
    u32::from_le_bytes([red, green, blue, alpha])
}

/// Ask DWM to draw (or stop drawing) live acrylic behind the window.
///
/// This uses the undocumented but long-stable `SetWindowCompositionAttribute`
/// accent policy. The documented `DWMWA_SYSTEMBACKDROP_TYPE` acrylic falls back
/// to a flat colour for windows that never activate, which the flyout never does.
fn set_accent(hwnd: HWND, state: u32, gradient_color: u32) -> bool {
    // SAFETY: user32 is always loaded in a GUI process. The looked-up symbol has
    // had this signature since Windows 7, and the attribute data points to a
    // live, correctly sized AccentPolicy for the duration of the call.
    unsafe {
        let Ok(user32) = GetModuleHandleW(w!("user32.dll")) else {
            return false;
        };
        let Some(function) = GetProcAddress(user32, s!("SetWindowCompositionAttribute")) else {
            return false;
        };
        let function: SetWindowCompositionAttribute = std::mem::transmute(function);
        let mut policy = AccentPolicy {
            state,
            flags: 0,
            gradient_color,
            animation_id: 0,
        };
        let mut data = CompositionAttributeData {
            attribute: WCA_ACCENT_POLICY,
            data: (&mut policy as *mut AccentPolicy).cast(),
            size: std::mem::size_of::<AccentPolicy>(),
        };
        function(hwnd, &mut data).as_bool()
    }
}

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

/// Native 32-bit premultiplied BGRA pixels let GDI display Slint's retained
/// buffer without a copy. DWM ignores the alpha byte unless acrylic is on, in
/// which case transparent pixels reveal the live backdrop.
#[repr(transparent)]
#[derive(Clone, Copy, Default)]
struct Bgra(u32);

impl TargetPixel for Bgra {
    fn from_rgb(red: u8, green: u8, blue: u8) -> Self {
        Self(u32::from_le_bytes([blue, green, red, 255]))
    }
    fn blend(&mut self, color: PremultipliedRgbaColor) {
        let [blue, green, red, alpha] = self.0.to_le_bytes();
        let inverse = 255 - u32::from(color.alpha);
        let blend = |old: u8, new: u8| {
            (u32::from(new) + (u32::from(old) * inverse + 127) / 255).min(255) as u8
        };
        self.0 = u32::from_le_bytes([
            blend(blue, color.blue),
            blend(green, color.green),
            blend(red, color.red),
            blend(alpha, color.alpha),
        ]);
    }
    /// Dirty regions start transparent so partial repaints over a transparent
    /// window background do not accumulate old frames.
    fn background() -> Self {
        Self(0)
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
    glass_active: Cell<bool>,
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
            glass_active: Cell::new(false),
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

    /// Turn live acrylic on behind the flyout, tinted with `tint` at `alpha`.
    ///
    /// Returns false when the flat surface must be used instead: for the
    /// notification popup, in high-contrast mode, when Windows transparency
    /// effects are off, or when the composition call is unavailable.
    ///
    /// DWM draws the blur under the whole window rectangle and ignores the
    /// window region, so acrylic replaces the region with Windows 11's own
    /// rounded corners, with DWM's border turned off so the edge is pure acrylic.
    pub fn set_glass(&self, mode: GlassMode, tint: [u8; 3], alpha: u8) -> bool {
        if self.notification
            || !mode.is_on()
            || high_contrast()
            || !super::settings::transparency_effects_enabled()
        {
            self.clear_glass();
            return false;
        }
        if !set_accent(
            self.hwnd.get(),
            ACCENT_ENABLE_ACRYLICBLURBEHIND,
            accent_color(tint, alpha),
        ) {
            if !self.glass_warned.replace(true) {
                eprintln!("Media Flyout: acrylic background unavailable");
            }
            self.clear_glass();
            return false;
        }
        self.glass_active.set(true);
        set_dwm_corners(self.hwnd.get(), DWMWCP_ROUND, DWMWA_COLOR_NONE);
        // SAFETY: Removing the region of our own window; Windows owns no region afterwards.
        unsafe {
            SetWindowRgn(self.hwnd.get(), None, true);
        }
        self.request_redraw();
        true
    }

    pub fn clear_glass(&self) {
        if self.glass_active.replace(false) {
            set_accent(self.hwnd.get(), ACCENT_DISABLED, 0);
            set_dwm_corners(self.hwnd.get(), DWMWCP_DEFAULT, DWMWA_COLOR_DEFAULT);
            self.round_corners();
            self.request_redraw();
        }
    }

    pub fn glass_active(&self) -> bool {
        self.glass_active.get()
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
        let scale = self.window.scale_factor();
        self.dispatch(WindowEvent::Resized {
            size: LogicalSize::new(size.width as f32 / scale, size.height as f32 / scale),
        });
        self.round_corners();
        self.request_redraw();
    }

    fn round_corners(&self) {
        if self.glass_active.get() {
            // DWM rounds the acrylic window itself; a region would disable that.
            return;
        }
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
                if pixels.len() != length {
                    pixels.resize(length, Bgra::default());
                    self.dirty.set(true);
                }
                if self.dirty.replace(false) {
                    self.renderer.render(&mut pixels, width);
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
        assert_eq!(pixel.0.to_le_bytes(), [30, 40, 150, 255]);
        pixel.blend(PremultipliedRgbaColor {
            red: 1,
            green: 2,
            blue: 3,
            alpha: 255,
        });
        assert_eq!(pixel.0.to_le_bytes(), [3, 2, 1, 255]);
    }

    #[test]
    fn transparent_pixels_stay_premultiplied() {
        let mut pixel = Bgra::background();
        assert_eq!(pixel.0, 0);
        pixel.blend(PremultipliedRgbaColor {
            red: 50,
            green: 40,
            blue: 30,
            alpha: 100,
        });
        assert_eq!(pixel.0.to_le_bytes(), [30, 40, 50, 100]);
    }

    #[test]
    fn accent_color_is_abgr() {
        assert_eq!(accent_color([0x11, 0x22, 0x33], 0x80), 0x8033_2211);
    }
}
