//! "Import existing folder" mode of the New Installation wizard.
//!
//! The user picks a Minecraft folder (one of the launcher folders found on
//! this computer, the native folder dialog, or a pasted path). It is
//! scanned in the background ([`mc_manager::core::import::scan_folder`])
//! and everything found is shown: client or server, launcher, mod loader,
//! Minecraft version, mods, resource packs, configs, worlds — each group
//! with a checkbox (and per-item checkboxes). **IMPORT & CREATE** creates
//! the installation right away (fail-fast name/version validation) and
//! copies the files in the wizard's background job, followed by the
//! usual client-file install and Java prefetch.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{mpsc, Arc};

use eframe::egui::{self, RichText, Ui};
use tokio::runtime::Handle;

use mc_manager::core::client_install::new_cancel_token;
use mc_manager::core::import::{
    self as importer, format_bytes, FolderCandidate, FolderKind, ImportCategory, ImportError,
    ImportProgress, ImportRequest, ImportScan,
};
use mc_manager::model::installation;

use crate::app::AppState;
use crate::theme;
use crate::ui::wizard::{self, CreateEvent, Creating, JobResult};

/// Label of the button that opens the import mode.
pub const OPEN_IMPORT_LABEL: &str = "Import existing folder…";
/// Label of the final import button.
pub const IMPORT_BUTTON_LABEL: &str = "IMPORT & CREATE";

/// State of the import view.
pub struct ImportView {
    /// The folder path being typed / scanned.
    pub path: String,
    /// Launcher folders found on this computer.
    pub candidates: Vec<FolderCandidate>,
    /// The last successful scan (its items carry the include toggles).
    pub scan: Option<ImportScan>,
    /// Installation name (prefilled from the scan).
    pub name: String,
    /// Minecraft version (prefilled from the scan; editable).
    pub version: String,
    /// Scan / validation / create error.
    pub error: Option<String>,
    /// Categories whose item list is expanded.
    pub expanded: HashSet<ImportCategory>,
    /// Download the client files + Java after the copy (tests turn it
    /// off to stay offline).
    pub(crate) install_client: bool,
    scan_rx: Option<mpsc::Receiver<Result<ImportScan, String>>>,
    picker_rx: Option<mpsc::Receiver<Result<Option<PathBuf>, String>>>,
}

impl Default for ImportView {
    fn default() -> Self {
        Self::new()
    }
}

impl ImportView {
    /// A fresh view listing the launcher folders on this computer.
    pub fn new() -> Self {
        Self::with_candidates(importer::find_candidates())
    }

    /// A fresh view with explicit candidates (tests).
    pub fn with_candidates(candidates: Vec<FolderCandidate>) -> Self {
        ImportView {
            path: String::new(),
            candidates,
            scan: None,
            name: String::new(),
            version: String::new(),
            error: None,
            expanded: HashSet::new(),
            install_client: true,
            scan_rx: None,
            picker_rx: None,
        }
    }

    /// A scan or the folder dialog is running.
    pub fn is_busy(&self) -> bool {
        self.scan_rx.is_some() || self.picker_rx.is_some()
    }

    pub fn is_scanning(&self) -> bool {
        self.scan_rx.is_some()
    }

    /// Scan `path` in the background (sizes of big worlds take a moment).
    pub fn start_scan(&mut self, path: String, runtime: &Handle) {
        let trimmed = path.trim().trim_matches('"').to_string();
        self.path = trimmed.clone();
        self.error = None;
        if trimmed.is_empty() {
            self.error = Some("Pick or paste a folder first.".to_string());
            return;
        }
        let (tx, rx) = mpsc::channel();
        self.scan_rx = Some(rx);
        runtime.spawn_blocking(move || {
            let result = importer::scan_folder(std::path::Path::new(&trimmed))
                .map_err(|err| err.to_string());
            let _ = tx.send(result);
        });
    }

    /// Open the native folder dialog in the background.
    pub fn start_picker(&mut self) {
        let (tx, rx) = mpsc::channel();
        self.picker_rx = Some(rx);
        std::thread::spawn(move || {
            let result = mc_manager::core::file_manager::pick_folder(
                "Pick a Minecraft folder (.minecraft, an instance or a server)",
            )
            .map_err(|err| err.to_string());
            let _ = tx.send(result);
        });
    }

    /// Take a finished scan: prefill name + version.
    pub fn apply_scan(&mut self, result: Result<ImportScan, String>) {
        match result {
            Ok(scan) => {
                self.name = scan.name.clone();
                self.version = scan.mc_version.clone().unwrap_or_default();
                self.expanded.clear();
                self.error = None;
                self.scan = Some(scan);
            }
            Err(err) => {
                self.scan = None;
                self.error = Some(err);
            }
        }
    }

    /// Drain the background scan / folder dialog.
    pub fn poll(&mut self, runtime: &Handle) {
        if let Some(rx) = &self.scan_rx {
            match rx.try_recv() {
                Ok(result) => {
                    self.scan_rx = None;
                    self.apply_scan(result);
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => {
                    self.scan_rx = None;
                    self.error = Some("The folder scan stopped unexpectedly.".to_string());
                }
            }
        }
        if let Some(rx) = &self.picker_rx {
            match rx.try_recv() {
                Ok(result) => {
                    self.picker_rx = None;
                    match result {
                        Ok(Some(path)) => self.start_scan(path.display().to_string(), runtime),
                        Ok(None) => {}
                        Err(err) => self.error = Some(err),
                    }
                }
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => self.picker_rx = None,
            }
        }
    }

    /// The import request, or why Import is not possible yet.
    pub fn request(&self) -> Result<ImportRequest, String> {
        if self.scan.is_none() {
            return Err("Scan a folder first.".to_string());
        }
        let name = self.name.trim();
        installation::validate_name(name).map_err(|err| err.to_string())?;
        let version = self.version.trim();
        if version.is_empty() {
            return Err(ImportError::MissingVersion.to_string());
        }
        Ok(ImportRequest {
            name: name.to_string(),
            mc_version: version.to_string(),
        })
    }
}

/// What the view asks the app to do.
enum Action {
    None,
    /// Back to the normal wizard steps.
    Back,
    /// Close the whole wizard.
    Close,
    Scan(String),
    Import,
}

/// Draw the import view (the wizard delegates here while it is open).
pub fn ui(state: &mut AppState, ui: &mut Ui) {
    let runtime = state.runtime.clone();
    let action = {
        let Some(view) = state.wizard.as_mut().and_then(|w| w.import.as_mut()) else {
            return;
        };
        view.poll(&runtime);
        draw(ui, view)
    };
    match action {
        Action::None => {}
        Action::Back => {
            if let Some(w) = state.wizard.as_mut() {
                w.import = None;
            }
        }
        Action::Close => state.wizard = None,
        Action::Scan(path) => {
            if let Some(view) = state.wizard.as_mut().and_then(|w| w.import.as_mut()) {
                view.start_scan(path, &runtime);
            }
        }
        Action::Import => {
            if let Err(msg) = do_import(state) {
                if let Some(view) = state.wizard.as_mut().and_then(|w| w.import.as_mut()) {
                    view.error = Some(msg.clone());
                }
                state.fail("import installation", msg, None);
            }
        }
    }
}

fn draw(ui: &mut Ui, view: &mut ImportView) -> Action {
    let mut action = Action::None;
    ui.horizontal(|ui| {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(24.0, 24.0), egui::Sense::hover());
        theme::pixel_icon(&ui.painter_at(rect), rect, theme::PixelIcon::GrassBlock);
        ui.add_space(4.0);
        theme::shadow_title(ui, "IMPORT INSTALLATION", 20.0, theme::GOLD);
    });
    ui.add_space(6.0);
    ui.label(
        RichText::new(
            "Pick a Minecraft folder: a .minecraft folder, a launcher instance (CurseForge, \
             Prism, Modrinth App, GDLauncher, ATLauncher) or a dedicated server folder. \
             Files are copied — the original folder is never changed.",
        )
        .color(theme::TEXT_WEAK),
    );
    ui.add_space(8.0);

    // Folder row.
    ui.horizontal(|ui| {
        ui.label("Folder");
        let edit = ui.add(
            egui::TextEdit::singleline(&mut view.path)
                .margin(theme::INPUT_MARGIN)
                .desired_width((ui.available_width() - 230.0).max(200.0))
                .hint_text(
                    RichText::new(r"e.g. C:\Users\you\AppData\Roaming\.minecraft")
                        .color(theme::TEXT_WEAK),
                ),
        );
        let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        let browse = theme::BlockButton::new("Browse…")
            .enabled(view.picker_rx.is_none())
            .show(ui)
            .on_hover_text("Choose the folder in a folder dialog");
        if browse.clicked() {
            view.start_picker();
        }
        let scan = theme::BlockButton::new("Scan")
            .accent()
            .enabled(!view.is_scanning())
            .show(ui);
        if scan.clicked() || enter {
            action = Action::Scan(view.path.clone());
        }
    });
    ui.add_space(8.0);

    let footer_height = 64.0;
    let body_height = (ui.available_height() - footer_height).max(120.0);
    egui::ScrollArea::vertical()
        .id_salt("import-body")
        .max_height(body_height)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            if view.is_scanning() {
                ui.horizontal(|ui| {
                    ui.spinner();
                    ui.label(format!("Scanning {}…", view.path));
                });
                ui.add_space(8.0);
            }
            if let Some(err) = &view.error {
                ui.label(RichText::new(err).color(theme::ERROR));
                ui.add_space(8.0);
            }
            match view.scan.is_some() {
                true => draw_scan(ui, view),
                false => {
                    if let Some(path) = draw_candidates(ui, view) {
                        action = Action::Scan(path);
                    }
                }
            }
        });

    // Footer.
    theme::separator(ui);
    ui.add_space(8.0);
    ui.horizontal(|ui| {
        if theme::BlockButton::new("Cancel").show(ui).clicked() {
            action = Action::Close;
        }
        if theme::BlockButton::new("◀ Back")
            .show(ui)
            .on_hover_text("Create a new installation from scratch instead")
            .clicked()
        {
            action = Action::Back;
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let ready = view.request();
            let button = theme::GrassButton::new(IMPORT_BUTTON_LABEL)
                .size(15.0)
                .enabled(ready.is_ok() && !view.is_scanning())
                .show(ui);
            let clicked = button.clicked();
            if let Err(why) = &ready {
                button.on_hover_text(why);
            }
            if clicked {
                action = Action::Import;
            }
            if let Some(scan) = &view.scan {
                let (files, bytes) = scan.included_totals();
                ui.label(
                    RichText::new(format!("Copies {files} files ({})", format_bytes(bytes)))
                        .color(theme::TEXT_WEAK),
                );
            }
        });
    });
    action
}

/// The launcher folders found on this computer; returns a clicked path.
fn draw_candidates(ui: &mut Ui, view: &ImportView) -> Option<String> {
    let mut picked = None;
    theme::BlockPanel::new()
        .title("FOUND ON THIS COMPUTER")
        .show(ui, |ui| {
            if view.candidates.is_empty() {
                ui.label(
                    RichText::new(
                        "No launcher folders were found in their usual places — use Browse… \
                         or paste the folder path above.",
                    )
                    .color(theme::TEXT_WEAK),
                );
                return;
            }
            for candidate in &view.candidates {
                let button = theme::BlockButton::new(&candidate.label)
                    .fill_width()
                    .show(ui)
                    .on_hover_text(candidate.path.display().to_string());
                if button.clicked() {
                    picked = Some(candidate.path.display().to_string());
                }
            }
        });
    picked
}

fn review_row(ui: &mut Ui, label: &str, add: impl FnOnce(&mut Ui)) {
    ui.horizontal(|ui| {
        ui.add_sized(
            [130.0, 20.0],
            egui::Label::new(RichText::new(label).color(theme::TEXT_WEAK)),
        );
        add(ui);
    });
}

fn draw_scan(ui: &mut Ui, view: &mut ImportView) {
    let ImportView {
        scan,
        version,
        name,
        expanded,
        ..
    } = view;
    let Some(scan) = scan.as_mut() else {
        return;
    };
    // Two columns: what was found | what to copy.
    ui.set_max_width(ui.available_width());
    ui.columns(2, |cols| {
        let (left, right) = cols.split_at_mut(1);
        left[0].set_max_width(left[0].available_width() - 6.0);
        draw_found(&mut left[0], scan, version, name);
        draw_copy(&mut right[0], scan, expanded);
    });
}

fn draw_found(ui: &mut Ui, scan: &ImportScan, version: &mut String, name: &mut String) {
    theme::BlockPanel::new()
        .title("WHAT WAS FOUND")
        .show(ui, |ui| {
            review_row(ui, "Type", |ui| {
                ui.label(RichText::new(scan.kind.label()).color(theme::TEXT));
            });
            review_row(ui, "Launcher", |ui| {
                ui.label(scan.launcher.label());
            });
            review_row(ui, "Mod loader", |ui| {
                ui.label(RichText::new(scan.loader.display()).color(theme::GOLD));
            });
            review_row(ui, "Minecraft version", |ui| {
                ui.add(
                    egui::TextEdit::singleline(version)
                        .margin(theme::INPUT_MARGIN)
                        .desired_width(120.0)
                        .hint_text(RichText::new("e.g. 1.21.1").color(theme::TEXT_WEAK)),
                );
            });
            if let Some(how) = &scan.version_source {
                if scan.mc_version.as_deref() == Some(version.trim()) {
                    review_row(ui, "", |ui| {
                        ui.label(
                            RichText::new(format!("detected from {how}")).color(theme::TEXT_WEAK),
                        );
                    });
                }
            }
            review_row(ui, "Installation name", |ui| {
                ui.add(
                    egui::TextEdit::singleline(name)
                        .margin(theme::INPUT_MARGIN)
                        .desired_width(ui.available_width().min(320.0)),
                );
            });
            let summary = format!(
                "{} mods · {} resource packs · {} worlds",
                scan.mods.len(),
                scan.resource_packs.len(),
                scan.worlds.len()
            );
            review_row(ui, "Contents", |ui| {
                ui.label(summary);
            });
            if scan.kind == FolderKind::Server {
                ui.label(
                    RichText::new(
                        "The dedicated server is switched on for the new installation; its \
                     server.properties, worlds and player lists go to the server folder.",
                    )
                    .color(theme::TEXT_WEAK),
                );
            }
        });

    if !scan.warnings.is_empty() {
        ui.add_space(6.0);
        theme::BlockPanel::new()
            .title("GOOD TO KNOW")
            .border(theme::ORANGE)
            .show(ui, |ui| {
                for warning in &scan.warnings {
                    ui.label(RichText::new(format!("⚠ {warning}")).color(theme::ORANGE));
                }
            });
    }

    if !scan.skipped.is_empty() {
        ui.add_space(6.0);
        ui.label(RichText::new("Not copied:").color(theme::TEXT_WEAK));
        for line in &scan.skipped {
            ui.label(RichText::new(format!("  · {line}")).color(theme::TEXT_WEAK));
        }
    }
}

fn draw_copy(ui: &mut Ui, scan: &mut ImportScan, expanded: &mut HashSet<ImportCategory>) {
    theme::BlockPanel::new()
        .title("WHAT TO COPY")
        .show(ui, |ui| {
            for category in scan.categories() {
                let (files, bytes) = scan.category_totals(category);
                let count = scan.items_in(category).count();
                let state = scan.category_state(category);
                let mut on = state != Some(false);
                ui.horizontal(|ui| {
                    let label = if count > 1 || category == ImportCategory::Mods {
                        format!(
                            "{} — {count} ({files} files, {})",
                            category.label(),
                            format_bytes(bytes)
                        )
                    } else {
                        format!(
                            "{} — {files} files, {}",
                            category.label(),
                            format_bytes(bytes)
                        )
                    };
                    let label = if state.is_none() {
                        format!("{label} · some")
                    } else {
                        label
                    };
                    if theme::BlockCheckbox::new(&mut on, label).show(ui).changed() {
                        scan.set_category(category, on);
                    }
                    let open = expanded.contains(&category);
                    let toggle = if open { "Hide" } else { "Show" };
                    if theme::BlockButton::new(toggle)
                        .size(11.0)
                        .show(ui)
                        .clicked()
                    {
                        if open {
                            expanded.remove(&category);
                        } else {
                            expanded.insert(category);
                        }
                    }
                });
                if expanded.contains(&category) {
                    ui.indent(("import-items", category.label()), |ui| {
                        for item in scan.items.iter_mut().filter(|i| i.category == category) {
                            let mut detail =
                                format!("{} ({})", item.label, format_bytes(item.bytes));
                            if category == ImportCategory::Mods {
                                if let Some(m) = scan
                                    .mods
                                    .iter()
                                    .find(|m| item.dest.file_name().is_some_and(|f| *f == *m.file))
                                {
                                    if let Some(v) = &m.version {
                                        detail = format!("{} {v} — {}", m.name, m.file);
                                    } else {
                                        detail = format!("{} — {}", m.name, m.file);
                                    }
                                }
                            }
                            theme::BlockCheckbox::new(&mut item.include, detail).show(ui);
                        }
                    });
                }
            }
            if scan.items.is_empty() {
                ui.label(
                    RichText::new("Nothing to copy — the installation is created empty.")
                        .color(theme::TEXT_WEAK),
                );
            }
        });
}

// ---------------------------------------------------------------------------
// The import job
// ---------------------------------------------------------------------------

/// IMPORT & CREATE: create the installation now (fail-fast), then copy +
/// install client files in the wizard's background job.
pub(crate) fn do_import(state: &mut AppState) -> Result<(), String> {
    let (scan, request, install_client) = {
        let view = state
            .wizard
            .as_ref()
            .and_then(|w| w.import.as_ref())
            .ok_or_else(|| "the import view is closed".to_string())?;
        let request = view.request()?;
        (
            view.scan.clone().expect("request() checked the scan"),
            request,
            view.install_client,
        )
    };
    let inst = importer::create_installation_for(&state.data_dir, &scan, &request)
        .map_err(|err| err.to_string())?;
    tracing::info!(
        name = %inst.name,
        version = %inst.mc_version,
        from = %scan.root.display(),
        "import: installation created, copying files"
    );
    spawn_import_job(state, inst, scan, install_client);
    Ok(())
}

fn spawn_import_job(
    state: &mut AppState,
    inst: installation::Installation,
    scan: ImportScan,
    install_client: bool,
) {
    let data_dir = state.data_dir.clone();
    let runtime = state.runtime.clone();
    let Some(w) = state.wizard.as_mut() else {
        return;
    };
    let cancel = new_cancel_token();
    let (tx, rx) = mpsc::channel();
    let name = inst.name.clone();
    let version = inst.mc_version.clone();
    w.creating = Some(Creating::new(
        name.clone(),
        version.clone(),
        Arc::clone(&cancel),
        true,
        rx,
    ));

    runtime.spawn(async move {
        let copy = {
            let data_dir = data_dir.clone();
            let cancel = Arc::clone(&cancel);
            let tx = tx.clone();
            tokio::task::spawn_blocking(move || {
                let mut inst = inst;
                let mut report = |p: ImportProgress| {
                    let _ = tx.send(CreateEvent::Progress {
                        files_done: p.files_done,
                        files_total: p.files_total,
                        current: Some(p.current),
                    });
                };
                importer::copy_into(&data_dir, &mut inst, &scan, &cancel, &mut report)
            })
            .await
        };
        let mut outcome = match copy {
            Ok(Ok(summary)) => {
                tracing::info!(installation = %name, ?summary, "import: files copied");
                JobResult::Ok
            }
            Ok(Err(ImportError::Cancelled)) => JobResult::Cancelled,
            Ok(Err(err)) => {
                // Nothing usable was created: remove the half-copied
                // installation (Retry imports again from scratch).
                let _ = installation::delete_installation(&data_dir, &name);
                JobResult::Failed(format!("could not import the folder: {err}"))
            }
            Err(err) => {
                let _ = installation::delete_installation(&data_dir, &name);
                JobResult::Failed(format!("the import task stopped unexpectedly: {err}"))
            }
        };
        if matches!(outcome, JobResult::Ok) && install_client {
            outcome = wizard::install_client_files(&data_dir, &version, &cancel, &tx).await;
        }
        if matches!(outcome, JobResult::Ok) && install_client {
            outcome = wizard::prefetch_java(&data_dir, &version, &cancel, &tx).await;
        }
        if matches!(outcome, JobResult::Ok) && install_client {
            outcome = wizard::install_loader(&data_dir, &name, &cancel, &tx).await;
        }
        let event = match outcome {
            JobResult::Ok => CreateEvent::Finished {
                ok: true,
                cancelled: false,
                error: None,
            },
            JobResult::Cancelled => CreateEvent::Finished {
                ok: false,
                cancelled: true,
                error: None,
            },
            JobResult::Failed(msg) => CreateEvent::Finished {
                ok: false,
                cancelled: false,
                error: Some(msg),
            },
        };
        let _ = tx.send(event);
    });
}

/// Retry after a failed import job: when the copy failed the installation
/// was removed, so the whole import runs again; when only the client file
/// download failed, just that is retried. Returns false when this is not
/// an import (the caller retries the normal create job).
pub(crate) fn retry(state: &mut AppState) -> bool {
    let Some(w) = state.wizard.as_mut() else {
        return false;
    };
    let Some(creating) = w.creating.as_ref() else {
        return false;
    };
    if !creating.imported {
        return false;
    }
    let name = creating.name.clone();
    if installation::installation_dir(&state.data_dir, &name).is_dir() {
        return false; // copied fine — only the client install failed
    }
    w.creating = None;
    if let Err(msg) = do_import(state) {
        if let Some(view) = state.wizard.as_mut().and_then(|w| w.import.as_mut()) {
            view.error = Some(msg.clone());
        }
        state.fail("import installation", msg, None);
    }
    true
}
