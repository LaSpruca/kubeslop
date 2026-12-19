use std::{cell::Cell, rc::Rc, time::Duration};

use futures::StreamExt as _;
use gpui::{
    Animation, AnimationExt as _, AnyElement, Bounds, Context, Div, Hsla, IntoElement,
    MouseMoveEvent, ParentElement, PathBuilder, Pixels, Render, Styled, Task, Window, canvas, div,
    ease_out_quint, fill, point, prelude::*, pulsating_between, px, relative, size,
};
use services_api::{Allotted, Event, MetricsSnapshot, ObjectRef, Sample, Topic};

use crate::{
    components::{popover, spinner},
    stores::AppState,
    theme,
    time::{duration, format, now},
};

const RANGES: [(&str, i64); 5] = [
    ("15 minutes", 900),
    ("1 hour", 3600),
    ("6 hours", 21_600),
    ("1 day", 86_400),
    ("7 days", 604_800),
];
/// As far back as the backend records by itself. Further back needs Prometheus.
const RECORDED: i64 = 21_600;
const PLOT_HEIGHT: f32 = 130.;
const AXIS_WIDTH: f32 = 58.;
/// How see-through the charts are while another range is read.
const DIMMED: f32 = 0.45;

#[derive(Clone, Copy, PartialEq)]
pub enum Metric {
    Cpu,
    Memory,
}

/// CPU and memory over time against what was requested and allowed. Pointing at one chart marks
/// the same moment on both.
pub struct UsageCharts {
    object: ObjectRef,
    metrics: Option<MetricsSnapshot>,
    /// The range picked, which may still be being read.
    range: i64,
    /// The range `metrics` covers, which the charts are drawn across until the picked one comes.
    shown_range: i64,
    /// Counts the times usage has come in after being read afresh, to fade each in.
    loaded: usize,
    hover: Option<(Metric, f32)>,
    plots: [Rc<Cell<Bounds<Pixels>>>; 2],
    _task: Task<()>,
}

impl UsageCharts {
    pub fn new(object: ObjectRef, cx: &mut Context<Self>) -> Self {
        let range = 3600;
        Self {
            _task: Self::subscribe(object.clone(), range, cx),
            object,
            metrics: None,
            range,
            shown_range: range,
            loaded: 0,
            hover: None,
            plots: Default::default(),
        }
    }

    fn subscribe(object: ObjectRef, range: i64, cx: &mut Context<Self>) -> Task<()> {
        let state = AppState::get(cx);
        let prometheus = state
            .settings
            .read(cx)
            .get()
            .contexts
            .iter()
            .find(|context| context.id == object.context)
            .and_then(|context| context.prometheus.clone());
        let mut events = state.services.subscribe(Topic::Metrics {
            object,
            range,
            prometheus,
        });
        cx.spawn(async move |this, cx| {
            while let Some(event) = events.next().await {
                let updated = this.update(cx, |this, cx| {
                    match event {
                        Event::Metrics(metrics) => {
                            if this.loading() {
                                this.loaded += 1;
                            }
                            // Recorded usage goes back only so far.
                            if metrics.source.is_none() {
                                this.range = this.range.min(RECORDED);
                            }
                            this.shown_range = this.range;
                            this.metrics = Some(metrics)
                        }
                        // Keep what was recorded; only say why when there is nothing to show.
                        Event::Failed(error) if this.metrics.is_none() => {
                            this.metrics = Some(MetricsSnapshot {
                                unavailable: Some(error.message),
                                ..MetricsSnapshot::default()
                            })
                        }
                        // Back to the range there is usage for, rather than waiting for ever.
                        Event::Failed(_) if this.loading() => this.range = this.shown_range,
                        _ => return,
                    }
                    cx.notify();
                });
                if updated.is_err() {
                    break;
                }
            }
        })
    }

    pub fn show_range(&mut self, range: i64, cx: &mut Context<Self>) {
        self.range = range;
        // Prometheus or Cloud Monitoring is asked for each range; what was recorded is all here
        // already.
        if self
            .metrics
            .as_ref()
            .is_some_and(|metrics| metrics.source.is_some())
        {
            self._task = Self::subscribe(self.object.clone(), range, cx);
        } else {
            self.shown_range = range;
        }
        cx.notify();
    }

    /// Whether usage is still to come, for the first time or for another range.
    pub fn loading(&self) -> bool {
        self.metrics.is_none() || self.shown_range != self.range
    }

    /// The range shown, and what it is drawn from.
    #[cfg(test)]
    pub fn shown(&self) -> (i64, Option<&MetricsSnapshot>) {
        (self.range, self.metrics.as_ref())
    }

    fn render_chart(
        &self,
        metric: Metric,
        metrics: &MetricsSnapshot,
        cx: &mut Context<Self>,
    ) -> Div {
        let end = now();
        let start = end - self.shown_range;
        type Of = fn(&Allotted) -> Option<f64>;
        let (title, request_of, limit_of): (_, Of, Of) = match metric {
            Metric::Cpu => ("CPU", |it| it.cpu_request, |it| it.cpu_limit),
            Metric::Memory => ("Memory", |it| it.memory_request, |it| it.memory_limit),
        };
        let value = move |sample: &Sample| match metric {
            Metric::Cpu => sample.cpu,
            Metric::Memory => sample.memory,
        };
        let samples: Vec<Sample> = metrics
            .samples
            .iter()
            .filter(|sample| sample.time >= start)
            .copied()
            .collect();
        // What was allotted at each sample, where the source knows; otherwise what is allotted now,
        // across the whole chart.
        let history = samples.iter().any(|sample| sample.allotted.is_some());
        let allotted_lines = [
            (request_of, theme::chart_requested()),
            (limit_of, theme::chart_limit()),
        ]
        .map(|(of, color)| {
            let points: Vec<(i64, Option<f64>)> = match history {
                true => samples
                    .iter()
                    .map(|sample| (sample.time, sample.allotted.as_ref().and_then(of)))
                    .collect(),
                false => {
                    let now = of(&metrics.allotted());
                    vec![(start, now), (end, now)]
                }
            };
            (points, color)
        });
        let highest = samples
            .iter()
            .map(value)
            .chain(
                allotted_lines
                    .iter()
                    .flat_map(|(points, _)| points.iter().filter_map(|(_, amount)| *amount)),
            )
            .fold(0., f64::max);
        let top = nice_ceiling(highest * 1.05, metric);

        let pointed = self.hover.and_then(|(_, fraction)| {
            let time = start as f64 + fraction as f64 * self.shown_range as f64;
            samples
                .iter()
                .min_by(|a, b| {
                    (a.time as f64 - time)
                        .abs()
                        .total_cmp(&(b.time as f64 - time).abs())
                })
                .copied()
        });
        let shown = pointed.or(samples.last().copied());
        let allotted = match history {
            true => shown.and_then(|sample| sample.allotted).unwrap_or_default(),
            false => metrics.allotted(),
        };
        let (request, limit) = (request_of(&allotted), limit_of(&allotted));
        let x = |time: i64| ((time - start) as f64 / self.shown_range as f64) as f32;

        let legend = |color: Hsla, label: &'static str, amount: Option<f64>| {
            let text = amount.map_or("not set".into(), |amount| amount_text(amount, metric));
            div()
                .flex()
                .items_center()
                .gap_1p5()
                .child(div().w(px(10.)).h(px(3.)).rounded_sm().bg(color))
                .child(label)
                .child(
                    div()
                        .debug_selector({
                            let text = text.clone();
                            move || format!("{title} {label} {text}")
                        })
                        .font_family(theme::MONO)
                        .text_color(theme::text())
                        .child(text),
                )
        };

        let plot = {
            let (bounds, samples) = (self.plots[metric as usize].clone(), samples.clone());
            let range = self.shown_range;
            let marker = pointed.map(|sample| (x(sample.time), (value(&sample) / top) as f32));
            canvas(
                move |area, _, _| bounds.set(area),
                move |area, _, window, _| {
                    let at = |x: f32, y: f32| {
                        point(
                            area.left() + area.size.width * x,
                            area.bottom() - area.size.height * y,
                        )
                    };
                    for step in 0..=2 {
                        let y = at(0., step as f32 / 2.).y;
                        let line =
                            Bounds::new(point(area.left(), y), size(area.size.width, px(1.)));
                        window.paint_quad(fill(line, theme::border()));
                    }
                    // A gap in the recording is a gap in the line, not a guess across it.
                    let longest_gap = (range / 20).max(90);
                    let x = |time: i64| ((time - (end - range)) as f64 / range as f64) as f32;
                    // Level until the next sample, then straight up or down to it: a limit
                    // changes at once, not gradually.
                    for (points, color) in &allotted_lines {
                        let runs = points.chunk_by(|a, b| {
                            a.1.is_some() && b.1.is_some() && (!history || b.0 - a.0 <= longest_gap)
                        });
                        for run in runs {
                            let run: Vec<_> = run
                                .iter()
                                .filter_map(|(time, amount)| {
                                    Some(at(x(*time), ((*amount)? / top) as f32))
                                })
                                .collect();
                            let Some(first) = run.first() else {
                                continue;
                            };
                            if run.len() == 1 {
                                let tick = Bounds::new(
                                    *first - point(px(1.), px(1.)),
                                    size(px(3.), px(2.)),
                                );
                                window.paint_quad(fill(tick, *color));
                                continue;
                            }
                            let mut line = PathBuilder::stroke(px(2.));
                            line.move_to(*first);
                            for pair in run.windows(2) {
                                let (from, to) = (pair[0], pair[1]);
                                line.line_to(point(to.x, from.y));
                                if to.y != from.y {
                                    line.line_to(to);
                                }
                            }
                            if let Ok(path) = line.build() {
                                window.paint_path(path, *color);
                            }
                        }
                    }
                    for run in samples.chunk_by(|a, b| b.time - a.time <= longest_gap) {
                        let points: Vec<_> = run
                            .iter()
                            .map(|sample| {
                                let x =
                                    ((sample.time - (end - range)) as f64 / range as f64) as f32;
                                at(x, (value(sample) / top) as f32)
                            })
                            .collect();
                        let (Some(first), Some(last)) = (points.first(), points.last()) else {
                            continue;
                        };
                        if points.len() == 1 {
                            let dot =
                                Bounds::new(*first - point(px(1.), px(1.)), size(px(3.), px(3.)));
                            window.paint_quad(fill(dot, theme::chart_used()));
                            continue;
                        }
                        let mut under = PathBuilder::fill();
                        under.move_to(point(first.x, area.bottom()));
                        let mut line = PathBuilder::stroke(px(2.));
                        line.move_to(*first);
                        under.line_to(*first);
                        for point in &points[1..] {
                            line.line_to(*point);
                            under.line_to(*point);
                        }
                        under.line_to(point(last.x, area.bottom()));
                        under.close();
                        if let Ok(path) = under.build() {
                            window.paint_path(path, theme::chart_used().opacity(0.1));
                        }
                        if let Ok(path) = line.build() {
                            window.paint_path(path, theme::chart_used());
                        }
                    }
                    if let Some((x, y)) = marker {
                        let center = at(x, y);
                        let line = Bounds::new(
                            point(center.x, area.top()),
                            size(px(1.), area.size.height),
                        );
                        window.paint_quad(fill(line, theme::muted()));
                        let ring =
                            Bounds::new(center - point(px(6.), px(6.)), size(px(12.), px(12.)));
                        window.paint_quad(fill(ring, theme::panel()).corner_radii(px(6.)));
                        let dot = Bounds::new(center - point(px(4.), px(4.)), size(px(8.), px(8.)));
                        window.paint_quad(fill(dot, theme::chart_used()).corner_radii(px(4.)));
                    }
                },
            )
            .size_full()
        };

        let tip = self
            .hover
            .filter(|(hovered, _)| *hovered == metric)
            .and(pointed)
            .map(|sample| {
                let at = x(sample.time);
                let share = |of: Option<f64>, label: &str| {
                    of.filter(|of| *of > 0.)
                        .map(|of| format!("{:.0}% of {label}", value(&sample) / of * 100.))
                };
                popover()
                    .absolute()
                    .top(px(4.))
                    .when_else(
                        at > 0.5,
                        |this| this.right(relative(1. - at)).mr_3(),
                        |this| this.left(relative(at)).ml_3(),
                    )
                    .px_2()
                    .py_1()
                    .text_size(px(12.))
                    .child(
                        div()
                            .text_color(theme::muted())
                            .child(format(sample.time, "%H:%M:%S")),
                    )
                    .child(format!("{} used", amount_text(value(&sample), metric)))
                    .children(share(request, "requested"))
                    .children(share(limit, "the limit"))
            });

        panel()
            .debug_selector(move || format!("{title} chart"))
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_x_3()
                    .mb_2()
                    .text_size(px(12.))
                    .text_color(theme::muted())
                    .child(
                        div()
                            .font_weight(gpui::FontWeight::SEMIBOLD)
                            .text_color(theme::text())
                            .child(title),
                    )
                    .child(div().flex_1())
                    .child(legend(
                        theme::chart_used(),
                        "Used",
                        shown.as_ref().map(value),
                    ))
                    .child(legend(theme::chart_requested(), "Requested", request))
                    .child(legend(theme::chart_limit(), "Limit", limit)),
            )
            .child(
                div()
                    .flex()
                    .child(
                        div()
                            .id(title)
                            .debug_selector(move || format!("{title} plot"))
                            .relative()
                            .flex_1()
                            .min_w_0()
                            .h(px(PLOT_HEIGHT))
                            .cursor_crosshair()
                            .child(plot)
                            .children(tip)
                            .on_mouse_move(cx.listener(
                                move |this, event: &MouseMoveEvent, _, cx| {
                                    let plot = this.plots[metric as usize].get();
                                    let fraction =
                                        (event.position.x - plot.left()) / plot.size.width;
                                    this.hover = Some((metric, fraction.clamp(0., 1.)));
                                    cx.notify();
                                },
                            ))
                            .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
                                if !hovered {
                                    this.hover = None;
                                    cx.notify();
                                }
                            })),
                    )
                    .child(
                        div()
                            .flex_none()
                            .w(px(AXIS_WIDTH))
                            .h(px(PLOT_HEIGHT))
                            .pl_2()
                            .flex()
                            .flex_col()
                            .justify_between()
                            .text_size(px(10.))
                            .line_height(px(10.))
                            .text_color(theme::faint())
                            .child(amount_text(top, metric))
                            .child(amount_text(top / 2., metric))
                            .child("0"),
                    ),
            )
            .child(
                div()
                    .mr(px(AXIS_WIDTH))
                    .mt_1()
                    .flex()
                    .justify_between()
                    .text_size(px(10.))
                    .text_color(theme::faint())
                    .children(
                        [start, start + self.shown_range / 2, end]
                            .map(|time| div().child(format(time, "%H:%M"))),
                    ),
            )
    }
}

pub fn amount_text(amount: f64, metric: Metric) -> String {
    let trimmed = |value: f64, unit: &str| {
        let digits = if value >= 100. || value.fract().abs() < 0.005 {
            0
        } else if value >= 10. {
            1
        } else {
            2
        };
        let number = format!("{value:.digits$}");
        let number = match number.contains('.') {
            true => number.trim_end_matches('0').trim_end_matches('.'),
            false => &number,
        };
        format!("{number}{unit}")
    };
    match metric {
        Metric::Cpu if amount < 0.0995 => format!("{:.0}m", amount * 1000.),
        Metric::Cpu => trimmed(amount, if amount == 1. { " core" } else { " cores" }),
        Metric::Memory => {
            let units = [" B", " KiB", " MiB", " GiB", " TiB"];
            let mut value = amount;
            let mut unit = 0;
            while value >= 1024. && unit < units.len() - 1 {
                value /= 1024.;
                unit += 1;
            }
            trimmed(value, units[unit])
        }
    }
}

/// A round number at or above `value`, in the base the unit counts in.
fn nice_ceiling(value: f64, metric: Metric) -> f64 {
    if value <= 0. {
        return match metric {
            Metric::Cpu => 0.01,
            Metric::Memory => 1_048_576.,
        };
    }
    let (base, steps): (f64, &[f64]) = match metric {
        Metric::Cpu => (10., &[1., 2., 3., 4., 5., 6., 8., 10.]),
        Metric::Memory => (
            1024.,
            &[
                1., 2., 4., 8., 16., 32., 64., 128., 192., 256., 384., 512., 768., 1024.,
            ],
        ),
    };
    let unit = base.powf(value.log(base).floor());
    steps
        .iter()
        .map(|step| step * unit)
        .find(|step| *step >= value)
        .unwrap_or(base * unit)
}

impl Render for UsageCharts {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(metrics) = self.metrics.clone() else {
            return skeleton().into_any_element();
        };
        if let Some(reason) = &metrics.unavailable {
            return div()
                .py_2()
                .text_color(theme::muted())
                .child(reason.clone())
                .into_any_element();
        }
        let recorded = metrics
            .samples
            .first()
            .map_or(0, |first| now() - first.time);
        let source = metrics.source.clone();
        let offered = match source {
            Some(_) => RANGES.len(),
            None => RANGES.partition_point(|(_, length)| *length <= RECORDED),
        };
        let ranges = RANGES[..offered]
            .iter()
            .enumerate()
            .map(|(index, (label, length))| {
                // A longer range is only worth offering once there is something in it, and
                // Prometheus has it already.
                let useful = index == 0 || source.is_some() || recorded > RANGES[index - 1].1;
                let on = self.range == *length;
                div()
                    .id(*label)
                    .px_2()
                    .rounded_sm()
                    .text_color(if on { theme::text() } else { theme::muted() })
                    .when(on, |this| this.bg(theme::raised()))
                    .when(!useful && !on, |this| this.opacity(0.4))
                    .when(useful, |this| {
                        this.cursor_pointer()
                            .hover(|this| this.text_color(theme::text()))
                            .on_click(
                                cx.listener(move |this, _, _, cx| this.show_range(*length, cx)),
                            )
                    })
                    .child(*label)
            });
        let note = match &source {
            Some(name) => Some(format!("From {name}")),
            None => (recorded < self.range).then(|| {
                format!(
                    "Recorded while you watch: {} so far",
                    duration(recorded.max(0))
                )
            }),
        };
        let loading = self.loading();
        let note = match loading {
            true => reading(format!(
                "Reading {}…",
                RANGES
                    .iter()
                    .find(|(_, length)| *length == self.range)
                    .map_or("usage", |(label, _)| label)
            )),
            false => div()
                .children(note)
                .text_color(theme::faint())
                .into_any_element(),
        };
        let ranges = div()
            .flex()
            .items_center()
            .gap_0p5()
            .mb_2()
            .text_size(px(12.))
            .children(ranges)
            .child(div().ml_2().child(note));
        let charts = div()
            .flex()
            .flex_wrap()
            .gap_3()
            .child(self.render_chart(Metric::Cpu, &metrics, cx))
            .child(self.render_chart(Metric::Memory, &metrics, cx));
        // What there was stays, dimmed, until the range picked comes; then it fades in.
        let charts = match loading {
            true => charts.opacity(DIMMED).into_any_element(),
            false => {
                let from = if self.loaded <= 1 { 0. } else { DIMMED };
                charts
                    .with_animation(
                        ("usage", self.loaded),
                        Animation::new(Duration::from_millis(250)).with_easing(ease_out_quint()),
                        move |charts, delta| charts.opacity(from + (1. - from) * delta),
                    )
                    .into_any_element()
            }
        };
        div().child(ranges).child(charts).into_any_element()
    }
}

/// The card each chart is drawn on.
fn panel() -> Div {
    div()
        .flex_1()
        .min_w(px(340.))
        .p_3()
        .bg(theme::panel())
        .border_1()
        .border_color(theme::border())
        .rounded_lg()
}

fn reading(text: impl Into<gpui::SharedString>) -> AnyElement {
    div()
        .flex()
        .items_center()
        .gap_1p5()
        .text_color(theme::muted())
        .child(spinner(10.))
        .child(text.into())
        .into_any_element()
}

/// Charts the size of the real ones, with nothing in them yet, so that nothing moves when usage
/// comes.
fn skeleton() -> Div {
    let pulse = |id: &'static str, element: Div| {
        element.with_animation(
            id,
            Animation::new(Duration::from_millis(1400))
                .repeat()
                .with_easing(pulsating_between(0.35, 0.8)),
            |element, delta| element.opacity(delta),
        )
    };
    let block = |width: f32, height: f32| {
        div()
            .w(px(width))
            .h(px(height))
            .rounded_sm()
            .bg(theme::raised())
    };
    let chart = |title: &'static str| {
        let rule = || {
            div()
                .absolute()
                .left_0()
                .right_0()
                .h(px(1.))
                .bg(theme::border())
        };
        panel()
            .id(title)
            .debug_selector(move || format!("{title} placeholder"))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_x_3()
                    .mb_2()
                    .text_size(px(12.))
                    .child(div().font_weight(gpui::FontWeight::SEMIBOLD).child(title))
                    .child(div().flex_1())
                    .child(pulse("legend", block(150., 10.))),
            )
            .child(
                div()
                    .flex()
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_w_0()
                            .h(px(PLOT_HEIGHT))
                            .child(rule().top_0())
                            .child(rule().top(relative(0.5)))
                            .child(rule().bottom_0())
                            .child(pulse(
                                "plot",
                                block(0., PLOT_HEIGHT * 0.3)
                                    .absolute()
                                    .left_0()
                                    .right_0()
                                    .bottom_0()
                                    .w_auto()
                                    .rounded_none(),
                            )),
                    )
                    .child(div().flex_none().w(px(AXIS_WIDTH))),
            )
            .child(
                div()
                    .mr(px(AXIS_WIDTH))
                    .mt_1()
                    .flex()
                    .justify_between()
                    .text_size(px(10.))
                    // Room for the times, which come with the usage.
                    .child(div().text_color(gpui::transparent_black()).child("00:00")),
            )
    };
    div()
        .child(
            div()
                .flex()
                .items_center()
                .mb_2()
                .text_size(px(12.))
                .child(div().px_2().child(reading("Reading usage…"))),
        )
        .child(
            div()
                .flex()
                .flex_wrap()
                .gap_3()
                .child(chart("CPU"))
                .child(chart("Memory")),
        )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_amounts_the_way_people_say_them() {
        assert_eq!(amount_text(0.016, Metric::Cpu), "16m");
        assert_eq!(amount_text(0.25, Metric::Cpu), "0.25 cores");
        assert_eq!(amount_text(1., Metric::Cpu), "1 core");
        assert_eq!(amount_text(268_435_456., Metric::Memory), "256 MiB");
        assert_eq!(amount_text(1_610_612_736., Metric::Memory), "1.5 GiB");
    }

    #[test]
    fn axes_end_on_round_numbers() {
        assert_eq!(nice_ceiling(6.3, Metric::Cpu), 8.);
        assert_eq!(
            nice_ceiling(300. * 1_048_576., Metric::Memory),
            384. * 1_048_576.
        );
        assert!(nice_ceiling(0., Metric::Cpu) > 0.);
    }
}
