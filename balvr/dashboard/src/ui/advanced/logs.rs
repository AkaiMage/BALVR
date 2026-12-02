//! Log viewer: every log line and, depending on the logging settings, raw server events.

use crate::ui::{
    models::{LogModel, Models},
    widgets,
};
use balvr_common::LogSeverity;
use balvr_events::{Event, EventType};
use gpui_kit::{
    App, AppContext, ClipboardItem, Context, Entity, FontWeight, Hsla, IntoElement, ParentElement,
    Render, SharedString, StyleRefinement, Styled, Subscription, Window,
    assets::IconName,
    component::{
        ActiveTheme, Disableable, Sizable,
        button::{Button, ButtonVariants},
        h_flex,
        message_scroller::{MessageScroller, MessageScrollerState},
        tab::{Tab, TabBar},
        v_flex,
    },
    div,
    prelude::FluentBuilder,
    px,
};
use std::collections::VecDeque;

/// Severity of a row, ordered from least to most important
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Level {
    RawEvent,
    Debug,
    Info,
    Warning,
    Error,
}

impl Level {
    fn of(event: &Event) -> Self {
        match &event.event_type {
            EventType::Log(entry) => match entry.severity {
                LogSeverity::Error => Level::Error,
                LogSeverity::Warning => Level::Warning,
                LogSeverity::Info => Level::Info,
                LogSeverity::Debug => Level::Debug,
            },
            _ => Level::RawEvent,
        }
    }

    /// Color of the type column
    fn color(self, cx: &App) -> Hsla {
        let theme = cx.theme();
        match self {
            Level::Error => theme.danger,
            Level::Warning => theme.warning,
            Level::Info => theme.info,
            Level::Debug => theme.muted_foreground,
            Level::RawEvent => theme.muted_foreground,
        }
    }

    /// Color of the message column
    fn message_color(self, cx: &App) -> Hsla {
        let theme = cx.theme();
        match self {
            Level::Error => theme.danger,
            Level::Warning => theme.warning,
            Level::Info => theme.foreground,
            Level::Debug | Level::RawEvent => theme.muted_foreground,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Filter {
    All,
    Info,
    Warnings,
    Errors,
}

impl Filter {
    const ALL: [Filter; 4] = [Filter::All, Filter::Info, Filter::Warnings, Filter::Errors];

    fn label(self) -> &'static str {
        match self {
            Filter::All => "Everything",
            Filter::Info => "Info and up",
            Filter::Warnings => "Warnings and errors",
            Filter::Errors => "Errors",
        }
    }

    fn accepts(self, level: Level) -> bool {
        match self {
            Filter::All => true,
            Filter::Info => level >= Level::Info,
            Filter::Warnings => level >= Level::Warning,
            Filter::Errors => level == Level::Error,
        }
    }
}

/// A `LogRecord` formatted once for display
struct Row {
    /// Position of the record in the log model's push order (`LogModel::total_pushed`)
    seq: u64,
    level: Level,
    timestamp: SharedString,
    ty: SharedString,
    message: SharedString,
}

impl Row {
    fn new(seq: u64, event: &Event, from_dashboard: bool) -> Self {
        let ty = event.event_type_string();
        let ty = if from_dashboard {
            format!("{ty} · dashboard")
        } else {
            ty
        };
        Self {
            seq,
            level: Level::of(event),
            timestamp: event.timestamp.clone().into(),
            ty: ty.into(),
            message: event.message().into(),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum LogViewState {
    OffScreen,
    Visible,
}

pub struct LogsTab {
    logs: Entity<LogModel>,
    /// Mirror of `LogModel.records`, oldest first
    rows: VecDeque<Row>,
    /// `seq` of the next record to mirror
    next_seq: u64,
    /// `seq` of the rows that pass the filter, oldest first. Index = list item.
    visible: VecDeque<u64>,
    filter: Filter,
    scroller: Entity<MessageScrollerState>,
    /// Avoids mirroring and notifying on every log event while the Logs tab is off-screen.
    view_state: LogViewState,
    _subscription: Subscription,
}

impl LogsTab {
    pub fn new(models: &Models, _: &mut Window, cx: &mut Context<Self>) -> Self {
        let subscription = cx.observe(&models.logs, |this, _, cx| {
            if this.view_state == LogViewState::Visible {
                this.sync(true, cx);
            }
        });
        Self {
            logs: models.logs.clone(),
            rows: VecDeque::new(),
            next_seq: 0,
            visible: VecDeque::new(),
            filter: Filter::All,
            scroller: cx.new(|cx| MessageScrollerState::new(0, cx)),
            view_state: LogViewState::OffScreen,
            _subscription: subscription,
        }
    }

    pub fn set_visible(&mut self, visible: bool) {
        self.view_state = if visible {
            LogViewState::Visible
        } else {
            LogViewState::OffScreen
        };
    }

    /// Brings the mirror up to date with the log model. The model only drops its oldest records
    /// and appends new ones (or is cleared), so the list is updated in place and keeps the
    /// position of a reader who scrolled up.
    fn sync(&mut self, notify: bool, cx: &mut Context<Self>) {
        let logs = self.logs.clone();
        let model = logs.read(cx);
        let first_seq = model.total_pushed - model.records.len() as u64;

        // Rows whose record left the model, trimmed or cleared. `rows` stores consecutive seqs.
        let removed = self
            .rows
            .front()
            .map_or(0, |front| first_seq.saturating_sub(front.seq) as usize)
            .min(self.rows.len());
        let kept = self.rows.len() - removed;
        // Records pushed since the last sync, including those already trimmed again
        let skip = self.next_seq.saturating_sub(first_seq) as usize;
        self.next_seq = model.total_pushed;
        if removed == 0 && skip >= model.records.len() {
            return;
        }

        let mut visible_removed = 0;
        for row in self.rows.drain(..removed) {
            if self.filter.accepts(row.level) {
                visible_removed += 1;
            }
        }
        self.visible.drain(..visible_removed);

        let mut visible_added = 0;
        for (seq, record) in (first_seq..).zip(&model.records).skip(skip) {
            let row = Row::new(seq, &record.event, record.from_dashboard);
            if self.filter.accepts(row.level) {
                self.visible.push_back(row.seq);
                visible_added += 1;
            }
            self.rows.push_back(row);
        }

        let visible_len = self.visible.len();
        self.scroller.update(cx, |scroller, cx| {
            if kept == 0 {
                scroller.reset(visible_len, cx);
            } else {
                if visible_removed > 0 {
                    scroller.splice(0..visible_removed, 0, cx);
                }
                if visible_added > 0 {
                    scroller.append(visible_added, cx);
                }
            }
        });
        if notify {
            cx.notify();
        }
    }

    fn set_filter(&mut self, filter: Filter, cx: &mut Context<Self>) {
        if self.filter == filter {
            return;
        }
        self.filter = filter;
        self.visible = self
            .rows
            .iter()
            .filter(|row| filter.accepts(row.level))
            .map(|row| row.seq)
            .collect();

        let visible_len = self.visible.len();
        self.scroller
            .update(cx, |scroller, cx| scroller.reset(visible_len, cx));
        cx.notify();
    }

    fn row(&self, index: usize) -> Option<&Row> {
        let first_seq = self.rows.front()?.seq;
        let seq = *self.visible.get(index)?;
        self.rows.get((seq - first_seq) as usize)
    }

    fn copy_all(&self, cx: &mut App) {
        let text = self.rows.iter().fold(String::new(), |mut text, row| {
            text.push_str(&format!("{} [{}] {}\n", row.timestamp, row.ty, row.message));
            text
        });
        cx.write_to_clipboard(ClipboardItem::new_string(text));
    }

    fn clear(&mut self, cx: &mut Context<Self>) {
        self.logs.update(cx, |logs, cx| {
            logs.records.clear();
            cx.notify();
        });
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let selected = Filter::ALL
            .iter()
            .position(|filter| *filter == self.filter)
            .unwrap_or(0);
        let empty = self.rows.is_empty();

        h_flex()
            .w_full()
            .flex_none()
            .flex_wrap()
            .gap_3()
            .items_center()
            .child(
                TabBar::new("log-filter")
                    .segmented()
                    .small()
                    .selected_index(selected)
                    .children(Filter::ALL.map(|filter| Tab::new().label(filter.label())))
                    .on_click(cx.listener(|this, index: &usize, _, cx| {
                        this.set_filter(Filter::ALL[*index], cx)
                    })),
            )
            .child(div().flex_1())
            .child(widgets::caption(
                format!("{} of {} entries", self.visible.len(), self.rows.len()),
                cx,
            ))
            .child(
                Button::new("copy-logs")
                    .label("Copy all")
                    .icon(IconName::Copy)
                    .small()
                    .outline()
                    .disabled(empty)
                    .on_click(cx.listener(|this, _, _, cx| this.copy_all(cx))),
            )
            .child(
                Button::new("open-log-dir")
                    .label("Open logs directory")
                    .icon(IconName::FolderOpen)
                    .small()
                    .outline()
                    .on_click(|_, _, cx| {
                        let log_dir = crate::get_filesystem_layout().log_dir;
                        cx.open_url(&format!("file://{}", log_dir.to_string_lossy()));
                    }),
            )
            .child(
                Button::new("clear-logs")
                    .label("Clear")
                    .icon(IconName::Trash)
                    .small()
                    .ghost()
                    .disabled(empty)
                    .on_click(cx.listener(|this, _, _, cx| this.clear(cx))),
            )
    }
}

fn render_row(row: &Row, index: usize, cx: &App) -> impl IntoElement {
    let theme = cx.theme();

    h_flex()
        .w_full()
        .px_3()
        .py_0p5()
        .gap_3()
        .items_start()
        .text_xs()
        .font_family(theme.mono_font_family.clone())
        .when(index % 2 == 1, |this| this.bg(theme.table_even))
        .child(
            div()
                .flex_none()
                .w(px(92.))
                .text_color(theme.muted_foreground)
                .child(row.timestamp.clone()),
        )
        .child(
            div()
                .flex_none()
                .w(px(128.))
                .truncate()
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(row.level.color(cx))
                .child(row.ty.clone()),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_color(row.level.message_color(cx))
                .child(row.message.clone()),
        )
}

impl Render for LogsTab {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.view_state = LogViewState::Visible;
        self.sync(false, cx);

        let theme = cx.theme();
        let surface = theme.group_box;

        let body = if self.visible.is_empty() {
            v_flex()
                .size_full()
                .items_center()
                .justify_center()
                .gap_1()
                .child(widgets::section_title(if self.rows.is_empty() {
                    "No log entries yet"
                } else {
                    "No entries match this filter"
                }))
                .child(widgets::caption(
                    "Messages from the dashboard and the streamer appear here as they happen.",
                    cx,
                ))
                .into_any_element()
        } else {
            let this = cx.entity();
            MessageScroller::new("log-rows", self.scroller.clone(), move |index, _, cx| {
                let this = this.read(cx);
                match this.row(index) {
                    Some(row) => render_row(row, index, cx).into_any_element(),
                    None => div().into_any_element(),
                }
            })
            .with_row_style(StyleRefinement::default().px_0().pb_0())
            .with_bottom_fade(surface)
            .with_jump_button_label("Jump to latest")
            .size_full()
            .into_any_element()
        };

        v_flex()
            .size_full()
            .px_8()
            .py_5()
            .gap_3()
            .child(self.render_toolbar(cx))
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .w_full()
                    .overflow_hidden()
                    .rounded(cx.theme().radius_lg)
                    .border_1()
                    .border_color(cx.theme().border)
                    .bg(surface)
                    .child(body),
            )
    }
}
