#![cfg_attr(all(not(debug_assertions), windows), windows_subsystem = "windows")]

use eframe::egui;
use pdfium_render::prelude::*;
use std::path::PathBuf;

fn bind_pdfium() -> Result<Pdfium, PdfiumError> {
    // Look next to the executable first (the Windows release layout), then
    // PDFIUM_DYNAMIC_LIB_PATH (dev/CI), then the system library path.
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.to_path_buf());
        }
    }
    if let Ok(dir) = std::env::var("PDFIUM_DYNAMIC_LIB_PATH") {
        candidates.push(PathBuf::from(dir));
    }
    for dir in candidates {
        let lib = Pdfium::pdfium_platform_library_name_at_path(&dir);
        if let Ok(bindings) = Pdfium::bind_to_library(lib) {
            return Ok(Pdfium::new(bindings));
        }
    }
    Ok(Pdfium::new(Pdfium::bind_to_system_library()?))
}

struct App {
    pdfium: Result<Pdfium, String>,
    path: Option<PathBuf>,
    page: i32,
    page_count: i32,
    zoom: f32,
    texture: Option<egui::TextureHandle>,
    error: Option<String>,
    dirty: bool,
}

impl App {
    fn new() -> Self {
        Self {
            pdfium: bind_pdfium().map_err(|e| format!("Could not load pdfium: {e}")),
            path: None,
            page: 0,
            page_count: 0,
            zoom: 1.0,
            texture: None,
            error: None,
            dirty: false,
        }
    }

    fn open(&mut self, path: PathBuf) {
        self.path = Some(path);
        self.page = 0;
        self.dirty = true;
    }

    fn render(&mut self, ctx: &egui::Context) {
        self.dirty = false;
        let (Ok(pdfium), Some(path)) = (&self.pdfium, &self.path) else {
            return;
        };
        let result = (|| -> Result<(egui::ColorImage, i32), PdfiumError> {
            let doc = pdfium.load_pdf_from_file(path, None)?;
            let count = doc.pages().len();
            let page = doc.pages().get(self.page.min((count - 1).max(0)))?;
            let width = (800.0 * self.zoom) as i32;
            let img = page
                .render_with_config(&PdfRenderConfig::new().set_target_width(width))?
                .as_image()?
                .to_rgba8();
            let size = [img.width() as usize, img.height() as usize];
            Ok((
                egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw()),
                count,
            ))
        })();
        match result {
            Ok((image, count)) => {
                self.page_count = count;
                self.texture = Some(ctx.load_texture("page", image, Default::default()));
                self.error = None;
            }
            Err(e) => self.error = Some(format!("Could not render PDF: {e}")),
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        egui::TopBottomPanel::top("toolbar").show(ctx, |ui| {
            ui.horizontal(|ui| {
                if ui.button("Open…").clicked() {
                    if let Some(p) = rfd::FileDialog::new()
                        .add_filter("PDF", &["pdf"])
                        .pick_file()
                    {
                        self.open(p);
                    }
                }
                ui.add_enabled_ui(self.page_count > 0, |ui| {
                    if ui.button("◀").clicked() && self.page > 0 {
                        self.page -= 1;
                        self.dirty = true;
                    }
                    ui.label(format!("{} / {}", self.page + 1, self.page_count.max(1)));
                    if ui.button("▶").clicked() && self.page + 1 < self.page_count {
                        self.page += 1;
                        self.dirty = true;
                    }
                    if ui.button("−").clicked() {
                        self.zoom = (self.zoom - 0.25).max(0.25);
                        self.dirty = true;
                    }
                    ui.label(format!("{:.0}%", self.zoom * 100.0));
                    if ui.button("+").clicked() {
                        self.zoom = (self.zoom + 0.25).min(4.0);
                        self.dirty = true;
                    }
                });
            });
        });

        if let Some(file) = ctx.input(|i| i.raw.dropped_files.first().and_then(|f| f.path.clone()))
        {
            self.open(file);
        }
        if self.dirty {
            self.render(ctx);
        }

        egui::CentralPanel::default().show(ctx, |ui| {
            if let Err(e) = &self.pdfium {
                ui.colored_label(egui::Color32::RED, e);
            } else if let Some(e) = &self.error {
                ui.colored_label(egui::Color32::RED, e);
            } else if let Some(tex) = &self.texture {
                egui::ScrollArea::both().show(ui, |ui| {
                    ui.image((tex.id(), tex.size_vec2()));
                });
            } else {
                ui.centered_and_justified(|ui| ui.label("Open or drop a PDF to begin"));
            }
        });
    }
}

fn main() -> eframe::Result {
    eframe::run_native(
        "PDF-Reada",
        eframe::NativeOptions::default(),
        Box::new(|_cc| Ok(Box::new(App::new()))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_a_generated_pdf() {
        let pdfium = bind_pdfium().expect("pdfium library not found");
        let mut doc = pdfium.create_new_pdf().unwrap();
        doc.pages_mut()
            .create_page_at_end(PdfPagePaperSize::a4())
            .unwrap();
        let path = std::env::temp_dir().join("pdf-reada-test.pdf");
        doc.save_to_file(&path).unwrap();

        let loaded = pdfium.load_pdf_from_file(&path, None).unwrap();
        assert_eq!(loaded.pages().len(), 1);
        let img = loaded
            .pages()
            .get(0)
            .unwrap()
            .render_with_config(&PdfRenderConfig::new().set_target_width(400))
            .unwrap()
            .as_image()
            .unwrap();
        assert_eq!(img.width(), 400);
    }
}
