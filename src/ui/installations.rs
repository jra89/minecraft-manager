//! Installations tab: list of installation cards, selection (persisted),
//! a detail panel for the selected installation, delete with a
//! type-the-name confirmation, and a friendly empty state.

use std::path::Path;

use eframe::egui::{self, RichText, Ui};

use mc_manager::core::java::{self, JavaManager};
use mc_manager::core::loader::Loader;
use mc_manager::core::mod_install::UpdateStatus;
use mc_manager::core::mod_update::ModUpdate;
use mc_manager::core::mojang;
use mc_manager::model::Installation;

use super::installation_change::Change;
use crate::app::{AppState, ClientStatus};
use crate::theme;

// ---------------------------------------------------------------------------
// Java status
// ---------------------------------------------------------------------------

/// Outcome of checking an installation's Java requirement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct JavaStatus {
    /// Required Java major version, or `None` when it could not be
    /// determined (no cached version JSON and the version id is unknown).
    pub required: Option<u32>,
    /// Whether a suitable runtime is already available — downloaded by
    /// this app under `data/java/` or on the system. Only meaningful when
    /// `required` is `Some`.
    pub available: bool,
}

/// `"12.3 / 48.0 MB"` (or just the downloaded amount when the total is
/// unknown).
pub fn format_download(done: u64, total: u64) -> String {
    let mb = |b: u64| b as f64 / 1_000_000.0;
    if total > 0 {
        format!("{:.1} / {:.1} MB", mb(done), mb(total))
    } else {
        format!("{:.1} MB", mb(done))
    }
}

/// Check the Java requirement for `inst`.
///
/// The required major comes from the cached Mojang version JSON
/// (`mojang-cache/versions/{id}.json`) when present, falling back to
/// [`heuristic_required_java`]. Availability is a dry
/// [`JavaManager::has_java`] check (it never triggers a download).
pub fn compute_java_status(data_dir: &Path, inst: &Installation) -> JavaStatus {
    let required = required_java(data_dir, inst);
    let available = required.is_some_and(|major| JavaManager::new(data_dir).has_java(major));
    JavaStatus {
        required,
        available,
    }
}

/// The Java major `inst`'s Minecraft version requires: from the cached
/// version JSON, else [`heuristic_required_java`]. No I/O beyond one file
/// read, no process spawns.
pub fn required_java(data_dir: &Path, inst: &Installation) -> Option<u32> {
    java_major_from_cached_version(data_dir, &inst.mc_version)
        .or_else(|| heuristic_required_java(&inst.mc_version))
}

/// Read the required Java major from the cached version JSON for
/// `version_id`, if it exists. Tolerates both the legacy
/// `javaVersion: {"majorVersion": N}` form, a plain number, and the
/// `java_version`/`major` field names.
fn java_major_from_cached_version(data_dir: &Path, version_id: &str) -> Option<u32> {
    let path = data_dir
        .join(mojang::CACHE_DIR)
        .join("versions")
        .join(format!("{version_id}.json"));
    let text = std::fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let java = value
        .get("javaVersion")
        .or_else(|| value.get("java_version"))?;
    match java {
        serde_json::Value::Number(n) => n.as_u64().and_then(|n| u32::try_from(n).ok()),
        serde_json::Value::Object(_) => java
            .get("majorVersion")
            .or_else(|| java.get("major"))
            .and_then(|v| v.as_u64())
            .and_then(|n| u32::try_from(n).ok()),
        _ => None,
    }
}

/// Offline fallback for the required Java major when there is no cached
/// version JSON.
///
/// Known Java Edition mapping:
/// - 1.16 and earlier: Java 8
/// - 1.17: Java 16
/// - 1.18 - 1.20.4: Java 17
/// - 1.20.5 and later (1.21.x, ...): Java 21
///
/// Year-based version ids (e.g. `"26.3"`) and unparseable ids return
/// `None` — the cached version JSON is authoritative for those.
pub fn heuristic_required_java(mc_version: &str) -> Option<u32> {
    let parts: Vec<u32> = mc_version
        .split('.')
        .take(3)
        .map(|p| p.parse::<u32>())
        .collect::<Result<Vec<u32>, _>>()
        .ok()?;
    let major = *parts.first()?;
    let minor = parts.get(1).copied().unwrap_or(0);
    let patch = parts.get(2).copied().unwrap_or(0);
    Some(match major {
        1 => match minor {
            0..=16 => 8,
            17 => 16,
            18 | 19 => 17,
            20 if patch <= 4 => 17,
            _ => 21,
        },
        _ => return None,
    })
}

// ---------------------------------------------------------------------------
// Timestamp formatting
// ---------------------------------------------------------------------------

/// Format a unix timestamp (seconds) as `YYYY-MM-DD HH:MM UTC`.
pub fn format_unix_seconds(secs: i64) -> String {
    let days = secs.div_euclid(86_400);
    let secs_of_day = secs.rem_euclid(86_400) as u64;
    let (year, month, day) = civil_from_days(days);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02} UTC",
        secs_of_day / 3_600,
        (secs_of_day % 3_600) / 60
    )
}

/// Howard Hinnant's `civil_from_days`: days since 1970-01-01 -> (year,
/// month, day). Correct for negative (pre-1970) values.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64; // [0, 146096]
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365; // [0, 399]
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100); // [0, 365]
    let mp = (5 * doy + 2) / 153; // [0, 11]
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32; // [1, 31]
    let m = (if mp < 10 { mp + 3 } else { mp - 9 }) as u32; // [1, 12]
    (if m <= 2 { y + 1 } else { y }, m, d)
}

// ---------------------------------------------------------------------------
// Delete confirmation
// ---------------------------------------------------------------------------

/// Pending state of the "type the installation name to confirm" delete
/// dialog.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeleteConfirm {
    /// Name of the installation being deleted.
    pub name: String,
    /// What the user has typed so far.
    pub input: String,
}

impl DeleteConfirm {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            input: String::new(),
        }
    }

    /// `true` once the typed input (trimmed) matches the name exactly.
    pub fn is_confirmed(&self) -> bool {
        self.input.trim() == self.name
    }
}

// ---------------------------------------------------------------------------
// Tab UI
// ---------------------------------------------------------------------------

pub fn ui(state: &mut AppState, ui: &mut Ui) {
    // Background results (update checks, mod updates) are drained every
    // frame, even while the wizard covers the tab, so toasts and the
    // cached reports never go stale.
    state.drain_background_events();

    // The "New Installation" wizard takes over the whole tab while open.
    if state.wizard.is_some() {
        crate::ui::wizard::ui(state, ui);
        return;
    }

    super::pane_header(
        ui,
        "Installations",
        "Each installation is one Minecraft version with its own mods, resource packs \
         and optional server. Select one, then press PLAY.",
    );

    show_error(state, ui);

    // ---- Toolbar: New Installation + count + Refresh ----------------------
    ui.horizontal(|ui| {
        let start = theme::GrassButton::new("+ New Installation").show(ui);
        let start_clicked = start.clicked();
        start.on_hover_text("Pick a version, mods, resource packs and server options, then create");
        if start_clicked {
            state.wizard = Some(crate::ui::wizard::WizardState::new());
        }
        let import = theme::BlockButton::new(crate::ui::import::OPEN_IMPORT_LABEL).show(ui);
        let import_clicked = import.clicked();
        import.on_hover_text(
            "Create an installation from a Minecraft folder you already have \
             (.minecraft, a launcher instance or a server)",
        );
        if import_clicked {
            let mut wizard = crate::ui::wizard::WizardState::new();
            wizard.import = Some(crate::ui::import::ImportView::new());
            state.wizard = Some(wizard);
        }
        ui.add_space(8.0);
        ui.label(
            RichText::new(format!("Installed: {}", state.installations.len()))
                .color(theme::TEXT_WEAK),
        );
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let refresh = theme::BlockButton::new("Refresh").show(ui);
            let refresh_clicked = refresh.clicked();
            refresh.on_hover_text("Re-scan the installations folder");
            if refresh_clicked {
                state.refresh_installations();
            }
        });
    });
    ui.add_space(10.0);

    if state.installations.is_empty() {
        draw_empty_state(state, ui);
        return;
    }

    // ---- Two columns: the installation list | the selected one's details --
    let rows: Vec<Installation> = state.installations.clone();
    let total = ui.available_width();
    let list_w = (total * 0.34).clamp(260.0, 400.0);
    let height = ui.available_height();
    ui.horizontal_top(|ui| {
        ui.allocate_ui_with_layout(
            egui::vec2(list_w, height),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("installations-list")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_width(list_w - 8.0);
                        if crate::christmas::is_active(ui.ctx()) {
                            // Room for the panels' snow caps.
                            ui.add_space(6.0);
                        }
                        for inst in &rows {
                            draw_card(state, ui, inst);
                            ui.add_space(6.0);
                        }
                    });
            },
        );
        ui.add_space(4.0);
        let details_w = ui.available_width();
        ui.allocate_ui_with_layout(
            egui::vec2(details_w, height),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                egui::ScrollArea::vertical()
                    .id_salt("installation-details")
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        ui.set_width(details_w - 14.0);
                        if crate::christmas::is_active(ui.ctx()) {
                            // Room for the panels' snow caps.
                            ui.add_space(6.0);
                        }
                        if let Some(inst) = state.selected_installation_obj().cloned() {
                            // The first time this installation's detail panel is
                            // shown: ask the sources for newer compatible
                            // versions (background).
                            if state.outdated_for.as_deref() != Some(inst.name.as_str())
                                && !state.outdated_checking
                            {
                                state.refresh_outdated();
                            }
                            draw_details(state, ui, &inst);
                        } else {
                            draw_no_selection(ui);
                        }
                    });
            },
        );
    });
}

/// The details column when nothing is selected yet.
fn draw_no_selection(ui: &mut Ui) {
    theme::BlockPanel::new().show(ui, |ui| {
        ui.vertical_centered(|ui| {
            ui.add_space(32.0);
            let (rect, _) = ui.allocate_exact_size(egui::vec2(64.0, 64.0), egui::Sense::hover());
            theme::pixel_icon(&ui.painter_at(rect), rect, theme::PixelIcon::GrassBlock);
            ui.add_space(12.0);
            ui.label(
                RichText::new("Select an installation")
                    .font(theme::title_bold_font(15.0))
                    .color(theme::GOLD),
            );
            ui.label(
                RichText::new("Click one on the left to see its mods, packs and server.")
                    .color(theme::TEXT_WEAK),
            );
            ui.add_space(32.0);
        });
    });
}

/// One card per installation: a grass-block icon, the name, the
/// Minecraft version, mod/pack counts, a server badge and when it was
/// last changed. The whole card is the click target (selects it).
fn draw_card(state: &mut AppState, ui: &mut Ui, inst: &Installation) {
    let selected = Some(inst.name.as_str()) == state.selected_installation.as_deref();
    let id = ui.make_persistent_id(("installation-card", &inst.name));
    let hovered = ui.ctx().read_response(id).is_some_and(|r| r.hovered());
    let fill = if selected {
        theme::adjust_gamma(theme::GRASS, 0.42)
    } else if hovered {
        theme::adjust_gamma(theme::WIDGET, 1.2)
    } else {
        theme::WIDGET
    };
    let border = if selected {
        theme::ACCENT
    } else if hovered {
        theme::INPUT_BORDER_HOVER
    } else {
        theme::BORDER
    };
    let panel = theme::BlockPanel::new().fill(fill).border(border);
    let inner = panel.show(ui, |ui| {
        ui.horizontal(|ui| {
            let (icon, _) = ui.allocate_exact_size(egui::vec2(36.0, 36.0), egui::Sense::hover());
            let painter = ui.painter_at(icon);
            theme::pixel_icon(&painter, icon, theme::PixelIcon::GrassBlock);
            theme::bevel_edges(&painter, icon, theme::BORDER, 1.0, 0.4, false);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 2.0;
                ui.horizontal(|ui| {
                    ui.add(
                        egui::Label::new(
                            RichText::new(inst.name.clone())
                                .size(15.0)
                                .color(egui::Color32::WHITE),
                        )
                        .truncate()
                        .selectable(false)
                        .sense(egui::Sense::hover()),
                    );
                    if inst.server.enabled {
                        server_badge(ui);
                    }
                });
                ui.label(
                    RichText::new(format!("Minecraft {}", inst.mc_version))
                        .size(12.5)
                        .color(theme::ACCENT),
                );
                ui.label(
                    RichText::new(format!(
                        "{} · {} · Updated {}",
                        plural(inst.mods.len(), "mod"),
                        plural(inst.resourcepacks.len(), "pack"),
                        format_relative(inst.updated_at, now_unix()),
                    ))
                    .size(11.5)
                    .color(theme::TEXT_WEAK),
                );
            });
        });
    });
    // The whole card is clickable (interact registered after drawing so
    // it sits on top of the labels).
    let response = ui
        .interact(inner.response.rect, id, egui::Sense::click())
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let response = response.on_hover_text(if selected {
        "Selected — PLAY starts this one"
    } else {
        "Click to select"
    });
    if response.clicked() && !selected {
        state.set_selected_installation(Some(inst.name.clone()));
    }
}

/// A small Silkscreen sub-heading inside the details panel.
pub(super) fn section_heading(ui: &mut Ui, text: &str) {
    ui.label(
        RichText::new(text.to_uppercase())
            .font(theme::title_bold_font(11.0))
            .color(theme::TEXT),
    );
}

/// The small gold SERVER badge.
fn server_badge(ui: &mut Ui) {
    let font = egui::FontId::new(9.0, egui::FontFamily::Name(theme::FONT_BOLD.into()));
    let galley = ui
        .ctx()
        .fonts(|f| f.layout_no_wrap("SERVER".to_owned(), font, theme::CHARCOAL));
    let (rect, resp) =
        ui.allocate_exact_size(galley.size() + egui::vec2(10.0, 6.0), egui::Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, 0.0, theme::GOLD);
    theme::bevel_edges(&painter, rect, theme::GOLD, 1.2, 0.6, false);
    painter.galley(rect.min + egui::vec2(5.0, 3.0), galley, theme::CHARCOAL);
    resp.on_hover_text("Dedicated server enabled");
}

/// `"1 mod"` / `"3 mods"`.
pub fn plural(n: usize, noun: &str) -> String {
    if n == 1 {
        format!("1 {noun}")
    } else {
        format!("{n} {noun}s")
    }
}

/// Current unix time in seconds.
fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// A friendly relative time ("just now", "5 min ago", "3 h ago",
/// "2 days ago"); older than a month falls back to the date.
pub fn format_relative(secs: i64, now: i64) -> String {
    let delta = now - secs;
    if delta < 60 {
        "just now".to_string()
    } else if delta < 3_600 {
        format!("{} min ago", delta / 60)
    } else if delta < 86_400 {
        format!("{} h ago", delta / 3_600)
    } else if delta < 2 * 86_400 {
        "yesterday".to_string()
    } else if delta < 30 * 86_400 {
        format!("{} days ago", delta / 86_400)
    } else {
        format_unix_seconds(secs)[..10].to_string()
    }
}

/// Pixel-style empty state shown when no installations exist: a creeper
/// block, a Silkscreen heading and the primary action.
fn draw_empty_state(state: &mut AppState, ui: &mut Ui) {
    ui.vertical_centered(|ui| {
        ui.add_space(48.0);
        let (rect, _) = ui.allocate_exact_size(egui::vec2(96.0, 96.0), egui::Sense::hover());
        let painter = ui.painter_at(rect);
        theme::creeper_block(&painter, rect);
        ui.add_space(16.0);
        ui.label(
            RichText::new("No installations yet")
                .font(theme::title_bold_font(22.0))
                .color(theme::GOLD),
        );
        ui.add_space(8.0);
        ui.label(
            RichText::new(
                "Create your first installation: pick a Minecraft version, mods, \
                 resource packs and (optionally) a dedicated server.",
            )
            .weak(),
        );
        ui.add_space(16.0);
        let new = theme::GrassButton::new("NEW INSTALLATION")
            .size(16.0)
            .show(ui);
        if new.clicked() {
            state.wizard = Some(crate::ui::wizard::WizardState::new());
        }
    });
}

/// Clicks in the details panel applied after drawing.
#[derive(Default)]
struct DetailActions {
    play: bool,
}

/// Detail panel for the selected installation: version, Java status,
/// mods (each with its update status + Update button), resource packs
/// (each with a Remove button), server summary and the action buttons.
/// Label of the details pane's "show in Explorer" button.
pub const OPEN_FOLDER_LABEL: &str = "Open Installation Folder";

fn draw_details(state: &mut AppState, ui: &mut Ui, inst: &Installation) {
    // Copy out the (memoized) Java status — it borrows `state`.
    let java = state.ensure_java_status().copied();
    // Which pack's Remove button was clicked (applied after the frame,
    // so `state` can be mutated while `inst` is still displayed).
    let mut remove_requested: Option<String> = None;
    // Which mod's Update button was clicked (index into the current
    // manifest), or whether "Update all outdated" was clicked.
    let mut update_requested: Option<usize> = None;
    let mut update_all_requested = false;
    // The new value for the "Dedicated server" checkbox, if toggled
    // (applied after the frame, like the other clicks).
    let mut server_toggle: Option<bool> = None;
    let mut actions_clicked = DetailActions::default();
    let panel = theme::BlockPanel::new().border(theme::ACCENT);
    panel.show(ui, |ui| {
        // ---- Header: icon, name, version, server badge, PLAY ------------
        ui.horizontal(|ui| {
            let (icon, _) = ui.allocate_exact_size(egui::vec2(52.0, 52.0), egui::Sense::hover());
            let painter = ui.painter_at(icon);
            theme::pixel_icon(&painter, icon, theme::PixelIcon::GrassBlock);
            theme::bevel_edges(&painter, icon, theme::BORDER, 1.0, 0.4, false);
            ui.add_space(4.0);
            ui.vertical(|ui| {
                ui.spacing_mut().item_spacing.y = 4.0;
                theme::shadow_title(ui, &inst.name.to_uppercase(), 18.0, theme::GOLD);
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!("Minecraft {}", inst.mc_version))
                            .size(14.0)
                            .color(theme::ACCENT),
                    );
                    if inst.server.enabled {
                        server_badge(ui);
                    }
                });
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let busy = state
                    .client
                    .as_ref()
                    .is_some_and(|s| s.installation == inst.name && s.is_active());
                let play = theme::GrassButton::new(if busy { "RUNNING" } else { "PLAY" })
                    .size(16.0)
                    .min_width(120.0)
                    .enabled(!busy)
                    .show(ui);
                let play_clicked = play.clicked();
                play.on_hover_text("Launch Minecraft with this installation");
                if play_clicked {
                    actions_clicked.play = true;
                }
            });
        });
        ui.add_space(10.0);

        // ---- Actions ------------------------------------------------------
        ui.horizontal_wrapped(|ui| {
            let browse_mods = theme::BlockButton::new("Browse Mods").show(ui);
            let browse_mods_clicked = browse_mods.clicked();
            browse_mods.on_hover_text("Search the mod databases and add mods to this installation");
            if browse_mods_clicked {
                let mut browser = crate::ui::modbrowser::ModBrowser::new(
                    crate::ui::modbrowser::BrowserMode::Installation(inst.name.clone()),
                    mc_manager::mods::catalog::CatalogKind::Mod,
                    Some(inst.mc_version.clone()),
                    &state.settings,
                );
                browser.set_loader(inst.active_loader());
                state.mod_browser = Some(browser);
            }
            let browse_packs = theme::BlockButton::new("Browse Packs").show(ui);
            let browse_packs_clicked = browse_packs.clicked();
            browse_packs.on_hover_text(
                "Search the mod databases and add resource packs to this installation",
            );
            if browse_packs_clicked {
                state.mod_browser = Some(crate::ui::modbrowser::ModBrowser::new(
                    crate::ui::modbrowser::BrowserMode::Installation(inst.name.clone()),
                    mc_manager::mods::catalog::CatalogKind::ResourcePack,
                    Some(inst.mc_version.clone()),
                    &state.settings,
                ));
            }
            // The mod browser adds one by itself; this is for mods that came
            // from elsewhere.
            let lacks_loader = inst.active_loader().is_none()
                && !inst.mods.is_empty()
                && Loader::ALL.iter().any(|loader| loader.runs_on(&inst.mc_version));
            if let Some(what) = state.changes.running(&inst.name) {
                ui.spinner();
                ui.label(RichText::new(what).weak());
            } else if lacks_loader {
                let add = theme::BlockButton::new("Add Mod Loader").show(ui);
                if add.clicked() {
                    state.ask_add_loader(inst);
                }
                add.on_hover_text("The installed mods need one. The right one is picked for them, and a restore point with your worlds is saved first.");
            }
            let edit = theme::BlockButton::new("Edit").show(ui);
            if edit.clicked() {
                state.edit_installation(inst);
            }
            edit.on_hover_text("Choose the memory (RAM) and who you play as");
            let open = theme::BlockButton::new(OPEN_FOLDER_LABEL).show(ui);
            let open_clicked = open.clicked();
            let dir = inst.dir(&state.data_dir);
            open.on_hover_text(format!(
                "Show this installation's files (mods, resource packs, config, worlds) in the file manager:\n{}",
                mc_manager::core::file_manager::display_path(&dir).display()
            ));
            if open_clicked {
                state.open_installation_folder(&inst.name);
            }
            let idle = !state.changes.is_running();
            let button = |label: &str| theme::BlockButton::new(label).enabled(idle);
            let back_up = button("Back Up").show(ui);
            if back_up.clicked() {
                state.ask_installation_change(&inst.name, Change::Save);
            }
            back_up.on_hover_text("Save the mods, their settings and all worlds as they are now");
            let restore = button("Restore Backup").show(ui);
            if restore.clicked() {
                state.open_restore_window(&inst.name);
            }
            restore.on_hover_text("Go back to an earlier state of this installation");
            let repair = button("Scan & Repair").show(ui);
            if repair.clicked() {
                state.scan_for_repair(&inst.name);
            }
            repair.on_hover_text(
                "Look for mods installed twice, damaged files and the like. You decide whether to repair them.",
            );
            let delete = theme::BlockButton::new("Delete").danger().show(ui);
            let delete_clicked = delete.clicked();
            delete.on_hover_text("Delete this installation (asks for confirmation)");
            if delete_clicked {
                state.delete_confirm = Some(DeleteConfirm::new(inst.name.clone()));
            }
        });
        ui.add_space(8.0);

        if let Some(java) = java {
            let (text, color) = match java.required {
                Some(required) if java.available => (
                    format!(
                        "Java {} — installed (managed by MC Manager)",
                        java::managed_major(required)
                    ),
                    theme::ACCENT,
                ),
                Some(required) if state.settings.auto_java_download => (
                    format!(
                        "Java {} — downloads automatically on first Play / server start",
                        java::managed_major(required)
                    ),
                    theme::GOLD,
                ),
                Some(required) => (
                    format!(
                        "Java {} — not installed and auto-download is off (Settings → Java)",
                        java::managed_major(required)
                    ),
                    theme::ORANGE,
                ),
                None => (
                    "Java: requirement unknown (no version cache yet)".to_string(),
                    theme::TEXT_WEAK,
                ),
            };
            ui.label(RichText::new(text).color(color));
        }
        ui.add_space(8.0);

        // ---- Mods: list with update status + Update buttons ------------
        let checked =
            state.outdated_for.as_deref() == Some(inst.name.as_str()) && !state.outdated_checking;
        let idle = !state.mod_op_active && state.changes.running(&inst.name).is_none();
        let outdated_count = if checked {
            state
                .outdated
                .iter()
                .filter(|r| r.status == UpdateStatus::Outdated)
                .count()
        } else {
            0
        };
        ui.horizontal(|ui| {
            section_heading(ui, &format!("Mods ({})", inst.mods.len()));
            if !inst.mods.is_empty() {
                ui.add_space(8.0);
                let check = if state.outdated_checking {
                    ui.add_enabled(false, theme::BlockButton::new("Checking…"))
                } else {
                    theme::BlockButton::new("Check updates").show(ui)
                };
                let check_clicked = check.clicked();
                check.on_hover_text("Ask each mod's source for its newest compatible version");
                if check_clicked {
                    state.refresh_outdated();
                }
                if state.outdated_checking {
                    ui.spinner();
                }
                if checked && outdated_count > 0 && idle {
                    let all =
                        theme::BlockButton::new(format!("Update all outdated ({outdated_count})"))
                            .show(ui);
                    let all_clicked = all.clicked();
                    all.on_hover_text(
                        "See what updating every outdated mod changes, then decide",
                    );
                    if all_clicked {
                        update_all_requested = true;
                    }
                }
            }
        });
        if inst.mods.is_empty() {
            ui.label(
                RichText::new(
                    "No mods installed yet — use Browse Mods or the Library tab to add some.",
                )
                .color(theme::TEXT_WEAK),
            );
        } else {
            for (idx, mod_) in inst.mods.iter().enumerate() {
                let status = if checked {
                    state.outdated.get(idx).map(|r| r.status)
                } else {
                    None
                };
                ui.horizontal(|ui| {
                    ui.add_space(8.0);
                    ui.label(format!(
                        "{} {} ({})",
                        mod_.project_name, mod_.version_number, mod_.source
                    ));
                    match status {
                        Some(UpdateStatus::Outdated) => {
                            ui.label(
                                RichText::new("outdated")
                                    .strong()
                                    .size(12.0)
                                    .color(theme::ORANGE),
                            );
                        }
                        Some(UpdateStatus::UpToDate) => {
                            ui.label(RichText::new("up to date").size(12.0).weak());
                        }
                        Some(UpdateStatus::Unknown) => {
                            ui.label(RichText::new("latest version unknown").size(12.0).weak());
                        }
                        None => {}
                    }
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        if matches!(status, Some(UpdateStatus::Outdated)) && idle {
                            let update = theme::BlockButton::new("Update").size(12.0).show(ui);
                            let update_clicked = update.clicked();
                            update.on_hover_text("See what updating this mod changes, then decide");
                            if update_clicked {
                                update_requested = Some(idx);
                            }
                        }
                    });
                });
            }
        }
        ui.add_space(4.0);

        ui.add_space(6.0);
        section_heading(
            ui,
            &format!("Resource packs ({})", inst.resourcepacks.len()),
        );
        if inst.resourcepacks.is_empty() {
            ui.label(
                RichText::new("No resource packs installed — use Browse Packs to add some.")
                    .color(theme::TEXT_WEAK),
            );
        } else {
            for pack in &inst.resourcepacks {
                ui.horizontal(|ui| {
                    ui.add_space(8.0);
                    let mut text = format!("{} ({})", pack.name, pack.source);
                    if !pack.enabled {
                        text.push_str("  [disabled]");
                    }
                    ui.label(text);
                    ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                        let remove = theme::BlockButton::new("Remove").size(12.0).show(ui);
                        let remove =
                            remove.on_hover_text("Remove this resource pack from the installation");
                        if remove.clicked() {
                            remove_requested = Some(pack.name.clone());
                        }
                    });
                });
            }
        }
        ui.add_space(4.0);


        // ---- Client (Play) status: process state + recent output ----------
        if let Some(session) = state
            .client
            .as_ref()
            .filter(|s| s.installation == inst.name)
        {
            let (label, color) = match &session.status {
                ClientStatus::Installing => {
                    let text = match (&session.java_download, &session.progress) {
                        (Some((major, _, _, true)), _) => {
                            format!("Starting — unpacking Java {major}…")
                        }
                        (Some((major, done, total, false)), _) => {
                            format!(
                                "Starting — downloading Java {major} ({}) — first use, shared by all installations on Java {major}",
                                format_download(*done, *total)
                            )
                        }
                        (None, Some((done, total, current))) => {
                            let file = current
                                .as_deref()
                                .map(|f| crate::ui::wizard::truncate_display(f, 56))
                                .unwrap_or_default();
                            format!("Starting — ensuring client files ({done}/{total} {file})")
                        }
                        (None, None) => "Starting — preparing launch…".to_string(),
                    };
                    (text, theme::GOLD)
                }
                ClientStatus::Launching => ("Starting — launching game…".to_string(), theme::GOLD),
                ClientStatus::Running => {
                    let text = match session.pid {
                        Some(pid) => format!("RUNNING (pid {pid})"),
                        None => "RUNNING".to_string(),
                    };
                    (text, theme::GREEN)
                }
                ClientStatus::Exited(Some(0)) => {
                    ("Stopped (exit code 0)".to_string(), theme::TEXT_WEAK)
                }
                ClientStatus::Exited(Some(code)) => {
                    (format!("Crashed (exit code {code})"), theme::ERROR)
                }
                ClientStatus::Exited(None) => ("Stopped".to_string(), theme::TEXT_WEAK),
                ClientStatus::Failed(message) => {
                    (format!("Launch failed: {message}"), theme::ERROR)
                }
            };
            ui.label(
                RichText::new(format!("Client: {label}"))
                    .strong()
                    .size(12.0)
                    .color(color),
            );
            let crashed = matches!(session.status, ClientStatus::Exited(Some(code)) if code != 0);
            if crashed {
                ui.label("If this started after a change, use Restore Backup above. Scan & Repair finds mods that are installed twice.");
            }
            let mut tail: Vec<&String> = state.client_output.iter().rev().take(6).collect();
            tail.reverse();
            for line in tail {
                let display = crate::ui::wizard::truncate_display(line, 120);
                ui.label(RichText::new(display).monospace().size(11.0).weak());
            }
            ui.label(
                RichText::new(format!("Log: {}", session.log_path.display()))
                    .weak()
                    .size(11.0),
            );
            ui.add_space(2.0);
        }

        ui.add_space(6.0);
        section_heading(ui, "Server");
        ui.horizontal(|ui| {
            let mut enabled = inst.server.enabled;
            let response =
                theme::BlockCheckbox::new(&mut enabled, "Enable a dedicated server").show(ui);
            if response.changed() {
                server_toggle = Some(enabled);
            }
            if enabled {
                let port = mc_manager::core::server_files::configured_port(inst);
                ui.label(RichText::new(format!("(port {port})")).weak());
            }
            if state.server_provisioning.as_deref() == Some(inst.name.as_str()) {
                ui.spinner();
                ui.label(RichText::new("downloading server files…").weak());
            }
        });
        ui.add_space(8.0);

        ui.add_space(6.0);
        ui.label(
            RichText::new(format!(
                "Created {}  ·  Updated {}",
                format_unix_seconds(inst.created_at),
                format_unix_seconds(inst.updated_at),
            ))
            .size(11.5)
            .color(theme::TEXT_WEAK),
        );
        if let Some(loader) = &inst.loader {
            let mut text = format!(
                "Mod loader: {} {}",
                mc_manager::mods::catalog::loader_label(&loader.kind),
                loader.version.as_deref().unwrap_or("(newest build)")
            );
            if inst.active_loader().is_none() {
                text.push_str(" — not supported yet, starts as vanilla Minecraft");
            }
            ui.label(RichText::new(text).size(11.5).color(theme::TEXT_WEAK));
        }
        if let Some(player) = &inst.player {
            ui.label(
                RichText::new(format!("You play as {}", player.name))
                    .size(11.5)
                    .color(theme::TEXT_WEAK),
            );
        }
        if let Some(from) = &inst.imported_from {
            ui.label(
                RichText::new(format!("Imported from {from}"))
                    .size(11.5)
                    .color(theme::TEXT_WEAK),
            );
        }
    });

    if actions_clicked.play {
        state.play();
    }

    // Apply a Remove click from the pack list (after the frame, so the
    // manifest write and refresh cannot alias the drawing).
    if let Some(name) = remove_requested {
        match mc_manager::core::mod_install::remove_pack(&state.data_dir, &inst.name, &name) {
            Ok(removed) => {
                state.refresh_installations();
                state.invalidate_outdated();
                // The pack removal changed the manifest: the (throttled)
                // automatic backup follows.
                state.request_auto_backup(&inst.name);
                state.show_toast(format!(
                    "Removed {} resource pack(s) \"{name}\"",
                    removed.len()
                ));
            }
            Err(err) => {
                state.installation_error =
                    Some(format!("Could not remove resource pack \"{name}\": {err}"));
            }
        }
    }

    // Apply an Update click from the mod list (after the frame, same
    // reason): looks up what it takes, then asks.
    if update_requested.is_some() || update_all_requested {
        let wanted = |idx: usize| update_all_requested || update_requested == Some(idx);
        let reports = state.outdated.iter().enumerate();
        let requested: Vec<ModUpdate> = reports
            .filter(|(idx, _)| wanted(*idx))
            .filter_map(|(_, report)| ModUpdate::from_report(report))
            .collect();
        state.plan_mod_updates(inst, requested);
    }

    // Apply a Dedicated-server toggle (after the frame, same reason):
    // it saves the manifest, stops a running server when disabling and
    // starts provisioning the server files when enabling.
    if let Some(enabled) = server_toggle {
        state.set_server_enabled(&inst.name, enabled);
    }
}

fn show_error(state: &AppState, ui: &mut Ui) {
    if let Some(err) = &state.installation_error {
        ui.label(RichText::new(err).color(theme::ERROR));
        ui.add_space(8.0);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir() -> std::path::PathBuf {
        let n = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "mc-manager-inst-ui-test-{}-{}",
            std::process::id(),
            n
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn heuristic_java_known_versions() {
        assert_eq!(heuristic_required_java("1.8"), Some(8));
        assert_eq!(heuristic_required_java("1.8.9"), Some(8));
        assert_eq!(heuristic_required_java("1.12.2"), Some(8));
        assert_eq!(heuristic_required_java("1.16.5"), Some(8));
        assert_eq!(heuristic_required_java("1.17"), Some(16));
        assert_eq!(heuristic_required_java("1.17.1"), Some(16));
        assert_eq!(heuristic_required_java("1.18"), Some(17));
        assert_eq!(heuristic_required_java("1.18.2"), Some(17));
        assert_eq!(heuristic_required_java("1.19.4"), Some(17));
        assert_eq!(heuristic_required_java("1.20.4"), Some(17));
        assert_eq!(heuristic_required_java("1.20.5"), Some(21));
        assert_eq!(heuristic_required_java("1.21"), Some(21));
        assert_eq!(heuristic_required_java("1.21.11"), Some(21));
    }

    #[test]
    fn heuristic_java_unknown_versions() {
        assert_eq!(heuristic_required_java("26.3"), None);
        assert_eq!(heuristic_required_java("r3d8"), None);
        assert_eq!(heuristic_required_java(""), None);
        assert_eq!(heuristic_required_java("1.21-pre1"), None);
    }

    #[test]
    fn cached_version_json_wins_over_heuristic() {
        let dir = temp_dir();
        let cache = dir.join(mojang::CACHE_DIR).join("versions");
        std::fs::create_dir_all(&cache).unwrap();
        // "9.9.9" has no heuristic; the cache says Java 25.
        std::fs::write(
            cache.join("9.9.9.json"),
            r#"{"id":"9.9.9","javaVersion":{"majorVersion":25}}"#,
        )
        .unwrap();
        let inst = Installation::new("X", "9.9.9", false);
        let status = compute_java_status(&dir, &inst);
        assert_eq!(status.required, Some(25));

        // Legacy plain-number form.
        std::fs::write(cache.join("5.5.5.json"), r#"{"javaVersion":8}"#).unwrap();
        let inst = Installation::new("Y", "5.5.5", false);
        assert_eq!(compute_java_status(&dir, &inst).required, Some(8));

        // Corrupt cache falls through to the heuristic.
        std::fs::write(cache.join("1.21.0.json"), "not json").unwrap();
        let inst = Installation::new("Z", "1.21.0", false);
        assert_eq!(compute_java_status(&dir, &inst).required, Some(21));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn fallback_to_heuristic_without_cache() {
        let dir = temp_dir();
        let inst = Installation::new("X", "1.21.11", false);
        let status = compute_java_status(&dir, &inst);
        assert_eq!(status.required, Some(21));
        // `available` depends on this machine's Java; do not assert it.
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn relative_time_and_plural_format() {
        let now = 1_700_000_000;
        assert_eq!(format_relative(now - 5, now), "just now");
        assert_eq!(format_relative(now - 5 * 60, now), "5 min ago");
        assert_eq!(format_relative(now - 3 * 3_600, now), "3 h ago");
        assert_eq!(format_relative(now - 30 * 3_600, now), "yesterday");
        assert_eq!(format_relative(now - 5 * 86_400, now), "5 days ago");
        assert_eq!(format_relative(0, now), "1970-01-01");
        assert_eq!(plural(0, "mod"), "0 mods");
        assert_eq!(plural(1, "mod"), "1 mod");
        assert_eq!(plural(2, "pack"), "2 packs");
    }

    #[test]
    fn format_unix_seconds_known_values() {
        assert_eq!(format_unix_seconds(0), "1970-01-01 00:00 UTC");
        assert_eq!(format_unix_seconds(1_700_000_000), "2023-11-14 22:13 UTC");
        assert_eq!(format_unix_seconds(-86_400), "1969-12-31 00:00 UTC");
        assert_eq!(format_unix_seconds(86_400 - 1), "1970-01-01 23:59 UTC");
    }

    #[test]
    fn delete_confirm_requires_exact_name() {
        let mut dc = DeleteConfirm::new("My Minecraft");
        assert!(!dc.is_confirmed());
        dc.input = "my minecraft".into();
        assert!(!dc.is_confirmed(), "case must match");
        dc.input = "My Minecraf".into();
        assert!(!dc.is_confirmed());
        dc.input = "  My Minecraft  ".into();
        assert!(dc.is_confirmed(), "surrounding whitespace is trimmed");
        dc.input = "Other".into();
        assert!(!dc.is_confirmed());
    }
}
