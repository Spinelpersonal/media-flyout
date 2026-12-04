//! A modeless Windows settings dialog. Dialog units scale with the system font.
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
        Foundation::{HWND, LPARAM, WPARAM},
        UI::{Input::KeyboardAndMouse::EnableWindow, WindowsAndMessaging::*},
    },
    core::PCWSTR,
};

type Changes = Vec<(&'static str, toml_edit::Value)>;
type Save = Box<dyn Fn(Changes) -> Result<(), String>>;
struct Dialog {
    hwnd: Cell<HWND>,
    fields: Vec<Field>,
    save: Save,
}
thread_local! { static OPEN: RefCell<Option<Rc<Dialog>>> = const { RefCell::new(None) }; }

enum Input {
    Text(String),
    Number(u16, u16, u16),
    Choice(&'static [(&'static str, &'static str)], usize),
    Check(bool),
}
struct Field(&'static str, &'static str, Input);

/// Label beside the acrylic transparency box, shown while the value is high
/// enough that text over bright or dark windows may become hard to read.
const READABILITY_WARNING: i32 = 99;
/// Width of the acrylic transparency box, leaving room for the warning beside it.
const TRANSPARENCY_WIDTH: u16 = 28;

const COLOR_MODES: &[(&str, &str)] = &[
    ("Default (grey)", "default"),
    ("Dominant artwork colour", "artwork"),
    ("Custom", "custom"),
];

fn position_choice(position: Position) -> Input {
    Input::Choice(
        &[
            ("Top center", "top-center"),
            ("Top left", "top-left"),
            ("Top right", "top-right"),
            ("Bottom center", "bottom-center"),
            ("Bottom left", "bottom-left"),
            ("Bottom right", "bottom-right"),
        ],
        match position {
            Position::TopCenter => 0,
            Position::TopLeft => 1,
            Position::TopRight => 2,
            Position::BottomCenter => 3,
            Position::BottomLeft => 4,
            Position::BottomRight => 5,
        },
    )
}

fn fields(s: &Settings) -> Vec<Field> {
    use Input::*;
    vec![
        Field("shortcut", "Keyboard shortcut", Text(s.shortcut.clone())),
        Field("position", "Flyout position", position_choice(s.position)),
        Field(
            "monitor",
            "Monitor",
            Choice(
                &[
                    ("Active window", "active"),
                    ("Mouse pointer", "cursor"),
                    ("Primary display", "primary"),
                ],
                match s.monitor {
                    Monitor::Active => 0,
                    Monitor::Cursor => 1,
                    Monitor::Primary => 2,
                },
            ),
        ),
        Field("margin", "Edge margin (px)", Number(s.margin, 0, 256)),
        Field(
            "theme",
            "Theme",
            Choice(
                &[
                    ("Dark", "dark"),
                    ("Light", "light"),
                    ("Use system setting", "system"),
                ],
                match s.theme {
                    Theme::Dark => 0,
                    Theme::Light => 1,
                    Theme::System => 2,
                },
            ),
        ),
        Field(
            "glass",
            "Glass background",
            Choice(
                &[("Off", "off"), ("Acrylic (live)", "acrylic")],
                match s.glass {
                    GlassMode::Off => 0,
                    GlassMode::Acrylic => 1,
                },
            ),
        ),
        Field(
            "acrylic_transparency",
            "Acrylic see-through (%)",
            Number(s.acrylic_transparency.into(), 0, 100),
        ),
        Field(
            "control_color_mode",
            "Media control colour",
            Choice(
                COLOR_MODES,
                match s.control_color_mode {
                    ControlColorMode::Default => 0,
                    ControlColorMode::Artwork => 1,
                    ControlColorMode::Custom => 2,
                },
            ),
        ),
        Field(
            "custom_control_color",
            "Custom hex (#RRGGBB)",
            Text(format_hex_color(s.custom_control_color)),
        ),
        Field(
            "dismiss_after_seconds",
            "Hide after (s, 0 = never)",
            Number(s.dismiss_after_seconds, 0, 600),
        ),
        Field(
            "preferred_app",
            "Preferred app ID",
            Text(s.preferred_app.clone().unwrap_or_default()),
        ),
        Field(
            "remember_preferred_app",
            "Remember selected application",
            Check(s.remember_preferred_app),
        ),
        Field(
            "dismiss_on_outside_click",
            "Dismiss on outside click",
            Check(s.dismiss_on_outside_click),
        ),
        Field(
            "open_on_hover",
            "Open from top centre of screen",
            Check(s.open_on_hover),
        ),
        Field(
            "show_progress",
            "Show playback progress",
            Check(s.show_progress),
        ),
        Field("animations", "Animate flyout", Check(s.animations)),
        Field(
            "show_visualizer",
            "Show audio spectrum",
            Check(s.show_visualizer),
        ),
        Field("autostart", "Start with Windows", Check(s.autostart)),
        Field(
            "listening_history",
            "Record local listening history",
            Check(s.listening_history),
        ),
        Field(
            "notifications_enabled",
            "Show a notification when a track starts",
            Check(s.notifications_enabled),
        ),
        Field(
            "notification_seconds",
            "Display duration (s)",
            Number(s.notification_seconds, 1, 60),
        ),
        Field(
            "notification_position",
            "Position",
            position_choice(s.notification_position),
        ),
        Field(
            "notification_hide_fullscreen",
            "Hide over fullscreen apps",
            Check(s.notification_hide_fullscreen),
        ),
    ]
}

use super::dialog::{BUTTON, COMBO, EDIT, LABEL, Template};

fn template(fields: &[Field]) -> Vec<u32> {
    let mut t = Template::new("Media Flyout settings", 474);
    let mut general_y = 10;
    let mut notification_y = 27;
    t.item(
        0xffff,
        BUTTON,
        "Track-change notifications",
        [243, 10, 219, 102],
        BS_GROUPBOX as u32,
    );
    for (i, Field(key, label, input)) in fields.iter().enumerate() {
        let (x, y) = if key.starts_with("notification") {
            (243, &mut notification_y)
        } else {
            (0, &mut general_y)
        };
        let id = 100 + i as u16;
        if let Input::Check(_) = input {
            t.item(
                id,
                BUTTON,
                label,
                [x + 12, *y, 198, 12],
                WS_TABSTOP.0 | BS_AUTOCHECKBOX as u32,
            );
            *y += 15;
        } else {
            let (input_x, width) = if x == 0 { (119, 110) } else { (109, 98) };
            t.item(0xffff, LABEL, label, [x + 12, *y + 2, input_x - 14, 12], 0);
            match input {
                Input::Choice(..) => t.item(
                    id,
                    COMBO,
                    "",
                    [x + input_x, *y, width, 100],
                    WS_TABSTOP.0 | WS_VSCROLL.0 | CBS_DROPDOWNLIST as u32,
                ),
                _ => {
                    let (text, style) = match input {
                        Input::Text(text) => (text.clone(), ES_AUTOHSCROLL),
                        Input::Number(n, ..) => (n.to_string(), ES_NUMBER),
                        _ => unreachable!(),
                    };
                    let width = if *key == "acrylic_transparency" {
                        t.item(
                            READABILITY_WARNING as u16,
                            LABEL,
                            "⚠ May be hard to read",
                            [
                                x + input_x + TRANSPARENCY_WIDTH + 5,
                                *y + 2,
                                width - TRANSPARENCY_WIDTH - 5,
                                12,
                            ],
                            0,
                        );
                        TRANSPARENCY_WIDTH
                    } else {
                        width
                    };
                    t.item(
                        id,
                        EDIT,
                        &text,
                        [x + input_x, *y, width, 14],
                        WS_TABSTOP.0 | WS_BORDER.0 | style as u32,
                    );
                }
            }
            *y += 20;
        }
    }
    let y = general_y.max(notification_y) + 6;
    t.item(
        IDOK.0 as u16,
        BUTTON,
        "Save",
        [356, y, 50, 15],
        WS_TABSTOP.0 | BS_DEFPUSHBUTTON as u32,
    );
    t.item(
        IDCANCEL.0 as u16,
        BUTTON,
        "Cancel",
        [412, y, 50, 15],
        WS_TABSTOP.0,
    );
    t.finish(y + 25)
}

pub fn open_settings(
    settings: &Settings,
    save: impl Fn(Changes) -> Result<(), String> + 'static,
) -> windows::core::Result<()> {
    let hwnd = create_dialog(settings, save)?;
    // SAFETY: the returned dialog belongs to this UI thread.
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = SetForegroundWindow(hwnd);
    }
    Ok(())
}

fn create_dialog(
    settings: &Settings,
    save: impl Fn(Changes) -> Result<(), String> + 'static,
) -> windows::core::Result<HWND> {
    if let Some(dialog) = OPEN.with_borrow(Clone::clone) {
        return Ok(dialog.hwnd.get());
    }
    let fields = fields(settings);
    let layout = template(&fields);
    OPEN.set(Some(Rc::new(Dialog {
        hwnd: Cell::default(),
        fields,
        save: Box::new(save),
    })));
    // SAFETY: layout is DWORD aligned and remains valid during dialog creation.
    let hwnd = unsafe {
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
    let dialog = OPEN.with_borrow(Clone::clone);
    dialog.is_some_and(|d| {
        // SAFETY: the HWND and queued message belong to this thread.
        unsafe { IsDialogMessageW(d.hwnd.get(), message).as_bool() }
    })
}

fn send(hwnd: HWND, id: i32, msg: u32, w: usize, l: isize) -> isize {
    // SAFETY: callers use standard dialog controls and synchronous messages.
    unsafe { SendDlgItemMessageW(hwnd, id, msg, WPARAM(w), LPARAM(l)).0 }
}

impl Dialog {
    fn field_id(&self, key: &str) -> i32 {
        100 + self
            .fields
            .iter()
            .position(|field| field.0 == key)
            .expect("known settings field") as i32
    }

    fn custom_color_selected(&self) -> bool {
        let index = send(
            self.hwnd.get(),
            self.field_id("control_color_mode"),
            CB_GETCURSEL,
            0,
            0,
        );
        COLOR_MODES
            .get(index as usize)
            .is_some_and(|entry| entry.1 == "custom")
    }

    fn update_color_input(&self) {
        // SAFETY: This edit control belongs to the live dialog on the current thread.
        unsafe {
            if let Ok(input) =
                GetDlgItem(Some(self.hwnd.get()), self.field_id("custom_control_color"))
            {
                let _ = EnableWindow(input, self.custom_color_selected());
            }
        }
    }

    /// Show the readability warning while the typed transparency is above the
    /// readable limit. An empty or invalid entry hides it; saving reports that.
    fn update_readability_warning(&self) {
        let hwnd = self.hwnd.get();
        let id = self.field_id("acrylic_transparency");
        let mut buf = [0u16; 8];
        // SAFETY: Both controls belong to the live dialog on the current thread,
        // and the API bounds the write to buf.
        unsafe {
            let n = GetDlgItemTextW(hwnd, id, &mut buf) as usize;
            let high = String::from_utf16_lossy(&buf[..n])
                .trim()
                .parse::<u16>()
                .is_ok_and(|value| value > u16::from(READABLE_ACRYLIC_TRANSPARENCY));
            if let Ok(warning) = GetDlgItem(Some(hwnd), READABILITY_WARNING) {
                let _ = ShowWindow(warning, if high { SW_SHOWNA } else { SW_HIDE });
            }
        }
    }

    #[cfg(test)]
    fn readability_warning_visible(&self) -> bool {
        // SAFETY: Reads the style of our own dialog's control.
        unsafe {
            GetDlgItem(Some(self.hwnd.get()), READABILITY_WARNING)
                .is_ok_and(|warning| GetWindowLongW(warning, GWL_STYLE) as u32 & WS_VISIBLE.0 != 0)
        }
    }

    fn initialize(&self, hwnd: HWND) {
        self.hwnd.set(hwnd);
        for (i, Field(_, _, input)) in self.fields.iter().enumerate() {
            let id = 100 + i as i32;
            match input {
                Input::Choice(items, selected) => {
                    for (name, _) in *items {
                        let name: Vec<_> = name.encode_utf16().chain(Some(0)).collect();
                        send(hwnd, id, CB_ADDSTRING, 0, name.as_ptr() as isize);
                    }
                    send(hwnd, id, CB_SETCURSEL, *selected, 0);
                }
                Input::Check(value) => {
                    send(hwnd, id, BM_SETCHECK, usize::from(*value), 0);
                }
                _ => {}
            }
        }
        self.update_color_input();
        self.update_readability_warning();
    }

    fn changes(&self) -> Result<Changes, String> {
        let hwnd = self.hwnd.get();
        let mut changes = Vec::new();
        for (i, Field(key, label, input)) in self.fields.iter().enumerate() {
            let id = 100 + i as i32;
            if *key == "custom_control_color" && !self.custom_color_selected() {
                continue;
            }
            let value = match input {
                Input::Choice(items, old) => {
                    let index = send(hwnd, id, CB_GETCURSEL, 0, 0) as usize;
                    if index == *old {
                        continue;
                    }
                    items
                        .get(index)
                        .ok_or_else(|| format!("Choose a value for {label}."))?
                        .1
                        .into()
                }
                Input::Check(old) => {
                    let enabled = send(hwnd, id, BM_GETCHECK, 0, 0) != 0;
                    if enabled == *old {
                        continue;
                    }
                    enabled.into()
                }
                Input::Number(..) | Input::Text(_) => {
                    // SAFETY: id identifies our edit control; the API bounds the write to buf.
                    let text = unsafe {
                        let child = GetDlgItem(Some(hwnd), id).map_err(|e| e.to_string())?;
                        let mut buf = vec![0; GetWindowTextLengthW(child) as usize + 1];
                        let n = GetDlgItemTextW(hwnd, id, &mut buf) as usize;
                        String::from_utf16_lossy(&buf[..n]).trim().to_owned()
                    };
                    if let Input::Number(old, min, max) = input {
                        let value = text
                            .parse::<u16>()
                            .ok()
                            .filter(|n| (min..=max).contains(&n))
                            .ok_or_else(|| format!("{label} must be between {min} and {max}."))?;
                        if value == *old {
                            continue;
                        }
                        i64::from(value).into()
                    } else {
                        if matches!(input,Input::Text(old) if old==&text) {
                            continue;
                        }
                        match *key {
                            "custom_control_color" => {
                                format_hex_color(parse_hex_color(&text)?).into()
                            }
                            "shortcut" => {
                                text.parse::<Shortcut>()?;
                                text.into()
                            }
                            _ if text.len() > 512 || text.chars().any(char::is_control) => {
                                return Err("Enter an application ID of up to 512 bytes.".into());
                            }
                            _ => text.into(),
                        }
                    }
                }
            };
            changes.push((*key, value));
        }
        Ok(changes)
    }
}

unsafe extern "system" fn dialog_proc(hwnd: HWND, msg: u32, w: WPARAM, _: LPARAM) -> isize {
    let Some(dialog) = OPEN.with_borrow(Clone::clone) else {
        return 0;
    };
    match msg {
        WM_INITDIALOG => {
            dialog.initialize(hwnd);
            1
        }
        WM_NCDESTROY => {
            OPEN.take();
            0
        }
        WM_COMMAND
            if (w.0 >> 16) == CBN_SELCHANGE as usize
                && w.0 as u16 == dialog.field_id("control_color_mode") as u16 =>
        {
            dialog.update_color_input();
            1
        }
        WM_COMMAND
            if (w.0 >> 16) == EN_CHANGE as usize
                && w.0 as u16 == dialog.field_id("acrylic_transparency") as u16 =>
        {
            dialog.update_readability_warning();
            1
        }
        WM_COMMAND if w.0 as u16 == IDOK.0 as u16 => {
            let result = dialog.changes().and_then(|changes| {
                if changes.is_empty() {
                    Ok(())
                } else {
                    (dialog.save)(changes)
                }
            });
            // SAFETY: hwnd is live during this callback. MessageBox copies the bounded strings synchronously.
            unsafe {
                if let Err(e) = result {
                    let text: Vec<_> = e.encode_utf16().chain(Some(0)).collect();
                    MessageBoxW(
                        Some(hwnd),
                        PCWSTR(text.as_ptr()),
                        windows::core::w!("Media Flyout settings"),
                        MB_OK | MB_ICONWARNING,
                    );
                } else {
                    let _ = DestroyWindow(hwnd);
                }
            }
            1
        }
        WM_CLOSE | WM_COMMAND if msg == WM_CLOSE || w.0 as u16 == IDCANCEL.0 as u16 => {
            // SAFETY: destroying this modeless dialog also clears OPEN via WM_NCDESTROY.
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            1
        }
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn custom_colour_is_editable_and_validated_only_in_custom_mode() {
        use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
        let hwnd = create_dialog(&Settings::default(), |_| Ok(())).unwrap();
        let dialog = OPEN.with_borrow(Clone::clone).unwrap();
        let mode = dialog.field_id("control_color_mode");
        let hex = dialog.field_id("custom_control_color");
        let select_mode = |index| {
            send(hwnd, mode, CB_SETCURSEL, index, 0);
            // SAFETY: Notify our dialog just as its combo box does on a user selection.
            unsafe {
                SendMessageW(
                    hwnd,
                    WM_COMMAND,
                    Some(WPARAM((CBN_SELCHANGE as usize) << 16 | mode as usize)),
                    None,
                );
            }
        };
        // SAFETY: The hidden dialog and its child controls belong to the test thread.
        unsafe {
            let input = GetDlgItem(Some(hwnd), hex).unwrap();
            assert!(!IsWindowEnabled(input).as_bool());
            select_mode(2);
            assert!(IsWindowEnabled(input).as_bool());
            SetDlgItemTextW(hwnd, hex, windows::core::w!("#12GG56")).unwrap();
            assert!(dialog.changes().is_err());
            select_mode(0);
            assert!(!IsWindowEnabled(input).as_bool());
            assert_eq!(dialog.changes().unwrap().len(), 1);
            select_mode(2);
            SetDlgItemTextW(hwnd, hex, windows::core::w!("2a9d8f")).unwrap();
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
            DestroyWindow(hwnd).unwrap();
        }
    }

    #[test]
    fn native_form_loads_edits_saves_and_cancels() {
        let saved = Rc::new(RefCell::new(Vec::new()));
        let capture = saved.clone();
        let hwnd = create_dialog(&Settings::default(), move |changes| {
            *capture.borrow_mut() = changes;
            Ok(())
        })
        .expect("create hidden settings window");
        let dialog = OPEN.with_borrow(Clone::clone).unwrap();
        assert!(dialog.changes().unwrap().is_empty());
        assert_eq!(dialog.hwnd.get(), hwnd);
        assert_eq!(
            create_dialog(&Settings::default(), |_| unreachable!()).unwrap(),
            hwnd
        );
        // SAFETY: the hidden dialog and its edit controls are owned by this test thread.
        unsafe {
            SetDlgItemTextW(hwnd, 103, windows::core::w!("257")).unwrap();
            assert!(dialog.changes().is_err());
            SetDlgItemTextW(hwnd, 103, windows::core::w!("42")).unwrap();
            SendMessageW(hwnd, WM_COMMAND, Some(WPARAM(IDOK.0 as usize)), None);
        }
        assert_eq!(saved.borrow().len(), 1);
        assert_eq!(saved.borrow()[0].0, "margin");
        assert_eq!(saved.borrow()[0].1.as_integer(), Some(42));
        assert!(OPEN.with_borrow(Option::is_none));
        let hwnd = create_dialog(&Settings::default(), |_| panic!("cancel saved changes")).unwrap();
        // SAFETY: hwnd identifies the second dialog on this thread.
        unsafe {
            SetDlgItemTextW(hwnd, 103, windows::core::w!("24")).unwrap();
            SendMessageW(hwnd, WM_COMMAND, Some(WPARAM(IDCANCEL.0 as usize)), None);
        }
        assert!(OPEN.with_borrow(Option::is_none));
    }

    #[test]
    fn acrylic_transparency_is_a_visible_field_that_saves() {
        let saved = Rc::new(RefCell::new(Vec::new()));
        let capture = saved.clone();
        let hwnd = create_dialog(&Settings::default(), move |changes| {
            *capture.borrow_mut() = changes;
            Ok(())
        })
        .expect("create hidden settings window");
        let dialog = OPEN.with_borrow(Clone::clone).unwrap();
        let id = dialog.field_id("acrylic_transparency");
        // SAFETY: the hidden dialog and its controls are owned by this test thread,
        // and both RECTs are initialized output buffers.
        unsafe {
            let input = GetDlgItem(Some(hwnd), id).expect("transparency input exists");
            let mut client = windows::Win32::Foundation::RECT::default();
            let mut field = windows::Win32::Foundation::RECT::default();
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
            // The default is readable; values above 50 are allowed but warned about.
            assert!(!dialog.readability_warning_visible());
            SetDlgItemTextW(hwnd, id, windows::core::w!("51")).unwrap();
            assert!(dialog.readability_warning_visible());
            SetDlgItemTextW(hwnd, id, windows::core::w!("101")).unwrap();
            assert!(dialog.changes().is_err());
            SetDlgItemTextW(hwnd, id, windows::core::w!("50")).unwrap();
            assert!(!dialog.readability_warning_visible());
            SetDlgItemTextW(hwnd, id, windows::core::w!("85")).unwrap();
            SendMessageW(hwnd, WM_COMMAND, Some(WPARAM(IDOK.0 as usize)), None);
        }
        assert_eq!(saved.borrow().len(), 1);
        assert_eq!(saved.borrow()[0].0, "acrylic_transparency");
        assert_eq!(saved.borrow()[0].1.as_integer(), Some(85));
    }
}
