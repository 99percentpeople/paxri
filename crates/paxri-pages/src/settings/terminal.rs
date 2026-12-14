//! Terminal preferences shared by the desktop and Android settings pages.
use super::{
    SettingsGroup, catalog,
    controls::{number_field, preview_label, scheme_select, setting_choice, setting_field},
};
use paxri_ui::{
    components::{
        Select, Ui,
        input::{EditingFinished, Input, NumberFormat, NumberStep},
    },
    terminal::preview::TerminalPreview,
    theme::{self, CursorShape, TerminalAppearance, fonts::MonospaceFonts},
};
use gpui::{prelude::*, *};
use paxri_config::{gui::GuiChange, shell::{Shell, ShellProfiles}, startup::{GatewayChange, SessionKeepAlive}};
use std::rc::Rc;

mod shell;
pub use shell::{ShellAction, ShellForm, profiles_group};
use shell::ShellPicker;

#[derive(Clone, Copy)]
enum Metric {
    Size,
    Height,
    Width,
}

impl Metric {
    fn unit(self) -> &'static str {
        match self {
            Self::Size => "px",
            Self::Height | Self::Width => "×",
        }
    }

    fn value(self, style: &TerminalAppearance) -> String {
        let value = match self {
            Self::Size => style.font_size,
            Self::Height => style.line_height_ratio,
            Self::Width => style.cell_width_ratio,
        };
        value.map(|v| v.to_string()).unwrap_or_default()
    }

    fn default_value(self) -> f32 {
        match self {
            Self::Size => TerminalAppearance::DEFAULT_FONT_SIZE,
            Self::Height => TerminalAppearance::DEFAULT_LINE_HEIGHT_RATIO,
            Self::Width => TerminalAppearance::DEFAULT_CELL_WIDTH_RATIO,
        }
    }

    fn range(self) -> std::ops::RangeInclusive<f32> {
        match self {
            Self::Size => TerminalAppearance::FONT_SIZES,
            Self::Height => TerminalAppearance::LINE_HEIGHT_RATIOS,
            Self::Width => TerminalAppearance::CELL_WIDTH_RATIOS,
        }
    }

    fn step(self, draft: &str, count: i32, style: &TerminalAppearance) -> String {
        let range = self.range();
        let current = draft.parse::<f32>().ok().filter(|v| range.contains(v))
            .unwrap_or_else(|| match self {
                Self::Size => style.size(),
                Self::Height => style.height_ratio(),
                Self::Width => style.width_ratio(),
            });
        let next = match self {
            Self::Size => current + count as f32,
            // Step by five hundredths without displaying binary floating-point noise.
            Self::Height | Self::Width => ((current * 100.).round() + count as f32 * 5.) / 100.,
        };
        next.clamp(*range.start(), *range.end()).to_string()
    }

    fn change(self, value: &str) -> Result<GuiChange, &'static str> {
        let value = if value.is_empty() {
            None
        } else {
            let error = match self {
                Self::Size => "Enter a size from 8 to 30 px.",
                Self::Height => "Enter a multiplier from 0.25 to 5.",
                Self::Width => "Enter a multiplier from 0.4 to 1.5.",
            };
            Some(value.parse().ok().filter(|v| self.range().contains(v)).ok_or(error)?)
        };
        Ok(match self {
            Self::Size => GuiChange::FontSize(value),
            Self::Height => GuiChange::LineHeightRatio(value),
            Self::Width => GuiChange::CellWidthRatio(value),
        })
    }
}

pub struct NumberField {
    pub input: Entity<Input>,
    metric: Metric,
    saved: String,
    error: Option<&'static str>,
}

impl EventEmitter<GuiChange> for NumberField {}

impl NumberField {
    fn new(metric: Metric, cx: &mut Context<Self>) -> Self {
        let input = Input::number(NumberFormat::Decimal, metric.unit(), cx);
        let saved = metric.value(&theme::current(cx).terminal);
        input.update(cx, |input, cx| input.set_text(&saved, cx));
        cx.subscribe(&input, |field, _, _: &EditingFinished, cx| field.commit(cx))
            .detach();
        cx.subscribe(&input, |field, input, step: &NumberStep, cx| {
            let value =
                field
                    .metric
                    .step(input.read(cx).text(), step.0, &theme::current(cx).terminal);
            if input.read(cx).text() != value {
                input.update(cx, |input, cx| input.set_text(&value, cx));
                field.error = None;
                if let Ok(change) = field.metric.change(&value) {
                    cx.emit(change);
                }
                cx.notify();
            }
        })
        .detach();
        Self {
            input,
            metric,
            saved,
            error: None,
        }
    }

    pub fn commit(&mut self, cx: &mut Context<Self>) {
        let input = self.input.read(cx);
        if input.is_composing() {
            return;
        }
        let text = input.text().trim();
        let saved = self.metric.value(&theme::current(cx).terminal);
        match self.metric.change(text) {
            Ok(change) => {
                self.error = None;
                if self.metric.change(&saved) != Ok(change.clone()) {
                    cx.emit(change);
                } else {
                    self.input
                        .update(cx, |input, cx| input.set_text(&saved, cx));
                }
            }
            Err(message) => self.error = Some(message),
        }
        cx.notify();
    }
}

impl Render for NumberField {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let style = theme::current(cx).terminal;
        let saved = self.metric.value(&style);
        let placeholder = self.metric.default_value().to_string();
        self.input.update(cx, |input, cx| {
            input.set_placeholder(&placeholder, cx);
            if saved != self.saved
                && !input.is_composing()
                && (input.text() == self.saved
                    || self.metric.change(input.text()) == self.metric.change(&saved))
            {
                input.set_text(&saved, cx);
                self.error = None;
            }
        });
        self.saved = saved;
        let ui = Ui::new(window, cx);
        div()
            .max_w_full()
            .flex()
            .flex_col()
            .items_end()
            .gap_1()
            .child(number_field(self.input.clone()))
            .when_some(self.error, |field, message| {
                field.child(div().w(px(168.)).max_w_full().child(ui.alert(message)))
            })
    }
}

pub struct TerminalSettings {
    shells: Entity<ShellPicker>,
    pub numbers: [Entity<NumberField>; 3],
}

impl TerminalSettings {
    /// Discard uncommitted edits only after the reset has been saved and applied.
    pub fn reset_inputs(&self, cx: &mut App) {
        let style = theme::current(cx).terminal;
        for number in &self.numbers {
            number.update(cx, |field, cx| {
                field.saved = field.metric.value(&style);
                field.error = None;
                field.input.update(cx, |input, cx| input.set_text(&field.saved, cx));
                cx.notify();
            });
        }
    }

    pub fn new<V: 'static>(
        change: fn(&mut V, GuiChange, &mut Context<V>),
        cx: &mut Context<V>,
    ) -> Self {
        let numbers = [Metric::Size, Metric::Height, Metric::Width].map(|metric| {
            let field = cx.new(|cx| NumberField::new(metric, cx));
            cx.subscribe(&field, move |view, _, event: &GuiChange, cx| {
                change(view, event.clone(), cx)
            })
            .detach();
            field
        });
        let shells = cx.new(ShellPicker::new);
        cx.observe(&shells, |_, _, cx| cx.notify()).detach();
        Self { numbers, shells }
    }

    pub fn sessions_group(
        &self,
        ui: Ui,
        cx: &App,
        shell: Option<(&Shell, Option<&ShellProfiles>)>,
        keep_alive: SessionKeepAlive,
        change: impl Fn(&GatewayChange, &mut Window, &mut App) + 'static,
        open: impl Fn(&ShellAction, &mut Window, &mut App) + 'static,
    ) -> SettingsGroup {
        let mut group = SettingsGroup::new(catalog::SESSIONS);
        let change = Rc::new(change);
        if let Some(shell) = shell {
            ShellPicker::add(&self.shells, &mut group, shell, change.clone(), open, ui, cx);
        }
        group.setting(
            catalog::SESSION_KEEP_ALIVE,
            setting_choice(
                "gateway-session-keep-alive",
                keep_alive,
                SessionKeepAlive::ALL,
                SessionKeepAlive::label,
                move |value, w, cx| change(&GatewayChange::SessionKeepAlive(*value), w, cx),
            ),
        );
        group
    }

    pub fn appearance_group(
        &self,
        ui: Ui,
        cx: &App,
        supports_ratios: bool,
        change: impl Fn(GuiChange, &mut Window, &mut App) + 'static,
    ) -> SettingsGroup {
        let change = Rc::new(change);
        let style = theme::current(cx).terminal;
        let fonts = cx.global::<MonospaceFonts>();
        let mut group = SettingsGroup::new(catalog::TERMINAL_APPEARANCE);
        group.notice =
            Some(TerminalPreview(style.clone(), fonts.resolve(&style)).into_any_element());

        let on_scheme = change.clone();
        let schemes = scheme_select(ui, style.scheme, move |v, w, cx| {
            on_scheme(GuiChange::Scheme(*v), w, cx)
        });
        group.grouped_setting("Text", catalog::SCHEME, setting_field(schemes));

        let selected = fonts
            .custom_face(&style.font_family)
            .map(|face| face.font.family.clone())
            .unwrap_or_default();
        let on_font = change.clone();
        let mut families = Select::new(
            "terminal-font-family",
            selected,
            move |v: &SharedString, w, cx| on_font(GuiChange::FontFamily(v.to_string()), w, cx),
        );
        for (value, font) in fonts.choices() {
            let font = font.clone();
            families = families.option_with_content(value, move || {
                div()
                    .min_w_0()
                    .truncate()
                    .font(font.clone())
                    .child(font.family.clone())
            });
        }
        group.grouped_setting("Text", catalog::FONT_FAMILY, setting_field(families));
        let [size, height, width] = &self.numbers;
        group.grouped_setting("Text", catalog::FONT_SIZE, size.clone());
        if supports_ratios {
            group.grouped_setting("Text", catalog::LINE_HEIGHT, height.clone());
            group.grouped_setting("Text", catalog::CELL_WIDTH, width.clone());
        }

        let on_shape = change.clone();
        let mut shapes = Select::new(
            "terminal-cursor-shape",
            style.cursor_shape,
            move |v: &CursorShape, w, cx| on_shape(GuiChange::CursorShape(*v), w, cx),
        );
        for shape in CursorShape::ALL {
            shapes = shapes.option_with_content(shape, move || {
                let mark = div()
                    .absolute()
                    .left_0()
                    .bg(rgb(ui.colors.canvas.foreground));
                let mark = match shape {
                    CursorShape::Underline => mark.bottom_0().w_full().h(px(2.)),
                    CursorShape::Bar => mark.top_0().w(px(2.)).h_full(),
                    CursorShape::Block => mark.top_0().size_full(),
                };
                preview_label(
                    div()
                        .relative()
                        .w(px(10.))
                        .h(px(14.))
                        .flex_none()
                        .child(mark),
                    shape.label(),
                )
            });
        }
        group.grouped_setting("Cursor", catalog::CURSOR_SHAPE, setting_field(shapes));
        group.grouped_setting(
            "Cursor",
            catalog::CURSOR_BLINK,
            div().flex().child(
                ui.switch("terminal-cursor-blink", style.blink_cursor, move |on, w, cx| {
                    change(GuiChange::BlinkCursor(*on), w, cx)
                }),
            ),
        );
        group
    }
}

#[cfg(test)]
mod tests {
    use super::{GuiChange, Metric, TerminalAppearance};

    #[test]
    fn terminal_metrics_step_from_defaults_and_accept_fractional_ratios() {
        let style = TerminalAppearance::default();
        assert_eq!(Metric::Size.step("", 1, &style), "16");
        assert_eq!(Metric::Height.step("", -1, &style), "1.15");
        assert_eq!(Metric::Width.step("", 1, &style), "0.65");
        assert_eq!(Metric::Width.step("0.65", -1, &style), "0.6");
        assert_eq!(Metric::Width.step("0.4", -1, &style), "0.4");
        assert_eq!(Metric::Height.change("1.35"), Ok(GuiChange::LineHeightRatio(Some(1.35))));
        assert_eq!(Metric::Width.change(""), Ok(GuiChange::CellWidthRatio(None)));
        assert!(Metric::Height.change("18").is_err());
        assert!(Metric::Width.change("-1").is_err());
    }
}
