use std::collections::BTreeSet;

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

const LEVELS: [LogLevel; 5] = [LogLevel::Error, LogLevel::Warn, LogLevel::Info, LogLevel::Debug, LogLevel::Trace];

impl LogsApp {
    fn current_query(&self) -> LogQuery {
        let levels: Vec<LogLevel> = LEVELS.into_iter().filter(|&lvl| self.enabled_levels[level_index(lvl)]).collect();
        LogQuery {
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
        }
    }

    pub(super) fn load_logs_task(&mut self) -> Task<Message> {
        self.loading_logs = true;
        let query = self.current_query();
        background(move || Ok(ipc::fetch_logs(&query)), Message::LogsLoaded)
    }

    pub(super) fn on_stream(&mut self, event: StreamEvent) -> Task<Message> {
        match event {
            StreamEvent::Connected => {
                self.daemon_connected = true;
                return Task::batch([self.load_logs_task(), load_sessions_task(), load_retention_task()]);
            }
            StreamEvent::Disconnected => {
                self.daemon_connected = false;
            }
            StreamEvent::Entry(entry) => {
                self.daemon_connected = true;
                if self.entries.len() >= MAX_LIVE_ENTRIES {
                    let drop = self.entries.len() + 1 - MAX_LIVE_ENTRIES;
                    self.entries.drain(..drop);
                    self.selected_entry = self.selected_entry.and_then(|idx| idx.checked_sub(drop));
                }
                self.entries.push(entry);
                if self.live_follow && self.tab == Tab::Logs {
                    return iced::widget::operation::snap_to_end(self.log_scroll_id.clone());
                }
            }
        }
        Task::none()
    }

    pub(super) fn logs_loaded(
        &mut self, result: Result<LogsSnapshot, String>, shell: &mut Shell<Message>,
    ) -> Task<Message> {
        self.loading_logs = false;
        match result {
            Ok(snapshot) => {
                self.entries = snapshot.entries;
                self.from_daemon = snapshot.from_daemon;
                self.selected_entry = None;
                if self.live_follow && self.tab == Tab::Logs {
                    return iced::widget::operation::snap_to_end(self.log_scroll_id.clone());
                }
            }
            Err(err) => toast_error(shell, "Помилка журналів", "Log error", &err),
        }
        Task::none()
    }

    pub(super) fn toggle_level(&mut self, level: LogLevel) -> Task<Message> {
        let idx = level_index(level);
        self.enabled_levels[idx] = !self.enabled_levels[idx];
        self.load_logs_task()
    }

    pub(super) fn set_live_follow(&mut self, on: bool) -> Task<Message> {
        self.live_follow = on;
        if on && self.tab == Tab::Logs {
            return iced::widget::operation::snap_to_end(self.log_scroll_id.clone());
        }
        Task::none()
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

    fn filtered_entries(&self) -> Vec<(usize, &LogEntry)> {
        let query = self.current_query();
        self.entries.iter().enumerate().filter(|(_, entry)| query.matches(entry)).collect()
    }

    pub(super) fn view_logs_tab<'a>(&'a self, shell: &'a Shell<Message>) -> Element<'a, Message> {
        let paint = shell.paint();
        let filter_bar = self.view_logs_filter_bar(shell);
        let filtered = self.filtered_entries();

        let main_pane: Element<'a, Message> = if self.loading_logs && self.entries.is_empty() {
            container(ui::busy_label(paint, shell.t("Завантаження журналів…", "Loading logs…"))).center(Fill).into()
        } else if filtered.is_empty() {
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
            let mut lines = Column::new().spacing(2).width(Fill);
            for (idx, entry) in filtered {
                lines = lines.push(self.view_log_row(paint, idx, entry));
            }
            let scroll = ui::scrollable(paint, lines).id(self.log_scroll_id.clone()).height(Fill).width(Fill);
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
        let selected = self.selected_entry == Some(idx);
        let severity = level_severity(entry.level);
        let ts_short = short_timestamp(&entry.ts_iso);

        let mono = TextStyle { size_px: 12.0, line_height_px: 18.0, tabular: true, ..TextStyle::BODY };
        let line = row![
            text(ts_short, mono).font(TABULAR).color(paint.fg_3()).wrapping(Wrapping::None),
            ui::badge(&paint, entry.level.as_str(), severity),
            text(&entry.target, mono).font(TABULAR).color(paint.acc_text()).wrapping(Wrapping::None),
            text(&entry.message, mono)
                .font(TABULAR)
                .color(if entry.level == LogLevel::Error { paint.danger() } else { paint.fg_1() })
                .wrapping(Wrapping::WordOrGlyph)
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
        let Some(entry) = self.selected_entry.and_then(|idx| self.entries.get(idx)) else {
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
