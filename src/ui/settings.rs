//! Settings tab: LLM, mod sources, Java, backups, appearance and data
//! directory.
//!
//! Values are written through to `settings.json` on change: text fields
//! commit when they lose focus (in egui single-line edits that happens on
//! Enter *or* click-away), checkboxes commit immediately.

use eframe::egui::{self, RichText, Ui};

use std::path::Path;

use mc_manager::core::java::{self, JavaManager, ManagedRuntime};
use mc_manager::model::installation::Installation;
use mc_manager::model::Settings;

use crate::app::AppState;
use crate::theme;

const EDIT_WIDTH: f32 = 420.0;
/// Width of the label column in front of the text fields.
const LABEL_WIDTH: f32 = 190.0;

pub fn ui(state: &mut AppState, ui: &mut Ui) {
    super::pane_header(
        ui,
        "Settings",
        "Application configuration. Changes are saved automatically.",
    );
    show_status(state, ui);

    llm_section(state, ui);
    ui.add_space(16.0);
    mod_sources_section(state, ui);
    ui.add_space(16.0);
    java_section(state, ui);
    ui.add_space(16.0);
    backups_section(state, ui);
    ui.add_space(16.0);
    appearance_section(state, ui);
    ui.add_space(16.0);
    logs_section(state, ui);
    ui.add_space(16.0);
    data_section(state, ui);
}

/// "Saved." indicator and any settings error, at the top of the tab.
fn show_status(state: &AppState, ui: &mut Ui) {
    if let Some(err) = &state.settings_error {
        ui.label(RichText::new(err).color(theme::ERROR));
    }
    if state.settings_saved {
        ui.label(RichText::new("Saved.").color(theme::ACCENT));
    }
    ui.add_space(8.0);
}

/// A labeled single-line text input. Returns true when the field lost focus
/// this frame (the user pressed Enter or clicked away) — the caller then
/// commits the typed value to `settings`.
fn labeled_edit(ui: &mut Ui, label: &str, buffer: &mut String, hint: &str, password: bool) -> bool {
    ui.horizontal(|ui| {
        // A fixed label column so the fields of a section line up.
        ui.allocate_ui_with_layout(
            egui::vec2(LABEL_WIDTH, 28.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| {
                ui.set_min_width(LABEL_WIDTH);
                ui.label(RichText::new(label));
            },
        );
        let mut edit = egui::TextEdit::singleline(buffer)
            .margin(crate::theme::INPUT_MARGIN)
            .desired_width(EDIT_WIDTH)
            .hint_text(RichText::new(hint).color(theme::TEXT_WEAK));
        if password {
            edit = edit.password(true);
        }
        ui.add(edit).lost_focus()
    })
    .inner
}

fn llm_section(state: &mut AppState, ui: &mut Ui) {
    theme::BlockPanel::new().title("Local LLM").show(ui, |ui| {
        ui.label(
            RichText::new("Chat answers come from a local LLM server (Ollama-compatible).").weak(),
        );
        ui.add_space(8.0);

        // Base URL — required, so an empty commit is rejected.
        if labeled_edit(
            ui,
            "Base URL",
            &mut state.settings_edit_base_url,
            "e.g. http://localhost:11434/v1",
            false,
        ) {
            let value = state.settings_edit_base_url.trim();
            if value.is_empty() {
                state.settings_edit_base_url = state.settings.llm.base_url.clone();
            } else if value != state.settings.llm.base_url {
                state.settings.llm.base_url = value.to_string();
                state.save_settings();
            }
        }
        // API key — optional (password field; empty means "no key").
        if labeled_edit(
            ui,
            "API key (optional)",
            &mut state.settings_edit_api_key,
            "leave empty for none",
            true,
        ) {
            let value = state.settings_edit_api_key.trim();
            let next = (!value.is_empty()).then(|| value.to_string());
            if next != state.settings.llm.api_key {
                state.settings.llm.api_key = next;
                state.save_settings();
            }
        }
        // Model name — required, same rule as the base URL.
        if labeled_edit(
            ui,
            "Model",
            &mut state.settings_edit_model,
            "e.g. llama3.1:8b (\"default\" uses the server default)",
            false,
        ) {
            let value = state.settings_edit_model.trim();
            if value.is_empty() {
                state.settings_edit_model = state.settings.llm.model.clone();
            } else if value != state.settings.llm.model {
                state.settings.llm.model = value.to_string();
                state.save_settings();
            }
        }
    });
}

fn mod_sources_section(state: &mut AppState, ui: &mut Ui) {
    theme::BlockPanel::new()
        .title("Mod Sources")
        .show(ui, |ui| {
            ui.label(
                RichText::new("API keys for the mod databases used by the Library tab.").weak(),
            );
            ui.add_space(8.0);

            // CurseForge key — optional.
            if labeled_edit(
                ui,
                "CurseForge API key (optional)",
                &mut state.settings_edit_curseforge_key,
                "leave empty for none",
                true,
            ) {
                let value = state.settings_edit_curseforge_key.trim();
                let next = (!value.is_empty()).then(|| value.to_string());
                if next != state.settings.curseforge_api_key {
                    state.settings.curseforge_api_key = next;
                    state.save_settings();
                }
            }
            ui.label(
                RichText::new(
                    "Modrinth works without a key. CurseForge is only searched when a \
                     key is set.",
                )
                .weak(),
            );
        });
}

/// One managed Java runtime on the Settings page.
#[derive(Debug, Clone)]
pub struct JavaRuntimeRow {
    pub runtime: ManagedRuntime,
    /// Size on disk in bytes.
    pub size: u64,
    /// Installations whose Minecraft version runs on this runtime.
    pub used_by: Vec<String>,
}

/// The managed runtimes with their size and the installations using each
/// (an installation uses `managed_major(required)`).
pub fn java_runtime_rows(data_dir: &Path, installations: &[Installation]) -> Vec<JavaRuntimeRow> {
    let wanted: Vec<(String, u32)> = installations
        .iter()
        .filter_map(|inst| {
            super::installations::required_java(data_dir, inst)
                .map(|req| (inst.name.clone(), java::managed_major(req)))
        })
        .collect();
    JavaManager::new(data_dir)
        .list_runtimes()
        .into_iter()
        .map(|runtime| {
            let used_by = wanted
                .iter()
                .filter(|(_, major)| *major == runtime.major)
                .map(|(name, _)| name.clone())
                .collect();
            JavaRuntimeRow {
                size: runtime.size_bytes(),
                runtime,
                used_by,
            }
        })
        .collect()
}

fn java_section(state: &mut AppState, ui: &mut Ui) {
    let mut remove: Option<u32> = None;
    let mut remove_unused = false;
    theme::BlockPanel::new().title("Java").show(ui, |ui| {
        let checkbox = theme::BlockCheckbox::new(
            &mut state.settings.auto_java_download,
            "Download the right Java automatically (recommended)",
        )
        .show(ui);
        if checkbox.changed() {
            state.save_settings();
            state.java_status = None;
        }
        ui.label(
            RichText::new(
                "Each Minecraft version needs a specific Java. MC Manager downloads it \
                 (Eclipse Temurin) the first time an installation needs it and keeps one \
                 copy per Java version, shared by every installation that uses it. When \
                 this is off, the Java on your system (JAVA_HOME or PATH) is used.",
            )
            .weak(),
        );
        ui.add_space(8.0);
        if state.java_runtimes.is_empty() {
            ui.label(
                RichText::new("No Java downloaded yet — it is fetched on the first Play or server start.")
                    .weak(),
            );
        } else {
            ui.label("Installed Java runtimes:");
            for row in &state.java_runtimes {
                ui.horizontal(|ui| {
                    ui.label(RichText::new(row.runtime.label()).size(13.0));
                    let used = if row.used_by.is_empty() {
                        "not used by any installation".to_string()
                    } else {
                        format!("used by {}", row.used_by.join(", "))
                    };
                    ui.label(
                        RichText::new(format!("{} · {used}", format_size(row.size)))
                            .weak()
                            .size(12.0),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let button = theme::BlockButton::new("Remove").size(11.0).danger().show(ui);
                        let button = if row.used_by.is_empty() {
                            button.on_hover_text("Delete this Java runtime")
                        } else {
                            button.on_hover_text(
                                "Delete this Java runtime — it is downloaded again the next time one of these installations starts",
                            )
                        };
                        if button.clicked() {
                            remove = Some(row.runtime.major);
                        }
                    });
                });
            }
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                let unused = state.java_runtimes.iter().any(|r| r.used_by.is_empty());
                if theme::BlockButton::new("Remove unused")
                    .enabled(unused)
                    .show(ui)
                    .on_hover_text("Delete every Java runtime no installation needs")
                    .clicked()
                {
                    remove_unused = true;
                }
                if theme::BlockButton::new("Open folder").show(ui).clicked() {
                    let dir = state.data_dir.join(java::JAVA_DIR);
                    if let Err(err) = open_in_file_manager(&dir) {
                        state.settings_error = Some(format!("Could not open Java folder: {err}"));
                    }
                }
            });
        }
    });
    if let Some(major) = remove {
        state.remove_java_runtime(major);
    }
    if remove_unused {
        let unused: Vec<u32> = state
            .java_runtimes
            .iter()
            .filter(|r| r.used_by.is_empty())
            .map(|r| r.runtime.major)
            .collect();
        for major in unused {
            state.remove_java_runtime(major);
        }
    }
}

/// The seasonal Christmas theme: automatic (Nov 12 – Jan 1), always or off.
fn appearance_section(state: &mut AppState, ui: &mut Ui) {
    use mc_manager::model::settings::HolidayTheme;
    let mut picked = None;
    theme::BlockPanel::new().title("Appearance").show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.add_sized(
                [LABEL_WIDTH, 26.0],
                egui::Label::new(RichText::new("Christmas theme").color(theme::TEXT)),
            );
            for mode in HolidayTheme::ALL {
                let selected = state.settings.holiday_theme == mode;
                let button = theme::BlockButton::new(mode.label());
                let button = if selected { button.accent() } else { button };
                let response = button.show(ui).on_hover_text(match mode {
                    HolidayTheme::Auto => "Show the Christmas theme from November 12 to January 1",
                    HolidayTheme::On => "Always show the Christmas theme",
                    HolidayTheme::Off => "Never show the Christmas theme",
                });
                if response.clicked() && !selected {
                    picked = Some(mode);
                }
            }
        });
        ui.add_space(4.0);
        let status = if state.holiday_active {
            "Falling snow, snowy grass, lights and festive characters are on. Merry Christmas!"
        } else if state.settings.holiday_theme == HolidayTheme::Auto {
            "Snow, lights and festive characters appear automatically from November 12 to January 1."
        } else {
            "The Christmas theme is off."
        };
        ui.label(RichText::new(status).weak());
    });
    if let Some(mode) = picked {
        state.settings.holiday_theme = mode;
        state.save_settings();
        state.refresh_holiday_theme();
    }
}

fn backups_section(state: &mut AppState, ui: &mut Ui) {
    // Button clicks are collected and applied after the frame (the
    // established pattern: the drawing closures keep `state` usable).
    let mut backup_all_clicked = false;
    let mut delete_requested: Option<(String, String)> = None;
    theme::BlockPanel::new().title("Backups").show(ui, |ui| {
        let checkbox = theme::BlockCheckbox::new(
            &mut state.settings.backups.enabled,
            "Back up installation configurations (manifest + config files, not the game jars)",
        )
        .show(ui);
        if checkbox.changed() {
            state.save_settings();
        }
        ui.label(
            RichText::new("Automatic backups run when an installation is created or its mods, resource packs or server settings change — at most once per 10 minutes per installation. The checkbox controls the automatic backups; manual ones always work.").weak(),
        );
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            let backup_all = theme::BlockButton::new("Back up all now")
                .enabled(state.backups_in_flight == 0)
                .show(ui);
            let backup_all = backup_all.on_hover_text("Back up every installation's configuration now");
            if backup_all.clicked() {
                backup_all_clicked = true;
            }
            if state.backups_in_flight > 0 {
                ui.spinner();
                ui.label(RichText::new("backing up…").weak());
            }
            let backups_dir = state.data_dir.join("backups");
            match latest_backup_time(&backups_dir) {
                Some(secs) => {
                    let now = mc_manager::model::installation::now_secs();
                    ui.label(format!("Last backup: {}", format_relative(now, secs)));
                }
                None => {
                    ui.label(RichText::new("No backups yet.").weak());
                }
            }
        });
        ui.add_space(8.0);
        // The stored backups, newest first, one row each (time, file
        // count, size) with a per-backup delete button.
        if state.backup_list.is_empty() {
            ui.label(
                RichText::new("Backups land in the backups/ subdirectory of the data directory; the ten newest per installation are kept, older ones are deleted automatically.").weak(),
            );
        } else {
            ui.label(RichText::new("Stored backups (newest first):"));
            let shown = state.backup_list.len().min(8);
            for meta in &state.backup_list[..shown] {
                let dir_name = meta.dir_name.clone();
                let installation = meta.installation.clone();
                let created_at = meta.created_at;
                let file_count = meta.file_count;
                let total_size = meta.total_size;
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "{}  {}",
                            super::installations::format_unix_seconds(created_at),
                            installation
                        ))
                        .size(12.0),
                    );
                    ui.label(
                        RichText::new(format!(
                            "{} file{} · {}",
                            file_count,
                            if file_count == 1 { "" } else { "s" },
                            format_size(total_size)
                        ))
                        .weak()
                        .size(12.0),
                    );
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let delete = theme::BlockButton::new("Delete").size(11.0).danger().show(ui);
                        if delete.clicked() {
                            delete_requested = Some((installation, dir_name));
                        }
                    });
                });
            }
            if state.backup_list.len() > shown {
                ui.label(
                    RichText::new(format!(
                        "… and {} more (in {})",
                        state.backup_list.len() - shown,
                        state.data_dir.join("backups").display()
                    ))
                    .weak()
                    .size(12.0),
                );
            }
        }
    });
    if backup_all_clicked {
        state.request_backup_all();
    }
    if let Some((installation, dir_name)) = delete_requested {
        state.delete_backup(installation, dir_name);
    }
}

fn logs_section(state: &mut AppState, ui: &mut Ui) {
    theme::BlockPanel::new().title("Logs").show(ui, |ui| {
        let log_path = state.log_file_path();
        ui.label(format!("Log file: {}", log_path.display()));
        ui.label(
            RichText::new("Errors from downloads, server starts, LLM requests and backups are written here with full detail. The level can be raised with the MC_LOG environment variable, e.g. MC_LOG=debug.")
                .weak(),
        );
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if theme::BlockButton::new("Open folder").show(ui).clicked() {
                if let Err(err) = open_in_file_manager(&state.log_dir()) {
                    state.settings_error = Some(format!("Could not open log folder: {err}"));
                }
            }
            if theme::BlockButton::new("Clear logs").show(ui).clicked() {
                state.clear_logs();
            }
        });
    });
}

fn data_section(state: &mut AppState, ui: &mut Ui) {
    theme::BlockPanel::new().title("Data").show(ui, |ui| {
        ui.label(format!("Data directory: {}", state.data_dir.display()));
        ui.label(
            RichText::new(format!(
                "Settings file: {}",
                Settings::path(&state.data_dir).display()
            ))
            .weak(),
        );
        ui.add_space(8.0);
        if theme::BlockButton::new("Open folder").show(ui).clicked() {
            if let Err(err) = open_in_file_manager(&state.data_dir) {
                state.settings_error = Some(format!("Could not open data folder: {err}"));
            }
        }
    });
}

/// Most recent file modification time (unix seconds) anywhere under
/// `backups_dir`, or `None` when the directory is missing or empty.
pub fn latest_backup_time(backups_dir: &std::path::Path) -> Option<i64> {
    let mut latest: Option<i64> = None;
    for entry in walkdir::WalkDir::new(backups_dir) {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => continue,
        };
        if !entry.file_type().is_file() {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = metadata.modified() else {
            continue;
        };
        let Ok(secs) = modified
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs() as i64)
        else {
            continue;
        };
        latest = Some(latest.map_or(secs, |l| l.max(secs)));
    }
    latest
}

/// Human-friendly relative time ("just now", "5 min ago", ...).
/// Human-friendly file size ("512 B", "12.3 KB", "1.4 MB", ...).
pub fn format_size(bytes: u64) -> String {
    if bytes < 1_000 {
        return format!("{bytes} B");
    }
    let kb = bytes as f64 / 1024.0;
    if kb < 1_000.0 {
        return format!("{kb:.1} KB");
    }
    let mb = kb / 1000.0;
    if mb < 1_000.0 {
        return format!("{mb:.1} MB");
    }
    format!("{:.1} GB", mb / 1000.0)
}

/// Human-friendly relative time ("just now", "5 min ago", ...).
pub fn format_relative(now_secs: i64, then_secs: i64) -> String {
    let delta = now_secs.saturating_sub(then_secs);
    if delta < 0 {
        return "in the future".to_string();
    }
    if delta < 5 {
        return "just now".to_string();
    }
    if delta < 60 {
        return format!("{delta}s ago");
    }
    if delta < 3600 {
        return format!("{} min ago", delta / 60);
    }
    if delta < 86_400 {
        return format!("{} h ago", delta / 3600);
    }
    if delta < 30 * 86_400 {
        return format!("{} d ago", delta / 86_400);
    }
    if delta < 365 * 86_400 {
        return format!("{} mo ago", delta / (30 * 86_400));
    }
    format!("{} y ago", delta / (365 * 86_400))
}

/// Open `path` in the platform file manager (see
/// [`mc_manager::core::file_manager::open_in_file_manager`]).
pub fn open_in_file_manager(path: &std::path::Path) -> std::io::Result<()> {
    mc_manager::core::file_manager::open_in_file_manager(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_size_buckets() {
        assert_eq!(format_size(0), "0 B");
        assert_eq!(format_size(512), "512 B");
        assert_eq!(format_size(999), "999 B");
        assert_eq!(format_size(1_000), "1.0 KB");
        assert_eq!(format_size(12_345), "12.1 KB");
        assert_eq!(format_size(1_024 * 999), "999.0 KB");
        assert_eq!(format_size(1_024 * 1_000), "1.0 MB");
        assert_eq!(format_size(1_024 * 1_400), "1.4 MB");
        assert_eq!(format_size(1_024 * 1_000 * 1_000), "1.0 GB");
    }

    #[test]
    fn format_relative_buckets() {
        let now = 1_000_000_000;
        assert_eq!(format_relative(now, now), "just now");
        assert_eq!(format_relative(now, now - 4), "just now");
        assert_eq!(format_relative(now, now - 45), "45s ago");
        assert_eq!(format_relative(now, now - 120), "2 min ago");
        assert_eq!(format_relative(now, now - 3660), "1 h ago");
        assert_eq!(format_relative(now, now - 90_000), "1 d ago");
        assert_eq!(format_relative(now, now - 5 * 86_400), "5 d ago");
        assert_eq!(format_relative(now, now - 35 * 86_400), "1 mo ago");
        assert_eq!(format_relative(now, now - 400 * 86_400), "1 y ago");
        // Clock skew (backup timestamp in the future) must not panic.
        assert_eq!(format_relative(now, now + 10), "in the future");
    }

    #[test]
    fn latest_backup_time_missing_and_empty_dir() {
        let dir = std::env::temp_dir().join(format!(
            "mc-manager-ui-settings-missing-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        assert!(latest_backup_time(&dir).is_none()); // does not exist
        std::fs::create_dir_all(&dir).unwrap();
        assert!(latest_backup_time(&dir).is_none()); // empty
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn latest_backup_time_finds_nested_file() {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mc-manager-ui-settings-nested-{}-{n}",
            std::process::id()
        ));
        let subdir = dir.join("installations").join("alpha");
        std::fs::create_dir_all(&subdir).unwrap();
        std::fs::write(subdir.join("mc-manager.json"), "{}").unwrap();

        let secs = latest_backup_time(&dir).expect("nested backup file found");
        let now = mc_manager::model::installation::now_secs();
        // mtime is "now" as far as this test is concerned.
        assert!((secs as i128 - now as i128).unsigned_abs() < 60);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
