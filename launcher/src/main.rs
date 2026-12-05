#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod auth;
mod mc;

use eframe::egui::{self, vec2, Color32, RichText};
use mc::{LaunchOptions, Progress, VersionEntry};
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    sync::{atomic::Ordering, Arc, Mutex},
    time::Duration,
};

const BG: Color32 = Color32::from_rgb(13, 14, 19);
const SIDEBAR: Color32 = Color32::from_rgb(19, 20, 27);
const CARD: Color32 = Color32::from_rgb(26, 28, 37);
const FIELD: Color32 = Color32::from_rgb(36, 39, 52);
const GREEN: Color32 = Color32::from_rgb(52, 199, 120);
const MUTED: Color32 = Color32::from_rgb(140, 146, 165);

fn yes() -> bool {
    true
}

#[derive(Serialize, Deserialize, Clone)]
struct Settings {
    username: String,
    version: String,
    ram_mb: u32,
    java: String,
    show_snapshots: bool,
    #[serde(default = "yes")]
    optimize: bool,
    #[serde(default = "yes")]
    perf_defaults: bool,
    #[serde(default)]
    quick_play_server: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            username: "Player".into(),
            version: String::new(),
            ram_mb: 4096,
            java: "auto".into(),
            show_snapshots: false,
            optimize: true,
            perf_defaults: true,
            quick_play_server: String::new(),
        }
    }
}

#[derive(PartialEq, Clone, Copy)]
enum Page {
    Play,
    Notes,
    Settings,
}

struct App {
    rt: tokio::runtime::Runtime,
    root: PathBuf,
    settings: Settings,
    page: Page,
    versions: Arc<Mutex<Option<Vec<VersionEntry>>>>,
    progress: Arc<Progress>,
    busy: Arc<Mutex<bool>>,
    error: Arc<Mutex<Option<String>>>,
    account: Arc<Mutex<Option<auth::Account>>>,
    device: Arc<Mutex<Option<auth::DeviceInfo>>>,
    signing_in: Arc<Mutex<bool>>,
}

fn root_dir() -> PathBuf {
    dirs::data_dir().unwrap_or_else(|| PathBuf::from(".")).join("Zeph").join("minecraft")
}

/// Opens a folder or URL with the system default handler.
fn open_target(target: &str) {
    #[cfg(windows)]
    {
        let _ = std::process::Command::new("explorer").arg(target).spawn();
    }
    #[cfg(not(windows))]
    {
        let _ = std::process::Command::new("xdg-open").arg(target).spawn();
    }
}

fn style(ctx: &egui::Context) {
    let mut v = egui::Visuals::dark();
    v.panel_fill = BG;
    v.window_fill = CARD;
    v.extreme_bg_color = FIELD;
    v.widgets.inactive.weak_bg_fill = FIELD;
    v.widgets.inactive.bg_fill = FIELD;
    v.widgets.hovered.weak_bg_fill = Color32::from_rgb(46, 50, 66);
    v.widgets.active.weak_bg_fill = Color32::from_rgb(56, 61, 80);
    v.selection.bg_fill = Color32::from_rgb(34, 120, 78);
    ctx.set_visuals(v);

    let mut st = (*ctx.style()).clone();
    st.spacing.item_spacing = vec2(10.0, 10.0);
    st.spacing.button_padding = vec2(14.0, 7.0);
    ctx.set_style(st);
}

impl App {
    fn new() -> Self {
        let rt = tokio::runtime::Runtime::new().expect("tokio runtime");
        let root = root_dir();
        let mut settings: Settings = std::fs::read_to_string(root.join("launcher_settings.json"))
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default();
        if matches!(settings.java.trim(), "" | "java" | "javaw") {
            settings.java = "auto".into();
        }

        // Show the cached version list instantly; refresh it in the background.
        let cache = root.join("versions_cache.json");
        let cached: Option<Vec<VersionEntry>> = std::fs::read_to_string(&cache)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok());
        let versions = Arc::new(Mutex::new(cached));
        let error = Arc::new(Mutex::new(None));
        {
            let versions = versions.clone();
            let error = error.clone();
            rt.spawn(async move {
                match mc::fetch_versions().await {
                    Ok(v) => {
                        if let Ok(text) = serde_json::to_string(&v) {
                            if let Some(dir) = cache.parent() {
                                let _ = std::fs::create_dir_all(dir);
                            }
                            let _ = std::fs::write(&cache, text);
                        }
                        *versions.lock().unwrap() = Some(v);
                    }
                    Err(e) => {
                        if versions.lock().unwrap().is_none() {
                            *error.lock().unwrap() = Some(format!("Could not load versions: {e:#}"));
                        }
                    }
                }
            });
        }

        let account = Arc::new(Mutex::new(auth::load(&root)));

        Self {
            account,
            device: Arc::new(Mutex::new(None)),
            signing_in: Arc::new(Mutex::new(false)),
            rt,
            root,
            settings,
            page: Page::Play,
            versions,
            progress: Arc::new(Progress::default()),
            busy: Arc::new(Mutex::new(false)),
            error,
        }
    }

    fn save_settings(&self) {
        let _ = std::fs::create_dir_all(&self.root);
        if let Ok(s) = serde_json::to_string_pretty(&self.settings) {
            let _ = std::fs::write(self.root.join("launcher_settings.json"), s);
        }
    }

    fn visible_versions(&self) -> Vec<VersionEntry> {
        let show_snapshots = self.settings.show_snapshots;
        self.versions
            .lock()
            .unwrap()
            .as_ref()
            .map(|l| {
                l.iter()
                    .filter(|v| v.kind == "release" || (show_snapshots && v.kind == "snapshot"))
                    .cloned()
                    .collect()
            })
            .unwrap_or_default()
    }

    fn play(&mut self, entry: VersionEntry) {
        self.save_settings();
        *self.busy.lock().unwrap() = true;
        *self.error.lock().unwrap() = None;
        let opts = LaunchOptions {
            root: self.root.clone(),
            entry,
            username: self.settings.username.trim().to_string(),
            java: self.settings.java.clone(),
            ram_mb: self.settings.ram_mb,
            optimize: self.settings.optimize,
            perf_defaults: self.settings.perf_defaults,
            account: auth::load(&self.root),
            quick_play_server: self.settings.quick_play_server.clone(),
        };
        let progress = self.progress.clone();
        let busy = self.busy.clone();
        let error = self.error.clone();
        self.rt.spawn(async move {
            if let Err(e) = mc::install_and_launch(opts, progress).await {
                *error.lock().unwrap() = Some(format!("{e:#}"));
            }
            *busy.lock().unwrap() = false;
        });
    }

    fn start_sign_in(&mut self) {
        *self.signing_in.lock().unwrap() = true;
        *self.device.lock().unwrap() = None;
        *self.error.lock().unwrap() = None;
        let client = mc::http();
        let device = self.device.clone();
        let account = self.account.clone();
        let signing = self.signing_in.clone();
        let error = self.error.clone();
        let root = self.root.clone();
        self.rt.spawn(async move {
            match auth::sign_in(&client, device.clone()).await {
                Ok(acc) => {
                    auth::save(&root, &acc);
                    *account.lock().unwrap() = Some(acc);
                }
                Err(e) => *error.lock().unwrap() = Some(format!("{e:#}")),
            }
            *device.lock().unwrap() = None;
            *signing.lock().unwrap() = false;
        });
    }

    // ------------------------------------------------------------ pages
    fn play_page(&mut self, ui: &mut egui::Ui) {
        let busy = *self.busy.lock().unwrap();
        let list = self.visible_versions();
        if !list.is_empty() && !list.iter().any(|v| v.id == self.settings.version) {
            self.settings.version = list[0].id.clone();
        }
        let chosen = list.iter().find(|v| v.id == self.settings.version).cloned();
        let installed = chosen.as_ref().map_or(false, |c| mc::is_installed(&self.root, &c.id));

        ui.label(RichText::new("Home").size(30.0).strong());
        let sub = match (&chosen, installed) {
            (Some(c), true) => format!("{} · {} · ready to play", c.id, c.kind),
            (Some(c), false) => format!("{} · {} · downloads on first launch", c.id, c.kind),
            (None, _) => "Loading versions...".to_string(),
        };
        ui.label(RichText::new(sub).color(if installed { GREEN } else { MUTED }));
        ui.add_space(8.0);

        egui::Frame::none()
            .fill(CARD)
            .rounding(12.0)
            .inner_margin(egui::Margin::same(18.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.add_enabled_ui(!busy, |ui| {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Version ").color(MUTED));
                        egui::ComboBox::from_id_salt("version")
                            .width(220.0)
                            .selected_text(&self.settings.version)
                            .show_ui(ui, |ui| {
                                for v in &list {
                                    ui.selectable_value(&mut self.settings.version, v.id.clone(), &v.id);
                                }
                            });
                    });
                });
                ui.add_space(6.0);
                let has_account = self.account.lock().unwrap().is_some();
                let can_play = !busy && chosen.is_some() && (has_account || !self.settings.username.trim().is_empty());
                let label = if busy { "WORKING..." } else { "PLAY" };
                let btn = egui::Button::new(RichText::new(label).size(22.0).strong().color(Color32::WHITE))
                    .fill(if can_play { GREEN } else { FIELD })
                    .rounding(10.0)
                    .min_size(vec2(ui.available_width(), 54.0));
                if ui.add_enabled(can_play, btn).clicked() {
                    if let Some(entry) = chosen.clone() {
                        self.play(entry);
                    }
                }
            });

        let total = self.progress.total.load(Ordering::Relaxed);
        let done = self.progress.done.load(Ordering::Relaxed);
        let status = self.progress.status.lock().unwrap().clone();
        if !status.is_empty() {
            ui.label(RichText::new(status).color(MUTED));
            if busy && total > 0 && done < total {
                ui.add(egui::ProgressBar::new(done as f32 / total as f32).text(format!("{done}/{total}")));
            }
        }
        if let Some(err) = self.error.lock().unwrap().as_ref() {
            ui.colored_label(egui::Color32::LIGHT_RED, err);
        }

        ui.add_space(10.0);
        ui.label(RichText::new("Resources").size(18.0).strong());
        ui.horizontal(|ui| {
            ui.label(RichText::new("Game files").color(MUTED));
            ui.label(if installed { "Installed" } else { "Not downloaded yet" });
            if ui.add_enabled(installed && !busy, egui::Button::new("Verify files")).clicked() {
                if let Some(c) = &chosen {
                    // Removing the marker makes the next PLAY re-check every file.
                    let _ = std::fs::remove_file(self.root.join("versions").join(&c.id).join(".installed"));
                }
            }
        });
        let items = [
            ("Minecraft folder", self.root.clone()),
            ("Mods folder", self.root.join("mods")),
            ("Logs", self.root.join("logs")),
        ];
        for (i, (label, path)) in items.iter().enumerate() {
            if ui.link(format!("{}. {}", i + 1, label)).clicked() {
                let _ = std::fs::create_dir_all(path);
                open_target(&path.to_string_lossy());
            }
        }
    }

    fn notes_page(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Patch notes").size(30.0).strong());
        ui.label(RichText::new("Recent Minecraft versions. \"Notes\" opens the wiki page for that version.").color(MUTED));
        ui.add_space(6.0);
        let list = self.visible_versions();
        egui::ScrollArea::vertical().show(ui, |ui| {
            for v in list.iter().take(60) {
                egui::Frame::none()
                    .fill(CARD)
                    .rounding(8.0)
                    .inner_margin(egui::Margin::symmetric(14.0, 10.0))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        ui.horizontal(|ui| {
                            ui.label(RichText::new(&v.id).strong().size(16.0));
                            ui.label(RichText::new(v.release_time.get(..10).unwrap_or("")).color(MUTED));
                            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                                if ui.button("Notes").clicked() {
                                    open_target(&format!("https://minecraft.wiki/w/Java_Edition_{}", v.id));
                                }
                            });
                        });
                    });
            }
        });
    }

    fn settings_page(&mut self, ui: &mut egui::Ui) {
        ui.label(RichText::new("Settings").size(30.0).strong());
        ui.add_space(6.0);
        let mut changed = false;
        egui::Frame::none()
            .fill(CARD)
            .rounding(12.0)
            .inner_margin(egui::Margin::same(18.0))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                ui.label(RichText::new("Account").size(18.0).strong());
                let acct = self.account.lock().unwrap().clone();
                let signing = *self.signing_in.lock().unwrap();
                let device = self.device.lock().unwrap().as_ref().map(|d| (d.user_code.clone(), d.url.clone()));
                if let Some(a) = &acct {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(format!("Signed in as {}", a.name)).color(GREEN));
                        if ui.button("Sign out").clicked() {
                            auth::clear(&self.root);
                            *self.account.lock().unwrap() = None;
                        }
                    });
                } else {
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Offline name").color(MUTED));
                        changed |= ui
                            .add(egui::TextEdit::singleline(&mut self.settings.username).desired_width(220.0))
                            .changed();
                    });
                    if signing {
                        if let Some((code, url)) = &device {
                            ui.label(format!("Open {url} and enter this code:"));
                            ui.horizontal(|ui| {
                                ui.label(RichText::new(code).size(22.0).strong().color(GREEN));
                                if ui.button("Copy code").clicked() {
                                    ui.ctx().copy_text(code.clone());
                                }
                                if ui.button("Open page").clicked() {
                                    open_target(url);
                                }
                            });
                        } else {
                            ui.label("Contacting Microsoft...");
                        }
                    } else if ui.button("Sign in with Microsoft").clicked() {
                        self.start_sign_in();
                    }
                }
                if let Some(err) = self.error.lock().unwrap().as_ref() {
                    ui.colored_label(egui::Color32::LIGHT_RED, err);
                }
                ui.add_space(6.0);
                ui.add_space(6.0);
                ui.label(RichText::new("Game").size(18.0).strong());
                changed |= ui
                    .add(egui::Slider::new(&mut self.settings.ram_mb, 1024..=16384).step_by(256.0).text("RAM (MB)"))
                    .changed();
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Java").color(MUTED));
                    changed |= ui
                        .add(egui::TextEdit::singleline(&mut self.settings.java).desired_width(260.0))
                        .changed();
                    ui.label(RichText::new("(auto = Mojang's Java, downloaded for you)").color(MUTED));
                });
                ui.horizontal(|ui| {
                    ui.label(RichText::new("Quick join server").color(MUTED));
                    changed |= ui
                        .add(
                            egui::TextEdit::singleline(&mut self.settings.quick_play_server)
                                .hint_text("optional, e.g. play.example.com (1.20+)")
                                .desired_width(280.0),
                        )
                        .changed();
                });
                changed |= ui
                    .checkbox(&mut self.settings.optimize, "Performance JVM flags (smoother frame times, fewer stutters)")
                    .changed();
                changed |= ui
                    .checkbox(&mut self.settings.perf_defaults, "Fast graphics defaults on first launch (VSync off, uncapped FPS)")
                    .changed();
                changed |= ui.checkbox(&mut self.settings.show_snapshots, "Show snapshots in the version list").changed();
            });
        if changed {
            self.save_settings();
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        let busy = *self.busy.lock().unwrap();
        if busy || *self.signing_in.lock().unwrap() || self.versions.lock().unwrap().is_none() {
            ctx.request_repaint_after(Duration::from_millis(100));
        }

        egui::SidePanel::left("nav")
            .exact_width(190.0)
            .resizable(false)
            .frame(egui::Frame::none().fill(SIDEBAR).inner_margin(egui::Margin::same(16.0)))
            .show(ctx, |ui| {
                ui.label(RichText::new("ZEPH").size(28.0).strong().color(GREEN));
                ui.label(RichText::new("Minecraft launcher").size(12.0).color(MUTED));
                ui.add_space(18.0);
                for (page, label) in [(Page::Play, "Home"), (Page::Notes, "Patch notes"), (Page::Settings, "Settings")] {
                    let sel = self.page == page;
                    let btn = egui::Button::new(
                        RichText::new(label).size(16.0).color(if sel { Color32::WHITE } else { MUTED }),
                    )
                    .fill(if sel { CARD } else { Color32::TRANSPARENT })
                    .rounding(8.0)
                    .min_size(vec2(ui.available_width(), 38.0));
                    if ui.add(btn).clicked() {
                        self.page = page;
                    }
                }
                ui.with_layout(egui::Layout::bottom_up(egui::Align::LEFT), |ui| {
                    ui.label(RichText::new(format!("v{}", env!("CARGO_PKG_VERSION"))).size(11.0).color(MUTED));
                });
            });

        egui::TopBottomPanel::top("top")
            .frame(egui::Frame::none().fill(BG).inner_margin(egui::Margin::symmetric(24.0, 12.0)))
            .show(ctx, |ui| {
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let signed = self.account.lock().unwrap().clone();
                    let name = signed.as_ref().map(|a| a.name.clone()).unwrap_or_else(|| self.settings.username.clone());
                    ui.menu_button(RichText::new(format!("  {name}  ")).strong(), |ui| {
                        if signed.is_some() {
                            ui.label("Signed in with Microsoft");
                        } else {
                            ui.label("Offline name");
                            ui.add(egui::TextEdit::singleline(&mut self.settings.username).desired_width(160.0));
                        }
                    });
                });
            });

        egui::CentralPanel::default()
            .frame(egui::Frame::none().fill(BG).inner_margin(egui::Margin::same(24.0)))
            .show(ctx, |ui| match self.page {
                Page::Play => self.play_page(ui),
                Page::Notes => self.notes_page(ui),
                Page::Settings => self.settings_page(ui),
            });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_settings();
    }
}

fn main() -> eframe::Result<()> {
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([860.0, 540.0])
            .with_min_inner_size([720.0, 460.0]),
        ..Default::default()
    };
    eframe::run_native(
        "Zeph",
        opts,
        Box::new(|cc| {
            style(&cc.egui_ctx);
            Ok(Box::new(App::new()))
        }),
    )
}
