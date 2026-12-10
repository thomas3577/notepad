#![windows_subsystem = "windows"]

mod alt_tap;
mod app;
mod dialogs;
mod doc;
mod editor;
mod encoding;
mod files;
mod instance;
mod session;
mod text;
mod title_bar;
mod update;

use eframe::egui;
use std::path::PathBuf;

/// Remove the current directory from the DLL search path. Opening a .txt from Downloads
/// makes that the working directory, and a planted DLL there must never be loaded.
#[cfg(windows)]
fn harden_dll_search() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn SetDllDirectoryW(path: *const u16) -> i32;
    }
    // SAFETY: passes a valid NUL-terminated (empty) wide string; only affects DLL lookup.
    unsafe {
        SetDllDirectoryW([0u16].as_ptr());
    }
}

fn main() -> eframe::Result {
    #[cfg(windows)]
    harden_dll_search();

    // "Open with" / dragging files onto the .exe passes their paths as arguments; one tab each.
    // Absolute, because a running Notepad may get them (it has another working directory).
    let files: Vec<PathBuf> = std::env::args_os()
        .skip(1)
        .map(|a| std::path::absolute(&a).unwrap_or_else(|_| a.into()))
        .collect();

    let start = instance::start(&files);
    if matches!(start, instance::Start::Forwarded) {
        return Ok(()); // the running Notepad opens them
    }

    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png")).expect("valid icon png");
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default().with_icon(icon),
        // eframe remembers the window position and size here
        persistence_path: session::dir().map(|d| d.join("window.ron")),
        ..Default::default()
    };
    eframe::run_native(
        "Notepad",
        options,
        Box::new(move |cc| {
            // We zoom only the text (like Windows Notepad), not egui's whole UI.
            cc.egui_ctx.options_mut(|o| o.zoom_with_keyboard = false);
            cc.egui_ctx.style_mut_of(egui::Theme::Dark, |s| s.visuals.panel_fill = egui::Color32::from_rgb(0x1E, 0x1E, 0x1E));
            // less rounding (menu items looked like pills)
            cc.egui_ctx.all_styles_mut(|s| {
                for w in [&mut s.visuals.widgets.inactive, &mut s.visuals.widgets.hovered, &mut s.visuals.widgets.active, &mut s.visuals.widgets.open] {
                    w.corner_radius = egui::CornerRadius::same(3);
                }
            });
            title_bar::install(cc, &cc.egui_ctx);
            let incoming = match start {
                instance::Start::Primary(listener) => {
                    let ctx = cc.egui_ctx.clone();
                    Some(instance::serve(listener, move || ctx.request_repaint()))
                }
                _ => None,
            };
            let updater = update::Updater::start(cc.egui_ctx.clone());
            Ok(Box::new(app::Notepad::new(files, session::load(), incoming, Some(updater))))
        }),
    )
}
