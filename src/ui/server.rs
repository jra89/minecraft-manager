//! Dedicated Server tab: enable the selected installation's dedicated
//! server (with a progress indicator while the server files are
//! provisioned), edit the common `server.properties` keys as a form plus
//! a raw key/value list for everything else, start/stop the server
//! process, and watch its console live (auto-follow, colorized lines).

use std::collections::BTreeMap;

use eframe::egui::{self, Color32, RichText, Sense, Ui};

use mc_manager::core::server_files;
use mc_manager::core::server_process::{self, is_ready_line, LogLevel, ServerLine, ServerState};

use crate::app::AppState;
use crate::theme;

// ---------------------------------------------------------------------------
// The settings form <-> server.properties mapping (pure, unit-tested)
// ---------------------------------------------------------------------------

/// The values of the common `server.properties` keys edited by the form.
///
/// The form is rebuilt from the manifest's properties on every frame;
/// when a widget changes it, [`Self::apply`] writes the values back into
/// the map (only the common keys are ever touched).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerForm {
    /// `server-port` (1–65535, default 25565).
    pub port: u16,
    /// `level-name` (default `world`).
    pub level_name: String,
    /// `max-players` (1–32767, default 10).
    pub max_players: u32,
    /// `view-distance` (1–128, default 10).
    pub view_distance: u32,
    /// `difficulty` (default `peaceful`).
    pub difficulty: String,
    /// `gamemode` (default `survival`).
    pub gamemode: String,
    /// `online-mode` (default `true`).
    pub online_mode: bool,
}

impl Default for ServerForm {
    fn default() -> Self {
        Self {
            port: 25565,
            level_name: "world".into(),
            max_players: 10,
            view_distance: 10,
            difficulty: "peaceful".into(),
            gamemode: "survival".into(),
            online_mode: true,
        }
    }
}

impl ServerForm {
    /// The `server.properties` keys the form owns.
    pub const COMMON_KEYS: [&str; 7] = [
        "server-port",
        "level-name",
        "max-players",
        "view-distance",
        "difficulty",
        "gamemode",
        "online-mode",
    ];
    /// Vanilla difficulty values (the dropdown).
    pub const DIFFICULTIES: [&str; 4] = ["peaceful", "easy", "normal", "hard"];
    /// Vanilla gamemode values (the dropdown).
    pub const GAMEMODES: [&str; 4] = ["survival", "creative", "adventure", "spectator"];

    /// Build the form from a properties map.
    ///
    /// Missing keys fall back to the vanilla defaults; values that do not
    /// parse (or are out of range) fall back to that key's default so a
    /// hand-corrupted manifest can never wedge the editor.
    pub fn from_properties(props: &BTreeMap<String, String>) -> Self {
        let get = |key: &str| props.get(key).map(|s| s.as_str());
        let port = get("server-port")
            .and_then(|s| s.trim().parse::<u16>().ok())
            .filter(|p| (1..=65535).contains(p))
            .unwrap_or(25565);
        let level_name = get("level-name")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| "world".to_string());
        let max_players = get("max-players")
            .and_then(|s| s.trim().parse::<u32>().ok())
            .filter(|n| (1..=32767).contains(n))
            .unwrap_or(10);
        let view_distance = get("view-distance")
            .and_then(|s| s.trim().parse::<u32>().ok())
            .filter(|n| (1..=128).contains(n))
            .unwrap_or(10);
        let difficulty = get("difficulty")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| "peaceful".to_string());
        let gamemode = get("gamemode")
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| "survival".to_string());
        let online_mode = match get("online-mode").map(str::trim) {
            Some(value) => !matches!(value.to_ascii_lowercase().as_str(), "false" | "0" | "no"),
            None => true,
        };
        Self {
            port,
            level_name,
            max_players,
            view_distance,
            difficulty,
            gamemode,
            online_mode,
        }
    }

    /// Write the form's values into the map. Only the common keys are
    /// touched; every other entry is left exactly as it was.
    pub fn apply(&self, props: &mut BTreeMap<String, String>) {
        props.insert("server-port".into(), self.port.to_string());
        props.insert("level-name".into(), self.level_name.clone());
        props.insert("max-players".into(), self.max_players.to_string());
        props.insert("view-distance".into(), self.view_distance.to_string());
        props.insert("difficulty".into(), self.difficulty.clone());
        props.insert("gamemode".into(), self.gamemode.clone());
        props.insert("online-mode".into(), self.online_mode.to_string());
    }
}

/// True when `key` is one of the form-managed (common) properties.
/// Properties are matched case-insensitively, like the vanilla server.
pub fn is_common_key(key: &str) -> bool {
    ServerForm::COMMON_KEYS
        .iter()
        .any(|k| k.eq_ignore_ascii_case(key.trim()))
}

// ---------------------------------------------------------------------------
// The raw-properties editor (everything the form does not manage)
// ---------------------------------------------------------------------------

/// One row of the "raw properties" editor.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RawPropertyRow {
    /// The key currently in the manifest (`None` = a row the user added
    /// that has not been saved yet).
    pub original: Option<String>,
    /// The key as the user has it typed.
    pub key: String,
    /// The value as the user has it typed.
    pub value: String,
}

/// All non-common key/value pairs, in manifest (sorted) order.
pub fn raw_entries(props: &BTreeMap<String, String>) -> Vec<(String, String)> {
    props
        .iter()
        .filter(|(key, _)| !is_common_key(key))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect()
}

fn validate_raw_key(key: &str) -> Result<(), String> {
    if key.contains('=') || key.contains('\n') || key.contains('\r') || key.trim().is_empty() {
        return Err(format!(
            "property key \"{key}\" contains invalid characters"
        ));
    }
    if is_common_key(key) {
        return Err(format!(
            "property \"{key}\" is edited by the form above, not the raw list"
        ));
    }
    Ok(())
}

/// Apply the editor's rows to the properties map.
///
/// - A row whose key was blanked out deletes its `original` key.
/// - A row whose key changed is renamed in place.
/// - A brand-new row (no `original`) is added once its key is non-empty.
/// - A non-common key no row references is removed (that is how deleting
///   a row works).
///
/// The whole change is validated first (non-empty keys, no `=`/newlines,
/// not a form-managed key, no duplicates — case-insensitively, like the
/// vanilla server) so an invalid row never leaves a partial write behind.
/// Common (form-managed) keys are never touched.
pub fn apply_raw_rows(
    props: &mut BTreeMap<String, String>,
    rows: &[RawPropertyRow],
) -> Result<(), String> {
    // Phase 1: validate the rows and collect the final raw entries.
    let mut final_entries: Vec<(String, String)> = Vec::new();
    let mut seen: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
    for row in rows {
        let new_key = row.key.trim().to_string();
        if new_key.is_empty() {
            // Either a new row still being typed (nothing to add) or a
            // blanked-out original (deleted in phase 2).
            continue;
        }
        validate_raw_key(&new_key)?;
        if !seen.insert(new_key.to_ascii_lowercase()) {
            return Err(format!("property \"{new_key}\" is already set"));
        }
        final_entries.push((new_key, row.value.trim().to_string()));
    }

    // Phase 2: rewrite the raw section (common keys stay untouched).
    for key in props
        .keys()
        .filter(|key| !is_common_key(key))
        .cloned()
        .collect::<Vec<_>>()
    {
        props.remove(&key);
    }
    for (key, value) in final_entries {
        props.insert(key, value);
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Console lines
// ---------------------------------------------------------------------------

/// One line of the console pane: a server output line or a manager
/// notice (auto-provisioning, EULA, properties merge, ...).
#[derive(Debug, Clone, PartialEq)]
pub struct ServerConsoleLine {
    pub text: String,
    pub level: LogLevel,
    /// `true` for manager notices (not server output).
    pub notice: bool,
}

impl ServerConsoleLine {
    /// From a server output line.
    pub fn from_line(line: &ServerLine) -> Self {
        Self {
            text: line.text.clone(),
            level: line.level,
            notice: false,
        }
    }

    /// A manager notice.
    pub fn notice(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            level: LogLevel::Info,
            notice: true,
        }
    }

    /// The color this line is rendered in (WARN yellow, ERROR red,
    /// the `Done` boot line green, notices in the accent green).
    pub fn color(&self) -> Color32 {
        if self.notice {
            return theme::ACCENT;
        }
        match self.level {
            LogLevel::Warn => theme::ORANGE,
            LogLevel::Error | LogLevel::Fatal => theme::ERROR,
            LogLevel::Debug => theme::TEXT_WEAK,
            LogLevel::Info => {
                if is_ready_line(&self.text) {
                    theme::GREEN
                } else {
                    theme::TEXT
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The tab
// ---------------------------------------------------------------------------

pub fn ui(state: &mut AppState, ui: &mut Ui) {
    super::pane_header(
        ui,
        "Dedicated Server",
        "Run and watch a Minecraft dedicated server for an installation.",
    );

    // Rebuild the raw-properties editor when the selection changes.
    state.sync_server_raw_rows();

    let Some(inst) = state.selected_installation_obj().cloned() else {
        draw_no_selection(state, ui);
        return;
    };
    let name = inst.name.clone();

    let mut enable_toggle: Option<bool> = None;
    let mut provision_requested = false;
    let mut start_requested = false;
    let mut stop_requested = false;
    let mut clear_requested = false;
    let mut open_log_requested = false;

    // A copy to draw from; changes are written back after the frame so
    // the manifest write cannot alias the widgets.
    let mut server_cfg = inst.server.clone();
    let rows_before = state.server_raw_rows.clone();

    let (status, running_for) = state.server_status();
    let provisioning = state.server_provisioning.as_deref() == Some(name.as_str());
    let start_in_flight = state.server_start_in_flight;
    let mine = running_for.as_deref() == Some(name.as_str());
    let other_running = running_for.filter(|other| other != &name);

    // (3, extra) Another installation's server is active: say so and let
    // the user stop it from here.
    if let Some(other) = &other_running {
        theme::BlockPanel::new().border(theme::GOLD).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new(format!(
                        "The dedicated server for \"{other}\" is running — only one server can run at a time."
                    ))
                    .color(theme::GOLD),
                );
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let stop = theme::BlockButton::new("Stop it").size(12.0).show(ui);
                    let clicked = stop.clicked();
                    stop.on_hover_text("Stop the other installation's server");
                    if clicked {
                        stop_requested = true;
                    }
                });
            });
        });
        ui.add_space(8.0);
    }

    // (1) The enable checkbox.
    theme::BlockPanel::new().show(ui, |ui| {
        let mut enabled = server_cfg.enabled;
        let response = theme::BlockCheckbox::new(&mut enabled, "Dedicated server enabled").show(ui);
        if response.changed() {
            server_cfg.enabled = enabled;
            enable_toggle = Some(enabled);
        }
        ui.label(RichText::new(format!("Minecraft {}", inst.mc_version)).weak());
    });
    ui.add_space(8.0);

    if server_cfg.enabled {
        // While the start task holds the manager, show Starting even
        // though the manager's state flips only once spawned.
        let display = if start_in_flight && !mine {
            ServerState::Starting
        } else {
            status
        };
        let ready = matches!(
            server_files::server_status(&state.data_dir, &inst),
            server_files::ServerStatus::Ready { .. }
        );

        // (3) Status indicator + Start/Stop.
        let (start_enabled, start_hover) = if start_in_flight {
            (false, "The server is starting — hang on…".to_string())
        } else if mine {
            (
                false,
                "This installation's server is already running".to_string(),
            )
        } else if other_running.is_some() {
            (
                false,
                format!(
                    "A server for \"{}\" is already running — only one at a time",
                    other_running.as_deref().unwrap_or("?")
                ),
            )
        } else if provisioning {
            (false, "Server files are still downloading".to_string())
        } else {
            (
                true,
                "Start the dedicated server (files are downloaded automatically if missing)"
                    .to_string(),
            )
        };
        let (stop_enabled, stop_label, stop_hover) = match display {
            ServerState::Stopped => (false, "Stop", "No server is running"),
            ServerState::Starting => (true, "Stop", "Stop the server (it is still booting)"),
            ServerState::Running => (true, "Stop", "Send the stop command to the server"),
            ServerState::Stopping => (false, "Stopping…", "The server is shutting down"),
        };
        let controls = StartStopControls {
            start_enabled,
            start_hover,
            stop_enabled,
            stop_label,
            stop_hover,
        };
        draw_status_row(
            ui,
            display,
            &controls,
            &mut start_requested,
            &mut stop_requested,
        );

        if !ready {
            ui.horizontal(|ui| {
                ui.label(
                    RichText::new("Server files not downloaded yet — they are fetched automatically on first start.")
                        .weak()
                        .color(theme::ORANGE),
                );
                let now = theme::BlockButton::new("Download now")
                    .size(12.0)
                    .enabled(!provisioning)
                    .show(ui);
                let clicked = now.clicked();
                now.on_hover_text("Fetch the server jar for this Minecraft version (shared between installations)");
                if clicked && !provisioning {
                    provision_requested = true;
                }
            });
            ui.add_space(8.0);
        }

        // (1) Provisioning progress (enabling the server downloads the
        // shared jar the first time).
        if provisioning {
            theme::BlockPanel::new().show(ui, |ui| {
                ui.spinner();
                ui.label(format!(
                    "Downloading server files for Minecraft {} (first time only)…",
                    inst.mc_version
                ));
                ui.add_space(8.0);
                ui.add(theme::BlockProgressBar::indeterminate().width(320.0));
            });
            ui.add_space(8.0);
        } else if start_in_flight {
            theme::BlockPanel::new().show(ui, |ui| {
                ui.spinner();
                ui.label("Starting the server (preparing files, checking Java)…");
                ui.add_space(8.0);
                ui.add(theme::BlockProgressBar::indeterminate().width(320.0));
            });
            ui.add_space(8.0);
        }

        // (2) Settings form.
        let mut form = ServerForm::from_properties(&server_cfg.properties);
        theme::BlockPanel::new()
            .title("Server settings")
            .show(ui, |ui| {
                if state.server_settings_saved {
                    ui.label(RichText::new("Saved.").color(theme::ACCENT));
                }
                ui.label(
                    RichText::new(
                        "Changes are saved to the installation a moment after you stop typing.",
                    )
                    .weak(),
                );
                ui.add_space(8.0);
                // Fixed label/field columns (not `egui::Grid`: a new grid
                // discards its first frame, which would re-run the frame
                // that enabled the server).
                ui.horizontal(|ui| {
                    form_label(ui, "Port");
                    form_field(ui, |ui| {
                        ui.add(egui::DragValue::new(&mut form.port).range(1..=65535))
                            .on_hover_text("The network port players connect to (default 25565)");
                    });
                    form_label(ui, "Max players");
                    ui.add(egui::DragValue::new(&mut form.max_players).range(1..=32767));
                });
                ui.horizontal(|ui| {
                    form_label(ui, "Level name");
                    form_field(ui, |ui| {
                        ui.add(
                            egui::TextEdit::singleline(&mut form.level_name)
                                .margin(crate::theme::INPUT_MARGIN)
                                .desired_width(180.0)
                                .hint_text(RichText::new("world").color(theme::TEXT_WEAK)),
                        )
                        .on_hover_text("The world folder name");
                    });
                    form_label(ui, "View distance");
                    ui.add(egui::DragValue::new(&mut form.view_distance).range(1..=128))
                        .on_hover_text("How many chunks around each player are loaded");
                });
                ui.horizontal(|ui| {
                    form_label(ui, "Difficulty");
                    form_field(ui, |ui| {
                        combo(
                            ui,
                            "difficulty",
                            &mut form.difficulty,
                            &ServerForm::DIFFICULTIES,
                        );
                    });
                    form_label(ui, "Gamemode");
                    combo(ui, "gamemode", &mut form.gamemode, &ServerForm::GAMEMODES);
                });
                ui.horizontal(|ui| {
                    form_label(ui, "");
                    theme::BlockCheckbox::new(&mut form.online_mode, "Online mode")
                        .show(ui)
                        .on_hover_text(
                            "Only allow players with a verified Minecraft account (recommended)",
                        );
                });
            });
        if form != ServerForm::from_properties(&server_cfg.properties) {
            form.apply(&mut server_cfg.properties);
            state.mark_server_settings_edited();
        }

        // (2) Raw properties for everything else.
        ui.add_space(8.0);
        ui.collapsing(
                RichText::new(format!("Raw properties ({})", state.server_raw_rows.len()))
                    .font(theme::title_font(13.0))
                    .color(theme::GOLD),
            |ui| {
            ui.label(
                RichText::new(
                    "Everything that is not edited by the form above (all other server.properties keys).",
                )
                .weak(),
            );
            ui.add_space(4.0);
            let mut remove_row: Option<usize> = None;
            let mut rows = std::mem::take(&mut state.server_raw_rows);
            for (idx, row) in rows.iter_mut().enumerate() {
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut row.key).margin(crate::theme::INPUT_MARGIN)
                            .desired_width(180.0)
                            .hint_text(RichText::new("key").color(crate::theme::TEXT_WEAK)),
                    );
                    ui.add(
                        egui::TextEdit::singleline(&mut row.value).margin(crate::theme::INPUT_MARGIN)
                            .desired_width(280.0)
                            .hint_text(RichText::new("value").color(crate::theme::TEXT_WEAK)),
                    );
                    let remove = theme::BlockButton::new("Remove").size(11.0).show(ui);
                    let clicked = remove.clicked();
                    remove.on_hover_text("Remove this property from the installation");
                    if clicked {
                        remove_row = Some(idx);
                    }
                });
            }
            state.server_raw_rows = rows;
            if let Some(idx) = remove_row {
                state.server_raw_rows.remove(idx);
            }
            if theme::BlockButton::new("Add property").size(12.0).show(ui).clicked() {
                state.server_raw_rows.push(RawPropertyRow::default());
            }
        });
    } else {
        // (5) No server enabled: hint pointing at the toggle (here and in
        // the installation details).
        theme::BlockPanel::new().show(ui, |ui| {
            ui.label("No dedicated server is enabled for this installation.");
            ui.label(
                RichText::new(
                    "Check \"Dedicated server enabled\" above — or the \"Dedicated server\" \
                     checkbox in this installation's details on the Installations tab — to \
                     download its server files and unlock the settings and console.",
                )
                .weak(),
            );
        });
    }

    // (4) The console (kept when the server is disabled — its files, and
    // the log, are left in place).
    ui.add_space(10.0);
    draw_console(
        state,
        ui,
        &name,
        &mut clear_requested,
        &mut open_log_requested,
    );

    // ---- Apply the collected actions after the frame ---------------------
    if let Some(enabled) = enable_toggle {
        state.set_server_enabled(&name, enabled);
    }
    if provision_requested {
        state.start_server_provisioning(&name);
    }
    if start_requested {
        state.start_server();
    }
    if stop_requested {
        state.stop_server();
    }
    if clear_requested {
        state.server_console.clear();
    }
    if open_log_requested {
        let log_name = state
            .server_console_for
            .clone()
            .unwrap_or_else(|| name.clone());
        let log_path = server_process::server_log_path(&state.data_dir, &log_name);
        if let Err(err) = crate::ui::settings::open_in_file_manager(&log_path) {
            state.installation_error = Some(format!("Could not open log file: {err}"));
        }
    }
    if state.server_raw_rows != rows_before {
        state.mark_server_settings_edited();
    }
}

/// Empty state: nothing selected.
fn draw_no_selection(state: &mut AppState, ui: &mut Ui) {
    ui.vertical_centered(|ui| {
        ui.add_space(48.0);
        let (rect, _) = ui.allocate_exact_size(egui::vec2(72.0, 72.0), egui::Sense::hover());
        let painter = ui.painter_at(rect);
        theme::creeper_block(&painter, rect);
        ui.add_space(16.0);
        ui.label(
            RichText::new("NO INSTALLATION SELECTED")
                .font(theme::title_bold_font(20.0))
                .color(theme::TEXT_WEAK),
        );
        ui.add_space(8.0);
        ui.label(
            RichText::new(
                "Select an installation with a server enabled to manage its \
                 dedicated server here.",
            )
            .weak(),
        );
        ui.add_space(16.0);
        if theme::BlockButton::new("Go to Installations")
            .show(ui)
            .clicked()
        {
            state.active_tab = crate::app::Tab::Installations;
        }
    });
}

/// Enablement state of the Start/Stop buttons for one frame.
struct StartStopControls {
    start_enabled: bool,
    start_hover: String,
    stop_enabled: bool,
    stop_label: &'static str,
    stop_hover: &'static str,
}

/// Status dot + label + Start/Stop buttons.
fn draw_status_row(
    ui: &mut Ui,
    display: ServerState,
    controls: &StartStopControls,
    start_requested: &mut bool,
    stop_requested: &mut bool,
) {
    let dot_color = match display {
        ServerState::Stopped => theme::TEXT_WEAK,
        ServerState::Starting => theme::GOLD,
        ServerState::Running => theme::GREEN,
        ServerState::Stopping => theme::ORANGE,
    };
    theme::BlockPanel::new().show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new("Status:").strong());
            let (rect, _) = ui.allocate_exact_size(egui::vec2(10.0, 10.0), Sense::hover());
            ui.painter()
                .rect_filled(rect, egui::Rounding::ZERO, dot_color);
            ui.label(
                RichText::new(display.label())
                    .strong()
                    .size(14.0)
                    .color(dot_color),
            );
            if display != ServerState::Stopped {
                ui.spinner();
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let stop = theme::BlockButton::new(controls.stop_label)
                    .danger()
                    .size(13.0)
                    .enabled(controls.stop_enabled)
                    .show(ui);
                let stop_clicked = stop.clicked();
                stop.on_hover_text(controls.stop_hover);
                if stop_clicked && controls.stop_enabled {
                    *stop_requested = true;
                }
                let start = theme::GrassButton::new("Start")
                    .size(13.0)
                    .enabled(controls.start_enabled)
                    .show(ui);
                let start_clicked = start.clicked();
                start.on_hover_text(&controls.start_hover);
                if start_clicked && controls.start_enabled {
                    *start_requested = true;
                }
            });
        });
    });
}

/// A fixed-width label cell of the server settings form.
fn form_label(ui: &mut Ui, text: &str) {
    ui.allocate_ui_with_layout(
        egui::vec2(110.0, 30.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_min_width(110.0);
            ui.label(text);
        },
    );
}

/// A fixed-width field cell of the server settings form.
fn form_field(ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
    ui.allocate_ui_with_layout(
        egui::vec2(220.0, 30.0),
        egui::Layout::left_to_right(egui::Align::Center),
        |ui| {
            ui.set_min_width(220.0);
            add(ui);
        },
    );
}

/// A dropdown over fixed options (an unknown current value is offered
/// as a "(custom)" item so it can be kept but never lost).
fn combo(ui: &mut Ui, id_salt: &str, value: &mut String, options: &[&str]) {
    theme::BlockDropdown::new(id_salt)
        .options(options.iter().copied())
        .width(130.0)
        .keep_custom(value)
        .show(ui, value);
}

/// The console pane: colored lines, auto-follow with a Follow checkbox,
/// Clear and an "Open log file" link.
fn draw_console(
    state: &mut AppState,
    ui: &mut Ui,
    install_name: &str,
    clear_requested: &mut bool,
    open_log_requested: &mut bool,
) {
    let console_name = state.server_console_for.clone();
    theme::BlockPanel::new().title("Console").show(ui, |ui| {
        ui.horizontal(|ui| {
            if let Some(name) = &console_name {
                ui.label(RichText::new(format!("— {name}")).weak());
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                theme::BlockCheckbox::new(&mut state.server_follow, "Follow").show(ui);
                let clear = theme::BlockButton::new("Clear").size(11.0).show(ui);
                let clear_clicked = clear.clicked();
                clear.on_hover_text("Clear the console view (the log file keeps everything)");
                if clear_clicked {
                    *clear_requested = true;
                }
                let log_path = server_process::server_log_path(
                    &state.data_dir,
                    console_name.as_deref().unwrap_or(install_name),
                );
                if log_path.exists() {
                    let open = theme::BlockButton::new("Open log file").size(11.0).show(ui);
                    let open_clicked = open.clicked();
                    open.on_hover_text(log_path.to_string_lossy().into_owned());
                    if open_clicked {
                        *open_log_requested = true;
                    }
                } else {
                    ui.label(
                        RichText::new("(the log file appears after the first start)")
                            .weak()
                            .size(11.0),
                    );
                }
            });
        });
        ui.add_space(8.0);

        let output = theme::blocky_scroll(
            ui,
            egui::ScrollArea::vertical()
                .stick_to_bottom(state.server_follow)
                .auto_shrink([false, false])
                .max_height(300.0),
            |ui| {
                if state.server_console.is_empty() {
                    ui.add_space(10.0);
                    ui.label(RichText::new("No console output yet — start the server.").weak());
                }
                for line in state.server_console.iter() {
                    ui.label(
                        RichText::new(line.text.as_str())
                            .monospace()
                            .size(12.0)
                            .color(line.color()),
                    );
                }
            },
        );

        // Keep the Follow checkbox in sync with the actual view: egui
        // un-sticks the scroll area as soon as the user scrolls away and
        // re-sticks it at the bottom, so mirror that into the checkbox.
        let at_bottom =
            output.state.offset.y + output.inner_rect.height() >= output.content_size.y - 2.0;
        let scrollable = output.content_size.y > output.inner_rect.height();
        if scrollable {
            if state.server_follow && !at_bottom {
                state.server_follow = false;
            } else if !state.server_follow && at_bottom {
                state.server_follow = true;
            }
        }
    });
}

// ---------------------------------------------------------------------------
// Tests (offline; pure mapping + rendering, no network)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    fn map(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn form_defaults_when_properties_empty() {
        let form = ServerForm::from_properties(&BTreeMap::new());
        assert_eq!(form, ServerForm::default());
        assert_eq!(form.port, 25565);
        assert_eq!(form.level_name, "world");
        assert_eq!(form.max_players, 10);
        assert_eq!(form.view_distance, 10);
        assert_eq!(form.difficulty, "peaceful");
        assert_eq!(form.gamemode, "survival");
        assert!(form.online_mode);
    }

    #[test]
    fn form_properties_round_trip() {
        // Every common key set to a non-default value, plus two raw keys.
        let mut props = map(&[
            ("server-port", "27017"),
            ("level-name", "hub"),
            ("max-players", "42"),
            ("view-distance", "16"),
            ("difficulty", "hard"),
            ("gamemode", "creative"),
            ("online-mode", "false"),
            ("motd", "Hello World"),
            ("white-list", "true"),
        ]);

        let form = ServerForm::from_properties(&props);
        assert_eq!(form.port, 27017);
        assert_eq!(form.level_name, "hub");
        assert_eq!(form.max_players, 42);
        assert_eq!(form.view_distance, 16);
        assert_eq!(form.difficulty, "hard");
        assert_eq!(form.gamemode, "creative");
        assert!(!form.online_mode);

        // Apply into a fresh map: exactly the common keys, same values.
        let mut out = BTreeMap::new();
        form.apply(&mut out);
        assert_eq!(out.len(), ServerForm::COMMON_KEYS.len());
        for key in ServerForm::COMMON_KEYS {
            assert_eq!(out.get(key), props.get(key), "key {key} round-trips");
        }

        // Applying to the ORIGINAL map must not disturb the raw keys.
        let before_raw = raw_entries(&props);
        form.apply(&mut props);
        assert_eq!(raw_entries(&props), before_raw, "raw keys untouched");
        assert_eq!(props.get("motd"), Some(&"Hello World".to_string()));
        assert_eq!(props.get("white-list"), Some(&"true".to_string()));
    }

    #[test]
    fn form_invalid_values_fall_back_to_defaults() {
        let props = map(&[
            ("server-port", "not-a-number"),
            ("level-name", "   "),
            ("max-players", "0"),
            ("view-distance", "99999"),
            ("difficulty", ""),
            ("gamemode", "  "),
            ("online-mode", "FALSE"),
        ]);
        let form = ServerForm::from_properties(&props);
        assert_eq!(form.port, 25565);
        assert_eq!(form.level_name, "world");
        assert_eq!(form.max_players, 10);
        assert_eq!(form.view_distance, 10);
        assert_eq!(form.difficulty, "peaceful");
        assert_eq!(form.gamemode, "survival");
        assert!(!form.online_mode, "\"FALSE\" parses as off");

        // Out-of-range port 0 and huge max-players are rejected too.
        let props = map(&[("server-port", "0"), ("max-players", "999999")]);
        let form = ServerForm::from_properties(&props);
        assert_eq!(form.port, 25565);
        assert_eq!(form.max_players, 10);
    }

    #[test]
    fn raw_entries_excludes_common_keys_in_sorted_order() {
        let props = map(&[
            ("zz-custom", "1"),
            ("server-port", "25565"),
            ("aa-custom", "2"),
            ("ONLINE-MODE", "true"), // case-insensitive match
            ("motd", "x"),
        ]);
        assert_eq!(
            raw_entries(&props),
            vec![
                ("aa-custom".into(), "2".into()),
                ("motd".into(), "x".into()),
                ("zz-custom".into(), "1".into()),
            ]
        );
    }

    #[test]
    fn apply_raw_rows_adds_renames_and_removes() {
        let mut props = map(&[("motd", "old"), ("keep", "1")]);
        let rows = vec![
            RawPropertyRow {
                original: Some("motd".into()),
                key: "MOTD".into(), // rename
                value: "new value ".into(),
            },
            RawPropertyRow {
                original: None,
                key: "white-list".into(),
                value: "true".into(),
            },
            RawPropertyRow {
                original: None,
                key: "   ".into(), // still being typed: skipped
                value: "x".into(),
            },
            // "keep" has no row -> removed
        ];
        apply_raw_rows(&mut props, &rows).unwrap();
        assert_eq!(
            props.get("MOTD"),
            Some(&"new value".to_string()),
            "renamed + trimmed"
        );
        assert_eq!(props.get("motd"), None, "old spelling gone");
        assert_eq!(props.get("white-list"), Some(&"true".to_string()));
        assert_eq!(props.get("keep"), None, "unreferenced key removed");
        // The form's keys are never touched.
        assert!(!props.contains_key("server-port"));
    }

    #[test]
    fn apply_raw_rows_rejects_invalid_input() {
        let mut props = map(&[("motd", "x")]);

        // A common key (any casing) is off limits.
        let rows = vec![RawPropertyRow {
            original: None,
            key: "Server-Port".into(),
            value: "1".into(),
        }];
        assert!(apply_raw_rows(&mut props, &rows).is_err());
        assert_eq!(props.len(), 1, "no partial write on error");

        // Duplicates are rejected case-insensitively.
        let rows = vec![
            RawPropertyRow {
                original: Some("motd".into()),
                key: "motd".into(),
                value: "x".into(),
            },
            RawPropertyRow {
                original: None,
                key: "MOTD".into(),
                value: "y".into(),
            },
        ];
        assert!(apply_raw_rows(&mut props, &rows).is_err());

        // Keys with '=' are rejected.
        let rows = vec![RawPropertyRow {
            original: None,
            key: "a=b".into(),
            value: "1".into(),
        }];
        assert!(apply_raw_rows(&mut props, &rows).is_err());

        // Blanking a row's key deletes the original (valid path).
        let mut props = map(&[("motd", "x")]);
        let rows = vec![RawPropertyRow {
            original: Some("motd".into()),
            key: "".into(),
            value: "x".into(),
        }];
        apply_raw_rows(&mut props, &rows).unwrap();
        assert!(props.is_empty());
    }

    #[test]
    fn console_line_colors() {
        fn line(level: LogLevel, text: &str) -> ServerConsoleLine {
            ServerConsoleLine::from_line(&ServerLine {
                at: 0,
                level,
                text: text.to_string(),
            })
        }
        assert_eq!(
            line(LogLevel::Warn, "bad thing").color(),
            theme::ORANGE,
            "WARN is orange"
        );
        assert_eq!(
            line(LogLevel::Error, "crash").color(),
            theme::ERROR,
            "ERROR is red"
        );
        assert_eq!(
            line(LogLevel::Fatal, "fatal").color(),
            theme::ERROR,
            "FATAL is red"
        );
        assert_eq!(
            line(LogLevel::Info, "Done (3.245s)! For help, type \"help\"").color(),
            theme::GREEN,
            "the Done boot line is green"
        );
        assert_eq!(
            line(LogLevel::Info, "Starting Minecraft server").color(),
            theme::TEXT,
            "plain INFO stays default"
        );
        assert_eq!(
            ServerConsoleLine::notice("Auto-provisioned").color(),
            theme::ACCENT,
            "notices use the accent"
        );
    }
}
