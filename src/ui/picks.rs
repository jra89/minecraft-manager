//! The mods or resource packs picked in a [`super::modbrowser::ModBrowser`].
//!
//! The list outlives searches, so it can be built from several of them or
//! from pasted links. For mods it also finds the loader that runs them all
//! and the other mods they need.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::mpsc;

use eframe::egui::{self, RichText, Ui};
use tokio::runtime::Handle;

use mc_manager::core::loader::Loader;
use mc_manager::core::mod_install::{find_required_mods, RequiredMods};
use mc_manager::model::installation::load_installation;
use mc_manager::mods::catalog::{Catalog, CatalogHit, CatalogKind, CatalogVersionFile};
use mc_manager::mods::compat::{self, Fit, Pick};

use crate::theme;

/// The list scrolls beyond this height.
const MAX_HEIGHT: f32 = 130.0;

/// What required mods were looked up for.
#[derive(Clone, PartialEq, Eq)]
struct Wanted {
    game_version: String,
    loader: Option<Loader>,
    files: Vec<String>,
}

enum Event {
    Files {
        key: String,
        game_version: String,
        files: Vec<CatalogVersionFile>,
    },
    Required {
        wanted: Wanted,
        required: RequiredMods,
    },
}

/// See the module docs.
pub struct PickList {
    kind: CatalogKind,
    picks: Vec<Pick>,
    /// Keys of the picks whose files are still being fetched.
    loading: HashSet<String>,
    /// The Minecraft version the files were fetched for.
    game_version: String,
    /// The loader of the installation; all picks must have a file for it.
    fixed_loader: Option<Loader>,
    /// The loader chosen for the picks when there is no fixed one.
    chosen_loader: Option<Loader>,
    /// The existing installation the picks are for: data folder and name.
    installation: Option<(PathBuf, String)>,
    /// The last lookup of required mods; `None` inside while it runs.
    required: Option<(Wanted, Option<RequiredMods>)>,
    tx: mpsc::Sender<Event>,
    rx: mpsc::Receiver<Event>,
}

impl PickList {
    pub fn new(kind: CatalogKind) -> Self {
        let (tx, rx) = mpsc::channel();
        Self {
            kind,
            picks: Vec::new(),
            loading: HashSet::new(),
            game_version: String::new(),
            fixed_loader: None,
            chosen_loader: None,
            installation: None,
            required: None,
            tx,
            rx,
        }
    }

    pub fn len(&self) -> usize {
        self.picks.len()
    }

    pub fn is_empty(&self) -> bool {
        self.picks.is_empty()
    }

    pub fn contains(&self, key: &str) -> bool {
        self.picks.iter().any(|pick| pick.hit.key == key)
    }

    /// Put `hit` on the list, unless it is there.
    pub fn add(&mut self, hit: CatalogHit, catalog: &Catalog, runtime: &Handle) {
        if self.contains(&hit.key) {
            return;
        }
        self.picks.push(Pick {
            hit: hit.clone(),
            files: Vec::new(),
        });
        self.fetch(hit, catalog, runtime);
    }

    pub fn remove(&mut self, key: &str) {
        self.picks.retain(|pick| pick.hit.key != key);
        self.loading.remove(key);
    }

    pub fn clear(&mut self) {
        self.picks.clear();
        self.loading.clear();
        self.chosen_loader = None;
        self.required = None;
    }

    /// Show `picks` without looking anything up (screenshots).
    #[cfg(test)]
    pub fn inject_for_test(&mut self, picks: Vec<Pick>, game_version: &str) {
        self.picks = picks;
        self.game_version = game_version.to_string();
    }

    /// The loader the picks run on, for mods.
    pub fn loader(&self) -> Option<Loader> {
        self.fixed_loader.or(self.chosen_loader)
    }

    /// The loader that has to be added to the existing installation first.
    pub fn loader_to_add(&self) -> Option<Loader> {
        match (&self.installation, self.fixed_loader) {
            (Some(_), None) => self.chosen_loader,
            _ => None,
        }
    }

    /// The file of every pick, followed by those of the mods they need.
    pub fn files(&self) -> Vec<CatalogVersionFile> {
        let mut files = self.picked_files();
        files.extend(self.required_mods().iter().flat_map(|r| r.files.clone()));
        files
    }

    fn picked_files(&self) -> Vec<CatalogVersionFile> {
        let files = self.picks.iter().filter_map(|pick| self.file_of(pick));
        files.cloned().collect()
    }

    fn file_of<'a>(&self, pick: &'a Pick) -> Option<&'a CatalogVersionFile> {
        pick.file_for(&self.game_version, self.loader())
    }

    /// The version that was picked of the hit with `key`.
    pub fn version_of(&self, key: &str) -> Option<&str> {
        let pick = self.picks.iter().find(|pick| pick.hit.key == key)?;
        self.file_of(pick).map(|file| file.version_number.as_str())
    }

    fn required_mods(&self) -> Option<&RequiredMods> {
        self.required.as_ref()?.1.as_ref()
    }

    /// Still finding files, or the mods they need.
    pub fn is_working(&self) -> bool {
        !self.loading.is_empty() || matches!(self.required, Some((_, None)))
    }

    /// Why the picks cannot be installed together (`None` while looking).
    pub fn problem(&self) -> Option<Fit> {
        if self.picks.is_empty() || !self.loading.is_empty() {
            return None;
        }
        let lacking = |loader| {
            let message = compat::lacking(&self.picks, &self.game_version, loader)?;
            Some(Fit::Conflict {
                message,
                other: None,
            })
        };
        match (self.kind, self.fixed_loader) {
            (CatalogKind::ResourcePack, _) => lacking(None),
            (CatalogKind::Mod, Some(loader)) => lacking(Some(loader)),
            (CatalogKind::Mod, None) => {
                match compat::fit(&self.picks, &self.game_version, self.chosen_loader) {
                    Fit::Runs(_) => None,
                    problem => Some(problem),
                }
            }
        }
    }

    /// Follow the Minecraft version, loader and installation, and collect or
    /// start lookups. Call this once per frame.
    pub fn update(
        &mut self,
        game_version: &str,
        fixed_loader: Option<Loader>,
        installation: Option<(PathBuf, String)>,
        catalog: &Catalog,
        runtime: &Handle,
    ) {
        self.fixed_loader = fixed_loader;
        self.installation = installation;
        if self.game_version != game_version {
            self.game_version = game_version.to_string();
            self.chosen_loader = None;
            let hits: Vec<CatalogHit> = self.picks.iter().map(|pick| pick.hit.clone()).collect();
            for hit in hits {
                self.fetch(hit, catalog, runtime);
            }
        }
        self.collect();
        if self.kind == CatalogKind::Mod && self.loading.is_empty() {
            self.choose_loader();
            self.find_required(catalog, runtime);
        }
    }

    fn collect(&mut self) {
        while let Ok(event) = self.rx.try_recv() {
            match event {
                Event::Files {
                    key,
                    game_version,
                    files,
                } => {
                    let pick = self.picks.iter_mut().find(|pick| pick.hit.key == key);
                    if let Some(pick) = pick.filter(|_| game_version == self.game_version) {
                        pick.files = files;
                        self.loading.remove(&key);
                    }
                }
                Event::Required { wanted, required } => {
                    if let Some((current, result)) = &mut self.required {
                        if *current == wanted {
                            *result = Some(required);
                        }
                    }
                }
            }
        }
    }

    fn choose_loader(&mut self) {
        if self.picks.is_empty() {
            self.chosen_loader = None;
        } else if let Fit::Runs(loader) =
            compat::fit(&self.picks, &self.game_version, self.chosen_loader)
        {
            self.chosen_loader = Some(loader);
        }
    }

    fn fetch(&mut self, hit: CatalogHit, catalog: &Catalog, runtime: &Handle) {
        self.loading.insert(hit.key.clone());
        // Files for every loader are needed to suggest another one.
        let catalog = catalog.clone().with_loader(None);
        let (tx, game_version) = (self.tx.clone(), self.game_version.clone());
        runtime.spawn(async move {
            let files = catalog.get_all_versions(&hit, &game_version).await;
            let _ = tx.send(Event::Files {
                key: hit.key,
                game_version,
                files,
            });
        });
    }

    /// Look up what the picks need, unless that was done or they don't fit.
    fn find_required(&mut self, catalog: &Catalog, runtime: &Handle) {
        if self.picks.is_empty() || self.problem().is_some() {
            self.required = None;
            return;
        }
        let roots = self.picked_files();
        let wanted = Wanted {
            game_version: self.game_version.clone(),
            loader: self.loader(),
            files: roots.iter().map(|file| file.file_name.clone()).collect(),
        };
        if matches!(&self.required, Some((last, _)) if *last == wanted) {
            return;
        }
        self.required = Some((wanted.clone(), None));
        let catalog = catalog.clone().with_loader(wanted.loader.map(Loader::id));
        let (tx, installation) = (self.tx.clone(), self.installation.clone());
        runtime.spawn(async move {
            let installed = installation.and_then(|(data_dir, name)| {
                let loaded = load_installation(&data_dir, &name);
                loaded
                    .inspect_err(|err| tracing::warn!(error = %err, "installed mods unknown"))
                    .ok()
            });
            let installed = installed.map(|inst| inst.mods).unwrap_or_default();
            let version = Some(wanted.game_version.as_str());
            let required = find_required_mods(&catalog, version, &roots, &installed).await;
            let _ = tx.send(Event::Required { wanted, required });
        });
    }

    /// Draw the list. Returns the Minecraft version to switch to when the
    /// user accepts that suggestion.
    pub fn draw(&mut self, ui: &mut Ui) -> Option<String> {
        if self.picks.is_empty() {
            return None;
        }
        ui.horizontal_wrapped(|ui| {
            let title = format!("YOUR {} ({})", self.kind.label(), self.len()).to_uppercase();
            ui.label(
                RichText::new(title)
                    .font(theme::title_font(13.0))
                    .color(theme::GOLD),
            );
            if self.is_working() {
                ui.spinner();
            }
            if let Some(line) = self.loader_line() {
                ui.label(RichText::new(line).size(12.5));
            }
        });
        let mut removed = None;
        let area = egui::ScrollArea::vertical()
            .id_salt("picks")
            .max_height(MAX_HEIGHT);
        theme::blocky_scroll(ui, area, |ui| {
            for pick in &self.picks {
                ui.horizontal(|ui| {
                    let remove = theme::BlockButton::new("Remove").size(10.5).show(ui);
                    if remove.clicked() {
                        removed = Some(pick.hit.key.clone());
                    }
                    ui.label(RichText::new(&pick.hit.title).strong());
                    ui.label(RichText::new(self.describe(pick)).weak().size(12.0));
                });
            }
        });
        if let Some(key) = removed {
            self.remove(&key);
        }
        self.draw_required(ui);
        let switch_to = self.draw_problem(ui);
        ui.add_space(6.0);
        switch_to
    }

    fn loader_line(&self) -> Option<String> {
        if self.kind != CatalogKind::Mod || self.problem().is_some() || !self.loading.is_empty() {
            return None;
        }
        let label = self.loader()?.label();
        Some(match self.fixed_loader {
            Some(_) => format!("They run with {label}."),
            None => format!("They run with {label}, which is set up for you."),
        })
    }

    fn describe(&self, pick: &Pick) -> String {
        let source = &pick.hit.source;
        if self.loading.contains(&pick.hit.key) {
            return format!("{source} · looking for files…");
        }
        let loaders = pick.loaders(&self.game_version).join(", ");
        let version = match self.file_of(pick) {
            Some(file) => file.version_number.as_str(),
            None => "no matching version",
        };
        if loaders.is_empty() {
            format!("{version} · {source}")
        } else {
            format!("{version} · {source} · for {loaders}")
        }
    }

    fn draw_required(&self, ui: &mut Ui) {
        let Some(required) = self.required_mods() else {
            return;
        };
        if !required.files.is_empty() {
            let names: Vec<&str> = required
                .files
                .iter()
                .map(|file| file.project_name.as_str())
                .collect();
            let text = format!("Added too, because they are needed: {}", names.join(", "));
            ui.label(RichText::new(text).size(12.5).color(theme::GREEN));
        }
        if !required.unresolvable.is_empty() {
            let text = format!(
                "Also needed, but no matching file was found: {}. Your mods may not start \
                 without them.",
                required.unresolvable.join(", ")
            );
            ui.label(RichText::new(text).size(12.5).color(theme::ERROR));
        }
    }

    fn draw_problem(&mut self, ui: &mut Ui) -> Option<String> {
        let problem = self.problem()?;
        let (Fit::Switch { message, .. } | Fit::Conflict { message, .. }) = &problem else {
            return None;
        };
        ui.label(RichText::new(format!("⚠ {message}")).color(theme::ERROR));
        match problem {
            Fit::Switch { to, .. } => {
                let button = theme::GrassButton::new(format!("Switch to {}", to.label()));
                if button.size(12.0).show(ui).clicked() {
                    self.chosen_loader = Some(to);
                }
                None
            }
            // An existing installation keeps its version; only its own page
            // changes it, with a warning about the worlds.
            Fit::Conflict {
                other: Some((version, loader)),
                ..
            } if self.installation.is_none() => {
                let label = format!("Use Minecraft {version} with {}", loader.label());
                let button = theme::GrassButton::new(label).size(12.0).show(ui);
                let clicked = button.clicked();
                button.on_hover_text("All your mods have a version for it");
                clicked.then_some(version)
            }
            _ => {
                ui.label(
                    RichText::new("Remove the ones that don't fit to continue.")
                        .weak()
                        .size(12.5),
                );
                None
            }
        }
    }
}
