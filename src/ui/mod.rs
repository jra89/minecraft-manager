//! Content panes for each navigation tab.

pub mod app_update;
pub mod assistant;
pub mod chat;
pub mod import;
pub mod installation_change;
pub mod installation_edit;
pub mod installations;
pub mod library;
pub mod low_disk;
pub mod modbrowser;
pub mod picks;
pub mod server;
pub mod settings;
pub mod wizard;

#[cfg(test)]
pub mod screenshot;

use eframe::egui::{self, Ui};

/// Common header for the panes: the creeper identity icon, a Silkscreen
/// title, the subtitle, and a beveled groove.
pub fn pane_header(ui: &mut Ui, title: &str, subtitle: &str) {
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(24.0, 24.0), egui::Sense::hover());
        let painter = ui.painter_at(rect);
        crate::theme::creeper_block(&painter, rect);
        if crate::christmas::is_active(ui.ctx()) {
            crate::christmas::paint_santa_hat(ui.painter(), rect);
        }
        ui.add_space(4.0);
        crate::theme::shadow_title(ui, &title.to_uppercase(), 22.0, crate::theme::GOLD);
    });
    ui.add_space(2.0);
    ui.label(egui::RichText::new(subtitle).color(crate::theme::TEXT_WEAK));
    ui.add_space(4.0);
    crate::theme::separator(ui);
    ui.add_space(10.0);
}
