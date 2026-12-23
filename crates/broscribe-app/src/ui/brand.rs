//! Colours the design system defines that gpui-component's theme has no key
//! for: cards and inset boxes, the selected sidebar pill, active accent fills,
//! the soft fills and edges of each state, what an AI provider wrote, people's
//! hues, the recording mark and meters, find highlights, the visor, the Bro
//! face tile and the shadows of cards, pills and the primary button.
//!
//! The values come from `palette_gen.rs`, which
//! `scripts/palette.py --theme-json` writes from the design
//! system's `color.css` together with the theme JSON, so the two never
//! disagree. Each role has a light and a dark value and an Increase Contrast
//! version of both, chosen from the theme's mode and the display settings;
//! nothing else in the app writes a colour literal.

use gpui::component::ActiveTheme as _;
use gpui::{App, BoxShadow, Hsla, Pixels, Rgba, px, rgb};

use super::palette_gen::{self, Palette, ShadowLayer};

/// The radius of a card on the desk.
pub const RADIUS_CARD: Pixels = px(palette_gen::RADIUS_CARD);

/// How many person hues there are; a person's stored hue is `1..=PERSON_HUES`.
pub const PERSON_HUES: u8 = 7;

/// The brand colours for the current appearance.
#[derive(Clone, Copy, Debug)]
pub struct Brand {
    palette: Palette,
    /// Every block of content on the desk.
    pub card: Hsla,
    /// The field fill against the desk or inside a card.
    pub field: Hsla,
    /// A box inside a card: the desk colour.
    pub surface_inset: Hsla,
    /// The selected item of a sidebar: a card-coloured pill.
    pub sidebar_selected: Hsla,
    /// Toolbars and window chrome.
    pub chrome: Hsla,
    /// BroScribe violet.
    pub primary: Hsla,
    /// Soft violet fill behind the selected tab and segmented choice.
    pub accent_soft: Hsla,
    /// Violet text and icons on `accent_soft` and dark selected sidebar items.
    pub accent_ink: Hsla,
    /// What marks a selection beyond its tint (the bar on a selected row's
    /// leading edge): violet, or the user's accent colour on macOS.
    pub selection_mark: Hsla,
    /// The selected row's tint (follows the accent colour too).
    pub selected: Hsla,
    /// Text on a selection.
    pub selected_foreground: Hsla,
    /// Failure text and marks.
    pub danger: Hsla,
    /// A failure banner's fill.
    pub danger_soft: Hsla,
    /// A failure banner's edge.
    pub danger_border: Hsla,
    /// Decision text and marks.
    pub warning: Hsla,
    /// An attention banner's fill and unresolved badges.
    pub warning_soft: Hsla,
    /// An attention banner's edge.
    pub warning_border: Hsla,
    /// Done text and marks.
    pub success: Hsla,
    /// A done banner's fill and the *Named by you* badge.
    pub success_soft: Hsla,
    /// A done banner's edge.
    pub success_border: Hsla,
    /// Information text and marks.
    pub info: Hsla,
    /// An information banner's fill.
    pub info_soft: Hsla,
    /// An information banner's edge.
    pub info_border: Hsla,
    /// Behind what an AI provider wrote.
    pub ai_soft: Hsla,
    /// The violet rule on the leading edge of what an AI provider wrote.
    pub ai_border: Hsla,
    /// The AI caution line.
    pub ai_foreground: Hsla,
    /// The Review count.
    pub badge: Hsla,
    /// The Review count's number.
    pub badge_foreground: Hsla,
    /// The Me disc: slate, so it never reads as a button.
    pub me: Hsla,
    /// Initials on a person's disc: white in light, charcoal in dark.
    pub on_person: Hsla,
    /// The capture dot and the word *Recording*, only while audio is
    /// really being captured.
    pub recording: Hsla,
    /// Lit segments of the Me (microphone) meter.
    pub meter_me: Hsla,
    /// Lit segments of the Others (system audio) meter: a different step
    /// from Me, and their labels tell them apart.
    pub meter_others: Hsla,
    /// Unlit meter segments.
    pub meter_track: Hsla,
    /// A find highlight: yellow, apart from the amber of decisions.
    pub find: Hsla,
    /// Text in a find highlight.
    pub find_foreground: Hsla,
    /// The visor panel.
    pub visor: Hsla,
    /// The visor's 2px edge.
    pub visor_rim: Hsla,
    /// Eyes and status words inside the visor.
    pub visor_foreground: Hsla,
    /// The `Bro_` caret, the smile, percentages and the focus ring inside
    /// the visor.
    pub visor_accent: Hsla,
    /// The recording dot, and a failure's mark, inside the visor.
    pub visor_recording: Hsla,
    /// Bro face tile top gradient (light) or flat dark tile.
    pub bro_shell: Hsla,
    /// Bro face tile bottom gradient (light) or flat dark tile.
    pub bro_shell_end: Hsla,
    /// Bro face tile 1.5px rim.
    pub bro_shell_rim: Hsla,
    /// Bro face eyes on a tile.
    pub bro_face: Hsla,
    /// Bro face smile and flat mouths.
    pub bro_mouth: Hsla,
    /// The `Bro` of the logo mouth.
    pub bro_text: Hsla,
    /// The `_` of the logo mouth.
    pub bro_cursor: Hsla,
}

fn colour(value: u32) -> Hsla {
    rgb(value).into()
}

fn shadow(layers: &[ShadowLayer]) -> Vec<BoxShadow> {
    layers
        .iter()
        .map(|layer| {
            let ink = Rgba {
                r: ((layer.rgba >> 24) & 0xff) as f32 / 255.,
                g: ((layer.rgba >> 16) & 0xff) as f32 / 255.,
                b: ((layer.rgba >> 8) & 0xff) as f32 / 255.,
                a: (layer.rgba & 0xff) as f32 / 255.,
            };
            BoxShadow::new(px(layer.x), px(layer.y), ink.into())
                .blur_radius(px(layer.blur))
                .spread_radius(px(layer.spread))
        })
        .collect()
}

impl Brand {
    fn from_palette(p: Palette) -> Self {
        Self {
            palette: p,
            card: colour(p.card),
            field: colour(p.background),
            surface_inset: colour(p.surface_inset),
            sidebar_selected: colour(p.sidebar_selected),
            chrome: colour(p.chrome),
            primary: colour(p.primary),
            accent_soft: colour(p.accent_soft),
            accent_ink: colour(p.accent_ink),
            selection_mark: colour(p.primary),
            selected: colour(p.selected),
            selected_foreground: colour(p.selected_foreground),
            danger: colour(p.danger),
            danger_soft: colour(p.danger_soft),
            danger_border: colour(p.danger_border),
            warning: colour(p.warning),
            warning_soft: colour(p.warning_soft),
            warning_border: colour(p.warning_border),
            success: colour(p.success),
            success_soft: colour(p.success_soft),
            success_border: colour(p.success_border),
            info: colour(p.info),
            info_soft: colour(p.info_soft),
            info_border: colour(p.info_border),
            ai_soft: colour(p.ai_soft),
            ai_border: colour(p.ai_border),
            ai_foreground: colour(p.ai_foreground),
            badge: colour(p.badge),
            badge_foreground: colour(p.badge_foreground),
            me: colour(p.me),
            on_person: colour(p.on_person),
            recording: colour(p.recording),
            meter_me: colour(p.meter_me),
            meter_others: colour(p.meter_others),
            meter_track: colour(p.meter_track),
            find: colour(p.find),
            find_foreground: colour(p.find_foreground),
            visor: colour(p.visor),
            visor_rim: colour(p.visor_rim),
            visor_foreground: colour(p.visor_foreground),
            visor_accent: colour(p.visor_accent),
            visor_recording: colour(p.visor_recording),
            bro_shell: colour(p.bro_shell),
            bro_shell_end: colour(p.bro_shell_end),
            bro_shell_rim: colour(p.bro_shell_rim),
            bro_face: colour(p.bro_face),
            bro_mouth: colour(p.bro_mouth),
            bro_text: colour(p.bro_text),
            bro_cursor: colour(p.bro_cursor),
        }
    }

    /// The disc colour of a person's stored hue (`1..=PERSON_HUES`; any
    /// other value wraps into that range, so a damaged record still draws).
    pub fn person_hue(&self, hue: u8) -> Hsla {
        let index = usize::from(hue.saturating_sub(1) % PERSON_HUES);
        colour(self.palette.hues[index])
    }

    /// A card's shadow: soft and ink-tinted in light, a 1px dark line in dark.
    pub fn card_shadow(&self) -> Vec<BoxShadow> {
        shadow(self.palette.shadow_card)
    }

    /// The selected sidebar pill's hairline and lift.
    pub fn pill_shadow(&self) -> Vec<BoxShadow> {
        shadow(self.palette.shadow_pill)
    }

    /// The primary button's violet shadow (none in dark).
    pub fn primary_shadow(&self) -> Vec<BoxShadow> {
        shadow(self.palette.shadow_primary)
    }

    /// Menus, popovers and dialogs.
    pub fn popover_shadow(&self) -> Vec<BoxShadow> {
        shadow(self.palette.shadow_popover)
    }
}

/// The palette for a theme mode and the Increase Contrast setting.
fn palette(dark: bool, more_contrast: bool) -> Palette {
    match (dark, more_contrast) {
        (false, false) => palette_gen::LIGHT,
        (true, false) => palette_gen::DARK,
        (false, true) => palette_gen::LIGHT_CONTRAST,
        (true, true) => palette_gen::DARK_CONTRAST,
    }
}

/// Focus and selection in the user's accent colour (HIG color.md › App
/// accent colors), as `0xRRGGBB`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AccentRoles {
    /// The focus ring and the selection's leading bar: the accent itself.
    pub mark: u32,
    /// The selected row's tint: the accent over the card, light enough for
    /// body text at 7:1.
    pub selected: u32,
}

/// `top` at `alpha` over `ground`, on the encoded channels (as GPUI blends).
fn blend(top: u32, alpha: f64, ground: u32) -> u32 {
    [16, 8, 0].iter().fold(0, |out, shift| {
        let t = f64::from((top >> shift) & 0xff);
        let g = f64::from((ground >> shift) & 0xff);
        out | (((t * alpha + g * (1.0 - alpha)).round() as u32) << shift)
    })
}

/// WCAG 2.1 contrast of two `0xRRGGBB` colours.
pub(crate) fn contrast(a: u32, b: u32) -> f64 {
    let luminance = |colour: u32| {
        let [r, g, b] = [16, 8, 0].map(|shift| {
            let c = f64::from((colour >> shift) & 0xff) / 255.0;
            if c <= 0.040_45 {
                c / 12.92
            } else {
                ((c + 0.055) / 1.055).powf(2.4)
            }
        });
        0.2126 * r + 0.7152 * g + 0.0722 * b
    };
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

/// The accent roles for `accent` in a mode, or `None` to keep violet: no
/// accent chosen (Multicolor, Windows, Linux), or one that would not reach
/// 3:1 as a marker on the desk, cards and the selected tint.
pub fn accent_roles(accent: Option<u32>, dark: bool, more_contrast: bool) -> Option<AccentRoles> {
    let accent = accent?;
    let p = palette(dark, more_contrast);
    if contrast(accent, p.surface_inset) < 3.0 || contrast(accent, p.card) < 3.0 {
        return None;
    }
    let selected = [0.28, 0.2, 0.14, 0.08]
        .into_iter()
        .filter(|alpha| dark || *alpha <= 0.16)
        .map(|alpha| blend(accent, alpha, p.card))
        .find(|tint| contrast(p.foreground, *tint) >= 7.0 && contrast(accent, *tint) >= 3.0)?;
    Some(AccentRoles {
        mark: accent,
        selected,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
struct BrandKey {
    dark: bool,
    more_contrast: bool,
    accent: Option<u32>,
}

/// The brand colours for `cx`'s theme mode and display settings.
/// Cached on the UI thread by `(dark, more_contrast, accent)` so per-element
/// styling calls do not recompute WCAG contrast blends on every frame.
pub fn brand(cx: &App) -> Brand {
    thread_local! {
        static CACHE: std::cell::Cell<Option<(BrandKey, Brand)>> =
            const { std::cell::Cell::new(None) };
    }
    let preferences = super::theme::display_preferences(cx);
    let dark = cx.theme().mode.is_dark();
    let more_contrast = preferences.more_contrast();
    let accent = preferences.accent(dark);
    let key = BrandKey {
        dark,
        more_contrast,
        accent,
    };
    if let Some((cached_key, cached_brand)) = CACHE.get()
        && cached_key == key
    {
        return cached_brand;
    }
    let mut brand = Brand::from_palette(palette(dark, more_contrast));
    if let Some(accent) = accent_roles(accent, dark, more_contrast) {
        brand.selection_mark = colour(accent.mark);
        brand.selected = colour(accent.selected);
    }
    CACHE.set(Some((key, brand)));
    brand
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::theme;

    #[test]
    fn blue_marker_has_contrast_against_its_dark_selection_tint() {
        let roles = accent_roles(Some(0x007aff), true, false).unwrap();
        assert!(contrast(roles.mark, roles.selected) >= 3.0);
    }

    /// `scripts/tests/test_palette.py` checks the colours; this checks that
    /// each variant takes its own.
    #[test]
    fn each_variant_pairs_its_theme_with_its_brand_table() {
        let set: serde_json::Value = serde_json::from_str(theme::THEME_JSON).unwrap();
        for (name, dark, more) in [
            (theme::LIGHT, false, false),
            (theme::DARK, true, false),
            (theme::LIGHT_CONTRAST, false, true),
            (theme::DARK_CONTRAST, true, true),
        ] {
            let themes = set["themes"].as_array().unwrap();
            let variant = themes.iter().find(|theme| theme["name"] == name).unwrap();
            let palette = palette(dark, more);
            // The selection differs in all four; a status swapped for another
            // still meets every contrast rule.
            for (key, role) in [
                ("list.active.background", palette.selected),
                ("danger.background", palette.danger),
                ("warning.background", palette.warning),
                ("success.background", palette.success),
                ("info.background", palette.info),
            ] {
                let role = format!("#{role:06x}");
                assert_eq!(variant["colors"][key], role, "{name}: {key}");
            }
        }
    }

    #[test]
    fn shadows_are_plain_layers_and_dark_has_only_a_line() {
        let light = Brand::from_palette(palette_gen::LIGHT);
        let dark = Brand::from_palette(palette_gen::DARK);
        assert_eq!(light.card_shadow().len(), 2);
        assert!(!light.primary_shadow().is_empty());
        assert!(
            dark.primary_shadow().is_empty(),
            "no primary shadow in dark"
        );
        let [ref line] = dark.card_shadow()[..] else {
            panic!("dark cards carry one 1px shadow");
        };
        assert_eq!(line.offset.y, px(1.));
        assert_eq!(RADIUS_CARD, px(16.));
    }

    #[test]
    fn person_hues_wrap_into_range() {
        let brand = Brand::from_palette(palette_gen::LIGHT);
        assert_eq!(brand.person_hue(1), colour(palette_gen::LIGHT.hues[0]));
        assert_eq!(brand.person_hue(7), colour(palette_gen::LIGHT.hues[6]));
        assert_eq!(brand.person_hue(8), brand.person_hue(1));
        assert_eq!(brand.person_hue(0), brand.person_hue(1));
    }
}
