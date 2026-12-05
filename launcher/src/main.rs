#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod mc;

use eframe::egui;
use mc::{LaunchOptions, Progress, VersionEntry};
use serde::{Deserialize, Serialize};
use std::{
    path::PathBuf,
    sync::{atomic::Ordering, Arc, Mutex},
    time::Duration,
};

#[derive(Serialize, Deserialize, Clone)]
struct Settings {
    username: String,
    version: String,
    ram_mb: u32,
    java: String,
    show_snapshots: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            username: "Player".into(),
            version: String::new(),
            ram_mb: 4096,
            java: "auto".into(),
            show_snapshots: false,
        }
    }
}

struct App {
    rt: tokio::runtime::Runtime,
    root: PathBuf,
    settings: Settings,
    versions: Arc<Mutex<Option<Vec<VersionEntry>>>>,
    progress: Arc<Progress>,
    busy: Arc<Mutex<bool>>,
    error: Arc<Mutex<Option<String>>>,
}

fn root_dir() -> PathBuf {
    dirs::data_dir().unwrap_or_else(|| PathBuf::from(".")).join("Zeph").join("minecraft")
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
            settings.java = "auto".into(); // migrate old default
        }

        let versions = Arc::new(Mutex::new(None));
        let error = Arc::new(Mutex::new(None));
        {
            let versions = versions.clone();
            let error = error.clone();
            rt.spawn(async move {
                match mc::fetch_versions().await {
                    Ok(v) => *versions.lock().unwrap() = Some(v),
                    Err(e) => *error.lock().unwrap() = Some(format!("Could not load versions: {e:#}")),
                }
            });
        }

        Self {
            rt,
            root,
            settings,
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
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        ctx.request_repaint_after(Duration::from_millis(100));
        let busy = *self.busy.lock().unwrap();
        let versions = self.versions.lock().unwrap().clone();

        egui::CentralPanel::default().show(ctx, |ui| {
            ui.heading("Zeph");
            ui.add_space(8.0);

            ui.horizontal(|ui| {
                ui.label("Username:");
                ui.add_enabled(!busy, egui::TextEdit::singleline(&mut self.settings.username).desired_width(180.0));
            });

            ui.add_enabled_ui(!busy, |ui| {
                ui.checkbox(&mut self.settings.show_snapshots, "Show snapshots");
            });

            let mut chosen: Option<VersionEntry> = None;
            match &versions {
                None => {
                    ui.label("Loading versions...");
                }
                Some(list) => {
                    let show_all = self.settings.show_snapshots;
                    let filtered: Vec<&VersionEntry> =
                        list.iter().filter(|v| v.kind == "release" || (show_all && v.kind == "snapshot")).collect();
                    if self.settings.version.is_empty() || !filtered.iter().any(|v| v.id == self.settings.version) {
                        if let Some(first) = filtered.first() {
                            self.settings.version = first.id.clone();
                        }
                    }
                    ui.horizontal(|ui| {
                        ui.label("Version:");
                        ui.add_enabled_ui(!busy, |ui| {
                            egui::ComboBox::from_id_salt("version")
                                .selected_text(&self.settings.version)
                                .show_ui(ui, |ui| {
                                    for v in &filtered {
                                        ui.selectable_value(&mut self.settings.version, v.id.clone(), &v.id);
                                    }
                                });
                        });
                    });
                    chosen = filtered.iter().find(|v| v.id == self.settings.version).map(|v| (*v).clone());
                }
            }

            ui.horizontal(|ui| {
                ui.label("RAM (MB):");
                ui.add_enabled(!busy, egui::DragValue::new(&mut self.settings.ram_mb).range(1024..=32768).speed(128));
            });
            ui.horizontal(|ui| {
                ui.label("Java (auto = download):");
                ui.add_enabled(!busy, egui::TextEdit::singleline(&mut self.settings.java).desired_width(260.0));
            });

            ui.add_space(12.0);
            let can_play = !busy && chosen.is_some() && !self.settings.username.trim().is_empty();
            if ui.add_enabled(can_play, egui::Button::new("PLAY").min_size(egui::vec2(120.0, 36.0))).clicked() {
                if let Some(entry) = chosen {
                    self.play(entry);
                }
            }

            let total = self.progress.total.load(Ordering::Relaxed);
            let done = self.progress.done.load(Ordering::Relaxed);
            let status = self.progress.status.lock().unwrap().clone();
            if !status.is_empty() {
                ui.add_space(8.0);
                ui.label(status);
                if busy && total > 0 {
                    ui.add(egui::ProgressBar::new(done as f32 / total as f32).text(format!("{done}/{total}")));
                }
            }

            if let Some(err) = self.error.lock().unwrap().as_ref() {
                ui.add_space(8.0);
                ui.colored_label(egui::Color32::LIGHT_RED, err);
            }
        });
    }

    fn on_exit(&mut self, _gl: Option<&eframe::glow::Context>) {
        self.save_settings();
    }
}

fn main() -> eframe::Result<()> {
    let opts = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_inner_size([420.0, 340.0]),
        ..Default::default()
    };
    eframe::run_native("Zeph", opts, Box::new(|_cc| Ok(Box::new(App::new()))))
}
