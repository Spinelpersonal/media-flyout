//! A modeless Windows settings dialog. Dialog units scale with the system font.
//!
//! Settings are grouped into titled sections on pages chosen from a sidebar,
//! so the dialog is only as tall as its longest page. Every page's controls
//! exist from the start and are shown or hidden, so saving, resetting and
//! validation cover all pages. Inputs that do not apply to the current choices
//! are disabled, errors are shown inline next to the buttons, and the dialog
//! follows the flyout's light or dark theme.
use super::dialog::{BUTTON, COMBO, EDIT, LABEL, LISTBOX, Template};
use crate::{
    config::{
        ControlColorMode, GlassMode, Monitor, Position, READABLE_ACRYLIC_TRANSPARENCY, Settings,
        Theme, format_hex_color, parse_hex_color,
    },
    hotkey::Shortcut,
};
use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};
use windows::{
    Win32::{
        Foundation::{COLORREF, HWND, LPARAM, LRESULT, RECT, SIZE, WPARAM},
        Graphics::{
            Dwm::{DWMWA_USE_IMMERSIVE_DARK_MODE, DwmSetWindowAttribute},
            Gdi::{
                COLOR_BTNFACE, COLOR_WINDOW, COLOR_WINDOWTEXT, CreateFontIndirectW,
                CreateRoundRectRgn, CreateSolidBrush, DT_CALCRECT, DT_HIDEPREFIX, DT_NOPREFIX,
                DT_SINGLELINE, DT_VCENTER, DeleteObject, DrawFocusRect, DrawTextW, FW_SEMIBOLD,
                FillRect, FillRgn, GetObjectW, GetSysColor, GetSysColorBrush, HBRUSH, HDC, HFONT,
                InvalidateRect, LOGFONTW, RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME, RDW_INVALIDATE,
                RedrawWindow, SYS_COLOR_INDEX, SelectObject, SetBkColor, SetBkMode, SetTextColor,
                TRANSPARENT,
            },
        },
        UI::{
            Controls::{
                self as cc,
                Dialogs::{CC_FULLOPEN, CC_RGBINIT, CHOOSECOLORW, ChooseColorW},
            },
            Input::KeyboardAndMouse::{
                EnableWindow, GetKeyState, IsWindowEnabled, VIRTUAL_KEY, VK_CONTROL, VK_ESCAPE,
                VK_LCONTROL, VK_LMENU, VK_LSHIFT, VK_LWIN, VK_MENU, VK_NEXT, VK_PRIOR, VK_RCONTROL,
                VK_RETURN, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SHIFT, VK_TAB,
            },
            Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
            WindowsAndMessaging::*,
        },
    },
    core::{BOOL, PCWSTR, w},
};

type Changes = Vec<(&'static str, toml_edit::Value)>;
type Save = Box<dyn Fn(Changes) -> Result<(), String>>;

/// A setting's value as shown by its control, compared against the saved
/// value to find what changed.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Value {
    Text(String),
    Number(u16),
    Flag(bool),
}

impl From<Value> for toml_edit::Value {
    fn from(value: Value) -> Self {
        match value {
            Value::Text(text) => text.into(),
            Value::Number(n) => i64::from(n).into(),
            Value::Flag(b) => b.into(),
        }
    }
}

enum Kind {
    /// Records the keys pressed while it has focus.
    Shortcut,
    /// Editable list of the media apps currently playing.
    App,
    Number {
        min: u16,
        max: u16,
        unit: &'static str,
    },
    Percent,
    Choice(&'static [(&'static str, &'static str)]),
    Colour,
    Check,
}

struct Field {
    key: &'static str,
    label: &'static str,
    kind: Kind,
    /// Short grey note under the input. Empty for none.
    hint: &'static str,
}

const fn field(key: &'static str, label: &'static str, kind: Kind) -> Field {
    hinted(key, label, kind, "")
}

const fn hinted(key: &'static str, label: &'static str, kind: Kind, hint: &'static str) -> Field {
    Field {
        key,
        label,
        kind,
        hint,
    }
}

struct Section {
    title: &'static str,
    /// Index into [`PAGES`].
    page: usize,
    fields: &'static [Field],
}

/// Sidebar entries, in order.
const PAGES: &[&str] = &["General", "Media", "Appearance", "Notifications", "Lyrics"];

const POSITIONS: &[(&str, &str)] = &[
    ("Top centre", "top-center"),
    ("Top left", "top-left"),
    ("Top right", "top-right"),
    ("Bottom centre", "bottom-center"),
    ("Bottom left", "bottom-left"),
    ("Bottom right", "bottom-right"),
];

const READABILITY_WARNING: &str = "Text may be hard to read";

/// Sections in tab order, grouped by page.
const SECTIONS: &[Section] = &[
    Section {
        title: "Opening and closing",
        page: 0,
        fields: &[
            hinted(
                "shortcut",
                "Keyboard shortcut",
                Kind::Shortcut,
                "Click, then press the new keys",
            ),
            hinted(
                "dismiss_after_seconds",
                "Auto-hide after",
                Kind::Number {
                    min: 0,
                    max: 600,
                    unit: "seconds",
                },
                "0 keeps the flyout open",
            ),
            field(
                "open_on_hover",
                "Open by pointing at the top centre of the screen",
                Kind::Check,
            ),
            field(
                "dismiss_on_outside_click",
                "Close when clicking outside the flyout",
                Kind::Check,
            ),
            field("autostart", "Start with Windows", Kind::Check),
        ],
    },
    Section {
        title: "Placement",
        page: 0,
        fields: &[
            field("position", "Position", Kind::Choice(POSITIONS)),
            field(
                "monitor",
                "Monitor",
                Kind::Choice(&[
                    ("Active window's", "active"),
                    ("Mouse pointer's", "cursor"),
                    ("Primary monitor", "primary"),
                ]),
            ),
            field(
                "margin",
                "Edge margin",
                Kind::Number {
                    min: 0,
                    max: 256,
                    unit: "px",
                },
            ),
        ],
    },
    Section {
        title: "Media apps",
        page: 1,
        fields: &[
            hinted(
                "preferred_app",
                "Preferred app",
                Kind::App,
                "Leave empty to choose automatically",
            ),
            field(
                "remember_preferred_app",
                "Remember the app I pick in the flyout",
                Kind::Check,
            ),
            field(
                "listening_history",
                "Keep a local listening history",
                Kind::Check,
            ),
        ],
    },
    Section {
        title: "Discord",
        page: 1,
        fields: &[
            field(
                "discord_presence",
                "Show what I'm playing on my Discord profile",
                Kind::Check,
            ),
            field(
                "discord_skip_spotify",
                "Skip Spotify and Spotifast (own Discord status)",
                Kind::Check,
            ),
            field(
                "discord_covers",
                "Look up album covers on Apple's iTunes Search",
                Kind::Check,
            ),
        ],
    },
    Section {
        title: "Appearance",
        page: 2,
        fields: &[
            field(
                "theme",
                "Theme",
                Kind::Choice(&[
                    ("Dark", "dark"),
                    ("Light", "light"),
                    ("Match Windows", "system"),
                ]),
            ),
            field(
                "glass",
                "Background",
                Kind::Choice(&[("Solid", "off"), ("Acrylic glass", "acrylic")]),
            ),
            hinted(
                "acrylic_transparency",
                "See-through",
                Kind::Percent,
                READABILITY_WARNING,
            ),
            field(
                "control_color_mode",
                "Control colour",
                Kind::Choice(&[
                    ("Neutral grey", "default"),
                    ("From the artwork", "artwork"),
                    ("Custom", "custom"),
                ]),
            ),
            field("custom_control_color", "Custom colour", Kind::Colour),
            field("animations", "Animate opening and closing", Kind::Check),
            field("show_progress", "Show playback progress", Kind::Check),
            field("show_visualizer", "Show audio spectrum", Kind::Check),
        ],
    },
    Section {
        title: "Track-change notifications",
        page: 3,
        fields: &[
            field(
                "notifications_enabled",
                "Show a notification when a track starts",
                Kind::Check,
            ),
            field(
                "notification_seconds",
                "Show for",
                Kind::Number {
                    min: 1,
                    max: 60,
                    unit: "seconds",
                },
            ),
            field("notification_position", "Position", Kind::Choice(POSITIONS)),
            field(
                "notification_hide_fullscreen",
                "Hide over full-screen apps",
                Kind::Check,
            ),
        ],
    },
    Section {
        title: "On-screen lyrics",
        page: 4,
        fields: &[
            field(
                "lyrics_overlay",
                "Show the line being sung on screen",
                Kind::Check,
            ),
            field(
                "lyrics_overlay_position",
                "Position",
                Kind::Choice(POSITIONS),
            ),
            field(
                "lyrics_overlay_size",
                "Text size",
                Kind::Choice(&[("Small", "small"), ("Medium", "medium"), ("Large", "large")]),
            ),
            field(
                "lyrics_overlay_next_line",
                "Show the next line underneath",
                Kind::Check,
            ),
            field(
                "lyrics_overlay_hide_fullscreen",
                "Hide over full-screen apps",
                Kind::Check,
            ),
        ],
    },
];

/// Settings that only apply while another setting has a given value.
const DEPENDENCIES: &[(&str, &str, &str)] = &[
    ("acrylic_transparency", "glass", "acrylic"),
    ("custom_control_color", "control_color_mode", "custom"),
    ("notification_seconds", "notifications_enabled", "true"),
    ("notification_position", "notifications_enabled", "true"),
    (
        "notification_hide_fullscreen",
        "notifications_enabled",
        "true",
    ),
    ("discord_skip_spotify", "discord_presence", "true"),
    ("discord_covers", "discord_presence", "true"),
    ("lyrics_overlay_position", "lyrics_overlay", "true"),
    ("lyrics_overlay_size", "lyrics_overlay", "true"),
    ("lyrics_overlay_next_line", "lyrics_overlay", "true"),
    ("lyrics_overlay_hide_fullscreen", "lyrics_overlay", "true"),
];

fn initial(s: &Settings, key: &str) -> Value {
    let position = |p| {
        Value::Text(
            match p {
                Position::TopCenter => "top-center",
                Position::TopLeft => "top-left",
                Position::TopRight => "top-right",
                Position::BottomCenter => "bottom-center",
                Position::BottomLeft => "bottom-left",
                Position::BottomRight => "bottom-right",
            }
            .into(),
        )
    };
    let text = |t: &str| Value::Text(t.into());
    match key {
        "shortcut" => text(&s.shortcut),
        "dismiss_after_seconds" => Value::Number(s.dismiss_after_seconds),
        "open_on_hover" => Value::Flag(s.open_on_hover),
        "dismiss_on_outside_click" => Value::Flag(s.dismiss_on_outside_click),
        "autostart" => Value::Flag(s.autostart),
        "position" => position(s.position),
        "monitor" => text(match s.monitor {
            Monitor::Active => "active",
            Monitor::Cursor => "cursor",
            Monitor::Primary => "primary",
        }),
        "margin" => Value::Number(s.margin),
        "preferred_app" => text(s.preferred_app.as_deref().unwrap_or_default()),
        "remember_preferred_app" => Value::Flag(s.remember_preferred_app),
        "listening_history" => Value::Flag(s.listening_history),
        "theme" => text(match s.theme {
            Theme::Dark => "dark",
            Theme::Light => "light",
            Theme::System => "system",
        }),
        "glass" => text(match s.glass {
            GlassMode::Off => "off",
            GlassMode::Acrylic => "acrylic",
        }),
        "acrylic_transparency" => Value::Number(s.acrylic_transparency.into()),
        "control_color_mode" => text(match s.control_color_mode {
            ControlColorMode::Default => "default",
            ControlColorMode::Artwork => "artwork",
            ControlColorMode::Custom => "custom",
        }),
        "custom_control_color" => Value::Text(format_hex_color(s.custom_control_color)),
        "animations" => Value::Flag(s.animations),
        "show_progress" => Value::Flag(s.show_progress),
        "show_visualizer" => Value::Flag(s.show_visualizer),
        "notifications_enabled" => Value::Flag(s.notifications_enabled),
        "notification_seconds" => Value::Number(s.notification_seconds),
        "notification_position" => position(s.notification_position),
        "notification_hide_fullscreen" => Value::Flag(s.notification_hide_fullscreen),
        "discord_presence" => Value::Flag(s.discord_presence),
        "discord_skip_spotify" => Value::Flag(s.discord_skip_spotify),
        "discord_covers" => Value::Flag(s.discord_covers),
        "lyrics_overlay" => Value::Flag(s.lyrics_overlay),
        "lyrics_overlay_position" => position(s.lyrics_overlay_position),
        "lyrics_overlay_size" => text(s.lyrics_overlay_size.name()),
        "lyrics_overlay_next_line" => Value::Flag(s.lyrics_overlay_next_line),
        "lyrics_overlay_hide_fullscreen" => Value::Flag(s.lyrics_overlay_hide_fullscreen),
        _ => unreachable!("unknown settings field {key}"),
    }
}

fn theme_is_dark(theme: &str) -> bool {
    match theme {
        "light" => false,
        "system" => !super::settings::system_light_theme(),
        _ => true,
    }
}

// Control IDs. Each field owns one ID per part, offset by its index.
const MAIN: i32 = 100;
const CAPTION: i32 = 200;
/// Unit text, percentage readout or colour swatch.
const EXTRA: i32 = 300;
/// The colour field's picker button.
const PICK: i32 = 400;
const HINT: i32 = 500;
const SPIN: i32 = 600;
/// Section headings, offset by section index.
const HEADING: i32 = 700;
const STATUS: i32 = 91;
const RESET: i32 = 92;
const APPLY: i32 = 93;
const SEPARATOR: i32 = 94;
const NAV: i32 = 95;

// Layout in dialog units.
const MARGIN: u16 = 12;
const NAV_X: u16 = 8;
const NAV_WIDTH: u16 = 84;
/// Height of one sidebar entry.
const NAV_ITEM: i32 = 18;
const CONTENT_X: u16 = NAV_X + NAV_WIDTH + 12;
const COLUMN_WIDTH: u16 = 230;
const WIDTH: u16 = CONTENT_X + COLUMN_WIDTH + MARGIN;
const INPUT_X: u16 = 88;
const INPUT_WIDTH: u16 = COLUMN_WIDTH - INPUT_X;
const BUTTON_WIDTH: u16 = 54;
/// Matches the height of a drop-down list in the dialog font.
const CONTROL_HEIGHT: u16 = 11;

const TRACKBAR: &str = "msctls_trackbar32";
const UPDOWN: &str = "msctls_updown32";
const TBM_GETPOS: u32 = WM_USER;
// Static control styles; their constants live in an unrelated windows crate module.
const SS_RIGHT: u32 = 0x2;
const SS_NOPREFIX: u32 = 0x80;

fn class(name: &str) -> impl Iterator<Item = u16> + '_ {
    name.encode_utf16().chain(Some(0))
}

fn template() -> Vec<u32> {
    let mut t = Template::new("Media Flyout settings", WIDTH);
    // Pages share one content area; the dialog fits the longest.
    let mut bottoms = [8u16; PAGES.len()];
    let height = page_height();
    t.item(
        NAV as u16,
        LISTBOX,
        "",
        [NAV_X, 8, NAV_WIDTH, height - 8],
        WS_TABSTOP.0
            | (LBS_OWNERDRAWFIXED | LBS_HASSTRINGS | LBS_NOTIFY | LBS_NOINTEGRALHEIGHT) as u32,
    );
    let mut index = 0;
    for (number, section) in SECTIONS.iter().enumerate() {
        let x = CONTENT_X;
        let y = &mut bottoms[section.page];
        if *y > 8 {
            *y += 10;
        }
        t.item(
            (HEADING + number as i32) as u16,
            LABEL,
            section.title,
            [x, *y, COLUMN_WIDTH, 10],
            0,
        );
        *y += 16;
        for field in section.fields {
            layout_field(&mut t, index, field, x, y);
            index += 1;
        }
    }
    debug_assert_eq!(bottoms.into_iter().max(), Some(height));
    let mut y = height + 4;
    t.item(
        STATUS as u16,
        LABEL,
        "",
        [MARGIN, y, WIDTH - 2 * MARGIN, 10],
        SS_NOPREFIX,
    );
    y += 15;
    t.item(SEPARATOR as u16, LABEL, "", [0, y, WIDTH, 1], 0);
    y += 8;
    t.item(
        RESET as u16,
        BUTTON,
        "&Reset to defaults",
        [MARGIN, y, 76, 14],
        WS_TABSTOP.0,
    );
    let buttons = [
        (IDOK.0, "Save", BS_DEFPUSHBUTTON as u32),
        (IDCANCEL.0, "Cancel", 0),
        (APPLY, "&Apply", 0),
    ];
    let mut x = WIDTH - MARGIN - 3 * BUTTON_WIDTH - 2 * 6;
    for (id, text, style) in buttons {
        t.item(
            id as u16,
            BUTTON,
            text,
            [x, y, BUTTON_WIDTH, 14],
            WS_TABSTOP.0 | style,
        );
        x += BUTTON_WIDTH + 6;
    }
    t.finish(y + 14 + 8)
}

/// Vertical space a field takes; must match the advances in [`layout_field`].
const fn field_height(field: &Field) -> u16 {
    match field.kind {
        Kind::Check => 14,
        _ if field.hint.is_empty() => 20,
        _ => 26,
    }
}

/// Bottom of the longest page, in dialog units.
fn page_height() -> u16 {
    let mut bottoms = [8u16; PAGES.len()];
    for section in SECTIONS {
        let y = &mut bottoms[section.page];
        if *y > 8 {
            *y += 10;
        }
        *y += 16 + section.fields.iter().map(field_height).sum::<u16>();
    }
    bottoms.into_iter().max().unwrap_or(8)
}

fn layout_field(t: &mut Template, index: usize, field: &Field, x: u16, y: &mut u16) {
    let id = |part: i32| (part + index as i32) as u16;
    let tab = WS_TABSTOP.0;
    if let Kind::Check = field.kind {
        t.item(
            id(MAIN),
            BUTTON,
            field.label,
            [x, *y, COLUMN_WIDTH, 10],
            tab | BS_AUTOCHECKBOX as u32,
        );
        *y += 14;
        return;
    }
    let input = x + INPUT_X;
    t.item(
        id(CAPTION),
        LABEL,
        field.label,
        [x, *y + 2, INPUT_X - 4, 10],
        0,
    );
    let edit = |t: &mut Template, width, style: i32| {
        t.item(
            id(MAIN),
            EDIT,
            "",
            [input, *y, width, CONTROL_HEIGHT],
            tab | WS_BORDER.0 | style as u32,
        );
    };
    match field.kind {
        Kind::Shortcut => edit(t, INPUT_WIDTH, ES_AUTOHSCROLL),
        Kind::App => t.item(
            id(MAIN),
            COMBO,
            "",
            [input, *y, INPUT_WIDTH, 120],
            tab | WS_VSCROLL.0 | (CBS_DROPDOWN | CBS_AUTOHSCROLL) as u32,
        ),
        Kind::Choice(_) => t.item(
            id(MAIN),
            COMBO,
            "",
            [input, *y, INPUT_WIDTH, 120],
            tab | WS_VSCROLL.0 | CBS_DROPDOWNLIST as u32,
        ),
        Kind::Number { unit, .. } => {
            edit(t, 44, ES_NUMBER);
            // Auto-buddied to the edit created just before it.
            t.item_with_class(
                id(SPIN),
                class(UPDOWN),
                "",
                [0, 0, 0, 0],
                cc::UDS_AUTOBUDDY
                    | cc::UDS_SETBUDDYINT
                    | cc::UDS_ALIGNRIGHT
                    | cc::UDS_ARROWKEYS
                    | cc::UDS_NOTHOUSANDS
                    | cc::UDS_HOTTRACK,
            );
            t.item(id(EXTRA), LABEL, unit, [input + 48, *y + 2, 60, 10], 0);
        }
        Kind::Percent => {
            t.item_with_class(
                id(MAIN),
                class(TRACKBAR),
                "",
                [input - 3, *y - 1, INPUT_WIDTH - 26, 14],
                tab | cc::TBS_NOTICKS | cc::TBS_BOTH,
            );
            t.item(
                id(EXTRA),
                LABEL,
                "",
                [input + INPUT_WIDTH - 24, *y + 2, 24, 10],
                SS_RIGHT,
            );
        }
        Kind::Colour => {
            edit(t, 56, ES_AUTOHSCROLL);
            t.item(
                id(EXTRA),
                LABEL,
                "",
                [input + 60, *y, 14, CONTROL_HEIGHT],
                WS_BORDER.0,
            );
            t.item(
                id(PICK),
                BUTTON,
                "C&hoose…",
                [input + 78, *y, INPUT_WIDTH - 78, CONTROL_HEIGHT],
                tab,
            );
        }
        Kind::Check => unreachable!(),
    }
    *y += 20;
    if !field.hint.is_empty() {
        t.item(
            id(HINT),
            LABEL,
            field.hint,
            [input, *y - 7, INPUT_WIDTH, 10],
            0,
        );
        *y += 6;
    }
}

struct Palette {
    background: COLORREF,
    control: COLORREF,
    text: COLORREF,
    muted: COLORREF,
    error: COLORREF,
    warning: COLORREF,
    line: COLORREF,
}

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF {
    COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16)
}

fn palette(dark: bool) -> Palette {
    if dark {
        Palette {
            background: rgb(32, 32, 32),
            control: rgb(45, 45, 45),
            text: rgb(255, 255, 255),
            muted: rgb(157, 157, 157),
            error: rgb(255, 153, 164),
            warning: rgb(252, 225, 0),
            line: rgb(64, 64, 64),
        }
    } else {
        // SAFETY: GetSysColor only reads the current system colour table.
        let system = |index: SYS_COLOR_INDEX| COLORREF(unsafe { GetSysColor(index) });
        Palette {
            background: system(COLOR_BTNFACE),
            control: system(COLOR_WINDOW),
            text: system(COLOR_WINDOWTEXT),
            muted: rgb(96, 96, 96),
            error: rgb(196, 43, 28),
            warning: rgb(157, 93, 0),
            line: rgb(213, 213, 213),
        }
    }
}

/// GDI objects owned by the dialog and released when it closes.
#[derive(Default)]
struct Paint {
    background: Option<HBRUSH>,
    control: Option<HBRUSH>,
    swatch: Option<HBRUSH>,
    line: Option<HBRUSH>,
    heading: Option<HFONT>,
}

fn delete(object: Option<impl Into<windows::Win32::Graphics::Gdi::HGDIOBJ>>) {
    if let Some(object) = object {
        // SAFETY: The object was created by this dialog and is no longer selected.
        unsafe {
            let _ = DeleteObject(object.into());
        }
    }
}

impl Drop for Paint {
    fn drop(&mut self) {
        delete(self.background.take());
        delete(self.control.take());
        delete(self.swatch.take());
        delete(self.line.take());
        delete(self.heading.take());
    }
}

struct Invalid {
    index: Option<usize>,
    message: String,
}

struct Dialog {
    hwnd: Cell<HWND>,
    fields: Vec<&'static Field>,
    /// The page each field is on, by index.
    field_pages: Vec<usize>,
    /// The page on show.
    page: Cell<usize>,
    /// The saved value of each field, by index.
    baseline: RefCell<Vec<Value>>,
    /// App IDs of the media sessions open when the dialog was created.
    apps: Vec<String>,
    save: Save,
    dark: Cell<bool>,
    status_is_error: Cell<bool>,
    paint: RefCell<Paint>,
    custom_colours: RefCell<[COLORREF; 16]>,
}
thread_local! { static OPEN: RefCell<Option<Rc<Dialog>>> = const { RefCell::new(None) }; }

pub fn open_settings(
    settings: &Settings,
    apps: &[String],
    save: impl Fn(Changes) -> Result<(), String> + 'static,
) -> windows::core::Result<()> {
    let hwnd = create_dialog(settings, apps, save)?;
    // SAFETY: the returned dialog belongs to this UI thread.
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
    Ok(())
}

fn create_dialog(
    settings: &Settings,
    apps: &[String],
    save: impl Fn(Changes) -> Result<(), String> + 'static,
) -> windows::core::Result<HWND> {
    if let Some(dialog) = OPEN.with_borrow(Clone::clone) {
        return Ok(dialog.hwnd.get());
    }
    let fields: Vec<_> = SECTIONS.iter().flat_map(|s| s.fields).collect();
    let field_pages = SECTIONS
        .iter()
        .flat_map(|s| s.fields.iter().map(|_| s.page))
        .collect();
    let baseline = fields.iter().map(|f| initial(settings, f.key)).collect();
    let mut apps: Vec<String> = apps.iter().filter(|a| !a.is_empty()).cloned().collect();
    apps.sort_by_key(|a| a.to_lowercase());
    apps.dedup();
    let layout = template();
    OPEN.set(Some(Rc::new(Dialog {
        hwnd: Cell::default(),
        fields,
        field_pages,
        page: Cell::new(0),
        baseline: RefCell::new(baseline),
        apps,
        save: Box::new(save),
        dark: Cell::new(false),
        status_is_error: Cell::new(false),
        paint: RefCell::default(),
        custom_colours: RefCell::new([rgb(255, 255, 255); 16]),
    })));
    // SAFETY: The descriptor and the DWORD-aligned layout outlive both calls.
    let hwnd = unsafe {
        let _ = cc::InitCommonControlsEx(&cc::INITCOMMONCONTROLSEX {
            dwSize: size_of::<cc::INITCOMMONCONTROLSEX>() as u32,
            dwICC: cc::ICC_STANDARD_CLASSES | cc::ICC_UPDOWN_CLASS | cc::ICC_BAR_CLASSES,
        });
        CreateDialogIndirectParamW(
            None,
            layout.as_ptr().cast(),
            None,
            Some(dialog_proc),
            LPARAM(0),
        )
    };
    if hwnd.is_err() {
        OPEN.take();
    }
    hwnd
}

pub(super) fn handle_message(message: &MSG) -> bool {
    let Some(dialog) = OPEN.with_borrow(Clone::clone) else {
        return false;
    };
    let hwnd = dialog.hwnd.get();
    // SAFETY: the HWND and queued message belong to this thread.
    let ours = message.hwnd == hwnd || unsafe { IsChild(hwnd, message.hwnd).as_bool() };
    if ours
        && message.message == WM_KEYDOWN
        && let Some(step) = page_step(message.wParam.0 as u16)
    {
        // The shortcut recorder keeps every combination for itself.
        let recording = dialog
            .control(MAIN + dialog.index("shortcut") as i32)
            .is_some_and(|edit| edit == message.hwnd);
        if !recording {
            let count = PAGES.len() as isize;
            let page = (dialog.page.get() as isize + step).rem_euclid(count);
            dialog.show_page(page as usize);
            return true;
        }
    }
    // SAFETY: the HWND and queued message belong to this thread.
    unsafe { IsDialogMessageW(hwnd, message).as_bool() }
}

/// Ctrl+Tab and Ctrl+Page Down move to the next page, as in tabbed dialogs;
/// with Shift, or Ctrl+Page Up, to the previous one.
fn page_step(key: u16) -> Option<isize> {
    if !is_down(VK_CONTROL) || is_down(VK_MENU) {
        return None;
    }
    match VIRTUAL_KEY(key) {
        VK_TAB if is_down(VK_SHIFT) => Some(-1),
        VK_TAB | VK_NEXT => Some(1),
        VK_PRIOR => Some(-1),
        _ => None,
    }
}

fn send(hwnd: HWND, id: i32, msg: u32, w: usize, l: isize) -> isize {
    // SAFETY: callers use standard dialog controls and synchronous messages.
    unsafe { SendDlgItemMessageW(hwnd, id, msg, WPARAM(w), LPARAM(l)).0 }
}

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(Some(0)).collect()
}

fn set_text(hwnd: HWND, id: i32, text: &str) {
    // SAFETY: The control belongs to the live dialog and the string is null terminated.
    unsafe {
        let _ = SetDlgItemTextW(hwnd, id, PCWSTR(wide(text).as_ptr()));
    }
}

fn window_text(window: HWND) -> String {
    // SAFETY: The buffer is sized from the control's text length plus a null.
    unsafe {
        let mut buf = vec![0; GetWindowTextLengthW(window) as usize + 1];
        let n = GetWindowTextW(window, &mut buf) as usize;
        String::from_utf16_lossy(&buf[..n])
    }
}

fn is_down(key: VIRTUAL_KEY) -> bool {
    // SAFETY: GetKeyState only reads this thread's keyboard state.
    unsafe { GetKeyState(key.0.into()) < 0 }
}

impl Dialog {
    fn control(&self, id: i32) -> Option<HWND> {
        // SAFETY: Looks up a child of the live dialog on this thread.
        unsafe { GetDlgItem(Some(self.hwnd.get()), id).ok() }
    }

    fn index(&self, key: &str) -> usize {
        self.fields
            .iter()
            .position(|field| field.key == key)
            .expect("known settings field")
    }

    #[cfg(test)]
    fn field_id(&self, key: &str) -> i32 {
        MAIN + self.index(key) as i32
    }

    /// Which field, and which of its parts, a control ID belongs to.
    fn part(&self, id: i32) -> Option<(i32, usize)> {
        [MAIN, CAPTION, EXTRA, PICK, HINT, SPIN]
            .into_iter()
            .find(|base| (*base..*base + self.fields.len() as i32).contains(&id))
            .map(|base| (base, (id - base) as usize))
    }

    fn is_enabled(&self, index: usize) -> bool {
        self.control(MAIN + index as i32).is_some_and(|control| {
            // SAFETY: Reads the state of our own control.
            unsafe { IsWindowEnabled(control).as_bool() }
        })
    }

    fn text(&self, index: usize) -> String {
        self.control(MAIN + index as i32)
            .map(window_text)
            .unwrap_or_default()
            .trim()
            .to_owned()
    }

    /// The value the user has entered, validated for saving.
    fn read(&self, index: usize) -> Result<Value, String> {
        let hwnd = self.hwnd.get();
        let id = MAIN + index as i32;
        Ok(match self.fields[index].kind {
            Kind::Check => {
                Value::Flag(send(hwnd, id, BM_GETCHECK, 0, 0) == cc::BST_CHECKED.0 as isize)
            }
            Kind::Choice(items) => {
                let selected = send(hwnd, id, CB_GETCURSEL, 0, 0);
                let item = usize::try_from(selected).ok().and_then(|i| items.get(i));
                Value::Text(item.ok_or("Choose an option from the list.")?.1.into())
            }
            Kind::Percent => Value::Number(send(hwnd, id, TBM_GETPOS, 0, 0) as u16),
            Kind::Number { min, max, .. } => Value::Number(
                self.text(index)
                    .parse::<u16>()
                    .ok()
                    .filter(|n| (min..=max).contains(n))
                    .ok_or_else(|| format!("Enter a whole number from {min} to {max}."))?,
            ),
            Kind::Shortcut => {
                let text = self.text(index);
                text.parse::<Shortcut>()?;
                Value::Text(text)
            }
            Kind::Colour => Value::Text(format_hex_color(parse_hex_color(&self.text(index))?)),
            Kind::App => {
                let text = self.text(index);
                if text.len() > 512 || text.chars().any(char::is_control) {
                    return Err("Enter an application ID of up to 512 bytes.".into());
                }
                Value::Text(text)
            }
        })
    }

    fn write(&self, index: usize, value: &Value) {
        let hwnd = self.hwnd.get();
        let id = MAIN + index as i32;
        match (&self.fields[index].kind, value) {
            (Kind::Check, Value::Flag(on)) => {
                send(hwnd, id, BM_SETCHECK, usize::from(*on), 0);
            }
            (Kind::Choice(items), Value::Text(value)) => {
                let index = items.iter().position(|item| item.1 == value);
                send(hwnd, id, CB_SETCURSEL, index.unwrap_or(usize::MAX), 0);
            }
            (Kind::Percent, Value::Number(n)) => {
                send(hwnd, id, cc::TBM_SETPOS, 1, *n as isize);
            }
            (Kind::Number { .. }, Value::Number(n)) => set_text(hwnd, id, &n.to_string()),
            (_, Value::Text(text)) => set_text(hwnd, id, text),
            _ => unreachable!("value does not match its field"),
        }
    }

    /// Changes from the saved settings, by field index. Fields that are
    /// disabled and hold an invalid value are left as they were.
    fn pending(&self) -> Result<Vec<(usize, Value)>, Invalid> {
        let baseline = self.baseline.borrow();
        let mut changes = Vec::new();
        for index in 0..self.fields.len() {
            let value = match self.read(index) {
                Ok(value) => value,
                Err(_) if !self.is_enabled(index) => continue,
                Err(message) => {
                    return Err(Invalid {
                        index: Some(index),
                        message: format!("{}: {message}", self.fields[index].label),
                    });
                }
            };
            if value != baseline[index] {
                changes.push((index, value));
            }
        }
        Ok(changes)
    }

    #[cfg(test)]
    fn changes(&self) -> Result<Changes, String> {
        self.pending()
            .map(|changes| {
                changes
                    .into_iter()
                    .map(|(i, value)| (self.fields[i].key, value.into()))
                    .collect()
            })
            .map_err(|invalid| invalid.message)
    }

    fn current_text(&self, key: &str) -> Option<String> {
        match self.read(self.index(key)) {
            Ok(Value::Text(text)) => Some(text),
            Ok(Value::Flag(on)) => Some(on.to_string()),
            _ => None,
        }
    }

    fn set_status(&self, text: &str, error: bool) {
        self.status_is_error.set(error);
        set_text(self.hwnd.get(), STATUS, text);
    }

    fn invalidate(&self, id: i32) {
        if let Some(control) = self.control(id) {
            // SAFETY: Repaints our own control.
            unsafe {
                let _ = InvalidateRect(Some(control), None, true);
            }
        }
    }

    /// Bring every derived part of the form up to date with the inputs:
    /// disabled dependents, the percentage readout, the colour swatch and
    /// whether Apply has anything to save.
    fn refresh(&self) {
        let hwnd = self.hwnd.get();
        for (key, parent, value) in DEPENDENCIES {
            let enabled = self.current_text(parent).as_deref() == Some(*value);
            let index = self.index(key);
            for part in [MAIN, PICK, SPIN] {
                if let Some(control) = self.control(part + index as i32) {
                    // SAFETY: Enables our own control.
                    unsafe {
                        let _ = EnableWindow(control, enabled);
                    }
                }
            }
            for part in [CAPTION, EXTRA, HINT] {
                self.invalidate(part + index as i32);
            }
        }

        let percent = self.index("acrylic_transparency");
        let value = send(hwnd, MAIN + percent as i32, TBM_GETPOS, 0, 0);
        set_text(hwnd, EXTRA + percent as i32, &format!("{value}%"));
        let warn = value > READABLE_ACRYLIC_TRANSPARENCY.into()
            && self.is_enabled(percent)
            && self.field_pages[percent] == self.page.get();
        if let Some(warning) = self.control(HINT + percent as i32) {
            // SAFETY: Shows or hides our own static control.
            unsafe {
                let _ = ShowWindow(warning, if warn { SW_SHOWNA } else { SW_HIDE });
            }
        }

        let colour = self.index("custom_control_color");
        if let Ok([r, g, b]) = parse_hex_color(&self.text(colour)) {
            // SAFETY: Creates a brush owned and later deleted by Paint.
            let brush = unsafe { CreateSolidBrush(rgb(r, g, b)) };
            delete(self.paint.borrow_mut().swatch.replace(brush));
            self.invalidate(EXTRA + colour as i32);
        }

        let unchanged = matches!(self.pending(), Ok(changes) if changes.is_empty());
        if let Some(apply) = self.control(APPLY) {
            // SAFETY: Enables our own button.
            unsafe {
                let _ = EnableWindow(apply, !unchanged);
            }
        }
    }

    #[cfg(test)]
    fn readability_warning_visible(&self) -> bool {
        let id = HINT + self.index("acrylic_transparency") as i32;
        // SAFETY: Reads the style of our own dialog's control.
        self.control(id).is_some_and(|warning| unsafe {
            GetWindowLongW(warning, GWL_STYLE) as u32 & WS_VISIBLE.0 != 0
        })
    }

    fn initialize(&self, hwnd: HWND) {
        self.hwnd.set(hwnd);
        for (index, field) in self.fields.iter().enumerate() {
            let id = MAIN + index as i32;
            match field.kind {
                Kind::Choice(items) => {
                    for (name, _) in items {
                        send(hwnd, id, CB_ADDSTRING, 0, wide(name).as_ptr() as isize);
                    }
                }
                Kind::App => {
                    let current = self.text_value(index);
                    let mut apps = self.apps.clone();
                    if !current.is_empty() && !apps.contains(&current) {
                        apps.insert(0, current);
                    }
                    for app in apps {
                        send(hwnd, id, CB_ADDSTRING, 0, wide(&app).as_ptr() as isize);
                    }
                    send(hwnd, id, CB_LIMITTEXT, 512, 0);
                    send(
                        hwnd,
                        id,
                        cc::CB_SETCUEBANNER,
                        0,
                        w!("Automatic").as_ptr() as isize,
                    );
                }
                Kind::Number { min, max, .. } => {
                    send(
                        hwnd,
                        SPIN + index as i32,
                        cc::UDM_SETRANGE32,
                        min.into(),
                        max as isize,
                    );
                }
                Kind::Percent => {
                    send(hwnd, id, cc::TBM_SETRANGEMIN, 0, 0);
                    send(hwnd, id, cc::TBM_SETRANGEMAX, 1, 100);
                    send(hwnd, id, cc::TBM_SETPAGESIZE, 0, 10);
                    send(hwnd, id, cc::TBM_SETLINESIZE, 0, 1);
                }
                Kind::Shortcut => {
                    if let Some(edit) = self.control(id) {
                        // SAFETY: The subclass is removed when the edit is destroyed.
                        unsafe {
                            let _ = SetWindowSubclass(edit, Some(shortcut_proc), 1, 0);
                        }
                    }
                }
                Kind::Colour | Kind::Check => {}
            }
        }
        let baseline = self.baseline.borrow().clone();
        for (index, value) in baseline.iter().enumerate() {
            self.write(index, value);
        }
        for page in PAGES {
            send(hwnd, NAV, LB_ADDSTRING, 0, wide(page).as_ptr() as isize);
        }
        self.update_fonts();
        self.set_dark(theme_is_dark(&self.text_value(self.index("theme"))));
        self.show_page(0);
    }

    /// Show one page's headings and fields and hide the rest. Hidden controls
    /// drop out of Tab order, but keep their values for saving.
    fn show_page(&self, page: usize) {
        self.page.set(page);
        let hwnd = self.hwnd.get();
        if send(hwnd, NAV, LB_GETCURSEL, 0, 0) != page as isize {
            send(hwnd, NAV, LB_SETCURSEL, page, 0);
        }
        let show = |id: i32, visible: bool| {
            if let Some(control) = self.control(id) {
                // SAFETY: Shows or hides our own control.
                unsafe {
                    let _ = ShowWindow(control, if visible { SW_SHOWNA } else { SW_HIDE });
                }
            }
        };
        for (number, section) in SECTIONS.iter().enumerate() {
            show(HEADING + number as i32, section.page == page);
        }
        for (index, field_page) in self.field_pages.iter().enumerate() {
            for part in [MAIN, CAPTION, EXTRA, PICK, HINT, SPIN] {
                show(part + index as i32, *field_page == page);
            }
        }
        // Applies the readability warning's own condition.
        self.refresh();
    }

    /// Paint a sidebar entry: a rounded highlight with an accent bar marks the
    /// current page, as in Windows Settings.
    fn draw_nav(&self, item: &cc::DRAWITEMSTRUCT) {
        let Some(title) = PAGES.get(item.itemID as usize) else {
            return;
        };
        let dark = self.dark.get();
        let colours = palette(dark);
        let (selection, accent) = if dark {
            (colours.control, rgb(76, 194, 255))
        } else {
            (rgb(222, 222, 222), rgb(0, 95, 184))
        };
        let rc = item.rcItem;
        let height = rc.bottom - rc.top;
        let hdc = item.hDC;
        // SAFETY: Painting happens on the device context supplied with this
        // WM_DRAWITEM. Brushes and the region are deleted, and the original
        // font restored, before returning.
        unsafe {
            FillRect(hdc, &rc, self.background());
            if item.itemState.0 & cc::ODS_SELECTED.0 != 0 {
                let inset = (height / 10).max(1);
                let radius = height / 4;
                let region = CreateRoundRectRgn(
                    rc.left,
                    rc.top + inset,
                    rc.right + 1,
                    rc.bottom - inset + 1,
                    radius,
                    radius,
                );
                let brush = CreateSolidBrush(selection);
                let _ = FillRgn(hdc, region, brush);
                delete(Some(brush));
                delete(Some(region));
                let bar_height = height * 2 / 5;
                let bar = RECT {
                    left: rc.left + inset,
                    top: rc.top + (height - bar_height) / 2,
                    right: rc.left + inset + (height / 7).max(2),
                    bottom: rc.top + (height + bar_height) / 2,
                };
                let brush = CreateSolidBrush(accent);
                FillRect(hdc, &bar, brush);
                delete(Some(brush));
            }
            let font = SendMessageW(item.hwndItem, WM_GETFONT, None, None).0;
            let old = SelectObject(hdc, HFONT(font as _).into());
            SetBkMode(hdc, TRANSPARENT);
            SetTextColor(hdc, colours.text);
            let mut label: Vec<u16> = title.encode_utf16().collect();
            let mut text = RECT {
                left: rc.left + height * 2 / 3,
                ..rc
            };
            DrawTextW(
                hdc,
                &mut label,
                &mut text,
                DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
            );
            let ui = SendMessageW(item.hwndItem, WM_QUERYUISTATE, None, None).0 as u32;
            if item.itemState.0 & cc::ODS_FOCUS.0 != 0 && ui & UISF_HIDEFOCUS == 0 {
                let _ = DrawFocusRect(hdc, &rc);
            }
            SelectObject(hdc, old);
        }
    }

    fn text_value(&self, index: usize) -> String {
        match &self.baseline.borrow()[index] {
            Value::Text(text) => text.clone(),
            _ => String::new(),
        }
    }

    fn children(&self) -> Vec<HWND> {
        let mut children = Vec::new();
        // SAFETY: Walks the child list of our own dialog.
        unsafe {
            let mut child = GetWindow(self.hwnd.get(), GW_CHILD);
            while let Ok(window) = child {
                children.push(window);
                child = GetWindow(window, GW_HWNDNEXT);
            }
        }
        children
    }

    /// Give section headings a semibold version of the dialog font. Called
    /// again after a DPI change, which rescales the dialog font.
    fn update_fonts(&self) {
        let hwnd = self.hwnd.get();
        // SAFETY: The dialog font is read, copied and the copy is owned by Paint.
        unsafe {
            let base = HFONT(SendMessageW(hwnd, WM_GETFONT, None, None).0 as _);
            let mut font = LOGFONTW::default();
            if GetObjectW(
                base.into(),
                size_of::<LOGFONTW>() as i32,
                Some((&mut font as *mut LOGFONTW).cast()),
            ) == 0
            {
                return;
            }
            font.lfWeight = FW_SEMIBOLD.0 as i32;
            let heading = CreateFontIndirectW(&font);
            for child in self.children() {
                if (HEADING..HEADING + SECTIONS.len() as i32).contains(&GetDlgCtrlID(child)) {
                    SendMessageW(
                        child,
                        WM_SETFONT,
                        Some(WPARAM(heading.0 as usize)),
                        Some(LPARAM(1)),
                    );
                }
            }
            delete(self.paint.borrow_mut().heading.replace(heading));
            let mut item = RECT {
                bottom: NAV_ITEM,
                ..Default::default()
            };
            if MapDialogRect(hwnd, &mut item).is_ok() {
                send(hwnd, NAV, LB_SETITEMHEIGHT, 0, item.bottom as isize);
            }
            if let Some(nav) = self.control(NAV) {
                let _ = InvalidateRect(Some(nav), None, true);
            }
        }
    }

    /// Switch the title bar, control themes and colours between dark and light.
    fn set_dark(&self, dark: bool) {
        self.dark.set(dark);
        let hwnd = self.hwnd.get();
        {
            let mut paint = self.paint.borrow_mut();
            // SAFETY: The brush is owned and later deleted by Paint.
            let line = unsafe { CreateSolidBrush(palette(dark).line) };
            delete(paint.line.replace(line));
            let colours = palette(true);
            if dark && paint.background.is_none() {
                // SAFETY: Brushes are owned and later deleted by Paint.
                unsafe {
                    paint.background = Some(CreateSolidBrush(colours.background));
                    paint.control = Some(CreateSolidBrush(colours.control));
                }
            }
        }
        // SAFETY: Attributes and themes are applied to our own windows; the
        // BOOL outlives the synchronous DWM call.
        unsafe {
            let flag = BOOL::from(dark);
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_USE_IMMERSIVE_DARK_MODE,
                (&flag as *const BOOL).cast(),
                size_of::<BOOL>() as u32,
            );
            for child in self.children() {
                let mut name = [0u16; 32];
                let n = GetClassNameW(child, &mut name) as usize;
                let name = String::from_utf16_lossy(&name[..n]);
                let theme = match name.as_str() {
                    _ if !dark => None,
                    "ComboBox" | "Edit" => Some(w!("DarkMode_CFD")),
                    "Button" | "msctls_updown32" | "msctls_trackbar32" => {
                        Some(w!("DarkMode_Explorer"))
                    }
                    _ => None,
                };
                let _ = cc::SetWindowTheme(child, theme.unwrap_or(PCWSTR::null()), PCWSTR::null());
            }
            let _ = RedrawWindow(
                Some(hwnd),
                None,
                None,
                RDW_ERASE | RDW_FRAME | RDW_INVALIDATE | RDW_ALLCHILDREN,
            );
        }
    }

    fn background(&self) -> HBRUSH {
        match self.paint.borrow().background {
            Some(brush) if self.dark.get() => brush,
            // SAFETY: System colour brushes are shared and never deleted.
            _ => unsafe { GetSysColorBrush(COLOR_BTNFACE) },
        }
    }

    /// Colours for static text, edits and lists. None keeps the default.
    fn control_colour(&self, msg: u32, hdc: HDC, control: HWND) -> Option<HBRUSH> {
        let dark = self.dark.get();
        let colours = palette(dark);
        // SAFETY: Reads the ID of our own control.
        let id = unsafe { GetDlgCtrlID(control) };
        let part = self.part(id);
        let (text, background, brush) = match msg {
            // The sidebar sits on the dialog surface in both themes.
            WM_CTLCOLORLISTBOX if id == NAV => {
                (colours.text, colours.background, self.background())
            }
            WM_CTLCOLORDLG | WM_CTLCOLORBTN if dark => {
                (colours.text, colours.background, self.background())
            }
            WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX if dark => {
                (colours.text, colours.control, self.paint.borrow().control?)
            }
            WM_CTLCOLORSTATIC => {
                if let Some((EXTRA, index)) = part
                    && let Kind::Colour = self.fields[index].kind
                {
                    return self.paint.borrow().swatch;
                }
                if id == SEPARATOR {
                    return self.paint.borrow().line;
                }
                if let Some((MAIN, index)) = part
                    && !matches!(self.fields[index].kind, Kind::Percent)
                {
                    // A disabled edit.
                    let brush = if dark {
                        self.paint.borrow().control?
                    } else {
                        return None;
                    };
                    (colours.muted, colours.control, brush)
                } else {
                    let text = match (id, part) {
                        (STATUS, _) if self.status_is_error.get() => colours.error,
                        (STATUS, _) => colours.muted,
                        (_, Some((HINT, index)))
                            if self.fields[index].hint == READABILITY_WARNING =>
                        {
                            colours.warning
                        }
                        (_, Some((HINT, _))) => colours.muted,
                        (_, Some((_, index))) if !self.is_enabled(index) => colours.muted,
                        _ => colours.text,
                    };
                    (text, colours.background, self.background())
                }
            }
            _ => return None,
        };
        // SAFETY: hdc is the device context supplied with this message.
        unsafe {
            SetTextColor(hdc, text);
            SetBkColor(hdc, background);
        }
        Some(brush)
    }

    /// Paint a checkbox in dark mode, where the themed control would draw its
    /// label in black. Returns the custom-draw result.
    fn draw_check(&self, draw: &cc::NMCUSTOMDRAW) -> Option<u32> {
        if !self.dark.get() || draw.dwDrawStage != cc::CDDS_PREPAINT {
            return None;
        }
        let button = draw.hdr.hwndFrom;
        let hdc = draw.hdc;
        let colours = palette(true);
        let state = draw.uItemState;
        // SAFETY: Painting happens on the device context supplied for this
        // control during its custom-draw notification; the theme handle and
        // selected font are released or restored before returning.
        unsafe {
            let theme = cc::OpenThemeData(Some(button), w!("Button"));
            if theme.is_invalid() {
                return None;
            }
            FillRect(hdc, &draw.rc, self.background());
            let checked =
                SendMessageW(button, BM_GETCHECK, None, None).0 == cc::BST_CHECKED.0 as isize;
            let enabled = IsWindowEnabled(button).as_bool();
            let base = if checked {
                cc::CBS_CHECKEDNORMAL.0
            } else {
                cc::CBS_UNCHECKEDNORMAL.0
            };
            let glyph_state = base
                + if !enabled {
                    3
                } else if state.contains(cc::CDIS_SELECTED) {
                    2
                } else if state.contains(cc::CDIS_HOT) {
                    1
                } else {
                    0
                };
            let size = cc::GetThemePartSize(
                theme,
                Some(hdc),
                cc::BP_CHECKBOX.0,
                glyph_state,
                None,
                cc::TS_DRAW,
            )
            .unwrap_or(SIZE { cx: 13, cy: 13 });
            let rc = draw.rc;
            let top = rc.top + (rc.bottom - rc.top - size.cy) / 2;
            let glyph = RECT {
                left: rc.left,
                top,
                right: rc.left + size.cx,
                bottom: top + size.cy,
            };
            let _ =
                cc::DrawThemeBackground(theme, hdc, cc::BP_CHECKBOX.0, glyph_state, &glyph, None);
            let _ = cc::CloseThemeData(theme);

            let font = SendMessageW(button, WM_GETFONT, None, None).0;
            let old = SelectObject(hdc, HFONT(font as _).into());
            SetBkMode(hdc, TRANSPARENT);
            SetTextColor(hdc, if enabled { colours.text } else { colours.muted });
            let ui = SendMessageW(button, WM_QUERYUISTATE, None, None).0 as u32;
            let prefix = if ui & UISF_HIDEACCEL != 0 {
                DT_HIDEPREFIX
            } else {
                Default::default()
            };
            let mut label: Vec<u16> = window_text(button).encode_utf16().collect();
            let mut text = RECT {
                left: glyph.right + size.cx / 3,
                ..rc
            };
            DrawTextW(
                hdc,
                &mut label,
                &mut text,
                DT_SINGLELINE | DT_VCENTER | prefix,
            );
            if state.contains(cc::CDIS_FOCUS) && ui & UISF_HIDEFOCUS == 0 {
                let mut bounds = text;
                DrawTextW(
                    hdc,
                    &mut label,
                    &mut bounds,
                    DT_SINGLELINE | DT_CALCRECT | prefix,
                );
                let height = bounds.bottom - bounds.top;
                bounds.top = rc.top + (rc.bottom - rc.top - height) / 2;
                bounds.bottom = bounds.top + height;
                bounds.left -= 1;
                bounds.right += 1;
                let _ = DrawFocusRect(hdc, &bounds);
            }
            SelectObject(hdc, old);
        }
        Some(cc::CDRF_SKIPDEFAULT)
    }

    fn pick_colour(&self) {
        let index = self.index("custom_control_color");
        let [r, g, b] = parse_hex_color(&self.text(index)).unwrap_or_default();
        let mut custom = self.custom_colours.borrow_mut();
        let mut choose = CHOOSECOLORW {
            lStructSize: size_of::<CHOOSECOLORW>() as u32,
            hwndOwner: self.hwnd.get(),
            rgbResult: rgb(r, g, b),
            lpCustColors: custom.as_mut_ptr(),
            Flags: CC_RGBINIT | CC_FULLOPEN,
            ..Default::default()
        };
        // SAFETY: The structure and custom colour array outlive the modal call.
        if unsafe { ChooseColorW(&mut choose) }.as_bool() {
            let [r, g, b, _] = choose.rgbResult.0.to_le_bytes();
            drop(custom);
            set_text(
                self.hwnd.get(),
                MAIN + index as i32,
                &format_hex_color([r, g, b]),
            );
        }
    }

    fn reset(&self) {
        let defaults = Settings::default();
        for (index, field) in self.fields.iter().enumerate() {
            self.write(index, &initial(&defaults, field.key));
        }
        self.refresh();
        self.set_status("Defaults restored. Save or apply to keep them.", false);
    }

    /// Save pending changes. On failure the message is shown and the field at
    /// fault, if any, receives focus.
    fn commit(&self) -> bool {
        let hwnd = self.hwnd.get();
        let pending = match self.pending() {
            Ok(pending) => pending,
            Err(Invalid { index, message }) => {
                if let Some(index) = index {
                    self.show_page(self.field_pages[index]);
                }
                self.set_status(&message, true);
                if let Some(control) = index.and_then(|i| self.control(MAIN + i as i32)) {
                    // SAFETY: Moves focus within our own dialog.
                    unsafe {
                        SendMessageW(
                            hwnd,
                            WM_NEXTDLGCTL,
                            Some(WPARAM(control.0 as usize)),
                            Some(LPARAM(1)),
                        );
                        SendMessageW(control, cc::EM_SETSEL, Some(WPARAM(0)), Some(LPARAM(-1)));
                    }
                }
                return false;
            }
        };
        if pending.is_empty() {
            return true;
        }
        let changes = pending
            .iter()
            .map(|(i, value)| (self.fields[*i].key, value.clone().into()))
            .collect();
        if let Err(error) = (self.save)(changes) {
            self.set_status(&error, true);
            return false;
        }
        let theme = self.index("theme");
        let mut retheme = None;
        {
            let mut baseline = self.baseline.borrow_mut();
            for (index, value) in pending {
                if index == theme
                    && let Value::Text(theme) = &value
                {
                    retheme = Some(theme_is_dark(theme));
                }
                baseline[index] = value;
            }
        }
        if let Some(dark) = retheme {
            self.set_dark(dark);
        }
        self.set_status("Settings saved.", false);
        self.refresh();
        true
    }
}

/// The key combination being pressed, as shortcut text, or why it cannot be
/// used. None while only modifiers are held.
fn recorded_shortcut(key: u32) -> Option<Result<String, String>> {
    if [
        VK_SHIFT,
        VK_CONTROL,
        VK_MENU,
        VK_LWIN,
        VK_RWIN,
        VK_LSHIFT,
        VK_RSHIFT,
        VK_LCONTROL,
        VK_RCONTROL,
        VK_LMENU,
        VK_RMENU,
    ]
    .iter()
    .any(|vk| u32::from(vk.0) == key)
    {
        return None;
    }
    use windows::Win32::UI::Input::KeyboardAndMouse::{MOD_ALT, MOD_CONTROL, MOD_SHIFT, MOD_WIN};
    let modifiers = [
        (VK_CONTROL, MOD_CONTROL.0),
        (VK_MENU, MOD_ALT.0),
        (VK_SHIFT, MOD_SHIFT.0),
        (VK_LWIN, MOD_WIN.0),
        (VK_RWIN, MOD_WIN.0),
    ]
    .into_iter()
    .filter(|(vk, _)| is_down(*vk))
    .fold(0, |all, (_, bit)| all | bit);
    let text = Shortcut { modifiers, key }.to_string();
    if text.ends_with("Unknown") {
        return Some(Err("That key cannot be used in a shortcut.".into()));
    }
    Some(text.parse::<Shortcut>().map(|_| text))
}

/// Turns the shortcut box into a recorder: pressing a combination replaces its
/// text. Tab, Escape and a plain Enter keep their usual dialog meaning.
unsafe extern "system" fn shortcut_proc(
    hwnd: HWND,
    msg: u32,
    w: WPARAM,
    l: LPARAM,
    id: usize,
    _: usize,
) -> LRESULT {
    let plain = || !is_down(VK_CONTROL) && !is_down(VK_MENU) && !is_down(VK_SHIFT);
    match msg {
        WM_GETDLGCODE => {
            // SAFETY: When non-null, lParam points to the MSG being translated.
            let message = unsafe { (l.0 as *const MSG).as_ref() };
            if let Some(message) = message
                && matches!(message.message, WM_KEYDOWN | WM_SYSKEYDOWN)
            {
                let key = message.wParam.0 as u16;
                let navigation = key == VK_TAB.0 && !is_down(VK_CONTROL) && !is_down(VK_MENU)
                    || (key == VK_ESCAPE.0 || key == VK_RETURN.0) && plain();
                if !navigation {
                    return LRESULT((DLGC_WANTALLKEYS | DLGC_WANTCHARS) as isize);
                }
            }
            // SAFETY: Forwards to the edit control's original procedure.
            unsafe { DefSubclassProc(hwnd, msg, w, l) }
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            match recorded_shortcut(w.0 as u32) {
                Some(Ok(text)) => {
                    // SAFETY: hwnd is our live edit control and the text is null terminated.
                    unsafe {
                        let _ = SetWindowTextW(hwnd, PCWSTR(wide(&text).as_ptr()));
                        SendMessageW(
                            hwnd,
                            cc::EM_SETSEL,
                            Some(WPARAM(usize::MAX)),
                            Some(LPARAM(-1)),
                        );
                    }
                }
                Some(Err(reason)) => {
                    if let Some(dialog) = OPEN.with_borrow(Clone::clone) {
                        dialog.set_status(&reason, true);
                    }
                }
                None => {}
            }
            LRESULT(0)
        }
        WM_CHAR | WM_SYSCHAR | WM_KEYUP | WM_SYSKEYUP => LRESULT(0),
        WM_NCDESTROY => {
            // SAFETY: Removes the subclass installed in Dialog::initialize.
            unsafe {
                let _ = RemoveWindowSubclass(hwnd, Some(shortcut_proc), id);
                DefSubclassProc(hwnd, msg, w, l)
            }
        }
        // SAFETY: Forwards to the edit control's original procedure.
        _ => unsafe { DefSubclassProc(hwnd, msg, w, l) },
    }
}

const WM_APP_FONTS: u32 = WM_APP + 1;

unsafe extern "system" fn dialog_proc(hwnd: HWND, msg: u32, w: WPARAM, l: LPARAM) -> isize {
    let Some(dialog) = OPEN.with_borrow(Clone::clone) else {
        return 0;
    };
    let id = w.0 as u16 as i32;
    let code = (w.0 >> 16) as u32;
    match msg {
        WM_INITDIALOG => {
            dialog.initialize(hwnd);
            1
        }
        WM_NCDESTROY => {
            OPEN.take();
            0
        }
        WM_DPICHANGED => {
            // SAFETY: Posts to our own dialog once the system has rescaled it.
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_APP_FONTS, WPARAM(0), LPARAM(0));
            }
            0
        }
        WM_APP_FONTS => {
            dialog.update_fonts();
            1
        }
        WM_SETTINGCHANGE => {
            let theme = dialog.index("theme");
            if dialog.text_value(theme) == "system" {
                dialog.set_dark(theme_is_dark("system"));
            }
            0
        }
        WM_CTLCOLORDLG | WM_CTLCOLORBTN | WM_CTLCOLOREDIT | WM_CTLCOLORLISTBOX
        | WM_CTLCOLORSTATIC => dialog
            .control_colour(msg, HDC(w.0 as _), HWND(l.0 as _))
            .map_or(0, |brush| brush.0 as isize),
        WM_NOTIFY => {
            // SAFETY: WM_NOTIFY's lParam points to an NMHDR, which is the
            // header of an NMCUSTOMDRAW for NM_CUSTOMDRAW.
            let result = unsafe {
                let header = &*(l.0 as *const cc::NMHDR);
                let checkbox = dialog.part(header.idFrom as i32).is_some_and(|(part, i)| {
                    part == MAIN && matches!(dialog.fields[i].kind, Kind::Check)
                });
                if header.code == cc::NM_CUSTOMDRAW && checkbox {
                    dialog.draw_check(&*(l.0 as *const cc::NMCUSTOMDRAW))
                } else {
                    None
                }
            };
            match result {
                Some(result) => {
                    // SAFETY: Sets this dialog's message result.
                    unsafe {
                        SetWindowLongPtrW(
                            hwnd,
                            WINDOW_LONG_PTR_INDEX(DWLP_MSGRESULT as i32),
                            result as isize,
                        );
                    }
                    1
                }
                None => 0,
            }
        }
        WM_DRAWITEM if id == NAV => {
            // SAFETY: WM_DRAWITEM's lParam points to a DRAWITEMSTRUCT for the
            // duration of the message.
            dialog.draw_nav(unsafe { &*(l.0 as *const cc::DRAWITEMSTRUCT) });
            1
        }
        WM_HSCROLL => {
            dialog.refresh();
            1
        }
        WM_COMMAND if id == NAV => {
            if code == LBN_SELCHANGE {
                let page = send(hwnd, NAV, LB_GETCURSEL, 0, 0);
                if let Ok(page) = usize::try_from(page) {
                    dialog.show_page(page);
                }
            }
            1
        }
        WM_COMMAND if id == IDOK.0 => {
            if dialog.commit() {
                // SAFETY: Destroying the modeless dialog clears OPEN via WM_NCDESTROY.
                unsafe {
                    let _ = DestroyWindow(hwnd);
                }
            }
            1
        }
        WM_COMMAND if id == IDCANCEL.0 => {
            // SAFETY: Destroying the modeless dialog clears OPEN via WM_NCDESTROY.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            1
        }
        WM_CLOSE => {
            // SAFETY: Destroying the modeless dialog clears OPEN via WM_NCDESTROY.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            1
        }
        WM_COMMAND if id == APPLY => {
            dialog.commit();
            1
        }
        WM_COMMAND if id == RESET => {
            dialog.reset();
            1
        }
        WM_COMMAND if dialog.part(id) == Some((PICK, dialog.index("custom_control_color"))) => {
            dialog.pick_colour();
            1
        }
        WM_COMMAND
            if matches!(
                code,
                EN_CHANGE | CBN_SELCHANGE | CBN_EDITCHANGE | BN_CLICKED
            ) =>
        {
            dialog.set_status("", false);
            if code == CBN_SELCHANGE {
                // An editable combo updates its text after this notification.
                // SAFETY: Posts to our own dialog.
                unsafe {
                    let _ = PostMessageW(Some(hwnd), WM_APP, WPARAM(0), LPARAM(0));
                }
            }
            dialog.refresh();
            1
        }
        WM_APP => {
            dialog.refresh();
            1
        }
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open(save: impl Fn(Changes) -> Result<(), String> + 'static) -> (HWND, Rc<Dialog>) {
        let hwnd = create_dialog(&Settings::default(), &[], save).expect("create hidden dialog");
        (hwnd, OPEN.with_borrow(Clone::clone).unwrap())
    }

    fn notify(hwnd: HWND, id: i32, code: u32) {
        // SAFETY: Notifies our dialog just as its control does on user input.
        unsafe {
            SendMessageW(
                hwnd,
                WM_COMMAND,
                Some(WPARAM((code as usize) << 16 | id as usize)),
                None,
            );
        }
    }

    fn enabled(dialog: &Dialog, key: &str) -> bool {
        dialog.is_enabled(dialog.index(key))
    }

    /// Choose a sidebar entry as a click does.
    fn select_page(hwnd: HWND, page: usize) {
        send(hwnd, NAV, LB_SETCURSEL, page, 0);
        notify(hwnd, NAV, LBN_SELCHANGE);
    }

    fn visible(dialog: &Dialog, id: i32) -> bool {
        // SAFETY: Reads the style of our own dialog's control. The dialog
        // itself is hidden in tests, so IsWindowVisible would always fail.
        dialog.control(id).is_some_and(|control| unsafe {
            GetWindowLongW(control, GWL_STYLE) as u32 & WS_VISIBLE.0 != 0
        })
    }

    #[test]
    fn each_page_shows_only_its_own_fields_inside_a_compact_dialog() {
        let (hwnd, dialog) = open(|_| Ok(()));
        // SAFETY: The hidden dialog and its controls belong to this test
        // thread, and every RECT and POINT is an initialized local.
        let (client, limit) = unsafe {
            let mut client = RECT::default();
            GetClientRect(hwnd, &mut client).unwrap();
            // Previously the two-column form was over 400 units tall.
            let mut limit = RECT {
                right: 360,
                bottom: 270,
                ..Default::default()
            };
            MapDialogRect(hwnd, &mut limit).unwrap();
            (client, limit)
        };
        assert!(client.bottom <= limit.bottom && client.right <= limit.right);
        assert_eq!(send(hwnd, NAV, LB_GETCOUNT, 0, 0), PAGES.len() as isize);
        for (page, title) in PAGES.iter().enumerate() {
            select_page(hwnd, page);
            assert_eq!(dialog.page.get(), page);
            let mut shown = 0;
            for (index, field_page) in dialog.field_pages.iter().enumerate() {
                let id = MAIN + index as i32;
                assert_eq!(
                    visible(&dialog, id),
                    *field_page == page,
                    "{}",
                    dialog.fields[index].key
                );
                if *field_page != page {
                    continue;
                }
                shown += 1;
                // SAFETY: As above.
                unsafe {
                    let mut field = RECT::default();
                    GetWindowRect(dialog.control(id).unwrap(), &mut field).unwrap();
                    let mut corners = [
                        windows::Win32::Foundation::POINT {
                            x: field.left,
                            y: field.top,
                        },
                        windows::Win32::Foundation::POINT {
                            x: field.right,
                            y: field.bottom,
                        },
                    ];
                    windows::Win32::Graphics::Gdi::MapWindowPoints(None, Some(hwnd), &mut corners);
                    assert!(corners[0].x >= 0 && corners[0].y >= 0);
                    assert!(corners[1].x <= client.right && corners[1].y <= client.bottom);
                }
            }
            assert!(shown > 0, "{title} is empty");
            for (number, section) in SECTIONS.iter().enumerate() {
                assert_eq!(
                    visible(&dialog, HEADING + number as i32),
                    section.page == page
                );
            }
            for id in [IDOK.0, IDCANCEL.0, APPLY, RESET, NAV] {
                assert!(visible(&dialog, id));
            }
        }
        notify(hwnd, IDCANCEL.0, BN_CLICKED);
    }

    #[test]
    fn saving_with_an_invalid_value_on_another_page_opens_that_page() {
        let settings = Settings {
            notifications_enabled: true,
            ..Default::default()
        };
        let hwnd = create_dialog(&settings, &[], |_| panic!("invalid value saved")).unwrap();
        let dialog = OPEN.with_borrow(Clone::clone).unwrap();
        let seconds = dialog.index("notification_seconds");
        set_text(hwnd, MAIN + seconds as i32, "0");
        assert_eq!(dialog.page.get(), 0);
        notify(hwnd, IDOK.0, BN_CLICKED);
        assert!(OPEN.with_borrow(Option::is_some));
        assert!(dialog.status_is_error.get());
        assert_eq!(dialog.page.get(), dialog.field_pages[seconds]);
        assert_eq!(
            send(hwnd, NAV, LB_GETCURSEL, 0, 0),
            dialog.page.get() as isize
        );
        // Changes on pages that are not on show are still saved.
        set_text(hwnd, MAIN + seconds as i32, "5");
        select_page(hwnd, 0);
        let changes = dialog.changes().unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].0, "notification_seconds");
        notify(hwnd, IDCANCEL.0, BN_CLICKED);
    }

    #[test]
    fn page_keys_need_control_alone() {
        // No modifiers are held while tests run.
        assert_eq!(page_step(VK_TAB.0), None);
        assert_eq!(page_step(VK_NEXT.0), None);
    }

    #[test]
    fn custom_colour_is_editable_and_validated_only_in_custom_mode() {
        let (hwnd, dialog) = open(|_| Ok(()));
        let mode = dialog.field_id("control_color_mode");
        let hex = dialog.field_id("custom_control_color");
        let select_mode = |index| {
            send(hwnd, mode, CB_SETCURSEL, index, 0);
            notify(hwnd, mode, CBN_SELCHANGE);
        };
        assert!(!enabled(&dialog, "custom_control_color"));
        select_mode(2);
        assert!(enabled(&dialog, "custom_control_color"));
        set_text(hwnd, hex, "#12GG56");
        assert!(dialog.changes().is_err());
        select_mode(0);
        assert!(!enabled(&dialog, "custom_control_color"));
        assert_eq!(dialog.changes().unwrap().len(), 1);
        select_mode(2);
        set_text(hwnd, hex, "2a9d8f");
        let values = dialog.changes().unwrap();
        assert_eq!(values.len(), 2);
        assert_eq!(
            (values[0].0, values[0].1.as_str()),
            ("control_color_mode", Some("custom"))
        );
        assert_eq!(
            (values[1].0, values[1].1.as_str()),
            ("custom_control_color", Some("#2A9D8F"))
        );
        // SAFETY: The hidden dialog belongs to the test thread.
        unsafe { DestroyWindow(hwnd).unwrap() };
    }

    #[test]
    fn native_form_loads_edits_saves_and_cancels() {
        let saved = Rc::new(RefCell::new(Vec::new()));
        let capture = saved.clone();
        let (hwnd, dialog) = open(move |changes| {
            *capture.borrow_mut() = changes;
            Ok(())
        });
        assert!(dialog.changes().unwrap().is_empty());
        assert_eq!(dialog.hwnd.get(), hwnd);
        assert_eq!(
            create_dialog(&Settings::default(), &[], |_| unreachable!()).unwrap(),
            hwnd
        );
        let margin = dialog.field_id("margin");
        set_text(hwnd, margin, "257");
        assert!(dialog.changes().is_err());
        // An invalid value keeps the dialog open, focuses the field and explains why.
        notify(hwnd, IDOK.0, BN_CLICKED);
        assert!(OPEN.with_borrow(Option::is_some));
        assert!(dialog.status_is_error.get());
        assert!(
            dialog
                .control(STATUS)
                .is_some_and(|s| !window_text(s).is_empty())
        );
        set_text(hwnd, margin, "42");
        assert!(!dialog.status_is_error.get());
        notify(hwnd, IDOK.0, BN_CLICKED);
        assert_eq!(saved.borrow().len(), 1);
        assert_eq!(saved.borrow()[0].0, "margin");
        assert_eq!(saved.borrow()[0].1.as_integer(), Some(42));
        assert!(OPEN.with_borrow(Option::is_none));
        let (hwnd, dialog) = open(|_| panic!("cancel saved changes"));
        set_text(hwnd, dialog.field_id("margin"), "24");
        notify(hwnd, IDCANCEL.0, BN_CLICKED);
        assert!(OPEN.with_borrow(Option::is_none));
    }

    #[test]
    fn apply_saves_without_closing_and_tracks_what_is_unsaved() {
        let saves = Rc::new(RefCell::new(Vec::new()));
        let capture = saves.clone();
        let (hwnd, dialog) = open(move |changes| {
            capture.borrow_mut().push(changes);
            Ok(())
        });
        let apply = dialog.control(APPLY).unwrap();
        // SAFETY: Reads the state of the test dialog's button.
        let apply_enabled = || unsafe { IsWindowEnabled(apply).as_bool() };
        assert!(!apply_enabled());
        set_text(hwnd, dialog.field_id("margin"), "30");
        assert!(apply_enabled());
        notify(hwnd, APPLY, BN_CLICKED);
        assert!(OPEN.with_borrow(Option::is_some));
        assert!(!apply_enabled());
        assert_eq!(saves.borrow().len(), 1);
        // Applied values become the new baseline, so saving again is a no-op.
        notify(hwnd, IDOK.0, BN_CLICKED);
        assert_eq!(saves.borrow().len(), 1);
        assert!(OPEN.with_borrow(Option::is_none));
    }

    #[test]
    fn reset_restores_defaults_without_saving() {
        let settings = Settings {
            margin: 64,
            notifications_enabled: true,
            ..Default::default()
        };
        let hwnd = create_dialog(&settings, &[], |_| panic!("reset saved")).unwrap();
        let dialog = OPEN.with_borrow(Clone::clone).unwrap();
        assert!(enabled(&dialog, "notification_seconds"));
        notify(hwnd, RESET, BN_CLICKED);
        let changes = dialog.changes().unwrap();
        let keys: Vec<_> = changes.iter().map(|c| c.0).collect();
        assert_eq!(keys, ["margin", "notifications_enabled"]);
        assert!(!enabled(&dialog, "notification_seconds"));
        assert!(!enabled(&dialog, "notification_position"));
        notify(hwnd, IDCANCEL.0, BN_CLICKED);
    }

    #[test]
    fn dependent_settings_follow_their_switch() {
        let (hwnd, dialog) = open(|_| Ok(()));
        assert!(!enabled(&dialog, "acrylic_transparency"));
        let glass = dialog.field_id("glass");
        send(hwnd, glass, CB_SETCURSEL, 1, 0);
        notify(hwnd, glass, CBN_SELCHANGE);
        assert!(enabled(&dialog, "acrylic_transparency"));
        assert!(!enabled(&dialog, "notification_seconds"));
        let notifications = dialog.field_id("notifications_enabled");
        send(hwnd, notifications, BM_SETCHECK, 1, 0);
        notify(hwnd, notifications, BN_CLICKED);
        assert!(enabled(&dialog, "notification_seconds"));
        notify(hwnd, IDCANCEL.0, BN_CLICKED);
    }

    #[test]
    fn shortcut_recorder_accepts_only_usable_combinations() {
        // No modifiers are held while tests run.
        assert_eq!(recorded_shortcut(0x77), Some(Ok("F8".into())));
        assert!(matches!(recorded_shortcut(0x41), Some(Err(_))));
        assert!(matches!(recorded_shortcut(0x7B), Some(Err(_))));
        assert_eq!(recorded_shortcut(VK_SHIFT.0.into()), None);
    }

    #[test]
    fn running_apps_are_offered_for_the_preferred_app() {
        let apps = [
            "Spotify.exe".to_owned(),
            "MSEdge".into(),
            "Spotify.exe".into(),
        ];
        let hwnd = create_dialog(&Settings::default(), &apps, |_| Ok(())).unwrap();
        let dialog = OPEN.with_borrow(Clone::clone).unwrap();
        let id = dialog.field_id("preferred_app");
        assert_eq!(send(hwnd, id, CB_GETCOUNT, 0, 0), 2);
        set_text(hwnd, id, "Spotify.exe");
        let changes = dialog.changes().unwrap();
        assert_eq!(changes[0].0, "preferred_app");
        assert_eq!(changes[0].1.as_str(), Some("Spotify.exe"));
        notify(hwnd, IDCANCEL.0, BN_CLICKED);
    }

    #[test]
    fn acrylic_transparency_is_a_visible_field_that_saves() {
        let saved = Rc::new(RefCell::new(Vec::new()));
        let capture = saved.clone();
        let settings = Settings {
            glass: GlassMode::Acrylic,
            ..Default::default()
        };
        let hwnd = create_dialog(&settings, &[], move |changes| {
            *capture.borrow_mut() = changes;
            Ok(())
        })
        .expect("create hidden settings window");
        let dialog = OPEN.with_borrow(Clone::clone).unwrap();
        let id = dialog.field_id("acrylic_transparency");
        let slide = |value: isize| {
            send(hwnd, id, cc::TBM_SETPOS, 1, value);
            // SAFETY: Notifies the test dialog as the trackbar does when dragged.
            unsafe {
                SendMessageW(hwnd, WM_HSCROLL, None, None);
            }
        };
        // SAFETY: the hidden dialog and its controls are owned by this test thread,
        // and both RECTs are initialized output buffers.
        unsafe {
            let input = GetDlgItem(Some(hwnd), id).expect("transparency input exists");
            let mut client = RECT::default();
            let mut field = RECT::default();
            GetClientRect(hwnd, &mut client).unwrap();
            GetWindowRect(input, &mut field).unwrap();
            let mut corners = [
                windows::Win32::Foundation::POINT {
                    x: field.left,
                    y: field.top,
                },
                windows::Win32::Foundation::POINT {
                    x: field.right,
                    y: field.bottom,
                },
            ];
            windows::Win32::Graphics::Gdi::MapWindowPoints(None, Some(hwnd), &mut corners);
            assert!(corners[0].x >= 0 && corners[0].y >= 0);
            assert!(corners[1].x <= client.right && corners[1].y <= client.bottom);
        }
        // The default is readable; values above 50 are allowed but warned about.
        assert!(!dialog.readability_warning_visible());
        slide(51);
        // The warning belongs to the Appearance page.
        assert!(!dialog.readability_warning_visible());
        select_page(
            hwnd,
            dialog.field_pages[dialog.index("acrylic_transparency")],
        );
        assert!(dialog.readability_warning_visible());
        select_page(hwnd, 0);
        assert!(!dialog.readability_warning_visible());
        select_page(
            hwnd,
            dialog.field_pages[dialog.index("acrylic_transparency")],
        );
        let readout = dialog.control(EXTRA + dialog.index("acrylic_transparency") as i32);
        assert_eq!(readout.map(window_text).as_deref(), Some("51%"));
        slide(50);
        assert!(!dialog.readability_warning_visible());
        slide(85);
        notify(hwnd, IDOK.0, BN_CLICKED);
        assert_eq!(saved.borrow().len(), 1);
        assert_eq!(saved.borrow()[0].0, "acrylic_transparency");
        assert_eq!(saved.borrow()[0].1.as_integer(), Some(85));
    }
}
