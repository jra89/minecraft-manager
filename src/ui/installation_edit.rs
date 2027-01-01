//! The "Edit installation" dialog: how much memory Java may use.

use eframe::egui::{self, RichText};
use mc_manager::core::restore_point;
use mc_manager::model::installation::{self, Installation, MEMORY_GB_RANGE};

use crate::app::AppState;
use crate::theme;

/// What the open dialog shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstallationEdit {
    /// The installation being edited.
    name: String,
    /// The amount used while `automatic` is on.
    default_gb: u32,
    /// Leave the amount to the app.
    pub automatic: bool,
    /// The chosen amount; ignored while `automatic` is on.
    pub memory_gb: u32,
}

impl InstallationEdit {
    pub fn new(inst: &Installation) -> Self {
        let default_gb = inst.default_memory_gb();
        Self {
            name: inst.name.clone(),
            default_gb,
            automatic: inst.memory_gb.is_none(),
            memory_gb: inst.memory_gb.unwrap_or(default_gb),
        }
    }

    fn choice(&self) -> Option<u32> {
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
        ui.label(RichText::new("Applies the next time the game or server starts.").weak());
    }
}

impl AppState {
    /// Draw the dialog when it is open.
    pub fn draw_installation_edit(&mut self, ctx: &egui::Context) {
        let Some(mut edit) = self.installation_edit.take() else {
            return;
        };
        let (mut open, mut cancelled, mut confirmed) = (true, false, false);
        egui::Window::new(RichText::new("Edit installation").font(theme::title_bold_font(14.0)))
            .id(egui::Id::new("installation_edit"))
            .open(&mut open)
            .collapsible(false)
            .resizable(false)
            .min_size([460.0, 0.0])
            .default_pos(ctx.screen_rect().center() - egui::vec2(230.0, 110.0))
            .show(ctx, |ui| {
                edit.draw(ui);
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    confirmed = theme::BlockButton::new("Save").accent().show(ui).clicked();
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
        if let Err(err) = installation::set_installation_memory(&self.data_dir, name, edit.choice())
        {
            self.installation_error = Some(format!("Could not save \"{name}\": {err}"));
            self.fail("save installation", err, None);
            return false;
        }
        tracing::info!(installation = %name, memory_gb = ?edit.choice(), "memory changed");
        self.refresh_installations();
        self.request_auto_backup(name);
        let gb = edit.choice().unwrap_or(edit.default_gb);
        self.show_success(format!("\"{name}\" can now use {gb} GB of memory"));
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
    fn the_dialog_stays_open_until_answered() {
        let (dir, _runtime, mut state) = state_with_hub("open");
        let edit = InstallationEdit::new(&state.installations[0]);
        state.installation_edit = Some(edit.clone());
        let ctx = egui::Context::default();
        theme::apply(&ctx);
        for _ in 0..3 {
            let _ = ctx.run(Default::default(), |ctx| state.draw_installation_edit(ctx));
        }
        assert_eq!(state.installation_edit, Some(edit));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
