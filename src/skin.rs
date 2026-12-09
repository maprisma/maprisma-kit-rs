//! Settings › Skin, the six App Skins of the Maprisma family: Native (the desktop theme stays as
//! it is) plus Synthwave, Cozy, Terminal, Disco and Zen, first made for Maprisma Lights
//! (`maprisma-hue-lights`).
//!
//! The choice lives under [`KEY`] in each app's settings JSON; a missing or unknown value is
//! `"native"` ([`normalize`]). A skin's [`Style`] gives the window colours (a [`look::Palette`]
//! for [`theme`]) and the tints for [`card`], [`sub_card`] and [`pill`]. The kit brings no texts:
//! [`label`] takes the app's own `tr`.
//!
//! [`apply_popup`] (an applet popup) needs the feature `skin-applet`.

use cosmic::iced::widget::container as iced_container;
use cosmic::iced::{Background, Border, Color, Length};
use cosmic::widget::{container, space};
use cosmic::{Element, theme as ctheme};

use crate::{corners, look};

/// The settings JSON key of the skin choice.
pub const KEY: &str = "skin";

/// The skins in menu order; the first is Native.
pub const SKINS: [&str; 6] = ["native", "synthwave", "cozy", "terminal", "disco", "zen"];

/// The colours of a non-native skin.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Style {
    /// Accent (pills, highlights).
    pub accent: Color,
    /// The accent as RGB, for the theme palette.
    pub accent_rgb: [u8; 3],
    /// Card, sub-card and pill borders.
    pub border_tint: Color,
    /// Card and sub-card backgrounds.
    pub bg_tint: Color,
    /// The window background.
    pub window_bg: [u8; 3],
    /// The text colour.
    pub foreground: [u8; 3],
    /// Card border width.
    pub border_width: f32,
}

impl Style {
    /// The palette [`look::theme_from`] builds the skin's theme from (accent, background, text;
    /// the status colours stay the theme's own).
    pub fn palette(&self) -> look::Palette {
        look::Palette {
            accent: Some(self.accent_rgb),
            background: Some(self.window_bg),
            foreground: Some(self.foreground),
            red: None,
            yellow: None,
            green: None,
        }
    }
}

/// A known skin as it is, anything else `"native"` (case matters, as in the settings files).
pub fn normalize(skin: &str) -> &'static str {
    SKINS.iter().find(|s| **s == skin).copied().unwrap_or("native")
}

const fn rgb(c: [u8; 3]) -> Color {
    Color::from_rgb8(c[0], c[1], c[2])
}

const fn make(
    accent: [u8; 3],
    border: [u8; 3],
    bg: [u8; 3],
    window_bg: [u8; 3],
    foreground: [u8; 3],
    border_width: f32,
) -> Style {
    Style {
        accent: rgb(accent),
        accent_rgb: accent,
        border_tint: rgb(border),
        bg_tint: rgb(bg),
        window_bg,
        foreground,
        border_width,
    }
}

/// The skin's colours; `None` for Native (and unknown skins), so the desktop theme stays.
pub fn style(skin: &str) -> Option<Style> {
    Some(match normalize(skin) {
        "synthwave" => make(
            [0xff, 0x2e, 0x93],
            [0x00, 0xe5, 0xff],
            [0x3a, 0x12, 0x59],
            [0x13, 0x09, 0x24],
            [0xf4, 0xea, 0xff],
            1.5,
        ),
        "cozy" => make(
            [0xf0, 0x9a, 0x36],
            [0xe0, 0x82, 0x2a],
            [0x59, 0x30, 0x12],
            [0x21, 0x15, 0x0e],
            [0xf5, 0xe8, 0xd6],
            1.25,
        ),
        "terminal" => make(
            [0x2c, 0xe8, 0x68],
            [0x22, 0xc5, 0x5e],
            [0x0d, 0x38, 0x1a],
            [0x09, 0x13, 0x0b],
            [0xd2, 0xfc, 0xe0],
            1.25,
        ),
        "disco" => make(
            [0xd9, 0x46, 0xef],
            [0xfa, 0xcc, 0x15],
            [0x4c, 0x16, 0x66],
            [0x1c, 0x0c, 0x2b],
            [0xf8, 0xec, 0xff],
            1.5,
        ),
        "zen" => make(
            [0x52, 0xb7, 0x98],
            [0x64, 0xc2, 0xa4],
            [0x1e, 0x38, 0x32],
            [0x14, 0x1d, 0x1c],
            [0xe2, 0xf0, 0xec],
            1.0,
        ),
        _ => return None,
    })
}

/// The skin's name through the app's `tr` (English source texts "Native", "Synthwave", "Cozy",
/// "Terminal", "Disco", "Zen"). An English-only app passes `String::from` or `|s| s`.
pub fn label<R>(skin: &str, tr: impl FnOnce(&'static str) -> R) -> R {
    tr(match normalize(skin) {
        "synthwave" => "Synthwave",
        "cozy" => "Cozy",
        "terminal" => "Terminal",
        "disco" => "Disco",
        "zen" => "Zen",
        _ => "Native",
    })
}

/// `color` with alpha `a`.
pub fn alpha(mut color: Color, a: f32) -> Color {
    color.a = a;
    color
}

/// The theme for this skin and Settings › Corners choice: a skin's own colours with the chosen
/// radius, else [`corners::theme`] (`None` for Native on COSMIC with desktop corners).
pub fn theme(skin: &str, corners_choice: &str) -> Option<cosmic::Theme> {
    match style(skin) {
        Some(st) => {
            let radius = corners::radius(corners_choice, corners::desktop_radius());
            Some(look::theme_from(&st.palette(), Some(radius)))
        }
        None => corners::theme(corners_choice),
    }
}

/// The whole app's theme (a `--window`'s title bar too) for this skin and corners, else the
/// system's; and the window's zoom for the desktop's text size.
pub fn set_app_theme<M: Send + 'static>(
    skin: &str,
    corners_choice: &str,
) -> cosmic::Task<cosmic::Action<M>> {
    let theme = theme(skin, corners_choice).unwrap_or_else(cosmic::theme::system_preference);
    cosmic::Task::batch([
        cosmic::command::set_theme(theme),
        cosmic::command::set_scaling_factor(look::text_scale()),
    ])
}

/// A standalone window's content (`--window`) drawn with the skin or corners theme and the
/// window's background.
pub fn apply_window<'a, M: 'a>(
    skin: &str,
    corners_choice: &str,
    content: impl Into<Element<'a, M>>,
) -> Element<'a, M> {
    match theme(skin, corners_choice) {
        Some(theme) => cosmic::iced::widget::themer(Some(theme), content)
            .background(look::window_background)
            .text_color(|t: &cosmic::Theme| t.cosmic().on_bg_color().into())
            .into(),
        None => content.into(),
    }
}

/// An applet popup: `content` in `popup_container`, drawn with the skin or corners theme; a
/// non-native skin also paints the popup's background and text in its colours.
#[cfg(feature = "skin-applet")]
pub fn apply_popup<'a, M: 'static>(
    skin: &str,
    corners_choice: &str,
    core: &cosmic::app::Core,
    content: impl Into<Element<'a, M>>,
) -> Element<'a, M> {
    match theme(skin, corners_choice) {
        Some(theme) => {
            let inner: Element<'a, M> = if style(skin).is_some() {
                let bg = Color::from(theme.cosmic().bg_color());
                let fg = Color::from(theme.cosmic().on_bg_color());
                container(content)
                    .class(ctheme::Container::custom(move |_| iced_container::Style {
                        background: Some(Background::Color(bg)),
                        text_color: Some(fg),
                        border: Border { radius: corners::now().radius.into(), ..Default::default() },
                        ..Default::default()
                    }))
                    .into()
            } else {
                content.into()
            };
            cosmic::iced::widget::themer(Some(theme), core.applet.popup_container(inner))
                .text_color(|t: &cosmic::Theme| t.cosmic().on_bg_color().into())
                .into()
        }
        None => core.applet.popup_container(content).into(),
    }
}

/// Card colours: (background, border, border width) for a skin style, or the Native tints of
/// the theme's text colour `base`.
pub fn card_colors(st: Option<Style>, base: Color) -> (Color, Color, f32) {
    match st {
        Some(st) => (alpha(st.bg_tint, 0.28), alpha(st.border_tint, 0.48), st.border_width),
        None => (alpha(base, 0.05), alpha(base, 0.10), 1.0),
    }
}

/// Sub-card colours: (background, border) for a skin style, or the Native tints of `base`.
pub fn sub_card_colors(st: Option<Style>, base: Color) -> (Color, Color) {
    match st {
        Some(st) => (alpha(st.bg_tint, 0.22), alpha(st.border_tint, 0.40)),
        None => (alpha(base, 0.04), alpha(base, 0.12)),
    }
}

/// Pill colours: (background, border; `None` = no border) for a skin style, or the Native tint
/// of `base`.
pub fn pill_colors(st: Option<Style>, base: Color) -> (Color, Option<Color>) {
    match st {
        Some(st) => (alpha(st.accent, 0.24), Some(alpha(st.border_tint, 0.48))),
        None => (alpha(base, 0.12), None),
    }
}

/// A card: the corners' radius, the skin's tints (Native: faint text-colour tints).
pub fn card(skin: &str) -> ctheme::Container<'static> {
    let st = style(skin);
    ctheme::Container::custom(move |theme: &cosmic::Theme| {
        let (bg, border, width) = card_colors(st, Color::from(theme.cosmic().on_bg_color()));
        iced_container::Style {
            background: Some(Background::Color(bg)),
            border: Border { radius: corners::now().radius.into(), width, color: border },
            ..Default::default()
        }
    })
}

/// A card inside a card: the small radius, 1 px border.
pub fn sub_card(skin: &str) -> ctheme::Container<'static> {
    let st = style(skin);
    ctheme::Container::custom(move |theme: &cosmic::Theme| {
        let (bg, border) = sub_card_colors(st, Color::from(theme.cosmic().on_bg_color()));
        iced_container::Style {
            background: Some(Background::Color(bg)),
            border: Border { radius: corners::now().small.into(), width: 1.0, color: border },
            ..Default::default()
        }
    })
}

/// A pill (badge, chip): pill radius, accent tint with a border in a skin.
pub fn pill(skin: &str) -> ctheme::Container<'static> {
    let st = style(skin);
    ctheme::Container::custom(move |theme: &cosmic::Theme| {
        let (bg, border) = pill_colors(st, Color::from(theme.cosmic().on_bg_color()));
        iced_container::Style {
            background: Some(Background::Color(bg)),
            border: match border {
                Some(color) => Border { radius: corners::now().pill.into(), width: 1.0, color },
                None => Border { radius: corners::now().pill.into(), ..Default::default() },
            },
            ..Default::default()
        }
    })
}

/// The corner shape of a [`swatch`]; each app keeps the one it had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwatchShape {
    /// Round as a pill, square in Square corners (`pill.min(size / 2)`).
    Pill,
    /// Always a circle (`size / 2`).
    Round,
    /// The corners' small radius (at most 4).
    Small,
}

impl SwatchShape {
    /// The corner radius of a `size` swatch with these corner sizes.
    pub fn radius(self, sizes: corners::Sizes, size: f32) -> f32 {
        match self {
            SwatchShape::Pill => sizes.pill.min(size / 2.0),
            SwatchShape::Round => size / 2.0,
            SwatchShape::Small => sizes.small,
        }
    }
}

/// A `size` × `size` colour swatch with a faint text-colour border.
pub fn swatch<'a, M: 'a>(color: Color, size: f32, shape: SwatchShape) -> Element<'a, M> {
    container(space::horizontal())
        .width(Length::Fixed(size))
        .height(Length::Fixed(size))
        .class(ctheme::Container::custom(move |theme: &cosmic::Theme| {
            let base = Color::from(theme.cosmic().on_bg_color());
            iced_container::Style {
                background: Some(Background::Color(color)),
                border: Border {
                    radius: shape.radius(corners::now(), size).into(),
                    width: 1.0,
                    color: alpha(base, 0.3),
                },
                ..Default::default()
            }
        }))
        .into()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Holds the look/corners test lock with fresh global state, and resets it again on drop.
    struct Isolated(#[allow(dead_code)] std::sync::MutexGuard<'static, ()>);

    impl Isolated {
        fn new() -> Self {
            let guard = crate::look::STATE_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            corners::reset_for_tests();
            look::reset_for_tests();
            Self(guard)
        }
    }

    impl Drop for Isolated {
        fn drop(&mut self) {
            corners::reset_for_tests();
            look::reset_for_tests();
        }
    }

    fn run(class: ctheme::Container<'static>, theme: &cosmic::Theme) -> iced_container::Style {
        match class {
            ctheme::Container::Custom(f) => f(theme),
            _ => panic!("skin styles are custom containers"),
        }
    }

    #[test]
    fn names_and_normalize() {
        assert_eq!(KEY, "skin");
        assert_eq!(SKINS, ["native", "synthwave", "cozy", "terminal", "disco", "zen"]);
        assert_eq!(normalize(""), "native");
        assert_eq!(normalize("bogus"), "native");
        assert_eq!(normalize("Zen"), "native");
        for skin in SKINS {
            assert_eq!(normalize(skin), skin);
        }
    }

    #[test]
    fn all_palettes() {
        assert_eq!(style("native"), None);
        assert_eq!(style("unknown"), None);
        let expected = [
            ("synthwave", [0xff, 0x2e, 0x93], [0x00, 0xe5, 0xff], [0x3a, 0x12, 0x59], [0x13, 0x09, 0x24], [0xf4, 0xea, 0xff], 1.5),
            ("cozy", [0xf0, 0x9a, 0x36], [0xe0, 0x82, 0x2a], [0x59, 0x30, 0x12], [0x21, 0x15, 0x0e], [0xf5, 0xe8, 0xd6], 1.25),
            ("terminal", [0x2c, 0xe8, 0x68], [0x22, 0xc5, 0x5e], [0x0d, 0x38, 0x1a], [0x09, 0x13, 0x0b], [0xd2, 0xfc, 0xe0], 1.25),
            ("disco", [0xd9, 0x46, 0xef], [0xfa, 0xcc, 0x15], [0x4c, 0x16, 0x66], [0x1c, 0x0c, 0x2b], [0xf8, 0xec, 0xff], 1.5),
            ("zen", [0x52, 0xb7, 0x98], [0x64, 0xc2, 0xa4], [0x1e, 0x38, 0x32], [0x14, 0x1d, 0x1c], [0xe2, 0xf0, 0xec], 1.0),
        ];
        for (name, accent, border, bg, window, foreground, width) in expected {
            let st = style(name).unwrap();
            assert_eq!(st.accent_rgb, accent, "{name}");
            assert_eq!(st.accent, Color::from_rgb8(accent[0], accent[1], accent[2]), "{name}");
            assert_eq!(st.border_tint, Color::from_rgb8(border[0], border[1], border[2]), "{name}");
            assert_eq!(st.bg_tint, Color::from_rgb8(bg[0], bg[1], bg[2]), "{name}");
            assert_eq!(st.window_bg, window, "{name}");
            assert_eq!(st.foreground, foreground, "{name}");
            assert_eq!(st.border_width, width, "{name}");
            let pal = st.palette();
            assert!(!pal.is_empty());
            assert_eq!(
                pal,
                look::Palette {
                    accent: Some(accent),
                    background: Some(window),
                    foreground: Some(foreground),
                    red: None,
                    yellow: None,
                    green: None,
                }
            );
        }
    }

    #[test]
    fn labels_go_through_tr() {
        for (skin, text) in [
            ("native", "Native"),
            ("synthwave", "Synthwave"),
            ("cozy", "Cozy"),
            ("terminal", "Terminal"),
            ("disco", "Disco"),
            ("zen", "Zen"),
            ("unknown", "Native"),
        ] {
            assert_eq!(label(skin, |s| s), text);
            assert_eq!(label(skin, |s| format!("<{s}>")), format!("<{text}>"));
        }
    }

    #[test]
    fn themes_follow_skin_and_corners() {
        let _iso = Isolated::new();
        for skin in SKINS.into_iter().skip(1) {
            let st = style(skin).unwrap();
            let t = theme(skin, "square").unwrap();
            assert!(t.cosmic().is_dark, "{skin}");
            assert_eq!(t.cosmic().corner_radii.radius_m, [0.0; 4], "{skin}");
            let bg: Color = t.cosmic().bg_color().into();
            assert!((bg.r - st.window_bg[0] as f32 / 255.0).abs() < 0.02, "{skin}");
            assert!((bg.b - st.window_bg[2] as f32 / 255.0).abs() < 0.02, "{skin}");
            assert_eq!(theme(skin, "rounded").unwrap().cosmic().corner_radii.radius_m, [12.0; 4]);
            assert_eq!(theme(skin, "slight").unwrap().cosmic().corner_radii.radius_m, [6.0; 4]);
        }
        // Native: the corners theme (always Some outside "desktop").
        assert_eq!(theme("native", "rounded").unwrap().cosmic().corner_radii.radius_m, [12.0; 4]);
        assert_eq!(theme("unknown", "rounded").unwrap().cosmic().corner_radii.radius_m, [12.0; 4]);
    }

    #[test]
    fn style_alphas() {
        let base = Color::from_rgb8(10, 20, 30);
        let st = style("cozy").unwrap();
        assert_eq!(alpha(base, 0.5), Color { a: 0.5, ..base });
        assert_eq!(
            card_colors(Some(st), base),
            (alpha(st.bg_tint, 0.28), alpha(st.border_tint, 0.48), 1.25)
        );
        assert_eq!(card_colors(None, base), (alpha(base, 0.05), alpha(base, 0.10), 1.0));
        assert_eq!(sub_card_colors(Some(st), base), (alpha(st.bg_tint, 0.22), alpha(st.border_tint, 0.40)));
        assert_eq!(sub_card_colors(None, base), (alpha(base, 0.04), alpha(base, 0.12)));
        assert_eq!(pill_colors(Some(st), base), (alpha(st.accent, 0.24), Some(alpha(st.border_tint, 0.48))));
        assert_eq!(pill_colors(None, base), (alpha(base, 0.12), None));
    }

    #[test]
    fn container_styles() {
        let _iso = Isolated::new();
        let t = cosmic::Theme::dark();
        let base = Color::from(t.cosmic().on_bg_color());
        let st = style("synthwave").unwrap();
        for (choice, radius, small, pill_r) in [("rounded", 12.0, 4.0, 999.0), ("square", 0.0, 0.0, 0.0)] {
            corners::set_current(choice);
            let bg = |s: &iced_container::Style| match s.background {
                Some(Background::Color(c)) => c,
                _ => panic!("colour background"),
            };
            // card: radius; skin border width, Native 1.
            let c = run(card("synthwave"), &t);
            assert_eq!(bg(&c), alpha(st.bg_tint, 0.28), "{choice}");
            assert_eq!(c.border, Border { radius: radius.into(), width: 1.5, color: alpha(st.border_tint, 0.48) });
            let c = run(card("native"), &t);
            assert_eq!(bg(&c), alpha(base, 0.05));
            assert_eq!(c.border, Border { radius: radius.into(), width: 1.0, color: alpha(base, 0.10) });
            // sub-card: small radius, always 1 px.
            let c = run(sub_card("synthwave"), &t);
            assert_eq!(bg(&c), alpha(st.bg_tint, 0.22));
            assert_eq!(c.border, Border { radius: small.into(), width: 1.0, color: alpha(st.border_tint, 0.40) });
            let c = run(sub_card("native"), &t);
            assert_eq!(bg(&c), alpha(base, 0.04));
            assert_eq!(c.border, Border { radius: small.into(), width: 1.0, color: alpha(base, 0.12) });
            // pill: pill radius; 1 px border in a skin, none (0) in Native.
            let c = run(pill("synthwave"), &t);
            assert_eq!(bg(&c), alpha(st.accent, 0.24));
            assert_eq!(c.border, Border { radius: pill_r.into(), width: 1.0, color: alpha(st.border_tint, 0.48) });
            let c = run(pill("native"), &t);
            assert_eq!(bg(&c), alpha(base, 0.12));
            assert_eq!(c.border, Border { radius: pill_r.into(), ..Default::default() });
            assert_eq!(c.border.width, 0.0);
        }
    }

    #[test]
    fn swatch_shapes() {
        let rounded = corners::Sizes::new(12.0);
        let square = corners::Sizes::new(0.0);
        assert_eq!(SwatchShape::Pill.radius(rounded, 14.0), 7.0);
        assert_eq!(SwatchShape::Pill.radius(square, 14.0), 0.0);
        assert_eq!(SwatchShape::Round.radius(rounded, 14.0), 7.0);
        assert_eq!(SwatchShape::Round.radius(square, 14.0), 7.0);
        assert_eq!(SwatchShape::Small.radius(rounded, 14.0), 4.0);
        assert_eq!(SwatchShape::Small.radius(square, 14.0), 0.0);
        assert_eq!(SwatchShape::Small.radius(corners::Sizes::new(3.0), 14.0), 3.0);
    }
}
