use std::path::PathBuf;

use glide_log_ipc::{CrashBundleDetail, CrashBundleSummary};
use glide_sdk::chooser::{Ask, Chosen, Purpose};
use glide_sdk::glide_iced::font::TABULAR;
use glide_sdk::iced::widget::{column, row};
use glide_sdk::prelude::*;
use glide_sdk::widget::{self as ui, SidebarItem, Wrapping};

use super::{BundleSection, LogsApp, Message, background, toast_error};
use crate::export::{self, ExportSummary};
use crate::ipc;

impl LogsApp {
    pub(super) fn load_bundles_task(&mut self) -> Task<Message> {
        self.loading_bundles = true;
        background(|| Ok(ipc::fetch_bundles()), Message::BundlesLoaded)
    }

    pub(super) fn selected_bundle(&self) -> Option<&CrashBundleSummary> {
        let id = self.selected_bundle_id.as_deref()?;
        self.bundles.iter().find(|b| b.id == id)
    }

    pub(super) fn bundles_loaded(
        &mut self, result: Result<(Vec<CrashBundleSummary>, bool), String>, shell: &mut Shell<Message>,
    ) -> Task<Message> {
        self.loading_bundles = false;
        match result {
            Ok((bundles, _)) => {
                self.bundles = bundles;
                let keep = self.selected_bundle_id.as_ref().is_some_and(|id| self.bundles.iter().any(|b| b.id == *id));
                if !keep {
                    self.selected_bundle_id = self.bundles.first().map(|b| b.id.clone());
                    self.selected_bundle_detail = None;
                }
                if let Some(id) = self.selected_bundle_id.clone() {
                    return load_bundle_detail_task(id);
                }
            }
            Err(err) => toast_error(shell, "Помилка звітів", "Bundle error", &err),
        }
        Task::none()
    }

    pub(super) fn bundle_detail_loaded(
        &mut self, id: &str, result: Result<CrashBundleDetail, String>, shell: &mut Shell<Message>,
    ) {
        if self.selected_bundle_id.as_deref() == Some(id) {
            match result {
                Ok(detail) => self.selected_bundle_detail = Some(detail),
                Err(err) => toast_error(shell, "Помилка читання звіту", "Read failed", &err),
            }
        }
    }

    pub(super) fn select_bundle(&mut self, id: String) -> Task<Message> {
        if self.selected_bundle_id.as_deref() != Some(id.as_str()) {
            self.selected_bundle_id = Some(id.clone());
            self.selected_bundle_detail = None;
            return load_bundle_detail_task(id);
        }
        Task::none()
    }

    pub(super) fn bundle_created(
        &mut self, result: Result<CrashBundleSummary, String>, shell: &mut Shell<Message>,
    ) -> Task<Message> {
        self.creating_bundle = false;
        match result {
            Ok(summary) => {
                self.selected_bundle_id = Some(summary.id.clone());
                shell.toast(format!("{}: {}", shell.t("Створено звіт", "Created bundle"), summary.id));
                return self.load_bundles_task();
            }
            Err(err) => toast_error(shell, "Не вдалося створити звіт", "Capture failed", &err),
        }
        Task::none()
    }

    pub(super) fn choose_export_folder(&self, shell: &Shell<Message>) -> Task<Message> {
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
        Task::perform(glide_sdk::chooser::spawn(ask), |chosen| {
            Message::ExportFolderChosen(chosen.unwrap_or(Chosen::Cancelled))
        })
    }

    pub(super) fn export_folder_chosen(&mut self, chosen: Chosen, shell: &mut Shell<Message>) -> Task<Message> {
        match chosen {
            Chosen::Paths(paths) => {
                let Some(dest_parent) = paths.into_iter().next() else {
                    return Task::none();
                };
                let Some(bundle) = self.selected_bundle().cloned() else {
                    return Task::none();
                };
                self.exporting = true;
                return background(
                    move || {
                        let src = PathBuf::from(&bundle.dir_path);
                        let archive = bundle.archive_path.as_deref().map(PathBuf::from);
                        export::export_bundle(&src, archive.as_deref(), &dest_parent, &bundle.id)
                    },
                    Message::ExportFinished,
                );
            }
            Chosen::Cancelled => {}
            Chosen::Failed(err) => {
                toast_error(shell, "Не вдалося відкрити вибір папки", "Chooser failed", &err);
            }
        }
        Task::none()
    }

    pub(super) fn export_finished(&mut self, result: Result<ExportSummary, String>, shell: &mut Shell<Message>) {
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
            Err(err) => toast_error(shell, "Помилка експорту", "Export failed", &err),
        }
    }

    pub(super) fn view_bundles_tab<'a>(&'a self, shell: &'a Shell<Message>) -> Element<'a, Message> {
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
                (
                    shell.t("Версія Glide", "Glide Version").to_string(),
                    bundle.version.clone().unwrap_or_else(|| String::from("—")),
                ),
                (shell.t("Ядро", "Kernel").to_string(), bundle.kernel.clone().unwrap_or_else(|| String::from("—"))),
                (shell.t("GPU", "GPU").to_string(), bundle.gpu_summary.clone().unwrap_or_else(|| String::from("—"))),
                (
                    shell.t("Сесія", "Session").to_string(),
                    bundle.session_id.clone().unwrap_or_else(|| String::from("—")),
                ),
                (shell.t("Розмір", "Size").to_string(), export::format_bytes(bundle.total_bytes)),
                (shell.t("Шлях", "Location").to_string(), bundle.dir_path.clone()),
            ],
            3,
        );

        let mut content = column![banner, facts].spacing(SP4).padding(SP5).width(Fill);

        if let Some(ref detail) = self.selected_bundle_detail
            && detail.summary.id == bundle.id
        {
            content = self.view_bundle_sections(shell, detail).into_iter().fold(content, Column::push);
        } else {
            content =
                content.push(ui::busy_label(paint, shell.t("Завантаження вмісту звіту…", "Loading bundle contents…")));
        }

        ui::scrollable(paint, content).height(Fill).width(Fill).into()
    }

    fn view_bundle_sections<'a>(
        &'a self, shell: &'a Shell<Message>, detail: &'a CrashBundleDetail,
    ) -> [Element<'a, Message>; 5] {
        let paint = shell.paint();
        let sections: [(BundleSection, &str, &str); 5] = [
            (BundleSection::Manifest, "manifest.json", &detail.manifest_json),
            (BundleSection::Events, "compositor.events.jsonl", &detail.compositor_events_tail),
            (BundleSection::CompositorLog, "compositor.log", &detail.compositor_log_tail),
            (BundleSection::KernelJournal, "journal-kernel.txt", &detail.journal_kernel_tail),
            (BundleSection::UserJournal, "journal-user.json", &detail.journal_user_tail),
        ];
        let mono = TextStyle { size_px: 11.5, line_height_px: 17.0, tabular: true, ..TextStyle::BODY };
        sections.map(|(kind, title, body)| {
            let open = self.open_sections[kind as usize];
            let display_body = if body.trim().is_empty() {
                shell.t("(файл порожній або відсутній у цьому звіті)", "(empty or not present in this bundle)")
            } else {
                body
            };
            let block = ui::code_block(paint, text(display_body, mono).font(TABULAR).wrapping(Wrapping::None), SP3);
            ui::expander(paint, title, open, Message::ToggleBundleSection(kind), block)
        })
    }
}

fn load_bundle_detail_task(id: String) -> Task<Message> {
    let id_for_msg = id.clone();
    background(move || ipc::fetch_bundle_detail(&id), move |res| Message::BundleDetailLoaded(id_for_msg, res))
}
