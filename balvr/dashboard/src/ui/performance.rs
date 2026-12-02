//! Live stream statistics: latency, framerate and bitrate graphs plus a summary of the stream.
//! While streaming this page re-renders for every statistics sample, so the graphs are painted
//! straight from the live history without building per-sample elements or strings.

use super::{
    models::{GRAPH_HISTORY_LEN, LiveModel, Models},
    widgets::{caption, card, page, section_title, stat},
};
use balvr_events::{GraphStatistics, StatisticsSummary};
use gpui_kit::{
    Bounds, ContentMask, Context, Div, Edges, Entity, FontWeight, Hsla, InteractiveElement,
    IntoElement, MouseMoveEvent, ParentElement, PathBuilder, Pixels, Point, Render,
    StatefulInteractiveElement, Styled, Subscription, Window, anchored, canvas,
    component::{ActiveTheme, Icon, Sizable, Theme, h_flex, v_flex},
    deferred, div, fill, point,
    prelude::FluentBuilder,
    px,
};
use std::{
    cell::Cell,
    collections::VecDeque,
    rc::Rc,
    time::{Duration, Instant},
};

const GRAPH_HEIGHT: f32 = 200.0;
const UPPER_QUANTILE: f64 = 0.90;
const LINE_WIDTH: f32 = 1.5;
/// Cap graph redraws to ~15 Hz rather than re-painting 20k primitives at the 90–120 Hz VR rate.
const MIN_REFRESH_INTERVAL: Duration = Duration::from_millis(66);

#[derive(Clone, Copy, PartialEq, Eq)]
enum Graph {
    Latency,
    Framerate,
    Bitrate,
}

impl Graph {
    fn id(self) -> &'static str {
        match self {
            Graph::Latency => "latency-graph",
            Graph::Framerate => "framerate-graph",
            Graph::Bitrate => "bitrate-graph",
        }
    }

    fn unit(self) -> &'static str {
        match self {
            Graph::Latency => "ms",
            Graph::Framerate => "fps",
            Graph::Bitrate => "Mbps",
        }
    }
}

/// Graph colors, resolved from the theme once per render.
#[derive(Clone, Copy)]
struct Palette {
    outside_balvr: Hsla,
    render: Hsla,
    transcode: Hsla,
    network: Hsla,
    buffering: Hsla,
    server_fps: Hsla,
    client_fps: Hsla,
    calculated: Hsla,
    manual: Hsla,
    requested: Hsla,
    throughput: Hsla,
    bitrate: Hsla,
    grid: Hsla,
    crosshair: Hsla,
}

impl Palette {
    fn new(theme: &Theme) -> Self {
        Self {
            outside_balvr: theme.muted_foreground.opacity(0.35),
            render: theme.red,
            transcode: theme.green,
            network: theme.blue,
            buffering: theme.yellow,
            server_fps: theme.cyan,
            client_fps: theme.yellow,
            calculated: theme.muted_foreground,
            manual: theme.red,
            requested: theme.magenta,
            throughput: theme.yellow,
            bitrate: theme.foreground,
            grid: theme.chart_grid,
            crosshair: theme.foreground.opacity(0.45),
        }
    }
}

struct LatencyStage {
    label: &'static str,
    seconds: fn(&GraphStatistics) -> f32,
    color: fn(&Palette) -> Hsla,
}

/// Pipeline stages, stacked from the bottom of the latency graph upwards.
const LATENCY_STAGES: [LatencyStage; 8] = [
    LatencyStage {
        label: "Game render (not BALVR latency)",
        seconds: |s| s.game_time_s,
        color: |p| p.outside_balvr,
    },
    LatencyStage {
        label: "Streamer compositor",
        seconds: |s| s.server_compositor_s,
        color: |p| p.render,
    },
    LatencyStage {
        label: "Encode",
        seconds: |s| s.encoder_s,
        color: |p| p.transcode,
    },
    LatencyStage {
        label: "Network",
        seconds: |s| s.network_s,
        color: |p| p.network,
    },
    LatencyStage {
        label: "Decode",
        seconds: |s| s.decoder_s,
        color: |p| p.transcode,
    },
    LatencyStage {
        label: "Frame buffering",
        seconds: |s| s.decoder_queue_s,
        color: |p| p.buffering,
    },
    LatencyStage {
        label: "Client app compositor",
        seconds: |s| s.client_compositor_s,
        color: |p| p.render,
    },
    LatencyStage {
        label: "Client system (not BALVR latency)",
        seconds: |s| s.vsync_queue_s,
        color: |p| p.outside_balvr,
    },
];

struct BitrateSeries {
    label: &'static str,
    bps: fn(&GraphStatistics) -> Option<f32>,
    color: fn(&Palette) -> Hsla,
    /// Listed in the hover details only while it is below the measured throughput
    only_when_limiting: bool,
}

/// Bitrate lines in paint order, the recorded bitrate on top.
const BITRATE_SERIES: [BitrateSeries; 10] = [
    BitrateSeries {
        label: "Initial calculated throughput",
        bps: |s| s.bitrate_directives.scaled_calculated_throughput_bps,
        color: |p| p.calculated,
        only_when_limiting: false,
    },
    BitrateSeries {
        label: "Encoder latency limiter",
        bps: |s| s.bitrate_directives.encoder_latency_limiter_bps,
        color: |p| p.transcode,
        only_when_limiting: false,
    },
    BitrateSeries {
        label: "Network latency limiter",
        bps: |s| s.bitrate_directives.network_latency_limiter_bps,
        color: |p| p.network,
        only_when_limiting: false,
    },
    BitrateSeries {
        label: "Decoder latency limiter",
        bps: |s| s.bitrate_directives.decoder_latency_limiter_bps,
        color: |p| p.transcode,
        only_when_limiting: true,
    },
    BitrateSeries {
        label: "Manual max throughput",
        bps: |s| s.bitrate_directives.manual_max_throughput_bps,
        color: |p| p.manual,
        only_when_limiting: false,
    },
    BitrateSeries {
        label: "Manual min throughput",
        bps: |s| s.bitrate_directives.manual_min_throughput_bps,
        color: |p| p.manual,
        only_when_limiting: false,
    },
    BitrateSeries {
        label: "Requested bitrate",
        bps: |s| Some(s.bitrate_directives.requested_bitrate_bps),
        color: |p| p.requested,
        only_when_limiting: false,
    },
    BitrateSeries {
        label: "Foveal inset bitrate",
        bps: |s| s.bitrate_directives.foveal_inset_bps,
        color: |p| p.server_fps,
        only_when_limiting: false,
    },
    BitrateSeries {
        label: "Recorded throughput",
        bps: |s| Some(s.throughput_bps),
        color: |p| p.throughput,
        only_when_limiting: false,
    },
    BitrateSeries {
        label: "Recorded bitrate",
        bps: |s| Some(s.bitrate_bps),
        color: |p| p.bitrate,
        only_when_limiting: false,
    },
];

/// Maps samples and values to screen positions inside a graph. Samples are right-aligned so the
/// newest one is always at the right edge, whatever the history length.
#[derive(Clone, Copy)]
struct Plot {
    left: f32,
    top: f32,
    bottom: f32,
    slot_width: f32,
    first_slot: usize,
    min: f32,
    max: f32,
}

impl Plot {
    fn new(bounds: Bounds<Pixels>, samples: usize, (min, max): (f32, f32)) -> Self {
        Self {
            left: bounds.origin.x.as_f32(),
            top: bounds.origin.y.as_f32(),
            bottom: (bounds.origin.y + bounds.size.height).as_f32(),
            slot_width: bounds.size.width.as_f32() / GRAPH_HISTORY_LEN as f32,
            first_slot: GRAPH_HISTORY_LEN - samples.min(GRAPH_HISTORY_LEN),
            min,
            max,
        }
    }

    fn x(&self, sample: usize) -> f32 {
        self.left + (self.first_slot + sample) as f32 * self.slot_width
    }

    fn center_x(&self, sample: usize) -> f32 {
        self.x(sample) + self.slot_width / 2.0
    }

    fn y(&self, value: f32) -> f32 {
        // Bounded so outliers stay within a sane distance of the clipped area
        let t = ((value - self.min) / (self.max - self.min)).clamp(-1.0, 2.0);
        self.bottom - t * (self.bottom - self.top)
    }
}

enum RefreshState {
    Unrendered,
    Rendered { last_refresh: Instant },
    PendingRedraw,
}

pub struct PerformancePage {
    live: Entity<LiveModel>,
    /// Graph under the mouse and the mouse position, in window coordinates
    hover: Option<(Graph, Point<Pixels>)>,
    /// Plot area of each graph as of the last paint, to map the mouse to a sample
    plot_bounds: [Rc<Cell<Bounds<Pixels>>>; 3],
    /// Reused buffer for the quantiles that scale the graphs
    scratch: Vec<f64>,
    /// Throttles 90–120 Hz live updates to ~15 Hz and pauses redraws when off-screen
    refresh: RefreshState,
    _subscription: Subscription,
}

impl PerformancePage {
    pub fn new(models: &Models, _window: &mut Window, cx: &mut Context<Self>) -> Self {
        Self {
            live: models.live.clone(),
            hover: None,
            plot_bounds: Default::default(),
            scratch: Vec::with_capacity(2 * GRAPH_HISTORY_LEN),
            refresh: RefreshState::Unrendered,
            _subscription: cx.observe(&models.live, |this, _, cx| {
                if let RefreshState::Rendered { last_refresh } = this.refresh
                    && last_refresh.elapsed() >= MIN_REFRESH_INTERVAL
                {
                    this.refresh = RefreshState::PendingRedraw;
                    cx.notify();
                }
            }),
        }
    }

    /// Value ranges of the three graphs, scaled on quantiles so spikes don't flatten the rest.
    fn ranges(&mut self, history: &VecDeque<GraphStatistics>) -> [(f32, f32); 3] {
        let scratch = &mut self.scratch;

        scratch.clear();
        scratch.extend(history.iter().map(|s| s.total_pipeline_latency_s as f64));
        let latency_max = quantile(scratch, UPPER_QUANTILE) * 1.2 * 1000.0;

        scratch.clear();
        scratch.extend(history.iter().map(|s| s.client_fps as f64));
        scratch.extend(history.iter().map(|s| s.server_fps as f64));
        let upper = quantile(scratch, UPPER_QUANTILE);
        let lower = quantile(scratch, 1.0 - UPPER_QUANTILE);
        let fps_min = f64::max(0.0, lower - (upper - lower));
        let fps_max = upper + (upper - lower);

        scratch.clear();
        scratch.extend(history.iter().map(|s| s.throughput_bps as f64));
        let bitrate_max = quantile(scratch, UPPER_QUANTILE) * 1.2 / 1e6;

        [
            value_range(0.0, latency_max),
            value_range(fps_min, fps_max),
            value_range(0.0, bitrate_max),
        ]
    }

    /// Sample under the mouse in `graph`, as an index into the history
    fn hovered_sample(&self, graph: Graph, samples: usize) -> Option<usize> {
        let (hovered_graph, position) = self.hover?;
        if hovered_graph != graph {
            return None;
        }
        let bounds = self.plot_bounds[graph as usize].get();
        if bounds.size.width <= px(0.) {
            return None;
        }

        let fraction = (position.x - bounds.origin.x) / bounds.size.width;
        let slot = (fraction * GRAPH_HISTORY_LEN as f32).floor();
        let first_slot = (GRAPH_HISTORY_LEN - samples.min(GRAPH_HISTORY_LEN)) as f32;
        (slot >= first_slot && slot < GRAPH_HISTORY_LEN as f32)
            .then_some((slot - first_slot) as usize)
    }

    /// Plot area with its min/max labels. `paint` draws the series from the live history.
    fn plot(
        &self,
        graph: Graph,
        range: (f32, f32),
        hovered: Option<usize>,
        palette: Palette,
        paint: impl FnOnce(&mut Window, &Plot, &VecDeque<GraphStatistics>) + 'static,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = cx.theme();
        let bounds_cell = self.plot_bounds[graph as usize].clone();
        let live = self.live.clone();

        h_flex()
            .gap_2()
            .h(px(GRAPH_HEIGHT))
            .child(
                v_flex()
                    .flex_none()
                    .w(px(56.))
                    .h_full()
                    .justify_between()
                    .items_end()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(axis_label(range.1, graph.unit()))
                    .child(axis_label(range.0, graph.unit())),
            )
            .child(
                div()
                    .id(graph.id())
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .rounded(theme.radius)
                    .bg(theme.background)
                    .overflow_hidden()
                    .on_mouse_move(cx.listener(move |this, event: &MouseMoveEvent, _, cx| {
                        this.hover = Some((graph, event.position));
                        cx.notify();
                    }))
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        if !*hovered && this.hover.is_some_and(|(g, _)| g == graph) {
                            this.hover = None;
                            cx.notify();
                        }
                    }))
                    .child(
                        canvas(
                            move |bounds, _, _| bounds_cell.set(bounds),
                            move |bounds, (), window, cx| {
                                let history = &live.read(cx).history;
                                let plot = Plot::new(bounds, history.len(), range);

                                window.with_content_mask(Some(ContentMask { bounds }), |window| {
                                    for quarter in 1..4 {
                                        let y = plot.top
                                            + (plot.bottom - plot.top) * quarter as f32 / 4.0;
                                        window.paint_quad(fill(
                                            Bounds::from_corners(
                                                point(bounds.origin.x, px(y)),
                                                point(
                                                    bounds.origin.x + bounds.size.width,
                                                    px(y + 1.0),
                                                ),
                                            ),
                                            palette.grid,
                                        ));
                                    }

                                    paint(window, &plot, history);

                                    if let Some(sample) = hovered {
                                        let x = plot.center_x(sample);
                                        window.paint_quad(fill(
                                            Bounds::from_corners(
                                                point(px(x - 0.5), bounds.origin.y),
                                                point(
                                                    px(x + 0.5),
                                                    bounds.origin.y + bounds.size.height,
                                                ),
                                            ),
                                            palette.crosshair,
                                        ));
                                    }
                                });
                            },
                        )
                        .size_full(),
                    ),
            )
    }

    fn latency_card(
        &self,
        history: &VecDeque<GraphStatistics>,
        range: (f32, f32),
        palette: Palette,
        cx: &Context<Self>,
    ) -> Div {
        let hovered = self.hovered_sample(Graph::Latency, history.len());

        let plot = self.plot(
            Graph::Latency,
            range,
            hovered,
            palette,
            move |window, plot, history| {
                // Bars slightly overlap so fractional widths leave no seams
                let bar_width = plot.slot_width + 0.5;
                for (sample, stats) in history.iter().enumerate() {
                    let x = plot.x(sample);
                    let mut stacked_ms = 0.0;
                    for stage in &LATENCY_STAGES {
                        let ms = (stage.seconds)(stats) * 1000.0;
                        if !(ms > 0.0 && ms.is_finite()) {
                            continue;
                        }
                        let bottom = plot.y(stacked_ms);
                        stacked_ms += ms;
                        let top = plot.y(stacked_ms);
                        window.paint_quad(fill(
                            Bounds::from_corners(
                                point(px(x), px(top)),
                                point(px(x + bar_width), px(bottom)),
                            ),
                            (stage.color)(&palette),
                        ));
                        if top <= plot.top {
                            break;
                        }
                    }
                }
            },
            cx,
        );

        card(cx)
            .child(graph_header(
                "Latency",
                [
                    ("Rendering", palette.render),
                    ("Encode and decode", palette.transcode),
                    ("Network", palette.network),
                    ("Frame buffering", palette.buffering),
                    ("Outside BALVR", palette.outside_balvr),
                ],
                cx,
            ))
            .child(plot)
            .when_some(
                hovered
                    .zip(self.hover)
                    .map(|(sample, (_, position))| (&history[sample], position)),
                |this, (stats, position)| {
                    let balvr_s = stats.server_compositor_s
                        + stats.encoder_s
                        + stats.network_s
                        + stats.decoder_s
                        + stats.decoder_queue_s
                        + stats.client_compositor_s;

                    this.child(hover_details(
                        position,
                        v_flex()
                            .gap_1()
                            .child(
                                detail_row(
                                    None,
                                    "Motion to photon latency",
                                    format_ms(stats.total_pipeline_latency_s),
                                )
                                .font_weight(FontWeight::SEMIBOLD),
                            )
                            .child(detail_row(None, "BALVR latency", format_ms(balvr_s)))
                            .child(div().h(px(1.)).my_1().bg(cx.theme().border))
                            .children(LATENCY_STAGES.iter().rev().map(|stage| {
                                detail_row(
                                    Some((stage.color)(&palette)),
                                    stage.label,
                                    format_ms((stage.seconds)(stats)),
                                )
                            })),
                        cx,
                    ))
                },
            )
    }

    fn framerate_card(
        &self,
        history: &VecDeque<GraphStatistics>,
        range: (f32, f32),
        palette: Palette,
        cx: &Context<Self>,
    ) -> Div {
        let hovered = self.hovered_sample(Graph::Framerate, history.len());

        let plot = self.plot(
            Graph::Framerate,
            range,
            hovered,
            palette,
            move |window, plot, history| {
                paint_line(window, plot, history, palette.server_fps, |s| {
                    Some(s.server_fps)
                });
                paint_line(window, plot, history, palette.client_fps, |s| {
                    Some(s.client_fps)
                });
            },
            cx,
        );

        card(cx)
            .child(graph_header(
                "Framerate",
                [
                    ("Streamer", palette.server_fps),
                    ("Headset", palette.client_fps),
                ],
                cx,
            ))
            .child(plot)
            .when_some(
                hovered
                    .zip(self.hover)
                    .map(|(sample, (_, position))| (&history[sample], position)),
                |this, (stats, position)| {
                    this.child(hover_details(
                        position,
                        v_flex()
                            .gap_1()
                            .child(detail_row(
                                Some(palette.server_fps),
                                "Streamer framerate",
                                format!("{:.2} fps", stats.server_fps),
                            ))
                            .child(detail_row(
                                Some(palette.client_fps),
                                "Headset framerate",
                                format!("{:.2} fps", stats.client_fps),
                            )),
                        cx,
                    ))
                },
            )
    }

    fn bitrate_card(
        &self,
        history: &VecDeque<GraphStatistics>,
        range: (f32, f32),
        palette: Palette,
        cx: &Context<Self>,
    ) -> Div {
        let hovered = self.hovered_sample(Graph::Bitrate, history.len());

        let plot = self.plot(
            Graph::Bitrate,
            range,
            hovered,
            palette,
            move |window, plot, history| {
                for series in &BITRATE_SERIES {
                    paint_line(window, plot, history, (series.color)(&palette), |s| {
                        (series.bps)(s).map(|bps| bps / 1e6)
                    });
                }
            },
            cx,
        );

        card(cx)
            .child(graph_header(
                "Bitrate and throughput",
                [
                    ("Recorded bitrate", palette.bitrate),
                    ("Recorded throughput", palette.throughput),
                    ("Requested bitrate", palette.requested),
                    ("Foveal inset bitrate", palette.server_fps),
                    ("Initial calculated throughput", palette.calculated),
                    ("Encoder/decoder latency limiter", palette.transcode),
                    ("Network latency limiter", palette.network),
                    ("Manual min/max throughput", palette.manual),
                ],
                cx,
            ))
            .child(plot)
            .child(caption(
                "Throughput is the peak bitrate: packet size divided by network latency. Recorded bitrate and throughput include the foveal inset; requested bitrate is the H.264 picture alone.",
                cx,
            ))
            .when_some(
                hovered
                    .zip(self.hover)
                    .map(|(sample, (_, position))| (&history[sample], position)),
                |this, (stats, position)| {
                    this.child(hover_details(
                        position,
                        v_flex()
                            .gap_1()
                            .children(BITRATE_SERIES.iter().filter_map(|series| {
                                let bps = (series.bps)(stats).filter(|bps| {
                                    !series.only_when_limiting || *bps < stats.throughput_bps
                                })?;
                                Some(detail_row(
                                    Some((series.color)(&palette)),
                                    series.label,
                                    format!("{:.2} Mbps", bps / 1e6),
                                ))
                            })),
                        cx,
                    ))
                },
            )
    }
}

impl Render for PerformancePage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.refresh = RefreshState::Rendered {
            last_refresh: Instant::now(),
        };
        let live_entity = self.live.clone();
        let live = live_entity.read(cx);
        let body = page(
            "performance-page",
            "Performance",
            Some("Latency, framerate and bitrate of the stream, live.".into()),
            cx,
        );

        if live.history.is_empty() && live.summary.is_none() {
            return body.child(empty_state(cx));
        }

        let palette = Palette::new(cx.theme());
        let [latency_range, fps_range, bitrate_range] = self.ranges(&live.history);

        body.child(overview(live.summary.as_ref(), cx))
            .when(!live.history.is_empty(), |this| {
                this.child(self.latency_card(&live.history, latency_range, palette, cx))
                    .child(self.framerate_card(&live.history, fps_range, palette, cx))
                    .child(self.bitrate_card(&live.history, bitrate_range, palette, cx))
            })
    }
}

/// Usable graph range: degenerate or invalid ranges are widened so lines stay visible.
fn value_range(min: f64, max: f64) -> (f32, f32) {
    if !(min.is_finite() && max.is_finite()) {
        return (0.0, 1.0);
    }
    let (min, max) = (min as f32, max as f32);
    if max - min < 1e-3 {
        let min = (min - 1.0).max(0.0);
        (min, min + 2.0)
    } else {
        (min, max)
    }
}

/// Strokes one series, leaving gaps where it has no value.
fn paint_line(
    window: &mut Window,
    plot: &Plot,
    history: &VecDeque<GraphStatistics>,
    color: Hsla,
    value: impl Fn(&GraphStatistics) -> Option<f32>,
) {
    let mut builder = PathBuilder::stroke(px(LINE_WIDTH));
    let mut pen_down = false;
    let mut has_segment = false;

    for (sample, stats) in history.iter().enumerate() {
        match value(stats).filter(|v| v.is_finite()) {
            Some(v) => {
                let position = point(px(plot.center_x(sample)), px(plot.y(v)));
                if pen_down {
                    builder.line_to(position);
                    has_segment = true;
                } else {
                    builder.move_to(position);
                    pen_down = true;
                }
            }
            None => pen_down = false,
        }
    }

    if has_segment && let Ok(path) = builder.build() {
        window.paint_path(path, color);
    }
}

fn axis_label(value: f32, unit: &'static str) -> String {
    if value.abs() >= 10.0 {
        format!("{value:.0} {unit}")
    } else {
        format!("{value:.1} {unit}")
    }
}

fn format_ms(seconds: f32) -> String {
    format!("{:.2} ms", seconds * 1000.0)
}

fn swatch(color: Hsla) -> Div {
    div().flex_none().size(px(8.)).rounded_sm().bg(color)
}

fn graph_header<const N: usize>(
    title: &'static str,
    legend: [(&'static str, Hsla); N],
    cx: &Context<PerformancePage>,
) -> Div {
    v_flex().gap_2().child(section_title(title)).child(
        h_flex()
            .flex_wrap()
            .gap_x_4()
            .gap_y_1()
            .text_xs()
            .text_color(cx.theme().muted_foreground)
            .children(legend.into_iter().map(|(label, color)| {
                h_flex()
                    .gap_1p5()
                    .items_center()
                    .child(swatch(color))
                    .child(label)
            })),
    )
}

fn detail_row(color: Option<Hsla>, label: &'static str, value: String) -> Div {
    h_flex()
        .gap_6()
        .justify_between()
        .child(
            h_flex()
                .gap_2()
                .items_center()
                .when_some(color, |this, color| this.child(swatch(color)))
                .child(label),
        )
        .child(value)
}

/// Floating panel next to the mouse with the hovered sample's values.
fn hover_details(
    position: Point<Pixels>,
    content: impl IntoElement,
    cx: &Context<PerformancePage>,
) -> impl IntoElement {
    let theme = cx.theme();

    deferred(
        anchored()
            .position(position)
            .offset(point(px(16.), px(16.)))
            .snap_to_window_with_margin(Edges::all(px(8.)))
            .child(
                div()
                    .min_w(px(260.))
                    .p_3()
                    .rounded(theme.radius)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.popover)
                    .text_color(theme.popover_foreground)
                    .text_xs()
                    .shadow_lg()
                    .child(content),
            ),
    )
    .with_priority(1)
}

fn overview(summary: Option<&StatisticsSummary>, cx: &Context<PerformancePage>) -> Div {
    let card = card(cx).child(section_title("Stream"));

    let Some(summary) = summary else {
        return card.child(caption(
            "Not streaming. The graphs below show the most recent session.",
            cx,
        ));
    };

    let tile = |label: &'static str, value: String, unit: &'static str| {
        div().w(px(160.)).child(stat(label, value, unit, cx))
    };

    card.child(
        h_flex()
            .flex_wrap()
            .gap_x_6()
            .gap_y_5()
            .child(tile(
                "Total latency",
                format!("{:.0}", summary.total_latency_ms),
                "ms",
            ))
            .child(tile(
                "Network latency",
                format!("{:.2}", summary.network_latency_ms),
                "ms",
            ))
            .child(tile(
                "Encode latency",
                format!("{:.2}", summary.encode_latency_ms),
                "ms",
            ))
            .child(tile(
                "Decode latency",
                format!("{:.2}", summary.decode_latency_ms),
                "ms",
            ))
            .child(tile(
                "Headset framerate",
                summary.client_fps.to_string(),
                "fps",
            ))
            .child(tile(
                "Streamer framerate",
                summary.server_fps.to_string(),
                "fps",
            ))
            .child(tile(
                "Bitrate",
                format!("{:.1}", summary.video_mbits_per_sec),
                "Mbps",
            ))
            .child(tile(
                "Data sent",
                summary.video_mbytes_total.to_string(),
                "MB",
            ))
            .child(tile(
                "Video packets",
                summary.video_packets_total.to_string(),
                "total",
            ))
            .child(tile(
                "Packet rate",
                summary.video_packets_per_sec.to_string(),
                "per s",
            )),
    )
}

fn empty_state(cx: &Context<PerformancePage>) -> Div {
    let theme = cx.theme();

    card(cx).items_center().py_12().gap_2().child(
        Icon::new(gpui_kit::assets::IconName::Activity)
            .large()
            .text_color(theme.muted_foreground),
    )
    .child(
        div()
            .text_base()
            .font_weight(FontWeight::SEMIBOLD)
            .child("No statistics yet"),
    )
    .child(caption(
        "Start SteamVR and connect your headset. Latency, framerate and bitrate appear here while streaming.",
        cx,
    ))
}

/// `statrs` order-statistic quantile: `h = (n + 1/3)τ + 1/3`, then linear interpolation.
/// Uses O(n) selection instead of O(n log n) full sorting.
fn quantile(values: &mut [f64], tau: f64) -> f64 {
    if !(0.0..=1.0).contains(&tau) || values.is_empty() {
        return f64::NAN;
    }
    let len = values.len();
    let h = (len as f64 + 1.0 / 3.0) * tau + 1.0 / 3.0;
    let index = h as i64;
    if index <= 0 || tau == 0.0 {
        return values.iter().copied().min_by(f64::total_cmp).unwrap();
    }
    if index >= len as i64 || tau == 1.0 {
        return values.iter().copied().max_by(f64::total_cmp).unwrap();
    }
    let (_, lower, right) = values.select_nth_unstable_by(index as usize - 1, f64::total_cmp);
    let upper = right.iter().copied().min_by(f64::total_cmp).unwrap();
    *lower + (h - index as f64) * (upper - *lower)
}

#[cfg(test)]
mod tests {
    use super::quantile;

    #[test]
    fn quantile_matches_the_old_statrs_estimator() {
        let mut values = [1.0, 2.0, 3.0, 4.0];
        assert_eq!(quantile(&mut values, 0.5), 2.5);
        assert_eq!(quantile(&mut values, 0.9), 4.0);
        let mut empty: [f64; 0] = [];
        assert!(quantile(&mut empty, 0.9).is_nan());
    }
}
