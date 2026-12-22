//! The warning shown on every tab while the disk is nearly full.

use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};

use eframe::egui::{self, RichText};
use mc_manager::core::disk_space;
use mc_manager::core::import::format_bytes;

use crate::app::AppState;
use crate::theme;

const CHECK_EVERY: Duration = Duration::from_secs(30);

/// The last measurement of the data folder's disk.
#[derive(Default)]
pub struct LowDisk {
    pub free: Option<u64>,
    /// When it was measured; `None` asks for a new one.
    pub checked: Option<Instant>,
    incoming: Option<Receiver<Option<u64>>>,
}

impl LowDisk {
    fn warning(&self) -> Option<String> {
        let free = self.free.filter(|free| disk_space::is_low(*free))?;
        Some(format!(
            "Only {} of disk space is left for Minecraft. A full disk can damage worlds: \
             delete restore points or other files you don't need.",
            format_bytes(free)
        ))
    }
}

impl AppState {
    /// Measure in the background every now and then, and warn when low.
    pub fn draw_low_disk(&mut self, ctx: &egui::Context) {
        self.poll_free_space();
        let wait = match self.low_disk.incoming {
            Some(_) => Duration::from_millis(250),
            None => CHECK_EVERY,
        };
        ctx.request_repaint_after(wait);
        let Some(text) = self.low_disk.warning() else {
            return;
        };
        egui::TopBottomPanel::top("low_disk")
            .frame(
                egui::Frame::none()
                    .fill(theme::PANEL)
                    .inner_margin(egui::Margin::symmetric(16.0, 8.0)),
            )
            .show(ctx, |ui| {
                ui.label(RichText::new(text).strong().color(theme::ORANGE));
            });
    }

    fn poll_free_space(&mut self) {
        if let Some(incoming) = &self.low_disk.incoming {
            match incoming.try_recv() {
                Ok(free) => self.low_disk.free = free,
                Err(TryRecvError::Empty) => return,
                Err(TryRecvError::Disconnected) => {}
            }
            self.low_disk.incoming = None;
            return;
        }
        let checked = self.low_disk.checked;
        if checked.is_some_and(|checked| checked.elapsed() < CHECK_EVERY) {
            return;
        }
        self.low_disk.checked = Some(Instant::now());
        let (tx, incoming) = std::sync::mpsc::channel();
        let data_dir = self.data_dir.clone();
        self.runtime.spawn_blocking(move || {
            let _ = tx.send(disk_space::free(&data_dir));
        });
        self.low_disk.incoming = Some(incoming);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_warning_appears_only_when_space_is_low() {
        let warning = |free| {
            let disk = LowDisk {
                free,
                ..Default::default()
            };
            disk.warning()
        };
        assert!(warning(Some(3 << 30)).unwrap().contains("Only 3.0 GB"));
        assert_eq!(warning(Some(100 << 30)), None);
        assert_eq!(warning(None), None, "unknown is not low");
    }

    #[test]
    fn free_space_is_measured_in_the_background() {
        let dir = std::env::temp_dir().join(format!("mc-manager-low-{}", std::process::id()));
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let mut state = AppState::from_data_dir(dir.clone(), runtime.handle().clone());
        let deadline = Instant::now() + Duration::from_secs(10);
        while state.low_disk.free.is_none() {
            assert!(Instant::now() < deadline, "no measurement");
            state.poll_free_space();
            std::thread::sleep(Duration::from_millis(2));
        }
        assert!(state.low_disk.incoming.is_none());
        state.poll_free_space();
        assert!(state.low_disk.incoming.is_none(), "not again right away");
        state.low_disk.checked = None;
        state.poll_free_space();
        assert!(state.low_disk.incoming.is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
