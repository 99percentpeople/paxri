//! Route summaries and recent traffic and latency samples for device details.
pub(crate) mod route;
use gpui::{prelude::*, *};
use lyon_path::LineJoin;
use paxri_core::{
    connection::{ConnectionTraffic, PathKind, PeerConnection, format_bytes},
    network_log::ConnectionKey,
};
use paxri_ui::components::{ButtonVariant, Ui, single_line, tooltip};
use paxri_ui::theme::{CONTROL_RADIUS, PANEL_RADIUS, TextRole, TypographyExt};
use std::{
    collections::{HashMap, VecDeque},
    rc::Rc,
    time::{Duration, Instant},
};

/// Peer details sample every tick. The status and directory views refresh less often.
pub const PEER_SAMPLE_INTERVAL: Duration = Duration::from_secs(1);
pub const STATUS_REFRESH_TICKS: u32 = 3;
pub const DIRECTORY_REFRESH_TICKS: u32 = 3 * STATUS_REFRESH_TICKS;

const WINDOW: Duration = Duration::from_secs(60);
// Coalesce incidental status events while allowing normal IPC jitter between one-second ticks.
const MIN_INTERVAL: Duration = Duration::from_millis(500);
const MAX_LINE_GAP: Duration = Duration::from_secs(5);
const CHART_STROKE: StrokeOptions = StrokeOptions::DEFAULT
    .with_line_width(1.4)
    .with_line_join(LineJoin::Round);

#[derive(Hash, PartialEq, Eq)]
enum ConnectionId {
    Reported(u64),
    // Older gateways may only report the connection role and its opening time.
    Legacy(String, Option<i64>),
}

impl From<&PeerConnection> for ConnectionId {
    fn from(conn: &PeerConnection) -> Self {
        match conn.connection_id {
            Some(id) => Self::Reported(id),
            None => Self::Legacy(conn.protocol.clone(), conn.traffic.map(|t| t.connected_at_ms)),
        }
    }
}

struct Sample {
    at: Instant,
    traffic: Option<ConnectionTraffic>,
    upload: Option<u64>,
    download: Option<u64>,
    latency: Option<u64>,
}

fn sample(samples: &mut VecDeque<Sample>, now: Instant, path: &PeerConnection) {
    // Keep the outgoing point until its connected successor reaches the left edge.
    while samples.front().is_some_and(|s| now - s.at > WINDOW + MAX_LINE_GAP) {
        samples.pop_front();
    }
    if samples.back().is_some_and(|s| now - s.at < MIN_INTERVAL) {
        return;
    }
    let rates = samples
        .back()
        .filter(|last| now - last.at <= MAX_LINE_GAP)
        .and_then(|last| path.traffic?.rates_since(last.traffic?, now - last.at));
    samples.push_back(Sample {
        at: now,
        traffic: path.traffic,
        upload: rates.map(|r| r.upload_bytes_per_second),
        download: rates.map(|r| r.download_bytes_per_second),
        latency: path.rtt_ms,
    });
}

#[derive(Default)]
struct Series {
    opened_at_ms: Option<i64>,
    samples: VecDeque<Sample>,
}

impl Series {
    fn record(&mut self, now: Instant, conn: &PeerConnection) {
        if let Some(traffic) = conn.traffic {
            // A gateway can reuse a physical ID after the original connection closes.
            if self.opened_at_ms.is_some_and(|opened| opened != traffic.connected_at_ms) {
                self.samples.clear();
            }
            self.opened_at_ms = Some(traffic.connected_at_ms);
        }
        sample(&mut self.samples, now, conn);
    }
}

#[derive(Default)]
pub struct ConnectionHistory {
    connections: HashMap<(String, ConnectionId), Series>,
}

impl ConnectionHistory {
    pub fn record_peer(&mut self, id: &str, paths: &[PeerConnection]) {
        self.record([(id, paths)]);
    }

    pub fn record<'a>(&mut self, peers: impl IntoIterator<Item = (&'a str, &'a [PeerConnection])>) {
        self.record_at(peers, Instant::now());
    }

    fn record_at<'a>(&mut self, peers: impl IntoIterator<Item = (&'a str, &'a [PeerConnection])>, now: Instant) {
        // A snapshot can briefly omit a connection while its path is being selected.
        self.connections.retain(|_, series| {
            series.samples.back().is_some_and(|last| now - last.at <= WINDOW)
        });
        for (id, paths) in peers {
            for path in paths {
                self.connections.entry((id.to_owned(), path.into())).or_default().record(now, path);
            }
        }
    }

    fn samples(&self, id: &str, path: &PeerConnection) -> Option<&VecDeque<Sample>> {
        self.connections.get(&(id.to_owned(), path.into())).map(|s| &s.samples)
    }

    pub fn device_section(
        &self,
        view: DeviceConnectionView<'_>,
        ui: Ui,
        recent_routes: impl Fn(&ConnectionKey) -> Vec<(SharedString, SharedString)>,
        open_connection_logs: impl Fn(ConnectionKey, &mut Window, &mut App) + 'static,
        open_device_logs: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Div {
        let pad_x = px(if view.compact { 12. } else { 14. });
        let open_conn = Rc::new(open_connection_logs);
        let open_dev = Rc::new(open_device_logs);
        let title = if view.paths.len() > 1 {
            "Connections"
        } else {
            "Connection"
        };
        let mut heading = div()
            .w_full()
            .min_w_0()
            .flex()
            .items_center()
            .gap_2()
            .child(div().text_role(TextRole::Subtitle).child(title));
        if view.paths.len() > 1 {
            heading = heading.child(
                div()
                    .rounded_full()
                    .bg(rgb(ui.colors.accent.background))
                    .text_color(rgb(ui.colors.muted_foreground))
                    .px(px(7.))
                    .py(px(1.))
                    .text_role(TextRole::Badge)
                    .child(view.paths.len().to_string()),
            );
        }
        let mut section = div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap_3()
            .child(heading);
        if view.paths.is_empty() {
            let active_transition = matches!(view.state, "Connecting" | "Reconnecting");
            let dot = div()
                .size(px(7.))
                .rounded_full()
                .flex_none()
                .border_1()
                .border_color(rgb(if active_transition {
                    ui.colors.warning
                } else {
                    ui.colors.muted_foreground
                }))
                .when(active_transition, |dot| dot.bg(rgb(ui.colors.warning)));
            let open_dev = open_dev.clone();
            let card = div()
                .w_full()
                .min_w_0()
                .rounded(PANEL_RADIUS)
                .border_1()
                .border_color(rgb(ui.colors.border))
                .bg(rgb(ui.colors.card))
                .px(pad_x)
                .py(px(12.))
                .flex()
                .flex_col()
                .gap_3()
                .child(
                    div()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(dot)
                        .child(div().text_role(TextRole::Label).child(view.state)),
                )
                .child(
                    div().flex().child(
                        ui.button(ButtonVariant::Outline, "device-view-logs", "View device logs")
                            .on_click(move |_, w, cx| open_dev(w, cx)),
                    ),
                );
            return section.child(card);
        }

        for (index, path) in view.paths.iter().enumerate() {
            let (route, address) = route::Route::selected(path);
            let (_, endpoint, _) = route.labels();
            let streams: Vec<_> = path.stream_labels_matching(|_| true).collect();
            let mut header_top = div()
                .min_w_0()
                .flex()
                .flex_wrap()
                .items_center()
                .gap_2()
                .child(div().text_role(TextRole::Subtitle).child(path.protocol.clone()));
            for stream in streams {
                header_top = header_top.child(
                    div()
                        .rounded_full()
                        .bg(rgb(ui.colors.accent.background))
                        .text_color(rgb(ui.colors.muted_foreground))
                        .px_2()
                        .py(px(1.))
                        .text_role(TextRole::Badge)
                        .child(stream),
                );
            }
            let mut route_row = div()
                .min_w_0()
                .flex()
                .items_center()
                .gap(px(6.))
                .child(route.badge(ui));
            if !endpoint.is_empty() {
                route_row = route_row.child(
                    ui.caption(endpoint)
                        .font(view.mono.clone())
                        .min_w_0()
                        .truncate()
                        .text_ellipsis_middle(),
                );
            }
            let card_header = div()
                .w_full()
                .min_w_0()
                .px(pad_x)
                .py(px(12.))
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(header_top)
                .child(route_row);

            let charts = div()
                .id(("device-traffic", index))
                .w_full()
                .min_w_0()
                .px(pad_x)
                .py(px(12.))
                .border_t_1()
                .border_color(rgb(ui.colors.border))
                .child(self.metrics(view.peer_id, path, ui, &view.mono));

            let mut details = div()
                .w_full()
                .min_w_0()
                .px(pad_x)
                .py(px(12.))
                .border_t_1()
                .border_color(rgb(ui.colors.border))
                .flex()
                .flex_col()
                .gap_3();

            let mut fields = route.fields();
            if let Some(addr) = route.remote_allocation(address) {
                fields.push(("Remote TURN allocation".into(), addr.into()));
            }
            if !fields.is_empty() {
                let mut list = div().w_full().min_w_0().flex().flex_col().gap_2();
                for (field_ix, (label, value)) in fields.into_iter().enumerate() {
                    let copy = route::copy_address(
                        ui,
                        SharedString::from(format!("device-copy-{index}-{field_ix}")),
                        &label,
                        value.clone(),
                    );
                    let copy = if view.compact {
                        copy
                    } else {
                        copy.max_height(px(26.))
                    };
                    list = list.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .flex()
                                    .flex_col()
                                    .gap(px(1.))
                                    .child(ui.caption(label))
                                    .child(
                                        div()
                                            .min_w_0()
                                            .text_role(TextRole::Caption)
                                            .font(view.mono.clone())
                                            .child(value),
                                    ),
                            )
                            .child(copy),
                    );
                }
                details = details.child(list);
            }

            let mut standby: Vec<_> = path.path_candidates.iter().filter(|p| !p.selected).collect();
            standby.sort_by_key(|p| p.rtt_ms);
            if !standby.is_empty() {
                let mut list = div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(6.))
                    .child(ui.caption("Standby routes").font_weight(FontWeight::SEMIBOLD));
                for candidate_path in standby {
                    let candidate = route::Route::from_path(
                        candidate_path.kind,
                        &candidate_path.address,
                        Some(candidate_path),
                    );
                    let (_, candidate_endpoint, _) = candidate.labels();
                    let mut left = div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(
                            div()
                                .flex_none()
                                .text_role(TextRole::Badge)
                                .child(candidate.tag()),
                        );
                    if !candidate_endpoint.is_empty() {
                        left = left.child(
                            ui.caption(candidate_endpoint)
                                .font(view.mono.clone())
                                .min_w_0()
                                .truncate()
                                .text_ellipsis_middle(),
                        );
                    }
                    list = list.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .rounded(CONTROL_RADIUS)
                            .bg(rgb(ui.colors.accent.background))
                            .px(px(9.))
                            .py(px(6.))
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(left)
                            .child(
                                ui.caption(latency_label(Some(candidate_path.rtt_ms)))
                                    .font(view.mono.clone())
                                    .flex_none(),
                            ),
                    );
                }
                details = details.child(list);
            }

            if let (Some(cid), Some(traffic)) = (path.connection_id, path.traffic) {
                let scope = ConnectionKey {
                    peer: view.peer_id.into(),
                    id: cid,
                    opened_ms: traffic.connected_at_ms,
                };
                let recent = recent_routes(&scope);
                let mut recent_section = div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(
                        ui.caption("Recent route selections")
                            .font_weight(FontWeight::SEMIBOLD),
                    );
                if recent.is_empty() {
                    recent_section = recent_section.child(ui.caption(
                        view.log_notice
                            .unwrap_or("No recorded route selections.")
                            .to_owned(),
                    ));
                }
                for (ts, message) in recent {
                    recent_section = recent_section.child(
                        div()
                            .w_full()
                            .min_w_0()
                            .flex()
                            .when(view.compact, |row| row.flex_col())
                            .when(!view.compact, |row| row.flex_wrap())
                            .gap_x_2()
                            .child(ui.caption(ts).font(view.mono.clone()).flex_none())
                            .child(
                                div()
                                    .text_role(TextRole::Caption)
                                    .font(view.mono.clone())
                                    .min_w_0()
                                    .max_w_full()
                                    .child(message),
                            ),
                    );
                }
                let open_conn = open_conn.clone();
                details = details.child(recent_section).child(
                    div().flex().child(
                        ui.button(
                            ButtonVariant::Outline,
                            SharedString::from(format!("device-conn-logs-{index}")),
                            "View connection logs",
                        )
                        .on_click(move |_, w, cx| open_conn(scope.clone(), w, cx)),
                    ),
                );
            } else {
                let open_dev = open_dev.clone();
                details = details.child(
                    div().flex().child(
                        ui.button(
                            ButtonVariant::Outline,
                            SharedString::from(format!("device-logs-{index}")),
                            "View device logs",
                        )
                        .on_click(move |_, w, cx| open_dev(w, cx)),
                    ),
                );
            }

            let card = div()
                .w_full()
                .min_w_0()
                .flex_none()
                .flex()
                .flex_col()
                .rounded(PANEL_RADIUS)
                .border_1()
                .border_color(rgb(ui.colors.border))
                .bg(rgb(ui.colors.card))
                .overflow_hidden()
                .child(card_header)
                .child(charts)
                .child(details);
            section = section.child(card);
        }
        section
    }

    fn metrics(&self, id: &str, path: &PeerConnection, ui: Ui, mono: &Font) -> Div {
        let history = self.samples(id, path);
        let last = history.and_then(|h| h.back());
        let traffic = path.traffic;
        let mut row = div()
            .w_full()
            .min_w_0()
            .flex()
            .gap_3();
        for (metric, rate, total) in [
            (
                Metric::Upload,
                last.and_then(|s| s.upload),
                traffic.map(|t| t.sent_bytes),
            ),
            (
                Metric::Download,
                last.and_then(|s| s.download),
                traffic.map(|t| t.received_bytes),
            ),
            (Metric::Latency, path.rtt_ms, None),
        ] {
            let value = match (metric, rate) {
                (Metric::Latency, rtt) => latency_label(rtt),
                (_, None) => "—".to_owned(),
                (_, Some(bytes)) => format!("{}/s", format_bytes(bytes)),
            };
            let label = metric.label();
            let hint = match total {
                Some(bytes) => format!(
                    "{} {} on this connection",
                    format_bytes(bytes),
                    if matches!(metric, Metric::Upload) {
                        "sent"
                    } else {
                        "received"
                    }
                ),
                None if matches!(metric, Metric::Latency) => "End-to-end round-trip time to this device".into(),
                None => "Traffic statistics unavailable".into(),
            };
            row = row.child(
                div()
                    .min_w_0()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .child(single_line(ui.caption(label)))
                    .child(single_line(div()).text_role(TextRole::Label).font(mono.clone()).child(value))
                    .child(
                        div()
                            .w_full()
                            .h(px(22.))
                            .children(history.and_then(|h| sparkline(h, metric, ui))),
                    )
                    .id(label)
                    .tooltip(tooltip(hint.into())),
            );
        }
        row
    }
}

pub struct DeviceConnectionView<'a> {
    pub peer_id: &'a str,
    pub paths: &'a [PeerConnection],
    pub state: &'static str,
    pub log_notice: Option<&'a str>,
    pub compact: bool,
    pub mono: Font,
}

#[derive(Clone, Copy)]
enum Metric {
    Upload,
    Download,
    Latency,
}

impl Metric {
    fn label(self) -> &'static str {
        match self {
            Self::Upload => "Upload",
            Self::Download => "Download",
            Self::Latency => "Peer RTT",
        }
    }
    fn value(self, sample: &Sample) -> Option<u64> {
        match self {
            Self::Upload => sample.upload,
            Self::Download => sample.download,
            Self::Latency => sample.latency,
        }
    }
}

fn chart_segments(
    visible: &[(Instant, u64)],
    single_reading: bool,
) -> impl Iterator<Item = &[(Instant, u64)]> + Clone {
    visible
        .chunk_by(|previous, next| next.0 - previous.0 <= MAX_LINE_GAP)
        .filter(move |segment| single_reading || segment.len() >= 2)
}

fn chart_x(at: Instant, now: Instant) -> f32 {
    // Keep offscreen coordinates so the content mask clips the original slope.
    (1.0 - now.duration_since(at).div_duration_f64(WINDOW)) as f32
}

fn chart_window(points: &[(Instant, u64)], now: Instant) -> &[(Instant, u64)] {
    let first = points.partition_point(|&(at, _)| now.duration_since(at) > WINDOW);
    let Some(&(at, _)) = points.get(first) else { return &[] };
    if first > 0 && now.duration_since(at) < WINDOW && at - points[first - 1].0 <= MAX_LINE_GAP {
        &points[first - 1..]
    } else {
        &points[first..]
    }
}

struct ChartScale {
    bottom: f64,
    span: f64,
}

impl ChartScale {
    fn for_values(metric: Metric, mut values: impl Iterator<Item = u64>) -> Option<Self> {
        let first = values.next()?;
        let (min, max) = values.fold((first, first), |(min, max), value| {
            (min.min(value), max.max(value))
        });
        let max = max as f64;
        Some(match metric {
            Metric::Upload | Metric::Download => Self { bottom: 0., span: max.max(1.) },
            Metric::Latency => {
                let min = min as f64;
                let midpoint = (min + max) / 2.;
                // Leave room around peaks and keep millisecond jitter in proportion.
                let span = ((max - min) * 1.25).max(10.).max(midpoint * 0.2);
                Self { bottom: (midpoint - span / 2.).max(0.), span }
            }
        })
    }

    fn y(&self, value: u64) -> f32 {
        (1. - (value as f64 - self.bottom) / self.span) as f32
    }
}

fn sparkline(samples: &VecDeque<Sample>, metric: Metric, ui: Ui) -> Option<impl IntoElement> {
    let points: Vec<_> = samples
        .iter()
        .filter_map(|s| Some((s.at, metric.value(s)?)))
        .collect();
    if points.is_empty() {
        return None;
    }
    Some(
        canvas(
            |_, _, _| (),
            move |bounds, _, window, _| {
                if !bounds.intersects(&window.content_mask().bounds) {
                    return;
                }
                // Existing connection updates drive both samples and the chart timeline.
                let now = Instant::now();
                let visible = chart_window(&points, now);
                let segments = chart_segments(visible, points.len() == 1);
                let values = segments.clone().flatten().map(|&(_, value)| value);
                let Some(scale) = ChartScale::for_values(metric, values) else { return };
                let inset = px(2.);
                let color = rgb(ui.colors.muted_foreground);
                let position = |(at, value): (Instant, u64)| {
                    let x = chart_x(at, now);
                    let y = scale.y(value);
                    bounds.origin
                        + point(
                            (bounds.size.width - inset) * x,
                            inset + (bounds.size.height - inset * 2.) * y,
                        )
                };
                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                    for segment in segments {
                        let first = position(segment[0]);
                        if segment.len() == 1 {
                            let diameter = px(CHART_STROKE.line_width);
                            let dot = Bounds::centered_at(first, size(diameter, diameter));
                            window.paint_quad(fill(dot, color).corner_radii(diameter / 2.));
                            continue;
                        }
                        let mut line =
                            PathBuilder::default().with_style(PathStyle::Stroke(CHART_STROKE));
                        line.move_to(first);
                        for &sample in &segment[1..] {
                            line.line_to(position(sample));
                        }
                        if let Ok(path) = line.build() {
                            window.paint_path(path, color);
                        }
                    }
                });
            },
        )
        .size_full(),
    )
}

#[cfg(test)]
mod tests {
    use super::{ChartScale, ConnectionHistory, Metric, WINDOW, chart_segments, chart_window, chart_x, sample};
    use paxri_core::connection::{ConnectionTraffic, PathKind, PeerConnection};
    use std::{
        collections::VecDeque,
        time::{Duration, Instant},
    };

    #[test]
    fn steady_latency_is_centered_and_jitter_stays_in_proportion() {
        for readings in [&[50][..], &[50, 50], &[49, 50, 51], &[299, 300, 301]] {
            let scale = ChartScale::for_values(Metric::Latency, readings.iter().copied()).unwrap();
            let midpoint = (readings[0] + readings[readings.len() - 1]) / 2;
            assert_eq!(scale.y(midpoint), 0.5);
            let height = scale.y(readings[0]) - scale.y(readings[readings.len() - 1]);
            assert!((0.0..=0.21).contains(&height));
            if readings[0] < midpoint {
                assert!(height > 0.);
            }
        }
        let spike = ChartScale::for_values(Metric::Latency, [50, 50, 150].into_iter()).unwrap();
        assert!(0. < spike.y(150) && spike.y(150) < 0.2);
        assert!(0.8 < spike.y(50) && spike.y(50) < 1.);
    }

    #[test]
    fn submillisecond_latency_and_idle_traffic_have_a_zero_baseline() {
        let lan = ChartScale::for_values(Metric::Latency, [0, 1, 2].into_iter()).unwrap();
        assert_eq!(lan.y(0), 1.);
        assert!(lan.y(2) < lan.y(1) && lan.y(1) < lan.y(0));
        for metric in [Metric::Upload, Metric::Download] {
            let rates = ChartScale::for_values(metric, [128, 256, 512].into_iter()).unwrap();
            assert_eq!((rates.y(0), rates.y(256), rates.y(512)), (1., 0.5, 0.));
            assert_eq!(ChartScale::for_values(metric, [0].into_iter()).unwrap().y(0), 1.);
        }
        assert!(ChartScale::for_values(Metric::Latency, std::iter::empty()).is_none());
    }

    #[test]
    fn chart_breaks_only_across_gaps_longer_than_five_seconds() {
        let start = Instant::now();
        let points = [0, 5_000, 10_001, 16_001, 17_001, 23_000]
            .map(|ms| (start + Duration::from_millis(ms), 42));
        assert_eq!(chart_segments(&points[..0], false).count(), 0);
        assert_eq!(chart_segments(&points[..1], true).collect::<Vec<_>>(), [&points[..1]]);
        assert_eq!(chart_segments(&points[..2], false).collect::<Vec<_>>(), [&points[..2]]);
        let segments: Vec<_> = chart_segments(&points, false).collect();
        assert_eq!(segments, [&points[..2], &points[3..5]]);
    }

    #[test]
    fn chart_scrolls_the_whole_segment_across_the_left_clip_edge() {
        let start = Instant::now();
        let next = start + Duration::from_secs(1);
        let last = next + Duration::from_secs(5);
        let points = [(start, 12), (next, 9), (last, 15)];
        let between = start + Duration::from_millis(500);
        assert_eq!(chart_x(start, start), 1.);
        assert!(chart_x(start, next) < chart_x(start, between) && chart_x(start, between) < 1.);
        assert_eq!(chart_x(next, next), 1.);
        let initial_width = chart_x(next, start + WINDOW);
        for elapsed_ms in [250, 500, 999] {
            let now = start + WINDOW + Duration::from_millis(elapsed_ms);
            assert_eq!(chart_window(&points, now), &points);
            let left = chart_x(start, now);
            let right = chart_x(next, now);
            assert!(left < 0. && right > 0.);
            assert!((right - left - initial_width).abs() < 1e-6);
            let fraction_at_edge = -left / (right - left);
            assert!((fraction_at_edge - elapsed_ms as f32 / 1000.).abs() < 1e-6);
        }
        assert_eq!(chart_window(&points, next + WINDOW), &points[1..]);
        assert_eq!(chart_x(next, next + WINDOW), 0.);
        assert_eq!(chart_window(&points, last + WINDOW - Duration::from_millis(1)), &points[1..]);

        let tail = chart_window(&points, last + WINDOW);
        assert_eq!(chart_segments(tail, false).count(), 0);
        assert!(chart_window(&points, last + WINDOW + Duration::from_millis(1)).is_empty());

        let after_gap = [(start, 12), (last, 15)];
        assert_eq!(chart_window(&after_gap, between + WINDOW), &after_gap[1..]);
    }

    fn connection(id: Option<u64>) -> PeerConnection {
        PeerConnection {
            path_candidates: Vec::new(),
            protocol: "test".into(),
            connection_id: id,
            streams: Default::default(),
            path: PathKind::Direct,
            address: None,
            rtt_ms: Some(4),
            traffic: Some(ConnectionTraffic {
                connected_at_ms: 1,
                sent_bytes: 100,
                received_bytes: 200,
            }),
        }
    }

    #[test]
    fn switching_routes_and_relay_nodes_keeps_the_same_samples() {
        for id in [Some(7), None] {
            let start = Instant::now();
            let mut history = ConnectionHistory::default();
            let mut conn = connection(id);
            history.record_at([("peer", std::slice::from_ref(&conn))], start);
            for (i, (kind, address, rtt)) in [
                (PathKind::Selecting, None, None),
                (PathKind::Turn, Some("192.0.2.1:54321"), Some(52)),
                (PathKind::Relay, Some("https://relay-a.example"), Some(80)),
                (PathKind::Relay, Some("https://relay-b.example"), Some(60)),
            ].into_iter().enumerate() {
                conn.path = kind;
                conn.address = address.map(str::to_owned);
                conn.rtt_ms = rtt;
                let traffic = conn.traffic.as_mut().unwrap();
                traffic.sent_bytes += 512;
                traffic.received_bytes += 128;
                let now = start + Duration::from_secs(i as u64 + 1);
                history.record_at([("peer", std::slice::from_ref(&conn))], now);
                let samples = history.samples("peer", &conn).unwrap();
                assert_eq!(samples.len(), i + 2);
                assert_eq!(samples.front().unwrap().latency, Some(4));
                let last = samples.back().unwrap();
                assert_eq!((last.upload, last.download, last.latency), (Some(512), Some(128), rtt));
            }
        }
    }

    #[test]
    fn missing_snapshots_parallel_connections_and_reused_ids_keep_separate_baselines() {
        let start = Instant::now();
        let mut history = ConnectionHistory::default();
        let mut primary = connection(Some(7));
        let bulk = connection(Some(8));
        let both = [primary.clone(), bulk.clone()];
        history.record_at([("peer", both.as_slice()), ("other", std::slice::from_ref(&primary))], start);
        history.record_at([], start + Duration::from_secs(1));
        primary.traffic.as_mut().unwrap().sent_bytes += 600;
        history.record_at([("peer", std::slice::from_ref(&primary))], start + Duration::from_secs(2));
        let samples = history.samples("peer", &primary).unwrap();
        assert_eq!((samples.len(), samples[1].upload), (2, Some(300)));
        assert_eq!(history.samples("peer", &bulk).unwrap().len(), 1);
        assert_eq!(history.samples("other", &primary).unwrap().len(), 1);

        let traffic = primary.traffic.take().unwrap();
        history.record_at([("peer", std::slice::from_ref(&primary))], start + Duration::from_secs(3));
        assert_eq!(history.samples("peer", &primary).unwrap().len(), 3);
        primary.traffic = Some(ConnectionTraffic { connected_at_ms: 2, ..traffic });
        history.record_at([("peer", std::slice::from_ref(&primary))], start + Duration::from_secs(4));
        let samples = history.samples("peer", &primary).unwrap();
        assert_eq!((samples.len(), samples[0].upload), (1, None));

        history.record_at([("peer", std::slice::from_ref(&primary))], start + Duration::from_secs(12));
        assert_eq!(history.samples("peer", &primary).unwrap()[1].download, None);
        history.record_at([], start + WINDOW + Duration::from_secs(13));
        assert!(history.connections.is_empty());
    }

    #[test]
    fn rates_use_elapsed_time_and_expire_with_the_history() {
        let mut path = connection(None);
        let start = Instant::now();
        let mut samples = VecDeque::new();
        sample(&mut samples, start, &path);
        assert_eq!(samples[0].upload, None);
        let totals = path.traffic.as_mut().unwrap();
        totals.sent_bytes += 3072;
        totals.received_bytes += 1536;
        sample(&mut samples, start + Duration::from_millis(150), &path);
        sample(&mut samples, start + Duration::from_secs(1), &path);
        assert_eq!(samples.len(), 2);
        assert_eq!(
            (samples[1].upload, samples[1].download),
            (Some(3072), Some(1536))
        );
        sample(&mut samples, start + Duration::from_millis(1990), &path);
        assert_eq!(samples[2].upload, Some(0));
        sample(&mut samples, start + Duration::from_secs(70), &path);
        assert_eq!(samples.len(), 1);
        assert_eq!(samples[0].download, None);
    }
}

pub fn presence_detail(state: &str, now: i64, changed: Option<i64>) -> String {
    let Some(changed) = changed else {
        return state.to_owned();
    };
    let minutes = now.saturating_sub(changed).max(0) / 60_000;
    let age: String = match minutes {
        0 => "just now".into(),
        1..60 => format!("{minutes}m ago"),
        60..1440 => format!("{}h ago", minutes / 60),
        _ => format!("{}d ago", minutes / 1440),
    };
    format!("{state} · {age}")
}

pub(crate) fn latency_label(rtt_ms: Option<u64>) -> String {
    match rtt_ms {
        None => "—".into(),
        Some(0) => "<1 ms".into(),
        Some(ms) => format!("{ms} ms"),
    }
}

pub fn reconnect_toast(name: &str, connections: &[PeerConnection]) -> String {
    let Some(path) = connections.first() else {
        return format!("Reconnected to {name}.");
    };
    if matches!(path.path, PathKind::Selecting) {
        return format!("Reconnected to {name}.");
    }
    match path.rtt_ms {
        Some(0) => format!("Reconnected to {name} ({}, <1 ms).", path.path.label()),
        Some(ms) => format!("Reconnected to {name} ({}, {ms} ms).", path.path.label()),
        None => format!("Reconnected to {name} ({}).", path.path.label()),
    }
}

#[cfg(test)]
mod reconnect_tests {
    use super::reconnect_toast;
    use paxri_core::connection::{PathKind, PeerConnection};

    #[test]
    fn reconnect_toast_formats_path_and_latency() {
        let mut conn = PeerConnection {
            path_candidates: Vec::new(),
            protocol: "Shared connection".into(),
            connection_id: None,
            path: PathKind::Direct,
            address: Some("192.168.1.2:4433".into()),
            rtt_ms: Some(0),
            traffic: None,
            streams: Default::default(),
        };
        assert_eq!(
            reconnect_toast("YZZPC", std::slice::from_ref(&conn)),
            "Reconnected to YZZPC (Direct, <1 ms)."
        );
        conn.path = PathKind::Relay;
        conn.rtt_ms = Some(42);
        assert_eq!(
            reconnect_toast("Lab", std::slice::from_ref(&conn)),
            "Reconnected to Lab (Relay, 42 ms)."
        );
        conn.path = PathKind::Selecting;
        assert_eq!(
            reconnect_toast("Lab", std::slice::from_ref(&conn)),
            "Reconnected to Lab."
        );
        assert_eq!(reconnect_toast("Lab", &[]), "Reconnected to Lab.");
    }
}
