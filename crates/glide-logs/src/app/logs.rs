use std::collections::BTreeSet;
use std::ops::Range;
use std::time::Duration;

use glide_log_ipc::{LogEntry, LogLevel, LogQuery};
use glide_sdk::glide_iced::font::TABULAR;
use glide_sdk::iced::widget::{button as raw_button, column, row};
use glide_sdk::prelude::*;
use glide_sdk::widget::{self as ui, Inspector, Wrapping};

use super::{
    ALL_SESSIONS_LABEL, ALL_TARGETS_LABEL, LogsApp, Message, Tab, background, load_retention_task, load_sessions_task,
    toast_error,
};
use crate::ipc::{self, LogsSnapshot, StreamEvent};

const MAX_LIVE_ENTRIES: usize = 2_000;
const INITIAL_QUERY_LIMIT: usize = 500;
const SEARCH_DELAY: Duration = Duration::from_millis(300);
const ROW_PITCH: f32 = 28.0;
const ROW_OVERSCAN: usize = 2;

const LEVELS: [LogLevel; 5] = [LogLevel::Error, LogLevel::Warn, LogLevel::Info, LogLevel::Debug, LogLevel::Trace];

impl LogsApp {
    fn current_query(&self) -> Option<LogQuery> {
        let levels: Vec<LogLevel> = LEVELS.into_iter().filter(|&lvl| self.enabled_levels[level_index(lvl)]).collect();
        (!levels.is_empty()).then(|| LogQuery {
            min_level: None,
            levels,
            target: self.selected_target.clone(),
            source: None,
            session_id: self.selected_session.clone(),
            since_ms: None,
            until_ms: None,
            grep: (!self.search.trim().is_empty()).then(|| self.search.trim().to_string()),
            limit: Some(INITIAL_QUERY_LIMIT),
            offset: None,
            newest_first: false,
        })
    }

    pub(super) fn load_logs_task(&mut self) -> Task<Message> {
        if self.tab != Tab::Logs {
            return Task::none();
        }
        let query = self.current_query();
        self.tail_filter.set(query.clone());
        self.hide_unmatched();
        self.pending.clear();
        self.loading_logs = query.is_some();
        let Some(query) = query else {
            return Task::none();
        };
        let asked = query.clone();
        background(move || Ok(ipc::fetch_logs(&query)), move |result| Message::LogsLoaded(asked, result))
    }

    pub(super) fn load_live_data(&mut self) -> Task<Message> {
        Task::batch([self.load_logs_task(), load_sessions_task(), load_retention_task()])
    }

    pub(super) fn search_changed(&mut self, value: String) -> Task<Message> {
        self.search = value;
        self.hide_unmatched();
        self.loading_logs = true;
        let settled = self.search.clone();
        Task::perform(async { tokio::time::sleep(SEARCH_DELAY).await }, move |()| Message::SearchSettled(settled))
    }

    fn hide_unmatched(&mut self) {
        let query = self.current_query();
        self.entries.retain(|entry| query.as_ref().is_some_and(|query| query.matches(entry)));
    }

    pub(super) fn on_stream(&mut self, event: StreamEvent) -> Task<Message> {
        match event {
            StreamEvent::Connected => {
                self.daemon_connected = true;
                return self.load_live_data();
            }
            StreamEvent::Disconnected => {
                let first_attempt = !std::mem::replace(&mut self.daemon_connected, false);
                if first_attempt {
                    return self.load_live_data();
                }
            }
            StreamEvent::Entries(mut entries) => {
                self.daemon_connected = true;
                if self.loading_logs {
                    self.pending.append(&mut entries);
                } else if self.push_live(entries) {
                    return self.follow();
                }
            }
        }
        Task::none()
    }

    fn push_live(&mut self, mut entries: Vec<LogEntry>) -> bool {
        let query = self.current_query();
        entries.retain(|entry| {
            (entry.id == 0 || entry.id > self.loaded_up_to) && query.as_ref().is_some_and(|query| query.matches(entry))
        });
        let shown = !entries.is_empty();
        self.entries.append(&mut entries);
        let excess = self.entries.len().saturating_sub(MAX_LIVE_ENTRIES);
        self.entries.drain(..excess);
        shown
    }

    fn follow(&mut self) -> Task<Message> {
        if !self.live_follow || self.tab != Tab::Logs {
            return Task::none();
        }
        self.log_scroll = f32::INFINITY;
        iced::widget::operation::snap_to_end(self.log_scroll_id.clone())
    }

    pub(super) fn logs_loaded(
        &mut self, query: &LogQuery, result: Result<LogsSnapshot, String>, shell: &mut Shell<Message>,
    ) -> Task<Message> {
        if self.current_query().as_ref() != Some(query) {
            return Task::none();
        }
        self.loading_logs = false;
        match result {
            Ok(snapshot) => {
                self.loaded_up_to = if snapshot.from_daemon {
                    snapshot.entries.iter().map(|entry| entry.id).max().unwrap_or(0)
                } else {
                    0
                };
                self.entries = snapshot.entries;
                self.from_daemon = snapshot.from_daemon;
                self.hide_unmatched();
            }
            Err(err) => toast_error(shell, "Помилка журналів", "Log error", &err),
        }
        let pending = std::mem::take(&mut self.pending);
        self.push_live(pending);
        self.follow()
    }

    pub(super) fn toggle_level(&mut self, level: LogLevel) -> Task<Message> {
        let idx = level_index(level);
        self.enabled_levels[idx] = !self.enabled_levels[idx];
        self.load_logs_task()
    }

    pub(super) fn set_live_follow(&mut self, on: bool) -> Task<Message> {
        self.live_follow = on;
        self.follow()
    }

    fn available_targets(&self) -> Vec<String> {
        let mut set = BTreeSet::new();
        for preset in ["glide::gpu", "glide::state", "glide::logging", "smithay::backend::drm", "kernel"] {
            set.insert(preset);
        }
        for entry in &self.entries {
            if !entry.target.is_empty() {
                set.insert(entry.target.as_str());
            }
        }
        let mut list = vec![String::from(ALL_TARGETS_LABEL)];
        list.extend(set.into_iter().map(String::from));
        list
    }

    fn available_sessions(&self) -> Vec<String> {
        let mut list = vec![String::from(ALL_SESSIONS_LABEL)];
        for session in &self.sessions {
            list.push(session.session_id.clone());
        }
        list
    }

    pub(super) fn view_logs_tab<'a>(&'a self, shell: &'a Shell<Message>) -> Element<'a, Message> {
        let paint = shell.paint();
        let filter_bar = self.view_logs_filter_bar(shell);

        let main_pane: Element<'a, Message> = if self.loading_logs && self.entries.is_empty() {
            container(ui::busy_label(paint, shell.t("Завантаження журналів…", "Loading logs…"))).center(Fill).into()
        } else if self.entries.is_empty() {
            ui::empty_state(
                paint,
                Icon::File,
                shell.t("Немає записів журналу", "No matching log entries"),
                shell.t(
                    "Спробуйте змінити фільтри рівнів, пошуковий запит або зачекайте на нові події.",
                    "Adjust level filters or search query, or wait for new events from glide-logd.",
                ),
                Some(ui::secondary(paint, shell.t("Оновити", "Refresh"), Message::Refresh)),
            )
        } else {
            let total = self.entries.len();
            let shown = shown_rows(total, self.log_scroll, shell.window().size.height);
            let above = Space::new().height(shown.start as f32 * ROW_PITCH);
            let below = Space::new().height((total - shown.end) as f32 * ROW_PITCH);
            let rows = shown.map(|idx| {
                container(self.view_log_row(paint, idx, &self.entries[idx])).width(Fill).height(ROW_PITCH).into()
            });
            let lines = Column::new().width(Fill).push(above).extend(rows).push(below);
            let scroll = ui::scrollable(paint, lines)
                .id(self.log_scroll_id.clone())
                .on_scroll(|viewport| Message::LogsScrolled(viewport.absolute_offset().y))
                .height(Fill)
                .width(Fill);
            container(ui::code_block(paint, scroll, SP2))
                .padding(Padding { top: 0.0, right: SP4, bottom: SP4, left: SP4 })
                .height(Fill)
                .into()
        };

        let content: Element<'a, Message> = if self.show_inspector {
            row![
                container(main_pane).width(Fill).height(Fill),
                ui::vertical_separator(paint),
                self.view_entry_inspector(shell),
            ]
            .height(Fill)
            .into()
        } else {
            main_pane
        };

        column![filter_bar, content].spacing(SP2).height(Fill).width(Fill).into()
    }

    fn view_logs_filter_bar<'a>(&'a self, shell: &'a Shell<Message>) -> Element<'a, Message> {
        let paint = shell.paint();
        let chips = LEVELS.into_iter().fold(Row::new().spacing(SP1).align_y(Alignment::Center), |r, level| {
            let on = self.enabled_levels[level_index(level)];
            r.push(ui::chip(paint, level.as_str(), on, Some(Message::ToggleLevel(level))))
        });

        let session_options = self.available_sessions();
        let selected_session = Some(self.selected_session.clone().unwrap_or_else(|| String::from(ALL_SESSIONS_LABEL)));
        let session_picker =
            container(ui::dropdown_compact(paint, session_options, selected_session, Message::SelectSession, 170.0))
                .width(170);

        let target_options = self.available_targets();
        let selected_target = Some(self.selected_target.clone().unwrap_or_else(|| String::from(ALL_TARGETS_LABEL)));
        let target_picker =
            container(ui::dropdown_compact(paint, target_options, selected_target, Message::SelectTarget, 190.0))
                .width(190);

        let search = container(ui::search_field(
            paint,
            shell.t("Пошук у журналах…", "Filter logs…"),
            &self.search,
            Message::SearchChanged,
            Message::ClearSearch,
        ))
        .width(Fill);

        let follow = row![
            text(shell.t("Слідкувати", "Live"), TextStyle::CAP).color(paint.fg_2()),
            ui::switch(paint, self.live_follow, Some(Message::ToggleLiveFollow)),
        ]
        .spacing(SP2)
        .align_y(Alignment::Center);

        let top_row = row![chips, Space::new().width(Fill), follow].spacing(SP3).align_y(Alignment::Center);
        let bottom_row = row![session_picker, target_picker, search].spacing(SP2).align_y(Alignment::Center);

        container(column![top_row, bottom_row].spacing(SP2))
            .padding(Padding { top: SP3, right: SP4, bottom: SP1, left: SP4 })
            .width(Fill)
            .into()
    }

    fn view_log_row<'a>(&'a self, paint: &Paint, idx: usize, entry: &'a LogEntry) -> Element<'a, Message> {
        let paint = *paint;
        let selected = self.selected_entry.as_ref() == Some(entry);
        let severity = level_severity(entry.level);
        let ts_short = short_timestamp(&entry.ts_iso);

        let mono = TextStyle { size_px: 12.0, line_height_px: 18.0, tabular: true, ..TextStyle::BODY };
        let line = row![
            text(ts_short, mono).font(TABULAR).color(paint.fg_3()).wrapping(Wrapping::None),
            ui::badge(&paint, entry.level.as_str(), severity),
            text(&entry.target, mono).font(TABULAR).color(paint.acc_text()).wrapping(Wrapping::None),
            text(entry.message.lines().next().unwrap_or_default(), mono)
                .font(TABULAR)
                .color(if entry.level == LogLevel::Error { paint.danger() } else { paint.fg_1() })
                .wrapping(Wrapping::None)
                .width(Fill),
        ]
        .spacing(SP2)
        .align_y(Alignment::Center)
        .width(Fill);

        let btn = raw_button(container(line).padding(Padding::from([3.0, SP2])).width(Fill))
            .on_press(Message::SelectLogEntry(idx))
            .padding(0)
            .width(Fill);

        glide_sdk::glide_iced::widgets::button(btn, move |status| {
            let base = if selected { paint.acc_soft() } else { iced::Color::TRANSPARENT };
            glide_sdk::glide_iced::style::flat(paint.layered(base, status), paint.fg_1(), glide_sdk::theme::R2)
        })
    }

    fn view_entry_inspector<'a>(&'a self, shell: &'a Shell<Message>) -> Element<'a, Message> {
        let paint = shell.paint();
        let Some(entry) = self.selected_entry.as_ref() else {
            return container(ui::empty_note(
                paint,
                Icon::Inspector,
                shell.t("Інспектор запису", "Entry Inspector"),
                shell.t(
                    "Натисніть на рядок журналу, щоб переглянути його поля та метадані.",
                    "Click any log line to inspect structured fields and metadata.",
                ),
            ))
            .width(ui::INSPECTOR_WIDTH)
            .height(Fill)
            .center_y(Fill)
            .into();
        };

        let mono = TextStyle { size_px: 11.5, line_height_px: 17.0, tabular: true, ..TextStyle::BODY };
        let mut inspector = Inspector::new(paint, entry.target.clone())
            .subtitle(entry.ts_iso.clone())
            .fact(shell.t("Рівень", "Level"), entry.level.as_str())
            .fact(shell.t("Джерело", "Source"), entry.source.clone())
            .figure(
                shell.t("Сесія", "Session"),
                if entry.session_id.is_empty() { String::from("—") } else { entry.session_id.clone() },
            );

        if let Some(pid) = entry.pid {
            inspector = inspector.figure("PID", pid.to_string());
        }
        if let Some(ref thread) = entry.thread {
            inspector = inspector.fact(shell.t("Потік", "Thread"), thread.clone());
        }

        inspector = inspector.section(
            shell.t("Повідомлення", "Message"),
            ui::code_block(paint, text(&entry.message, mono).font(TABULAR).wrapping(Wrapping::WordOrGlyph), SP2),
        );

        if !entry.fields.is_empty() {
            let pretty = serde_json::to_string_pretty(&entry.fields).unwrap_or_default();
            inspector = inspector.section(
                shell.t("Поля (JSON)", "Fields (JSON)"),
                ui::code_block(paint, text(pretty, mono).font(TABULAR).wrapping(Wrapping::WordOrGlyph), SP2),
            );
        }

        ui::scrollable(paint, Element::from(inspector)).width(ui::INSPECTOR_WIDTH).height(Fill).into()
    }
}

fn shown_rows(total: usize, scroll: f32, height: f32) -> Range<usize> {
    let end = (total as f32 * ROW_PITCH - height).max(0.0);
    let top = scroll.clamp(0.0, end);
    let first = (top / ROW_PITCH) as usize;
    let last = ((top + height) / ROW_PITCH).ceil() as usize;
    first.saturating_sub(ROW_OVERSCAN)..(last + ROW_OVERSCAN).min(total)
}

const fn level_index(level: LogLevel) -> usize {
    match level {
        LogLevel::Error => 0,
        LogLevel::Warn => 1,
        LogLevel::Info => 2,
        LogLevel::Debug => 3,
        LogLevel::Trace => 4,
    }
}

const fn level_severity(level: LogLevel) -> Severity {
    match level {
        LogLevel::Error => Severity::Danger,
        LogLevel::Warn => Severity::Warn,
        LogLevel::Info => Severity::Accent,
        LogLevel::Debug | LogLevel::Trace => Severity::Neutral,
    }
}

fn short_timestamp(ts_iso: &str) -> &str {
    ts_iso.split_once('T').map_or(ts_iso, |(_, time)| time.trim_end_matches('Z'))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(id: i64, level: LogLevel, message: &str) -> LogEntry {
        serde_json::from_value(serde_json::json!({
            "id": id, "ts_ms": id, "ts_iso": "", "source": "", "level": level, "target": "", "message": message,
        }))
        .unwrap()
    }

    fn harness() -> glide_sdk::Harness<LogsApp> {
        glide_sdk::Harness::new(crate::APP_ID, glide_sdk::Look::default(), iced::Size::new(1080.0, 700.0))
    }

    fn loaded(h: &mut glide_sdk::Harness<LogsApp>, entries: Vec<LogEntry>) {
        let query = h.app().current_query().unwrap();
        h.message(Message::LogsLoaded(query, Ok(LogsSnapshot { entries, from_daemon: true })));
    }

    fn live(h: &mut glide_sdk::Harness<LogsApp>, entries: Vec<LogEntry>) {
        h.message(Message::Stream(StreamEvent::Entries(entries)));
    }

    fn messages(h: &glide_sdk::Harness<LogsApp>) -> Vec<&str> {
        h.app().entries.iter().map(|entry| entry.message.as_str()).collect()
    }

    #[test]
    fn hidden_live_lines_do_not_push_out_the_loaded_ones() {
        let mut h = harness();
        loaded(&mut h, vec![entry(1, LogLevel::Error, "crash")]);
        live(&mut h, vec![entry(2, LogLevel::Trace, "noise"); MAX_LIVE_ENTRIES + 1]);
        assert_eq!(messages(&h), ["crash"]);
        for level in [LogLevel::Error, LogLevel::Warn, LogLevel::Info, LogLevel::Debug] {
            h.message(Message::ToggleLevel(level));
        }
        live(&mut h, vec![entry(3, LogLevel::Error, "hidden")]);
        assert_eq!(messages(&h), Vec::<&str>::new());
        assert!(!h.app().loading_logs);
    }

    #[test]
    fn live_lines_that_arrive_during_a_load_are_kept_once() {
        let mut h = harness();
        live(&mut h, vec![entry(1, LogLevel::Info, "a"), entry(2, LogLevel::Info, "b")]);
        loaded(&mut h, vec![entry(1, LogLevel::Info, "a")]);
        live(&mut h, vec![entry(1, LogLevel::Info, "a"), entry(3, LogLevel::Info, "c")]);
        assert_eq!(messages(&h), ["a", "b", "c"]);
    }

    #[test]
    fn a_result_of_an_older_search_is_ignored() {
        let mut h = harness();
        let whole = h.app().current_query().unwrap();
        loaded(&mut h, vec![entry(1, LogLevel::Info, "gpu"), entry(2, LogLevel::Info, "disk")]);
        h.message(Message::SearchChanged(String::from("gpu")));
        assert_eq!(messages(&h), ["gpu"]);
        let old = LogsSnapshot { entries: vec![entry(2, LogLevel::Info, "disk")], from_daemon: true };
        h.message(Message::LogsLoaded(whole, Ok(old)));
        assert_eq!(messages(&h), ["gpu"]);
        assert!(h.app().loading_logs);
    }

    #[test]
    fn only_rows_near_the_viewport_are_built() {
        assert_eq!(shown_rows(3, 0.0, 280.0), 0..3);
        assert_eq!(shown_rows(2_000, 0.0, 280.0), 0..12);
        assert_eq!(shown_rows(2_000, 2_800.0, 280.0), 98..112);
        assert_eq!(shown_rows(2_000, f32::INFINITY, 280.0), 1_988..2_000);
        assert_eq!(shown_rows(5, 9_000.0, 280.0), 0..5);
        assert_eq!(shown_rows(0, f32::INFINITY, 280.0), 0..0);
    }

    #[test]
    fn short_timestamp_extracts_time_component() {
        assert_eq!(short_timestamp("2026-11-22T09:58:18.123Z"), "09:58:18.123");
        assert_eq!(short_timestamp("raw"), "raw");
    }

    #[test]
    fn level_severity_maps_all_levels() {
        assert_eq!(level_severity(LogLevel::Error), Severity::Danger);
        assert_eq!(level_severity(LogLevel::Warn), Severity::Warn);
        assert_eq!(level_severity(LogLevel::Info), Severity::Accent);
        assert_eq!(level_severity(LogLevel::Debug), Severity::Neutral);
        assert_eq!(level_severity(LogLevel::Trace), Severity::Neutral);
    }
}
