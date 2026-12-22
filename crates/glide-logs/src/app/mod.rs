mod bundles;
mod logs;
mod retention;

use std::path::PathBuf;

use glide_log_ipc::{
    CrashBundleDetail, CrashBundleSummary, LogEntry, LogLevel, RetentionConfig, SessionInfo, StorageStats,
};
use glide_sdk::chooser::Chosen;
use glide_sdk::iced::widget::{self as iced_widget, column};
use glide_sdk::prelude::*;
use glide_sdk::widget as ui;

use crate::export::ExportSummary;
use crate::ipc::{self, LogsSnapshot, PruneOutcome, RetentionSnapshot, StreamEvent};

const ALL_SESSIONS_LABEL: &str = "All sessions";
const ALL_TARGETS_LABEL: &str = "All targets";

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
    fn load_all(&mut self) -> Task<Message> {
        Task::batch([self.load_logs_task(), load_sessions_task(), self.load_bundles_task(), load_retention_task()])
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

        let task = app.load_all();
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

    fn update(&mut self, message: Message, shell: &mut Shell<Message>) -> Task<Message> {
        match message {
            Message::SelectTab(tab) => {
                self.tab = tab;
                match tab {
                    Tab::CrashBundles => return self.load_bundles_task(),
                    Tab::Retention => return load_retention_task(),
                    Tab::Logs => {}
                }
            }
            Message::Refresh => return self.load_all(),
            Message::Stream(event) => return self.on_stream(event),
            Message::LogsLoaded(result) => return self.logs_loaded(result, shell),
            Message::SessionsLoaded(result) => {
                if let Ok((sessions, from_daemon)) = result {
                    self.sessions = sessions;
                    self.from_daemon |= from_daemon;
                }
            }
            Message::BundlesLoaded(result) => return self.bundles_loaded(result, shell),
            Message::BundleDetailLoaded(id, result) => self.bundle_detail_loaded(&id, result, shell),
            Message::RetentionLoaded(result) => {
                if let Ok(snapshot) = result {
                    self.retention_loaded(snapshot);
                }
            }
            Message::RetentionSaved(result) => self.retention_saved(result, shell),
            Message::ToggleLevel(level) => return self.toggle_level(level),
            Message::SelectSession(choice) => {
                self.selected_session = (choice != ALL_SESSIONS_LABEL).then_some(choice);
                return self.load_logs_task();
            }
            Message::SelectTarget(choice) => {
                self.selected_target = (choice != ALL_TARGETS_LABEL).then_some(choice);
                return self.load_logs_task();
            }
            Message::SearchChanged(value) => self.search = value,
            Message::ClearSearch => self.search.clear(),
            Message::ToggleLiveFollow(on) => return self.set_live_follow(on),
            Message::ToggleInspector => self.show_inspector = !self.show_inspector,
            Message::SelectLogEntry(idx) => {
                self.selected_entry = Some(idx);
                self.show_inspector = true;
            }
            Message::ClearLogsView => {
                self.entries.clear();
                self.selected_entry = None;
            }
            Message::SelectBundle(id) => return self.select_bundle(id),
            Message::ToggleBundleSection(section) => {
                let open = &mut self.open_sections[section as usize];
                *open = !*open;
            }
            Message::CreateCrashBundle => {
                self.creating_bundle = true;
                return background(
                    || ipc::create_bundle(String::from("manual snapshot from glide-logs")),
                    Message::CrashBundleCreated,
                );
            }
            Message::CrashBundleCreated(result) => return self.bundle_created(result, shell),
            Message::StartExportBundle => return self.choose_export_folder(shell),
            Message::ExportFolderChosen(chosen) => return self.export_folder_chosen(chosen, shell),
            Message::ExportFinished(result) => self.export_finished(result, shell),
            Message::RevealExport(dest) => {
                if let Err(err) = glide_sdk::system::reveal(&dest, crate::APP_ID) {
                    toast_error(shell, "Не вдалося відкрити теку", "Reveal failed", &err);
                }
            }
            Message::SetRetainAll(on) => self.edit_retention(|config| config.retain_all = on),
            Message::SetMaxDays(days) => self.edit_retention(|config| config.max_days = days),
            Message::SetMaxSizeMb(mb) => self.edit_retention(|config| config.max_size_mb = mb),
            Message::SetBundleKeep(keep) => self.edit_retention(|config| config.crash_bundle_keep = keep),
            Message::SaveRetention => return self.save_retention(),
            Message::AskPrune => self.ask_prune(shell),
            Message::ConfirmPrune => return self.prune(),
            Message::PruneFinished(result) => return self.prune_finished(result, shell),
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
                    Item::action(
                        shell.t("Експортувати звіт на USB…", "Export Bundle to USB…"),
                        Message::StartExportBundle,
                    )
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
                    Item::action(
                        shell.t("Слідкувати за журналом", "Live Follow"),
                        Message::ToggleLiveFollow(!self.live_follow),
                    )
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

fn load_sessions_task() -> Task<Message> {
    background(|| Ok(ipc::fetch_sessions()), Message::SessionsLoaded)
}

fn load_retention_task() -> Task<Message> {
    background(|| Ok(ipc::fetch_retention()), Message::RetentionLoaded)
}

fn background<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, String> + Send + 'static,
    done: impl FnOnce(Result<T, String>) -> Message + Send + 'static,
) -> Task<Message> {
    Task::perform(tokio::task::spawn_blocking(work), |res| done(res.unwrap_or_else(|err| Err(err.to_string()))))
}

fn toast_error(shell: &mut Shell<Message>, uk: &str, en: &str, err: &impl std::fmt::Display) {
    shell.toast(format!("{}: {err}", shell.t(uk, en)));
}
