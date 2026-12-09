//! Semantic styles for every screen. Rendering code asks for a role (accent, muted, ok…)
//! instead of a colour, so the same layout works with any palette, in truecolor,
//! 256-colour and monochrome terminals.

use std::{cell::Cell, sync::OnceLock, time::Instant};

use ratatui::{
    Frame,
    layout::Rect,
    style::{Color, Modifier, Style},
    text::Span,
    widgets::{Block, BorderType, Clear, Padding},
};
use serde::Deserialize;

use crate::jira::IssueStatus;

/// The `[ui] theme` setting.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "kebab-case")]
pub enum ThemeName {
    /// Violet on the terminal's own background.
    #[default]
    #[serde(alias = "auto")]
    Workgents,
    /// Terminal default colours with bold and reverse video only.
    Mono,
    SolarizedDark,
    SolarizedLight,
    GruvboxDark,
    GruvboxLight,
    Nord,
    Dracula,
    CatppuccinMocha,
    TokyoNight,
    RosePine,
}

impl ThemeName {
    pub const ALL: [Self; 11] = [
        Self::Workgents,
        Self::Mono,
        Self::SolarizedDark,
        Self::SolarizedLight,
        Self::GruvboxDark,
        Self::GruvboxLight,
        Self::Nord,
        Self::Dracula,
        Self::CatppuccinMocha,
        Self::TokyoNight,
        Self::RosePine,
    ];

    /// The config value for this theme.
    pub fn name(self) -> &'static str {
        match self {
            Self::Workgents => "workgents",
            Self::Mono => "mono",
            Self::SolarizedDark => "solarized-dark",
            Self::SolarizedLight => "solarized-light",
            Self::GruvboxDark => "gruvbox-dark",
            Self::GruvboxLight => "gruvbox-light",
            Self::Nord => "nord",
            Self::Dracula => "dracula",
            Self::CatppuccinMocha => "catppuccin-mocha",
            Self::TokyoNight => "tokyo-night",
            Self::RosePine => "rose-pine",
        }
    }

    fn palette(self) -> Option<Palette> {
        Some(match self {
            Self::Mono => return None,
            Self::Workgents => WORKGENTS,
            Self::SolarizedDark => SOLARIZED_DARK,
            Self::SolarizedLight => SOLARIZED_LIGHT,
            Self::GruvboxDark => GRUVBOX_DARK,
            Self::GruvboxLight => GRUVBOX_LIGHT,
            Self::Nord => NORD,
            Self::Dracula => DRACULA,
            Self::CatppuccinMocha => CATPPUCCIN_MOCHA,
            Self::TokyoNight => TOKYO_NIGHT,
            Self::RosePine => ROSE_PINE,
        })
    }
}

/// A `#rrggbb` colour from the config.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(try_from = "String")]
pub struct Hex(pub Rgb);

impl TryFrom<String> for Hex {
    type Error = String;

    fn try_from(value: String) -> Result<Self, String> {
        let digits = value
            .strip_prefix('#')
            .filter(|d| d.len() == 6 && d.chars().all(|c| c.is_ascii_hexdigit()))
            .ok_or_else(|| format!("invalid colour {value:?}; use #rrggbb"))?;
        let byte = |i: usize| u8::from_str_radix(&digits[i..i + 2], 16).unwrap_or(0);
        Ok(Self((byte(0), byte(2), byte(4))))
    }
}

/// `[ui.colors]`: per-role overrides on top of the chosen theme.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct ColorOverrides {
    pub background: Option<Hex>,
    pub foreground: Option<Hex>,
    pub accent: Option<Hex>,
    pub accent2: Option<Hex>,
    pub muted: Option<Hex>,
    pub faint: Option<Hex>,
    pub border: Option<Hex>,
    pub ok: Option<Hex>,
    pub warn: Option<Hex>,
    pub err: Option<Hex>,
    pub info: Option<Hex>,
    pub selection: Option<Hex>,
    pub selection_text: Option<Hex>,
    pub pill_text: Option<Hex>,
}

/// The `[ui]` table.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(default, deny_unknown_fields)]
pub struct UiConfig {
    pub theme: ThemeName,
    /// Keep the terminal's own background and text colour instead of the theme's.
    pub transparent: bool,
    /// Capture the mouse for clicks and scrolling. Off restores the terminal's own text
    /// selection without holding a modifier key.
    pub mouse: bool,
    /// A macOS notification when an agent starts waiting on you.
    pub notify: bool,
    /// The Projects tab to open on: `jira` or `github` (`[` and `]` switch).
    pub source: crate::config::Source,
    pub colors: ColorOverrides,
}

impl Default for UiConfig {
    fn default() -> Self {
        Self {
            theme: ThemeName::default(),
            transparent: false,
            mouse: true,
            notify: true,
            source: crate::config::Source::Jira,
            colors: ColorOverrides::default(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Depth {
    Mono,
    Ansi256,
    TrueColor,
}

impl Depth {
    pub fn detect(theme: ThemeName) -> Self {
        let env = |name| std::env::var(name).unwrap_or_default();
        if theme == ThemeName::Mono || !env("NO_COLOR").is_empty() || env("TERM") == "dumb" {
            Self::Mono
        } else if matches!(env("COLORTERM").as_str(), "truecolor" | "24bit") {
            Self::TrueColor
        } else {
            Self::Ansi256
        }
    }
}

thread_local! {
    // The UI draws on one thread; tests can pick a theme per test thread.
    static CURRENT: Cell<&'static Theme> =
        Cell::new(Box::leak(Box::new(Theme::build(&UiConfig::default(), Depth::TrueColor))));
}

/// Make `theme` current for this thread. Called once at startup (and by tests).
pub fn install(theme: Theme) {
    let theme: &'static Theme = Box::leak(Box::new(theme));
    CURRENT.with(|t| t.set(theme));
}

pub fn theme() -> &'static Theme {
    CURRENT.with(Cell::get)
}

/// Braille spinner frame for loading states, shared by every view.
pub fn spinner() -> char {
    const FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];
    static START: OnceLock<Instant> = OnceLock::new();
    let elapsed = START.get_or_init(Instant::now).elapsed().as_millis();
    FRAMES[(elapsed / 90) as usize % FRAMES.len()]
}

/// Clear an area for a dialog, keeping the theme background.
pub fn clear(frame: &mut Frame<'_>, area: Rect) {
    frame.render_widget(Clear, area);
    paint(frame, area);
}

/// Fill an area with the theme's background and text colour, if it has them.
pub fn paint(frame: &mut Frame<'_>, area: Rect) {
    let t = theme();
    if t.painted {
        let area = area.intersection(frame.area());
        frame.buffer_mut().set_style(area, t.base);
    }
}

#[derive(Clone)]
pub struct Theme {
    pub color: bool,
    /// Whether the theme paints its own background over the terminal's.
    pub painted: bool,
    /// Reset style plus the theme's background and text colours.
    pub base: Style,
    /// Plain body text.
    pub text: Style,
    pub bold: Style,
    /// Secondary text: counts, hints, column headings.
    pub muted: Style,
    /// Tertiary text: tree guides, separators, dimmed context rows.
    pub faint: Style,
    pub accent: Style,
    /// A key name in a shortcut legend.
    pub key: Style,
    pub border: Style,
    pub border_focus: Style,
    pub border_type: BorderType,
    pub border_type_focus: BorderType,
    pub title: Style,
    pub title_focus: Style,
    /// Filled badge: active tab, active filter chip.
    pub pill: Style,
    /// Section headings inside panels and dialogs.
    pub heading: Style,
    /// Background for the focused selection; cells without their own colour get `selection_fg`.
    pub selection: Style,
    pub selection_fg: Color,
    /// Selection in an unfocused list.
    pub selection_idle: Style,
    pub ok: Style,
    pub warn: Style,
    pub err: Style,
    pub info: Style,
    pub err_pill: Style,
    /// Background dimming behind dialogs.
    pub backdrop: Style,
    ramp: Option<(Rgb, Rgb)>,
    depth: Depth,
}

impl Theme {
    pub fn build(ui: &UiConfig, depth: Depth) -> Self {
        let Some(mut p) = ui.theme.palette().filter(|_| depth != Depth::Mono) else {
            return MONO;
        };
        p.apply(&ui.colors);
        if ui.transparent {
            p.bg = None;
            p.fg = None;
        }
        Self::colored(&p, depth)
    }

    fn colored(p: &Palette, depth: Depth) -> Self {
        let c = |rgb: Rgb| match depth {
            Depth::TrueColor => Color::Rgb(rgb.0, rgb.1, rgb.2),
            _ => Color::Indexed(to_ansi256(rgb)),
        };
        let fg = |rgb| Style::new().fg(c(rgb));
        let pill = |bg| Style::new().fg(c(p.ink)).bg(c(bg)).add_modifier(BOLD);
        let mut base = Style::reset();
        if let Some(bg) = p.bg {
            base = base.bg(c(bg));
        }
        if let Some(text) = p.fg {
            base = base.fg(c(text));
        }
        Self {
            color: true,
            painted: p.bg.is_some(),
            base,
            text: Style::new(),
            bold: Style::new().add_modifier(BOLD),
            muted: fg(p.muted),
            faint: fg(p.faint),
            accent: fg(p.accent).add_modifier(BOLD),
            key: fg(p.accent).add_modifier(BOLD),
            border: fg(p.border),
            border_focus: fg(p.accent),
            border_type: BorderType::Rounded,
            border_type_focus: BorderType::Rounded,
            title: fg(p.muted).add_modifier(BOLD),
            title_focus: fg(p.accent).add_modifier(BOLD),
            pill: pill(p.accent),
            heading: fg(p.accent).add_modifier(BOLD),
            selection: Style::new().bg(c(p.selection)),
            selection_fg: c(p.selection_fg),
            selection_idle: Style::new().add_modifier(BOLD),
            ok: fg(p.ok),
            warn: fg(p.warn),
            err: fg(p.err),
            info: fg(p.info),
            err_pill: pill(p.err),
            backdrop: Style::new().add_modifier(Modifier::DIM),
            ramp: Some((p.accent, p.accent2)),
            depth,
        }
    }

    /// A selected form field: the selection background with a readable foreground.
    pub fn field_selected(&self) -> Style {
        if self.color {
            self.selection.fg(self.selection_fg)
        } else {
            self.selection
        }
    }

    /// A point `at` (0.0–1.0) along the accent gradient, for the splash wordmark.
    pub fn gradient(&self, at: f32) -> Style {
        let Some((from, to)) = self.ramp else {
            return self.bold;
        };
        let at = at.clamp(0.0, 1.0);
        let mix = |a: u8, b: u8| (f32::from(a) + (f32::from(b) - f32::from(a)) * at).round() as u8;
        let rgb = (mix(from.0, to.0), mix(from.1, to.1), mix(from.2, to.2));
        let color = match self.depth {
            Depth::TrueColor => Color::Rgb(rgb.0, rgb.1, rgb.2),
            _ => Color::Indexed(to_ansi256(rgb)),
        };
        Style::new().fg(color).add_modifier(BOLD)
    }
}

/// A focused dialog frame with a horizontal margin inside the border.
pub fn dialog_block(title: &str) -> Block<'_> {
    let t = theme();
    Block::bordered()
        .border_type(t.border_type_focus)
        .border_style(t.border_focus)
        .title(Span::styled(title, t.title_focus))
        .padding(Padding::horizontal(1))
}

const BOLD: Modifier = Modifier::BOLD;

pub type Rgb = (u8, u8, u8);

#[derive(Clone, Copy)]
struct Palette {
    /// `None` keeps the terminal's own background and text colour.
    bg: Option<Rgb>,
    fg: Option<Rgb>,
    accent: Rgb,
    /// Second gradient stop for the splash wordmark.
    accent2: Rgb,
    muted: Rgb,
    faint: Rgb,
    border: Rgb,
    ok: Rgb,
    warn: Rgb,
    err: Rgb,
    info: Rgb,
    /// Text on filled pills.
    ink: Rgb,
    selection: Rgb,
    selection_fg: Rgb,
}

impl Palette {
    fn apply(&mut self, o: &ColorOverrides) {
        let set = |slot: &mut Rgb, value: Option<Hex>| {
            if let Some(Hex(rgb)) = value {
                *slot = rgb;
            }
        };
        if let Some(Hex(rgb)) = o.background {
            self.bg = Some(rgb);
        }
        if let Some(Hex(rgb)) = o.foreground {
            self.fg = Some(rgb);
        }
        set(&mut self.accent, o.accent);
        set(&mut self.accent2, o.accent2);
        set(&mut self.muted, o.muted);
        set(&mut self.faint, o.faint);
        set(&mut self.border, o.border);
        set(&mut self.ok, o.ok);
        set(&mut self.warn, o.warn);
        set(&mut self.err, o.err);
        set(&mut self.info, o.info);
        set(&mut self.selection, o.selection);
        set(&mut self.selection_fg, o.selection_text);
        set(&mut self.ink, o.pill_text);
    }
}

/// Nearest xterm-256 colour: the 6×6×6 cube or the grey ramp, whichever is closer.
fn to_ansi256((r, g, b): Rgb) -> u8 {
    const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
    let nearest = |v: u8| {
        (0..6)
            .min_by_key(|&i| (i32::from(LEVELS[i]) - i32::from(v)).abs())
            .unwrap_or(0)
    };
    let (ri, gi, bi) = (nearest(r), nearest(g), nearest(b));
    let cube = (LEVELS[ri], LEVELS[gi], LEVELS[bi]);
    let mean = (u32::from(r) + u32::from(g) + u32::from(b)) / 3;
    let grey_index = ((mean.saturating_sub(3)) / 10).min(23) as u8;
    let grey = 8 + 10 * grey_index;
    let distance = |(x, y, z): Rgb| {
        let d = |a: u8, b: u8| (i32::from(a) - i32::from(b)).pow(2);
        d(x, r) + d(y, g) + d(z, b)
    };
    if distance((grey, grey, grey)) < distance(cube) {
        232 + grey_index
    } else {
        16 + 36 * ri as u8 + 6 * gi as u8 + bi as u8
    }
}

// Mid-tone hues stay legible on both light and dark terminal backgrounds; every filled
// surface sets its own foreground.
const WORKGENTS: Palette = Palette {
    bg: None,
    fg: None,
    accent: (139, 124, 246),
    accent2: (72, 169, 230),
    muted: (138, 143, 152),
    faint: (98, 102, 112),
    border: (78, 82, 94),
    ok: (46, 182, 125),
    warn: (226, 163, 54),
    err: (235, 87, 87),
    info: (72, 169, 230),
    ink: (16, 16, 24),
    selection: (46, 42, 78),
    selection_fg: (238, 236, 255),
};

// https://ethanschoonover.com/solarized/
const SOLARIZED_DARK: Palette = Palette {
    bg: Some((0x00, 0x2b, 0x36)),
    fg: Some((0x93, 0xa1, 0xa1)),
    accent: (0x26, 0x8b, 0xd2),
    accent2: (0x2a, 0xa1, 0x98),
    muted: (0x83, 0x94, 0x96),
    faint: (0x58, 0x6e, 0x75),
    border: (0x2b, 0x4a, 0x55),
    ok: (0x85, 0x99, 0x00),
    warn: (0xb5, 0x89, 0x00),
    err: (0xdc, 0x32, 0x2f),
    info: (0x2a, 0xa1, 0x98),
    ink: (0x00, 0x2b, 0x36),
    selection: (0x07, 0x36, 0x42),
    selection_fg: (0xee, 0xe8, 0xd5),
};

const SOLARIZED_LIGHT: Palette = Palette {
    bg: Some((0xfd, 0xf6, 0xe3)),
    fg: Some((0x58, 0x6e, 0x75)),
    accent: (0x26, 0x8b, 0xd2),
    accent2: (0x6c, 0x71, 0xc4),
    muted: (0x65, 0x7b, 0x83),
    faint: (0x93, 0xa1, 0xa1),
    border: (0xd6, 0xd0, 0xbc),
    ok: (0x85, 0x99, 0x00),
    warn: (0xb5, 0x89, 0x00),
    err: (0xdc, 0x32, 0x2f),
    info: (0x2a, 0xa1, 0x98),
    ink: (0xfd, 0xf6, 0xe3),
    selection: (0xee, 0xe8, 0xd5),
    selection_fg: (0x07, 0x36, 0x42),
};

// https://github.com/morhetz/gruvbox
const GRUVBOX_DARK: Palette = Palette {
    bg: Some((0x28, 0x28, 0x28)),
    fg: Some((0xeb, 0xdb, 0xb2)),
    accent: (0xfe, 0x80, 0x19),
    accent2: (0xfa, 0xbd, 0x2f),
    muted: (0xa8, 0x99, 0x84),
    faint: (0x7c, 0x6f, 0x64),
    border: (0x50, 0x49, 0x45),
    ok: (0xb8, 0xbb, 0x26),
    warn: (0xfa, 0xbd, 0x2f),
    err: (0xfb, 0x49, 0x34),
    info: (0x83, 0xa5, 0x98),
    ink: (0x28, 0x28, 0x28),
    selection: (0x3c, 0x38, 0x36),
    selection_fg: (0xfb, 0xf1, 0xc7),
};

const GRUVBOX_LIGHT: Palette = Palette {
    bg: Some((0xfb, 0xf1, 0xc7)),
    fg: Some((0x3c, 0x38, 0x36)),
    accent: (0xaf, 0x3a, 0x03),
    accent2: (0xb5, 0x76, 0x14),
    muted: (0x7c, 0x6f, 0x64),
    faint: (0xa8, 0x99, 0x84),
    border: (0xd5, 0xc4, 0xa1),
    ok: (0x79, 0x74, 0x0e),
    warn: (0xb5, 0x76, 0x14),
    err: (0x9d, 0x00, 0x06),
    info: (0x07, 0x66, 0x78),
    ink: (0xfb, 0xf1, 0xc7),
    selection: (0xeb, 0xdb, 0xb2),
    selection_fg: (0x28, 0x28, 0x28),
};

// https://www.nordtheme.com/
const NORD: Palette = Palette {
    bg: Some((0x2e, 0x34, 0x40)),
    fg: Some((0xd8, 0xde, 0xe9)),
    accent: (0x88, 0xc0, 0xd0),
    accent2: (0x81, 0xa1, 0xc1),
    muted: (0x9a, 0xa3, 0xb5),
    faint: (0x61, 0x6e, 0x88),
    border: (0x4c, 0x56, 0x6a),
    ok: (0xa3, 0xbe, 0x8c),
    warn: (0xeb, 0xcb, 0x8b),
    err: (0xbf, 0x61, 0x6a),
    info: (0x81, 0xa1, 0xc1),
    ink: (0x2e, 0x34, 0x40),
    selection: (0x43, 0x4c, 0x5e),
    selection_fg: (0xec, 0xef, 0xf4),
};

// https://draculatheme.com/
const DRACULA: Palette = Palette {
    bg: Some((0x28, 0x2a, 0x36)),
    fg: Some((0xf8, 0xf8, 0xf2)),
    accent: (0xbd, 0x93, 0xf9),
    accent2: (0xff, 0x79, 0xc6),
    muted: (0xa4, 0xab, 0xcb),
    faint: (0x62, 0x72, 0xa4),
    border: (0x44, 0x47, 0x5a),
    ok: (0x50, 0xfa, 0x7b),
    warn: (0xf1, 0xfa, 0x8c),
    err: (0xff, 0x55, 0x55),
    info: (0x8b, 0xe9, 0xfd),
    ink: (0x28, 0x2a, 0x36),
    selection: (0x44, 0x47, 0x5a),
    selection_fg: (0xf8, 0xf8, 0xf2),
};

// https://catppuccin.com/palette (Mocha)
const CATPPUCCIN_MOCHA: Palette = Palette {
    bg: Some((0x1e, 0x1e, 0x2e)),
    fg: Some((0xcd, 0xd6, 0xf4)),
    accent: (0xcb, 0xa6, 0xf7),
    accent2: (0x89, 0xb4, 0xfa),
    muted: (0xa6, 0xad, 0xc8),
    faint: (0x6c, 0x70, 0x86),
    border: (0x45, 0x47, 0x5a),
    ok: (0xa6, 0xe3, 0xa1),
    warn: (0xf9, 0xe2, 0xaf),
    err: (0xf3, 0x8b, 0xa8),
    info: (0x89, 0xdc, 0xeb),
    ink: (0x1e, 0x1e, 0x2e),
    selection: (0x31, 0x32, 0x44),
    selection_fg: (0xcd, 0xd6, 0xf4),
};

// https://github.com/folke/tokyonight.nvim (Night)
const TOKYO_NIGHT: Palette = Palette {
    bg: Some((0x1a, 0x1b, 0x26)),
    fg: Some((0xc0, 0xca, 0xf5)),
    accent: (0x7a, 0xa2, 0xf7),
    accent2: (0xbb, 0x9a, 0xf7),
    muted: (0xa9, 0xb1, 0xd6),
    faint: (0x56, 0x5f, 0x89),
    border: (0x3b, 0x42, 0x61),
    ok: (0x9e, 0xce, 0x6a),
    warn: (0xe0, 0xaf, 0x68),
    err: (0xf7, 0x76, 0x8e),
    info: (0x7d, 0xcf, 0xff),
    ink: (0x1a, 0x1b, 0x26),
    selection: (0x28, 0x34, 0x57),
    selection_fg: (0xc0, 0xca, 0xf5),
};

// https://rosepinetheme.com/palette
const ROSE_PINE: Palette = Palette {
    bg: Some((0x19, 0x17, 0x24)),
    fg: Some((0xe0, 0xde, 0xf4)),
    accent: (0xc4, 0xa7, 0xe7),
    accent2: (0xeb, 0xbc, 0xba),
    muted: (0x90, 0x8c, 0xaa),
    faint: (0x6e, 0x6a, 0x86),
    border: (0x40, 0x3d, 0x52),
    ok: (0x9c, 0xcf, 0xd8),
    warn: (0xf6, 0xc1, 0x77),
    err: (0xeb, 0x6f, 0x92),
    info: (0x31, 0x74, 0x8f),
    ink: (0x19, 0x17, 0x24),
    selection: (0x26, 0x23, 0x3a),
    selection_fg: (0xe0, 0xde, 0xf4),
};

// Use the terminal's own foreground and background throughout.
const MONO: Theme = {
    let bold = Style::new().add_modifier(BOLD);
    let reversed = bold.add_modifier(Modifier::REVERSED);
    let dim = Style::new().add_modifier(Modifier::DIM);
    Theme {
        color: false,
        painted: false,
        base: Style::reset(),
        text: Style::new(),
        bold,
        muted: Style::new(),
        faint: dim,
        accent: bold,
        key: bold,
        border: Style::new(),
        border_focus: Style::new(),
        border_type: BorderType::Rounded,
        border_type_focus: BorderType::Thick,
        title: Style::new(),
        title_focus: bold,
        pill: reversed,
        heading: reversed,
        selection: reversed,
        selection_fg: Color::Reset,
        selection_idle: bold,
        ok: Style::new(),
        warn: bold,
        err: bold,
        info: Style::new(),
        err_pill: reversed,
        backdrop: dim,
        ramp: None,
        depth: Depth::Mono,
    }
};

/// Jira workflow statuses are free text; group them by the words teams commonly use.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StatusKind {
    Todo,
    Active,
    Blocked,
    Done,
}

impl StatusKind {
    /// Prefer Jira's own status category; fall back to the workflow status name.
    pub fn of(status: &str, category: Option<IssueStatus>) -> Self {
        let name = status.to_lowercase();
        let blocked = ["block", "hold", "stuck", "impediment"]
            .iter()
            .any(|w| name.contains(w));
        match category {
            Some(IssueStatus::Done) => Self::Done,
            Some(IssueStatus::InProgress | IssueStatus::Todo) if blocked => Self::Blocked,
            Some(IssueStatus::InProgress) => Self::Active,
            Some(IssueStatus::Todo) => Self::Todo,
            _ => Self::from_name(&name),
        }
    }

    fn from_name(status: &str) -> Self {
        let has = |words: &[&str]| words.iter().any(|w| status.contains(w));
        if has(&[
            "done", "closed", "resolved", "complete", "released", "shipped", "merged",
        ]) {
            Self::Done
        } else if has(&["block", "hold", "stuck", "impediment"]) {
            Self::Blocked
        } else if has(&[
            "progress", "review", "doing", "develop", "testing", "qa", "active",
        ]) {
            Self::Active
        } else {
            Self::Todo
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Self::Todo => "○",
            Self::Active => "◐",
            Self::Blocked => "⊘",
            Self::Done => "●",
        }
    }

    pub fn style(self, theme: &Theme) -> Style {
        match self {
            Self::Todo => theme.muted,
            Self::Active => theme.info,
            Self::Blocked => theme.err,
            Self::Done => theme.ok,
        }
    }
}

/// Jira issue types, coloured like Jira's own icons (epic purple, story green, bug red,
/// task blue).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IssueKind {
    Epic,
    Story,
    Bug,
    Task,
    Subtask,
    Other,
    Unknown,
}

impl IssueKind {
    pub fn of(kind: Option<&str>) -> Self {
        let Some(kind) = kind.map(str::to_lowercase) else {
            return Self::Unknown;
        };
        if kind.contains("epic") {
            Self::Epic
        } else if kind.contains("bug") || kind.contains("defect") || kind.contains("incident") {
            Self::Bug
        } else if kind.contains("sub") {
            Self::Subtask
        } else if kind.contains("story") || kind.contains("feature") {
            Self::Story
        } else if kind.contains("task") || kind.contains("chore") {
            Self::Task
        } else {
            Self::Other
        }
    }

    pub fn icon(self) -> &'static str {
        match self {
            Self::Epic => "◆",
            Self::Story => "■",
            Self::Bug => "✱",
            Self::Task => "✔",
            Self::Subtask => "◦",
            Self::Other => "▪",
            Self::Unknown => " ",
        }
    }

    pub fn style(self, theme: &Theme) -> Style {
        match self {
            Self::Epic => theme.accent,
            Self::Story => theme.ok,
            Self::Bug => theme.err,
            Self::Task => theme.info,
            Self::Subtask | Self::Other | Self::Unknown => theme.muted,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn groups_common_workflow_statuses() {
        for (status, kind) in [
            ("To Do", StatusKind::Todo),
            ("Open", StatusKind::Todo),
            ("In Progress", StatusKind::Active),
            ("Code Review", StatusKind::Active),
            ("Blocked", StatusKind::Blocked),
            ("Done", StatusKind::Done),
            ("Closed", StatusKind::Done),
        ] {
            assert_eq!(StatusKind::of(status, None), kind, "{status}");
        }
        // Jira's category wins over the name, so custom workflow names colour correctly.
        let done = Some(IssueStatus::Done);
        assert_eq!(StatusKind::of("Verified", done), StatusKind::Done);
        assert_eq!(StatusKind::of("Live", done), StatusKind::Done);
        assert_eq!(
            StatusKind::of("Blocked", Some(IssueStatus::InProgress)),
            StatusKind::Blocked
        );
        assert_eq!(IssueKind::of(Some("Sub-task")), IssueKind::Subtask);
        assert_eq!(IssueKind::of(Some("Story")), IssueKind::Story);
    }

    #[test]
    fn mono_theme_sets_no_colours() {
        let t = &MONO;
        for style in [
            t.text,
            t.bold,
            t.muted,
            t.faint,
            t.accent,
            t.key,
            t.border,
            t.border_focus,
            t.title,
            t.title_focus,
            t.pill,
            t.heading,
            t.selection,
            t.selection_idle,
            t.ok,
            t.warn,
            t.err,
            t.info,
            t.err_pill,
            t.backdrop,
        ] {
            assert_eq!((style.fg, style.bg), (None, None));
        }
    }

    #[test]
    fn every_theme_builds_at_every_depth_and_mono_wins() {
        for name in ThemeName::ALL {
            let ui = UiConfig {
                theme: name,
                ..UiConfig::default()
            };
            for depth in [Depth::Mono, Depth::Ansi256, Depth::TrueColor] {
                let theme = Theme::build(&ui, depth);
                assert_eq!(theme.color, name != ThemeName::Mono && depth != Depth::Mono);
                if depth == Depth::Ansi256 && theme.color {
                    assert!(matches!(theme.accent.fg, Some(Color::Indexed(_))));
                }
            }
        }
    }

    #[test]
    fn parses_names_overrides_and_rejects_bad_colours() {
        let ui: UiConfig = toml::from_str(
            "theme = \"gruvbox-dark\"\ntransparent = true\n[colors]\naccent = \"#FF0080\"\n",
        )
        .unwrap();
        assert_eq!(ui.theme, ThemeName::GruvboxDark);
        let theme = Theme::build(&ui, Depth::TrueColor);
        assert_eq!(theme.accent.fg, Some(Color::Rgb(255, 0, 128)));
        assert!(!theme.painted);
        let auto: UiConfig = toml::from_str("theme = \"auto\"").unwrap();
        assert_eq!(auto.theme, ThemeName::Workgents);
        assert!(toml::from_str::<UiConfig>("[colors]\naccent = \"violet\"").is_err());
        assert!(toml::from_str::<UiConfig>("theme = \"purple\"").is_err());
        assert!(toml::from_str::<UiConfig>("[colors]\nbogus = \"#000000\"").is_err());
    }

    #[test]
    fn maps_to_nearby_ansi256_colours() {
        assert_eq!(to_ansi256((0, 0, 0)), 16);
        assert_eq!(to_ansi256((255, 255, 255)), 231);
        assert_eq!(to_ansi256((0x28, 0x28, 0x28)), 235);
        assert_eq!(to_ansi256((255, 0, 0)), 196);
    }
}
