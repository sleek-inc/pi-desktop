//! The parts of pi's own interface the host sends: lines of text with ANSI
//! colors (pickers, widgets, footers, extension screens), drawn in the app's
//! colors, and the keys that go back the way a terminal would send them.

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::*;
use serde_json::{Value, json};
use std::cell::Cell;
use std::ops::Range;
use std::rc::Rc;
use unicode_width::UnicodeWidthChar as _;

pub const FONT_SIZE: f32 = 13.;
pub const LINE_HEIGHT: f32 = 19.;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Color {
    #[default]
    Default,
    Index(u8),
    Rgb(u8, u8, u8),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Style {
    pub fg: Color,
    pub bg: Color,
    pub bold: bool,
    pub dim: bool,
    pub italic: bool,
    pub underline: bool,
    pub reverse: bool,
    pub strike: bool,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Line {
    pub text: String,
    /// Byte lengths of `text` and how they look.
    pub runs: Vec<(usize, Style)>,
    /// Columns that open a link.
    pub links: Vec<(Range<usize>, String)>,
}

impl Line {
    pub fn parse(raw: &str) -> Self {
        let mut line = Line::default();
        let mut style = Style::default();
        let mut col = 0;
        let mut link: Option<(usize, String)> = None;
        let mut chars = raw.chars().peekable();
        while let Some(c) = chars.next() {
            if c != '\x1b' {
                let c = if c == '\t' { ' ' } else { c };
                if c.is_control() {
                    continue;
                }
                line.text.push(c);
                col += c.width().unwrap_or(0);
                match line.runs.last_mut() {
                    Some((len, s)) if *s == style => *len += c.len_utf8(),
                    _ => line.runs.push((c.len_utf8(), style)),
                }
                continue;
            }
            match chars.next() {
                Some('[') => {
                    let mut args = String::new();
                    for c in chars.by_ref() {
                        if c.is_ascii_alphabetic() || c == '~' {
                            if c == 'm' {
                                sgr(&args, &mut style);
                            }
                            break;
                        }
                        args.push(c);
                    }
                }
                // OSC and friends end with BEL or ESC \.
                Some(']' | '_' | 'P' | '^') => {
                    let mut body = String::new();
                    while let Some(c) = chars.next() {
                        if c == '\x07' {
                            break;
                        }
                        if c == '\x1b' {
                            chars.next_if_eq(&'\\');
                            break;
                        }
                        body.push(c);
                    }
                    if let Some(rest) = body.strip_prefix("8;") {
                        if let Some((start, url)) = link.take() {
                            line.links.push((start..col, url));
                        }
                        let url = rest.split_once(';').map(|(_, u)| u).unwrap_or("");
                        if !url.is_empty() {
                            link = Some((col, url.to_string()));
                        }
                    }
                }
                _ => {}
            }
        }
        if let Some((start, url)) = link {
            line.links.push((start..col, url));
        }
        // Addresses that aren't marked as links, such as a sign-in page.
        let mut from = 0;
        while let Some(at) = line.text[from..].find("https://").map(|i| i + from) {
            let url: &str = line.text[at..].split_whitespace().next().unwrap_or("");
            let end = at + url.len();
            let start = width(&line.text[..at]);
            let cols = start..start + width(url);
            if !line.links.iter().any(|(r, _)| r.contains(&start)) {
                line.links.push((cols, url.to_string()));
            }
            from = end;
        }
        line
    }

    pub fn is_blank(&self) -> bool {
        self.text.trim().is_empty() && self.runs.iter().all(|(_, s)| s.bg == Color::Default)
    }

    fn is_rule(&self) -> bool {
        let t = self.text.trim();
        !t.is_empty() && t.chars().all(|c| matches!(c, '─' | '━' | '═'))
    }
}

fn width(s: &str) -> usize {
    s.chars().map(|c| c.width().unwrap_or(0)).sum()
}

fn sgr(args: &str, s: &mut Style) {
    let mut it = args
        .split([';', ':'])
        .map(|n| n.parse::<u16>().unwrap_or(0));
    while let Some(n) = it.next() {
        match n {
            0 => *s = Style::default(),
            1 => s.bold = true,
            2 => s.dim = true,
            3 => s.italic = true,
            4 => s.underline = true,
            7 => s.reverse = true,
            9 => s.strike = true,
            22 => (s.bold, s.dim) = (false, false),
            23 => s.italic = false,
            24 => s.underline = false,
            27 => s.reverse = false,
            29 => s.strike = false,
            30..=37 => s.fg = Color::Index(n as u8 - 30),
            39 => s.fg = Color::Default,
            40..=47 => s.bg = Color::Index(n as u8 - 40),
            49 => s.bg = Color::Default,
            90..=97 => s.fg = Color::Index(n as u8 - 90 + 8),
            100..=107 => s.bg = Color::Index(n as u8 - 100 + 8),
            38 | 48 => {
                let c = match it.next() {
                    Some(5) => Color::Index(it.next().unwrap_or(0) as u8),
                    Some(2) => {
                        let mut v = || it.next().unwrap_or(0) as u8;
                        Color::Rgb(v(), v(), v())
                    }
                    _ => Color::Default,
                };
                if n == 38 { s.fg = c } else { s.bg = c }
            }
            _ => {}
        }
    }
}

pub fn lines(v: &Value) -> Vec<Line> {
    v.as_array()
        .into_iter()
        .flatten()
        .map(|l| Line::parse(l.as_str().unwrap_or("")))
        .collect()
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Overlay {
    pub lines: Vec<Line>,
    pub row: usize,
    pub col: usize,
    pub width: usize,
    pub focused: bool,
}

/// What pi shows around the prompt of one session.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct SessionUi {
    pub header: Vec<Line>,
    pub pending: Vec<Line>,
    pub above: Vec<Line>,
    pub below: Vec<Line>,
    pub footer: Vec<Line>,
    /// What pi is doing: "Working", a retry countdown, an extension's text.
    pub status: Option<String>,
    /// Takes the prompt's place: a picker, a question, an extension's screen.
    pub dialog: Option<Vec<Line>>,
    /// An extension's own prompt editor.
    pub editor: Option<Vec<Line>>,
    pub overlays: Vec<Overlay>,
    /// Keys pi acts on from the prompt, normalized.
    pub shortcuts: Vec<String>,
    /// Characters that open completions, besides `/` and `@`.
    pub triggers: Vec<String>,
}

impl SessionUi {
    /// Merge the regions that changed.
    pub fn apply(&mut self, changed: &Value) {
        let strings = |v: &Value| -> Vec<String> {
            v.as_array()
                .into_iter()
                .flatten()
                .filter_map(|s| s.as_str().map(str::to_string))
                .collect()
        };
        for (key, v) in changed.as_object().into_iter().flatten() {
            let region = || (!v.is_null()).then(|| lines(&v["lines"]));
            match key.as_str() {
                "header" => self.header = lines(v),
                "pending" => self.pending = lines(v),
                "above" => self.above = lines(v),
                "below" => self.below = lines(v),
                "footer" => self.footer = lines(v),
                "status" => self.status = v["text"].as_str().map(str::to_string),
                "dialog" => self.dialog = region(),
                "editor" => self.editor = region(),
                "overlays" => {
                    let n = |v: &Value| v.as_u64().unwrap_or(0) as usize;
                    self.overlays = v
                        .as_array()
                        .into_iter()
                        .flatten()
                        .map(|o| Overlay {
                            lines: lines(&o["lines"]),
                            row: n(&o["row"]),
                            col: n(&o["col"]),
                            width: n(&o["width"]),
                            focused: o["focused"] == true,
                        })
                        .collect();
                }
                "shortcuts" => {
                    self.shortcuts = strings(v).iter().map(|s| normalize_key(s)).collect();
                }
                "triggers" => self.triggers = strings(v),
                _ => {}
            }
        }
    }

    /// pi wants the keys: something other than the normal prompt has focus.
    pub fn takes_keys(&self) -> bool {
        self.dialog.is_some() || self.editor.is_some() || self.overlays.iter().any(|o| o.focused)
    }
}

/// A screen without the rules and blank lines around it, which the app's own
/// frame replaces, and how many lines that took off the top.
pub fn framed(lines: &[Line]) -> (&[Line], usize) {
    let edge = |l: &Line| l.is_blank() || l.is_rule();
    let top = lines.iter().take_while(|l| edge(l)).count();
    let bottom = lines.iter().rev().take_while(|l| edge(l)).count();
    if top + bottom >= lines.len() {
        return (lines, 0);
    }
    (&lines[top..lines.len() - bottom], top)
}

// ---- colors --------------------------------------------------------------

/// The app's colors as a terminal palette: what pi's system theme is made of.
#[derive(Clone)]
pub struct Palette {
    fg: Hsla,
    bg: Hsla,
    ansi: [Hsla; 16],
}

impl Palette {
    pub fn of(cx: &App) -> Self {
        let t = cx.theme();
        Palette {
            fg: t.foreground,
            bg: t.background,
            ansi: [
                t.muted,
                t.red,
                t.green,
                t.yellow,
                t.blue,
                t.magenta,
                t.cyan,
                t.foreground,
                t.muted_foreground,
                t.red_light,
                t.green_light,
                t.yellow_light,
                t.blue_light,
                t.magenta_light,
                t.cyan_light,
                t.foreground,
            ],
        }
    }

    /// For `rc_watch`.
    pub fn to_json(&self) -> Value {
        let c = |h: Hsla| {
            let c = h.to_rgb();
            let b = |v: f32| (v * 255.).round() as u8;
            json!({"r": b(c.r), "g": b(c.g), "b": b(c.b)})
        };
        json!({
            "foreground": c(self.fg),
            "background": c(self.bg),
            "palette": self.ansi.iter().map(|h| c(*h)).collect::<Vec<_>>(),
        })
    }

    fn resolve(&self, c: Color) -> Option<Hsla> {
        let rgb8 = |r: u8, g: u8, b: u8| -> Hsla {
            rgb((r as u32) << 16 | (g as u32) << 8 | b as u32).into()
        };
        Some(match c {
            Color::Default => return None,
            Color::Rgb(r, g, b) => rgb8(r, g, b),
            Color::Index(i @ 0..=15) => self.ansi[i as usize],
            Color::Index(i @ 16..=231) => {
                let level = |n: u8| if n == 0 { 0 } else { 55 + 40 * n };
                let i = i - 16;
                rgb8(level(i / 36), level(i / 6 % 6), level(i % 6))
            }
            Color::Index(i) => {
                let v = 8 + 10 * (i - 232);
                rgb8(v, v, v)
            }
        })
    }
}

// ---- drawing -------------------------------------------------------------

/// Width of one column.
pub fn cell_width(window: &Window, cx: &App) -> Pixels {
    let font_id = window
        .text_system()
        .resolve_font(&font(cx.theme().mono_font_family.clone()));
    window
        .text_system()
        .ch_advance(font_id, px(FONT_SIZE))
        .unwrap_or(px(FONT_SIZE * 0.6))
}

/// Where a click landed, in columns and lines.
pub type OnClick = Rc<dyn Fn(usize, usize, &mut Window, &mut App)>;

/// Draw lines on a grid. With `on_click`, rows react to the pointer.
pub fn draw(
    id: impl Into<SharedString>,
    lines: &[Line],
    on_click: Option<OnClick>,
    window: &Window,
    cx: &App,
) -> AnyElement {
    let palette = Palette::of(cx);
    let family = cx.theme().mono_font_family.clone();
    let hover = cx.theme().list_hover;
    let cell = cell_width(window, cx);
    let bounds: Rc<Cell<Bounds<Pixels>>> = Rc::default();
    let links: Vec<_> = lines.iter().map(|l| l.links.clone()).collect();
    let has_links = links.iter().any(|l| !l.is_empty());

    let mut col = div()
        .id(id.into())
        .relative()
        .flex()
        .flex_col()
        .font_family(family.clone())
        .text_size(px(FONT_SIZE))
        .line_height(px(LINE_HEIGHT));
    for (i, line) in lines.iter().enumerate() {
        let mut row = div()
            .id(i)
            .h(px(LINE_HEIGHT))
            .flex_none()
            .whitespace_nowrap()
            .child(styled(line, &palette, &family));
        if on_click.is_some() && !line.is_blank() && !line.is_rule() {
            row = row.hover(move |el| el.bg(hover));
        }
        if !line.links.is_empty() {
            row = row.cursor_pointer();
        }
        col = col.child(row);
    }
    if on_click.is_some() || has_links {
        let seen = bounds.clone();
        col = col
            .child(
                canvas(move |b, _, _| seen.set(b), |_, _, _, _| {})
                    .absolute()
                    .size_full(),
            )
            .on_mouse_down(MouseButton::Left, move |e, window, cx| {
                let at = e.position - bounds.get().origin;
                let x = (at.x / cell).max(0.) as usize;
                let y = (at.y / px(LINE_HEIGHT)).max(0.) as usize;
                let link = links
                    .get(y)
                    .and_then(|l| l.iter().find(|(cols, _)| cols.contains(&x)));
                if let Some((_, url)) = link {
                    if url.starts_with("https://") || url.starts_with("http://") {
                        cx.open_url(url);
                    }
                } else if let Some(f) = &on_click {
                    f(x, y, window, cx);
                }
            });
    }
    col.into_any_element()
}

fn styled(line: &Line, palette: &Palette, family: &SharedString) -> StyledText {
    let runs = line
        .runs
        .iter()
        .map(|(len, s)| {
            let mut fg = palette.resolve(s.fg).unwrap_or(palette.fg);
            let mut bg = palette.resolve(s.bg);
            if s.reverse {
                (fg, bg) = (bg.unwrap_or(palette.bg), Some(fg));
            }
            if s.dim {
                fg = fg.opacity(0.6);
            }
            TextRun {
                len: *len,
                font: Font {
                    weight: if s.bold {
                        FontWeight::BOLD
                    } else {
                        FontWeight::NORMAL
                    },
                    style: if s.italic {
                        FontStyle::Italic
                    } else {
                        FontStyle::Normal
                    },
                    ..font(family.clone())
                },
                color: fg,
                background_color: bg,
                underline: s.underline.then(|| UnderlineStyle {
                    thickness: px(1.),
                    color: Some(fg),
                    wavy: false,
                }),
                strikethrough: s.strike.then(|| StrikethroughStyle {
                    thickness: px(1.),
                    color: Some(fg),
                }),
            }
        })
        .collect();
    StyledText::new(line.text.clone()).with_runs(runs)
}

// ---- keys ----------------------------------------------------------------

/// `shift+ctrl+p` and `ctrl+shift+P` are the same key.
pub fn normalize_key(key: &str) -> String {
    let key = key.to_lowercase();
    // The key itself can be `+`.
    let (mods, name) = match key.strip_suffix("++") {
        Some(m) => (m, "+"),
        None => key.rsplit_once('+').unwrap_or(("", &key)),
    };
    let mut mods: Vec<&str> = mods.split('+').filter(|m| !m.is_empty()).collect();
    mods.sort_unstable();
    mods.push(match name {
        "esc" => "escape",
        "return" => "enter",
        n => n,
    });
    mods.join("+")
}

/// A keystroke in the notation of pi's keybindings.
pub fn key_name(k: &Keystroke) -> String {
    let m = &k.modifiers;
    let mut name = String::new();
    for (on, s) in [
        (m.alt, "alt+"),
        (m.control, "ctrl+"),
        (m.shift, "shift+"),
        (m.platform, "super+"),
    ] {
        if on {
            name.push_str(s);
        }
    }
    name + &k.key.to_lowercase()
}

/// What a terminal sends for a key, or `None` for keys it wouldn't send.
pub fn encode_key(k: &Keystroke) -> Option<String> {
    let m = &k.modifiers;
    let mods = 1 + m.shift as u8 + 2 * m.alt as u8 + 4 * m.control as u8 + 8 * m.platform as u8;
    let csi_u = |code: u32| format!("\x1b[{code};{mods}u");
    // Cursor keys: `ESC [ A`, or `ESC [ 1 ; mods A`.
    let letter = |c: char| {
        if mods == 1 {
            format!("\x1b[{c}")
        } else {
            format!("\x1b[1;{mods}{c}")
        }
    };
    let tilde = |n: u8| {
        if mods == 1 {
            format!("\x1b[{n}~")
        } else {
            format!("\x1b[{n};{mods}~")
        }
    };
    let plain = |s: &str, code: u32| {
        if mods == 1 {
            s.to_string()
        } else {
            csi_u(code)
        }
    };
    Some(match k.key.as_str() {
        "enter" => plain("\r", 13),
        "tab" if mods == 2 => "\x1b[Z".into(),
        "tab" => plain("\t", 9),
        "backspace" => plain("\x7f", 127),
        "escape" => plain("\x1b", 27),
        "space" if mods == 2 => " ".into(),
        "space" => plain(" ", 32),
        "up" => letter('A'),
        "down" => letter('B'),
        "right" => letter('C'),
        "left" => letter('D'),
        "home" => letter('H'),
        "end" => letter('F'),
        "insert" => tilde(2),
        "delete" => tilde(3),
        "pageup" => tilde(5),
        "pagedown" => tilde(6),
        f if f.len() > 1 && f.starts_with('f') && f[1..].parse::<u8>().is_ok() => {
            match f[1..].parse::<u8>().unwrap() {
                n @ 1..=4 if mods == 1 => format!("\x1bO{}", (b'P' + n - 1) as char),
                n @ 1..=4 => letter((b'P' + n - 1) as char),
                5 => tilde(15),
                n @ 6..=10 => tilde(n + 11),
                n @ 11..=12 => tilde(n + 12),
                _ => return None,
            }
        }
        key => {
            // Typed text, including AltGr and Option characters.
            let shortcut = m.control || m.platform || (m.alt && k.key_char.is_none());
            if !shortcut {
                return k.key_char.clone().or_else(|| {
                    Some(if m.shift {
                        key.to_uppercase()
                    } else {
                        key.to_string()
                    })
                });
            }
            let mut chars = key.chars();
            let (Some(c), None) = (chars.next(), chars.next()) else {
                return None;
            };
            csi_u(c as u32)
        }
    })
}

/// Pasted text, marked as such so nothing in it acts as a key.
pub fn encode_paste(text: &str) -> String {
    format!("\x1b[200~{}\x1b[201~", text.replace('\x1b', ""))
}

#[cfg(test)]
mod tests {
    // Not `super::*`: GPUI has a `test` attribute of its own.
    use super::{Color, Keystroke, Line, SessionUi, encode_key, framed, key_name, normalize_key};
    use serde_json::json;

    #[test]
    fn parses_colors_and_links() {
        let l = Line::parse(
            "\x1b[1m\x1b[38;5;4mBold\x1b[0m \x1b]8;;https://a.b\x07here\x1b]8;;\x07 \x1b[48;2;1;2;3m日本\x1b[49m",
        );
        assert_eq!(l.text, "Bold here 日本");
        assert_eq!(l.runs[0].0, 4);
        assert!(l.runs[0].1.bold);
        assert_eq!(l.runs[0].1.fg, Color::Index(4));
        assert_eq!(l.links, vec![(5..9, "https://a.b".to_string())]);
        assert_eq!(l.runs.last().unwrap().1.bg, Color::Rgb(1, 2, 3));
        assert_eq!(l.runs.iter().map(|r| r.0).sum::<usize>(), l.text.len());

        let l = Line::parse("  Open https://example.com/x?y=1 now");
        assert_eq!(l.links[0].0, 7..32);
    }

    #[test]
    fn strips_the_frame() {
        let raw = ["────", "", " Title", "────", " body", "", "────"].map(Line::parse);
        let (inner, skipped) = framed(&raw);
        assert_eq!(skipped, 2);
        assert_eq!(inner.len(), 3);
    }

    #[test]
    fn merges_regions() {
        let mut ui = SessionUi::default();
        ui.apply(&json!({"above": ["plan"], "dialog": {"lines": ["Pick"]}, "shortcuts": ["shift+ctrl+p"]}));
        assert!(ui.takes_keys());
        assert_eq!(ui.shortcuts, ["ctrl+shift+p"]);
        ui.apply(&json!({"dialog": null}));
        assert!(!ui.takes_keys());
        assert_eq!(ui.above.len(), 1);
    }

    #[test]
    fn encodes_keys() {
        let k = |s: &'static str| {
            let mut k = Keystroke::parse(s).unwrap();
            if k.key.chars().count() == 1 && !k.modifiers.control && !k.modifiers.alt {
                k.key_char = Some(if k.modifiers.shift {
                    k.key.to_uppercase()
                } else {
                    k.key.clone()
                });
            }
            encode_key(&k).unwrap()
        };
        assert_eq!(k("enter"), "\r");
        assert_eq!(k("shift-enter"), "\x1b[13;2u");
        assert_eq!(k("up"), "\x1b[A");
        assert_eq!(k("alt-up"), "\x1b[1;3A");
        assert_eq!(k("shift-tab"), "\x1b[Z");
        assert_eq!(k("ctrl-l"), "\x1b[108;5u");
        assert_eq!(k("a"), "a");
        assert_eq!(k("shift-l"), "L");
        assert_eq!(k("pageup"), "\x1b[5~");
        assert_eq!(normalize_key("Shift+Ctrl+P"), "ctrl+shift+p");
        assert_eq!(
            normalize_key(&key_name(&Keystroke::parse("ctrl-alt-g").unwrap())),
            normalize_key("ctrl+alt+g")
        );
    }
}
