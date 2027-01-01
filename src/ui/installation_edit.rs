//! The "Edit installation" dialog: how much memory Java may use and who the
//! game is played as.

use std::sync::mpsc::{Receiver, TryRecvError};

use eframe::egui::{self, RichText};
use mc_manager::core::players::{self, KnownPlayer};
use mc_manager::core::{launcher, restore_point};
use mc_manager::model::installation::{self, Installation, Player, MEMORY_GB_RANGE};

use crate::app::AppState;
use crate::theme;

/// What the open dialog shows.
#[derive(Debug)]
pub struct InstallationEdit {
    /// The installation being edited.
    name: String,
    /// The amount used while `automatic` is on.
    default_gb: u32,
    /// Leave the amount to the app.
    pub automatic: bool,
    /// The chosen amount; ignored while `automatic` is on.
    pub memory_gb: u32,
    /// Name of the player the app makes up.
    default_player: String,
    /// The UUID to play as (`None` = the made-up player) and its name.
    uuid: Option<String>,
    player_name: String,
    /// Who can be chosen.
    players: Vec<KnownPlayer>,
    /// The search for earlier players, while it runs.
    searching: Option<Receiver<Vec<KnownPlayer>>>,
}

impl InstallationEdit {
    pub fn new(inst: &Installation) -> Self {
        let default_gb = inst.default_memory_gb();
        Self {
            name: inst.name.clone(),
            default_gb,
            automatic: inst.memory_gb.is_none(),
            memory_gb: inst.memory_gb.unwrap_or(default_gb),
            default_player: launcher::offline_player_name(&inst.name),
            uuid: inst.player.as_ref().map(|p| p.uuid.clone()),
            player_name: inst.player.clone().map(|p| p.name).unwrap_or_default(),
            // Stays selectable when its worlds are gone.
            players: Vec::from_iter(inst.player.clone().map(|player| KnownPlayer {
                uuid: player.uuid,
                name: Some(player.name),
                worlds: Vec::new(),
            })),
            searching: None,
        }
    }

    fn poll_search(&mut self) {
        let Some(searching) = &self.searching else {
            return;
        };
        match searching.try_recv() {
            Ok(mut found) => {
                self.players
                    .retain(|player| found.iter().all(|f| f.uuid != player.uuid));
                found.append(&mut self.players);
                self.players = found;
            }
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {}
        }
        self.searching = None;
    }

    fn player(&self) -> Option<Player> {
        let name = self.player_name.trim().to_string();
        self.uuid.clone().map(|uuid| Player { name, uuid })
    }

    fn can_save(&self) -> bool {
        self.player().is_none_or(|p| Player::is_valid_name(&p.name))
    }

    fn draw_players(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Play as").strong().size(15.0));
        let made_up = format!("{} (made up by MC Manager)", self.default_player);
        ui.radio_value(&mut self.uuid, None, made_up);
        for player in &self.players {
            let uuid = Some(player.uuid.clone());
            if ui
                .radio_value(&mut self.uuid, uuid, describe(player))
                .on_hover_text(&player.uuid)
                .changed()
            {
                self.player_name = player.name.clone().unwrap_or_default();
            }
        }
        if self.searching.is_some() {
            ui.horizontal(|ui| {
                ui.spinner();
                ui.label(RichText::new("Looking for earlier players…").weak());
            });
        } else if self.players.is_empty() {
            ui.label(RichText::new("Nobody else played in this installation's worlds.").weak());
        }
        if self.uuid.is_some() {
            ui.horizontal(|ui| {
                ui.label("Player name");
                ui.add(
                    egui::TextEdit::singleline(&mut self.player_name)
                        .margin(theme::INPUT_MARGIN)
                        .desired_width(180.0)
                        .char_limit(16)
                        .hint_text(RichText::new("The name you used").color(theme::TEXT_WEAK)),
                );
            });
        }
        ui.label(
            RichText::new(
                "If you played these worlds with your Minecraft account before, choose that \
                 player, so that mods such as MineColonies recognize you. This is for \
                 single-player worlds; it does not log you in.",
            )
            .weak(),
        );
    }

    fn memory(&self) -> Option<u32> {
        (!self.automatic).then_some(self.memory_gb)
    }

    fn draw(&mut self, ui: &mut egui::Ui) {
        ui.label(
            RichText::new(format!("Memory (RAM) for \"{}\"", self.name))
                .strong()
                .size(15.0),
        );
        let automatic = format!("Automatic ({} GB)", self.default_gb);
        theme::BlockCheckbox::new(&mut self.automatic, automatic).show(ui);
        ui.add_enabled_ui(!self.automatic, |ui| {
            ui.spacing_mut().slider_width = 320.0;
            ui.add(egui::Slider::new(&mut self.memory_gb, MEMORY_GB_RANGE).suffix(" GB"));
        });
        ui.label(
            RichText::new(
                "Large mod packs often need 6 to 8 GB. Leave a few GB of your computer's memory \
                 free for everything else. The game and its dedicated server can each use this \
                 much.",
            )
            .weak(),
        );
        ui.add_space(8.0);
        self.draw_players(ui);
        ui.add_space(8.0);
        ui.label(RichText::new("Applies the next time the game or server starts.").weak());
    }
}

/// "Karin · played in Home, Farm"
fn describe(player: &KnownPlayer) -> String {
    const SHOWN_WORLDS: usize = 2;
    let name = player.name.as_deref().unwrap_or("Unknown name");
    if player.worlds.is_empty() {
        return name.to_string();
    }
    let shown: Vec<&str> = player.worlds.iter().map(String::as_str).collect();
    let more = match shown.len().saturating_sub(SHOWN_WORLDS) {
        0 => String::new(),
        n => format!(" and {n} more"),
    };
    let shown = shown[..shown.len().min(SHOWN_WORLDS)].join(", ");
    format!("{name} · played in {shown}{more}")
}

impl AppState {
    /// Open the dialog for `inst` and look for earlier players.
    pub fn edit_installation(&mut self, inst: &Installation) {
        let mut edit = InstallationEdit::new(inst);
        let (tx, searching) = std::sync::mpsc::channel();
        let (data_dir, inst) = (self.data_dir.clone(), inst.clone());
        self.runtime.spawn_blocking(move || {
            // The receiver is gone when the dialog was closed meanwhile.
            let _ = tx.send(players::previous_players(&data_dir, &inst));
        });
        edit.searching = Some(searching);
        self.installation_edit = Some(edit);
    }

    /// Draw the dialog when it is open.
    pub fn draw_installation_edit(&mut self, ctx: &egui::Context) {
        let Some(mut edit) = self.installation_edit.take() else {
            return;
        };
        edit.poll_search();
        if edit.searching.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
        let (mut open, mut cancelled, mut confirmed) = (true, false, false);
        egui::Window::new(RichText::new("Edit installation").font(theme::title_bold_font(14.0)))
            .id(egui::Id::new("installation_edit"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .min_size([460.0, 0.0])
            .default_pos(ctx.screen_rect().center() - egui::vec2(230.0, 230.0))
            .show(ctx, |ui| {
                edit.draw(ui);
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    confirmed = theme::BlockButton::new("Save")
                        .accent()
                        .enabled(edit.can_save())
                        .show(ui)
                        .clicked();
                    cancelled = theme::BlockButton::new("Cancel").show(ui).clicked();
                });
            });
        let saved = confirmed && self.save_installation_edit(&edit);
        if open && !cancelled && !saved {
            self.installation_edit = Some(edit);
        }
    }

    /// Save the choice; returns whether that worked.
    fn save_installation_edit(&mut self, edit: &InstallationEdit) -> bool {
        let name = &edit.name;
        // A running change writes the manifest when it ends, which would
        // undo this one.
        if restore_point::is_locked(&self.data_dir, name) {
            self.show_error(format!(
                "\"{name}\" is being changed. Try again when that is finished."
            ));
            return false;
        }
        if let Err(err) = installation::set_installation_options(
            &self.data_dir,
            name,
            edit.memory(),
            edit.player(),
        ) {
            self.installation_error = Some(format!("Could not save \"{name}\": {err}"));
            self.fail("save installation", err, None);
            return false;
        }
        tracing::info!(installation = %name, memory_gb = ?edit.memory(), player = ?edit.uuid, "installation edited");
        self.refresh_installations();
        self.request_auto_backup(name);
        let gb = edit.memory().unwrap_or(edit.default_gb);
        let player = edit.player().map(|player| player.name);
        let player = player.as_ref().unwrap_or(&edit.default_player);
        self.show_success(format!(
            "\"{name}\" uses up to {gb} GB of memory, and you play as {player}"
        ));
        true
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const UUID: &str = "11111111-2222-4333-8444-555555555555";

    /// The dialog after two earlier players were found.
    pub(crate) fn with_players(inst: &Installation) -> InstallationEdit {
        let mut edit = InstallationEdit::new(inst);
        let player = |uuid: &str, name: Option<&str>, worlds: &[&str]| KnownPlayer {
            uuid: uuid.into(),
            name: name.map(Into::into),
            worlds: worlds.iter().map(|w| w.to_string()).collect(),
        };
        edit.players = vec![
            player(UUID, Some("Karin"), &["Colony", "Farm", "Test"]),
            player("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee", None, &["Farm"]),
        ];
        edit.uuid = Some(UUID.into());
        edit.player_name = "Karin".into();
        edit
    }
    use mc_manager::model::installation::{create_installation, load_installation};

    fn state_with_hub(tag: &str) -> (std::path::PathBuf, tokio::runtime::Runtime, AppState) {
        let dir =
            std::env::temp_dir().join(format!("mc-manager-edit-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        create_installation(&dir, "Hub", "1.21.1", true).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let mut state = AppState::from_data_dir(dir.clone(), runtime.handle().clone());
        state.refresh_installations();
        (dir, runtime, state)
    }

    #[test]
    fn the_chosen_memory_is_saved_and_can_be_reset() {
        let (dir, _runtime, mut state) = state_with_hub("save");
        let mut edit = InstallationEdit::new(&state.installations[0]);
        assert!(edit.automatic);
        assert_eq!(edit.memory_gb, 2);

        // Server settings that are not saved yet survive.
        state.selected_installation = Some("Hub".into());
        state.server_settings_dirty = true;
        let server = &mut state.installations[0].server;
        server.properties.insert("motd".into(), "Hi".into());

        edit.automatic = false;
        edit.memory_gb = 8;
        assert!(state.save_installation_edit(&edit));
        assert_eq!(load_installation(&dir, "Hub").unwrap().memory_gb, Some(8));
        assert_eq!(state.installations[0].memory_gb, Some(8));
        assert_eq!(state.installations[0].server.properties["motd"], "Hi");

        let mut edit = InstallationEdit::new(&state.installations[0]);
        assert!(!edit.automatic);
        assert_eq!(edit.memory_gb, 8);
        edit.automatic = true;
        assert!(state.save_installation_edit(&edit));
        assert_eq!(load_installation(&dir, "Hub").unwrap().memory_gb, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_locked_or_missing_installation_is_reported() {
        let (dir, _runtime, mut state) = state_with_hub("fail");
        let mut edit = InstallationEdit::new(&state.installations[0]);
        edit.automatic = false;
        let lock = restore_point::InstallationLock::acquire(&dir, "Hub").unwrap();
        assert!(!state.save_installation_edit(&edit));
        assert_eq!(load_installation(&dir, "Hub").unwrap().memory_gb, None);
        drop(lock);

        installation::delete_installation(&dir, "Hub").unwrap();
        assert!(!state.save_installation_edit(&edit));
        let shown = state.installation_error.clone().unwrap();
        assert!(shown.contains("not found"), "{shown}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_earlier_player_is_found_and_saved() {
        let (dir, _runtime, mut state) = state_with_hub("player");
        let inst = state.installations[0].clone();
        let players = inst.dir(&dir).join("saves/Home/playerdata");
        std::fs::create_dir_all(&players).unwrap();
        std::fs::write(players.join(format!("{UUID}.dat")), "").unwrap();

        state.edit_installation(&inst);
        let mut edit = state.installation_edit.take().unwrap();
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        while edit.searching.is_some() {
            assert!(std::time::Instant::now() < deadline, "the search hangs");
            std::thread::sleep(std::time::Duration::from_millis(2));
            edit.poll_search();
        }
        assert_eq!(edit.players.len(), 1);
        assert_eq!(edit.player(), None, "nothing changes unasked");
        assert!(edit.can_save());
        edit.uuid = Some(edit.players[0].uuid.clone());
        assert!(!edit.can_save(), "the name is not known");
        edit.player_name = " Karin ".into();
        assert!(edit.can_save());
        assert!(state.save_installation_edit(&edit));

        let saved = load_installation(&dir, "Hub").unwrap();
        let player = saved.player.clone().unwrap();
        assert_eq!((&*player.name, &*player.uuid), ("Karin", UUID));
        // Chosen again when the dialog is opened later.
        let edit = InstallationEdit::new(&saved);
        assert_eq!(edit.player(), Some(player));
        assert_eq!(describe(&edit.players[0]), "Karin");
        let text = describe(&with_players(&saved).players[0]);
        assert_eq!(text, "Karin · played in Colony, Farm and 1 more");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_dialog_stays_open_until_answered() {
        let (dir, _runtime, mut state) = state_with_hub("open");
        let edit = InstallationEdit::new(&state.installations[0]);
        state.installation_edit = Some(edit);
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        for _ in 0..3 {
            let _ = ctx.run(Default::default(), |ctx| state.draw_installation_edit(ctx));
        }
        assert!(state.installation_edit.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
