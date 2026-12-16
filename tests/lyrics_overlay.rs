use media_flyout::ui::{LyricOverlay, LyricSlot, Palette, Style};
use slint::{
    Color, ComponentHandle, LogicalSize, PlatformError,
    platform::{
        Platform, WindowAdapter,
        software_renderer::{MinimalSoftwareWindow, RepaintBufferType},
    },
};
use std::rc::Rc;

struct Headless(Rc<MinimalSoftwareWindow>);
impl Platform for Headless {
    fn create_window_adapter(&self) -> Result<Rc<dyn WindowAdapter>, PlatformError> {
        Ok(self.0.clone())
    }
}

fn slot(sung: &str, word: &str, rest: &str, next: &str) -> LyricSlot {
    LyricSlot {
        sung: sung.into(),
        word: word.into(),
        rest: rest.into(),
        next: next.into(),
    }
}

fn has_colour(overlay: &LyricOverlay, colour: Color) -> bool {
    let pixels = overlay.window().take_snapshot().unwrap();
    pixels
        .as_slice()
        .iter()
        .any(|p| [p.r, p.g, p.b] == [colour.red(), colour.green(), colour.blue()])
}

#[test]
fn colours_sung_words_wraps_long_lines_and_crossfades_between_slots() {
    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Headless(window.clone()))).unwrap();
    let overlay = LyricOverlay::new().unwrap();
    overlay.global::<Style>().set_motion(false);
    let palette = overlay.global::<Palette>();
    // A colour no theme uses, so any pixel of it is the highlighted word.
    let highlight = Color::from_rgb_u8(250, 20, 30);
    palette.set_accent_text(highlight);
    overlay.window().set_size(LogicalSize::new(580., 120.));
    overlay.show().unwrap();

    overlay.set_first(slot("Every ", "word ", "here", ""));
    let one_line = overlay.get_content_height();
    assert!(one_line > 20. && one_line < 60., "{one_line}");
    assert!(
        has_colour(&overlay, highlight),
        "the sung word is highlighted"
    );

    // Markdown in lyrics stays literal and doesn't break the line.
    overlay.set_first(slot("**Every** ", "", "_word_ <u>here</u>", ""));
    assert!(!has_colour(&overlay, highlight), "no word is being sung");
    assert_eq!(overlay.get_content_height(), one_line);

    overlay.set_first(slot("Every word here", "", "", "And the next line"));
    let with_next = overlay.get_content_height();
    assert!(with_next > one_line, "the next line adds a row");
    overlay.set_show_next(false);
    assert_eq!(overlay.get_content_height(), one_line);
    overlay.set_show_next(true);

    let long = "A much longer lyric line that goes on and on until it cannot fit on one row";
    overlay.set_second(slot(long, "", "", ""));
    overlay.set_second_active(true);
    assert!(
        overlay.get_content_height() > one_line + 15.,
        "long lines wrap onto a second row"
    );
    // Only the active slot is visible once the crossfade settles.
    overlay.set_second(slot("", "Sung", "", ""));
    assert!(has_colour(&overlay, highlight));
    overlay.set_second_active(false);
    assert!(!has_colour(&overlay, highlight));
}
