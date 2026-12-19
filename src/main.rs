#![cfg_attr(all(not(debug_assertions), windows), windows_subsystem = "windows")]

use eframe::egui::{self, Color32, Key, Modifiers, Pos2, Rect, Vec2};
use pdfium_render::prelude::*;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Gap between pages and around the document, in points (logical pixels).
const MARGIN: f32 = 12.0;
/// 100% zoom means actual size at 96 dpi: one PDF point is 96/72 logical pixels.
const ACTUAL_SIZE: f32 = 96.0 / 72.0;
/// Largest texture edge we are willing to create, in physical pixels.
const MAX_TEXTURE_EDGE: f32 = 8192.0;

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

// ---------------------------------------------------------------------------
// Layout
// ---------------------------------------------------------------------------

struct Layout {
    /// Top edge of each page in content coordinates.
    tops: Vec<f32>,
    total_height: f32,
}

fn layout(sizes: &[(f32, f32)], scale: f32) -> Layout {
    let mut tops = Vec::with_capacity(sizes.len());
    let mut y = MARGIN;
    for &(_, h) in sizes {
        tops.push(y);
        y += h * scale + MARGIN;
    }
    Layout {
        tops,
        total_height: y,
    }
}

/// Index of the page that contains (or is nearest above) content-space `y`.
fn page_at(layout: &Layout, y: f32) -> usize {
    layout
        .tops
        .partition_point(|&top| top <= y + MARGIN / 2.0)
        .saturating_sub(1)
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

/// One search hit. Rects are in PDF points: (left, bottom, right, top),
/// with the origin at the bottom-left of the page.
struct Match {
    page: usize,
    rects: Vec<[f32; 4]>,
}

#[derive(Default)]
struct Search {
    input: String,
    /// The query the current results belong to.
    active: String,
    scanned: usize,
    matches: Vec<Match>,
    current: Option<usize>,
}

impl Search {
    fn clear(&mut self) {
        self.active.clear();
        self.scanned = 0;
        self.matches.clear();
        self.current = None;
    }
}

fn find_matches(doc: &PdfDocument, page_index: usize, query: &str) -> Vec<Match> {
    let mut out = Vec::new();
    let Ok(page) = doc.pages().get(page_index as i32) else {
        return out;
    };
    let Ok(text) = page.text() else { return out };
    let Ok(search) = text.search(query, &PdfSearchOptions::new()) else {
        return out;
    };
    for segments in search.iter(PdfSearchDirection::SearchForward) {
        let rects: Vec<[f32; 4]> = segments
            .iter()
            .map(|s| {
                let b = s.bounds();
                [
                    b.left().value,
                    b.bottom().value,
                    b.right().value,
                    b.top().value,
                ]
            })
            .collect();
        if !rects.is_empty() {
            out.push(Match {
                page: page_index,
                rects,
            });
        }
    }
    out
}

// ---------------------------------------------------------------------------
// App
// ---------------------------------------------------------------------------

struct Doc {
    doc: PdfDocument<'static>,
    /// Page (width, height) in points.
    sizes: Vec<(f32, f32)>,
    max_width: f32,
    max_height: f32,
}

enum Jump {
    Page(usize),
    Match(usize),
    Y(f32),
}

struct App {
    pdfium: Result<&'static Pdfium, String>,
    doc: Option<Doc>,
    /// Logical pixels per PDF point.
    scale: f32,
    last_scale: f32,
    fit_width: bool,
    textures: HashMap<(usize, u32), egui::TextureHandle>,
    jump: Option<Jump>,
    scroll_y: f32,
    viewport_h: f32,
    current_page: usize,
    search: Search,
    focus_search: bool,
    error: Option<String>,
    /// File passed on the command line (e.g. via "Open with"), opened on the first frame.
    startup: Option<PathBuf>,
}

impl App {
    fn new() -> Self {
        // The library must outlive every document, so keep it for the whole run.
        let pdfium = bind_pdfium()
            .map(|p| &*Box::leak(Box::new(p)))
            .map_err(|e| format!("Could not load pdfium: {e}"));
        Self {
            pdfium,
            doc: None,
            scale: ACTUAL_SIZE,
            last_scale: ACTUAL_SIZE,
            fit_width: true,
            textures: HashMap::new(),
            jump: None,
            scroll_y: 0.0,
            viewport_h: 0.0,
            current_page: 0,
            search: Search::default(),
            focus_search: false,
            error: None,
            startup: std::env::args_os().nth(1).map(PathBuf::from),
        }
    }

    fn open(&mut self, ctx: &egui::Context, path: PathBuf) {
        let Ok(pdfium) = self.pdfium else { return };
        let loaded = pdfium.load_pdf_from_file(&path, None).and_then(|doc| {
            let sizes = doc
                .pages()
                .page_sizes()?
                .iter()
                .map(|r| (r.width().value, r.height().value))
                .collect::<Vec<_>>();
            Ok((doc, sizes))
        });
        match loaded {
            Ok((doc, sizes)) if !sizes.is_empty() => {
                let max_width = sizes.iter().map(|s| s.0).fold(1.0, f32::max);
                let max_height = sizes.iter().map(|s| s.1).fold(1.0, f32::max);
                self.doc = Some(Doc {
                    doc,
                    sizes,
                    max_width,
                    max_height,
                });
                self.textures.clear();
                self.search.clear();
                self.jump = Some(Jump::Y(0.0));
                self.current_page = 0;
                self.error = None;
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!("{name} — PDF-Reada")));
            }
            Ok(_) => self.error = Some("This PDF has no pages.".into()),
            Err(e) => self.error = Some(format!("Could not open PDF: {e}")),
        }
    }

    fn pick_file(&mut self, ctx: &egui::Context) {
        if let Some(p) = rfd::FileDialog::new()
            .add_filter("PDF", &["pdf"])
            .pick_file()
        {
            self.open(ctx, p);
        }
    }

    fn zoom_by(&mut self, factor: f32) {
        self.fit_width = false;
        self.scale *= factor;
    }

    fn page_count(&self) -> usize {
        self.doc.as_ref().map_or(0, |d| d.sizes.len())
    }

    fn start_or_step_search(&mut self, backwards: bool) {
        if self.search.input.trim().is_empty() {
            self.search.clear();
            return;
        }
        if self.search.input != self.search.active {
            self.search.clear();
            self.search.active = self.search.input.clone();
            return;
        }
        let n = self.search.matches.len();
        if n == 0 {
            return;
        }
        let cur = self.search.current.unwrap_or(0);
        let next = if backwards {
            (cur + n - 1) % n
        } else {
            (cur + 1) % n
        };
        self.search.current = Some(next);
        self.jump = Some(Jump::Match(next));
    }

    /// Scan a few pages per frame so typing and scrolling stay responsive.
    fn pump_search(&mut self, ctx: &egui::Context) {
        let Some(d) = &self.doc else { return };
        let s = &mut self.search;
        let total = d.sizes.len();
        if s.active.is_empty() || s.scanned >= total {
            return;
        }
        let started = Instant::now();
        while s.scanned < total && started.elapsed() < Duration::from_millis(8) {
            let found = find_matches(&d.doc, s.scanned, &s.active);
            s.matches.extend(found);
            s.scanned += 1;
            if s.current.is_none() && !s.matches.is_empty() {
                s.current = Some(0);
                self.jump = Some(Jump::Match(0));
            }
        }
        ctx.request_repaint();
    }

    fn handle_keys(&mut self, ctx: &egui::Context) {
        let (open, find, fit, zoom_in, zoom_out) = ctx.input_mut(|i| {
            (
                i.consume_key(Modifiers::COMMAND, Key::O),
                i.consume_key(Modifiers::COMMAND, Key::F),
                i.consume_key(Modifiers::COMMAND, Key::Num0),
                i.consume_key(Modifiers::COMMAND, Key::Equals)
                    || i.consume_key(Modifiers::COMMAND, Key::Plus),
                i.consume_key(Modifiers::COMMAND, Key::Minus),
            )
        });
        if open {
            self.pick_file(ctx);
        }
        if find {
            self.focus_search = true;
        }
        if fit {
            self.fit_width = true;
        }
        if zoom_in {
            self.zoom_by(1.25);
        }
        if zoom_out {
            self.zoom_by(0.8);
        }
        let zoom = ctx.input(|i| i.zoom_delta());
        if (zoom - 1.0).abs() > f32::EPSILON {
            self.zoom_by(zoom);
        }
        if !ctx.wants_keyboard_input() {
            let vh = self.viewport_h;
            let y = self.scroll_y;
            let (pgdn, pgup, home, end) = ctx.input(|i| {
                (
                    i.key_pressed(Key::PageDown) || i.key_pressed(Key::Space),
                    i.key_pressed(Key::PageUp),
                    i.key_pressed(Key::Home),
                    i.key_pressed(Key::End),
                )
            });
            if pgdn {
                self.jump = Some(Jump::Y(y + vh * 0.9));
            } else if pgup {
                self.jump = Some(Jump::Y((y - vh * 0.9).max(0.0)));
            } else if home {
                self.jump = Some(Jump::Y(0.0));
            } else if end {
                self.jump = Some(Jump::Y(f32::MAX / 4.0));
            }
        }
    }

    fn toolbar(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if ui.button("Open…").on_hover_text("Ctrl+O").clicked() {
                self.pick_file(ctx);
            }
            let n = self.page_count();
            ui.add_enabled_ui(n > 0, |ui| {
                ui.separator();
                if ui.button("◀").on_hover_text("Previous page").clicked() {
                    self.jump = Some(Jump::Page(self.current_page.saturating_sub(1)));
                }
                ui.label(format!("{} / {}", self.current_page + 1, n.max(1)));
                if ui.button("▶").on_hover_text("Next page").clicked() {
                    self.jump = Some(Jump::Page((self.current_page + 1).min(n.saturating_sub(1))));
                }
                ui.separator();
                if ui.button("−").on_hover_text("Zoom out (Ctrl+−)").clicked() {
                    self.zoom_by(0.8);
                }
                ui.label(format!("{:.0}%", self.scale / ACTUAL_SIZE * 100.0));
                if ui.button("+").on_hover_text("Zoom in (Ctrl++)").clicked() {
                    self.zoom_by(1.25);
                }
                if ui
                    .selectable_label(self.fit_width, "Fit width")
                    .on_hover_text("Ctrl+0")
                    .clicked()
                {
                    self.fit_width = true;
                }
            });
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.add_enabled_ui(n > 0, |ui| {
                    let has_hits = !self.search.matches.is_empty();
                    if ui.add_enabled(has_hits, egui::Button::new("▶")).clicked() {
                        self.start_or_step_search(false);
                    }
                    if ui.add_enabled(has_hits, egui::Button::new("◀")).clicked() {
                        self.start_or_step_search(true);
                    }
                    let scanning = !self.search.active.is_empty() && self.search.scanned < n;
                    let status = match (self.search.active.is_empty(), self.search.current) {
                        (true, _) => String::new(),
                        (false, Some(c)) => format!(
                            "{} / {}{}",
                            c + 1,
                            self.search.matches.len(),
                            if scanning { "…" } else { "" }
                        ),
                        (false, None) if scanning => "searching…".into(),
                        (false, None) => "no matches".into(),
                    };
                    ui.label(status);
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut self.search.input)
                            .hint_text("Search (Ctrl+F)")
                            .desired_width(200.0),
                    );
                    if self.focus_search {
                        r.request_focus();
                        self.focus_search = false;
                    }
                    if r.lost_focus() {
                        let (enter, shift, esc) = ctx.input(|i| {
                            (
                                i.key_pressed(Key::Enter),
                                i.modifiers.shift,
                                i.key_pressed(Key::Escape),
                            )
                        });
                        if enter {
                            self.start_or_step_search(shift);
                            r.request_focus();
                        } else if esc {
                            self.search.input.clear();
                            self.search.clear();
                        }
                    }
                });
            });
        });
    }

    fn render_page(
        doc: &PdfDocument,
        index: usize,
        width_px: u32,
    ) -> Result<egui::ColorImage, PdfiumError> {
        let page = doc.pages().get(index as i32)?;
        let img = page
            .render_with_config(&PdfRenderConfig::new().set_target_width(width_px as i32))?
            .as_image()?
            .to_rgba8();
        let size = [img.width() as usize, img.height() as usize];
        Ok(egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw()))
    }

    fn document_view(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        if let Err(e) = &self.pdfium {
            ui.colored_label(Color32::LIGHT_RED, e);
            return;
        }
        if let Some(e) = &self.error {
            ui.colored_label(Color32::LIGHT_RED, e);
        }
        let Some(d) = &self.doc else {
            ui.centered_and_justified(|ui| {
                ui.label("Open or drop a PDF to begin");
            });
            return;
        };

        let ppp = ctx.pixels_per_point();
        let avail_w = ui.available_width();

        // Work out the scale: fit to the window width, or the user's zoom.
        if self.fit_width {
            self.scale = (avail_w - 24.0 - 2.0 * MARGIN) / d.max_width;
        }
        let max_scale = MAX_TEXTURE_EDGE / ppp / d.max_width.max(d.max_height);
        self.scale = self.scale.clamp(0.1, max_scale.max(0.1));

        // Keep the same place in the document when the scale changes.
        if (self.scale - self.last_scale).abs() > 1e-4 && self.jump.is_none() {
            self.jump = Some(Jump::Y(self.scroll_y * self.scale / self.last_scale));
        }
        if (self.scale - self.last_scale).abs() > 1e-4 {
            // The toolbar was drawn with the old value; redraw so the % label catches up.
            ctx.request_repaint();
        }
        self.last_scale = self.scale;
        let scale = self.scale;

        let lay = layout(&d.sizes, scale);
        let mut area = egui::ScrollArea::both().auto_shrink([false, false]);
        if let Some(jump) = self.jump.take() {
            let y = match jump {
                Jump::Y(y) => y,
                Jump::Page(p) => lay.tops[p.min(lay.tops.len() - 1)] - MARGIN,
                Jump::Match(m) => self
                    .search
                    .matches
                    .get(m)
                    .map(|hit| {
                        let page_h = d.sizes[hit.page].1;
                        let top = hit.rects.iter().map(|r| r[3]).fold(0.0, f32::max);
                        lay.tops[hit.page] + (page_h - top) * scale - self.viewport_h / 3.0
                    })
                    .unwrap_or(self.scroll_y),
            };
            area = area.vertical_scroll_offset(y.max(0.0));
        }

        let mut rendered_this_frame = 0;
        let mut missing = false;
        let mut visible = (usize::MAX, 0usize);
        let current_hit = self.search.current;
        let matches = &self.search.matches;
        let textures = &mut self.textures;

        let out = area.show_viewport(ui, |ui, viewport| {
            let content_w = (d.max_width * scale + 2.0 * MARGIN).max(viewport.width());
            let (content, _) = ui
                .allocate_exact_size(Vec2::new(content_w, lay.total_height), egui::Sense::hover());
            let painter = ui.painter();

            // Render the visible pages plus roughly half a screen either side.
            let lo = viewport.min.y - viewport.height() * 0.5;
            let hi = viewport.max.y + viewport.height() * 0.5;
            for (i, &(pw, ph)) in d.sizes.iter().enumerate() {
                let (w, h) = (pw * scale, ph * scale);
                let top = lay.tops[i];
                if top + h < lo {
                    continue;
                }
                if top > hi {
                    break;
                }
                let on_screen = top + h >= viewport.min.y && top <= viewport.max.y;
                if on_screen {
                    visible.0 = visible.0.min(i);
                    visible.1 = visible.1.max(i);
                }
                let x = (content_w - w) / 2.0;
                let page_rect =
                    Rect::from_min_size(content.min + Vec2::new(x, top), Vec2::new(w, h));

                painter.rect_filled(
                    page_rect.translate(Vec2::new(2.0, 2.0)),
                    0.0,
                    Color32::from_black_alpha(70),
                );
                painter.rect_filled(page_rect, 0.0, Color32::WHITE);

                let width_px = (w * ppp).round().max(1.0) as u32;
                let key = (i, width_px);
                if !textures.contains_key(&key) && rendered_this_frame < 2 {
                    if let Ok(img) = Self::render_page(&d.doc, i, width_px) {
                        textures.insert(
                            key,
                            ctx.load_texture(
                                format!("page-{i}-{width_px}"),
                                img,
                                Default::default(),
                            ),
                        );
                        rendered_this_frame += 1;
                    }
                }
                match textures.get(&key) {
                    Some(tex) => {
                        painter.image(
                            tex.id(),
                            page_rect,
                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    }
                    None => missing = true,
                }

                // Search highlights for this page.
                let first = matches.partition_point(|m| m.page < i);
                for (offset, hit) in matches[first..]
                    .iter()
                    .take_while(|m| m.page == i)
                    .enumerate()
                {
                    let is_current = current_hit == Some(first + offset);
                    let color = if is_current {
                        Color32::from_rgba_unmultiplied(255, 140, 0, 150)
                    } else {
                        Color32::from_rgba_unmultiplied(255, 230, 0, 110)
                    };
                    for r in &hit.rects {
                        let min = page_rect.min + Vec2::new(r[0] * scale, (ph - r[3]) * scale);
                        let max = page_rect.min + Vec2::new(r[2] * scale, (ph - r[1]) * scale);
                        painter.rect_filled(Rect::from_min_max(min, max), 1.0, color);
                    }
                }
            }
        });

        self.scroll_y = out.state.offset.y;
        self.viewport_h = out.inner_rect.height();
        self.current_page = page_at(&lay, self.scroll_y + self.viewport_h / 2.0);

        if missing {
            ctx.request_repaint();
        }
        // Drop textures that are far from view or at an outdated zoom level.
        if self.textures.len() > 12 && visible.0 != usize::MAX {
            let (a, b) = (visible.0.saturating_sub(4), visible.1 + 4);
            self.textures.retain(|&(page, width), _| {
                page >= a
                    && page <= b
                    && d.sizes
                        .get(page)
                        .is_some_and(|s| width == (s.0 * scale * ppp).round().max(1.0) as u32)
            });
        }
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        if let Some(path) = self.startup.take() {
            self.open(ctx, path);
        }
        if let Some(file) = ctx.input(|i| i.raw.dropped_files.first().and_then(|f| f.path.clone()))
        {
            self.open(ctx, file);
        }
        self.handle_keys(ctx);
        self.pump_search(ctx);

        egui::TopBottomPanel::top("toolbar").show(ctx, |ui| self.toolbar(ctx, ui));
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(Color32::from_gray(64)))
            .show(ctx, |ui| self.document_view(ctx, ui));
    }
}

fn main() -> eframe::Result {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1100.0, 900.0])
            .with_min_inner_size([480.0, 320.0]),
        ..Default::default()
    };
    eframe::run_native(
        "PDF-Reada",
        options,
        Box::new(|_cc| Ok(Box::new(App::new()))),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_pdf(pages: &[&str]) -> (&'static Pdfium, PathBuf) {
        let pdfium: &'static Pdfium = Box::leak(Box::new(bind_pdfium().expect("pdfium not found")));
        let mut doc = pdfium.create_new_pdf().unwrap();
        let font = doc.fonts_mut().helvetica();
        for (n, text) in pages.iter().enumerate() {
            let mut page = doc
                .pages_mut()
                .create_page_at_end(PdfPagePaperSize::a4())
                .unwrap();
            page.objects_mut()
                .create_text_object(
                    PdfPoints::new(72.0),
                    PdfPoints::new(700.0),
                    *text,
                    font,
                    PdfPoints::new(18.0),
                )
                .unwrap();
            let _ = n;
        }
        let path = std::env::temp_dir().join(format!("pdf-reada-test-{}.pdf", pages.len()));
        doc.save_to_file(&path).unwrap();
        (pdfium, path)
    }

    #[test]
    fn renders_a_generated_pdf() {
        let (pdfium, path) = make_pdf(&["Hello"]);
        let loaded = pdfium.load_pdf_from_file(&path, None).unwrap();
        assert_eq!(loaded.pages().len(), 1);
        let img = App::render_page(&loaded, 0, 400).unwrap();
        assert_eq!(img.size[0], 400);
    }

    #[test]
    fn finds_text_case_insensitively_and_reports_geometry() {
        let (pdfium, path) = make_pdf(&["Alpha beta", "gamma BETA delta"]);
        let doc = pdfium.load_pdf_from_file(&path, None).unwrap();
        let mut hits = find_matches(&doc, 0, "beta");
        hits.extend(find_matches(&doc, 1, "beta"));
        assert_eq!(hits.len(), 2);
        assert_eq!((hits[0].page, hits[1].page), (0, 1));
        let r = hits[0].rects[0];
        // Near the 72pt left margin, around y = 700 on an A4 page.
        assert!(r[0] > 72.0 && r[2] > r[0] && r[3] > r[1], "{r:?}");
        assert!(r[1] > 650.0 && r[3] < 760.0, "{r:?}");
        assert!(find_matches(&doc, 0, "zzz").is_empty());
    }

    #[test]
    fn layout_places_pages_in_order_and_finds_current_page() {
        let sizes = vec![(600.0, 800.0); 3];
        let l = layout(&sizes, 1.0);
        assert_eq!(l.tops, vec![12.0, 824.0, 1636.0]);
        assert_eq!(l.total_height, 2448.0);
        assert_eq!(page_at(&l, 0.0), 0);
        assert_eq!(page_at(&l, 900.0), 1);
        assert_eq!(page_at(&l, 99999.0), 2);
    }
}
