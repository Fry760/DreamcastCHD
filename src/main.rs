#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod converter;
mod cue;
mod tools;

use eframe::egui;

fn load_app_icon() -> Option<egui::IconData> {
    let img = image::load_from_memory(include_bytes!("icon.png")).ok()?.into_rgba8();
    let (width, height) = img.dimensions();
    Some(egui::IconData { rgba: img.into_raw(), width, height })
}

fn main() -> eframe::Result<()> {
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("DreamcastCHD")
        .with_inner_size([720.0, 520.0])
        .with_min_inner_size([640.0, 420.0])
        .with_drag_and_drop(true);
    if let Some(icon) = load_app_icon() {
        viewport = viewport.with_icon(std::sync::Arc::new(icon));
    }
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    eframe::run_native(
        "DreamcastCHD",
        options,
        Box::new(|cc| Ok(Box::new(app::DreamcastChdApp::new(cc)))),
    )
}
