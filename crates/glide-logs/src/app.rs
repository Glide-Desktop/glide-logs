use std::collections::BTreeSet;
use std::path::PathBuf;

use glide_log_ipc::{
    CrashBundleDetail, CrashBundleSummary, LogEntry, LogLevel, LogQuery, RetentionConfig, SessionInfo, StorageStats,
};
use glide_sdk::chooser::{Ask, Chosen, Purpose};
use glide_sdk::glide_iced::font::TABULAR;
use glide_sdk::iced::widget::{self as iced_widget, button as raw_button, column, row};
use glide_sdk::prelude::*;
use glide_sdk::widget::{self as ui, Fact, Inspector, SidebarItem, Wrapping};

use crate::export::{self, ExportSummary};
use crate::ipc::{self, LogsSnapshot, PruneOutcome, RetentionSnapshot, StreamEvent};

const MAX_LIVE_ENTRIES: usize = 2_000;
const INITIAL_QUERY_LIMIT: usize = 500;
const ALL_SESSIONS_LABEL: &str = "All sessions";
const ALL_TARGETS_LABEL: &str = "All targets";

const DAY_STEPS: &[u32] = &[7, 14, 30, 60, 90, 180, 365];
const SIZE_STEPS_MB: &[u64] = &[256, 512, 1024, 2048, 4096, 8192, 16384];
const BUNDLE_KEEP_STEPS: &[u32] = &[10, 25, 50, 100, 200];

const LEVELS: [LogLevel; 5] = [LogLevel::Error, LogLevel::Warn, LogLevel::Info, LogLevel::Debug, LogLevel::Trace];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tab {
    Logs,
    CrashBundles,
    Retention,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BundleSection {
    Manifest,
    Events,
    CompositorLog,
    KernelJournal,
    UserJournal,
}

#[derive(Debug, Clone)]
pub enum Message {
    SelectTab(Tab),
    Refresh,
    Stream(StreamEvent),
    LogsLoaded(Result<LogsSnapshot, String>),
    SessionsLoaded(Result<(Vec<SessionInfo>, bool), String>),
    BundlesLoaded(Result<(Vec<CrashBundleSummary>, bool), String>),
    BundleDetailLoaded(String, Result<CrashBundleDetail, String>),
    RetentionLoaded(Result<RetentionSnapshot, String>),
    RetentionSaved(Result<RetentionSnapshot, String>),
    ToggleLevel(LogLevel),
    SelectSession(String),
    SelectTarget(String),
    SearchChanged(String),
    ClearSearch,
    ToggleLiveFollow(bool),
    ToggleInspector,
    SelectLogEntry(usize),
    ClearLogsView,
    SelectBundle(String),
    ToggleBundleSection(BundleSection),
    CreateCrashBundle,
    CrashBundleCreated(Result<CrashBundleSummary, String>),
    StartExportBundle,
    ExportFolderChosen(Chosen),
    ExportFinished(Result<ExportSummary, String>),
    RevealExport(PathBuf),
    SetRetainAll(bool),
    SetMaxDays(u32),
    SetMaxSizeMb(u64),
    SetBundleKeep(u32),
    SaveRetention,
    AskPrune,
    ConfirmPrune,
    PruneFinished(Result<PruneOutcome, String>),
    Quit,
}

#[allow(clippy::struct_excessive_bools)]
pub struct LogsApp {
    tab: Tab,
    daemon_connected: bool,
    from_daemon: bool,
    loading_logs: bool,
    loading_bundles: bool,
    exporting: bool,
    pruning: bool,
    creating_bundle: bool,
    saving_retention: bool,

    // Logs tab
    entries: Vec<LogEntry>,
    total_matched: u64,
    enabled_levels: [bool; 5],
    sessions: Vec<SessionInfo>,
    selected_session: Option<String>,
    selected_target: Option<String>,
    search: String,
    live_follow: bool,
    show_inspector: bool,
    selected_entry: Option<usize>,
    log_scroll_id: iced_widget::Id,

    // Crash bundles tab
    bundles: Vec<CrashBundleSummary>,
    selected_bundle_id: Option<String>,
    selected_bundle_detail: Option<CrashBundleDetail>,
    open_sections: [bool; 5],

    // Retention tab
    retention: RetentionConfig,
    retention_dirty: bool,
    stats: StorageStats,
}

impl LogsApp {
    fn level_index(level: LogLevel) -> usize {
        match level {
            LogLevel::Error => 0,
            LogLevel::Warn => 1,
            LogLevel::Info => 2,
            LogLevel::Debug => 3,
            LogLevel::Trace => 4,
        }
    }

    fn section_index(section: BundleSection) -> usize {
        match section {
            BundleSection::Manifest => 0,
            BundleSection::Events => 1,
            BundleSection::CompositorLog => 2,
            BundleSection::KernelJournal => 3,
            BundleSection::UserJournal => 4,
        }
    }

    fn current_query(&self) -> LogQuery {
        let levels: Vec<LogLevel> = LEVELS.into_iter().filter(|&lvl| self.enabled_levels[Self::level_index(lvl)]).collect();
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

    fn load_logs_task(&mut self) -> Task<Message> {
        self.loading_logs = true;
        let query = self.current_query();
        Task::perform(
            tokio::task::spawn_blocking(move || ipc::fetch_logs(&query)),
            |res| Message::LogsLoaded(res.map_err(|err| err.to_string())),
        )
    }

    fn load_sessions_task() -> Task<Message> {
        Task::perform(
            tokio::task::spawn_blocking(ipc::fetch_sessions),
            |res| Message::SessionsLoaded(res.map_err(|err| err.to_string())),
        )
    }

    fn load_bundles_task(&mut self) -> Task<Message> {
        self.loading_bundles = true;
        Task::perform(
            tokio::task::spawn_blocking(ipc::fetch_bundles),
            |res| Message::BundlesLoaded(res.map_err(|err| err.to_string())),
        )
    }

    fn load_bundle_detail_task(id: String) -> Task<Message> {
        let id_for_msg = id.clone();
        Task::perform(
            tokio::task::spawn_blocking(move || ipc::fetch_bundle_detail(&id)),
            move |res| Message::BundleDetailLoaded(id_for_msg, res.unwrap_or_else(|err| Err(err.to_string()))),
        )
    }

    fn load_retention_task() -> Task<Message> {
        Task::perform(
            tokio::task::spawn_blocking(ipc::fetch_retention),
            |res| Message::RetentionLoaded(res.map_err(|err| err.to_string())),
        )
    }

    fn selected_bundle(&self) -> Option<&CrashBundleSummary> {
        let id = self.selected_bundle_id.as_deref()?;
        self.bundles.iter().find(|b| b.id == id)
    }

    fn available_targets(&self) -> Vec<String> {
        let mut set = BTreeSet::new();
        for preset in ["glide::gpu", "glide::state", "glide::logging", "smithay::backend::drm", "kernel"] {
            set.insert(preset.to_string());
        }
        for entry in &self.entries {
            if !entry.target.is_empty() {
                set.insert(entry.target.clone());
            }
        }
        let mut list = vec![String::from(ALL_TARGETS_LABEL)];
        list.extend(set);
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

    fn view_logs_tab<'a>(&'a self, shell: &'a Shell<Message>) -> Element<'a, Message> {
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
            let on = self.enabled_levels[Self::level_index(level)];
            r.push(ui::chip(paint, level.as_str(), on, Some(Message::ToggleLevel(level))))
        });

        let session_options = self.available_sessions();
        let selected_session = Some(self.selected_session.clone().unwrap_or_else(|| String::from(ALL_SESSIONS_LABEL)));
        let session_picker = container(ui::dropdown_compact(
            paint,
            session_options,
            selected_session,
            Message::SelectSession,
            170.0,
        ))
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

    fn view_bundles_tab<'a>(&'a self, shell: &'a Shell<Message>) -> Element<'a, Message> {
        let paint = shell.paint();
        let mut sidebar_items: Vec<Element<'a, Message>> = vec![
            container(
                row![
                    ui::glyph_button(
                        paint,
                        Icon::Plus,
                        shell.t("Створити знімок", "Capture Now"),
                        Tone::Tonal,
                        ui::Size::Small,
                        (!self.creating_bundle && self.daemon_connected).then_some(Message::CreateCrashBundle),
                    ),
                    Space::new().width(Fill),
                    ui::icon_button(
                        paint,
                        Icon::Refresh,
                        shell.t("Оновити список", "Refresh bundles"),
                        Some(Message::Refresh),
                        false,
                    ),
                ]
                .align_y(Alignment::Center),
            )
            .padding(Padding { top: SP1, right: SP1, bottom: SP2, left: SP1 })
            .into(),
        ];

        for bundle in &self.bundles {
            let selected = self.selected_bundle_id.as_deref() == Some(bundle.id.as_str());
            let item = SidebarItem::new(paint, bundle.id.clone())
                .tinted(Icon::Warning, paint.danger())
                .selected(selected)
                .current(selected)
                .on_press(Some(Message::SelectBundle(bundle.id.clone())));
            sidebar_items.push(item.into());
        }

        let left = ui::sidebar(paint, 260.0, sidebar_items);
        let right = self.view_bundle_detail(shell);
        row![left, ui::vertical_separator(paint), container(right).width(Fill).height(Fill)].height(Fill).into()
    }

    fn view_bundle_detail<'a>(&'a self, shell: &'a Shell<Message>) -> Element<'a, Message> {
        let paint = shell.paint();
        if self.loading_bundles && self.bundles.is_empty() {
            return container(ui::busy_label(paint, shell.t("Пошук звітів про збої…", "Scanning crash bundles…")))
                .center(Fill)
                .into();
        }
        let Some(bundle) = self.selected_bundle() else {
            return ui::empty_state(
                paint,
                Icon::Shield,
                shell.t("Звітів про збої немає", "No crash bundles found"),
                shell.t(
                    "Коли станеться помилка композитора або GPU, звіт автоматично збережеться у /var/log/glide/crash-bundles та ~/.local/state/glide/crash-bundles.",
                    "Crash bundles are persisted automatically to /var/log/glide/crash-bundles and ~/.local/state/glide/crash-bundles on compositor or GPU errors.",
                ),
                self.daemon_connected.then(|| {
                    ui::primary(
                        paint,
                        shell.t("Створити діагностичний знімок", "Capture Diagnostic Bundle"),
                        Message::CreateCrashBundle,
                    )
                }),
            );
        };

        let export_action: Element<'a, Message> = if self.exporting {
            ui::busy_label(paint, shell.t("Експорт…", "Exporting…"))
        } else {
            ui::glyph_button(
                paint,
                Icon::Folder,
                shell.t("Експортувати на USB…", "Export to USB…"),
                Tone::Accent,
                ui::Size::Medium,
                Some(Message::StartExportBundle),
            )
        };

        let banner = ui::noted_banner(
            paint,
            Severity::Danger,
            Icon::Warning,
            &bundle.id,
            &format!("{} · {}", bundle.reason, bundle.created_at_iso),
            vec![export_action],
        );

        let facts = ui::fact_grid(
            paint,
            vec![
                (shell.t("Версія Glide", "Glide Version").to_string(), bundle.version.clone().unwrap_or_else(|| String::from("—"))),
                (shell.t("Ядро", "Kernel").to_string(), bundle.kernel.clone().unwrap_or_else(|| String::from("—"))),
                (shell.t("GPU", "GPU").to_string(), bundle.gpu_summary.clone().unwrap_or_else(|| String::from("—"))),
                (shell.t("Сесія", "Session").to_string(), bundle.session_id.clone().unwrap_or_else(|| String::from("—"))),
                (shell.t("Розмір", "Size").to_string(), export::format_bytes(bundle.total_bytes)),
                (shell.t("Шлях", "Location").to_string(), bundle.dir_path.clone()),
            ],
            3,
        );

        let mut content = column![banner, facts].spacing(SP4).padding(SP5).width(Fill);

        if let Some(ref detail) = self.selected_bundle_detail
            && detail.summary.id == bundle.id
        {
            let sections: [(BundleSection, &str, &str); 5] = [
                (BundleSection::Manifest, "manifest.json", &detail.manifest_json),
                (BundleSection::Events, "compositor.events.jsonl", &detail.compositor_events_tail),
                (BundleSection::CompositorLog, "compositor.log", &detail.compositor_log_tail),
                (BundleSection::KernelJournal, "journal-kernel.txt", &detail.journal_kernel_tail),
                (BundleSection::UserJournal, "journal-user.json", &detail.journal_user_tail),
            ];
            let mono = TextStyle { size_px: 11.5, line_height_px: 17.0, tabular: true, ..TextStyle::BODY };
            for (kind, title, body) in sections {
                let open = self.open_sections[Self::section_index(kind)];
                let display_body = if body.trim().is_empty() {
                    shell.t("(файл порожній або відсутній у цьому звіті)", "(empty or not present in this bundle)")
                } else {
                    body
                };
                let block = ui::code_block(
                    paint,
                    text(display_body, mono).font(TABULAR).wrapping(Wrapping::None),
                    SP3,
                );
                content = content.push(ui::expander(paint, title, open, Message::ToggleBundleSection(kind), block));
            }
        } else {
            content = content.push(ui::busy_label(paint, shell.t("Завантаження вмісту звіту…", "Loading bundle contents…")));
        }

        ui::scrollable(paint, content).height(Fill).width(Fill).into()
    }

    fn view_retention_usage<'a>(&'a self, shell: &'a Shell<Message>) -> Element<'a, Message> {
        let paint = shell.paint();
        let budget_bytes = self.retention.max_size_mb.max(1) * 1024 * 1024;
        let denom = self.stats.total_bytes.max(budget_bytes).max(1) as f32;

        let usage = ui::usage_card(
            paint,
            shell.t("Використання сховища журналів", "Log Storage Usage"),
            format!(
                "{} / {}",
                export::format_bytes(self.stats.total_bytes),
                if self.retention.retain_all {
                    shell.t("Без обмежень", "Unlimited").to_string()
                } else {
                    export::format_bytes(budget_bytes)
                }
            ),
            vec![
                (
                    self.stats.db_bytes as f32 / denom,
                    paint.acc_bg(),
                    shell.t("Індекс (SQLite)", "Indexed DB").to_string(),
                    export::format_bytes(self.stats.db_bytes),
                ),
                (
                    self.stats.archive_bytes as f32 / denom,
                    paint.ok(),
                    shell.t("Архіви", "Archives").to_string(),
                    format!("{} ({})", export::format_bytes(self.stats.archive_bytes), self.stats.archive_count),
                ),
                (
                    self.stats.crash_bundle_bytes as f32 / denom,
                    paint.danger(),
                    shell.t("Звіти про збої", "Crash Bundles").to_string(),
                    format!(
                        "{} ({})",
                        export::format_bytes(self.stats.crash_bundle_bytes),
                        self.stats.crash_bundle_count
                    ),
                ),
            ],
        );

        let stats_grid = ui::card(
            paint,
            ui::kv_grid(
                paint,
                vec![
                    Fact::new(shell.t("Усього записів", "Total Entries"), self.stats.total_entries.to_string()).mono(),
                    Fact::new(shell.t("Сесій", "Sessions"), self.stats.total_sessions.to_string()).mono(),
                    Fact::new(shell.t("Помилок (ERROR)", "Errors"), self.stats.error_entries.to_string()).mono(),
                    Fact::new(shell.t("Попереджень (WARN)", "Warnings"), self.stats.warn_entries.to_string()).mono(),
                ],
                4,
            ),
        );

        column![usage, stats_grid].spacing(SP4).width(Fill).into()
    }

    fn view_retention_policy<'a>(&'a self, shell: &'a Shell<Message>) -> Element<'a, Message> {
        let paint = shell.paint();
        let (prev_days, next_days) = neighbors_u32(DAY_STEPS, self.retention.max_days);
        let (prev_mb, next_mb) = neighbors_u64(SIZE_STEPS_MB, self.retention.max_size_mb);
        let (prev_keep, next_keep) = neighbors_u32(BUNDLE_KEEP_STEPS, self.retention.crash_bundle_keep);

        let policy_rows = vec![
            ui::switch_row(
                paint,
                shell.t("Зберігати всі журнали Glide", "Retain all Glide logs"),
                Some(shell.t(
                    "Не видаляти старі журнали та архіви автоматично (повна історія).",
                    "Keep all historical Glide logs and compressed archives without automatic deletion.",
                )),
                self.retention.retain_all,
                Some(Message::SetRetainAll),
            ),
            ui::list_row(
                paint,
                shell.t("Максимум днів зберігання", "Maximum retention (days)"),
                Some(shell.t(
                    "Використовується, коли вимкнено повне зберігання або під час ручного очищення.",
                    "Applied when full retention is off or when running manual pruning.",
                )),
                ui::stepper(paint, self.retention.max_days, prev_days, next_days, Message::SetMaxDays),
            ),
            ui::list_row(
                paint,
                shell.t("Максимальний обсяг (МіБ)", "Maximum storage budget (MiB)"),
                Some(shell.t(
                    "Граничний розмір індексу й архівів журналів на диску.",
                    "Disk budget for indexed logs and rotated archives.",
                )),
                ui::stepper(paint, self.retention.max_size_mb, prev_mb, next_mb, Message::SetMaxSizeMb),
            ),
            ui::list_row(
                paint,
                shell.t("Кількість звітів про збої", "Crash bundles to keep"),
                Some(shell.t(
                    "Скільки останніх звітів про збої зберігати під час очищення.",
                    "How many recent crash bundles to retain per directory during pruning.",
                )),
                ui::stepper(paint, self.retention.crash_bundle_keep, prev_keep, next_keep, Message::SetBundleKeep),
            ),
        ];

        ui::section(paint, shell.t("Політика зберігання", "Retention Policy"), ui::list(paint, policy_rows))
    }

    fn view_retention_tab<'a>(&'a self, shell: &'a Shell<Message>) -> Element<'a, Message> {
        let paint = shell.paint();
        let save_button = if self.saving_retention {
            ui::busy_label(paint, shell.t("Збереження…", "Saving…"))
        } else {
            ui::button(
                paint,
                shell.t("Зберегти налаштування", "Save Settings"),
                Tone::Accent,
                self.retention_dirty.then_some(Message::SaveRetention),
            )
        };

        let prune_button = if self.pruning {
            ui::busy_label(paint, shell.t("Очищення…", "Pruning…"))
        } else {
            ui::button(
                paint,
                shell.t("Очистити старі журнали…", "Prune Old Logs…"),
                Tone::Danger,
                self.daemon_connected.then_some(Message::AskPrune),
            )
        };

        let actions = row![prune_button, Space::new().width(Fill), save_button]
            .spacing(SP2)
            .align_y(Alignment::Center);

        let mut body = column![
            self.view_retention_usage(shell),
            self.view_retention_policy(shell),
            actions,
        ]
        .spacing(SP4)
        .padding(SP5)
        .max_width(820)
        .width(Fill);

        if !self.daemon_connected {
            body = column![
                ui::noted_banner(
                    paint,
                    Severity::Warn,
                    Icon::Server,
                    shell.t("Служба glide-logd не запущена", "glide-logd daemon is offline"),
                    shell.t(
                        "Налаштування зберігання будуть записані на диск і застосуються після запуску glide-logd.",
                        "Retention settings will be saved to disk and picked up when glide-logd starts.",
                    ),
                    vec![],
                ),
                body,
            ]
            .spacing(SP2)
            .padding(Padding { top: SP4, right: SP5, bottom: 0.0, left: SP5 })
            .max_width(820)
            .width(Fill);
        }

        ui::scrollable(paint, container(body).center_x(Fill)).height(Fill).width(Fill).into()
    }
}

impl App for LogsApp {
    type Message = Message;

    fn new(_shell: &mut Shell<Message>) -> (Self, Task<Message>) {
        let mut app = Self {
            tab: Tab::Logs,
            daemon_connected: false,
            from_daemon: false,
            loading_logs: false,
            loading_bundles: false,
            exporting: false,
            pruning: false,
            creating_bundle: false,
            saving_retention: false,
            entries: Vec::new(),
            total_matched: 0,
            enabled_levels: [true, true, true, true, false],
            sessions: Vec::new(),
            selected_session: None,
            selected_target: None,
            search: String::new(),
            live_follow: true,
            show_inspector: true,
            selected_entry: None,
            log_scroll_id: iced_widget::Id::unique(),
            bundles: Vec::new(),
            selected_bundle_id: None,
            selected_bundle_detail: None,
            open_sections: [true, true, false, true, false],
            retention: RetentionConfig::default(),
            retention_dirty: false,
            stats: StorageStats::default(),
        };

        let task = Task::batch([
            app.load_logs_task(),
            Self::load_sessions_task(),
            app.load_bundles_task(),
            Self::load_retention_task(),
        ]);
        (app, task)
    }

    fn title(&self, shell: &Shell<Message>) -> String {
        shell.t("Журнали Glide", "Glide Logs").to_string()
    }

    fn subtitle(&self, shell: &Shell<Message>) -> Option<String> {
        let mode = if self.daemon_connected {
            shell.t("Наживо", "Live")
        } else if self.from_daemon {
            shell.t("Кеш", "Cached")
        } else {
            shell.t("Офлайн (диск)", "Offline (disk)")
        };
        Some(format!("{mode} · {} {}", self.entries.len(), shell.t("записів", "entries")))
    }

    #[allow(clippy::too_many_lines)]
    fn update(&mut self, message: Message, shell: &mut Shell<Message>) -> Task<Message> {
        match message {
            Message::SelectTab(tab) => {
                self.tab = tab;
                match tab {
                    Tab::CrashBundles => return self.load_bundles_task(),
                    Tab::Retention => return Self::load_retention_task(),
                    Tab::Logs => {}
                }
            }
            Message::Refresh => {
                return Task::batch([
                    self.load_logs_task(),
                    Self::load_sessions_task(),
                    self.load_bundles_task(),
                    Self::load_retention_task(),
                ]);
            }
            Message::Stream(event) => match event {
                StreamEvent::Connected => {
                    self.daemon_connected = true;
                    return Task::batch([
                        self.load_logs_task(),
                        Self::load_sessions_task(),
                        Self::load_retention_task(),
                    ]);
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
                    self.total_matched = self.total_matched.saturating_add(1);
                    if self.live_follow && self.tab == Tab::Logs {
                        return iced::widget::operation::snap_to_end(self.log_scroll_id.clone());
                    }
                }
            },
            Message::LogsLoaded(result) => {
                self.loading_logs = false;
                match result {
                    Ok(snapshot) => {
                        self.entries = snapshot.entries;
                        self.total_matched = snapshot.total_matched;
                        self.from_daemon = snapshot.from_daemon;
                        self.selected_entry = None;
                        if self.live_follow && self.tab == Tab::Logs {
                            return iced::widget::operation::snap_to_end(self.log_scroll_id.clone());
                        }
                    }
                    Err(err) => shell.toast(format!("{}: {err}", shell.t("Помилка журналів", "Log error"))),
                }
            }
            Message::SessionsLoaded(result) => {
                if let Ok((sessions, from_daemon)) = result {
                    self.sessions = sessions;
                    self.from_daemon |= from_daemon;
                }
            }
            Message::BundlesLoaded(result) => {
                self.loading_bundles = false;
                match result {
                    Ok((bundles, _)) => {
                        self.bundles = bundles;
                        let keep = self
                            .selected_bundle_id
                            .as_ref()
                            .is_some_and(|id| self.bundles.iter().any(|b| b.id == *id));
                        if !keep {
                            self.selected_bundle_id = self.bundles.first().map(|b| b.id.clone());
                            self.selected_bundle_detail = None;
                        }
                        if let Some(id) = self.selected_bundle_id.clone() {
                            return Self::load_bundle_detail_task(id);
                        }
                    }
                    Err(err) => shell.toast(format!("{}: {err}", shell.t("Помилка звітів", "Bundle error"))),
                }
            }
            Message::BundleDetailLoaded(id, result) => {
                if self.selected_bundle_id.as_deref() == Some(id.as_str()) {
                    match result {
                        Ok(detail) => self.selected_bundle_detail = Some(detail),
                        Err(err) => shell.toast(format!("{}: {err}", shell.t("Помилка читання звіту", "Read failed"))),
                    }
                }
            }
            Message::RetentionLoaded(result) => {
                if let Ok(snapshot) = result {
                    if !self.retention_dirty {
                        self.retention = snapshot.config;
                    }
                    self.stats = snapshot.stats;
                    self.from_daemon |= snapshot.from_daemon;
                }
            }
            Message::RetentionSaved(result) => {
                self.saving_retention = false;
                match result {
                    Ok(snapshot) => {
                        self.retention = snapshot.config;
                        self.stats = snapshot.stats;
                        self.retention_dirty = false;
                        shell.toast(shell.t("Налаштування зберігання оновлено", "Retention settings saved"));
                    }
                    Err(err) => shell.toast(format!("{}: {err}", shell.t("Помилка збереження", "Save failed"))),
                }
            }
            Message::ToggleLevel(level) => {
                let idx = Self::level_index(level);
                self.enabled_levels[idx] = !self.enabled_levels[idx];
                return self.load_logs_task();
            }
            Message::SelectSession(choice) => {
                self.selected_session = (choice != ALL_SESSIONS_LABEL).then_some(choice);
                return self.load_logs_task();
            }
            Message::SelectTarget(choice) => {
                self.selected_target = (choice != ALL_TARGETS_LABEL).then_some(choice);
                return self.load_logs_task();
            }
            Message::SearchChanged(value) => {
                self.search = value;
            }
            Message::ClearSearch => {
                self.search.clear();
            }
            Message::ToggleLiveFollow(on) => {
                self.live_follow = on;
                if on && self.tab == Tab::Logs {
                    return iced::widget::operation::snap_to_end(self.log_scroll_id.clone());
                }
            }
            Message::ToggleInspector => {
                self.show_inspector = !self.show_inspector;
            }
            Message::SelectLogEntry(idx) => {
                self.selected_entry = Some(idx);
                self.show_inspector = true;
            }
            Message::ClearLogsView => {
                self.entries.clear();
                self.selected_entry = None;
            }
            Message::SelectBundle(id) => {
                if self.selected_bundle_id.as_deref() != Some(id.as_str()) {
                    self.selected_bundle_id = Some(id.clone());
                    self.selected_bundle_detail = None;
                    return Self::load_bundle_detail_task(id);
                }
            }
            Message::ToggleBundleSection(section) => {
                let idx = Self::section_index(section);
                self.open_sections[idx] = !self.open_sections[idx];
            }
            Message::CreateCrashBundle => {
                self.creating_bundle = true;
                return Task::perform(
                    tokio::task::spawn_blocking(|| ipc::create_bundle(String::from("manual snapshot from glide-logs"))),
                    |res| Message::CrashBundleCreated(res.unwrap_or_else(|err| Err(err.to_string()))),
                );
            }
            Message::CrashBundleCreated(result) => {
                self.creating_bundle = false;
                match result {
                    Ok(summary) => {
                        self.selected_bundle_id = Some(summary.id.clone());
                        shell.toast(format!("{}: {}", shell.t("Створено звіт", "Created bundle"), summary.id));
                        return self.load_bundles_task();
                    }
                    Err(err) => shell.toast(format!("{}: {err}", shell.t("Не вдалося створити звіт", "Capture failed"))),
                }
            }
            Message::StartExportBundle => {
                if self.selected_bundle().is_none() || self.exporting {
                    return Task::none();
                }
                let ask = Ask {
                    purpose: Purpose::Folder,
                    title: shell.t("Вибрати папку для експорту (USB)", "Choose Export Folder (USB)").to_string(),
                    accept: shell.t("Експортувати сюди", "Export Here").to_string(),
                    name: None,
                    folder: export::default_export_folder(),
                };
                return Task::perform(glide_sdk::chooser::spawn(ask), |chosen| {
                    Message::ExportFolderChosen(chosen.unwrap_or(Chosen::Cancelled))
                });
            }
            Message::ExportFolderChosen(chosen) => match chosen {
                Chosen::Paths(paths) => {
                    let Some(dest_parent) = paths.into_iter().next() else {
                        return Task::none();
                    };
                    let Some(bundle) = self.selected_bundle().cloned() else {
                        return Task::none();
                    };
                    self.exporting = true;
                    return Task::perform(
                        tokio::task::spawn_blocking(move || {
                            let src = PathBuf::from(&bundle.dir_path);
                            let archive = bundle.archive_path.as_deref().map(PathBuf::from);
                            export::export_bundle(&src, archive.as_deref(), &dest_parent, &bundle.id)
                        }),
                        |res| Message::ExportFinished(res.unwrap_or_else(|err| Err(err.to_string()))),
                    );
                }
                Chosen::Cancelled => {}
                Chosen::Failed(err) => {
                    shell.toast(format!("{}: {err}", shell.t("Не вдалося відкрити вибір папки", "Chooser failed")));
                }
            },
            Message::ExportFinished(result) => {
                self.exporting = false;
                match result {
                    Ok(summary) => {
                        let text = format!(
                            "{} ({}, {} {})",
                            shell.t("Звіт експортовано", "Crash bundle exported"),
                            export::format_bytes(summary.bytes_copied),
                            summary.files_copied,
                            shell.t("файлів", "files"),
                        );
                        shell.toast_with(
                            text,
                            shell.t("Показати у Файлах", "Show in Files"),
                            Message::RevealExport(summary.destination),
                        );
                    }
                    Err(err) => shell.toast(format!("{}: {err}", shell.t("Помилка експорту", "Export failed"))),
                }
            }
            Message::RevealExport(dest) => {
                if let Err(err) = glide_sdk::system::reveal(&dest, crate::APP_ID) {
                    shell.toast(format!("{}: {err}", shell.t("Не вдалося відкрити теку", "Reveal failed")));
                }
            }
            Message::SetRetainAll(on) => {
                self.retention.retain_all = on;
                self.retention_dirty = true;
            }
            Message::SetMaxDays(days) => {
                self.retention.max_days = days;
                self.retention_dirty = true;
            }
            Message::SetMaxSizeMb(mb) => {
                self.retention.max_size_mb = mb;
                self.retention_dirty = true;
            }
            Message::SetBundleKeep(keep) => {
                self.retention.crash_bundle_keep = keep;
                self.retention_dirty = true;
            }
            Message::SaveRetention => {
                self.saving_retention = true;
                let config = self.retention.clone();
                return Task::perform(
                    tokio::task::spawn_blocking(move || ipc::save_retention(config)),
                    |res| Message::RetentionSaved(res.unwrap_or_else(|err| Err(err.to_string()))),
                );
            }
            Message::AskPrune => {
                let body = format!(
                    "{} {} {} / {} MiB.",
                    shell.t(
                        "Буде видалено старі індексовані журнали та архіви понад ліміт:",
                        "This will permanently prune indexed logs and archives exceeding:"
                    ),
                    self.retention.max_days,
                    shell.t("днів", "days"),
                    self.retention.max_size_mb,
                );
                shell.dialog(
                    Dialog::new(shell.t("Очистити старі журнали?", "Prune old logs?"), body)
                        .choice(shell.t("Очистити", "Prune"), Tone::Danger, Message::ConfirmPrune)
                        .cancel(shell.t("Скасувати", "Cancel")),
                );
            }
            Message::ConfirmPrune => {
                self.pruning = true;
                let days = self.retention.max_days;
                let size_mb = self.retention.max_size_mb;
                return Task::perform(
                    tokio::task::spawn_blocking(move || ipc::prune_now(days, size_mb)),
                    |res| Message::PruneFinished(res.unwrap_or_else(|err| Err(err.to_string()))),
                );
            }
            Message::PruneFinished(result) => {
                self.pruning = false;
                match result {
                    Ok(outcome) => {
                        self.stats = outcome.stats;
                        shell.toast(format!(
                            "{}: {} {} / {} {} ({})",
                            shell.t("Очищено", "Pruned"),
                            outcome.removed_entries,
                            shell.t("записів", "entries"),
                            outcome.removed_archives,
                            shell.t("архівів", "archives"),
                            export::format_bytes(outcome.freed_bytes),
                        ));
                        return self.load_logs_task();
                    }
                    Err(err) => shell.toast(format!("{}: {err}", shell.t("Помилка очищення", "Prune failed"))),
                }
            }
            Message::Quit => shell.exit(),
        }
        Task::none()
    }

    fn view<'a>(&'a self, shell: &'a Shell<Message>) -> Element<'a, Message> {
        let paint = shell.paint();
        let tab_options = [
            (Tab::Logs, shell.t("Журнали", "Logs")),
            (Tab::CrashBundles, shell.t("Звіти про збої", "Crash Bundles")),
            (Tab::Retention, shell.t("Зберігання", "Retention")),
        ];
        let tabs = container(ui::tabs(paint, &tab_options, self.tab, Message::SelectTab))
            .padding(Padding::from([0.0, SP4]))
            .width(Fill);

        let body = match self.tab {
            Tab::Logs => self.view_logs_tab(shell),
            Tab::CrashBundles => self.view_bundles_tab(shell),
            Tab::Retention => self.view_retention_tab(shell),
        };

        column![tabs, body].width(Fill).height(Fill).into()
    }

    fn menus(&self, shell: &Shell<Message>) -> Vec<Menu<Message>> {
        let has_bundle = self.selected_bundle().is_some();
        vec![
            Menu::new(
                shell.t("Файл", "File"),
                vec![
                    Item::action(shell.t("Оновити", "Refresh"), Message::Refresh).shortcut("Ctrl+R"),
                    Item::action(shell.t("Створити звіт про збій", "Capture Crash Bundle"), Message::CreateCrashBundle)
                        .enabled(self.daemon_connected && !self.creating_bundle),
                    Item::action(shell.t("Експортувати звіт на USB…", "Export Bundle to USB…"), Message::StartExportBundle)
                        .shortcut("Ctrl+E")
                        .enabled(has_bundle && !self.exporting),
                    Item::separator(),
                    Item::action(shell.t("Вийти", "Quit"), Message::Quit).shortcut("Ctrl+Q"),
                ],
            ),
            Menu::new(
                shell.t("Вигляд", "View"),
                vec![
                    Item::action(shell.t("Журнали", "Logs"), Message::SelectTab(Tab::Logs))
                        .shortcut("Ctrl+1")
                        .checked(self.tab == Tab::Logs),
                    Item::action(shell.t("Звіти про збої", "Crash Bundles"), Message::SelectTab(Tab::CrashBundles))
                        .shortcut("Ctrl+2")
                        .checked(self.tab == Tab::CrashBundles),
                    Item::action(shell.t("Зберігання", "Retention"), Message::SelectTab(Tab::Retention))
                        .shortcut("Ctrl+3")
                        .checked(self.tab == Tab::Retention),
                    Item::separator(),
                    Item::action(shell.t("Слідкувати за журналом", "Live Follow"), Message::ToggleLiveFollow(!self.live_follow))
                        .shortcut("Ctrl+L")
                        .checked(self.live_follow),
                    Item::action(shell.t("Інспектор запису", "Entry Inspector"), Message::ToggleInspector)
                        .shortcut("Ctrl+I")
                        .checked(self.show_inspector),
                    Item::action(shell.t("Очистити поточний буфер", "Clear Log Buffer"), Message::ClearLogsView),
                ],
            ),
        ]
    }

    fn toolbar<'a>(&'a self, shell: &'a Shell<Message>) -> Vec<Element<'a, Message>> {
        let paint = shell.paint();
        let status = if self.daemon_connected {
            ui::status_badge(paint, shell.t("glide-logd", "glide-logd"), Severity::Ok)
        } else {
            ui::status_badge(paint, shell.t("Офлайн", "Offline"), Severity::Warn)
        };
        let mut items = vec![
            status,
            ui::icon_button(paint, Icon::Refresh, shell.t("Оновити", "Refresh"), Some(Message::Refresh), false),
        ];
        if self.tab == Tab::Logs {
            items.push(ui::icon_button(
                paint,
                Icon::Inspector,
                shell.t("Інспектор", "Inspector"),
                Some(Message::ToggleInspector),
                self.show_inspector,
            ));
        }
        items
    }

    fn subscription(&self) -> Subscription<Message> {
        Subscription::run(ipc::stream_logs).map(Message::Stream)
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
    ts_iso
        .split_once('T')
        .map_or(ts_iso, |(_, time)| time.trim_end_matches('Z'))
}

fn neighbors_u32(steps: &[u32], current: u32) -> (Option<u32>, Option<u32>) {
    let prev = steps.iter().copied().rev().find(|&v| v < current);
    let next = steps.iter().copied().find(|&v| v > current);
    (prev, next)
}

fn neighbors_u64(steps: &[u64], current: u64) -> (Option<u64>, Option<u64>) {
    let prev = steps.iter().copied().rev().find(|&v| v < current);
    let next = steps.iter().copied().find(|&v| v > current);
    (prev, next)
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
    fn stepper_neighbors_find_prev_and_next() {
        assert_eq!(neighbors_u32(DAY_STEPS, 7), (None, Some(14)));
        assert_eq!(neighbors_u32(DAY_STEPS, 30), (Some(14), Some(60)));
        assert_eq!(neighbors_u32(DAY_STEPS, 365), (Some(180), None));
        assert_eq!(neighbors_u64(SIZE_STEPS_MB, 1024), (Some(512), Some(2048)));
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
