//! One Place palettes, taken from `mock.html`'s `:root` tokens.
//!
//! Light: `--bg:#f4f2ee --panel:#fdfcf9 --ink:#1d1f24 --dim:#6b6f78
//! --faint:#a8abb3 --line:#e5e1d8 --accent:#c2410c --accent-soft:#fdeee6
//! --ok:#2f7d4f --card:#ffffff`.
//!
//! Dark is hand-tuned to the same warm-neutral family (not an inversion):
//! deep warm charcoal surfaces, warm off-white ink, the same `#c2410c`
//! accent family softened for dark contrast. The accent is reserved for
//! "needs you" (attention items and unread dots) everywhere.

use iced::theme::Palette;
use iced::Color;
use iced::Theme;

/// The single accent: "needs your attention" in `mock.html`.
pub const ACCENT: Color = Color::from_rgba(
    0xc2 as f32 / 255.0,
    0x41 as f32 / 255.0,
    0x0c as f32 / 255.0,
    1.0,
);
/// Soft accent wash behind mention tags / unread counts (light token).
pub const ACCENT_SOFT_LIGHT: Color = Color::from_rgba(
    0xfd as f32 / 255.0,
    0xee as f32 / 255.0,
    0xe6 as f32 / 255.0,
    1.0,
);
/// Soft accent wash for dark mode.
pub const ACCENT_SOFT_DARK: Color = Color::from_rgba(
    0x3a as f32 / 255.0,
    0x24 as f32 / 255.0,
    0x1a as f32 / 255.0,
    1.0,
);
/// Success green (`--ok` in the mock).
pub const OK_LIGHT: Color = Color::from_rgba(
    0x2f as f32 / 255.0,
    0x7d as f32 / 255.0,
    0x4f as f32 / 255.0,
    1.0,
);
/// Success green, dark-tuned.
pub const OK_DARK: Color = Color::from_rgba(
    0x5f as f32 / 255.0,
    0xc2 as f32 / 255.0,
    0x8a as f32 / 255.0,
    1.0,
);
/// CI-failure red (mock `.tag.ci`).
pub const DANGER_LIGHT: Color = Color::from_rgba(
    0xb3 as f32 / 255.0,
    0x35 as f32 / 255.0,
    0x2c as f32 / 255.0,
    1.0,
);
/// CI-failure red, dark-tuned.
pub const DANGER_DARK: Color = Color::from_rgba(
    0xe5 as f32 / 255.0,
    0x7a as f32 / 255.0,
    0x6f as f32 / 255.0,
    1.0,
);
/// Review green (`--tag.review` background family).
pub const REVIEW_LIGHT: Color = Color::from_rgba(
    0xe9 as f32 / 255.0,
    0xf4 as f32 / 255.0,
    0xec as f32 / 255.0,
    1.0,
);
/// Review green, dark-tuned.
pub const REVIEW_DARK: Color = Color::from_rgba(
    0x1e as f32 / 255.0,
    0x33 as f32 / 255.0,
    0x28 as f32 / 255.0,
    1.0,
);

const fn rgb(hex: u32) -> Color {
    let r = ((hex >> 16) & 0xff) as f32 / 255.0;
    let g = ((hex >> 8) & 0xff) as f32 / 255.0;
    let b = (hex & 0xff) as f32 / 255.0;
    Color::from_rgb(r, g, b)
}

/// Warm-neutral tokens for the active variant, resolved once per view call.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Tokens {
    /// Outer app background (`--bg`).
    pub bg: Color,
    /// Pane surface (`--panel`).
    pub panel: Color,
    /// Primary text (`--ink`).
    pub ink: Color,
    /// Secondary text (`--dim`).
    pub dim: Color,
    /// Tertiary text / labels (`--faint`).
    pub faint: Color,
    /// Hairline dividers (`--line`).
    pub line: Color,
    /// Card surface (`--card`).
    pub card: Color,
    /// Rail wash (`#faf8f3` in the mock).
    pub rail: Color,
    /// Selected-row wash (mock `.src.active` / `.item.selected` shadow family).
    pub selected: Color,
    /// The one accent.
    pub accent: Color,
    /// Accent wash.
    pub accent_soft: Color,
    pub ok: Color,
    pub danger: Color,
    pub review: Color,
    /// Amber for backoff/syncing states in the rail and status bar.
    pub warn: Color,
    /// Per-source brand dots (mock rail + avatars).
    pub slack: Color,
    pub outlook: Color,
    pub gitlab: Color,
    pub github: Color,
}

impl Tokens {
    pub const LIGHT: Tokens = Tokens {
        bg: rgb(0xf4f2ee),
        panel: rgb(0xfdfcf9),
        ink: rgb(0x1d1f24),
        dim: rgb(0x6b6f78),
        faint: rgb(0xa8abb3),
        line: rgb(0xe5e1d8),
        card: rgb(0xffffff),
        rail: rgb(0xfaf8f3),
        selected: rgb(0xffffff),
        accent: ACCENT,
        accent_soft: ACCENT_SOFT_LIGHT,
        ok: OK_LIGHT,
        danger: DANGER_LIGHT,
        review: REVIEW_LIGHT,
        warn: rgb(0xb45309),
        slack: rgb(0x7c3aed),
        outlook: rgb(0x2563eb),
        gitlab: rgb(0xc2410c),
        github: rgb(0xc8c4bb),
    };

    pub const DARK: Tokens = Tokens {
        bg: rgb(0x161513),
        panel: rgb(0x201e1b),
        ink: rgb(0xe8e4db),
        dim: rgb(0xa9a49a),
        faint: rgb(0x7d786e),
        line: rgb(0x37332d),
        card: rgb(0x28251f),
        rail: rgb(0x1b1916),
        selected: rgb(0x2c2924),
        accent: rgb(0xea7a45),
        accent_soft: ACCENT_SOFT_DARK,
        ok: OK_DARK,
        danger: DANGER_DARK,
        review: REVIEW_DARK,
        warn: rgb(0xd97706),
        slack: rgb(0xa78bfa),
        outlook: rgb(0x6ea8ff),
        gitlab: rgb(0xea7a45),
        github: rgb(0x55504a),
    };

    pub fn for_theme(theme: &Theme) -> Tokens {
        // Custom themes expose their palette; everything else follows the
        // built-in Dark base check.
        let p = theme.palette();
        if is_dark_base(p.background) {
            Tokens::DARK
        } else {
            Tokens::LIGHT
        }
    }
}

fn is_dark_base(c: Color) -> bool {
    // ITU-R BT.601 luma on the palette background.
    (0.299 * c.r + 0.587 * c.g + 0.114 * c.b) < 0.5
}

/// The light custom theme (warm off-white family).
pub fn light_theme() -> Theme {
    Theme::custom(
        "one-place-light",
        Palette {
            background: rgb(0xf4f2ee),
            text: rgb(0x1d1f24),
            primary: ACCENT,
            success: OK_LIGHT,
            warning: ACCENT,
            danger: DANGER_LIGHT,
        },
    )
}

/// The dark custom theme (warm charcoal family, hand-tuned).
pub fn dark_theme() -> Theme {
    Theme::custom(
        "one-place-dark",
        Palette {
            background: rgb(0x201e1b),
            text: rgb(0xe8e4db),
            primary: rgb(0xea7a45),
            success: OK_DARK,
            warning: rgb(0xea7a45),
            danger: DANGER_DARK,
        },
    )
}
