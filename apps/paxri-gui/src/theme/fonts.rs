//! Local font faces and the character-cell dimensions shared by the terminal and its preview.
use gpui::App;
use paxri_ui::theme::fonts::TERMINAL_SYMBOL_FONT;
use std::{
    borrow::Cow,
    collections::{BTreeSet, HashSet},
};

const PLATFORM_FONT: &str = if cfg!(windows) {
    "Consolas"
} else if cfg!(target_os = "macos") {
    "Menlo"
} else {
    "DejaVu Sans Mono"
};
pub(crate) use paxri_ui::theme::fonts::{CellSize, Face, MonospaceFonts};

pub(super) fn init(cx: &mut App) {
    let text = cx.text_system().clone();
    if let Err(error) = text.add_fonts(vec![Cow::Borrowed(TERMINAL_SYMBOL_FONT)]) {
        eprintln!("Registering terminal symbol font: {error}");
    }
    let platform = Face::new(PLATFORM_FONT.into());
    cx.set_global(MonospaceFonts {
        installed: Vec::new(),
        default: platform.clone(),
    });
    let scan = cx.background_executor().spawn(async move {
        let available: HashSet<_> = text.all_font_names().into_iter().collect();
        let mut db = fontdb::Database::new();
        db.load_system_fonts();
        let names: BTreeSet<_> = db
            .faces()
            .filter(|face| face.monospaced)
            .filter_map(|face| {
                face.families
                    .iter()
                    .map(|(name, _)| name)
                    .find(|name| available.contains(*name))
            })
            .collect();
        let mut installed: Vec<_> = names
            .into_iter()
            .map(|name| Face::new(name.clone().into()))
            .collect();
        installed.sort_by_cached_key(|face| face.font.family.to_lowercase());
        let default = installed
            .iter()
            .find(|face| face.font.family == PLATFORM_FONT)
            .or_else(|| installed.first())
            .cloned()
            .unwrap_or(platform);
        MonospaceFonts { installed, default }
    });
    cx.spawn(async move |cx| {
        let fonts = scan.await;
        let _ = cx.update(|cx| {
            cx.set_global(fonts);
            cx.refresh_windows();
        });
    })
    .detach();
}

// Linux and Android share the wgpu text system. No display, GPU or system emoji font required.
#[cfg(all(test, target_os = "linux"))]
#[test]
fn colr_v1_without_a_base_outline_rasterizes_to_straight_bgra() -> anyhow::Result<()> {
    let system = gpui_platform::current_platform(true).text_system();
    system.add_fonts(vec![Cow::Borrowed(include_bytes!("../../tests/fonts/colr-v1.ttf"))])?;
    let font_id = system.font_id(&gpui::font("Paxri Test COLR"))?;
    let text = "😀";
    let layout = system.layout_line(text, gpui::px(16.), &[gpui::FontRun { font_id, len: text.len() }]);
    assert_eq!(layout.runs[0].font_id, font_id);
    let glyph = &layout.runs[0].glyphs[0];
    assert!(glyph.is_emoji);
    let params = gpui::RenderGlyphParams {
        font_id,
        glyph_id: glyph.id,
        font_size: layout.font_size,
        subpixel_variant: Default::default(),
        scale_factor: 2.,
        is_emoji: glyph.is_emoji,
        subpixel_rendering: false,
        dilation: 0,
    };
    let bounds = system.glyph_raster_bounds(&params)?;
    assert_eq!((bounds.size.width.0, bounds.size.height.0), (32, 32));
    // First consume the image retained by the bounds query, then render it again.
    for _ in 0..2 {
        let (size, data) = system.rasterize_glyph(&params, bounds)?;
        assert_eq!(size, bounds.size);
        assert_eq!(data.len(), 32 * 32 * 4);
        assert_eq!(&data[..4], &[0, 0, 255, 255]);
        assert_eq!(&data[16 * 4..17 * 4], &[255, 0, 0, 128]);
    }
    Ok(())
}
