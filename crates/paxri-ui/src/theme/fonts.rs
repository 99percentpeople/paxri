use super::TerminalAppearance;
use gpui::{Font, FontFeatures, Global, SharedString, font};

pub const TERMINAL_SYMBOL_FAMILY: &str = "paxri Terminal Symbols";
pub const TERMINAL_SYMBOL_FONT: &[u8] = include_bytes!("../../fonts/terminal-symbols.ttf");

#[derive(Clone, Copy)]
pub struct CellSize {
    pub width: f32,
    pub height: f32,
}

#[derive(Clone)]
pub struct TerminalFont {
    pub face: Font,
    pub size: f32,
    pub cell: CellSize,
}

impl TerminalFont {
    pub fn scaled(mut self, scale: f32) -> Self {
        self.size *= scale;
        self.cell.width *= scale;
        self.cell.height *= scale;
        self
    }
}

#[cfg(test)]
impl TerminalFont {
    pub(crate) fn test_font() -> Self {
        // Fixed padded cells for the cursor and IME geometry fixtures.
        Self {
            face: gpui::font("monospace"),
            size: 15.,
            cell: CellSize {
                width: 9.,
                height: 20.,
            },
        }
    }
}

#[derive(Clone)]
pub struct Face {
    pub font: Font,
}

impl Face {
    pub fn new(name: SharedString) -> Self {
        let mut font = font(name);
        // Keep operators such as => in separate terminal cells with programming fonts.
        font.features = FontFeatures(vec![("calt".into(), 0), ("liga".into(), 0)].into());
        Self { font }
    }
}

pub struct MonospaceFonts {
    pub installed: Vec<Face>,
    pub default: Face,
}
impl Global for MonospaceFonts {}

impl MonospaceFonts {
    fn alternatives(&self) -> impl Iterator<Item = &Face> {
        self.installed.iter().filter(|face| {
            face.font.family != self.default.font.family
                && face.font.family.as_ref() != TERMINAL_SYMBOL_FAMILY
        })
    }

    pub fn custom_face(&self, family: &str) -> Option<&Face> {
        self.alternatives()
            .find(|face| face.font.family.as_ref() == family)
    }

    /// An empty family selects the same platform default that the terminal resolves.
    pub fn choices(&self) -> impl Iterator<Item = (SharedString, &Font)> {
        std::iter::once((SharedString::default(), &self.default.font)).chain(
            self.alternatives()
                .map(|face| (face.font.family.clone(), &face.font)),
        )
    }

    pub fn resolve(&self, style: &TerminalAppearance) -> TerminalFont {
        let face = self
            .custom_face(&style.font_family)
            .unwrap_or(&self.default);
        let size = style.size();
        TerminalFont {
            face: face.font.clone(),
            size,
            cell: CellSize {
                width: size * style.width_ratio(),
                height: style.row_height(size),
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cells_follow_the_font_size_without_rounding_or_font_specific_advances() {
        let fonts = MonospaceFonts {
            default: Face::new("System Mono".into()),
            installed: vec![Face::new("Other Mono".into())],
        };
        let mut style = TerminalAppearance::default();
        let default = fonts.resolve(&style);
        assert_eq!((default.size, default.cell.width, default.cell.height), (15., 9., 18.));
        for family in ["", "Other Mono"] {
            style.font_family = family.into();
            style.font_size = Some(12.5);
            let cell = fonts.resolve(&style).cell;
            assert!((cell.width - 7.5).abs() < 0.0001);
            assert!((cell.height - 15.).abs() < 0.0001);
        }
        style.font_size = Some(20.);
        style.line_height_ratio = Some(1.25);
        style.cell_width_ratio = Some(0.65);
        let zoomed = fonts.resolve(&style).scaled(1.5);
        assert_eq!((zoomed.size, zoomed.cell.width, zoomed.cell.height), (30., 19.5, 37.5));
    }

    #[test]
    fn picker_and_terminal_agree_on_the_default_family() {
        let face = |name| Face {
            font: font(name),
        };
        let fonts = MonospaceFonts {
            default: face("System Mono"),
            installed: vec![
                face("System Mono"),
                face(TERMINAL_SYMBOL_FAMILY),
                face("Other Mono"),
            ],
        };
        let choices: Vec<_> = fonts.choices().map(|(key, _)| key.to_string()).collect();
        assert_eq!(choices, ["", "Other Mono"]);
        for (saved, expected) in [
            ("", "System Mono"),
            ("System Mono", "System Mono"),
            (TERMINAL_SYMBOL_FAMILY, "System Mono"),
            ("Unavailable", "System Mono"),
            ("Other Mono", "Other Mono"),
        ] {
            let mut style = TerminalAppearance::default();
            style.font_family = saved.to_owned();
            assert_eq!(fonts.resolve(&style).face.family.as_ref(), expected);
        }
    }
}
