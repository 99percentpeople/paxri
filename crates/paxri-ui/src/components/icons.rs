//! App logo and monochrome interface icons shared by the desktop and mobile apps.
use gpui::{prelude::*, *};
use paxri_config::DevicePlatform;
use std::{collections::HashMap, sync::Arc};

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Icon {
    Menu,
    Stop,
    Home,
    Monitor,
    Windows,
    Android,
    Penguin,
    MacOs,
    Globe,
    Sun,
    Moon,
    Check,
    Copy,
    File,
    Book,
    Code,
    ArrowUpRight,
    Download,
    CircleArrowUp,
    Refresh,
    ShieldCheck,
    Filter,
    FilterX,
    Settings,
    Search,
    Close,
    Minimize,
    Maximize,
    Restore,
    Server,
    Ellipsis,
    Pencil,
    ScanQr,
    Pause,
    Play,
    Trash,
    ArrowLeft,
    ChevronDown,
    ChevronUp,
    ChevronLeft,
    ChevronRight,
    TabsOnLeft,
    TabsOnTop,
    Terminal,
    Bell,
    Plus,
    Forward,
    Info,
}

impl Icon {
    pub fn device(platform: DevicePlatform) -> Self {
        match platform {
            DevicePlatform::Windows => Self::Windows,
            DevicePlatform::Android => Self::Android,
            DevicePlatform::Linux => Self::Penguin,
            DevicePlatform::MacOs => Self::MacOs,
            DevicePlatform::Web => Self::Globe,
            DevicePlatform::Unknown => Self::Monitor,
        }
    }

    /// Draw a monochrome icon using the element's text color.
    pub fn draw(self, size: f32) -> impl IntoElement {
        self.draw_rotated(size, 0.)
    }

    pub(super) fn draw_rotated(self, size: f32, degrees: f32) -> impl IntoElement {
        const FRAME: &[(f32, f32)] = &[
            (1.5, 2.5),
            (14.5, 2.5),
            (14.5, 13.5),
            (1.5, 13.5),
            (1.5, 2.5),
        ];
        const FILTER: &[(f32, f32)] = &[
            (1.5, 2.),
            (14.5, 2.),
            (9., 8.5),
            (9., 12.),
            (6.5, 13.5),
            (6.5, 8.5),
            (1.5, 2.),
        ];
        const fn dot(x: f32) -> [(f32, f32); 8] {
            [
                (x - 0.5, 6.75), (x + 0.5, 6.75), (x + 1.25, 7.5), (x + 1.25, 8.5),
                (x + 0.5, 9.25), (x - 0.5, 9.25), (x - 1.25, 8.5), (x - 1.25, 7.5),
            ]
        }
        const ELLIPSIS: &[&[(f32, f32)]] = &[&dot(3.), &dot(8.), &dot(13.)];
        let platform = |path: &'static str, data: &'static [u8]| {
            canvas(
                |_, _, _| (),
                move |bounds, _, window, cx| {
                    let color = window.text_style().color;
                    let _ = window.paint_svg(bounds, path.into(), Some(data), Default::default(), color, cx);
                },
            )
            .size(px(size))
            .flex_none()
            .into_any_element()
        };
        // The atlas key and the embedded mask must always refer to the same file.
        macro_rules! platform_icon {
            ($path:literal) => { platform($path, include_bytes!($path)) };
        }
        let strokes: &[&[(f32, f32)]] = match self {
            Self::Menu => &[
                &[(2., 3.5), (14., 3.5)], &[(2., 8.), (14., 8.)], &[(2., 12.5), (14., 12.5)],
            ],
            Self::Stop => &[&[(5.1, 5.1), (10.9, 5.1), (10.9, 10.9), (5.1, 10.9), (5.1, 5.1)]],
            Self::Home => &[
                &[(1., 7.4), (8., 1.8), (15., 7.4)],
                &[
                    (3., 6.),
                    (3., 14.),
                    (6.5, 14.),
                    (6.5, 9.),
                    (9.5, 9.),
                    (9.5, 14.),
                    (13., 14.),
                    (13., 6.),
                ],
            ],
            Self::Monitor => return platform_icon!("platform/monitor.svg"),
            Self::Windows => return platform_icon!("platform/windows.svg"),
            Self::Penguin => return platform_icon!("platform/linux.svg"),
            Self::MacOs => return platform_icon!("platform/macos.svg"),
            Self::Android => return platform_icon!("platform/android.svg"),
            Self::Globe => return platform_icon!("platform/web.svg"),
            Self::Sun => &[
                &[
                    (8., 4.6),
                    (10.4, 5.6),
                    (11.4, 8.),
                    (10.4, 10.4),
                    (8., 11.4),
                    (5.6, 10.4),
                    (4.6, 8.),
                    (5.6, 5.6),
                    (8., 4.6),
                ],
                &[(8., 1.), (8., 3.)],
                &[(8., 13.), (8., 15.)],
                &[(1., 8.), (3., 8.)],
                &[(13., 8.), (15., 8.)],
                &[(3., 3.), (4.4, 4.4)],
                &[(11.6, 11.6), (13., 13.)],
                &[(3., 13.), (4.4, 11.6)],
                &[(11.6, 4.4), (13., 3.)],
            ],
            Self::Moon => &[&[
                (12.8, 10.7),
                (10.4, 11.),
                (7.9, 10.2),
                (6., 8.4),
                (5.1, 5.9),
                (5.3, 3.2),
                (3.3, 5.),
                (2.5, 7.8),
                (3., 10.4),
                (4.6, 12.4),
                (7.2, 13.5),
                (9.7, 13.3),
                (11.6, 12.3),
                (12.8, 10.7),
            ]],
            Self::Forward => &[
                &[(2., 5.), (14., 5.), (11., 2.)],
                &[(14., 11.), (2., 11.), (5., 14.)],
            ],
            Self::Copy => &[
                &[(6., 6.), (14., 6.), (14., 14.), (6., 14.), (6., 6.)],
                &[(9.8, 4.), (9.8, 2.), (2., 2.), (2., 9.8), (4., 9.8)],
            ],
            Self::Download => &[
                &[(8., 1.5), (8., 10.)],
                &[(4.5, 6.5), (8., 10.), (11.5, 6.5)],
                &[(2., 10.), (2., 13.5), (14., 13.5), (14., 10.)],
            ],
            Self::CircleArrowUp => &[
                &[(8., 12.), (8., 4.)],
                &[(4.5, 7.5), (8., 4.), (11.5, 7.5)],
            ],
            Self::Refresh => &[
                &[
                    (13.4, 6.5),
                    (12.8, 4.7),
                    (11.4, 3.2),
                    (9.6, 2.4),
                    (7.6, 2.2),
                    (5.6, 2.7),
                    (4., 3.9),
                    (2.9, 5.6),
                    (2.5, 7.6),
                    (2.8, 9.6),
                    (3.8, 11.4),
                    (5.4, 12.7),
                    (7.4, 13.4),
                    (9.4, 13.3),
                    (11.3, 12.4),
                    (12.6, 11.),
                ],
                &[(13.5, 2.4), (13.5, 6.6), (9.3, 6.6)],
            ],
            Self::File => &[&[(3., 1.5), (9., 1.5), (13., 5.5), (13., 14.5), (3., 14.5), (3., 1.5)], &[(9., 1.5), (9., 5.5), (13., 5.5)], &[(5.5, 9.), (10.5, 9.)], &[(5.5, 11.5), (10., 11.5)]],
            Self::Book => &[
                &[(8., 4.), (5.5, 2.8), (1.5, 2.8), (1.5, 12.2), (5.5, 12.2), (8., 13.4),
                  (10.5, 12.2), (14.5, 12.2), (14.5, 2.8), (10.5, 2.8), (8., 4.), (8., 13.4)],
            ],
            Self::Code => &[
                &[(4.5, 4.8), (1.5, 8.), (4.5, 11.2)],
                &[(9.4, 2.8), (6.6, 13.2)],
                &[(11.5, 4.8), (14.5, 8.), (11.5, 11.2)],
            ],
            Self::ArrowUpRight => &[
                &[(3.5, 12.5), (12.5, 3.5)],
                &[(4., 3.5), (12.5, 3.5), (12.5, 12.)],
            ],
            Self::Check => &[&[(2.5, 8.), (6., 11.5), (13.5, 4.)]],
            Self::ShieldCheck => &[
                &[
                    (8., 1.3), (13.5, 3.4), (13.5, 7.2), (13.1, 9.5),
                    (12., 11.5), (10.3, 13.1), (8., 14.5), (5.7, 13.1),
                    (4., 11.5), (2.9, 9.5), (2.5, 7.2), (2.5, 3.4), (8., 1.3),
                ],
                &[(5.5, 7.6), (7.3, 9.4), (10.7, 5.9)],
            ],
            Self::Filter => &[FILTER],
            Self::FilterX => &[
                FILTER,
                &[(10.8, 10.5), (14.8, 14.5)],
                &[(14.8, 10.5), (10.8, 14.5)],
            ],
            Self::Close => &[&[(4., 4.), (12., 12.)], &[(12., 4.), (4., 12.)]],
            Self::Minimize => &[&[(3., 8.), (13., 8.)]],
            Self::Maximize => &[&[(3., 3.), (13., 3.), (13., 13.), (3., 13.), (3., 3.)]],
            Self::Restore => &[
                &[(5.5, 5.5), (5.5, 3.), (13., 3.), (13., 10.5), (10.5, 10.5)],
                &[(3., 5.5), (10.5, 5.5), (10.5, 13.), (3., 13.), (3., 5.5)],
            ],
            Self::Search => &[
                &[
                    (11.1, 6.4),
                    (10.7, 8.5),
                    (9.4, 10.1),
                    (7.5, 11.),
                    (5.3, 10.9),
                    (3.4, 9.8),
                    (2.2, 8.),
                    (2., 5.9),
                    (2.7, 3.9),
                    (4.3, 2.5),
                    (6.4, 2.),
                    (8.5, 2.5),
                    (10.2, 4.),
                    (11.1, 6.4),
                ],
                &[(10., 10.), (14.3, 14.3)],
            ],
            Self::Server => &[
                &[(2., 2.), (14., 2.), (14., 7.), (2., 7.), (2., 2.)],
                &[(2., 9.), (14., 9.), (14., 14.), (2., 14.), (2., 9.)],
                &[(4.3, 4.5), (5., 4.5)],
                &[(4.3, 11.5), (5., 11.5)],
            ],
            Self::Settings => &[
                &[(1., 5.), (4., 5.)],
                &[(7.5, 5.), (15., 5.)],
                &[(4., 3.), (7.5, 3.), (7.5, 7.), (4., 7.), (4., 3.)],
                &[(1., 11.), (9., 11.)],
                &[(12.5, 11.), (15., 11.)],
                &[(9., 9.), (12.5, 9.), (12.5, 13.), (9., 13.), (9., 9.)],
            ],
            Self::Ellipsis => ELLIPSIS,
            Self::Pencil => &[
                &[(2., 14.), (3., 10.), (11., 2.), (14., 5.), (6., 13.), (2., 14.)],
                &[(9., 4.), (12., 7.)],
            ],
            Self::ScanQr => &[
                &[(2., 2.), (6., 2.), (6., 6.), (2., 6.), (2., 2.)],
                &[(10., 2.), (14., 2.), (14., 6.), (10., 6.), (10., 2.)],
                &[(2., 10.), (6., 10.), (6., 14.), (2., 14.), (2., 10.)],
                &[(10., 10.), (12., 10.), (12., 12.), (14., 12.), (14., 14.)],
                &[(10., 12.), (10., 14.), (12., 14.)],
            ],
            Self::Pause => &[&[(5.5, 3.), (5.5, 13.)], &[(10.5, 3.), (10.5, 13.)]],
            Self::Play => &[&[(4., 2.5), (13., 8.), (4., 13.5), (4., 2.5)]],
            Self::Trash => &[
                &[(2., 4.5), (14., 4.5)],
                &[(5.5, 4.5), (5.5, 2.), (10.5, 2.), (10.5, 4.5)],
                &[(3.5, 4.5), (4.5, 14.), (11.5, 14.), (12.5, 4.5)],
                &[(6.5, 7.), (6.8, 11.5)], &[(9.5, 7.), (9.2, 11.5)],
            ],
            Self::ArrowLeft => &[&[(13.5, 8.), (2.5, 8.)], &[(8., 2.5), (2.5, 8.), (8., 13.5)]],
            Self::ChevronDown => &[&[(3.5, 6.), (8., 10.5), (12.5, 6.)]],
            Self::ChevronUp => &[&[(3.5, 10.), (8., 5.5), (12.5, 10.)]],
            Self::ChevronLeft => &[&[(10., 3.5), (5.5, 8.), (10., 12.5)]],
            Self::ChevronRight => &[&[(6., 3.5), (10.5, 8.), (6., 12.5)]],
            Self::TabsOnLeft => &[FRAME, &[(5.5, 2.5), (5.5, 13.5)]],
            Self::TabsOnTop => &[FRAME, &[(1.5, 6.), (14.5, 6.)]],
            Self::Terminal => &[
                &[(2., 3.5), (6.5, 8.), (2., 12.5)],
                &[(8., 12.5), (14., 12.5)],
            ],
            Self::Bell => &[
                &[(8., 1.5), (8., 2.6)],
                &[
                    (2.2, 11.8),
                    (3.4, 10.6),
                    (3.8, 8.8),
                    (3.8, 6.4),
                    (4.3, 4.4),
                    (5.9, 3.),
                    (8., 2.6),
                    (10.1, 3.),
                    (11.7, 4.4),
                    (12.2, 6.4),
                    (12.2, 8.8),
                    (12.6, 10.6),
                    (13.8, 11.8),
                    (2.2, 11.8),
                ],
                &[(6.3, 13.4), (7.1, 14.3), (8., 14.5), (8.9, 14.3), (9.7, 13.4)],
            ],
            Self::Plus => &[&[(8., 2.5), (8., 13.5)], &[(2.5, 8.), (13.5, 8.)]],
            Self::Info => &[&[(8., 7.2), (8., 11.7)]],
        };
        canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                let scale = size / 16.;
                let color = window.text_style().color;
                if self == Self::Stop {
                    window.paint_quad(quad(
                        bounds, px(size / 2.), transparent_black(), px(1.5), color,
                        BorderStyle::default(),
                    ));
                }
                if matches!(self, Self::Info | Self::CircleArrowUp) {
                    window.paint_quad(quad(
                        bounds, px(size / 2.), transparent_black(), px(1.25 * scale), color,
                        BorderStyle::default(),
                    ));
                }
                if self == Self::Info {
                    let dot_size = px(1.85 * scale);
                    let dot_origin = point(
                        bounds.origin.x + px(8. * scale) - dot_size / 2.,
                        bounds.origin.y + px(4.7 * scale) - dot_size / 2.,
                    );
                    window.paint_quad(quad(
                        Bounds::new(dot_origin, gpui::size(dot_size, dot_size)),
                        dot_size / 2.,
                        color,
                        px(0.),
                        transparent_black(),
                        BorderStyle::default(),
                    ));
                }
                let mut path = match self {
                    Self::Ellipsis | Self::Stop => PathBuilder::fill(),
                    _ => PathBuilder::stroke(px(1.4 * scale)),
                };
                for stroke in strokes {
                    if let Some((&(x, y), rest)) = stroke.split_first() {
                        path.move_to(point(px(x), px(y)));
                        for &(x, y) in rest {
                            path.line_to(point(px(x), px(y)));
                        }
                    }
                }
                if degrees != 0. {
                    path.translate(point(px(-8.), px(-8.)));
                    path.rotate(degrees);
                    path.translate(point(px(8.), px(8.)));
                }
                path.scale(scale);
                path.translate(bounds.origin);
                if let Ok(path) = path.build() {
                    window.paint_path(path, color);
                }
            },
        )
        .size(px(size))
        .flex_none()
        .into_any_element()
    }

    pub fn label(self, text: impl Into<SharedString>) -> Div {
        div()
            .flex()
            .min_w_0()
            .items_center()
            .gap_2()
            .child(self.draw(16.))
            .child(div().min_w_0().truncate().child(text.into()))
    }
}

#[derive(Default)]
struct LogoCache(HashMap<(bool, Size<DevicePixels>), Arc<RenderImage>>);

impl Global for LogoCache {}

impl super::Ui {
    pub fn app_logo(self, size: f32) -> Div {
        let light = std::ptr::eq(self.colors, &crate::theme::LIGHT);
        let logo = canvas(
            move |bounds, window, cx| {
                // img(ImageFormat::Svg) uses one fixed raster, which aliases at small sizes.
                let pixels = bounds.size.to_device_pixels(window.scale_factor());
                let key = (light, pixels);
                if let Some(image) = cx.try_global::<LogoCache>().and_then(|cache| cache.0.get(&key)) {
                    return Some(Arc::clone(image));
                }
                let bytes: &[u8] = if light {
                    include_bytes!("../../../../assets/paxri-light.svg")
                } else {
                    include_bytes!("../../../../assets/paxri.svg")
                };
                let renderer = cx.svg_renderer();
                let svg = renderer.parse_svg(bytes).ok()?;
                let image = renderer.render_parsed(&svg, SvgSize::ExactSize(pixels)).ok()?;
                cx.default_global::<LogoCache>().0.insert(key, Arc::clone(&image));
                Some(image)
            },
            |bounds, image, window, _| {
                if let Some(image) = image {
                    let _ = window.paint_image(bounds, bounds, Default::default(), image, 0, false);
                }
            },
        );
        div().flex_none().size(px(size)).child(logo.size_full())
    }

    /// A determinate ring around a glyph, starting at twelve o'clock.
    pub fn progress_ring(self, icon: Icon, percent: u8, diameter: f32) -> Div {
        let ring = canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                let stroke = px(2.);
                let radius = px(diameter / 2.);
                let accent = rgb(self.colors.primary.background);
                let track = if percent >= 100 { accent } else { rgb(self.colors.input_border) };
                window.paint_quad(quad(
                    bounds, radius, transparent_black(), stroke, track, BorderStyle::default(),
                ));
                if percent == 0 || percent >= 100 {
                    return;
                }

                let arc_radius = radius - stroke / 2.;
                let at = |step: u8| {
                    let (sin, cos) = (std::f32::consts::TAU * f32::from(step) / 100.).sin_cos();
                    point(radius + arc_radius * sin, radius - arc_radius * cos)
                };
                let mut arc = PathBuilder::stroke(stroke);
                arc.move_to(at(0));
                for step in 1..=percent {
                    arc.line_to(at(step));
                }
                arc.translate(bounds.origin);
                if let Ok(path) = arc.build() {
                    window.paint_path(path, accent);
                }
            },
        );
        div()
            .relative()
            .size(px(diameter))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .child(ring.absolute().inset_0())
            .child(icon.draw(diameter * 0.6))
    }
}
