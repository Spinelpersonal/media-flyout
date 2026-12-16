//! On-screen lyrics: a small click-through card that shows the line being
//! sung, fades in when singing starts, and fades out during instrumental
//! breaks, pauses, and between tracks.

use super::{Controller, LyricOverlay, LyricSlot, Palette, Style, accent, apply_glass};
use crate::{
    config::{OverlaySize, Position, Settings},
    lyrics::Lyrics,
    platform::{NativeWindow, WindowRole, monitor},
};
use slint::{ComponentHandle, LogicalSize};
use std::{rc::Rc, sync::Arc, time::Duration};

/// How often to look for a full-screen app that should hide the overlay.
const FULLSCREEN_CHECK: Duration = Duration::from_millis(500);

/// Card width and lyric font size, in logical pixels.
fn metrics(size: OverlaySize) -> (f32, f32) {
    match size {
        OverlaySize::Small => (460.0, 16.0),
        OverlaySize::Medium => (580.0, 20.0),
        OverlaySize::Large => (740.0, 26.0),
    }
}

/// What the card shows: a line and how far into it the singing is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Shown {
    line: usize,
    sung: usize,
    singing: bool,
}

pub(super) struct Overlay {
    component: LyricOverlay,
    native: Rc<NativeWindow>,
    /// The lyrics `shown` refers to.
    song: Option<Arc<Lyrics>>,
    shown: Option<Shown>,
    width: f32,
    /// Logical height for this song. It only grows while a song plays, so the
    /// card doesn't jump as lines of different lengths come and go.
    height: f32,
    position: Position,
    margin: u16,
}

impl Overlay {
    fn create(backend: &crate::platform::BackendState) -> Result<Self, String> {
        let component = backend.with_role(WindowRole::Overlay, || {
            LyricOverlay::new().inspect(|component| {
                let _ = component.window();
            })
        });
        let component = component.map_err(|e| e.to_string())?;
        let native = backend
            .overlay()
            .ok_or("The overlay window was not created")?;
        Ok(Self {
            component,
            native,
            song: None,
            shown: None,
            width: 0.0,
            height: 0.0,
            position: Position::BottomCenter,
            margin: 0,
        })
    }

    fn configure(&mut self, light: bool, settings: &Settings, cover: Option<[u8; 3]>) {
        self.native.configure(settings);
        let palette = self.component.global::<Palette>();
        palette.set_light(light);
        self.component
            .global::<Style>()
            .set_motion(self.native.animations_enabled());
        accent::apply(&palette, settings, cover);
        let glass = apply_glass(&self.native, &palette, settings);
        self.component.set_glass_active(glass);
        let (width, font) = metrics(settings.lyrics_overlay_size);
        self.component.set_line_size(font);
        self.component
            .set_show_next(settings.lyrics_overlay_next_line);
        self.width = width;
        self.position = settings.lyrics_overlay_position;
        self.margin = settings.margin;
        // Measure again with the new size and placement.
        self.height = 0.0;
        self.fit();
        if self.component.window().is_visible() {
            self.native
                .place_passive(self.native.monitor(), self.position, self.margin);
        }
    }

    /// Put `line` of `song` on the card, as sung at `ms`. A new line goes into
    /// the other slot, so the previous one fades out as it fades in.
    fn show_line(&mut self, song: &Arc<Lyrics>, line: usize, ms: u64) {
        if !self.song.as_ref().is_some_and(|s| Arc::ptr_eq(s, song)) {
            self.song = Some(song.clone());
            self.shown = None;
            self.height = 0.0;
        }
        let (sung, singing) = song.sung_words(line, ms);
        let shown = Shown {
            line,
            sung,
            singing,
        };
        if self.shown == Some(shown) {
            return;
        }
        let new_line = self.shown.is_none_or(|old| old.line != line);
        if new_line && self.component.window().is_visible() {
            self.component
                .set_second_active(!self.component.get_second_active());
        }
        let content = slot(song, shown);
        if self.component.get_second_active() {
            self.component.set_second(content);
        } else {
            self.component.set_first(content);
        }
        self.shown = Some(shown);
        if new_line {
            self.fit();
        }
    }

    /// Grow the window to the card's content, keeping its placement.
    fn fit(&mut self) {
        let wanted = self.component.get_content_height().ceil();
        if wanted <= self.height && self.height > 0.0 {
            return;
        }
        self.height = wanted.max(1.0);
        self.component
            .window()
            .set_size(LogicalSize::new(self.width, self.height));
        if self.component.window().is_visible() {
            self.native
                .place_passive(self.native.monitor(), self.position, self.margin);
        }
    }

    fn hide(&self) {
        if self.component.window().is_visible() {
            let _ = self.component.hide();
        }
    }
}

/// The card's text for a line: sung words, the word being sung, the rest,
/// and the line after it. Lines without word timings count as sung.
fn slot(song: &Lyrics, shown: Shown) -> LyricSlot {
    let line = &song.lines[shown.line];
    let text =
        |words: &[crate::lyrics::Word]| words.iter().map(|w| w.text.as_str()).collect::<String>();
    let (sung, word, rest) = if line.words.is_empty() {
        (line.text.trim().to_owned(), String::new(), String::new())
    } else {
        let done = shown.sung - usize::from(shown.singing);
        (
            text(&line.words[..done]),
            if shown.singing {
                line.words[done].text.clone()
            } else {
                String::new()
            },
            text(&line.words[shown.sung..]),
        )
    };
    let next = song.lines.get(shown.line + 1).map_or("", |l| l.text.trim());
    LyricSlot {
        sung: sung.into(),
        word: word.into(),
        rest: rest.into(),
        next: next.into(),
    }
}

impl Controller {
    pub(super) fn overlay_enabled(&self) -> bool {
        self.config.borrow().settings.lyrics_overlay
    }

    /// Apply the current settings and theme to the overlay, or close it when
    /// the setting is off. It is created the first time a line is sung.
    pub(super) fn configure_overlay(&self) {
        self.overlay_error.set(false);
        if !self.overlay_enabled() {
            self.close_overlay();
            return;
        }
        let light = self.light_theme();
        let cover = self.cover_color();
        if let Some(overlay) = self.overlay.borrow_mut().as_mut() {
            overlay.configure(light, &self.config.borrow().settings, cover);
        }
    }

    pub(super) fn close_overlay(&self) {
        if let Some(overlay) = self.overlay.borrow_mut().take() {
            overlay.hide();
            overlay.native.finish_transition();
        }
    }

    /// Follow the control colour, which can come from the album artwork.
    pub(super) fn update_overlay_accent(&self) {
        if let Some(overlay) = self.overlay.borrow().as_ref() {
            accent::apply(
                &overlay.component.global::<Palette>(),
                &self.config.borrow().settings,
                self.cover_color(),
            );
        }
    }

    /// The flyout already shows these lyrics, or sits where the overlay would.
    fn overlay_blocked(&self) -> bool {
        if !self.flyout.window().is_visible() {
            return false;
        }
        let settings = &self.config.borrow().settings;
        self.flyout.get_lyrics_open() || settings.position == settings.lyrics_overlay_position
    }

    /// Show, update, or fade out the overlay for `song` at playback position
    /// `ms`, which is `None` while paused or without a playback clock.
    /// Returns how soon to call again even if the lyrics don't change.
    pub(super) fn render_overlay(
        &self,
        song: Option<&Arc<Lyrics>>,
        ms: Option<u64>,
    ) -> Option<Duration> {
        let (enabled, hide_fullscreen, monitor_choice) = {
            let settings = &self.config.borrow().settings;
            (
                settings.lyrics_overlay,
                settings.lyrics_overlay_hide_fullscreen,
                settings.monitor,
            )
        };
        if !enabled {
            return None;
        }
        let current = song
            .zip(ms)
            .and_then(|(song, ms)| Some((song, song.overlay_line(ms)?, ms)));
        let Some((song, line, ms)) = current.filter(|_| !self.overlay_blocked()) else {
            if let Some(overlay) = self.overlay.borrow().as_ref() {
                overlay.hide();
            }
            return None;
        };
        if self.overlay.borrow().is_none() {
            if self.overlay_error.get() {
                return None;
            }
            match Overlay::create(&self.backend) {
                Ok(mut overlay) => {
                    overlay.configure(
                        self.light_theme(),
                        &self.config.borrow().settings,
                        self.cover_color(),
                    );
                    *self.overlay.borrow_mut() = Some(overlay);
                }
                Err(error) => {
                    self.overlay_error.set(true);
                    self.tray
                        .notify(&format!("Cannot show lyrics on screen: {error}"));
                    return None;
                }
            }
        }
        let mut slot = self.overlay.borrow_mut();
        let overlay = slot.as_mut()?;
        let visible = overlay.component.window().is_visible();
        let target = if visible {
            overlay.native.monitor()
        } else {
            monitor::target(monitor_choice)
        };
        let recheck = hide_fullscreen.then_some(FULLSCREEN_CHECK);
        if hide_fullscreen && monitor::foreground_fullscreen(target) {
            overlay.hide();
            return recheck;
        }
        overlay.show_line(song, line, ms);
        if !visible {
            overlay
                .native
                .place_passive(target, overlay.position, overlay.margin);
            if let Err(error) = overlay.component.show() {
                drop(slot);
                self.close_overlay();
                self.overlay_error.set(true);
                self.tray
                    .notify(&format!("Cannot show lyrics on screen: {error}"));
                return None;
            }
        }
        recheck
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::{platform, ui::Flyout};
    use windows::Win32::UI::WindowsAndMessaging::{
        GWL_EXSTYLE, GetForegroundWindow, GetLayeredWindowAttributes, GetWindowLongW,
        IsWindowVisible, LAYERED_WINDOW_ATTRIBUTES_FLAGS, WS_EX_NOACTIVATE, WS_EX_TRANSPARENT,
    };

    fn alpha(native: &NativeWindow) -> u8 {
        let mut alpha = 0;
        let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS::default();
        // SAFETY: Reads the attributes of our live layered window into locals.
        unsafe {
            GetLayeredWindowAttributes(native.handle(), None, Some(&mut alpha), Some(&mut flags))
                .unwrap();
        }
        alpha
    }

    fn visible(native: &NativeWindow) -> bool {
        // SAFETY: Read-only query of our live window.
        unsafe { IsWindowVisible(native.handle()) }.as_bool()
    }

    /// Run from `ui::tests`, which owns the process's one native platform,
    /// after the track notification window exists.
    pub(in crate::ui) fn passive_window_fades_in_swaps_lines_and_fades_out(
        backend: &platform::BackendState,
        main: &Flyout,
    ) -> Result<(), Box<dyn std::error::Error>> {
        // The overlay lives alongside a track notification.
        let notification = crate::ui::TrackNotification::new()?;
        let _ = notification.window();
        let mut overlay = Overlay::create(backend)?;
        let notification_native = backend.notification().expect("notification window");
        assert_ne!(overlay.native.handle(), notification_native.handle());
        assert_ne!(overlay.native.handle(), backend.window().unwrap().handle());
        assert!(
            Overlay::create(backend).is_err(),
            "only one overlay at a time"
        );

        let settings = Settings {
            lyrics_overlay: true,
            ..Settings::default()
        };
        overlay.configure(false, &settings, None);
        // Windows' animation setting decides whether fades run, and build
        // servers often turn it off. Check the fading path explicitly here,
        // and the instant one at the end.
        overlay.native.force_animations(true);
        let song = Arc::new(Lyrics::from_lrc(
            "[00:01.00]The first line\n[00:04.00]The second line, which is a fair bit longer than the first one and wraps",
        ));
        overlay.show_line(&song, 0, 1_000);
        assert_eq!(overlay.component.get_first().sung, "The first line");
        assert_eq!(
            overlay.component.get_first().next,
            "The second line, which is a fair bit longer than the first one and wraps"
        );
        let first_height = overlay.height;
        assert!(first_height > 30.0);
        let target = monitor::target(settings.monitor);
        overlay
            .native
            .place_passive(target, overlay.position, overlay.margin);
        overlay.component.show()?;
        assert!(visible(&overlay.native));
        assert!(alpha(&overlay.native) < 255, "fades in from transparent");
        // SAFETY: Read-only queries of windows created on this thread.
        unsafe {
            let style = GetWindowLongW(overlay.native.handle(), GWL_EXSTYLE) as u32;
            let expected = WS_EX_NOACTIVATE | WS_EX_TRANSPARENT;
            assert_eq!(style & expected.0, expected.0);
            assert_ne!(GetForegroundWindow(), overlay.native.handle());
        }
        overlay.native.finish_transition();
        assert_eq!(alpha(&overlay.native), 255);

        // A new line goes into the other slot, so the first can fade out.
        overlay.show_line(&song, 1, 4_000);
        assert!(overlay.component.get_second_active());
        assert_eq!(overlay.component.get_first().sung, "The first line");
        assert!(
            overlay
                .component
                .get_second()
                .sung
                .starts_with("The second line")
        );
        assert!(overlay.height > first_height, "grows for the wrapped line");
        // Re-rendering the same moment changes nothing.
        overlay.show_line(&song, 1, 4_500);
        assert!(overlay.component.get_second_active());

        overlay.hide();
        assert!(!overlay.component.window().is_visible());
        assert!(visible(&overlay.native), "stays on screen while fading out");
        overlay.native.finish_transition();
        assert!(!visible(&overlay.native));
        assert!(!main.window().is_visible());

        // Without animations it appears and disappears at once.
        overlay.native.force_animations(false);
        overlay.component.show()?;
        assert!(visible(&overlay.native));
        assert_eq!(alpha(&overlay.native), 255, "no fade without animations");
        overlay.hide();
        assert!(
            !visible(&overlay.native),
            "hidden at once without animations"
        );

        // Turning the overlay off and on again makes a fresh window.
        drop(overlay);
        let again = Overlay::create(backend)?;
        assert!(!visible(&again.native));
        Ok(())
    }
}
