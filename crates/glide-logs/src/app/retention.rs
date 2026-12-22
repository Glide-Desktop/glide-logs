use glide_log_ipc::RetentionConfig;
use glide_sdk::iced::widget::{column, row};
use glide_sdk::prelude::*;
use glide_sdk::widget::{self as ui, Fact};

use super::{LogsApp, Message, background, toast_error};
use crate::export;
use crate::ipc::{self, PruneOutcome, RetentionSnapshot};

const DAY_STEPS: &[u32] = &[7, 14, 30, 60, 90, 180, 365];
const SIZE_STEPS_MB: &[u64] = &[256, 512, 1024, 2048, 4096, 8192, 16384];
const BUNDLE_KEEP_STEPS: &[u32] = &[10, 25, 50, 100, 200];

impl LogsApp {
    pub(super) fn retention_loaded(&mut self, snapshot: RetentionSnapshot) {
        if !self.retention_dirty {
            self.retention = snapshot.config;
        }
        self.stats = snapshot.stats;
        self.from_daemon |= snapshot.from_daemon;
    }

    pub(super) fn retention_saved(&mut self, result: Result<RetentionSnapshot, String>, shell: &mut Shell<Message>) {
        self.saving_retention = false;
        match result {
            Ok(snapshot) => {
                self.retention = snapshot.config;
                self.stats = snapshot.stats;
                self.retention_dirty = false;
                shell.toast(shell.t("Налаштування зберігання оновлено", "Retention settings saved"));
            }
            Err(err) => toast_error(shell, "Помилка збереження", "Save failed", &err),
        }
    }

    pub(super) fn edit_retention(&mut self, edit: impl FnOnce(&mut RetentionConfig)) {
        edit(&mut self.retention);
        self.retention_dirty = true;
    }

    pub(super) fn save_retention(&mut self) -> Task<Message> {
        self.saving_retention = true;
        let config = self.retention.clone();
        background(move || ipc::save_retention(config), Message::RetentionSaved)
    }

    pub(super) fn ask_prune(&self, shell: &mut Shell<Message>) {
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

    pub(super) fn prune(&mut self) -> Task<Message> {
        self.pruning = true;
        let days = self.retention.max_days;
        let size_mb = self.retention.max_size_mb;
        background(move || ipc::prune_now(days, size_mb), Message::PruneFinished)
    }

    pub(super) fn prune_finished(
        &mut self, result: Result<PruneOutcome, String>, shell: &mut Shell<Message>,
    ) -> Task<Message> {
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
            Err(err) => toast_error(shell, "Помилка очищення", "Prune failed", &err),
        }
        Task::none()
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

    pub(super) fn view_retention_tab<'a>(&'a self, shell: &'a Shell<Message>) -> Element<'a, Message> {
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

        let actions = row![prune_button, Space::new().width(Fill), save_button].spacing(SP2).align_y(Alignment::Center);

        let mut body = column![self.view_retention_usage(shell), self.view_retention_policy(shell), actions,]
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
    fn stepper_neighbors_find_prev_and_next() {
        assert_eq!(neighbors_u32(DAY_STEPS, 7), (None, Some(14)));
        assert_eq!(neighbors_u32(DAY_STEPS, 30), (Some(14), Some(60)));
        assert_eq!(neighbors_u32(DAY_STEPS, 365), (Some(180), None));
        assert_eq!(neighbors_u64(SIZE_STEPS_MB, 1024), (Some(512), Some(2048)));
    }
}
