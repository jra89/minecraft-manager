//! The reusable mod / resource pack browser panel.
//!
//! Used in two places:
//!
//! - the **New Installation wizard** (Mods and Resource Packs steps), whose
//!   list is installed when the installation is created;
//! - for an **existing installation** (Browse Mods / Browse Packs and the
//!   Library tab), where "Add Selected" adds the list right away.
//!
//! The panel searches the unified [`Catalog`] (Modrinth always, CurseForge
//! when keyed): the search box debounces ~300 ms behind typing and runs the
//! search on the shared tokio runtime. It also takes one or more pasted
//! project links. Ticked results and linked projects go on the
//! [`PickList`], which stays across searches.
//!
//! Files are downloaded through [`HttpModDownloader`] inside
//! `spawn_blocking` and installed via `core::mod_install`, which verifies
//! sha512 when the source provides it and keeps the installation manifest
//! atomic.

use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText, Sense, Ui};
use tokio::runtime::Handle;

use mc_manager::core::loader::Loader;
use mc_manager::core::mod_install::{
    add_mod_with_downloader, add_pack_with_downloader, HttpModDownloader,
};
use mc_manager::model::settings::Settings;
use mc_manager::mods::catalog::{
    loader_label, Catalog, CatalogHit, CatalogKind, CatalogSearch, CatalogVersionFile,
    SourceFailure,
};
use mc_manager::mods::link::parse_project_links;

use crate::theme;
use crate::ui::picks::PickList;

/// How long the search waits after the user stops typing before it runs.
const SEARCH_DEBOUNCE: Duration = Duration::from_millis(300);
/// The results list scrolls beyond this height.
const RESULTS_MAX_HEIGHT: f32 = 340.0;
/// Room kept below the results for the button and the activity lines.
const FOOTER_HEIGHT: f32 = 140.0;

/// What the picked mods or packs are for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BrowserMode {
    /// Wizard: the list is installed when the new installation is created.
    Wizard,
    /// Existing installation (by name): "Add Selected" adds the list, one
    /// file at a time.
    Installation(String),
}

impl BrowserMode {
    pub fn is_wizard(&self) -> bool {
        matches!(self, BrowserMode::Wizard)
    }
}

/// What the caller should do after [`ModBrowser::draw`].
pub enum BrowserAction {
    /// Nothing to do.
    None,
    /// The installation has no mod loader yet: add this one, then the files.
    AddWithLoader {
        loader: Loader,
        files: Vec<CatalogVersionFile>,
    },
    /// The user accepted another Minecraft version, for a result or a list
    /// that does not run on the current one: switch the installation (or
    /// the wizard's choice) to this version. The caller applies it and
    /// then calls [`ModBrowser::switch_game_version`] so the search re-runs.
    SwitchVersion(String),
}

/// Per-frame output of [`ModBrowser::draw`].
pub struct BrowserFrame {
    pub action: BrowserAction,
    /// Per-file status messages to surface as toasts (one per added
    /// file), each with its kind (success/error) so the toast border
    /// matches; failures carry the friendly one-liner as the message and
    /// the full error as the expandable detail (plus a Retry that
    /// re-downloads the file).
    pub toasts: Vec<crate::app::ToastRequest>,
    /// The "Add Selected" batch finished — the caller should refresh the
    /// installation list so counts and details update.
    pub add_finished: bool,
    /// At least one file of the finished batch was actually added
    /// (the caller can then trigger the automatic backup).
    pub added_any: bool,
}

enum BrowserEvent {
    /// A debounced search completed.
    Results { search: CatalogSearch },
    /// One file of the add batch finished (or failed). `vf` is the
    /// version file when one was known (a download failure keeps it so a
    /// Retry can re-download; "no downloadable version" has none).
    AddFile {
        title: String,
        file: String,
        /// Boxed to keep this enum small for its unit variants
        /// (`large_enum_variant`); the file is rarely needed at all.
        vf: Option<Box<CatalogVersionFile>>,
        error: Option<String>,
    },
    /// The whole add batch finished.
    AddFinished,
}

#[derive(Default)]
struct SearchState {
    /// The typed query.
    query: String,
    /// The query whose results are shown (or in flight).
    searched_query: String,
    /// A search is in flight.
    loading: bool,
    /// At least one search completed.
    searched: bool,
    /// When the current pending query started (debounce clock).
    pending_since: Option<Instant>,
    /// The query the pending clock was started for.
    pending_query: Option<String>,
    /// Results of the last completed search.
    results: Vec<CatalogHit>,
    /// Name matches of the last search that do not support the
    /// installation's Minecraft version (shown, not selectable).
    other_versions: Vec<CatalogHit>,
    /// Sources that failed in the last search.
    failures: Vec<SourceFailure>,
    /// Explanation for a pasted-link search (wrong type, needs a
    /// CurseForge key, …).
    notice: Option<String>,
    /// Pasted links resolved to these hits: put them on the list on the next
    /// frame (looking up their files needs the runtime).
    auto_select: Vec<String>,
    /// Recent activity lines (add results), newest last.
    activity: Vec<String>,
    /// An add batch is in flight.
    adding: bool,
    add_done: usize,
    add_total: usize,
    /// The open "Switch to version X?" confirmation: (hit key, version).
    switch_confirm: Option<(String, String)>,
    /// The confirmation's Switch button was clicked this frame.
    switch_requested: Option<String>,
    /// The hit the switch to this version was for; it goes on the list then.
    pick_after_switch: Option<(String, CatalogHit)>,
    tx: Option<mpsc::Sender<BrowserEvent>>,
    rx: Option<mpsc::Receiver<BrowserEvent>>,
}

/// The reusable browser panel (see the module docs).
pub struct ModBrowser {
    pub mode: BrowserMode,
    pub kind: CatalogKind,
    /// Window / header title ("Browse Mods" / "Browse Resource Packs").
    pub title: String,
    /// The Minecraft version to prefer for "latest compatible" (the
    /// installation's version, or the wizard's chosen one).
    game_version: Option<String>,
    catalog: Arc<Catalog>,
    /// Only offer mods for this loader.
    loader: Option<String>,
    /// The CurseForge key and loader `catalog` was built with (see
    /// [`ModBrowser::sync_settings`]).
    catalog_inputs: (Option<String>, Option<String>),
    /// Debounce for new searches (shortened in tests).
    debounce: Duration,
    /// Max height of the scrolling results list (taller when embedded
    /// in the Library tab).
    results_max_height: f32,
    picks: PickList,
    state: SearchState,
}

impl ModBrowser {
    /// Background work is in flight or about to start (a search, its
    /// debounce timer, the lookup of files, an add batch):
    /// the app keeps repainting so results and progress appear without
    /// the user having to move the mouse.
    pub fn is_busy(&self) -> bool {
        let s = &self.state;
        s.loading || s.pending_since.is_some() || s.adding || self.picks.is_working()
    }

    /// Build a browser from the app settings (Modrinth always, CurseForge
    /// when a key is configured).
    pub fn new(
        mode: BrowserMode,
        kind: CatalogKind,
        game_version: Option<String>,
        settings: &Settings,
    ) -> Self {
        let catalog = Catalog::from_settings(settings);
        Self {
            catalog_inputs: (settings.curseforge_api_key.clone(), None),
            ..Self::with_catalog(mode, kind, game_version, catalog)
        }
    }

    /// Build a browser around an explicit catalog (tests).
    pub fn with_catalog(
        mode: BrowserMode,
        kind: CatalogKind,
        game_version: Option<String>,
        catalog: Catalog,
    ) -> Self {
        let title = match kind {
            CatalogKind::Mod => "Browse Mods".to_string(),
            CatalogKind::ResourcePack => "Browse Resource Packs".to_string(),
        };
        Self {
            mode,
            kind,
            title,
            game_version: non_empty(game_version),
            catalog: Arc::new(catalog),
            loader: None,
            catalog_inputs: (None, None),
            debounce: SEARCH_DEBOUNCE,
            results_max_height: RESULTS_MAX_HEIGHT,
            picks: PickList::new(kind),
            state: SearchState::default(),
        }
    }

    /// Update the preferred Minecraft version (e.g. when the wizard's
    /// version choice changes).
    pub fn set_game_version(&mut self, game_version: Option<String>) {
        self.game_version = non_empty(game_version);
    }

    /// The Minecraft version the browser searches for.
    pub fn game_version(&self) -> Option<&str> {
        self.game_version.as_deref()
    }

    /// Follow a Minecraft version switch (after a confirmed
    /// [`BrowserAction::SwitchVersion`]): use `game_version` from now on,
    /// and search the current query again so the results match.
    pub fn switch_game_version(&mut self, game_version: Option<String>, runtime: &Handle) {
        self.game_version = non_empty(game_version);
        if let Some((version, hit)) = self.state.pick_after_switch.take() {
            if self.game_version.as_ref() == Some(&version) {
                self.picks.add(hit, &self.catalog, runtime);
            }
        }
        self.restart_search(runtime);
    }

    /// Only offer mods for `loader` from the next
    /// [`ModBrowser::sync_settings`] on. Resource packs work with any loader.
    pub fn set_loader(&mut self, loader: Option<&str>) {
        if self.kind == CatalogKind::Mod {
            self.loader = loader.map(str::to_string);
        }
    }

    /// Follow a changed CurseForge key or mod loader: rebuild the catalog and
    /// search the current query again. Waits for work in flight, whose
    /// results belong to the old catalog (call this once per frame).
    pub fn sync_settings(&mut self, settings: &Settings, runtime: &Handle) {
        let inputs = (settings.curseforge_api_key.clone(), self.loader.clone());
        if self.catalog_inputs == inputs || self.has_work_in_flight() {
            return;
        }
        let catalog = Catalog::from_settings(settings).with_loader(self.loader.as_deref());
        self.catalog_inputs = inputs;
        self.replace_catalog(catalog, runtime);
    }

    fn has_work_in_flight(&self) -> bool {
        self.state.loading || self.state.adding || self.picks.is_working()
    }

    fn replace_catalog(&mut self, catalog: Catalog, runtime: &Handle) {
        self.catalog = Arc::new(catalog);
        self.restart_search(runtime);
    }

    /// Drop everything found so far and search the current query again.
    fn restart_search(&mut self, runtime: &Handle) {
        self.state.switch_confirm = None;
        self.state.switch_requested = None;
        self.state.other_versions.clear();
        self.state.results.clear();
        self.state.searched_query.clear();
        if !self.state.query.trim().is_empty() {
            self.start_search(runtime);
        }
    }

    /// Open the "Switch to version X?" confirmation for the hit with
    /// `key` (what its button does; tests drive it directly).
    pub fn request_switch(&mut self, key: &str) {
        let version = self
            .state
            .other_versions
            .iter()
            .find(|h| h.key == key)
            .and_then(CatalogHit::suggested_game_version);
        self.state.switch_confirm = version.map(|v| (key.to_string(), v));
    }

    /// Confirm the open switch (the confirmation's Switch button; tests).
    pub fn confirm_switch(&mut self) {
        if let Some((key, version)) = self.state.switch_confirm.take() {
            let hit = self.state.other_versions.iter().find(|h| h.key == key);
            self.state.pick_after_switch = hit.map(|hit| (version.clone(), hit.clone()));
            self.state.switch_requested = Some(version);
        }
    }

    /// The version of the open switch confirmation, if any (tests).
    #[allow(dead_code)]
    pub fn switch_confirm_version(&self) -> Option<&str> {
        self.state.switch_confirm.as_ref().map(|(_, v)| v.as_str())
    }

    /// Shorten the search debounce (test hook; the UI uses the 300 ms
    /// default).
    #[allow(dead_code)]
    pub fn set_debounce(&mut self, debounce: Duration) {
        self.debounce = debounce;
    }

    /// Set the max height of the scrolling results list.
    pub fn set_results_max_height(&mut self, height: f32) {
        self.results_max_height = height.max(120.0);
    }

    /// The typed query (kept across Library tab rebuilds).
    pub fn query(&self) -> &str {
        &self.state.query
    }

    /// Set the query programmatically (Library tab rebuilds, tests).
    pub fn set_query(&mut self, query: &str) {
        self.state.query = query.to_string();
    }

    /// The current results (tests).
    #[allow(dead_code)]
    pub fn results(&self) -> &[CatalogHit] {
        &self.state.results
    }

    /// A search is in flight (tests / UI).
    #[allow(dead_code)]
    pub fn loading(&self) -> bool {
        self.state.loading
    }

    /// An add batch is in flight (tests / UI).
    #[allow(dead_code)]
    pub fn is_adding(&self) -> bool {
        self.state.adding
    }

    /// The picked mods or packs.
    pub fn picks(&self) -> &PickList {
        &self.picks
    }

    /// Empty the list, because its files are being added.
    pub fn clear_picks(&mut self) {
        self.picks.clear();
    }

    /// The list is not final yet: files or pasted links are being looked up.
    pub fn is_resolving(&self) -> bool {
        let searching = self.state.loading || self.state.pending_since.is_some();
        self.picks.is_working() || searching && !parse_project_links(&self.state.query).is_empty()
    }

    /// Toggle the checkbox for the hit with `key` (the UI does this when
    /// its checkbox flips; tests drive it directly).
    pub fn toggle_hit(&mut self, key: &str, runtime: &Handle) {
        if self.picks.contains(key) {
            self.picks.remove(key);
        } else if let Some(hit) = self.state.results.iter().find(|h| h.key == key) {
            self.picks.add(hit.clone(), &self.catalog, runtime);
        }
    }

    /// Draw the panel. Returns the per-frame output (action + toasts +
    /// finished flag) for the caller to apply (toasts, installation
    /// refresh).
    pub fn draw(&mut self, ui: &mut Ui, data_dir: &Path, runtime: &Handle) -> BrowserFrame {
        let mut frame = BrowserFrame {
            action: BrowserAction::None,
            toasts: Vec::new(),
            add_finished: false,
            added_any: false,
        };
        self.poll_events(&mut frame);

        self.maybe_start_search(runtime);
        for key in std::mem::take(&mut self.state.auto_select) {
            if !self.picks.contains(&key) {
                self.toggle_hit(&key, runtime);
            }
        }
        let installation = match &self.mode {
            BrowserMode::Wizard => None,
            BrowserMode::Installation(name) => Some((data_dir.to_path_buf(), name.clone())),
        };
        self.picks.update(
            self.game_version.as_deref().unwrap_or_default(),
            self.loader.as_deref().and_then(Loader::from_id),
            installation,
            &self.catalog,
            runtime,
        );

        // ---- Search bar --------------------------------------------------
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(format!("SEARCH {}", self.kind.label()))
                    .font(theme::title_font(13.0))
                    .color(theme::GOLD),
            );
            ui.add(
                egui::TextEdit::singleline(&mut self.state.query)
                    .margin(crate::theme::INPUT_MARGIN)
                    .desired_width(420.0)
                    .hint_text(
                        RichText::new(format!(
                            "Search {} or paste Modrinth / CurseForge links…",
                            self.kind.label()
                        ))
                        .color(crate::theme::TEXT_WEAK),
                    ),
            );
            if self.state.loading {
                ui.spinner();
                ui.label(RichText::new("Searching…").weak());
            } else if self.state.searched {
                ui.label(
                    RichText::new(result_count_text(
                        self.state.results.len(),
                        self.state.other_versions.len(),
                    ))
                    .weak(),
                );
            }
        });
        ui.add_space(6.0);

        // ---- Pasted-link note ----------------------------------------------
        if !self.state.loading {
            if let Some(notice) = &self.state.notice {
                ui.label(RichText::new(notice.clone()).color(theme::GOLD).size(12.5));
                ui.add_space(4.0);
            }
        }

        if let Some(version) = self.picks.draw(ui) {
            frame.action = BrowserAction::SwitchVersion(version);
        }

        // ---- Source problems (e.g. Modrinth answering HTTP 522) ----------
        if !self.state.loading && !self.state.failures.is_empty() {
            let mut retry = false;
            for failure in &self.state.failures {
                ui.horizontal(|ui| {
                    ui.label(
                        RichText::new(format!(
                            "⚠ {} — results may be incomplete.",
                            failure.summary()
                        ))
                        .color(theme::ERROR)
                        .size(12.5),
                    )
                    .on_hover_text(failure.message.clone());
                });
            }
            ui.horizontal(|ui| {
                retry = theme::BlockButton::new("Retry search")
                    .size(11.0)
                    .show(ui)
                    .on_hover_text("Search again")
                    .clicked();
            });
            if retry {
                self.retry_search(runtime);
            }
            ui.add_space(4.0);
        }

        // ---- Results -------------------------------------------------------
        let has_others = !self.state.loading && !self.state.other_versions.is_empty();
        if self.state.results.is_empty() {
            if self.state.loading {
                ui.add_space(16.0);
                ui.horizontal_centered(|ui| {
                    ui.spinner();
                    ui.label("Searching…");
                });
            } else if has_others {
                // Nothing compatible, but the name matched — the
                // "not available for this version" list below explains.
                self.draw_other_versions(ui);
            } else if self.state.searched && !self.state.failures.is_empty() {
                browser_empty_state(
                    ui,
                    "Search failed",
                    "The mod database did not answer. Try again in a moment.",
                );
            } else if self.state.searched && self.state.notice.is_some() {
                browser_empty_state(ui, "Nothing found from that link", "See the note above.");
            } else if self.state.searched {
                browser_empty_state(ui, "No results", "Try a different or shorter search term.");
            } else {
                browser_empty_state(
                    ui,
                    &format!("Find {}", self.kind.label()),
                    &format!(
                        "Search {} and tick the ones you want, or paste links to them, one after \
                         another.",
                        self.kind.label()
                    ),
                );
            }
        } else {
            let rows = self.state.results.clone();
            let room = (ui.available_height() - FOOTER_HEIGHT).max(120.0);
            theme::blocky_scroll(
                ui,
                egui::ScrollArea::vertical().max_height(self.results_max_height.min(room)),
                |ui| {
                    for hit in &rows {
                        self.draw_row(ui, hit, runtime);
                    }
                    if has_others {
                        self.draw_other_versions(ui);
                    }
                },
            );
        }
        if let Some(version) = self.state.switch_requested.take() {
            frame.action = BrowserAction::SwitchVersion(version);
        }
        if self.state.searched && !self.state.loading && !self.catalog_has("CurseForge") {
            ui.label(
                RichText::new(
                    "CurseForge is not searched. Add a CurseForge API key in Settings to \
                     search it too.",
                )
                .color(theme::TEXT_WEAK)
                .size(12.0),
            );
        }
        if self.mode.is_wizard() {
            return frame;
        }
        ui.add_space(8.0);
        theme::separator(ui);
        ui.add_space(8.0);

        // ---- Footer: Add Selected + activity ------------------------------
        if let Some(loader) = self.picks.loader_to_add() {
            ui.label(
                RichText::new(format!(
                    "{} is added to this installation too, because your mods need it. A restore \
                     point with its worlds is saved first: worlds opened with mods don't work in \
                     vanilla Minecraft afterwards.",
                    loader.label()
                ))
                .color(theme::GOLD)
                .size(12.5),
            );
            ui.add_space(4.0);
        }
        let resolving = self.is_resolving();
        let add_label = if self.state.adding {
            format!("Adding {}/{}…", self.state.add_done, self.state.add_total)
        } else if resolving {
            "Resolving…".to_string()
        } else {
            format!("Add Selected ({})", self.picks.len())
        };
        let can_add = !self.picks.is_empty()
            && !self.state.adding
            && !resolving
            && self.picks.problem().is_none();
        ui.horizontal(|ui| {
            let add = theme::GrassButton::new(&add_label)
                .size(13.0)
                .enabled(can_add)
                .show(ui);
            let add_clicked = add.clicked();
            add.on_hover_text("Download the files on your list and the mods they need");
            if add_clicked && can_add {
                self.add_picks(&mut frame, data_dir, runtime);
            }
            if self.state.adding {
                ui.spinner();
            }
        });
        for line in self.state.activity.iter().rev().take(3).rev() {
            let color = if line.starts_with('✔') {
                theme::GREEN
            } else {
                theme::ERROR
            };
            ui.label(RichText::new(line.clone()).size(12.0).color(color));
        }
        frame
    }

    // ------------------------------------------------------------------
    // Internals
    // ------------------------------------------------------------------

    fn channel(&mut self) -> mpsc::Sender<BrowserEvent> {
        if self.state.rx.is_none() {
            let (tx, rx) = mpsc::channel();
            self.state.rx = Some(rx);
            self.state.tx = Some(tx.clone());
        }
        self.state
            .tx
            .clone()
            .expect("tx is stored together with rx")
    }

    /// Run the debounce clock and start the search when it is due.
    fn maybe_start_search(&mut self, runtime: &Handle) {
        let query = self.state.query.trim().to_string();
        if query.is_empty() {
            // An empty query clears everything.
            self.state.pending_since = None;
            self.state.pending_query = None;
            // Links are taken out of the field once found; their results stay.
            if !self.state.searched_query.is_empty() {
                self.state.searched_query.clear();
                self.state.results.clear();
                self.state.other_versions.clear();
                self.state.failures.clear();
                self.state.notice = None;
                self.state.auto_select.clear();
                self.state.searched = false;
            }
            return;
        }
        if self.state.loading || query == self.state.searched_query {
            self.state.pending_since = None;
            self.state.pending_query = None;
            return;
        }
        if self.state.pending_query.as_deref() != Some(query.as_str()) {
            // (Re)start the clock for a new query.
            self.state.pending_query = Some(query.clone());
            self.state.pending_since = Some(Instant::now());
            return;
        }
        if let Some(since) = self.state.pending_since {
            if Instant::now() - since >= self.debounce {
                self.start_search(runtime);
            }
        }
    }

    fn start_search(&mut self, runtime: &Handle) {
        let query = self.state.query.trim().to_string();
        if query.is_empty() {
            return;
        }
        self.state.searched_query = query.clone();
        self.state.loading = true;
        self.state.pending_since = None;
        self.state.pending_query = None;
        let tx = self.channel();
        let catalog = Arc::clone(&self.catalog);
        let game_version = self.game_version.clone();
        let kind = self.kind;
        runtime.spawn(async move {
            let search = catalog.search(&query, game_version.as_deref(), kind).await;
            let _ = tx.send(BrowserEvent::Results { search });
        });
    }

    /// Drain finished background work (search / add batch).
    fn poll_events(&mut self, frame: &mut BrowserFrame) {
        let Some(rx) = self.state.rx.take() else {
            return;
        };
        let mut disconnected = false;
        loop {
            match rx.try_recv() {
                Ok(BrowserEvent::Results { search }) => {
                    self.state.loading = false;
                    self.state.searched = true;
                    self.state.pending_since = None;
                    self.state.pending_query = None;
                    self.state.results = search.hits;
                    self.state.other_versions = search.other_versions;
                    self.state.failures = search.failures;
                    self.state.notice = search.notice;
                    self.state.auto_select = search.linked;
                    // Make room for the next link.
                    if !self.state.auto_select.is_empty() && self.state.failures.is_empty() {
                        self.state.query.clear();
                        self.state.searched_query.clear();
                    }
                }
                Ok(BrowserEvent::AddFile {
                    title,
                    file,
                    vf,
                    error,
                }) => {
                    self.state.add_done += 1;
                    match error {
                        None => {
                            frame.added_any = true;
                            self.push_activity(format!("✔ {title} ({file})"));
                            frame.toasts.push(crate::app::ToastRequest::new(
                                theme::ToastKind::Success,
                                format!("Added {title} — {file}"),
                            ));
                        }
                        Some(err) => {
                            // Friendly one-liner as the toast message, full
                            // error in the expandable detail line, Retry
                            // re-downloads the file (installation mode only
                            // — wizard adds happen inside the create job).
                            self.push_activity(format!("✖ {title}: {err}"));
                            let friendly = mc_manager::errors::friendly_error(&err);
                            let friendly_message = friendly.message;
                            let retry = match (&self.mode, vf) {
                                (BrowserMode::Installation(installation), Some(vf)) => {
                                    Some(crate::app::ToastRetry::ModAdd {
                                        installation: installation.clone(),
                                        kind: self.kind,
                                        files: vec![*vf],
                                    })
                                }
                                _ => None,
                            };
                            frame.toasts.push(crate::app::ToastRequest {
                                kind: theme::ToastKind::Error,
                                message: format!("{friendly_message} — {title}"),
                                detail: Some(err),
                                retry,
                            });
                        }
                    }
                }
                Ok(BrowserEvent::AddFinished) => {
                    self.state.adding = false;
                    frame.add_finished = true;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => {
                    // The task side is gone (window closed mid-batch): the
                    // files already written are still in the manifest.
                    disconnected = true;
                    self.state.loading = false;
                    if self.state.adding {
                        self.state.adding = false;
                        frame.add_finished = true;
                    }
                    break;
                }
            }
        }
        if !disconnected {
            self.state.rx = Some(rx);
        }
    }

    fn push_activity(&mut self, line: String) {
        self.state.activity.push(line);
        if self.state.activity.len() > 5 {
            self.state.activity.remove(0);
        }
    }

    /// Add the list to the installation.
    fn add_picks(&mut self, frame: &mut BrowserFrame, data_dir: &Path, runtime: &Handle) {
        let BrowserMode::Installation(name) = self.mode.clone() else {
            return;
        };
        let files = self.picks.files();
        if let Some(loader) = self.picks.loader_to_add() {
            // The list is emptied once the app has started this.
            frame.action = BrowserAction::AddWithLoader { loader, files };
            return;
        }
        self.start_add_files(files, &name, data_dir, runtime);
        self.picks.clear();
    }

    /// Start the background add of an explicit file list.
    fn start_add_files(
        &mut self,
        files: Vec<CatalogVersionFile>,
        installation_name: &str,
        data_dir: &Path,
        runtime: &Handle,
    ) {
        if files.is_empty() {
            return;
        }
        self.state.adding = true;
        self.state.add_done = 0;
        self.state.add_total = files.len();
        let tx = self.channel();
        let kind = self.kind;
        let data_dir = data_dir.to_path_buf();
        let name = installation_name.to_string();
        runtime.spawn(add_task(data_dir, name, kind, files, tx));
    }

    #[cfg(test)]
    pub fn picks_mut(&mut self) -> &mut PickList {
        &mut self.picks
    }

    /// Show `search` as the finished result of `query` (screenshots).
    #[cfg(test)]
    pub fn inject_search_for_test(&mut self, query: &str, search: CatalogSearch) {
        self.state.query = query.to_string();
        self.state.searched_query = query.to_string();
        self.state.searched = true;
        self.state.loading = false;
        self.state.results = search.hits;
        self.state.other_versions = search.other_versions;
        self.state.failures = search.failures;
        self.state.notice = search.notice;
        self.state.auto_select = search.linked;
    }

    /// Whether the catalog searches the source with this badge.
    fn catalog_has(&self, source: &str) -> bool {
        self.catalog.source_names().contains(&source)
    }

    /// Run the current query again (after a failed search).
    fn retry_search(&mut self, runtime: &Handle) {
        if !self.state.loading {
            self.start_search(runtime);
        }
    }

    /// Name matches that exist but do not support this installation's
    /// Minecraft version: shown greyed out with the versions they do
    /// support, so "why can't I find X?" has an answer — plus a
    /// "Switch to X?" button that moves the installation (or the wizard's
    /// choice) to the newest release the project supports.
    fn draw_other_versions(&mut self, ui: &mut Ui) {
        let version = self
            .game_version
            .clone()
            .unwrap_or_else(|| "this version".to_string());
        let wizard = self.mode.is_wizard();
        ui.add_space(6.0);
        ui.label(
            RichText::new(format!("NOT AVAILABLE FOR MINECRAFT {version}"))
                .font(theme::title_font(12.0))
                .color(theme::GOLD),
        );
        let target = if wizard {
            "this new installation"
        } else {
            "the installation"
        };
        ui.label(
            RichText::new(format!(
                "These match your search but have no files for {version}. Use \"Switch to …\" \
                 to move {target} to a version they support."
            ))
            .color(theme::TEXT_WEAK)
            .size(12.0),
        );
        ui.add_space(4.0);
        // Switching while files are being added would mix versions.
        let busy = self.state.adding;
        let others = self.state.other_versions.clone();
        let mut open: Option<String> = None;
        let mut cancel = false;
        let mut confirm = false;
        ui.indent("other_versions", |ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            for hit in &others {
                let suggested = hit.suggested_game_version();
                ui.horizontal(|ui| {
                    let mut title = egui::text::LayoutJob::default();
                    title.append(
                        &hit.title,
                        0.0,
                        egui::TextFormat::simple(
                            egui::FontId::proportional(13.5),
                            theme::TEXT_WEAK,
                        ),
                    );
                    title.append(
                        &format!("  · {}", hit.source),
                        0.0,
                        egui::TextFormat::simple(
                            egui::FontId::proportional(11.0),
                            theme::TEXT_WEAK,
                        ),
                    );
                    ui.label(title);
                    if let Some(target_version) = &suggested {
                        ui.add_space(8.0);
                        let button =
                            theme::BlockButton::new(format!("Switch to {target_version}?"))
                                .size(11.0)
                                .enabled(!busy)
                                .show(ui);
                        let clicked = button.clicked();
                        button.on_hover_text(format!(
                            "Change {target} from Minecraft {version} to {target_version} \
                             (the newest release {} supports)",
                            hit.title
                        ));
                        if clicked && !busy {
                            open = Some(hit.key.clone());
                        }
                    }
                });
                ui.label(
                    RichText::new(hit.support_line())
                        .size(12.0)
                        .color(theme::TEXT_WEAK),
                );
                let confirming = self
                    .state
                    .switch_confirm
                    .as_ref()
                    .filter(|(key, _)| key == &hit.key)
                    .map(|(_, v)| v.clone());
                if let Some(new_version) = confirming {
                    let (switch, back) =
                        self.draw_switch_confirm(ui, &hit.title, &version, &new_version);
                    confirm |= switch;
                    cancel |= back;
                }
                ui.add_space(5.0);
            }
        });
        if let Some(key) = open {
            self.request_switch(&key);
        } else if confirm {
            self.confirm_switch();
        } else if cancel {
            self.state.switch_confirm = None;
        }
    }

    /// The inline "Switch to version X?" confirmation under a hit.
    /// Returns (Switch clicked, Cancel clicked).
    fn draw_switch_confirm(
        &self,
        ui: &mut Ui,
        title: &str,
        old_version: &str,
        new_version: &str,
    ) -> (bool, bool) {
        let mut switch = false;
        let mut cancel = false;
        ui.add_space(4.0);
        egui::Frame::none()
            .fill(theme::adjust_gamma(theme::PANEL, 0.85))
            .stroke(egui::Stroke::new(1.0_f32, theme::GOLD))
            .inner_margin(egui::Margin::same(8.0))
            .show(ui, |ui| {
                ui.set_max_width(560.0);
                let (heading, details) =
                    switch_confirm_text(&self.mode, title, old_version, new_version);
                ui.label(RichText::new(heading).strong().size(13.0));
                for line in details {
                    let color = if line.starts_with('⚠') {
                        theme::GOLD
                    } else {
                        theme::TEXT_WEAK
                    };
                    ui.label(RichText::new(line).size(12.0).color(color));
                }
                ui.add_space(4.0);
                ui.horizontal(|ui| {
                    switch = theme::GrassButton::new(format!("Switch to {new_version}"))
                        .size(12.0)
                        .show(ui)
                        .clicked();
                    cancel = theme::BlockButton::new("Cancel")
                        .size(12.0)
                        .show(ui)
                        .clicked();
                });
            });
        (switch, cancel)
    }

    /// One result row: checkbox, icon placeholder, title, source badge, what
    /// it runs on and downloads, plus a one-line description underneath.
    fn draw_row(&mut self, ui: &mut Ui, hit: &CatalogHit, runtime: &Handle) {
        ui.horizontal(|ui| {
            let mut checked = self.picks.contains(&hit.key);
            let check = theme::BlockCheckbox::new(&mut checked, "").show(ui);
            if check.changed() {
                self.toggle_hit(&hit.key, runtime);
            }

            // Icon placeholder: a beveled tile with the title initial.
            let icon_rect = ui
                .allocate_exact_size(egui::vec2(24.0, 24.0), Sense::hover())
                .0;
            let painter = ui.painter();
            let tile = theme::adjust_gamma(theme::WIDGET, 0.75);
            painter.rect_filled(icon_rect, 0.0, tile);
            theme::bevel_edges(painter, icon_rect, tile, 1.15, 0.55, false);
            let initial: String = hit
                .title
                .chars()
                .next()
                .map(|c| c.to_uppercase().to_string())
                .unwrap_or_default();
            painter.text(
                icon_rect.center(),
                egui::Align2::CENTER_CENTER,
                &initial,
                egui::FontId::monospace(13.0),
                theme::GOLD,
            );

            ui.add(
                egui::Label::new(RichText::new(hit.title.clone()).strong().size(14.0))
                    .wrap_mode(egui::TextWrapMode::Extend),
            );
            let badge = if hit.source == "Modrinth" {
                theme::BlockButton::new(&hit.source)
                    .accent()
                    .size(10.5)
                    .show(ui)
            } else {
                theme::BlockButton::new(&hit.source)
                    .gold()
                    .size(10.5)
                    .show(ui)
            };
            badge.on_hover_text(format!("Source: {}", hit.source));

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(RichText::new(self.version_text_for(hit)).weak().size(12.0));
                // Not every source counts downloads.
                if hit.downloads > 0 {
                    ui.label(RichText::new(format_downloads(hit.downloads)).size(12.0));
                }
            });
        });
        if !hit.description.is_empty() {
            ui.label(RichText::new(hit.description.clone()).weak().size(12.0));
        }
        ui.add_space(4.0);
    }

    /// The version shown on a row once it is picked, else the loaders the
    /// project is made for.
    fn version_text_for(&self, hit: &CatalogHit) -> String {
        if let Some(version) = self.picks.version_of(&hit.key) {
            return truncate(version, 34);
        }
        let loaders: Vec<&str> = hit.loaders.iter().map(|l| loader_label(l)).collect();
        loaders.join(", ")
    }
}

/// The text of the "Switch to version X?" confirmation: a heading and
/// the consequence lines (lines starting with ⚠ are drawn as warnings).
pub fn switch_confirm_text(
    mode: &BrowserMode,
    title: &str,
    old_version: &str,
    new_version: &str,
) -> (String, Vec<String>) {
    let mut details = Vec::new();
    let heading = match mode {
        BrowserMode::Wizard => {
            details.push(format!(
                "{title} is put on your list. Mods already on it must have a {new_version} \
                 file too; you are told if one has none."
            ));
            format!(
                "Create this installation with Minecraft {new_version} instead of {old_version}?"
            )
        }
        BrowserMode::Installation(name) => {
            details.push(format!(
                "{title} is put on your list so you can add it. Minecraft \
                 {new_version} downloads on the next Play."
            ));
            details.push(format!(
                "Mods and resource packs already in \"{name}\" stay, but they were picked for \
                 {old_version}: use Check for updates on the Installations tab to get their \
                 {new_version} files."
            ));
            if mc_manager::mods::catalog::is_downgrade(old_version, new_version) {
                details.push(format!(
                    "⚠ {new_version} is older than {old_version}. Worlds already played on \
                     {old_version} may not load or may get damaged — copy the saves folder \
                     first (Open Installation Folder) if you want to keep them."
                ));
            }
            format!("Switch \"{name}\" from Minecraft {old_version} to {new_version}?")
        }
    };
    (heading, details)
}

/// The "N results" label next to the search field. Hits that only exist
/// for other Minecraft versions still count as results (they're listed and
/// offer a "Switch to …" button); the split is spelled out when it matters.
pub fn result_count_text(compatible: usize, other_versions: usize) -> String {
    let total = compatible + other_versions;
    let noun = if total == 1 { "result" } else { "results" };
    if other_versions == 0 {
        format!("{total} {noun}")
    } else if compatible == 0 {
        format!("{total} {noun} (none for this version)")
    } else {
        format!("{total} {noun} ({compatible} for this version)")
    }
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|v| !v.trim().is_empty())
}

/// Shorten a long string for tight row layout.
fn truncate(s: &str, max_chars: usize) -> String {
    let chars: Vec<char> = s.chars().collect();
    if chars.len() <= max_chars {
        return s.to_string();
    }
    let mut out: String = chars[..max_chars.saturating_sub(1)].iter().collect();
    out.push('…');
    out
}

/// Human-readable download counts (250747268 → "250.7M").
pub fn format_downloads(n: u64) -> String {
    if n >= 1_000_000_000 {
        format!("{:.2}B", n as f64 / 1_000_000_000.0)
    } else if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.1}K", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

/// Background add of an explicit file list: download + install each file
/// (blocking, one toast per file).
async fn add_task(
    data_dir: PathBuf,
    installation_name: String,
    kind: CatalogKind,
    files: Vec<CatalogVersionFile>,
    tx: mpsc::Sender<BrowserEvent>,
) {
    let worker_tx = tx.clone();
    tokio::task::spawn_blocking(move || {
        let downloader = match HttpModDownloader::new() {
            Ok(downloader) => downloader,
            Err(err) => {
                for vf in &files {
                    let _ = worker_tx.send(BrowserEvent::AddFile {
                        title: format!("{} {}", vf.project_name, vf.version_number),
                        file: vf.file_name.clone(),
                        vf: Some(Box::new(vf.clone())),
                        error: Some(format!("no HTTP client: {err}")),
                    });
                }
                return;
            }
        };
        let mut downloader = downloader;
        for vf in &files {
            let result = match kind {
                CatalogKind::Mod => add_mod_with_downloader(
                    &data_dir,
                    &installation_name,
                    vf.mod_entry(),
                    &vf.download_url,
                    vf.sha512,
                    &mut downloader,
                )
                .map(|_| ()),
                CatalogKind::ResourcePack => add_pack_with_downloader(
                    &data_dir,
                    &installation_name,
                    vf.pack_entry(),
                    &vf.download_url,
                    vf.sha512,
                    &mut downloader,
                )
                .map(|_| ()),
            };
            match result {
                Ok(()) => {
                    let _ = worker_tx.send(BrowserEvent::AddFile {
                        title: format!("{} {}", vf.project_name, vf.version_number),
                        file: vf.file_name.clone(),
                        vf: Some(Box::new(vf.clone())),
                        error: None,
                    });
                }
                Err(err) => {
                    tracing::error!(
                        installation = %installation_name,
                        mod = %vf.project_name,
                        version = %vf.version_number,
                        error = %err,
                        "mod/pack add failed"
                    );
                    let _ = worker_tx.send(BrowserEvent::AddFile {
                        title: vf.project_name.clone(),
                        file: vf.file_name.clone(),
                        vf: Some(Box::new(vf.clone())),
                        error: Some(err.to_string()),
                    });
                }
            }
        }
    })
    .await
    .unwrap_or(());

    let _ = tx.send(BrowserEvent::AddFinished);
}

/// The centered bookshelf empty state of the results area.
fn browser_empty_state(ui: &mut Ui, title: &str, hint: &str) {
    ui.add_space(20.0);
    ui.vertical_centered(|ui| {
        let (rect, _) = ui.allocate_exact_size(egui::vec2(48.0, 48.0), Sense::hover());
        theme::pixel_icon(&ui.painter_at(rect), rect, theme::PixelIcon::Bookshelf);
        ui.add_space(8.0);
        ui.label(
            RichText::new(title.to_uppercase())
                .font(theme::title_bold_font(14.0))
                .color(theme::GOLD),
        );
        ui.label(RichText::new(hint).color(theme::TEXT_WEAK));
    });
    ui.add_space(12.0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use mc_manager::model::installation::{
        create_installation, installation_dir, installations_root, load_installation, ModSource,
    };
    use mc_manager::mods::catalog::{normalized_title, CatalogSource, CatalogVersionFile};

    static COUNTER: AtomicUsize = AtomicUsize::new(0);

    // ------------------------------------------------------------------
    // Fake catalog source (offline tests)
    // ------------------------------------------------------------------

    struct FakeSource {
        source_name: &'static str,
        mod_source: ModSource,
        hits: Vec<CatalogHit>,
        versions: Vec<CatalogVersionFile>,
        /// Version lists keyed by `hit.version_key` (project slug / ID)
        /// — mirrors how the real sources resolve a project, where the
        /// title and the slug do not have to match ("Fabric API" vs
        /// "fabric-api").
        slug_versions: Vec<(String, Vec<CatalogVersionFile>)>,
        search_calls: Arc<AtomicUsize>,
    }

    impl FakeSource {
        fn hit(source: &'static str, title: &str, downloads: u64, version_key: &str) -> CatalogHit {
            CatalogHit {
                key: normalized_title(title),
                title: title.to_string(),
                description: format!("desc for {title}"),
                downloads,
                icon_url: None,
                source: source.to_string(),
                version_key: version_key.to_string(),
                ..Default::default()
            }
        }

        fn version(
            &self,
            project: &str,
            file: &str,
            number: &str,
            games: &[&str],
        ) -> CatalogVersionFile {
            CatalogVersionFile {
                file_name: file.to_string(),
                download_url: format!("http://127.0.0.1:1/{file}"),
                version_number: number.to_string(),
                display_name: None,
                game_versions: games.iter().map(|g| g.to_string()).collect(),
                loaders: Vec::new(),
                size_bytes: Some(1000),
                sha512: None,
                source: self.mod_source.clone(),
                project_name: project.to_string(),
                dependencies: Vec::new(),
            }
        }
    }

    #[async_trait::async_trait]
    impl CatalogSource for FakeSource {
        fn name(&self) -> &'static str {
            self.source_name
        }

        async fn search(
            &self,
            _query: &str,
            _game_version: Option<&str>,
            _kind: CatalogKind,
        ) -> Vec<CatalogHit> {
            self.search_calls.fetch_add(1, Ordering::SeqCst);
            self.hits.clone()
        }

        async fn get_versions(&self, hit: &CatalogHit) -> Vec<CatalogVersionFile> {
            if let Some((_, versions)) = self
                .slug_versions
                .iter()
                .find(|(key, _)| *key == hit.version_key)
            {
                return versions.clone();
            }
            self.versions
                .iter()
                .filter(|v| normalized_title(&v.project_name) == hit.key)
                .cloned()
                .collect()
        }
    }

    // ------------------------------------------------------------------
    // Headless frame helpers (mirror app.rs's test harness)
    // ------------------------------------------------------------------

    fn temp_data_dir() -> PathBuf {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!(
            "mc-manager-modbrowser-test-{}-{:?}-{n}",
            std::process::id(),
            std::thread::current().id()
        ));
        std::fs::create_dir_all(installations_root(&dir)).unwrap();
        dir
    }

    fn headless_input(time: f64, events: Vec<egui::Event>) -> egui::RawInput {
        let viewport_id = egui::ViewportId::default();
        let mut viewports = egui::ViewportIdMap::default();
        viewports.insert(viewport_id, egui::ViewportInfo::default());
        egui::RawInput {
            viewport_id,
            viewports,
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(1280.0, 800.0),
            )),
            max_texture_side: None,
            time: Some(time),
            predicted_dt: 1.0 / 60.0,
            modifiers: Default::default(),
            events,
            hovered_files: Vec::new(),
            dropped_files: Vec::new(),
            focused: true,
            system_theme: None,
        }
    }

    fn click_events(pos: egui::Pos2) -> (Vec<egui::Event>, Vec<egui::Event>) {
        (
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: Default::default(),
            }],
            vec![egui::Event::PointerButton {
                pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: Default::default(),
            }],
        )
    }

    /// Draw frames until `probe(state)` returns `true`.
    ///
    /// Headless frames are microseconds apart in *wall clock* but the
    /// debouncer times itself with `Instant`, so a little real sleep is
    /// needed between frames for background work to make progress. Returns
    /// the `FullOutput` of the final (passing) frame.
    fn wait_until(
        ctx: &egui::Context,
        state: &mut crate::app::AppState,
        time: &mut f64,
        mut probe: impl FnMut(&crate::app::AppState) -> bool,
        what: &str,
    ) -> egui::FullOutput {
        let deadline = std::time::Instant::now() + Duration::from_secs(15);
        *time += 0.1;
        let mut last = ctx.run(headless_input(*time, Vec::new()), |ctx| state.draw(ctx));
        while !probe(state) {
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for {what}"
            );
            std::thread::sleep(Duration::from_millis(5));
            *time += 0.1;
            last = ctx.run(headless_input(*time, Vec::new()), |ctx| state.draw(ctx));
        }
        last
    }

    fn frame_text(output: &egui::FullOutput) -> String {
        let mut text = String::new();
        for clipped in &output.shapes {
            if let egui::Shape::Text(t) = &clipped.shape {
                text.push_str(t.galley.text());
                text.push('\n');
            }
        }
        text
    }

    fn new_state(dir: PathBuf) -> crate::app::AppState {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .build()
            .unwrap();
        let handle = runtime.handle().clone();
        // The browser only holds a Handle: dropping the Runtime would abort
        // its spawned search/download tasks, so the tests leak it instead
        // (the OS reclaims everything at process exit).
        std::mem::forget(runtime);
        crate::app::AppState::from_data_dir(dir, handle)
    }

    /// Two fake sources whose combined hits test merge + dedupe + sort.
    /// ("sodium" exists on both; the CurseForge copy has more downloads.)
    fn test_catalog(calls: Arc<AtomicUsize>) -> Catalog {
        let modrinth = {
            let src = FakeSource {
                source_name: "Modrinth",
                mod_source: ModSource::Modrinth {
                    slug: "sodium".into(),
                },
                hits: vec![FakeSource::hit("Modrinth", "Sodium", 100, "sodium")],
                versions: Vec::new(),
                slug_versions: Vec::new(),
                search_calls: Arc::clone(&calls),
            };
            let versions = vec![
                src.version("Sodium", "sodium-0.9.2.jar", "0.9.2", &["26.3"]),
                src.version("Sodium", "sodium-0.9.1.jar", "0.9.1", &["1.21.11"]),
            ];
            Arc::new(FakeSource { versions, ..src }) as Arc<dyn CatalogSource>
        };
        let curseforge = {
            let src = FakeSource {
                source_name: "CurseForge",
                mod_source: ModSource::CurseForge { id: 233241 },
                hits: vec![
                    FakeSource::hit("CurseForge", "sodium", 500, "233241"),
                    FakeSource::hit("CurseForge", "Lithium", 200, "lithium"),
                ],
                versions: Vec::new(),
                slug_versions: Vec::new(),
                search_calls: calls,
            };
            let versions = vec![
                src.version("Sodium", "sodium-fabric-0.5.8.jar", "0.5.8", &["1.20.4"]),
                src.version(
                    "Lithium",
                    "lithium-fabric-0.11.2.jar",
                    "0.11.2",
                    &["1.20.4"],
                ),
            ];
            Arc::new(FakeSource { versions, ..src }) as Arc<dyn CatalogSource>
        };
        Catalog::new(vec![modrinth, curseforge])
    }

    // ------------------------------------------------------------------
    // Unit
    // ------------------------------------------------------------------

    #[test]
    fn result_count_includes_other_version_hits() {
        assert_eq!(result_count_text(0, 0), "0 results");
        assert_eq!(result_count_text(1, 0), "1 result");
        assert_eq!(result_count_text(3, 0), "3 results");
        assert_eq!(result_count_text(0, 1), "1 result (none for this version)");
        assert_eq!(result_count_text(0, 4), "4 results (none for this version)");
        assert_eq!(result_count_text(2, 3), "5 results (2 for this version)");
    }

    #[test]
    fn format_downloads_human_readable() {
        assert_eq!(format_downloads(999), "999");
        assert_eq!(format_downloads(1_000), "1.0K");
        assert_eq!(format_downloads(12_345), "12.3K");
        assert_eq!(format_downloads(250_747_268), "250.7M");
        assert_eq!(format_downloads(1_500_000_000), "1.50B");
    }

    #[test]
    fn mode_and_title() {
        let settings = Settings::default();
        let b = ModBrowser::new(
            BrowserMode::Wizard,
            CatalogKind::Mod,
            Some("1.21.11".into()),
            &settings,
        );
        assert!(b.mode.is_wizard());
        assert_eq!(b.title, "Browse Mods");
        let b = ModBrowser::new(
            BrowserMode::Installation("Inst".into()),
            CatalogKind::ResourcePack,
            Some("  ".into()),
            &settings,
        );
        assert!(!b.mode.is_wizard());
        assert_eq!(b.title, "Browse Resource Packs");
    }

    // ------------------------------------------------------------------
    // Headless: debouncing, merge, empty state (installation overlay)
    // ------------------------------------------------------------------

    #[test]
    fn browser_debounces_merges_and_dedupes() {
        let dir = temp_data_dir();
        let calls = Arc::new(AtomicUsize::new(0));
        let mut state = new_state(dir.clone());
        {
            let mut browser = ModBrowser::with_catalog(
                BrowserMode::Wizard,
                CatalogKind::Mod,
                None,
                test_catalog(Arc::clone(&calls)),
            );
            browser.set_debounce(Duration::from_millis(50));
            state.mod_browser = Some(browser);
        }

        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let mut time = 0.0f64;
        macro_rules! draw_frame {
            () => {{
                time += 0.1;
                ctx.run(headless_input(time, Vec::new()), |ctx| state.draw(ctx))
            }};
        }

        // Warm-up frame (windows fade in).
        let _ = draw_frame!();

        // Type "s", then "so" quickly: the debounce clock must reset, so
        // no search runs while typing is in progress.
        state.mod_browser.as_mut().unwrap().set_query("s");
        let _ = draw_frame!();
        state.mod_browser.as_mut().unwrap().set_query("so");
        let _ = draw_frame!();
        let _ = draw_frame!();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            0,
            "no search while debounce pending"
        );
        assert!(state.mod_browser.as_ref().unwrap().results().is_empty());

        // After the debounce elapses, exactly one search runs (each of the
        // two sources is asked once → counter of 2).
        std::thread::sleep(Duration::from_millis(80));
        let _ = draw_frame!();
        std::thread::sleep(Duration::from_millis(80));
        let out = draw_frame!();
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "one search across two sources"
        );

        // Merged + deduped + sorted: the two "sodium" hits (100 and 500
        // downloads) collapse to the 500 one, ahead of Lithium (200).
        let browser = state.mod_browser.as_ref().unwrap();
        assert!(!browser.loading());
        assert_eq!(browser.results().len(), 2);
        assert_eq!(browser.results()[0].title, "sodium");
        assert_eq!(browser.results()[0].downloads, 500);
        assert_eq!(browser.results()[0].source, "CurseForge");
        assert_eq!(browser.results()[1].title, "Lithium");

        let text = frame_text(&out);
        assert!(text.contains("sodium"), "row rendered: {text}");
        assert!(text.contains("Lithium"), "row rendered: {text}");
        assert!(text.contains("CurseForge"), "source badge rendered: {text}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn wizard_browser_follows_a_key_added_in_settings() {
        let dir = temp_data_dir();
        let mut state = new_state(dir.clone());
        state.wizard = Some(crate::ui::wizard::WizardState::new_with_browser(
            crate::ui::wizard::Step::Mods,
            None,
        ));
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let has_curseforge = |state: &crate::app::AppState| {
            let browser = state.wizard.as_ref().unwrap().mod_browser.as_ref();
            browser.expect("browser created").catalog_has("CurseForge")
        };

        let _ = ctx.run(headless_input(0.1, Vec::new()), |ctx| state.draw(ctx));
        assert!(!has_curseforge(&state));

        state.settings.curseforge_api_key = Some("key".into());
        let _ = ctx.run(headless_input(0.2, Vec::new()), |ctx| state.draw(ctx));
        assert!(has_curseforge(&state));

        state.settings.curseforge_api_key = None;
        let _ = ctx.run(headless_input(0.3, Vec::new()), |ctx| state.draw(ctx));
        assert!(!has_curseforge(&state));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browser_rebuilds_its_catalog_when_the_loader_changes() {
        let dir = temp_data_dir();
        let state = new_state(dir.clone());
        let inputs = |kind| {
            let mut browser = ModBrowser::new(BrowserMode::Wizard, kind, None, &state.settings);
            browser.set_loader(Some("neoforge"));
            browser.sync_settings(&state.settings, &state.runtime);
            browser.catalog_inputs.1
        };
        assert_eq!(inputs(CatalogKind::Mod).as_deref(), Some("neoforge"));
        assert_eq!(inputs(CatalogKind::ResourcePack), None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn popup_browser_waits_for_work_in_flight_before_following_a_new_key() {
        let dir = temp_data_dir();
        let mut state = new_state(dir.clone());
        let mut browser =
            ModBrowser::new(BrowserMode::Wizard, CatalogKind::Mod, None, &state.settings);
        browser.state.adding = true;
        state.mod_browser = Some(browser);
        state.settings.curseforge_api_key = Some("key".into());
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);

        let _ = ctx.run(headless_input(0.1, Vec::new()), |ctx| state.draw(ctx));
        assert!(!state
            .mod_browser
            .as_ref()
            .unwrap()
            .catalog_has("CurseForge"));

        state.mod_browser.as_mut().unwrap().state.adding = false;
        let _ = ctx.run(headless_input(0.2, Vec::new()), |ctx| state.draw(ctx));
        assert!(state
            .mod_browser
            .as_ref()
            .unwrap()
            .catalog_has("CurseForge"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn replacing_the_catalog_searches_the_current_query_again() {
        let dir = temp_data_dir();
        let mut state = new_state(dir.clone());
        let mut browser = ModBrowser::with_catalog(
            BrowserMode::Wizard,
            CatalogKind::Mod,
            None,
            Catalog::new(Vec::new()),
        );
        browser.set_query("sodium");
        let calls = Arc::new(AtomicUsize::new(0));
        browser.replace_catalog(test_catalog(Arc::clone(&calls)), &state.runtime);
        state.mod_browser = Some(browser);

        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        wait_until(
            &ctx,
            &mut state,
            &mut 0.0,
            |s| s.mod_browser.as_ref().unwrap().state.searched,
            "the new catalog to be searched",
        );
        let browser = state.mod_browser.as_ref().unwrap();
        assert_eq!(browser.results()[0].source, "CurseForge");
        assert_eq!(calls.load(Ordering::SeqCst), 2, "each source asked once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn browser_empty_state_shows_hint() {
        let dir = temp_data_dir();
        let calls = Arc::new(AtomicUsize::new(0));
        let empty = Catalog::new(vec![Arc::new(FakeSource {
            source_name: "Modrinth",
            mod_source: ModSource::Modrinth { slug: "x".into() },
            hits: vec![],
            versions: vec![],
            slug_versions: Vec::new(),
            search_calls: calls,
        }) as Arc<dyn CatalogSource>]);
        let mut state = new_state(dir.clone());
        {
            let mut browser =
                ModBrowser::with_catalog(BrowserMode::Wizard, CatalogKind::Mod, None, empty);
            browser.set_debounce(Duration::from_millis(10));
            state.mod_browser = Some(browser);
        }

        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let mut time = 0.0f64;
        state.mod_browser.as_mut().unwrap().set_query("zzz-nothing");
        let out = wait_until(
            &ctx,
            &mut state,
            &mut time,
            |s| s.mod_browser.as_ref().unwrap().state.searched,
            "the empty search to complete",
        );
        assert!(
            frame_text(&out).contains("NO RESULTS"),
            "empty state text rendered"
        );
        assert_eq!(state.mod_browser.as_ref().unwrap().results().len(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Fails every search the first `fail_first` times (like Modrinth
    /// answering HTTP 522), and filters hits by game version.
    struct FlakySource {
        hits: Vec<CatalogHit>,
        fail_first: usize,
        calls: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl CatalogSource for FlakySource {
        fn name(&self) -> &'static str {
            "Modrinth"
        }

        async fn search(&self, q: &str, gv: Option<&str>, k: CatalogKind) -> Vec<CatalogHit> {
            self.try_search(q, gv, None, k).await.unwrap_or_default()
        }

        async fn try_search(
            &self,
            _query: &str,
            game_version: Option<&str>,
            _loader: Option<&str>,
            _kind: CatalogKind,
        ) -> Result<Vec<CatalogHit>, String> {
            if self.calls.fetch_add(1, Ordering::SeqCst) < self.fail_first {
                return Err(
                    "Modrinth returned HTTP 522 for https://api.modrinth.com/v2/search".into(),
                );
            }
            Ok(self
                .hits
                .iter()
                .filter(|h| game_version.is_none_or(|gv| h.supports_game(gv)))
                .cloned()
                .collect())
        }

        async fn get_versions(&self, _hit: &CatalogHit) -> Vec<CatalogVersionFile> {
            Vec::new()
        }
    }

    #[test]
    fn browser_explains_source_failures_and_other_version_matches() {
        let dir = temp_data_dir();
        let calls = Arc::new(AtomicUsize::new(0));
        let minecolonies = CatalogHit {
            key: "minecolonies".into(),
            title: "Minecolonies".into(),
            source: "Modrinth".into(),
            version_key: "minecolonies".into(),
            game_versions: vec!["1.18.2".into()],
            loaders: vec!["forge".into()],
            ..Default::default()
        };
        let catalog = Catalog::new(vec![Arc::new(FlakySource {
            hits: vec![minecolonies],
            // The filtered + the unfiltered search of the first attempt.
            fail_first: 2,
            calls: Arc::clone(&calls),
        }) as Arc<dyn CatalogSource>]);
        let mut state = new_state(dir.clone());
        let mut browser = ModBrowser::with_catalog(
            BrowserMode::Wizard,
            CatalogKind::Mod,
            Some("26.3".into()),
            catalog,
        );
        browser.set_debounce(Duration::from_millis(10));
        state.mod_browser = Some(browser);

        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let mut time = 0.0f64;
        state.mod_browser.as_mut().unwrap().set_query("colonies");
        let out = wait_until(
            &ctx,
            &mut state,
            &mut time,
            |s| s.mod_browser.as_ref().unwrap().state.searched,
            "the failing search to complete",
        );
        let text = frame_text(&out);
        assert!(
            text.contains("Modrinth is not responding right now (HTTP 522)"),
            "failure banner rendered: {text}"
        );
        assert!(text.contains("SEARCH FAILED"), "failed empty state: {text}");
        assert!(text.contains("Retry search"));
        assert!(
            text.contains("Add a CurseForge API key"),
            "CurseForge hint rendered: {text}"
        );

        // Retry: the database answers now, MineColonies exists but not
        // for 26.3 — it is listed with what it does support.
        let browser = state.mod_browser.as_mut().unwrap();
        browser.retry_search(&state.runtime.clone());
        let out = wait_until(
            &ctx,
            &mut state,
            &mut time,
            |s| !s.mod_browser.as_ref().unwrap().loading(),
            "the retried search to complete",
        );
        let text = frame_text(&out);
        assert!(!text.contains("HTTP 522"), "banner cleared: {text}");
        assert!(text.contains("NOT AVAILABLE FOR MINECRAFT 26.3"), "{text}");
        assert!(text.contains("Minecolonies"));
        assert!(text.contains("Supports Minecraft 1.18.2 · Forge"), "{text}");
        assert!(state.mod_browser.as_ref().unwrap().results().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Resolves pasted links like the real Modrinth source.
    struct LinkedSource {
        lookups: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl CatalogSource for LinkedSource {
        fn name(&self) -> &'static str {
            "Modrinth"
        }

        async fn search(&self, _q: &str, _gv: Option<&str>, _k: CatalogKind) -> Vec<CatalogHit> {
            panic!("a pasted link must not run a text search");
        }

        async fn get_versions(&self, hit: &CatalogHit) -> Vec<CatalogVersionFile> {
            vec![CatalogVersionFile {
                file_name: "sodium.jar".into(),
                download_url: "http://127.0.0.1:1/sodium.jar".into(),
                version_number: "0.6.0".into(),
                display_name: None,
                game_versions: vec!["1.21.1".into()],
                loaders: Vec::new(),
                size_bytes: Some(1000),
                sha512: None,
                source: ModSource::Modrinth {
                    slug: hit.version_key.clone(),
                },
                project_name: hit.title.clone(),
                dependencies: Vec::new(),
            }]
        }

        async fn lookup(
            &self,
            link: &mc_manager::mods::link::ProjectLink,
            _wanted: CatalogKind,
        ) -> Result<Option<mc_manager::mods::catalog::LinkedProject>, String> {
            self.lookups.fetch_add(1, Ordering::SeqCst);
            Ok(
                (link.project == "sodium").then(|| mc_manager::mods::catalog::LinkedProject {
                    hit: CatalogHit {
                        key: "sodium".into(),
                        title: "Sodium".into(),
                        source: "Modrinth".into(),
                        version_key: "sodium".into(),
                        game_versions: vec!["1.21.1".into()],
                        ..Default::default()
                    },
                    kind: mc_manager::mods::link::LinkKind::Mod,
                }),
            )
        }
    }

    #[test]
    fn pasting_a_project_link_finds_and_ticks_that_mod() {
        let dir = temp_data_dir();
        let lookups = Arc::new(AtomicUsize::new(0));
        let catalog = Catalog::new(vec![Arc::new(LinkedSource {
            lookups: Arc::clone(&lookups),
        }) as Arc<dyn CatalogSource>]);
        let mut state = new_state(dir.clone());
        let mut browser = ModBrowser::with_catalog(
            BrowserMode::Wizard,
            CatalogKind::Mod,
            Some("1.21.1".into()),
            catalog,
        );
        browser.set_debounce(Duration::from_millis(10));
        state.mod_browser = Some(browser);

        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let mut time = 0.0f64;
        let mut frames = 0;
        let out = wait_until(
            &ctx,
            &mut state,
            &mut time,
            |_| {
                frames += 1;
                frames > 2
            },
            "the browser window to appear",
        );
        assert!(
            frame_text(&out).contains("paste Modrinth / CurseForge links"),
            "hint mentions links: {}",
            frame_text(&out)
        );
        state
            .mod_browser
            .as_mut()
            .unwrap()
            .set_query("https://modrinth.com/mod/sodium/versions");
        let out = wait_until(
            &ctx,
            &mut state,
            &mut time,
            |s| {
                let b = s.mod_browser.as_ref().unwrap();
                b.state.searched && !b.is_resolving() && !b.picks().is_empty()
            },
            "the link to resolve and be ticked",
        );
        let browser = state.mod_browser.as_ref().unwrap();
        assert_eq!(browser.results().len(), 1);
        assert!(browser.picks().contains("sodium"));
        assert_eq!(browser.query(), "", "room for the next link");
        assert_eq!(lookups.load(Ordering::SeqCst), 1);
        assert!(frame_text(&out).contains("Sodium"));

        // A modpack link explains itself and finds nothing.
        state
            .mod_browser
            .as_mut()
            .unwrap()
            .set_query("https://modrinth.com/modpack/fabulously-optimized");
        let out = wait_until(
            &ctx,
            &mut state,
            &mut time,
            |s| {
                let b = s.mod_browser.as_ref().unwrap();
                b.state.searched && !b.loading() && b.results().is_empty()
            },
            "the modpack link to be explained",
        );
        let text = frame_text(&out);
        assert!(text.contains("That link is for a modpack"), "{text}");
        assert!(text.contains("NOTHING FOUND FROM THAT LINK"), "{text}");
        assert_eq!(
            state.mod_browser.as_ref().unwrap().picks().len(),
            1,
            "the list stays"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn colonies_hit() -> CatalogHit {
        CatalogHit {
            key: "minecolonies".into(),
            title: "MineColonies".into(),
            source: "CurseForge".into(),
            version_key: "245506".into(),
            game_versions: vec!["1.20.1".into(), "1.21.1".into(), "1.19.2".into()],
            loaders: vec!["neoforge".into(), "forge".into()],
            ..Default::default()
        }
    }

    #[test]
    fn switch_to_version_button_switches_the_installation() {
        let dir = temp_data_dir();
        mc_manager::model::installation::create_installation(&dir, "Colony", "26.3", false)
            .unwrap();
        let catalog = Catalog::new(vec![Arc::new(FlakySource {
            hits: vec![colonies_hit()],
            fail_first: 0,
            calls: Arc::new(AtomicUsize::new(0)),
        }) as Arc<dyn CatalogSource>]);
        let mut state = new_state(dir.clone());
        state.refresh_installations();
        let mut browser = ModBrowser::with_catalog(
            BrowserMode::Installation("Colony".into()),
            CatalogKind::Mod,
            Some("26.3".into()),
            catalog,
        );
        browser.set_debounce(Duration::from_millis(10));
        browser.set_query("colonies");
        state.mod_browser = Some(browser);

        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let mut time = 0.0f64;
        let out = wait_until(
            &ctx,
            &mut state,
            &mut time,
            |s| {
                let b = s.mod_browser.as_ref().unwrap();
                b.state.searched && !b.loading()
            },
            "the search to complete",
        );
        let text = frame_text(&out);
        assert!(text.contains("NOT AVAILABLE FOR MINECRAFT 26.3"), "{text}");
        // The newest release MineColonies lists (not the first one).
        assert!(
            text.contains("Switch to 1.21.1?"),
            "button rendered: {text}"
        );

        // Click → inline confirmation with the consequences (a downgrade).
        state
            .mod_browser
            .as_mut()
            .unwrap()
            .request_switch("minecolonies");
        let out = wait_until(&ctx, &mut state, &mut time, |_| true, "a frame");
        let text = frame_text(&out);
        assert!(
            text.contains("Switch \"Colony\" from Minecraft 26.3 to 1.21.1?"),
            "confirmation rendered: {text}"
        );
        assert!(
            text.contains("is older than 26.3"),
            "downgrade warning: {text}"
        );
        assert!(text.contains("Cancel"));
        let manifest = mc_manager::model::installation::load_installation(&dir, "Colony").unwrap();
        assert_eq!(
            manifest.mc_version, "26.3",
            "nothing changes before confirming"
        );

        // Confirm → the installation switches and the search re-runs:
        // MineColonies is now a normal (tickable) result.
        state.mod_browser.as_mut().unwrap().confirm_switch();
        let out = wait_until(
            &ctx,
            &mut state,
            &mut time,
            |s| !s.mod_browser.as_ref().unwrap().results().is_empty(),
            "the re-run search for 1.21.1",
        );
        let manifest = mc_manager::model::installation::load_installation(&dir, "Colony").unwrap();
        assert_eq!(manifest.mc_version, "1.21.1");
        assert_eq!(
            state
                .installations
                .iter()
                .find(|i| i.name == "Colony")
                .unwrap()
                .mc_version,
            "1.21.1",
            "list refreshed"
        );
        let browser = state.mod_browser.as_ref().unwrap();
        assert_eq!(browser.game_version(), Some("1.21.1"));
        assert_eq!(browser.switch_confirm_version(), None);
        let text = frame_text(&out);
        assert!(!text.contains("NOT AVAILABLE FOR MINECRAFT"), "{text}");
        assert!(
            state
                .toasts
                .iter()
                .any(|t| t.message.contains("now uses Minecraft 1.21.1")),
            "success toast"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn version_switch_is_refused_while_server_files_download() {
        let dir = temp_data_dir();
        mc_manager::model::installation::create_installation(&dir, "Colony", "26.3", true).unwrap();
        let mut state = new_state(dir.clone());
        state.refresh_installations();
        state.server_provisioning = Some("Colony".into());
        assert!(state.change_blocker("Colony", "x").is_some());
        assert!(state.change_blocker("Other", "x").is_none());
        assert!(!state.switch_installation_version("Colony", "1.21.1"));
        let manifest = mc_manager::model::installation::load_installation(&dir, "Colony").unwrap();
        assert_eq!(manifest.mc_version, "26.3");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn switch_confirm_text_per_mode() {
        let (heading, details) =
            switch_confirm_text(&BrowserMode::Wizard, "MineColonies", "26.3", "1.21.1");
        assert_eq!(
            heading,
            "Create this installation with Minecraft 1.21.1 instead of 26.3?"
        );
        assert!(details[0].contains("put on your list"));
        assert!(
            details.iter().all(|d| !d.starts_with('⚠')),
            "no world warning"
        );

        let mode = BrowserMode::Installation("Colony".into());
        let (_, details) = switch_confirm_text(&mode, "Sodium", "1.20.1", "1.21.1");
        assert!(
            details.iter().all(|d| !d.starts_with('⚠')),
            "upgrade: no warning"
        );
        let (_, details) = switch_confirm_text(&mode, "Sodium", "1.21.1", "1.20.1");
        assert!(
            details.iter().any(|d| d.starts_with('⚠')),
            "downgrade warns"
        );
    }

    // ------------------------------------------------------------------
    // Headless: the list of picked mods
    // ------------------------------------------------------------------

    fn click_text(
        state: &mut crate::app::AppState,
        ctx: &egui::Context,
        time: &mut f64,
        text: &str,
    ) -> Option<()> {
        let out = ctx.run(headless_input(*time, Vec::new()), |ctx| state.draw(ctx));
        let rect = out.shapes.iter().find_map(|clipped| match &clipped.shape {
            egui::Shape::Text(t) if t.galley.text() == text => {
                Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
            }
            _ => None,
        })?;
        let (down, up) = click_events(rect.center());
        *time += 0.1;
        let _ = ctx.run(headless_input(*time, down), |ctx| state.draw(ctx));
        *time += 0.1;
        let _ = ctx.run(headless_input(*time, up), |ctx| state.draw(ctx));
        Some(())
    }

    fn mods_of(state: &crate::app::AppState) -> &ModBrowser {
        state.wizard.as_ref().unwrap().mod_browser.as_ref().unwrap()
    }

    /// Draw until the wizard's list is looked up; returns the visible text.
    fn settle_wizard(
        state: &mut crate::app::AppState,
        ctx: &egui::Context,
        time: &mut f64,
    ) -> String {
        let idle = |s: &crate::app::AppState| !mods_of(s).is_busy() && !mods_of(s).is_resolving();
        wait_until(ctx, state, time, idle, "the list to be looked up");
        frame_text(&wait_until(ctx, state, time, |_| true, "a frame"))
    }

    /// A wizard on the Mods step with two search results ticked.
    fn wizard_with_ticked_mods(dir: &Path) -> (crate::app::AppState, egui::Context, f64) {
        let calls = Arc::new(AtomicUsize::new(0));
        let mut state = new_state(dir.to_path_buf());
        state.wizard = Some(crate::ui::wizard::WizardState::new_with_browser(
            crate::ui::wizard::Step::Mods,
            Some({
                let mut browser = ModBrowser::with_catalog(
                    BrowserMode::Wizard,
                    CatalogKind::Mod,
                    None,
                    test_catalog(Arc::clone(&calls)),
                );
                browser.set_debounce(Duration::from_millis(10));
                browser
            }),
        ));
        state.wizard.as_mut().unwrap().version = "1.20.4".into();

        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let mut time = 0.0f64;
        macro_rules! draw_frame {
            () => {{
                time += 0.1;
                ctx.run(headless_input(time, Vec::new()), |ctx| state.draw(ctx))
            }};
        }

        let _ = draw_frame!(); // warm-up
        let runtime = state.runtime.clone();
        state
            .wizard
            .as_mut()
            .unwrap()
            .mod_browser
            .as_mut()
            .unwrap()
            .set_query("sodium");
        // Frames until the (fake, instant) search completes. Headless
        // frames are milliseconds apart in simulated time but microseconds
        // apart in *real* time, so give the 10 ms debounce real time.
        wait_until(
            &ctx,
            &mut state,
            &mut time,
            |s| {
                s.wizard
                    .as_ref()
                    .unwrap()
                    .mod_browser
                    .as_ref()
                    .unwrap()
                    .state
                    .searched
            },
            "the wizard search to complete",
        );
        assert_eq!(
            state
                .wizard
                .as_ref()
                .unwrap()
                .mod_browser
                .as_ref()
                .unwrap()
                .results()
                .len(),
            2
        );

        // Tick both rows and wait for their files.
        let browser = state.wizard.as_mut().unwrap().mod_browser.as_mut().unwrap();
        for hit in browser.results().to_vec() {
            browser.toggle_hit(&hit.key, &runtime);
        }
        settle_wizard(&mut state, &ctx, &mut time);
        (state, ctx, time)
    }

    #[test]
    fn ticked_mods_are_installed_without_another_click() {
        let dir = temp_data_dir();
        let (mut state, ctx, mut time) = wizard_with_ticked_mods(&dir);
        let w = state.wizard.as_ref().unwrap();
        let files = w.mod_files();
        let names: Vec<&str> = files.iter().map(|f| f.file_name.as_str()).collect();
        assert_eq!(
            names,
            ["sodium-fabric-0.5.8.jar", "lithium-fabric-0.11.2.jar"]
        );
        assert!(matches!(
            files[0].source,
            ModSource::CurseForge { id } if id == 233241
        ));
        assert!(w.pack_files().is_empty());

        click_text(&mut state, &ctx, &mut time, "Next ▶").unwrap();
        let w = state.wizard.as_ref().unwrap();
        assert_eq!(w.step, crate::ui::wizard::Step::Packs);
        assert_eq!(w.mod_files().len(), 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Mods with one file per `(game version, loader)`, found by their slug
    /// and by links.
    struct LoaderSource(Vec<(&'static str, Vec<(&'static str, &'static str)>)>);

    impl LoaderSource {
        fn hit(&self, slug: &str) -> Option<CatalogHit> {
            let (slug, files) = self.0.iter().find(|(known, _)| *known == slug)?;
            Some(CatalogHit {
                key: slug.to_string(),
                title: slug.to_string(),
                source: "Modrinth".into(),
                version_key: slug.to_string(),
                game_versions: files.iter().map(|(game, _)| game.to_string()).collect(),
                loaders: files.iter().map(|(_, loader)| loader.to_string()).collect(),
                ..Default::default()
            })
        }
    }

    #[async_trait::async_trait]
    impl CatalogSource for LoaderSource {
        fn name(&self) -> &'static str {
            "Modrinth"
        }

        async fn search(&self, q: &str, gv: Option<&str>, _k: CatalogKind) -> Vec<CatalogHit> {
            let hits = self.0.iter().filter(|(slug, _)| slug.starts_with(q));
            hits.filter_map(|(slug, _)| self.hit(slug))
                .filter(|hit| gv.is_none_or(|gv| hit.supports_game(gv)))
                .collect()
        }

        async fn get_versions(&self, hit: &CatalogHit) -> Vec<CatalogVersionFile> {
            let known = self.0.iter().find(|(slug, _)| *slug == hit.version_key);
            let file = |(game, loader): &(&str, &str)| CatalogVersionFile {
                file_name: format!("{}-{game}-{loader}.jar", hit.version_key),
                download_url: "http://127.0.0.1:1/x.jar".into(),
                version_number: "1.0".into(),
                display_name: None,
                game_versions: vec![game.to_string()],
                loaders: vec![loader.to_string()],
                size_bytes: None,
                sha512: None,
                source: ModSource::Modrinth {
                    slug: hit.version_key.clone(),
                },
                project_name: hit.title.clone(),
                dependencies: Vec::new(),
            };
            known.map_or_else(Vec::new, |(_, files)| files.iter().map(file).collect())
        }

        async fn lookup(
            &self,
            link: &mc_manager::mods::link::ProjectLink,
            _wanted: CatalogKind,
        ) -> Result<Option<mc_manager::mods::catalog::LinkedProject>, String> {
            let kind = mc_manager::mods::link::LinkKind::Mod;
            let hit = self.hit(&link.project);
            Ok(hit.map(|hit| mc_manager::mods::catalog::LinkedProject { hit, kind }))
        }
    }

    fn loader_catalog() -> Catalog {
        const MC: &str = "1.21.1";
        Catalog::new(vec![Arc::new(LoaderSource(vec![
            ("both", vec![(MC, "neoforge"), (MC, "fabric")]),
            ("fab", vec![(MC, "fabric")]),
            ("neo", vec![(MC, "neoforge")]),
            ("old", vec![("1.20.1", "forge")]),
        ])) as Arc<dyn CatalogSource>])
    }

    /// A wizard for Minecraft 1.21.1 on the Mods step.
    fn loader_wizard(dir: &Path) -> (crate::app::AppState, egui::Context, f64) {
        let mut state = new_state(dir.to_path_buf());
        let mut browser = ModBrowser::with_catalog(
            BrowserMode::Wizard,
            CatalogKind::Mod,
            None,
            loader_catalog(),
        );
        browser.set_debounce(Duration::from_millis(1));
        let step = crate::ui::wizard::Step::Mods;
        let mut wizard = crate::ui::wizard::WizardState::new_with_browser(step, Some(browser));
        wizard.version = "1.21.1".into();
        state.wizard = Some(wizard);
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        (state, ctx, 0.0)
    }

    /// Type or paste `query` into the wizard's search field.
    fn enter(
        state: &mut crate::app::AppState,
        ctx: &egui::Context,
        time: &mut f64,
        query: &str,
    ) -> String {
        let wizard = state.wizard.as_mut().unwrap();
        wizard.mod_browser.as_mut().unwrap().set_query(query);
        settle_wizard(state, ctx, time)
    }

    #[test]
    fn several_links_build_a_list_and_pick_the_loader() {
        let dir = temp_data_dir();
        let (mut state, ctx, mut time) = loader_wizard(&dir);
        let text = enter(&mut state, &ctx, &mut time, "https://modrinth.com/mod/both");
        assert!(text.contains("They run with NeoForge"), "{text}");
        assert!(text.contains("YOUR MODS (1)"), "{text}");
        enter(&mut state, &ctx, &mut time, "neo"); // a search in between
        assert_eq!(mods_of(&state).picks().len(), 1);

        let links = "https://modrinth.com/mod/neo https://modrinth.com/mod/both";
        let text = enter(&mut state, &ctx, &mut time, links);
        assert!(text.contains("YOUR MODS (2)"), "{text}");
        click_text(&mut state, &ctx, &mut time, "Next ▶").unwrap();

        let (name, _, mods, _) = crate::ui::wizard::create_local(&mut state).unwrap();
        let files: Vec<String> = mods.into_iter().map(|file| file.file_name).collect();
        assert_eq!(
            files,
            ["both-1.21.1-neoforge.jar", "neo-1.21.1-neoforge.jar"]
        );
        let created = load_installation(&dir, &name).unwrap();
        assert_eq!(created.active_loader(), Some("neoforge"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn switching_to_the_loader_all_mods_have_is_offered() {
        use crate::ui::wizard::Step;
        let dir = temp_data_dir();
        let (mut state, ctx, mut time) = loader_wizard(&dir);
        enter(&mut state, &ctx, &mut time, "https://modrinth.com/mod/both");
        let text = enter(&mut state, &ctx, &mut time, "https://modrinth.com/mod/fab");
        assert!(text.contains("fab has no NeoForge version"), "{text}");

        click_text(&mut state, &ctx, &mut time, "Next ▶").unwrap();
        let wizard = state.wizard.as_ref().unwrap();
        assert_eq!(wizard.step, Step::Mods);
        assert!(wizard.validation_error.is_some(), "it says why");

        click_text(&mut state, &ctx, &mut time, "Switch to Fabric").unwrap();
        let text = settle_wizard(&mut state, &ctx, &mut time);
        assert!(text.contains("They run with Fabric"), "{text}");
        assert!(state.wizard.as_ref().unwrap().validation_error.is_none());
        click_text(&mut state, &ctx, &mut time, "Next ▶").unwrap();
        let wizard = state.wizard.as_ref().unwrap();
        assert_eq!(wizard.step, Step::Packs);
        assert_eq!(wizard.mod_files()[0].file_name, "both-1.21.1-fabric.jar");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn mods_that_cannot_be_combined_are_explained() {
        let dir = temp_data_dir();
        let (mut state, ctx, mut time) = loader_wizard(&dir);
        let links = "https://modrinth.com/mod/neo https://modrinth.com/mod/fab";
        let text = enter(&mut state, &ctx, &mut time, links);
        assert!(text.contains("can't be used together"), "{text}");
        assert!(text.contains("neo (NeoForge), fab (Fabric)"), "{text}");
        assert!(crate::ui::wizard::create_local(&mut state).is_err());
        assert!(load_installation(&dir, "My Minecraft").is_err());

        click_text(&mut state, &ctx, &mut time, "Remove").unwrap(); // the first
        let text = settle_wizard(&mut state, &ctx, &mut time);
        assert!(text.contains("They run with Fabric"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_mod_for_another_minecraft_version_is_picked_by_the_switch() {
        use crate::ui::wizard::Step;
        let dir = temp_data_dir();
        let (mut state, ctx, mut time) = loader_wizard(&dir);
        let text = enter(&mut state, &ctx, &mut time, "old");
        assert!(text.contains("Switch to 1.20.1?"), "{text}");
        click_text(&mut state, &ctx, &mut time, "Switch to 1.20.1?").unwrap();
        click_text(&mut state, &ctx, &mut time, "Switch to 1.20.1").unwrap();
        let text = settle_wizard(&mut state, &ctx, &mut time);
        assert!(text.contains("They run with Forge"), "{text}");
        let wizard = state.wizard.as_ref().unwrap();
        assert_eq!(wizard.version, "1.20.1");
        assert_eq!(wizard.mod_files()[0].file_name, "old-1.20.1-forge.jar");
        click_text(&mut state, &ctx, &mut time, "Next ▶").unwrap();
        assert_eq!(state.wizard.as_ref().unwrap().step, Step::Packs);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_installation_without_a_loader_keeps_the_list_when_it_is_busy() {
        let dir = temp_data_dir();
        create_installation(&dir, "Plain", "1.21.1", true).unwrap();
        let mut state = new_state(dir.clone());
        state.refresh_installations();
        state.server_provisioning = Some("Plain".into());
        let mode = BrowserMode::Installation("Plain".into());
        let version = Some("1.21.1".into());
        let mut browser =
            ModBrowser::with_catalog(mode, CatalogKind::Mod, version, loader_catalog());
        browser.set_debounce(Duration::from_millis(1));
        browser.set_query("https://modrinth.com/mod/fab");
        state.mod_browser = Some(browser);
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let mut time = 0.0;
        let picked = |s: &crate::app::AppState| {
            let browser = s.mod_browser.as_ref().unwrap();
            !browser.is_resolving() && !browser.picks().is_empty()
        };
        wait_until(&ctx, &mut state, &mut time, picked, "the mod to be picked");
        let out = wait_until(&ctx, &mut state, &mut time, |_| true, "a frame");
        let text = frame_text(&out);
        assert!(
            text.contains("Fabric is added to this installation too"),
            "{text}"
        );

        click_text(&mut state, &ctx, &mut time, "Add Selected (1)").unwrap();
        assert!(state
            .toasts
            .iter()
            .any(|t| t.message.contains("server files")));
        let browser = state.mod_browser.as_ref().unwrap();
        assert_eq!(browser.picks().len(), 1, "to try again later");
        assert!(load_installation(&dir, "Plain").unwrap().loader.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_wizard_buttons_stay_on_screen() {
        let dir = temp_data_dir();
        let (mut state, ctx, mut time) = wizard_with_ticked_mods(&dir);
        let hits = (0..15).map(|i| CatalogHit {
            key: format!("mod {i}"),
            title: format!("Mod {i}"),
            description: "Does something".into(),
            source: "Modrinth".into(),
            ..Default::default()
        });
        let search = CatalogSearch {
            hits: hits.collect(),
            notice: Some("Found it on Modrinth instead.".into()),
            ..Default::default()
        };
        let browser = state.wizard.as_mut().unwrap().mod_browser.as_mut().unwrap();
        browser.inject_search_for_test("mod", search);
        let mut out = None;
        for _ in 0..3 {
            time += 0.1;
            let mut input = headless_input(time, Vec::new());
            let smallest = egui::vec2(900.0, 560.0);
            input.screen_rect = Some(egui::Rect::from_min_size(egui::Pos2::ZERO, smallest));
            out = Some(ctx.run(input, |ctx| state.draw(ctx)));
        }
        let screen = ctx.screen_rect();
        let next = out.unwrap().shapes.into_iter().find_map(|s| match s.shape {
            egui::Shape::Text(t) if t.galley.text().ends_with(" ▶") => Some((
                egui::Rect::from_min_size(t.pos, t.galley.size()),
                s.clip_rect,
            )),
            _ => None,
        });
        let (next, clip) = next.expect("the button is drawn");
        assert!(
            screen.contains_rect(next) && clip.contains_rect(next),
            "{next:?} in {clip:?} of {screen:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn fabric_installation(dir: &Path, name: &str, version: &str) {
        let mut inst = create_installation(dir, name, version, false).unwrap();
        inst.loader = Some(Loader::Fabric.into());
        mc_manager::model::installation::save_installation(dir, &mut inst).unwrap();
    }

    /// A browser for an installation that has Fabric.
    fn fabric_browser(name: &str, version: &str, catalog: Catalog) -> ModBrowser {
        let mode = BrowserMode::Installation(name.into());
        let version = Some(version.into());
        let mut browser = ModBrowser::with_catalog(mode, CatalogKind::Mod, version, catalog);
        browser.set_loader(Some("fabric"));
        browser.catalog_inputs.1 = Some("fabric".into());
        browser.set_debounce(Duration::from_millis(10));
        browser
    }

    // ------------------------------------------------------------------
    // Headless: installation mode add failure leaves the manifest intact
    // ------------------------------------------------------------------

    #[test]
    fn browser_installation_add_failure_leaves_manifest_untouched() {
        let dir = temp_data_dir();
        fabric_installation(&dir, "Browser T", "1.20.4");
        let calls = Arc::new(AtomicUsize::new(0));
        let mut state = new_state(dir.clone());
        {
            // The fake version's URL points at a closed port: the download
            // fails fast, so no file can land on disk.
            let browser = fabric_browser("Browser T", "1.20.4", test_catalog(Arc::clone(&calls)));
            state.mod_browser = Some(browser);
        }

        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let mut time = 0.0f64;
        macro_rules! draw_frame {
            () => {{
                time += 0.1;
                ctx.run(headless_input(time, Vec::new()), |ctx| state.draw(ctx))
            }};
        }

        let _ = draw_frame!(); // warm-up
        let runtime = state.runtime.clone();
        state.mod_browser.as_mut().unwrap().set_query("sodium");
        wait_until(
            &ctx,
            &mut state,
            &mut time,
            |s| s.mod_browser.as_ref().unwrap().state.searched,
            "the search to complete",
        );
        // Tick the first result and wait for its versions to resolve.
        let first_key = state.mod_browser.as_ref().unwrap().results()[0].key.clone();
        state
            .mod_browser
            .as_mut()
            .unwrap()
            .toggle_hit(&first_key, &runtime);
        wait_until(
            &ctx,
            &mut state,
            &mut time,
            |s| !s.mod_browser.as_ref().unwrap().is_resolving(),
            "the versions to resolve",
        );

        // Click Add Selected (1).
        let out = draw_frame!();
        let add_rect = out
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(t) if t.galley.text().starts_with("Add Selected") => {
                    Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
                }
                _ => None,
            })
            .expect("Add Selected button rendered");
        let (down, up) = click_events(add_rect.center());
        // Advance `time` sequentially: egui's pointer history panics in
        // debug builds if a frame's time is not greater than the last.
        time += 0.1;
        let _ = ctx.run(headless_input(time, down), |ctx| state.draw(ctx));
        time += 0.1;
        let _ = ctx.run(headless_input(time, up), |ctx| state.draw(ctx));

        // Wait for the (failing) batch to finish.
        wait_until(
            &ctx,
            &mut state,
            &mut time,
            |s| !s.mod_browser.as_ref().unwrap().is_adding(),
            "the add batch to finish",
        );

        // Nothing was installed, and the manifest is intact.
        let inst = load_installation(&dir, "Browser T").unwrap();
        assert!(inst.mods.is_empty(), "no manifest entry on failure");
        let mods = installation_dir(&dir, "Browser T").join("mods");
        let left_behind: Vec<String> = std::fs::read_dir(&mods)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().to_string())
            .collect();
        assert!(
            left_behind.is_empty(),
            "no file may be left in mods/: {left_behind:?}"
        );
        // The failure was surfaced as a friendly error toast: the
        // one-line message is the mapped network failure (no raw text),
        // the full error is in the expandable detail line.
        let toast = state
            .toasts
            .iter()
            .find(|t| t.kind == theme::ToastKind::Error)
            .expect("failure toast shown");
        assert!(
            toast
                .message
                .starts_with("No internet connection or server unreachable"),
            "friendly one-liner, got {:?}",
            toast.message
        );
        assert!(
            toast.detail.as_deref().is_some_and(
                |d| d.contains("Connection refused") || d.contains("error sending request")
            ),
            "raw error kept in the detail line, got {:?}",
            toast.detail
        );
        // The list was refreshed after the batch (still one installation).
        assert_eq!(state.installations.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------------
    // Library tab (embedded browser)
    // ------------------------------------------------------------------

    #[test]
    fn library_tab_without_installations_points_to_installations() {
        let dir = temp_data_dir();
        let mut state = new_state(dir.clone());
        state.active_tab = crate::app::Tab::Library;
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let mut time = 0.0f64;
        let out = wait_until(&ctx, &mut state, &mut time, |_| true, "a frame");
        let text = frame_text(&out);
        assert!(text.contains("NO INSTALLATIONS YET"), "{text}");
        assert!(!text.contains("COMING SOON"), "{text}");
        assert!(!text.contains("later update"), "{text}");
        assert!(state.library.browser.is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn library_ensure_browser_follows_target_and_kind_keeping_query() {
        let dir = temp_data_dir();
        create_installation(&dir, "Lib A", "1.21.11", false).unwrap();
        create_installation(&dir, "Lib B", "1.20.4", false).unwrap();
        let mut state = new_state(dir.clone());
        state.refresh_installations();

        state.library.target = Some("Lib A".into());
        let mut browser = ModBrowser::with_catalog(
            BrowserMode::Installation("Lib A".into()),
            CatalogKind::Mod,
            Some("1.21.11".into()),
            test_catalog(Arc::new(AtomicUsize::new(0))),
        );
        browser.set_query("sodium");
        state.library.browser = Some(browser);

        // Matching target + kind: the browser is kept as-is.
        crate::ui::library::ensure_browser(&mut state);
        let b = state.library.browser.as_ref().unwrap();
        assert_eq!(b.mode, BrowserMode::Installation("Lib A".into()));
        assert_eq!(b.kind, CatalogKind::Mod);

        // Kind change: rebuilt for packs, query carried over.
        state.library.kind = CatalogKind::ResourcePack;
        crate::ui::library::ensure_browser(&mut state);
        let b = state.library.browser.as_ref().unwrap();
        assert_eq!(b.kind, CatalogKind::ResourcePack);
        assert_eq!(b.title, "Browse Resource Packs");
        assert_eq!(b.query(), "sodium");

        // Target change: rebuilt for the other installation + its version.
        state.library.target = Some("Lib B".into());
        crate::ui::library::ensure_browser(&mut state);
        let b = state.library.browser.as_ref().unwrap();
        assert_eq!(b.mode, BrowserMode::Installation("Lib B".into()));
        assert_eq!(b.game_version.as_deref(), Some("1.20.4"));
        assert_eq!(b.query(), "sodium");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn library_tab_searches_and_adds_to_selected_installation() {
        let dir = temp_data_dir();
        fabric_installation(&dir, "Lib One", "1.20.4");
        fabric_installation(&dir, "Lib Two", "1.20.4");
        let calls = Arc::new(AtomicUsize::new(0));
        let mut state = new_state(dir.clone());
        state.refresh_installations();
        state.selected_installation = Some("Lib Two".into());
        state.active_tab = crate::app::Tab::Library;
        {
            // Pre-seed the browser the tab would build for "Lib Two", but
            // around the offline fake catalog.
            let mut browser = fabric_browser("Lib Two", "1.20.4", test_catalog(Arc::clone(&calls)));
            browser.set_query("sodium");
            state.library.browser = Some(browser);
        }

        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let mut time = 0.0f64;
        let out = wait_until(
            &ctx,
            &mut state,
            &mut time,
            |s| {
                s.library
                    .browser
                    .as_ref()
                    .is_some_and(|b| b.state.searched && !b.loading())
            },
            "the library search to complete",
        );
        // The tab defaulted to the selected installation and kept the
        // pre-seeded browser (same target + kind).
        assert_eq!(state.library.target.as_deref(), Some("Lib Two"));
        // Both sources, each once filtered by 1.20.4 and once unfiltered
        // (to list name matches for other versions).
        assert_eq!(calls.load(Ordering::SeqCst), 4, "searched both sources");
        let out = {
            let _ = out;
            wait_until(&ctx, &mut state, &mut time, |_| true, "a frame")
        };
        let text = frame_text(&out);
        assert!(text.contains("ADD TO"), "{text}");
        assert!(text.contains("Lib Two (1.20.4)"), "{text}");
        assert!(text.contains("Resource Packs"), "{text}");
        assert!(text.contains("Lithium"), "{text}");
        assert!(text.contains("Add Selected (0)"), "{text}");
        assert!(!text.contains("COMING SOON"), "{text}");

        // Tick the first hit, wait for its versions, click Add Selected.
        let runtime = state.runtime.clone();
        let key = state.library.browser.as_ref().unwrap().results()[0]
            .key
            .clone();
        state
            .library
            .browser
            .as_mut()
            .unwrap()
            .toggle_hit(&key, &runtime);
        let out = wait_until(
            &ctx,
            &mut state,
            &mut time,
            |s| !s.library.browser.as_ref().unwrap().is_resolving(),
            "the versions to resolve",
        );
        let add_rect = out
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(t) if t.galley.text().starts_with("Add Selected (1)") => {
                    Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
                }
                _ => None,
            })
            .expect("Add Selected (1) rendered");
        let (down, up) = click_events(add_rect.center());
        time += 0.1;
        let _ = ctx.run(headless_input(time, down), |ctx| state.draw(ctx));
        time += 0.1;
        let _ = ctx.run(headless_input(time, up), |ctx| state.draw(ctx));
        wait_until(
            &ctx,
            &mut state,
            &mut time,
            |s| !s.library.browser.as_ref().unwrap().is_adding(),
            "the add batch to finish",
        );

        // The fake URL is unreachable: the batch fails, and the failure
        // reached the app's toast queue through apply_browser_frame.
        assert!(
            state
                .toasts
                .iter()
                .any(|t| t.kind == theme::ToastKind::Error),
            "failure toast shown"
        );
        assert!(load_installation(&dir, "Lib Two").unwrap().mods.is_empty());
        assert!(load_installation(&dir, "Lib One").unwrap().mods.is_empty());
        assert_eq!(state.installations.len(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------------
    // Headless: required mods are shown on the list
    // ------------------------------------------------------------------

    /// A Modrinth source whose "Sodium" requires "fabric-api"; the
    /// dependency is resolvable in the same catalog.
    fn dep_catalog() -> Catalog {
        let sodium = CatalogVersionFile {
            file_name: "sodium-0.9.2.jar".to_string(),
            download_url: "http://127.0.0.1:1/sodium-0.9.2.jar".to_string(),
            version_number: "0.9.2".to_string(),
            display_name: None,
            game_versions: vec!["26.3".to_string()],
            loaders: Vec::new(),
            size_bytes: Some(1000),
            sha512: None,
            source: ModSource::Modrinth {
                slug: "sodium".into(),
            },
            project_name: "Sodium".to_string(),
            dependencies: vec!["fabric-api".to_string()],
        };
        let fabric = CatalogVersionFile {
            file_name: "fabric-api-0.1.0.jar".to_string(),
            download_url: "http://127.0.0.1:1/fabric-api-0.1.0.jar".to_string(),
            version_number: "0.1.0".to_string(),
            display_name: None,
            game_versions: vec!["26.3".to_string()],
            loaders: Vec::new(),
            size_bytes: Some(1000),
            sha512: None,
            source: ModSource::Modrinth {
                slug: "fabric-api".into(),
            },
            project_name: "Fabric API".to_string(),
            dependencies: Vec::new(),
        };
        let src = FakeSource {
            source_name: "Modrinth",
            mod_source: ModSource::Modrinth {
                slug: "sodium".into(),
            },
            hits: vec![FakeSource::hit("Modrinth", "Sodium", 100, "sodium")],
            versions: vec![sodium],
            // The dependency is resolved by slug, not by title.
            slug_versions: vec![("fabric-api".to_string(), vec![fabric])],
            search_calls: Arc::new(AtomicUsize::new(0)),
        };
        Catalog::new(vec![Arc::new(src) as Arc<dyn CatalogSource>])
    }

    #[test]
    fn required_mods_are_listed_and_added_too() {
        let dir = temp_data_dir();
        fabric_installation(&dir, "Dep T", "26.3");
        let mut state = new_state(dir.clone());
        state.refresh_installations();
        let mut browser = fabric_browser("Dep T", "26.3", dep_catalog());
        browser.set_query("sodium");
        state.mod_browser = Some(browser);
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let mut time = 0.0;
        let found = |s: &crate::app::AppState| s.mod_browser.as_ref().unwrap().state.searched;
        wait_until(&ctx, &mut state, &mut time, found, "the search");

        let runtime = state.runtime.clone();
        let browser = state.mod_browser.as_mut().unwrap();
        browser.toggle_hit("sodium", &runtime);
        let ready = |s: &crate::app::AppState| !s.mod_browser.as_ref().unwrap().is_resolving();
        wait_until(&ctx, &mut state, &mut time, ready, "the required mods");
        let out = wait_until(&ctx, &mut state, &mut time, |_| true, "a frame");
        let text = frame_text(&out);
        assert!(
            text.contains("because they are needed: Fabric API"),
            "{text}"
        );

        click_text(&mut state, &ctx, &mut time, "Add Selected (1)").unwrap();
        let added = |s: &crate::app::AppState| !s.mod_browser.as_ref().unwrap().is_adding();
        wait_until(&ctx, &mut state, &mut time, added, "the batch to finish");
        assert_eq!(state.mod_browser.as_ref().unwrap().state.add_total, 2);
        assert!(state.mod_browser.as_ref().unwrap().picks().is_empty());
        // Both downloads fail on the closed port.
        assert!(load_installation(&dir, "Dep T").unwrap().mods.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ------------------------------------------------------------------
    // Live: real Modrinth search + real download (needs network)
    // ------------------------------------------------------------------

    /// Live end-to-end: search "sodium" through the real catalog from the
    /// browser and add the top hit — a real file must land in the
    /// installation's mods/ dir with a matching manifest entry.
    ///
    /// Run explicitly: `cargo test --release -- --ignored modbrowser_live`
    #[tokio::test]
    #[ignore]
    async fn live_search_sodium_and_add_to_installation() {
        let dir = std::env::temp_dir().join(format!(
            "mc-manager-modbrowser-live-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(installations_root(&dir)).unwrap();
        fabric_installation(&dir, "Browser Live", "1.21.11");

        // Use the #[tokio::test] runtime (no second runtime — dropping one
        // from an async context panics).
        let handle = tokio::runtime::Handle::current();
        let mut state = crate::app::AppState::from_data_dir(dir.clone(), handle.clone());
        state.mod_browser = Some({
            let mut browser = ModBrowser::new(
                BrowserMode::Installation("Browser Live".to_string()),
                CatalogKind::Mod,
                Some("1.21.11".to_string()),
                &state.settings,
            );
            browser.set_loader(Some("fabric"));
            browser.set_debounce(Duration::from_millis(10));
            browser
        });

        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let mut time = 0.0f64;
        macro_rules! draw_frame {
            () => {{
                time += 0.1;
                ctx.run(headless_input(time, Vec::new()), |ctx| state.draw(ctx))
            }};
        }

        let _ = draw_frame!(); // warm-up
        state.mod_browser.as_mut().unwrap().set_query("sodium");

        // 1. Search: results must arrive and Modrinth's Sodium must be on
        //    top (it has by far the most downloads of anything matching).
        let deadline = std::time::Instant::now() + Duration::from_secs(90);
        loop {
            let _ = draw_frame!();
            let b = state.mod_browser.as_ref().unwrap();
            if !b.loading() && !b.results().is_empty() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for the Modrinth search"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let first = state.mod_browser.as_ref().unwrap().results()[0].clone();
        assert_eq!(first.source, "Modrinth");
        assert_eq!(first.title, "Sodium");
        assert_eq!(first.key, "sodium");
        tracing::info!(
            n = state.mod_browser.as_ref().unwrap().results().len(),
            "live search results"
        );

        // 2. Tick the hit and wait for its version list to resolve.
        state
            .mod_browser
            .as_mut()
            .unwrap()
            .toggle_hit(&first.key, &handle);
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            let _ = draw_frame!();
            if !state.mod_browser.as_ref().unwrap().is_resolving() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for the version list"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        // 3. Click "Add Selected (1)" and wait for the download + install.
        let out = draw_frame!();
        let add_rect = out
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(t) if t.galley.text().starts_with("Add Selected") => {
                    Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
                }
                _ => None,
            })
            .expect("Add Selected button rendered");
        let (down, up) = click_events(add_rect.center());
        // Advance `time` sequentially: egui's pointer history panics in
        // debug builds if a frame's time is not greater than the last.
        time += 0.1;
        let _ = ctx.run(headless_input(time, down), |ctx| state.draw(ctx));
        time += 0.1;
        let _ = ctx.run(headless_input(time, up), |ctx| state.draw(ctx));

        let deadline = std::time::Instant::now() + Duration::from_secs(300);
        loop {
            let _ = draw_frame!();
            if !state.mod_browser.as_ref().unwrap().is_adding() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for the download"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        // 4. On-disk verification: manifest entry + real file, no leftovers.
        let inst = load_installation(&dir, "Browser Live").unwrap();
        assert_eq!(inst.mods.len(), 1, "one manifest entry");
        let entry = &inst.mods[0];
        assert_eq!(entry.project_name, "Sodium");
        assert!(matches!(
            entry.source,
            ModSource::Modrinth { ref slug } if slug == "sodium"
        ));
        let file = installation_dir(&dir, "Browser Live")
            .join("mods")
            .join(&entry.file);
        assert!(file.is_file(), "mod file on disk: {}", file.display());
        assert!(
            std::fs::metadata(&file).unwrap().len() > 10_000,
            "the downloaded jar is real"
        );
        for p in std::fs::read_dir(installation_dir(&dir, "Browser Live").join("mods")).unwrap() {
            let name = p.unwrap().file_name().to_string_lossy().to_string();
            assert!(!name.ends_with(".part"), "no temp file left: {name}");
        }

        // Cleanup (the shared data store is untouched — this is a temp dir).
        delete_installation_keep_dir(&dir, "Browser Live");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Live: the links a user copies from both sites end up on one list.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn live_pasted_links_build_a_list() {
        let dir = temp_data_dir();
        let (mut state, ctx, mut time) = loader_wizard(&dir);
        let settings = state.settings.clone();
        let version = Some("1.21.1".into());
        let browser = ModBrowser::new(BrowserMode::Wizard, CatalogKind::Mod, version, &settings);
        state.wizard.as_mut().unwrap().mod_browser = Some(browser);
        let colonies = "https://www.curseforge.com/minecraft/mc-mods/minecolonies";
        for link in [colonies, "https://modrinth.com/mod/jei"] {
            println!("{}", enter(&mut state, &ctx, &mut time, link));
        }
        let files = state.wizard.as_ref().unwrap().mod_files();
        let names: Vec<&str> = files.iter().map(|f| f.project_name.as_str()).collect();
        println!("{names:?}");
        assert_eq!(names[..2], ["MineColonies", "Just Enough Items (JEI)"]);
        assert!(names.contains(&"Structurize"));
        assert_eq!(mods_of(&state).picks().loader(), Some(Loader::NeoForge));

        // Only for Fabric.
        let link = "https://modrinth.com/mod/modmenu";
        let text = enter(&mut state, &ctx, &mut time, link);
        println!("{text}");
        assert!(text.contains("can't be used together"), "{text}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Live: an installation without a loader gets the right one together
    /// with the mod, after a restore point.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn live_first_mod_brings_its_loader() {
        let dir = temp_data_dir();
        create_installation(&dir, "Plain", "1.21.1", false).unwrap();
        let handle = tokio::runtime::Handle::current();
        let mut state = crate::app::AppState::from_data_dir(dir.clone(), handle);
        let mode = BrowserMode::Installation("Plain".into());
        let version = Some("1.21.1".into());
        let mut browser = ModBrowser::new(mode, CatalogKind::Mod, version, &state.settings);
        browser.set_query("https://modrinth.com/mod/modmenu");
        state.mod_browser = Some(browser);
        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let mut time = 0.0;
        let picked = |s: &crate::app::AppState| {
            let browser = s.mod_browser.as_ref().unwrap();
            !browser.is_resolving() && !browser.picks().is_empty()
        };
        wait_until(&ctx, &mut state, &mut time, picked, "the mod to be picked");
        wait_until(&ctx, &mut state, &mut time, |_| true, "a frame");
        click_text(&mut state, &ctx, &mut time, "Add Selected (1)").unwrap();
        assert!(state.mod_browser.as_ref().unwrap().picks().is_empty());
        let finished = |s: &crate::app::AppState| s.changes.running("Plain").is_none();
        wait_until(&ctx, &mut state, &mut time, finished, "the mod to be added");
        let toasts: Vec<&str> = state.toasts.iter().map(|t| t.message.as_str()).collect();
        println!("{toasts:?}");
        let inst = load_installation(&dir, "Plain").unwrap();
        assert_eq!(inst.active_loader(), Some("fabric"), "{toasts:?}");
        let names: Vec<&str> = inst.mods.iter().map(|m| m.project_name.as_str()).collect();
        assert!(
            names.contains(&"Mod Menu") && names.contains(&"Fabric API"),
            "{names:?}"
        );
        assert!(dir.join("restore-points/Plain").is_dir());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Live end-to-end for resource packs: search "conquest" in pack mode
    /// through the real catalog and add the top hit — a real file must
    /// land in the installation's resourcepacks/ dir with a manifest entry
    /// that is recorded as enabled at launch.
    ///
    /// "Conquest Reforged Resource Pack" (Modrinth) is the most-downloaded
    /// resource pack matching "conquest", and its newest file supports
    /// 1.20.1 — the version the test installation runs, so the browser
    /// picks a small (sub-MB) compatible file.
    ///
    /// Run explicitly: `cargo test --release -- --ignored modbrowser_live`
    #[tokio::test]
    #[ignore]
    async fn live_search_conquest_pack_and_add_to_installation() {
        let dir = std::env::temp_dir().join(format!(
            "mc-manager-modbrowser-live-pack-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(installations_root(&dir)).unwrap();
        // 1.20.1: the newest "Conquest Reforged Resource Pack" file
        // supports it, so pick_version lands on a small, compatible zip.
        create_installation(&dir, "Packs Live", "1.20.1", false).unwrap();

        // Use the #[tokio::test] runtime (no second runtime — dropping one
        // from an async context panics).
        let handle = tokio::runtime::Handle::current();
        let mut state = crate::app::AppState::from_data_dir(dir.clone(), handle.clone());
        state.mod_browser = Some({
            let mut browser = ModBrowser::new(
                BrowserMode::Installation("Packs Live".to_string()),
                CatalogKind::ResourcePack,
                Some("1.20.1".to_string()),
                &state.settings,
            );
            browser.set_debounce(Duration::from_millis(10));
            browser
        });

        let ctx = egui::Context::default();
        crate::theme::apply(&ctx);
        let mut time = 0.0f64;
        macro_rules! draw_frame {
            () => {{
                time += 0.1;
                ctx.run(headless_input(time, Vec::new()), |ctx| state.draw(ctx))
            }};
        }

        let _ = draw_frame!(); // warm-up
        state.mod_browser.as_mut().unwrap().set_query("conquest");

        // 1. Search: results must arrive and only contain resource packs
        //    (the client filters out mods/modpacks the API leaks in).
        let deadline = std::time::Instant::now() + Duration::from_secs(90);
        loop {
            let _ = draw_frame!();
            let b = state.mod_browser.as_ref().unwrap();
            if !b.loading() && !b.results().is_empty() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for the Modrinth pack search"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        // Not the first one: a pack named exactly "Conquest" goes before it.
        let results = state.mod_browser.as_ref().unwrap().results();
        let first = results
            .iter()
            .find(|hit| hit.title == "Conquest Reforged Resource Pack")
            .expect("the pack is found")
            .clone();
        assert_eq!(first.source, "Modrinth");
        // `key` is the normalized title; the slug (version_key) identifies
        // the project for the version lookup.
        assert_eq!(first.key, "conquest reforged resource pack");
        assert_eq!(first.version_key, "conquest-reforged-resource-pack");

        // 2. Tick the hit and wait for its version list to resolve.
        state
            .mod_browser
            .as_mut()
            .unwrap()
            .toggle_hit(&first.key, &handle);
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            let _ = draw_frame!();
            if !state.mod_browser.as_ref().unwrap().is_resolving() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for the version list"
            );
            tokio::time::sleep(Duration::from_millis(100)).await;
        }

        // 3. Click "Add Selected (1)" and wait for the download + install.
        let out = draw_frame!();
        let add_rect = out
            .shapes
            .iter()
            .find_map(|clipped| match &clipped.shape {
                egui::Shape::Text(t) if t.galley.text().starts_with("Add Selected") => {
                    Some(egui::Rect::from_min_size(t.pos, t.galley.size()))
                }
                _ => None,
            })
            .expect("Add Selected button rendered");
        let (down, up) = click_events(add_rect.center());
        // Advance `time` sequentially: egui's pointer history panics in
        // debug builds if a frame's time is not greater than the last.
        time += 0.1;
        let _ = ctx.run(headless_input(time, down), |ctx| state.draw(ctx));
        time += 0.1;
        let _ = ctx.run(headless_input(time, up), |ctx| state.draw(ctx));

        let deadline = std::time::Instant::now() + Duration::from_secs(300);
        loop {
            let _ = draw_frame!();
            if !state.mod_browser.as_ref().unwrap().is_adding() {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "timed out waiting for the pack download"
            );
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        // 4. On-disk verification: manifest entry (enabled for launch) +
        //    real file in resourcepacks/, no leftovers, mods untouched.
        let inst = load_installation(&dir, "Packs Live").unwrap();
        assert_eq!(inst.resourcepacks.len(), 1, "one manifest entry");
        let entry = &inst.resourcepacks[0];
        assert_eq!(entry.name, "Conquest Reforged Resource Pack");
        assert!(matches!(
            entry.source,
            ModSource::Modrinth { ref slug } if slug == "conquest-reforged-resource-pack"
        ));
        assert!(entry.enabled, "the selected pack is enabled at launch");
        assert_eq!(inst.enabled_resourcepacks().len(), 1);
        let file = installation_dir(&dir, "Packs Live")
            .join("resourcepacks")
            .join(&entry.file);
        assert!(file.is_file(), "pack file on disk: {}", file.display());
        assert!(
            std::fs::metadata(&file).unwrap().len() > 10_000,
            "the downloaded zip is real"
        );
        for p in
            std::fs::read_dir(installation_dir(&dir, "Packs Live").join("resourcepacks")).unwrap()
        {
            let name = p.unwrap().file_name().to_string_lossy().to_string();
            assert!(!name.ends_with(".part"), "no temp file left: {name}");
        }
        assert!(inst.mods.is_empty(), "a pack add must not touch mods");

        // Cleanup (the shared data store is untouched — this is a temp dir).
        delete_installation_keep_dir(&dir, "Packs Live");
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn delete_installation_keep_dir(dir: &Path, name: &str) {
        let _ = mc_manager::model::installation::delete_installation(dir, name);
    }
}
