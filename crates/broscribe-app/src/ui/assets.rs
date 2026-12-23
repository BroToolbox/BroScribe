//! The app's assets: the BroScribe brand files (`assets/brand/`, generated
//! by `examples/render_brand.rs` from the design system's sources) compiled
//! in alongside the app's selected Lucide icons. GPUI loads them by path,
//! falling back to gpui-kit's default assets.

use std::borrow::Cow;
use std::sync::{Arc, LazyLock};

use gpui::{AssetSource, Result, SharedString, WindowOptions};

/// The mascot drawings (full colour, through `img()`).
pub const MASCOT_HERO: &str = "brand/mascot-hero.svg";
pub const MASCOT_IDLE: &str = "brand/mascot-idle.svg";
/// The app-icon tile (full colour).
pub const TILE_HERO: &str = "brand/tile-hero.svg";
/// Single-ink glyphs, painted in the text colour through `svg()`.
pub const WAVEFORM: &str = "brand/waveform.svg";
pub const STATUS_DONE: &str = "brand/status-done.svg";
pub const STATUS_FAILED: &str = "brand/status-failed.svg";
pub const STATUS_ATTENTION: &str = "brand/status-attention.svg";
pub const STATUS_PENDING: &str = "brand/status-pending.svg";
pub const STATUS_PAUSED: &str = "brand/status-paused.svg";
pub const VISOR_SMILE: &str = "brand/visor-smile.svg";
pub const VISOR_SMILE_WIDE: &str = "brand/visor-smile-wide.svg";

const BRAND: [(&str, &[u8]); 11] = [
    (
        MASCOT_HERO,
        include_bytes!("../../assets/brand/mascot-hero.svg"),
    ),
    (
        MASCOT_IDLE,
        include_bytes!("../../assets/brand/mascot-idle.svg"),
    ),
    (
        TILE_HERO,
        include_bytes!("../../assets/brand/tile-hero.svg"),
    ),
    (WAVEFORM, include_bytes!("../../assets/brand/waveform.svg")),
    (
        STATUS_DONE,
        include_bytes!("../../assets/brand/status-done.svg"),
    ),
    (
        STATUS_FAILED,
        include_bytes!("../../assets/brand/status-failed.svg"),
    ),
    (
        STATUS_ATTENTION,
        include_bytes!("../../assets/brand/status-attention.svg"),
    ),
    (
        STATUS_PENDING,
        include_bytes!("../../assets/brand/status-pending.svg"),
    ),
    (
        STATUS_PAUSED,
        include_bytes!("../../assets/brand/status-paused.svg"),
    ),
    (
        VISOR_SMILE,
        include_bytes!("../../assets/brand/visor-smile.svg"),
    ),
    (
        VISOR_SMILE_WIDE,
        include_bytes!("../../assets/brand/visor-smile-wide.svg"),
    ),
];

/// The app's reverse-DNS identity. Linux desktops match a window to its
/// `.desktop` file by it (the Wayland app id, X11's `WM_CLASS`); it is also
/// the Windows notification identity.
pub const APP_ID: &str = "org.broscribe.BroScribe";

/// The app icons at 128 px, for X11 window managers (GPUI sets a window
/// icon on X11 only; macOS and Windows take the bundle's and the
/// executable's icon).
const WINDOW_ICON_LIGHT: &[u8] = include_bytes!("../../assets/brand/linux/window-icon.png");
const WINDOW_ICON_DARK: &[u8] = include_bytes!("../../assets/brand/linux/window-icon-dark.png");

fn decode_window_icon(bytes: &'static [u8]) -> Option<Arc<image::RgbaImage>> {
    image::load_from_memory_with_format(bytes, image::ImageFormat::Png)
        .ok()
        .map(|icon| Arc::new(icon.into_rgba8()))
}

fn window_icon(dark: bool) -> Option<Arc<image::RgbaImage>> {
    static LIGHT_ICON: LazyLock<Option<Arc<image::RgbaImage>>> =
        LazyLock::new(|| decode_window_icon(WINDOW_ICON_LIGHT));
    static DARK_ICON: LazyLock<Option<Arc<image::RgbaImage>>> =
        LazyLock::new(|| decode_window_icon(WINDOW_ICON_DARK));
    if dark {
        DARK_ICON.clone()
    } else {
        LIGHT_ICON.clone()
    }
}

/// The options every BroScribe window starts from, choosing the theme-matched icon.
pub fn window_options_for_dark(dark: bool) -> WindowOptions {
    WindowOptions {
        app_id: Some(APP_ID.into()),
        icon: window_icon(dark),
        ..Default::default()
    }
}

/// The options every BroScribe window starts from: its identity and theme-matched icon.
pub fn window_options(cx: &gpui::App) -> WindowOptions {
    let dark = cx
        .try_global::<gpui::component::Theme>()
        .is_some_and(|theme| theme.mode.is_dark());
    window_options_for_dark(dark)
}

gpui::assets::icon_assets!(
    AppIcons,
    [
        Users,
        Menu,
        Bookmark,
        StickyNote,
        TagPlus,
        Tag,
        Merge,
        Keyboard,
        AudioLines,
        SlidersHorizontal,
        Activity,
        Calendar,
        Pencil,
        Import,
        ListFilter,
        UserPlus,
        VolumeX,
        ListChecks,
        Terminal,
        Shield,
        Download,
        CircleQuestionMark,
        Clock,
        Lock,
        LockOpen,
        Undo,
        Redo,
        RotateCcw,
        Trash,
        List,
        SquareCheckBig,
        Mic,
        Type,
        CircleDashed
    ]
);

#[derive(Clone, Copy, Debug, Default)]
pub struct Assets;

impl AssetSource for Assets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        if let Some((_, bytes)) = BRAND.iter().find(|(name, _)| *name == path) {
            return Ok(Some(Cow::Borrowed(*bytes)));
        }
        if let Some(icon) = AppIcons.load(path)? {
            return Ok(Some(icon));
        }
        gpui::assets::Assets.load(path)
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        let mut names: Vec<SharedString> = BRAND
            .iter()
            .filter(|(name, _)| name.starts_with(path))
            .map(|(name, _)| SharedString::from(*name))
            .collect();
        names.extend(AppIcons.list(path)?);
        names.extend(gpui::assets::Assets.list(path)?);
        Ok(names)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::component::{IconName, IconNamed as _};

    #[test]
    fn brand_files_load_and_everything_else_falls_through() {
        for (name, _) in BRAND {
            let bytes = Assets.load(name).unwrap().expect(name);
            assert!(bytes.starts_with(b"<svg"), "{name} is not an SVG");
            // Generated with text as paths: no font needed to draw it.
            assert!(!String::from_utf8_lossy(&bytes).contains("<text"), "{name}");
        }
        assert_eq!(Assets.list("brand/").unwrap().len(), BRAND.len());
        // gpui-component's own icons still resolve through gpui-kit's assets.
        let icon = IconName::Check.path();
        assert!(Assets.load(&icon).unwrap().is_some(), "{icon}");
        // A missing file is an error, as in gpui-kit's own source.
        assert!(Assets.load("brand/missing.svg").is_err());
    }

    #[test]
    fn every_window_carries_the_app_identity_and_icon() {
        let light_options = window_options_for_dark(false);
        let dark_options = window_options_for_dark(true);
        assert_eq!(light_options.app_id.as_deref(), Some(APP_ID));
        assert_eq!(dark_options.app_id.as_deref(), Some(APP_ID));
        let light = light_options.icon.expect("the light window icon decodes");
        let dark = dark_options.icon.expect("the dark window icon decodes");
        assert_eq!(light.dimensions(), (128, 128));
        assert_eq!(dark.dimensions(), (128, 128));
        // The tile's rounded corner is transparent, its middle opaque.
        assert_eq!(light.get_pixel(0, 0)[3], 0);
        assert_eq!(dark.get_pixel(0, 0)[3], 0);
        assert_eq!(light.get_pixel(64, 64)[3], 255);
        assert_eq!(dark.get_pixel(64, 64)[3], 255);
        assert_ne!(light.get_pixel(64, 64), dark.get_pixel(64, 64));
    }

    #[test]
    fn settings_and_setup_icons_are_bundled() {
        for path in [
            "icons/audio-lines.svg",
            "icons/list-checks.svg",
            "icons/terminal.svg",
            "icons/shield.svg",
            "icons/download.svg",
            "icons/circle-question-mark.svg",
            "icons/clock.svg",
            "icons/lock.svg",
        ] {
            assert!(Assets.load(path).unwrap().is_some(), "{path}");
        }
    }

    #[test]
    fn all_app_icon_references_resolve() {
        use std::collections::{BTreeMap, BTreeSet};
        use std::path::Path;

        fn references(dir: &Path, names: &mut BTreeSet<String>) {
            for entry in std::fs::read_dir(dir).unwrap() {
                let path = entry.unwrap().path();
                if path.is_dir() {
                    references(&path, names);
                } else if path.extension().is_some_and(|ext| ext == "rs") {
                    let source = std::fs::read_to_string(path).unwrap();
                    // The app qualifies both the component and the full catalog
                    // variants with the same type name. Both use the same paths.
                    for rest in source.split("IconName::").skip(1) {
                        let variant = rest
                            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
                            .next()
                            .unwrap_or_default();
                        if variant.starts_with(|c: char| c.is_ascii_uppercase()) && variant != "ALL"
                        {
                            names.insert(variant.to_owned());
                        }
                    }
                }
            }
        }

        let mut names = BTreeSet::new();
        references(
            Path::new(env!("CARGO_MANIFEST_DIR")).join("src").as_path(),
            &mut names,
        );
        assert!(names.len() > 5, "no app icons found");
        let catalog: BTreeMap<_, _> = gpui::assets::IconName::ALL
            .iter()
            .map(|icon| (format!("{icon:?}"), icon.path()))
            .collect();
        let missing: Vec<_> = names
            .into_iter()
            .filter(|name| {
                catalog
                    .get(name)
                    .and_then(|path| Assets.load(path).ok().flatten())
                    .is_none()
            })
            .collect();
        assert!(missing.is_empty(), "missing app icons: {missing:?}");
    }
}
