//! Library tab: search the mod databases (Modrinth, plus CurseForge when
//! an API key is configured) for mods and resource packs and add them
//! straight to an installation.
//!
//! The tab embeds the reusable [`ModBrowser`] panel in
//! [`BrowserMode::Installation`] mode. Above it sit two pickers: the
//! target installation ("Add to") — defaulting to the installation
//! selected on the Installations tab — and the kind (Mods / Resource
//! Packs). Changing either rebuilds the browser (keeping the typed query),
//! as does a change of the CurseForge key in Settings. The browser's
//! per-frame output (toasts, refresh, auto-backup) goes through
//! [`AppState::apply_browser_frame`], exactly like the Browse dialog.

use eframe::egui::{self, RichText, Ui};

use mc_manager::mods::catalog::CatalogKind;

use crate::app::{AppState, Tab};
use crate::theme;
use crate::ui::modbrowser::{BrowserMode, ModBrowser};

/// The Library tab's state: what to browse, where to add it, and the
/// browser itself (kept across frames and tab switches so searches and
/// in-flight downloads survive).
pub struct LibraryState {
    /// Name of the installation selections are added to.
    pub target: Option<String>,
    /// What to browse.
    pub kind: CatalogKind,
    /// The embedded browser (built lazily for `target` + `kind`).
    pub browser: Option<ModBrowser>,
}

impl Default for LibraryState {
    fn default() -> Self {
        Self {
            target: None,
            kind: CatalogKind::Mod,
            browser: None,
        }
    }
}

impl LibraryState {
    /// Whether the browser has work in flight (never rebuild it then —
    /// that would orphan an add batch).
    fn busy(&self) -> bool {
        self.browser.as_ref().is_some_and(|b| b.is_adding())
    }
}

/// Pick a valid target: keep the current one if it still exists, else the
/// installation selected on the Installations tab, else the first one.
fn resolve_target(state: &AppState) -> Option<String> {
    let exists = |name: &str| state.installations.iter().any(|i| i.name == name);
    if let Some(t) = state.library.target.as_deref().filter(|t| exists(t)) {
        return Some(t.to_string());
    }
    if let Some(s) = state.selected_installation.as_deref().filter(|s| exists(s)) {
        return Some(s.to_string());
    }
    state.installations.first().map(|i| i.name.clone())
}

/// Make sure `state.library.browser` matches the target, kind and catalog
/// settings, rebuilding it (with the typed query carried over) if not.
pub fn ensure_browser(state: &mut AppState) {
    let Some(target) = state.library.target.clone() else {
        state.library.browser = None;
        return;
    };
    let matches = state.library.browser.as_ref().is_some_and(|b| {
        b.mode == BrowserMode::Installation(target.clone()) && b.kind == state.library.kind
    });
    if matches {
        if let Some(browser) = state.library.browser.as_mut() {
            browser.sync_settings(&state.settings, &state.runtime);
        }
        return;
    }
    if state.library.busy() {
        return;
    }
    let installation = state.installations.iter().find(|i| i.name == target);
    let mc_version = installation.map(|i| i.mc_version.clone());
    let loader = installation.and_then(|i| i.active_loader());
    let query = state
        .library
        .browser
        .as_ref()
        .map(|b| b.query().to_string())
        .unwrap_or_default();
    let mut browser = ModBrowser::new(
        BrowserMode::Installation(target),
        state.library.kind,
        mc_version,
        &state.settings,
    );
    browser.set_loader(loader);
    browser.set_query(&query);
    state.library.browser = Some(browser);
}

pub fn ui(state: &mut AppState, ui: &mut Ui) {
    super::pane_header(
        ui,
        "Library",
        "Search Modrinth and CurseForge for mods and resource packs and add them to an installation.",
    );

    if state.installations.is_empty() {
        state.library.target = None;
        state.library.browser = None;
        ui.vertical_centered(|ui| {
            ui.add_space(32.0);
            let (rect, _) = ui.allocate_exact_size(egui::vec2(96.0, 96.0), egui::Sense::hover());
            theme::creeper_block(&ui.painter_at(rect), rect);
            ui.add_space(16.0);
            ui.label(
                RichText::new("NO INSTALLATIONS YET")
                    .font(theme::title_bold_font(20.0))
                    .color(theme::GOLD),
            );
            ui.add_space(8.0);
            ui.label(
                RichText::new("Create an installation first, then come back to add mods to it.")
                    .weak(),
            );
            ui.add_space(12.0);
            if theme::GrassButton::new("Go to Installations")
                .size(14.0)
                .show(ui)
                .clicked()
            {
                state.active_tab = Tab::Installations;
            }
        });
        return;
    }

    // Keep the target valid (installations may have been renamed/deleted).
    if !state.library.busy() {
        state.library.target = resolve_target(state);
    }
    let busy = state.library.busy();

    // ---- Pickers: target installation + kind ------------------------------
    ui.horizontal(|ui| {
        ui.label(
            RichText::new("ADD TO")
                .font(theme::title_font(13.0))
                .color(theme::GOLD),
        );
        let current = state.library.target.clone().unwrap_or_default();
        let label = state
            .installations
            .iter()
            .find(|i| i.name == current)
            .map(|i| format!("{} ({})", i.name, i.mc_version))
            .unwrap_or_default();
        ui.add_enabled_ui(!busy, |ui| {
            egui::ComboBox::from_id_salt("library_target")
                .selected_text(label)
                .width(260.0)
                .show_ui(ui, |ui| {
                    for inst in &state.installations {
                        let text = format!("{} ({})", inst.name, inst.mc_version);
                        if ui.selectable_label(inst.name == current, text).clicked() {
                            state.library.target = Some(inst.name.clone());
                        }
                    }
                });
        })
        .response
        .on_disabled_hover_text("Wait for the current download to finish");

        ui.add_space(16.0);
        ui.add_enabled_ui(!busy, |ui| {
            for (kind, text) in [
                (CatalogKind::Mod, "Mods"),
                (CatalogKind::ResourcePack, "Resource Packs"),
            ] {
                if ui
                    .selectable_label(
                        state.library.kind == kind,
                        RichText::new(text).font(theme::title_font(13.0)),
                    )
                    .clicked()
                {
                    state.library.kind = kind;
                }
            }
        });
    });
    if state.settings.curseforge_api_key.is_none() {
        ui.label(
            RichText::new(
                "CurseForge is not searched. Add a CurseForge API key in Settings to search it too.",
            )
            .weak()
            .small(),
        );
    }
    ui.add_space(8.0);

    ensure_browser(state);

    // ---- The browser -------------------------------------------------------
    let Some(mut browser) = state.library.browser.take() else {
        return;
    };
    // Results fill the tab.
    browser.set_results_max_height(ui.available_height());
    let data_dir = state.data_dir.clone();
    let runtime = state.runtime.clone();
    let frame = ui
        .push_id("library_browser", |ui| {
            browser.draw(ui, &data_dir, &runtime)
        })
        .inner;
    let mode = Some(browser.mode.clone());
    state.library.browser = Some(browser);
    state.apply_browser_frame(frame, mode);
}
