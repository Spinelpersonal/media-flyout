use std::{
    cell::{Cell, RefCell},
    path::PathBuf,
    rc::Rc,
    sync::{Arc, Mutex},
    time::Duration,
};

use slint::{ComponentHandle, Model};

use crate::{
    config::{self, ConfigStore, Theme},
    discord::{self, Presence},
    history::History,
    hotkey::RegisteredHotkey,
    media::notifications::{Notifications, TrackStart},
    media::{self, Action, Artwork, PlaybackState, Snapshot},
    platform::{self, BackendState, NativeEvent, NativeWindow},
    tray::{MenuAction, TrayIcon},
};

mod accent;
mod lyrics;
mod mixer;
mod notification;
mod overlay;

slint::include_modules!();

#[derive(Default)]
pub struct RunOptions {
    pub show: bool,
    pub preview: Option<PathBuf>,
    pub config_path: Option<PathBuf>,
}

enum Launch {
    Manual,
    Startup,
    Show,
    Preview(PathBuf),
}

struct Controller {
    backend: Rc<BackendState>,
    notifications: Arc<Notifications>,
    notification: RefCell<Option<notification::Popup>>,
    notification_timer: slint::Timer,
    fullscreen_timer: slint::Timer,
    history: Arc<History>,
    discord: Arc<Presence>,
    flyout: Flyout,
    native: Rc<NativeWindow>,
    service: RefCell<Option<media::MediaService>>,
    tray: TrayIcon,
    hotkey: RefCell<Option<RegisteredHotkey>>,
    dismiss_timer: slint::Timer,
    progress_timer: slint::Timer,
    mixer: RefCell<Option<media::mixer::Mixer>>,
    volume_instance: RefCell<Option<String>>,
    visualizer: RefCell<Option<media::visualizer::Visualizer>>,
    lyrics: RefCell<lyrics::Panel>,
    lyric_timer: slint::Timer,
    overlay: RefCell<Option<overlay::Overlay>>,
    /// The overlay failed to open; don't retry until the settings change.
    overlay_error: Cell<bool>,
    latest: RefCell<Snapshot>,
    seek_target: Cell<Option<(u64, u64)>>,
    seek_fraction: Cell<f64>,
    artwork: RefCell<Option<Arc<Artwork>>>,
    warnings: RefCell<Vec<String>>,
    config: RefCell<ConfigStore>,
}

impl Controller {
    fn welcome(self: &Rc<Self>) -> bool {
        let shortcut = self
            .hotkey
            .borrow()
            .as_ref()
            .map(|h| h.shortcut().to_string());
        let weak = Rc::downgrade(self);
        match platform::welcome_on_first_launch(
            shortcut.as_deref(),
            &self.config.borrow().path,
            move || {
                if let Some(controller) = weak.upgrade() {
                    controller.menu_action(MenuAction::OpenConfig);
                }
            },
        ) {
            Ok(visible) => visible,
            Err(error) => {
                self.tray
                    .notify(&format!("Cannot open welcome guide: {error}"));
                false
            }
        }
    }

    fn show(self: &Rc<Self>) {
        self.hide_notification();
        self.native.position_at_top();
        if !self.flyout.window().is_visible() {
            self.apply_glass();
        }
        if let Err(error) = self.flyout.show() {
            self.tray.notify(&error.to_string());
            return;
        }
        if let Some(service) = &*self.service.borrow() {
            service.refresh();
        }
        self.arm_dismiss();
        self.sync_progress();
        self.sync_mixer();
        self.sync_visualizer();
        // The overlay steps aside while the flyout covers or repeats it.
        self.sync_lyric_clock();
    }

    fn hide(self: &Rc<Self>) {
        let was_visible = self.flyout.window().is_visible();
        self.flyout.set_pinned(false);
        self.stop_mixer();
        self.stop_visualizer();
        self.native.restore_focus();
        self.flyout.set_keyboard_mode(false);
        self.close_lyrics();
        self.dismiss_timer.stop();
        self.progress_timer.stop();
        self.flyout.set_session_menu(false);
        self.flyout.set_seeking(false);
        self.seek_target.take();
        let _ = self.flyout.hide();
        if was_visible {
            // The overlay may have stepped aside for the flyout.
            self.sync_lyric_clock();
        }
    }

    fn toggle(self: &Rc<Self>) {
        if self.flyout.window().is_visible() {
            self.hide();
        } else {
            self.show();
        }
    }

    fn stop_visualizer(&self) {
        self.visualizer.borrow_mut().take();
        self.flyout.set_spectrum(Default::default());
    }

    fn sync_visualizer(&self) {
        if !self.config.borrow().settings.show_visualizer || !self.flyout.window().is_visible() {
            self.stop_visualizer();
        } else if self.visualizer.borrow().is_none() {
            let weak = self.flyout.as_weak();
            if let Ok(capture) = media::visualizer::Visualizer::start(move || {
                let _ = weak.upgrade_in_event_loop(|flyout| flyout.invoke_spectrum_updated());
            }) {
                self.flyout.set_spectrum(
                    Rc::new(slint::VecModel::from(vec![0; media::visualizer::BARS])).into(),
                );
                *self.visualizer.borrow_mut() = Some(capture);
            }
        }
    }

    fn arm_dismiss(self: &Rc<Self>) {
        if self.flyout.get_pinned()
            || self.flyout.get_seeking()
            || self.flyout.get_adjusting_volume()
            || self.flyout.get_lyrics_open()
        {
            self.dismiss_timer.stop();
            return;
        }
        let seconds = self.config.borrow().settings.dismiss_after_seconds;
        if seconds == 0 {
            self.dismiss_timer.stop();
            return;
        }
        let weak = Rc::downgrade(self);
        self.dismiss_timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_secs(u64::from(seconds)),
            move || {
                if let Some(controller) = weak.upgrade() {
                    controller.hide();
                }
            },
        );
    }

    fn control(self: &Rc<Self>, action: Action) {
        if let Some(service) = &*self.service.borrow() {
            service.control(action);
        }
        self.arm_dismiss();
    }

    fn control_playback_mode(self: &Rc<Self>, action: Action) {
        if let (Some(service), Some(id)) = (&*self.service.borrow(), self.latest.borrow().selected)
        {
            service.control_selected(action, id);
        }
        self.arm_dismiss();
    }

    fn begin_seek(&self) {
        let snapshot = self.latest.borrow();
        self.seek_target.set(
            snapshot
                .selected
                .filter(|_| self.flyout.get_can_seek())
                .map(|id| (id, snapshot.track_revision)),
        );
        self.flyout.set_seeking(self.seek_target.get().is_some());
        self.dismiss_timer.stop();
    }

    fn preview_seek(&self, fraction: f32) {
        if !self.flyout.get_seeking() {
            return;
        }
        let snapshot = self.latest.borrow();
        if let Some(timeline) = &snapshot.timeline
            && let Some(position) = timeline.seek_position(f64::from(fraction))
        {
            self.seek_fraction.set(f64::from(fraction));
            self.flyout
                .set_progress((position.as_secs_f64() / timeline.duration.as_secs_f64()) as f32);
            self.flyout
                .set_elapsed(media::timestamp(position).as_str().into());
        }
    }

    fn finish_seek(self: &Rc<Self>, commit: bool) {
        self.flyout.set_seeking(false);
        if let Some((id, revision)) = self.seek_target.take()
            && commit
            && let Some(service) = &*self.service.borrow()
        {
            service.seek(id, revision, self.seek_fraction.get());
        }
        if !commit {
            self.refresh_progress();
        }
        self.arm_dismiss();
    }

    fn native_event(self: &Rc<Self>, event: NativeEvent) {
        match event {
            NativeEvent::ManualLaunch => {
                if !self.welcome() {
                    self.show();
                }
            }
            NativeEvent::Shortcut if !self.flyout.window().is_visible() => {
                self.show();
                if self.flyout.window().is_visible() && self.native.focus_for_shortcut() {
                    self.flyout.set_keyboard_mode(true);
                    self.flyout.invoke_focus_source();
                }
            }
            NativeEvent::Shortcut => self.hide(),
            NativeEvent::Escape => {
                self.arm_dismiss();
                self.flyout.invoke_escape();
            }
            NativeEvent::Toggle => self.toggle(),
            NativeEvent::Show => self.show(),
            NativeEvent::Hover => self.show(),
            NativeEvent::OutsideClick => self.flyout.invoke_outside_click(),
            NativeEvent::Exit => {
                self.hide();
                self.close_overlay();
                self.native.finish_transition();
                let _ = slint::quit_event_loop();
            }
            NativeEvent::Interaction => self.arm_dismiss(),
            NativeEvent::CancelInteraction => {
                if self.flyout.get_adjusting_volume() {
                    self.flyout.set_adjusting_volume(false);
                    self.arm_dismiss();
                }
                if self.flyout.get_seeking() {
                    self.finish_seek(false);
                }
            }
            NativeEvent::TrayCreated => {
                let _ = self.tray.add();
                self.update_tooltip();
            }
            NativeEvent::Resume => {
                if let Some(service) = &*self.service.borrow() {
                    service.reconnect();
                }
            }
            NativeEvent::TrayMenu => {
                self.dismiss_timer.stop();
                let settings = self.config.borrow().settings.clone();
                if let Some(action) = self.tray.show_menu(&settings) {
                    self.menu_action(action);
                }
                if self.flyout.window().is_visible() {
                    self.arm_dismiss();
                }
            }
            NativeEvent::SettingsChanged => {
                self.native.configure(&self.config.borrow().settings);
                self.apply_theme();
            }
            NativeEvent::Reload => self.reload(),
        }
    }

    fn light_theme(&self) -> bool {
        match self.config.borrow().settings.theme {
            Theme::Light => true,
            Theme::Dark => false,
            Theme::System => platform::system_light_theme(),
        }
    }

    fn apply_theme(&self) {
        let light = self.light_theme();
        self.flyout.global::<Palette>().set_light(light);
        let style = self.flyout.global::<Style>();
        style.set_motion(self.native.animations_enabled());
        style.set_icon_font(platform::icon_font().into());
        self.apply_glass();
        if let Some(popup) = self.notification.borrow().as_ref() {
            popup.set_theme(light, &self.config.borrow().settings);
        }
        self.configure_overlay();
        self.update_accent();
    }

    /// Turn live acrylic on or off to match the settings and the current theme.
    fn apply_glass(&self) {
        let active = apply_glass(
            &self.native,
            &self.flyout.global::<Palette>(),
            &self.config.borrow().settings,
        );
        self.flyout.set_glass_active(active);
    }

    /// Dominant colour of the current album artwork, if any.
    fn cover_color(&self) -> Option<[u8; 3]> {
        self.artwork
            .borrow()
            .as_ref()
            .and_then(|art| art.dominant_color)
    }

    fn update_accent(&self) {
        accent::apply(
            &self.flyout.global::<Palette>(),
            &self.config.borrow().settings,
            self.cover_color(),
        );
        self.update_overlay_accent();
    }

    fn update_tooltip(&self) {
        let shortcut = self
            .hotkey
            .borrow()
            .as_ref()
            .map(|h| h.shortcut().to_string())
            .unwrap_or_else(|| "shortcut unavailable".into());
        self.tray.set_shortcut(&shortcut);
    }

    fn apply_settings(self: &Rc<Self>) {
        let store = self.config.borrow();
        let settings = store.settings.clone();
        let path = store.path.clone();
        *self.warnings.borrow_mut() = store.warnings.clone();
        drop(store);
        self.notifications
            .set_enabled(settings.notifications_enabled);
        self.hide_notification();
        if let Err(error) = self.history.set_enabled(settings.listening_history) {
            self.warnings
                .borrow_mut()
                .push(format!("Listening history: {error}"));
        }
        if let Err(error) = self.discord.set_options(discord::Options {
            enabled: settings.discord_presence,
            skip_spotify: settings.discord_skip_spotify,
            covers: settings.discord_covers,
        }) {
            self.warnings
                .borrow_mut()
                .push(format!("Discord status unavailable: {error}"));
        }
        if let Ok(shortcut) = settings.shortcut.parse() {
            let needs_registration = self
                .hotkey
                .borrow()
                .as_ref()
                .is_none_or(|old| old.shortcut() != shortcut);
            if needs_registration {
                let id = self
                    .hotkey
                    .borrow()
                    .as_ref()
                    .map_or(1, |old| if old.id() == 1 { 2 } else { 1 });
                match RegisteredHotkey::register(self.native.handle(), id, shortcut) {
                    Ok(hotkey) => {
                        *self.hotkey.borrow_mut() = Some(hotkey);
                    }
                    Err(error) => self
                        .warnings
                        .borrow_mut()
                        .push(format!("Shortcut unavailable; use the tray icon. {error}")),
                }
            }
        }
        self.update_tooltip();
        self.native.configure(&settings);
        self.apply_theme();
        self.sync_visualizer();
        if let Err(error) = platform::autostart(settings.autostart, &path) {
            self.warnings
                .borrow_mut()
                .push(format!("Startup setting failed: {error}"));
        }
        if let Some(service) = &*self.service.borrow() {
            service.prefer(settings.preferred_app);
            service.select(None);
        }
        let snapshot = self.latest.borrow().clone();
        self.update(snapshot);
        if let Some(warning) = self.warnings.borrow().first() {
            self.tray.notify(warning);
        }
        if self.flyout.window().is_visible() {
            self.arm_dismiss();
        }
    }

    fn reload(self: &Rc<Self>) {
        let result = self.config.borrow_mut().reload();
        match result {
            Ok(()) => self.apply_settings(),
            Err(error) => self.tray.notify(&format!("Settings unchanged: {error}")),
        }
    }

    fn menu_action(self: &Rc<Self>, action: MenuAction) {
        match action {
            MenuAction::Toggle => self.toggle(),
            MenuAction::Exit => self.native_event(NativeEvent::Exit),
            MenuAction::Reload => self.reload(),
            MenuAction::History => {
                if let Err(error) = platform::open_history(self.history.clone()) {
                    self.tray
                        .notify(&format!("Cannot open listening history: {error}"));
                }
            }
            MenuAction::OpenConfig => {
                let weak = Rc::downgrade(self);
                let settings = self.config.borrow().settings.clone();
                let apps: Vec<String> = (self.latest.borrow().sessions.iter())
                    .map(|session| session.app_id.clone())
                    .collect();
                if let Err(error) = platform::open_settings(&settings, &apps, move |changes| {
                    let controller = weak.upgrade().ok_or("Flyout closed")?;
                    controller
                        .config
                        .borrow_mut()
                        .set_many(changes)
                        .map_err(|e| e.to_string())?;
                    controller.apply_settings();
                    Ok(())
                }) {
                    self.tray.notify(&error.to_string());
                }
            }
            MenuAction::Autostart | MenuAction::Remember => {
                let (key, enabled) = {
                    let store = self.config.borrow();
                    match action {
                        MenuAction::Autostart => ("autostart", !store.settings.autostart),
                        _ => (
                            "remember_preferred_app",
                            !store.settings.remember_preferred_app,
                        ),
                    }
                };
                let result = self.config.borrow_mut().set(key, enabled);
                match result {
                    Ok(()) => self.apply_settings(),
                    Err(error) => self.tray.notify(&format!("Cannot save settings: {error}")),
                }
            }
            MenuAction::Automatic => {
                let result = self.config.borrow_mut().set("preferred_app", "");
                match result {
                    Ok(()) => self.apply_settings(),
                    Err(error) => self
                        .tray
                        .notify(&format!("Cannot save preference: {error}")),
                }
            }
        }
    }

    fn select(self: &Rc<Self>, index: i32) {
        self.stop_mixer();
        let selected = usize::try_from(index)
            .ok()
            .and_then(|i| i.checked_sub(1))
            .and_then(|i| self.latest.borrow().sessions.get(i).cloned());
        if let Some(service) = &*self.service.borrow() {
            service.select(selected.as_ref().map(|s| s.id));
        }
        if self.config.borrow().settings.remember_preferred_app
            && let Some(selected) = selected
        {
            let result = self
                .config
                .borrow_mut()
                .set("preferred_app", selected.app_id.clone());
            match result {
                Ok(()) => {
                    if let Some(service) = &*self.service.borrow() {
                        service.prefer(Some(selected.app_id));
                    }
                }
                Err(error) => self
                    .tray
                    .notify(&format!("Cannot remember application: {error}")),
            }
        }
        self.arm_dismiss();
    }

    fn update(self: &Rc<Self>, snapshot: Snapshot) {
        platform::refresh_history();
        if self.seek_target.get().is_some_and(|(id, revision)| {
            snapshot.selected != Some(id)
                || snapshot.track_revision != revision
                || !snapshot.controls.seek
                || snapshot.timeline.is_none()
                || !self.config.borrow().settings.show_progress
        }) {
            self.finish_seek(false);
        }
        present(&self.flyout, &snapshot);
        if let Some(warning) = self.warnings.borrow().first() {
            self.flyout.set_status(warning.as_str().into());
        }
        if self.flyout.get_session_labels().row_count() == 0
            || self.latest.borrow().sessions != snapshot.sessions
        {
            let mut labels = vec![slint::SharedString::from(
                "Automatic · follow playing media",
            )];
            labels.extend(snapshot.sessions.iter().map(|s| {
                let name = s.display_name.clone();
                let name = if snapshot
                    .sessions
                    .iter()
                    .filter(|other| other.display_name == s.display_name)
                    .count()
                    > 1
                {
                    format!("{name} #{}", s.id)
                } else {
                    name
                };
                format!(
                    "{name} · {}",
                    if s.state == PlaybackState::Playing {
                        "Playing"
                    } else {
                        "Paused"
                    }
                )
                .into()
            }));
            self.flyout
                .set_session_labels(Rc::new(slint::VecModel::from(labels)).into());
        }
        self.flyout.set_selected_session(if snapshot.manual {
            snapshot
                .sessions
                .iter()
                .position(|s| Some(s.id) == snapshot.selected)
                .map_or(0, |i| i as i32 + 1)
        } else {
            0
        });
        let changed = match (&*self.artwork.borrow(), &snapshot.track.artwork) {
            (Some(old), Some(new)) => !Arc::ptr_eq(old, new),
            (None, None) => false,
            _ => true,
        };
        if changed {
            self.flyout
                .set_artwork(artwork_image(snapshot.track.artwork.as_deref()));
            self.flyout
                .set_has_artwork(snapshot.track.artwork.is_some());
            *self.artwork.borrow_mut() = snapshot.track.artwork.clone();
            self.update_accent();
        }
        *self.latest.borrow_mut() = snapshot;
        self.sync_mixer();
        self.sync_lyrics();
        self.sync_progress();
    }

    fn refresh_progress(&self) {
        let snapshot = self.latest.borrow();
        let timeline = snapshot
            .timeline
            .as_ref()
            .filter(|_| self.config.borrow().settings.show_progress);
        self.flyout.set_has_timeline(timeline.is_some());
        self.flyout
            .set_can_seek(timeline.is_some() && snapshot.controls.seek);
        if self.flyout.get_seeking() {
            return;
        }
        if let Some(timeline) = timeline {
            let position = timeline.current_position();
            self.flyout
                .set_elapsed(media::timestamp(position).as_str().into());
            self.flyout
                .set_duration(media::timestamp(timeline.duration).as_str().into());
            self.flyout.set_progress(
                (position.as_secs_f64() / timeline.duration.as_secs_f64()).clamp(0.0, 1.0) as f32,
            );
        }
    }

    fn sync_progress(self: &Rc<Self>) {
        self.refresh_progress();
        let active = self.flyout.window().is_visible()
            && self.config.borrow().settings.show_progress
            && self
                .latest
                .borrow()
                .timeline
                .as_ref()
                .is_some_and(|t| t.advancing);
        if active && !self.progress_timer.running() {
            let weak = Rc::downgrade(self);
            self.progress_timer.start(
                slint::TimerMode::Repeated,
                Duration::from_secs(1),
                move || {
                    if let Some(controller) = weak.upgrade() {
                        controller.refresh_progress();
                    }
                },
            );
        } else if !active {
            self.progress_timer.stop();
        }
    }
}

pub fn run(options: RunOptions) -> Result<(), Box<dyn std::error::Error>> {
    let launch = if let Some(path) = options.preview {
        Launch::Preview(path)
    } else if options.show {
        Launch::Show
    } else if options
        .config_path
        .as_deref()
        .is_some_and(platform::is_legacy_startup)
    {
        Launch::Startup
    } else {
        Launch::Manual
    };
    run_with_launch(launch, options.config_path)
}

pub fn run_at_startup(config_path: Option<PathBuf>) -> Result<(), Box<dyn std::error::Error>> {
    run_with_launch(Launch::Startup, config_path)
}

fn run_with_launch(
    launch: Launch,
    config_path: Option<PathBuf>,
) -> Result<(), Box<dyn std::error::Error>> {
    let Some(_instance) = platform::Instance::acquire()? else {
        match launch {
            Launch::Manual => platform::activate_existing(true)?,
            Launch::Show => platform::activate_existing(false)?,
            Launch::Preview(_) => {
                return Err("Close the running flyout before creating a preview".into());
            }
            Launch::Startup => {}
        }
        return Ok(());
    };
    let backend = platform::initialize()?;
    let flyout = Flyout::new()?;
    let native = backend.window().ok_or("Native flyout was not created")?;
    let tray = TrayIcon::new(native.handle())?;
    let config = ConfigStore::load(config_path)?;
    let controller = Rc::new(Controller {
        backend,
        notifications: Arc::default(),
        notification: RefCell::default(),
        notification_timer: slint::Timer::default(),
        fullscreen_timer: slint::Timer::default(),
        history: Arc::new(History::local()),
        discord: Arc::new(Presence::new()),
        flyout,
        native,
        service: RefCell::new(None),
        tray,
        hotkey: RefCell::new(None),
        dismiss_timer: slint::Timer::default(),
        progress_timer: slint::Timer::default(),
        mixer: RefCell::default(),
        volume_instance: RefCell::default(),
        visualizer: RefCell::default(),
        lyrics: RefCell::default(),
        lyric_timer: slint::Timer::default(),
        overlay: RefCell::default(),
        overlay_error: Cell::new(false),
        latest: RefCell::new(Snapshot::default()),
        seek_target: Cell::new(None),
        seek_fraction: Cell::new(0.0),
        artwork: RefCell::new(None),
        warnings: RefCell::new(Vec::new()),
        config: RefCell::new(config),
    });
    controller.apply_settings();
    lyrics::connect(&controller);
    mixer::connect(&controller);
    let weak = Rc::downgrade(&controller);
    controller.flyout.on_spectrum_updated(move || {
        if let Some(controller) = weak.upgrade()
            && let Some(levels) = controller
                .visualizer
                .borrow()
                .as_ref()
                .and_then(|v| v.take_levels())
        {
            let model = controller.flyout.get_spectrum();
            for (i, level) in levels.into_iter().map(i32::from).enumerate() {
                if model.row_data(i) != Some(level) {
                    model.set_row_data(i, level);
                }
            }
        }
    });
    let weak = Rc::downgrade(&controller);
    controller.native.set_event_handler(move |event| {
        if let Some(controller) = weak.upgrade() {
            controller.native_event(event);
        }
    });
    let weak = Rc::downgrade(&controller);
    controller.flyout.on_toggle_pin(move || {
        if let Some(controller) = weak.upgrade() {
            controller
                .flyout
                .set_pinned(!controller.flyout.get_pinned());
            controller.arm_dismiss();
        }
    });
    let weak = Rc::downgrade(&controller);
    controller.flyout.on_dismiss(move || {
        if let Some(controller) = weak.upgrade() {
            controller.hide();
        }
    });
    let weak = Rc::downgrade(&controller);
    controller.flyout.window().on_close_requested(move || {
        if let Some(controller) = weak.upgrade() {
            controller.hide();
        }
        slint::CloseRequestResponse::KeepWindowShown
    });
    let weak = Rc::downgrade(&controller);
    controller.flyout.on_toggle_playback(move || {
        if let Some(controller) = weak.upgrade() {
            controller.control(Action::PlayPause);
        }
    });
    let weak = Rc::downgrade(&controller);
    controller.flyout.on_previous(move || {
        if let Some(controller) = weak.upgrade() {
            controller.control(Action::Previous);
        }
    });
    let weak = Rc::downgrade(&controller);
    controller.flyout.on_next(move || {
        if let Some(controller) = weak.upgrade() {
            controller.control(Action::Next);
        }
    });
    let weak = Rc::downgrade(&controller);
    controller.flyout.on_toggle_shuffle(move || {
        if let Some(controller) = weak.upgrade() {
            controller.control_playback_mode(Action::ToggleShuffle);
        }
    });
    let weak = Rc::downgrade(&controller);
    controller.flyout.on_cycle_repeat(move || {
        if let Some(controller) = weak.upgrade() {
            controller.control_playback_mode(Action::CycleRepeat);
        }
    });
    let weak = Rc::downgrade(&controller);
    controller.flyout.on_select_session(move |index| {
        if let Some(controller) = weak.upgrade() {
            controller.select(index);
        }
    });
    let weak = Rc::downgrade(&controller);
    controller.flyout.on_seek_started(move || {
        if let Some(controller) = weak.upgrade() {
            controller.begin_seek();
        }
    });
    let weak = Rc::downgrade(&controller);
    controller.flyout.on_seek_preview(move |fraction| {
        if let Some(controller) = weak.upgrade() {
            controller.preview_seek(fraction);
        }
    });
    let weak = Rc::downgrade(&controller);
    controller.flyout.on_seek_committed(move || {
        if let Some(controller) = weak.upgrade() {
            controller.finish_seek(true);
        }
    });
    let weak = Rc::downgrade(&controller);
    controller.flyout.on_step_seek(move |seconds| {
        if let Some(controller) = weak.upgrade()
            && controller.flyout.get_can_seek()
            && !controller.flyout.get_seeking()
        {
            let snapshot = controller.latest.borrow();
            if let (Some(id), Some(timeline), Some(service)) = (
                snapshot.selected,
                &snapshot.timeline,
                &*controller.service.borrow(),
            ) {
                let target = timeline.current_position().as_secs_f64() + f64::from(seconds);
                service.seek(
                    id,
                    snapshot.track_revision,
                    target / timeline.duration.as_secs_f64(),
                );
            }
        }
    });
    let weak = Rc::downgrade(&controller);
    controller.flyout.on_seek_cancelled(move || {
        if let Some(controller) = weak.upgrade() {
            controller.finish_seek(false);
        }
    });
    let mailbox = Arc::new(Mutex::new(None::<(Snapshot, Option<TrackStart>)>));
    let pending = mailbox.clone();
    let weak = Rc::downgrade(&controller);
    controller.flyout.on_media_updated(move || {
        let snapshot = pending.lock().ok().and_then(|mut slot| slot.take());
        if let (Some(controller), Some((snapshot, notice))) = (weak.upgrade(), snapshot) {
            if let Some(notice) = notice {
                controller.notify_track(notice, &snapshot);
            } else {
                controller.update_notification_artwork(&snapshot);
            }
            controller.update(snapshot);
        }
    });
    let weak = controller.flyout.as_weak();
    let preferred = controller.config.borrow().settings.preferred_app.clone();
    let preview = matches!(launch, Launch::Preview(_));
    let presence = (!preview).then(|| controller.discord.clone());
    let service = media::MediaService::with_features(
        preferred,
        (!preview).then(|| controller.history.clone()),
        (!preview).then(|| controller.notifications.clone()),
        move |snapshot, notice| {
            if let Some(presence) = &presence {
                presence.observe(&snapshot);
            }
            let should_schedule = mailbox
                .lock()
                .map(|mut slot| {
                    let previous = slot.take();
                    let schedule = previous.is_none();
                    *slot = Some((
                        snapshot,
                        notice.or_else(|| previous.and_then(|(_, notice)| notice)),
                    ));
                    schedule
                })
                .unwrap_or(false);
            if should_schedule {
                let weak = weak.clone();
                let _ = slint::invoke_from_event_loop(move || {
                    if let Some(flyout) = weak.upgrade() {
                        flyout.invoke_media_updated();
                    }
                });
            }
        },
    )?;
    *controller.service.borrow_mut() = Some(service);
    slint::platform::update_timers_and_animations();
    match launch {
        Launch::Manual => {
            controller.welcome();
        }
        Launch::Show | Launch::Preview(_) => controller.show(),
        Launch::Startup => {}
    }
    let preview_result = Rc::new(RefCell::new(Ok(())));
    let preview_timer = slint::Timer::default();
    if let Launch::Preview(path) = launch {
        let weak = controller.flyout.as_weak();
        let result = preview_result.clone();
        preview_timer.start(
            slint::TimerMode::SingleShot,
            Duration::from_secs(2),
            move || {
                if let Some(flyout) = weak.upgrade() {
                    *result.borrow_mut() = flyout
                        .window()
                        .take_snapshot()
                        .map_err(std::io::Error::other)
                        .and_then(|pixels| save_bitmap(&path, &pixels));
                }
                let _ = slint::quit_event_loop();
            },
        );
    }
    let event_loop_result = slint::run_event_loop_until_quit();
    controller.hide_notification();
    controller.hide();
    controller.close_overlay();
    controller.lyric_timer.stop();
    controller.native.finish_transition();
    controller.history.set_enabled(false)?;
    controller.service.borrow_mut().take();
    controller.discord.shutdown();
    event_loop_result?;
    std::mem::replace(&mut *preview_result.borrow_mut(), Ok(()))?;
    Ok(())
}

/// Turn live acrylic on or off for `native`, tinted with the palette's surface
/// colour, and tell the palette whether it is on. Returns whether it is on.
fn apply_glass(native: &NativeWindow, palette: &Palette, settings: &config::Settings) -> bool {
    let surface = palette.get_surface();
    let active = settings.glass.is_on()
        && native.set_glass(
            settings.glass,
            [surface.red(), surface.green(), surface.blue()],
            config::acrylic_tint_alpha(settings.acrylic_transparency),
        );
    if !active {
        native.clear_glass();
    }
    palette.set_glass(active);
    active
}

fn artwork_image(artwork: Option<&Artwork>) -> slint::Image {
    artwork
        .map(|artwork| {
            slint::Image::from_rgba8(
                slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                    &artwork.rgba,
                    artwork.width,
                    artwork.height,
                ),
            )
        })
        .unwrap_or_default()
}

fn save_bitmap(
    path: &std::path::Path,
    pixels: &slint::SharedPixelBuffer<slint::Rgba8Pixel>,
) -> std::io::Result<()> {
    use std::io::Write;
    let mut file = std::io::BufWriter::new(std::fs::File::create(path)?);
    let length = pixels.width() * pixels.height() * 4;
    file.write_all(b"BM")?;
    file.write_all(&(54 + length).to_le_bytes())?;
    file.write_all(&[0; 4])?;
    file.write_all(&54u32.to_le_bytes())?;
    file.write_all(&40u32.to_le_bytes())?;
    file.write_all(&pixels.width().to_le_bytes())?;
    file.write_all(&pixels.height().to_le_bytes())?;
    file.write_all(&1u16.to_le_bytes())?;
    file.write_all(&32u16.to_le_bytes())?;
    file.write_all(&[0; 24])?;
    for row in pixels.as_slice().chunks(pixels.width() as usize).rev() {
        for pixel in row {
            file.write_all(&[pixel.b, pixel.g, pixel.r, 0])?;
        }
    }
    file.flush()
}

fn present(flyout: &Flyout, snapshot: &Snapshot) {
    let has_session = snapshot.selected.is_some();
    flyout.set_track_title(if snapshot.track.title.is_empty() {
        if has_session {
            "Untitled media"
        } else {
            "Nothing playing"
        }
        .into()
    } else {
        snapshot.track.title.as_str().into()
    });
    flyout.set_artist(if snapshot.track.artist.is_empty() {
        if has_session {
            "Unknown artist"
        } else {
            "Open a media player to get started"
        }
        .into()
    } else {
        snapshot.track.artist.as_str().into()
    });
    flyout.set_album(snapshot.track.album.as_str().into());
    let source = snapshot
        .sessions
        .iter()
        .find(|s| Some(s.id) == snapshot.selected)
        .map(|s| s.display_name.clone())
        .unwrap_or_else(|| "MEDIA FLYOUT".into());
    flyout.set_source(source.as_str().into());
    flyout.set_playing(snapshot.state == PlaybackState::Playing);
    flyout.set_can_toggle(snapshot.controls.play_pause);
    flyout.set_can_previous(snapshot.controls.previous);
    flyout.set_can_next(snapshot.controls.next);
    flyout.set_can_shuffle(snapshot.controls.shuffle.is_some());
    flyout.set_shuffling(snapshot.controls.shuffle == Some(true));
    flyout.set_repeat_mode(match snapshot.controls.repeat {
        None => RepeatState::Unavailable,
        Some(media::RepeatMode::Off) => RepeatState::Off,
        Some(media::RepeatMode::All) => RepeatState::All,
        Some(media::RepeatMode::One) => RepeatState::One,
    });
    flyout.set_status(snapshot.status.as_deref().unwrap_or_default().into());
}

#[cfg(test)]
mod tests {
    /// Slint allows one native platform per process, so the native windows
    /// are checked together: the track notification, then the lyrics overlay
    /// beside it.
    #[test]
    fn secondary_windows_are_passive_and_independent() -> Result<(), Box<dyn std::error::Error>> {
        let backend = crate::platform::initialize()?;
        let main = super::Flyout::new()?;
        super::notification::tests::compact_window_uses_independent_position_and_passive_styles(
            &backend, &main,
        )?;
        super::overlay::tests::passive_window_fades_in_swaps_lines_and_fades_out(&backend, &main)
    }
}
