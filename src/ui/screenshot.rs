//! Test-only software renderer: rasterizes a headless egui frame into a
//! PNG so UI screens can be reviewed without a GPU / display.
//!
//! Run `cargo test --bin mc-manager screenshots -- --ignored` and look in
//! `target/screens/`.

use eframe::egui;
use std::collections::HashMap;
use std::path::Path;

struct Tex {
    w: usize,
    h: usize,
    px: Vec<[f32; 4]>, // premultiplied linear-ish (we stay in sRGB space)
}

/// Keeps textures across frames (font atlas deltas are incremental).
#[derive(Default)]
pub struct Rasterizer {
    textures: HashMap<egui::TextureId, Tex>,
}

impl Rasterizer {
    fn apply_textures(&mut self, delta: &egui::TexturesDelta) {
        for (id, d) in &delta.set {
            let (w, h, px): (usize, usize, Vec<[f32; 4]>) = match &d.image {
                egui::ImageData::Color(img) => (
                    img.size[0],
                    img.size[1],
                    img.pixels
                        .iter()
                        .map(|c| {
                            [
                                c.r() as f32 / 255.0,
                                c.g() as f32 / 255.0,
                                c.b() as f32 / 255.0,
                                c.a() as f32 / 255.0,
                            ]
                        })
                        .collect(),
                ),
                egui::ImageData::Font(img) => (
                    img.size[0],
                    img.size[1],
                    img.srgba_pixels(None)
                        .map(|c| {
                            [
                                c.r() as f32 / 255.0,
                                c.g() as f32 / 255.0,
                                c.b() as f32 / 255.0,
                                c.a() as f32 / 255.0,
                            ]
                        })
                        .collect(),
                ),
            };
            match d.pos {
                None => {
                    self.textures.insert(*id, Tex { w, h, px });
                }
                Some([x0, y0]) => {
                    if let Some(t) = self.textures.get_mut(id) {
                        for y in 0..h {
                            for x in 0..w {
                                if x0 + x < t.w && y0 + y < t.h {
                                    t.px[(y0 + y) * t.w + x0 + x] = px[y * w + x];
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    /// Render a frame's output to an RGB PNG at `path`.
    pub fn render(&mut self, ctx: &egui::Context, out: egui::FullOutput, path: &Path) {
        self.apply_textures(&out.textures_delta);
        let ppp = out.pixels_per_point;
        let screen = ctx.screen_rect();
        let w = (screen.width() * ppp) as usize;
        let h = (screen.height() * ppp) as usize;
        let mut fb = vec![[0.0f32; 3]; w * h];
        let prims = ctx.tessellate(out.shapes, ppp);
        for p in prims {
            let egui::epaint::Primitive::Mesh(mesh) = &p.primitive else {
                continue;
            };
            let Some(tex) = self.textures.get(&mesh.texture_id) else {
                continue;
            };
            let clip = p.clip_rect;
            let cx0 = ((clip.min.x * ppp).max(0.0)) as i32;
            let cy0 = ((clip.min.y * ppp).max(0.0)) as i32;
            let cx1 = ((clip.max.x * ppp).min(w as f32)) as i32;
            let cy1 = ((clip.max.y * ppp).min(h as f32)) as i32;
            for tri in mesh.indices.chunks(3) {
                let v = [
                    &mesh.vertices[tri[0] as usize],
                    &mesh.vertices[tri[1] as usize],
                    &mesh.vertices[tri[2] as usize],
                ];
                let p: Vec<(f32, f32)> = v.iter().map(|v| (v.pos.x * ppp, v.pos.y * ppp)).collect();
                let area =
                    (p[1].0 - p[0].0) * (p[2].1 - p[0].1) - (p[2].0 - p[0].0) * (p[1].1 - p[0].1);
                if area.abs() < 1e-6 {
                    continue;
                }
                let minx = (p.iter().map(|q| q.0).fold(f32::MAX, f32::min).floor() as i32).max(cx0);
                let maxx = (p.iter().map(|q| q.0).fold(f32::MIN, f32::max).ceil() as i32).min(cx1);
                let miny = (p.iter().map(|q| q.1).fold(f32::MAX, f32::min).floor() as i32).max(cy0);
                let maxy = (p.iter().map(|q| q.1).fold(f32::MIN, f32::max).ceil() as i32).min(cy1);
                for y in miny..maxy {
                    for x in minx..maxx {
                        let (px, py) = (x as f32 + 0.5, y as f32 + 0.5);
                        let w0 =
                            ((p[1].0 - px) * (p[2].1 - py) - (p[2].0 - px) * (p[1].1 - py)) / area;
                        let w1 =
                            ((p[2].0 - px) * (p[0].1 - py) - (p[0].0 - px) * (p[2].1 - py)) / area;
                        let w2 = 1.0 - w0 - w1;
                        if w0 < -1e-4 || w1 < -1e-4 || w2 < -1e-4 {
                            continue;
                        }
                        let u = w0 * v[0].uv.x + w1 * v[1].uv.x + w2 * v[2].uv.x;
                        let vv = w0 * v[0].uv.y + w1 * v[1].uv.y + w2 * v[2].uv.y;
                        let wrap = |t: f32| {
                            if !(0.0..=1.0).contains(&t) {
                                t.rem_euclid(1.0)
                            } else {
                                t
                            }
                        };
                        let (u, vv) = (wrap(u), wrap(vv));
                        let tx = ((u * tex.w as f32) as usize).min(tex.w - 1);
                        let ty = ((vv * tex.h as f32) as usize).min(tex.h - 1);
                        let t = tex.px[ty * tex.w + tx];
                        let mut c = [0.0f32; 4];
                        for (k, ck) in c.iter_mut().enumerate() {
                            let a = v[0].color.to_array()[k] as f32 * w0
                                + v[1].color.to_array()[k] as f32 * w1
                                + v[2].color.to_array()[k] as f32 * w2;
                            *ck = a / 255.0 * t[k];
                        }
                        // premultiplied alpha blend
                        let d = &mut fb[y as usize * w + x as usize];
                        for k in 0..3 {
                            d[k] = c[k] + d[k] * (1.0 - c[3]);
                        }
                    }
                }
            }
        }
        let bytes: Vec<u8> = fb
            .iter()
            .flat_map(|c| c.map(|v| (v.clamp(0.0, 1.0) * 255.0) as u8))
            .collect();
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).unwrap();
        }
        let file = std::fs::File::create(path).unwrap();
        let mut enc = png::Encoder::new(std::io::BufWriter::new(file), w as u32, h as u32);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        enc.write_header()
            .unwrap()
            .write_image_data(&bytes)
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::{AppState, Tab};
    use crate::ui::installation_change::{Change, Question, Space};
    use crate::ui::wizard::{Step, VersionRow, VersionsStatus, WizardState};
    use mc_manager::core::loader::Loader;
    use mc_manager::core::mod_update::{ModUpdate, UpdatePlan};
    use mc_manager::core::repair::Problem;
    use mc_manager::core::restore_point;
    use mc_manager::llm::ChatMsg;
    use mc_manager::model::installation;
    use mc_manager::mods::compat::Pick;

    fn input(time: f64, w: f32, h: f32) -> egui::RawInput {
        let viewport_id = egui::ViewportId::default();
        let mut viewports = egui::ViewportIdMap::default();
        viewports.insert(viewport_id, egui::ViewportInfo::default());
        egui::RawInput {
            viewport_id,
            viewports,
            screen_rect: Some(egui::Rect::from_min_size(
                egui::pos2(0.0, 0.0),
                egui::vec2(w, h),
            )),
            time: Some(time),
            predicted_dt: 1.0 / 60.0,
            focused: true,
            ..Default::default()
        }
    }

    /// Renders every main screen to `target/screens/*.png` for visual review.
    #[test]
    #[ignore]
    fn screenshots() {
        let dir = std::env::temp_dir().join(format!("mcm-shots-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(installation::installations_root(&dir)).unwrap();
        let empty_dir = dir.join("empty");
        std::fs::create_dir_all(installation::installations_root(&empty_dir)).unwrap();
        installation::create_installation(&dir, "Survival World", "1.21.11", false).unwrap();
        installation::create_installation(&dir, "Friends Server", "1.21.11", true).unwrap();
        installation::create_installation(&dir, "Creative Builds", "1.20.4", false).unwrap();
        // Two managed Java runtimes for the Settings → Java section.
        for (major, version) in [(21u32, "21.0.13+9"), (8, "8.0.512+9")] {
            let rt_dir = dir.join("java").join(major.to_string());
            let bin = rt_dir.join("jre").join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            std::fs::write(bin.join("java"), vec![0u8; 40_000_000]).unwrap();
            std::fs::write(bin.join("java.exe"), b"").unwrap();
            std::fs::write(
                rt_dir.join(mc_manager::core::java::RUNTIME_INFO_FILE),
                format!(r#"{{"major":{major},"image_type":"jre","version":"{version}"}}"#),
            )
            .unwrap();
        }
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let out_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/screens");
        let (w, h) = (
            std::env::var("SHOT_W")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(1280.0),
            std::env::var("SHOT_H")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(800.0),
        );

        let shoot = |state: &mut AppState, name: &str, prep: &dyn Fn(&mut AppState)| {
            let ctx = egui::Context::default();
            crate::theme::apply(&ctx);
            let mut r = Rasterizer::default();
            prep(state);
            let mut t = 0.0;
            for _ in 0..3 {
                let out = ctx.run(input(t, w, h), |ctx| state.draw(ctx));
                r.apply_textures(&out.textures_delta);
                t += 0.1;
            }
            let out = ctx.run(input(t, w, h), |ctx| state.draw(ctx));
            r.render(&ctx, out, &out_dir.join(format!("{name}.png")));
        };

        let mut empty = AppState::from_data_dir(empty_dir.clone(), rt.handle().clone());
        shoot(&mut empty, "00_empty", &|_| {});
        shoot(&mut empty, "01_library_empty", &|s| {
            s.active_tab = Tab::Library
        });

        let mut s = AppState::from_data_dir(dir.clone(), rt.handle().clone());
        shoot(&mut s, "02_installations", &|s| {
            s.set_selected_installation(Some("Friends Server".into()));
        });
        shoot(&mut s, "03_library", &|s| s.active_tab = Tab::Library);
        shoot(&mut s, "04_server", &|s| s.active_tab = Tab::Server);
        shoot(&mut s, "05_chat_empty", &|s| s.active_tab = Tab::Chat);
        shoot(&mut s, "06_chat", &|s| {
            s.chat.push(ChatMsg::user(
                "Set up a new installation with Sodium and JEI",
            ));
            s.chat.push(ChatMsg::action(
                "create_installation",
                "Created 'Modded' (1.21.11) with 2 mods",
                true,
            ));
            s.chat.push(ChatMsg::assistant(
                "Done! I created **Modded** on 1.21.11 with Sodium and JEI. Press Play to start.",
            ));
            s.chat.push(ChatMsg::error(
                "Could not reach the LLM server at http://localhost:11434",
            ));
        });
        shoot(&mut s, "07_settings", &|s| s.active_tab = Tab::Settings);
        shoot(&mut s, "07a_chat_offer", &|s| {
            s.chat.clear();
            s.active_tab = Tab::Chat;
            let url = s.settings.llm.base_url.clone();
            s.assistant.assume_checked(&url, false);
        });
        shoot(&mut s, "07b_chat_downloading", &|s| {
            s.assistant.assume_downloading(1_900_000_000, 5_006_637_708);
        });
        mc_manager::core::short_lived::save(
            &dir,
            "Survival World",
            "Before the assistant removed Sodium",
        )
        .unwrap();
        shoot(&mut s, "07c_settings_short_lived", &|s| {
            s.active_tab = Tab::Settings;
            s.refresh_backups();
        });
        shoot(&mut s, "08_wizard", &|s| {
            s.active_tab = Tab::Installations;
            s.wizard = Some(crate::ui::wizard::WizardState::new());
        });
        for (name, step) in [
            ("08b_wizard_version", Step::Version),
            ("08c_wizard_review", Step::Review),
        ] {
            shoot(&mut s, name, &|s| {
                let mut w = WizardState::new_with_browser(step, None);
                w.version = "1.21.1".into();
                w.versions_status = VersionsStatus::Loaded;
                w.version_rows = ["1.21.11", "1.21.1", "1.20.1"]
                    .map(|id| VersionRow {
                        id: id.into(),
                        kind: "release".into(),
                        java_required: Some(21),
                        java_available: Some(true),
                    })
                    .into();
                s.wizard = Some(w);
            });
        }
        shoot(&mut s, "09_delete_dialog", &|s| {
            s.wizard = None;
            s.active_tab = Tab::Installations;
            s.delete_confirm = Some(crate::ui::installations::DeleteConfirm::new(
                "Survival World",
            ));
        });
        shoot(&mut s, "09a_edit_dialog", &|s| {
            s.delete_confirm = None;
            let inst = s.selected_installation_obj().unwrap();
            let mut edit = crate::ui::installation_edit::tests::with_players(inst);
            edit.automatic = false;
            edit.memory_gb = 8;
            s.installation_edit = Some(edit);
        });
        s.installation_edit = None;
        let question = |change: Change, needed: u64| {
            let free = Some(7 << 30);
            Some(Question {
                name: "Friends Server".into(),
                change,
                space: Space { needed, free },
            })
        };
        shoot(&mut s, "09b_add_loader", &|s| {
            s.delete_confirm = None;
            s.changes.confirm = question(Change::AddLoader(Loader::NeoForge), 3 << 30);
        });
        let game = dir.join("installations/Friends Server");
        std::fs::create_dir_all(game.join("saves/Home")).unwrap();
        std::fs::write(game.join("saves/Home/level.dat"), [0; 4096]).unwrap();
        let reason = "Before updating MineColonies";
        let point = restore_point::create(&dir, "Friends Server", reason).unwrap();
        shoot(&mut s, "09c_restore_points", &|s| {
            s.changes.confirm = None;
            s.refresh_installations();
            s.open_restore_window("Friends Server");
        });
        s.changes.restore_open = None;
        shoot(&mut s, "09d_go_back", &|s| {
            let (point, worlds) = (point.clone(), true);
            let change = Change::GoBack { point, worlds };
            s.changes.confirm = question(change, 4096);
        });
        shoot(&mut s, "09h_repair", &|s| {
            let duplicate = |name: &str, keep: &str, remove: &str| Problem::Duplicate {
                name: name.into(),
                keep: keep.into(),
                remove: vec![remove.into()],
            };
            let problems = vec![
                duplicate("Deep Dungeon", "deepdungeon-1.1.jar", "deepdungeon-1.0.jar"),
                Problem::Damaged {
                    file: "cut-off.jar".into(),
                },
            ];
            s.changes.confirm = question(Change::Repair(problems), 3 << 30);
        });
        shoot(&mut s, "09e_update", &|s| {
            let file = |name: &str| mc_manager::mods::catalog::CatalogVersionFile {
                file_name: String::new(),
                download_url: String::new(),
                version_number: "1.1.1448".into(),
                display_name: None,
                game_versions: Vec::new(),
                loaders: Vec::new(),
                size_bytes: None,
                sha512: None,
                source: installation::ModSource::Ldtteam {
                    artifact: name.to_lowercase(),
                },
                project_name: name.into(),
                dependencies: Vec::new(),
            };
            let update = |name: &str| {
                let file = file(name);
                let mut installed = file.mod_entry();
                installed.version_number = "1.1.1300".into();
                ModUpdate { installed, file }
            };
            let plan = UpdatePlan {
                requested: vec![update("MineColonies")],
                required: vec![update("Structurize"), update("BlockUI")],
                added: vec![file("Multi-Piston")],
                ..Default::default()
            };
            s.changes.confirm = question(Change::Update(plan), 30 << 30);
        });
        shoot(&mut s, "09f_low_disk", &|s| {
            s.changes.confirm = None;
            s.low_disk.free = Some(3 << 30);
            s.low_disk.checked = Some(std::time::Instant::now());
        });
        s.low_disk = Default::default();
        shoot(&mut s, "09g_app_update", &|s| {
            crate::ui::app_update::tests::offer(s);
        });
        shoot(&mut s, "09i_app_update_dialog", &|s| {
            crate::ui::app_update::tests::open_dialog(s);
        });
        s.app_update = Default::default();
        shoot(&mut s, "10_toasts", &|s| {
            s.changes.confirm = None;
            s.show_success("Installed Sodium 0.6.0 into Friends Server");
            s.show_error("Could not download the server jar: connection refused");
        });
        shoot(&mut s, "11_browse_window", &|s| {
            s.mod_browser = Some(crate::ui::modbrowser::ModBrowser::new(
                crate::ui::modbrowser::BrowserMode::Installation("Friends Server".into()),
                mc_manager::mods::catalog::CatalogKind::Mod,
                Some("1.21.11".into()),
                &s.settings,
            ));
        });
        shoot(&mut s, "14_browse_not_available", &|s| {
            use mc_manager::mods::catalog::{CatalogHit, CatalogSearch, SourceFailure};
            let other = |title: &str, versions: &[&str], loaders: &[&str]| CatalogHit {
                key: title.to_lowercase(),
                title: title.into(),
                source: "CurseForge".into(),
                game_versions: versions.iter().map(|v| v.to_string()).collect(),
                loaders: loaders.iter().map(|v| v.to_string()).collect(),
                ..Default::default()
            };
            let mut browser = crate::ui::modbrowser::ModBrowser::new(
                crate::ui::modbrowser::BrowserMode::Installation("Friends Server".into()),
                mc_manager::mods::catalog::CatalogKind::Mod,
                Some("26.3".into()),
                &s.settings,
            );
            browser.inject_search_for_test(
                "minecolonies",
                CatalogSearch {
                    hits: Vec::new(),
                    other_versions: vec![
                        other(
                            "MineColonies",
                            &["1.21.1", "1.20.1", "1.19.2", "1.18.2", "1.16.5"],
                            &["neoforge", "forge"],
                        ),
                        other(
                            "MineColonies: Block Party",
                            &["1.21.1", "1.20.1"],
                            &["neoforge"],
                        ),
                    ],
                    failures: vec![SourceFailure {
                        source: "Modrinth",
                        message:
                            "Modrinth returned HTTP 522 for https://api.modrinth.com/v2/search"
                                .into(),
                    }],
                    ..Default::default()
                },
            );
            s.mod_browser = Some(browser);
        });
        shoot(&mut s, "14b_browse_switch_confirm", &|s| {
            if let Some(browser) = s.mod_browser.as_mut() {
                browser.request_switch("minecolonies");
            }
        });
        shoot(&mut s, "14c_browse_pasted_link", &|s| {
            use mc_manager::mods::catalog::{CatalogHit, CatalogSearch};
            let mut browser = crate::ui::modbrowser::ModBrowser::new(
                crate::ui::modbrowser::BrowserMode::Installation("Friends Server".into()),
                mc_manager::mods::catalog::CatalogKind::Mod,
                Some("1.21.1".into()),
                &s.settings,
            );
            browser.inject_search_for_test(
                "https://www.curseforge.com/minecraft/mc-mods/minecolonies",
                CatalogSearch {
                    hits: vec![CatalogHit {
                        key: "minecolonies".into(),
                        title: "MineColonies".into(),
                        description: "MineColonies is an interactive building mod that allows \
                                      you to create your own thriving town within Minecraft."
                            .into(),
                        downloads: 57_324_810,
                        source: "CurseForge".into(),
                        version_key: "245506".into(),
                        game_versions: vec!["1.21.1".into(), "1.20.1".into()],
                        loaders: vec!["neoforge".into()],
                        ..Default::default()
                    }],
                    from_link: true,
                    ..Default::default()
                },
            );
            s.mod_browser = Some(browser);
        });
        shoot(&mut s, "14d_browse_link_notice", &|s| {
            use mc_manager::mods::catalog::CatalogSearch;
            let mut browser = crate::ui::modbrowser::ModBrowser::new(
                crate::ui::modbrowser::BrowserMode::Installation("Friends Server".into()),
                mc_manager::mods::catalog::CatalogKind::Mod,
                Some("1.21.1".into()),
                &s.settings,
            );
            browser.inject_search_for_test(
                "https://www.curseforge.com/minecraft/modpacks/all-the-mods-10",
                CatalogSearch {
                    from_link: true,
                    notice: Some(
                        "That link is for a modpack. MC Manager can only add mods and \
                         resource packs here."
                            .into(),
                    ),
                    ..Default::default()
                },
            );
            s.mod_browser = Some(browser);
        });
        for (shot, second) in [
            ("15_wizard_list", "neoforge"),
            ("15b_wizard_switch_loader", "fabric"),
            ("15c_wizard_conflict", "quilt"),
        ] {
            use mc_manager::mods::catalog::{CatalogHit, CatalogKind, CatalogVersionFile};
            shoot(&mut s, shot, &|s| {
                s.mod_browser = None;
                let pick = |title: &str, loaders: &[&str]| Pick {
                    hit: CatalogHit {
                        key: title.to_lowercase(),
                        title: title.into(),
                        source: "Modrinth".into(),
                        ..Default::default()
                    },
                    files: loaders
                        .iter()
                        .map(|loader| CatalogVersionFile {
                            file_name: format!("{title}-{loader}.jar"),
                            download_url: String::new(),
                            version_number: "1.4.2".into(),
                            display_name: None,
                            game_versions: vec!["1.21.1".into()],
                            loaders: vec![loader.to_string()],
                            size_bytes: None,
                            sha512: None,
                            source: installation::ModSource::Modrinth {
                                slug: title.to_lowercase(),
                            },
                            project_name: title.into(),
                            dependencies: Vec::new(),
                        })
                        .collect(),
                };
                let version = Some("1.21.1".into());
                let mode = crate::ui::modbrowser::BrowserMode::Wizard;
                let mut browser = crate::ui::modbrowser::ModBrowser::new(
                    mode,
                    CatalogKind::Mod,
                    version,
                    &s.settings,
                );
                let first = pick("JEI", &["neoforge", "fabric"]);
                let picks = browser.picks_mut();
                picks.inject_for_test(vec![first.clone()], "1.21.1");
                let runtime = s.runtime.clone();
                let nothing = mc_manager::mods::catalog::Catalog::new(Vec::new());
                picks.update("1.21.1", None, None, &nothing, &runtime);
                picks.inject_for_test(vec![first, pick("Second Mod", &[second])], "1.21.1");
                let mut w = WizardState::new_with_browser(Step::Mods, Some(browser));
                w.version = "1.21.1".into();
                s.wizard = Some(w);
                s.active_tab = Tab::Installations;
            });
        }
        for (shot, progress) in [
            ("12_wizard_preparing", None),
            ("13_wizard_creating", Some((120u64, 400u64))),
        ] {
            shoot(&mut s, shot, &|s| {
                s.mod_browser = None;
                s.active_tab = Tab::Installations;
                let (tx, rx) = std::sync::mpsc::channel();
                if let Some((files_done, files_total)) = progress {
                    tx.send(crate::ui::wizard::CreateEvent::Progress {
                        files_done,
                        files_total,
                        current: Some("libraries/org/lwjgl/lwjgl/3.3.3/lwjgl-3.3.3.jar".into()),
                    })
                    .unwrap();
                }
                // Keep the job "running" (a dropped sender reads as a failure).
                std::mem::forget(tx);
                let mut w = crate::ui::wizard::WizardState::new();
                w.creating = Some(crate::ui::wizard::Creating::for_test("Modded", rx));
                s.wizard = Some(w);
            });
        }
        // Import mode: the folders found, then a scanned CurseForge instance.
        let cf = dir.join("import-src").join("All the Mods 9");
        std::fs::create_dir_all(cf.join("mods")).unwrap();
        std::fs::write(
            cf.join("minecraftinstance.json"),
            r#"{"name":"All the Mods 9","gameVersion":"1.20.1","baseModLoader":{"name":"forge-47.2.0"},"installedAddons":[{"addonID":238222,"name":"Just Enough Items (JEI)","installedFile":{"fileName":"jei.jar","displayName":"15.2.0.27"}},{"addonID":1,"name":"Create","installedFile":{"fileName":"create.jar","displayName":"0.5.1.f"}},{"addonID":2,"name":"Applied Energistics 2","installedFile":{"fileName":"ae2.jar","displayName":"15.0.18"}}]}"#,
        )
        .unwrap();
        for jar in ["jei.jar", "create.jar", "ae2.jar"] {
            std::fs::write(cf.join("mods").join(jar), vec![0u8; 300_000]).unwrap();
        }
        std::fs::create_dir_all(cf.join("config")).unwrap();
        std::fs::write(cf.join("config/jei-client.toml"), "x").unwrap();
        std::fs::write(cf.join("options.txt"), "fov:0.5\n").unwrap();
        for world in ["Survival", "Skyblock"] {
            let w = cf.join("saves").join(world);
            std::fs::create_dir_all(&w).unwrap();
            std::fs::write(w.join("level.dat"), vec![0u8; 2_000_000]).unwrap();
        }
        std::fs::create_dir_all(cf.join("logs")).unwrap();
        let candidates = vec![
            mc_manager::core::import::FolderCandidate {
                path: dir.join(".minecraft"),
                launcher: mc_manager::core::import::LauncherKind::Official,
                label: r"Minecraft Launcher — C:\Users\you\AppData\Roaming\.minecraft".into(),
            },
            mc_manager::core::import::FolderCandidate {
                path: cf.clone(),
                launcher: mc_manager::core::import::LauncherKind::CurseForge,
                label: "CurseForge — All the Mods 9".into(),
            },
            mc_manager::core::import::FolderCandidate {
                path: dir.join("x"),
                launcher: mc_manager::core::import::LauncherKind::MultiMc,
                label: "Prism Launcher / MultiMC — Fabulously Optimized".into(),
            },
        ];
        shoot(&mut s, "15_import_pick", &|s| {
            s.active_tab = Tab::Installations;
            let mut w = crate::ui::wizard::WizardState::new();
            w.import = Some(crate::ui::import::ImportView::with_candidates(
                candidates.clone(),
            ));
            s.wizard = Some(w);
        });
        shoot(&mut s, "16_import_found", &|s| {
            s.active_tab = Tab::Installations;
            let mut w = crate::ui::wizard::WizardState::new();
            let mut view = crate::ui::import::ImportView::with_candidates(Vec::new());
            view.path = cf.display().to_string();
            view.apply_scan(mc_manager::core::import::scan_folder(&cf).map_err(|e| e.to_string()));
            view.expanded
                .insert(mc_manager::core::import::ImportCategory::Mods);
            w.import = Some(view);
            s.wizard = Some(w);
        });
        // The Christmas theme (forced to a date inside the season).
        let festive = |s: &mut AppState| {
            s.wizard = None;
            s.mod_browser = None;
            s.toasts.clear();
            s.holiday_today = || (12, 24);
            s.refresh_holiday_theme();
        };
        shoot(&mut s, "20_xmas_installations", &|s| {
            festive(s);
            s.active_tab = Tab::Installations;
        });
        shoot(&mut s, "21_xmas_library", &|s| {
            festive(s);
            s.active_tab = Tab::Library;
        });
        shoot(&mut s, "22_xmas_chat", &|s| {
            festive(s);
            s.active_tab = Tab::Chat;
        });
        shoot(&mut s, "23_xmas_settings", &|s| {
            festive(s);
            s.active_tab = Tab::Settings;
        });
        shoot(&mut s, "24_xmas_server", &|s| {
            festive(s);
            s.active_tab = Tab::Server;
        });
        shoot(&mut s, "25_xmas_wizard", &|s| {
            festive(s);
            s.active_tab = Tab::Installations;
            s.wizard = Some(crate::ui::wizard::WizardState::new());
        });
        shoot(&mut empty, "26_xmas_empty", &|s| {
            festive(s);
        });
        drop(rt);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
