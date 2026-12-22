//! The built-in assistant on the Chat and Settings tabs: the offer to
//! download it, the download itself, switching the chat to it, and keeping
//! its model out of the way of games.
//!
//! The model only runs while the chat needs it: it starts with the first
//! message ([`mc_manager::llm::ChatBackend::BuiltIn`]), stops as soon as a
//! game is running and no turn is in flight, and stops with the app (its
//! process is killed when [`LocalLlm`] is dropped).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::Arc;
use std::time::Duration;

use eframe::egui::{self, RichText, Ui};
use mc_manager::core::import::format_bytes;
use mc_manager::llm::local::{self, InstallProgress, LocalLlm};
use mc_manager::llm::LlmClient;
use mc_manager::model::LlmProvider;

use crate::app::{AppState, Tab};
use crate::theme;

/// How long the check for the configured LLM server may take.
const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// A download in flight.
struct Install {
    done: Arc<AtomicU64>,
    total: Arc<AtomicU64>,
    cancel: Arc<AtomicBool>,
    result: Receiver<Result<(), String>>,
}

/// Whether the configured LLM server answers.
#[derive(Default)]
enum Probe {
    #[default]
    Unknown,
    Checking {
        url: String,
        result: Receiver<bool>,
    },
    Done {
        url: String,
        reachable: bool,
    },
}

/// State of the built-in assistant.
pub struct Assistant {
    /// The model's server; shared with the chat turns that start it.
    pub llm: Arc<LocalLlm>,
    installed: bool,
    install: Option<Install>,
    probe: Probe,
    /// The Chat tab was open last frame (the server is checked on entry).
    chat_open: bool,
}

impl Assistant {
    pub fn new(data_dir: &std::path::Path) -> Self {
        Self {
            llm: Arc::new(LocalLlm::new(data_dir.to_path_buf())),
            installed: local::is_installed(data_dir),
            install: None,
            probe: Probe::Unknown,
            chat_open: false,
        }
    }

    pub fn is_downloading(&self) -> bool {
        self.install.is_some()
    }

    /// `(done, total)` bytes of the download in flight.
    fn progress(&self) -> Option<(u64, u64)> {
        let install = self.install.as_ref()?;
        Some((
            install.done.load(Ordering::Relaxed),
            install.total.load(Ordering::Relaxed),
        ))
    }

    /// Pretend the configured server was checked (screenshots).
    #[cfg(test)]
    pub(crate) fn assume_checked(&mut self, url: &str, reachable: bool) {
        self.probe = Probe::Done {
            url: url.to_string(),
            reachable,
        };
        // Already on the Chat tab, so no fresh check replaces this one.
        self.chat_open = true;
    }

    /// Pretend a download is in flight (screenshots).
    #[cfg(test)]
    pub(crate) fn assume_downloading(&mut self, done: u64, total: u64) {
        self.install = Some(Install {
            done: Arc::new(AtomicU64::new(done)),
            total: Arc::new(AtomicU64::new(total)),
            cancel: Arc::new(AtomicBool::new(false)),
            result: {
                let (tx, rx) = std::sync::mpsc::channel();
                // A live sender keeps the download "in flight".
                std::mem::forget(tx);
                rx
            },
        });
    }

    /// Whether the configured server was checked and did not answer.
    fn server_unreachable(&self, url: &str) -> bool {
        matches!(&self.probe, Probe::Done { url: checked, reachable: false } if checked == url)
    }
}

impl AppState {
    fn uses_built_in(&self) -> bool {
        self.settings.llm.provider == LlmProvider::BuiltIn
    }

    /// Download the built-in assistant in the background, then switch the
    /// chat to it.
    pub fn download_built_in_assistant(&mut self) {
        if self.assistant.install.is_some() {
            return;
        }
        let done = Arc::new(AtomicU64::new(0));
        let total = Arc::new(AtomicU64::new(local::download_size(&self.data_dir)));
        let cancel = Arc::new(AtomicBool::new(false));
        let (tx, result) = std::sync::mpsc::channel();
        let data_dir = self.data_dir.clone();
        let (counter, size, stop) = (Arc::clone(&done), Arc::clone(&total), Arc::clone(&cancel));
        self.runtime.spawn(async move {
            let http = download_client();
            let report = move |p: InstallProgress| {
                counter.store(p.done, Ordering::Relaxed);
                size.store(p.total, Ordering::Relaxed);
            };
            let outcome = local::install(&data_dir, &http, &report, &stop)
                .await
                .map_err(|err| err.to_string());
            // The receiver only goes away together with the window.
            let _ = tx.send(outcome);
        });
        tracing::info!("downloading the built-in assistant");
        self.assistant.install = Some(Install {
            done,
            total,
            cancel,
            result,
        });
    }

    /// Stop the download; what arrived so far is kept for the next try.
    pub fn cancel_built_in_download(&mut self) {
        if let Some(install) = &self.assistant.install {
            install.cancel.store(true, Ordering::Relaxed);
        }
    }

    /// Let the built-in assistant answer the chat.
    pub fn use_built_in_assistant(&mut self) {
        if !self.uses_built_in() {
            self.settings.llm.provider = LlmProvider::BuiltIn;
            self.save_settings();
        }
    }

    /// Let the configured LLM server answer the chat again.
    pub fn use_llm_server(&mut self) {
        if self.uses_built_in() {
            self.settings.llm.provider = LlmProvider::Server;
            self.save_settings();
        }
        self.stop_built_in_assistant();
        self.assistant.probe = Probe::Unknown;
    }

    /// Stop the built-in assistant's model (it starts again with the next
    /// message).
    pub fn stop_built_in_assistant(&mut self) {
        if self.assistant.llm.stop() {
            tracing::info!("built-in assistant stopped by the user");
        }
    }

    /// Delete the downloaded model and runtime.
    pub fn remove_built_in_assistant(&mut self) {
        if self.chat_waiting {
            self.show_error("Wait until the assistant has answered");
            return;
        }
        self.assistant.llm.stop();
        match local::uninstall(&self.data_dir) {
            Ok(()) => {
                self.assistant.installed = false;
                if self.uses_built_in() {
                    self.settings.llm.provider = LlmProvider::Server;
                    self.save_settings();
                }
                self.show_success("Removed the built-in assistant");
            }
            Err(err) => self.fail("remove the built-in assistant", err, None),
        }
    }

    /// Per-frame upkeep: finish downloads, check the configured server
    /// when the Chat tab opens, and stop the model while a game runs.
    pub fn poll_assistant(&mut self, ctx: &egui::Context) {
        self.poll_built_in_download();
        self.probe_llm_server_on_chat_entry();
        self.poll_llm_server_probe();
        self.pause_built_in_for_game();
        let busy = self.assistant.install.is_some()
            || matches!(self.assistant.probe, Probe::Checking { .. })
            || self.assistant.llm.is_starting();
        if busy {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
    }

    fn poll_built_in_download(&mut self) {
        let Some(install) = &self.assistant.install else {
            return;
        };
        let outcome = match install.result.try_recv() {
            Ok(outcome) => outcome,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => Err("the download stopped".to_string()),
        };
        let cancelled = install.cancel.load(Ordering::Relaxed);
        self.assistant.install = None;
        self.assistant.installed = local::is_installed(&self.data_dir);
        match outcome {
            Ok(()) => {
                self.use_built_in_assistant();
                self.show_success(format!(
                    "The built-in assistant ({}) is ready",
                    local::MODEL_LABEL
                ));
            }
            Err(_) if cancelled => self.show_toast("Download paused — it continues next time"),
            Err(err) => self.fail("download the built-in assistant", err, None),
        }
    }

    fn probe_llm_server_on_chat_entry(&mut self) {
        let open = self.active_tab == Tab::Chat;
        let entered = open && !self.assistant.chat_open;
        self.assistant.chat_open = open;
        if !entered || self.uses_built_in() || self.chat_waiting {
            return;
        }
        let url = self.settings.llm.base_url.trim().to_string();
        if url.is_empty() {
            self.assistant.probe = Probe::Done {
                url,
                reachable: false,
            };
            return;
        }
        let client = LlmClient::from_settings(&self.settings);
        let (tx, result) = std::sync::mpsc::channel();
        self.runtime.spawn(async move {
            let _ = tx.send(client.is_reachable(PROBE_TIMEOUT).await);
        });
        self.assistant.probe = Probe::Checking { url, result };
    }

    fn poll_llm_server_probe(&mut self) {
        let Probe::Checking { url, result } = &self.assistant.probe else {
            return;
        };
        let reachable = match result.try_recv() {
            Ok(reachable) => reachable,
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => false,
        };
        let url = url.clone();
        tracing::info!(%url, reachable, "checked the LLM server");
        self.assistant.probe = Probe::Done { url, reachable };
    }

    /// A game gets the computer to itself: the model stops while one runs,
    /// unless the user is waiting for an answer right now.
    fn pause_built_in_for_game(&mut self) {
        let game_running = self.client.as_ref().is_some_and(|c| c.is_active());
        if game_running && !self.chat_waiting && self.assistant.llm.stop() {
            tracing::info!("built-in assistant stopped for the game");
            self.show_toast("The built-in assistant stopped so the game runs smoothly");
        }
    }
}

fn download_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(concat!("mc-manager/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(Duration::from_secs(15))
        // No overall timeout: the model is 5 GB. A stalled connection still
        // ends, and the next attempt resumes.
        .read_timeout(Duration::from_secs(60))
        .build()
        .expect("reqwest client builder should succeed with default configuration")
}

/// The one-line status of the built-in assistant.
fn status_line(state: &AppState) -> String {
    let llm = &state.assistant.llm;
    if !state.assistant.installed {
        return "not downloaded".to_string();
    }
    if llm.is_starting() {
        "starting…".to_string()
    } else if llm.is_running() {
        "running".to_string()
    } else {
        "stopped — starts with your next message".to_string()
    }
}

/// The download's progress bar with a Cancel button.
fn draw_download(state: &mut AppState, ui: &mut Ui) {
    let Some((done, total)) = state.assistant.progress() else {
        return;
    };
    let fraction = if total == 0 {
        0.0
    } else {
        done as f32 / total as f32
    };
    ui.add(theme::BlockProgressBar::new(fraction).width(420.0));
    ui.horizontal(|ui| {
        ui.label(
            RichText::new(format!(
                "Downloading {}: {} of {}",
                local::MODEL_LABEL,
                format_bytes(done),
                format_bytes(total)
            ))
            .weak()
            .size(12.0),
        );
        if theme::BlockButton::new("Cancel")
            .size(11.0)
            .show(ui)
            .clicked()
        {
            state.cancel_built_in_download();
        }
    });
}

/// What downloading costs, for the offer.
fn download_note(state: &AppState) -> String {
    format!(
        "{} runs on this computer, on the graphics card (it needs about 4 GB of its memory, \
         so a GTX 1080 is plenty), otherwise slower on the processor. It only runs while you \
         chat and stops when a game starts. Download: {}.",
        local::MODEL_LABEL,
        format_bytes(local::download_size(&state.data_dir))
    )
}

/// The Chat tab's line about which LLM answers, with the switch.
pub fn chat_status(state: &mut AppState, ui: &mut Ui) {
    let mut switch_to_server = false;
    let mut switch_to_built_in = false;
    ui.horizontal(|ui| {
        if state.uses_built_in() {
            ui.label(
                RichText::new(format!(
                    "LLM: built-in assistant ({}) — {}",
                    local::MODEL_LABEL,
                    status_line(state)
                ))
                .weak()
                .size(12.0),
            );
            switch_to_server = theme::BlockButton::new("Use my LLM server")
                .size(11.0)
                .show(ui)
                .on_hover_text("Answer with the server set on the Settings tab")
                .clicked();
            return;
        }
        let base_url = state.settings.llm.base_url.trim();
        let text = if base_url.is_empty() {
            "No LLM server configured yet — set the URL on the Settings tab.".to_string()
        } else {
            format!("LLM: {} (model: {})", base_url, state.settings.llm.model)
        };
        ui.label(RichText::new(text).weak().size(12.0));
        if !state.assistant.is_downloading() {
            let label = if state.assistant.installed {
                "Use the built-in assistant"
            } else {
                "Get the built-in assistant"
            };
            switch_to_built_in = theme::BlockButton::new(label)
                .size(11.0)
                .show(ui)
                .on_hover_text(format!(
                    "Run {} on this computer instead",
                    local::MODEL_LABEL
                ))
                .clicked();
        }
    });
    if switch_to_server {
        state.use_llm_server();
    }
    if switch_to_built_in {
        if state.assistant.installed {
            state.use_built_in_assistant();
        } else {
            state.download_built_in_assistant();
        }
    }
}

/// The Chat tab's offer when no LLM server answers, and the download's
/// progress.
pub fn chat_offer(state: &mut AppState, ui: &mut Ui) {
    if state.assistant.is_downloading() {
        theme::BlockPanel::new()
            .title("Built-in assistant")
            .show(ui, |ui| draw_download(state, ui));
        ui.add_space(6.0);
        return;
    }
    let url = state.settings.llm.base_url.trim().to_string();
    if state.uses_built_in() || !state.assistant.server_unreachable(&url) {
        return;
    }
    let mut clicked = false;
    theme::BlockPanel::new()
        .title("No LLM server found")
        .show(ui, |ui| {
            let found = if url.is_empty() {
                "No LLM server is set up.".to_string()
            } else {
                format!("Nothing answers at {url}.")
            };
            if state.assistant.installed {
                ui.label(format!(
                    "{found} The built-in assistant is downloaded and can answer instead."
                ));
            } else {
                ui.label(format!(
                    "{found} MC Manager can download a built-in assistant and run it for you."
                ));
                ui.label(RichText::new(download_note(state)).weak().size(12.0));
            }
            ui.add_space(4.0);
            let label = if state.assistant.installed {
                "Use the built-in assistant"
            } else {
                "Download the built-in assistant"
            };
            clicked = theme::BlockButton::new(label).accent().show(ui).clicked();
        });
    ui.add_space(6.0);
    if clicked {
        if state.assistant.installed {
            state.use_built_in_assistant();
        } else {
            state.download_built_in_assistant();
        }
    }
}

/// The built-in assistant's part of Settings > Local LLM.
pub fn settings_section(state: &mut AppState, ui: &mut Ui) {
    enum Click {
        UseBuiltIn,
        UseServer,
        Download,
        Stop,
        Remove,
    }
    let mut click = None;
    ui.horizontal(|ui| {
        ui.allocate_ui_with_layout(
            egui::vec2(190.0, 26.0),
            egui::Layout::left_to_right(egui::Align::Center),
            |ui| ui.label(RichText::new("Chat answers from").color(theme::TEXT)),
        );
        for (built_in, label) in [(true, "Built-in assistant"), (false, "My LLM server")] {
            let selected = state.uses_built_in() == built_in;
            let button = theme::BlockButton::new(label);
            let button = if selected { button.accent() } else { button };
            if button.show(ui).clicked() && !selected {
                click = Some(if built_in {
                    Click::UseBuiltIn
                } else {
                    Click::UseServer
                });
            }
        }
    });
    ui.add_space(4.0);
    if state.assistant.is_downloading() {
        draw_download(state, ui);
    } else if state.assistant.installed {
        ui.label(
            RichText::new(format!(
                "Built-in assistant ({}): {}. It stops when a game starts and when MC Manager closes.",
                local::MODEL_LABEL,
                status_line(state)
            ))
            .weak(),
        );
        ui.horizontal(|ui| {
            let running = state.assistant.llm.is_running();
            if theme::BlockButton::new("Stop now")
                .enabled(running && !state.chat_waiting)
                .show(ui)
                .on_hover_text("Free the graphics card now")
                .clicked()
            {
                click = Some(Click::Stop);
            }
            if theme::BlockButton::new("Remove")
                .danger()
                .show(ui)
                .on_hover_text("Delete the downloaded model and runtime")
                .clicked()
            {
                click = Some(Click::Remove);
            }
        });
    } else if local::runtime_package().is_none() {
        ui.label(
            RichText::new("The built-in assistant is only available on 64-bit Windows and Linux.")
                .weak(),
        );
    } else {
        ui.label(RichText::new(download_note(state)).weak());
        if theme::BlockButton::new("Download the built-in assistant")
            .accent()
            .show(ui)
            .clicked()
        {
            click = Some(Click::Download);
        }
    }
    match click {
        Some(Click::UseBuiltIn) if !state.assistant.installed => {
            state.download_built_in_assistant()
        }
        Some(Click::UseBuiltIn) => state.use_built_in_assistant(),
        Some(Click::UseServer) => state.use_llm_server(),
        Some(Click::Download) => state.download_built_in_assistant(),
        Some(Click::Stop) => state.stop_built_in_assistant(),
        Some(Click::Remove) => state.remove_built_in_assistant(),
        None => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{ClientSession, ClientStatus};
    use mc_manager::llm::mock::MockLlm;
    use mc_manager::llm::ChatRole;
    use mc_manager::model::Settings;
    use std::path::PathBuf;
    use std::time::Instant;

    fn setup(tag: &str) -> (PathBuf, tokio::runtime::Runtime, AppState) {
        let dir =
            std::env::temp_dir().join(format!("mc-manager-assistant-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let state = AppState::from_data_dir(dir.clone(), runtime.handle().clone());
        (dir, runtime, state)
    }

    fn spin(state: &mut AppState, mut done: impl FnMut(&mut AppState) -> bool) {
        let ctx = egui::Context::default();
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done(state) {
            assert!(Instant::now() < deadline, "timed out");
            std::thread::sleep(Duration::from_millis(10));
            state.poll_assistant(&ctx);
            state.drain_chat_events();
        }
    }

    #[cfg(unix)]
    fn game(state: &mut AppState) {
        state.client = Some(ClientSession {
            installation: "Hub".into(),
            status: ClientStatus::Running,
            pid: None,
            java: None,
            log_path: PathBuf::new(),
            progress: None,
            java_download: None,
            started_at: None,
        });
    }

    #[cfg(unix)]
    #[test]
    fn the_model_stops_when_a_game_runs_but_not_mid_answer() {
        let (dir, runtime, mut state) = setup("game");
        let mock = runtime.block_on(MockLlm::start(200, "ok"));
        state.assistant.llm = Arc::new(LocalLlm::with_program(
            dir.clone(),
            PathBuf::from("sleep"),
            vec!["30".into()],
            mock.base_url().trim_end_matches("/v1").to_string(),
            "key".into(),
        ));
        runtime
            .block_on(state.assistant.llm.ensure_running())
            .unwrap();
        let ctx = egui::Context::default();

        state.poll_assistant(&ctx);
        assert!(
            state.assistant.llm.is_running(),
            "no game, no reason to stop"
        );

        game(&mut state);
        state.chat_waiting = true;
        state.poll_assistant(&ctx);
        assert!(
            state.assistant.llm.is_running(),
            "the answer the user waits for finishes first"
        );

        state.chat_waiting = false;
        state.poll_assistant(&ctx);
        assert!(!state.assistant.llm.is_running());
        assert!(state
            .toasts
            .iter()
            .any(|t| t.message.contains("stopped so the game runs smoothly")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unanswering_server_brings_up_the_offer() {
        let (dir, _runtime, mut state) = setup("offer");
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/v1", closed.local_addr().unwrap());
        drop(closed);
        state.settings.llm.base_url = url.clone();
        state.active_tab = Tab::Chat;
        spin(&mut state, |s| {
            matches!(s.assistant.probe, Probe::Done { .. })
        });
        assert!(state.assistant.server_unreachable(&url));

        // Another URL has not been checked yet.
        assert!(!state.assistant.server_unreachable("http://elsewhere/v1"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_answering_server_needs_no_offer() {
        let (dir, runtime, mut state) = setup("no-offer");
        let mock = runtime.block_on(MockLlm::start(200, "{}"));
        state.settings.llm.base_url = mock.base_url();
        state.active_tab = Tab::Chat;
        spin(&mut state, |s| {
            matches!(s.assistant.probe, Probe::Done { .. })
        });
        assert!(!state.assistant.server_unreachable(&mock.base_url()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_built_in_turn_without_the_download_says_so() {
        let (dir, _runtime, mut state) = setup("missing");
        state.settings.llm.provider = LlmProvider::BuiltIn;
        state.chat_input = "hello".into();
        state.send_chat();
        assert!(state.chat_waiting);
        spin(&mut state, |s| !s.chat_waiting);
        let last = state.chat.last().unwrap();
        assert_eq!(last.role, ChatRole::Error);
        assert!(last.content.contains("not downloaded"), "{}", last.content);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_chosen_llm_is_saved() {
        let (dir, _runtime, mut state) = setup("switch");
        state.use_built_in_assistant();
        assert_eq!(Settings::load(&dir).llm.provider, LlmProvider::BuiltIn);
        state.use_llm_server();
        assert_eq!(Settings::load(&dir).llm.provider, LlmProvider::Server);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
