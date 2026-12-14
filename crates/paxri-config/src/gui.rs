//! Desktop settings in the node's [gui] and [gui.terminal] tables.
use crate::keybar::KeybarSettings;
use crate::shortcuts::{Shortcut, TerminalAction, TerminalControls};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Appearance {
    #[default]
    System,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TabPlacement {
    #[default]
    Top,
    Left,
}

impl TabPlacement {
    fn is_top(&self) -> bool {
        *self == Self::Top
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum TerminalScheme {
    #[default]
    FollowApp,
    Light,
    Dark,
    Midnight,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CursorShape {
    #[default]
    Underline,
    Bar,
    Block,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TerminalAppearance {
    pub scheme: TerminalScheme,
    pub cursor_shape: CursorShape,
    pub blink_cursor: bool,
    pub font_family: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub font_size: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub zoom: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line_height_ratio: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cell_width_ratio: Option<f32>,
    // Discard retired keys without relaxing validation of other terminal settings.
    #[serde(rename = "line_height", skip_serializing)]
    _line_height: serde::de::IgnoredAny,
    #[serde(rename = "letter_spacing", skip_serializing)]
    _letter_spacing: serde::de::IgnoredAny,
}

impl TerminalAppearance {
    pub const ZOOM_RANGE: std::ops::RangeInclusive<f32> = 0.5..=2.;
    pub const FONT_SIZES: std::ops::RangeInclusive<f32> = 8.0..=30.0;
    pub const DEFAULT_FONT_SIZE: f32 = 15.;
    pub const DEFAULT_LINE_HEIGHT_RATIO: f32 = 1.2;
    pub const DEFAULT_CELL_WIDTH_RATIO: f32 = 0.6;
    pub const LINE_HEIGHT_RATIOS: std::ops::RangeInclusive<f32> = 0.25..=5.;
    pub const CELL_WIDTH_RATIOS: std::ops::RangeInclusive<f32> = 0.4..=1.5;

    pub fn size(&self) -> f32 {
        self.font_size.unwrap_or(Self::DEFAULT_FONT_SIZE)
    }

    pub fn height_ratio(&self) -> f32 {
        self.line_height_ratio.unwrap_or(Self::DEFAULT_LINE_HEIGHT_RATIO)
    }

    pub fn width_ratio(&self) -> f32 {
        self.cell_width_ratio.unwrap_or(Self::DEFAULT_CELL_WIDTH_RATIO)
    }

    pub fn row_height(&self, size: f32) -> f32 {
        size * self.height_ratio()
    }

    pub(crate) fn validate(&self) -> Result<(), String> {
        if self.zoom.is_some_and(|v| !Self::ZOOM_RANGE.contains(&v)) {
            return Err("gui.terminal.zoom must be between 0.5 and 2".into());
        }
        if self
            .font_size
            .is_some_and(|v| !Self::FONT_SIZES.contains(&v))
        {
            return Err("gui.terminal.font_size must be between 8 and 30 px".into());
        }
        if self.line_height_ratio.is_some_and(|v| !Self::LINE_HEIGHT_RATIOS.contains(&v)) {
            return Err("gui.terminal.line_height_ratio must be between 0.25 and 5".into());
        }
        if self.cell_width_ratio.is_some_and(|v| !Self::CELL_WIDTH_RATIOS.contains(&v)) {
            return Err("gui.terminal.cell_width_ratio must be between 0.4 and 1.5".into());
        }
        if self.font_family.chars().any(char::is_control) {
            return Err("gui.terminal.font_family must be a single-line font name".into());
        }
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UpdateChannel {
    #[default]
    Stable,
    Dev,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct UpdateSettings {
    pub auto_check: bool,
    pub auto_download: bool,
    pub channel: UpdateChannel,
}

impl Default for UpdateSettings {
    fn default() -> Self {
        Self { auto_check: true, auto_download: false, channel: UpdateChannel::Stable }
    }
}

impl UpdateSettings {
    fn is_default(&self) -> bool { *self == Self::default() }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct GuiSettings {
    #[serde(skip_serializing_if = "UpdateSettings::is_default")]
    pub updates: UpdateSettings,
    pub appearance: Appearance,
    #[serde(skip_serializing_if = "TabPlacement::is_top")]
    pub tab_placement: TabPlacement,
    pub terminal: TerminalAppearance,
    #[serde(skip_serializing_if = "TerminalControls::is_default")]
    pub controls: TerminalControls,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub keybar: Option<Arc<KeybarSettings>>,
}

impl GuiSettings {
    pub(crate) fn validate(&self) -> Result<(), String> {
        self.terminal.validate()?;
        self.controls.validate()?;
        if let Some(keys) = &self.keybar { keys.validate()?; }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GuiChange {
    /// Restore the app preferences without changing the rest of the profile.
    Reset,
    AutoCheck(bool),
    AutoDownload(bool),
    UpdateChannel(UpdateChannel),
    Appearance(Appearance),
    TabPlacement(TabPlacement),
    Scheme(TerminalScheme),
    CursorShape(CursorShape),
    BlinkCursor(bool),
    FontFamily(String),
    FontSize(Option<f32>),
    Zoom(Option<f32>),
    LineHeightRatio(Option<f32>),
    CellWidthRatio(Option<f32>),
    Keybar(KeybarSettings),
    Shortcut(TerminalAction, Option<Shortcut>),
    RemoteClipboard(bool),
    ClickableLinks(bool),
    TerminalBell(bool),
    X11Forwarding(bool),
    SshAgentForwarding(bool),
}

impl Appearance {
    pub const ALL: [Self; 3] = [Self::System, Self::Light, Self::Dark];

    pub fn label(self) -> &'static str {
        match self {
            Self::System => "System",
            Self::Light => "Light",
            Self::Dark => "Dark",
        }
    }
}

impl TerminalScheme {
    pub const ALL: [Self; 4] = [Self::FollowApp, Self::Light, Self::Dark, Self::Midnight];

    pub fn label(self) -> &'static str {
        match self {
            Self::FollowApp => "Follow app theme",
            Self::Light => "Neutral light",
            Self::Dark => "Neutral dark",
            Self::Midnight => "Midnight",
        }
    }
}

impl CursorShape {
    pub const ALL: [Self; 3] = [Self::Underline, Self::Bar, Self::Block];

    pub fn label(self) -> &'static str {
        match self {
            Self::Underline => "Underline",
            Self::Bar => "Bar",
            Self::Block => "Block",
        }
    }
}
