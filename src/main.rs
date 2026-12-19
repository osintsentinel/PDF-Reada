#![cfg_attr(all(not(debug_assertions), windows), windows_subsystem = "windows")]

mod pdf;
mod print;

use eframe::egui::{
    self, Color32, CursorIcon, Key, Modifiers, PointerButton, Pos2, Rect, Sense, Stroke, Vec2,
};
use pdf::{Affine, CharPos, Match};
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

fn cached_affine(
    cache: &mut HashMap<(usize, u8), Affine>,
    doc: &PdfDocument,
    page: usize,
    rotation: u8,
) -> Option<Affine> {
    if let Some(a) = cache.get(&(page, rotation)) {
        return Some(*a);
    }
    let a = pdf::page_affine(doc, page, rotation)?;
    cache.insert((page, rotation), a);
    Some(a)
}

// ---------------------------------------------------------------------------
// State
// ---------------------------------------------------------------------------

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

#[derive(Clone, Copy)]
struct Selection {
    anchor: CharPos,
    head: CharPos,
}

impl Selection {
    fn ordered(&self) -> (CharPos, CharPos) {
        if self.anchor <= self.head {
            (self.anchor, self.head)
        } else {
            (self.head, self.anchor)
        }
    }

    /// The inclusive character range selected on `page`, if any.
    fn range_on(&self, page: usize) -> Option<(usize, usize)> {
        let (s, e) = self.ordered();
        if page < s.0 || page > e.0 {
            return None;
        }
        Some((
            if page == s.0 { s.1 } else { 0 },
            if page == e.0 { e.1 } else { usize::MAX },
        ))
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Tool {
    /// Dragging scrolls the document.
    Scroll,
    /// Dragging selects text.
    Select,
}

struct Doc {
    doc: PdfDocument<'static>,
    /// File name, shown in the title bar and given to the print spooler.
    name: String,
    /// Page (width, height) in points, as pdfium reports them (before our view rotation).
    sizes: Vec<(f32, f32)>,
}

struct PasswordPrompt {
    path: PathBuf,
    input: String,
    wrong: bool,
    focus: bool,
}

/// Things the right-click menu can ask for.
enum MenuAction {
    SetTool(Tool),
    Rotate(i8),
    Copy,
    SelectAll,
    Zoom(f32),
    FitWidth,
    Find,
    Print,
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
    /// View rotation in quarter turns clockwise.
    rotation: u8,
    tool: Tool,
    textures: HashMap<(usize, u32, u8), egui::TextureHandle>,
    affines: HashMap<(usize, u8), Affine>,
    jump: Option<Jump>,
    scroll_y: f32,
    viewport_h: f32,
    current_page: usize,
    search: Search,
    focus_search: bool,
    selection: Option<Selection>,
    /// Highlight rectangles per page for the current selection (PDF points).
    selection_rects: HashMap<usize, Vec<[f32; 4]>>,
    password: Option<PasswordPrompt>,
    error: Option<String>,
    /// File passed on the command line (e.g. via "Open with"), opened on the first frame.
    startup: Option<PathBuf>,
    print_job: Option<print::Job>,
    want_print: bool,
}

impl App {
    fn new() -> Self {
        // The library must outlive every document, so keep it for the whole run.
        let pdfium = pdf::bind_pdfium()
            .map(|p| &*Box::leak(Box::new(p)))
            .map_err(|e| format!("Could not load pdfium: {e}"));
        Self {
            pdfium,
            doc: None,
            scale: ACTUAL_SIZE,
            last_scale: ACTUAL_SIZE,
            fit_width: true,
            rotation: 0,
            tool: Tool::Scroll,
            textures: HashMap::new(),
            affines: HashMap::new(),
            jump: None,
            scroll_y: 0.0,
            viewport_h: 0.0,
            current_page: 0,
            search: Search::default(),
            focus_search: false,
            selection: None,
            selection_rects: HashMap::new(),
            password: None,
            error: None,
            startup: std::env::args_os().nth(1).map(PathBuf::from),
            print_job: None,
            want_print: false,
        }
    }

    fn open(&mut self, ctx: &egui::Context, path: PathBuf, password: Option<&str>) {
        let Ok(pdfium) = self.pdfium else { return };
        let loaded = pdfium.load_pdf_from_file(&path, password).and_then(|doc| {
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
                let name = path
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default();
                self.print_job = None;
                self.doc = Some(Doc {
                    doc,
                    sizes,
                    name: name.clone(),
                });
                self.textures.clear();
                self.affines.clear();
                self.search.clear();
                self.selection = None;
                self.selection_rects.clear();
                self.rotation = 0;
                self.jump = Some(Jump::Y(0.0));
                self.current_page = 0;
                self.password = None;
                self.error = None;
                ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!("{name} — PDF-Reada")));
            }
            Ok(_) => self.error = Some("This PDF has no pages.".into()),
            Err(e) if pdf::is_password_error(&e) => {
                self.password = Some(PasswordPrompt {
                    path,
                    input: String::new(),
                    wrong: password.is_some(),
                    focus: true,
                });
            }
            Err(e) => self.error = Some(format!("Could not open PDF: {e}")),
        }
    }

    fn pick_file(&mut self, ctx: &egui::Context) {
        if let Some(p) = rfd::FileDialog::new()
            .add_filter("PDF", &["pdf"])
            .pick_file()
        {
            self.open(ctx, p, None);
        }
    }

    fn zoom_by(&mut self, factor: f32) {
        self.fit_width = false;
        self.scale *= factor;
    }

    fn rotate(&mut self, quarter_turns: i8) {
        if self.doc.is_none() {
            return;
        }
        self.rotation = (self.rotation as i8 + quarter_turns).rem_euclid(4) as u8;
        // Stay on the same page after the layout changes.
        self.jump = Some(Jump::Page(self.current_page));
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
            let found = pdf::find_matches(&d.doc, s.scanned, &s.active);
            s.matches.extend(found);
            s.scanned += 1;
            if s.current.is_none() && !s.matches.is_empty() {
                s.current = Some(0);
                self.jump = Some(Jump::Match(0));
            }
        }
        ctx.request_repaint();
    }

    fn selected_text(&self) -> Option<String> {
        let (d, sel) = (self.doc.as_ref()?, self.selection?);
        let (start, end) = sel.ordered();
        let text = pdf::selection_text(&d.doc, start, end);
        (!text.is_empty()).then_some(text)
    }

    fn copy_selection(&self, ctx: &egui::Context) {
        if let Some(text) = self.selected_text() {
            ctx.copy_text(text);
        }
    }

    fn apply(&mut self, ctx: &egui::Context, action: MenuAction) {
        match action {
            MenuAction::SetTool(t) => self.tool = t,
            MenuAction::Rotate(n) => self.rotate(n),
            MenuAction::Copy => self.copy_selection(ctx),
            MenuAction::SelectAll => self.select_all(),
            MenuAction::Zoom(f) => self.zoom_by(f),
            MenuAction::FitWidth => self.fit_width = true,
            MenuAction::Find => self.focus_search = true,
            MenuAction::Print => self.want_print = true,
        }
    }

    fn begin_print(&mut self, frame: &eframe::Frame) {
        let Some(d) = &self.doc else { return };
        self.error = None;
        if !pdf::may_print(&d.doc) {
            self.error = Some("This document's security settings do not allow printing.".into());
            return;
        }
        match print::start(owner_window(frame), &d.name, d.sizes.len(), self.rotation) {
            Ok(job) => self.print_job = job,
            Err(e) => self.error = Some(e),
        }
    }

    /// Sends one page per frame, so the window stays responsive while printing.
    fn print_step(&mut self, ctx: &egui::Context) {
        let (Some(job), Some(d)) = (self.print_job.as_mut(), self.doc.as_ref()) else {
            return;
        };
        match job.step(&d.doc, &d.sizes) {
            Ok(false) => ctx.request_repaint(),
            Ok(true) => self.print_job = None,
            Err(e) => {
                self.error = Some(e);
                self.print_job = None;
            }
        }
    }

    fn print_progress(&mut self, ctx: &egui::Context) {
        let Some(job) = &self.print_job else { return };
        let (done, total) = job.progress();
        let mut cancel = false;
        egui::Window::new("Printing")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.label(format!(
                    "Printing page {} of {total}…",
                    (done + 1).min(total)
                ));
                ui.add(
                    egui::ProgressBar::new(done as f32 / total.max(1) as f32).desired_width(240.0),
                );
                cancel = ui.button("Cancel").clicked();
            });
        if cancel {
            self.print_job = None; // dropping the job aborts it
        }
    }

    fn select_all(&mut self) {
        let Some(d) = &self.doc else { return };
        let last_page = d.sizes.len() - 1;
        let last_char = pdf::char_count(&d.doc, last_page).saturating_sub(1);
        self.selection = Some(Selection {
            anchor: (0, 0),
            head: (last_page, last_char),
        });
        self.selection_rects.clear();
    }

    fn handle_keys(&mut self, ctx: &egui::Context) {
        let (open, print, find, fit, zoom_in, zoom_out, rot_left, rot_right) = ctx.input_mut(|i| {
            (
                i.consume_key(Modifiers::COMMAND, Key::O),
                i.consume_key(Modifiers::COMMAND, Key::P),
                i.consume_key(Modifiers::COMMAND, Key::F),
                i.consume_key(Modifiers::COMMAND, Key::Num0),
                i.consume_key(Modifiers::COMMAND, Key::Equals)
                    || i.consume_key(Modifiers::COMMAND, Key::Plus),
                i.consume_key(Modifiers::COMMAND, Key::Minus),
                i.consume_key(Modifiers::COMMAND, Key::OpenBracket),
                i.consume_key(Modifiers::COMMAND, Key::CloseBracket),
            )
        });
        if open {
            self.pick_file(ctx);
        }
        if print && self.doc.is_some() {
            self.want_print = true;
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
        if rot_left {
            self.rotate(-1);
        }
        if rot_right {
            self.rotate(1);
        }
        let zoom = ctx.input(|i| i.zoom_delta());
        if (zoom - 1.0).abs() > f32::EPSILON {
            self.zoom_by(zoom);
        }
        // Everything below must not steal keys from a text field.
        if ctx.wants_keyboard_input() || self.password.is_some() {
            return;
        }
        let (copy, select_all, esc, pgdn, pgup, home, end) = ctx.input(|i| {
            (
                i.events.iter().any(|e| matches!(e, egui::Event::Copy)),
                i.modifiers.command && i.key_pressed(Key::A),
                i.key_pressed(Key::Escape),
                i.key_pressed(Key::PageDown) || i.key_pressed(Key::Space),
                i.key_pressed(Key::PageUp),
                i.key_pressed(Key::Home),
                i.key_pressed(Key::End),
            )
        });
        if copy {
            self.copy_selection(ctx);
        }
        if select_all {
            self.select_all();
        }
        if esc {
            self.selection = None;
            self.selection_rects.clear();
        }
        let (vh, y) = (self.viewport_h, self.scroll_y);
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

    fn toolbar(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if ui.button("Open…").on_hover_text("Ctrl+O").clicked() {
                self.pick_file(ctx);
            }
            let n = self.page_count();
            let can_print = n > 0 && self.print_job.is_none();
            if ui
                .add_enabled(can_print, egui::Button::new("Print…"))
                .on_hover_text("Ctrl+P")
                .clicked()
            {
                self.want_print = true;
            }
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
                ui.separator();
                if rotate_button(ui, false, "Rotate left (Ctrl+[)").clicked() {
                    self.rotate(-1);
                }
                if rotate_button(ui, true, "Rotate right (Ctrl+])").clicked() {
                    self.rotate(1);
                }
                ui.separator();
                if ui
                    .selectable_label(self.tool == Tool::Scroll, "✋ Scroll")
                    .on_hover_text("Drag to scroll")
                    .clicked()
                {
                    self.tool = Tool::Scroll;
                }
                if ui
                    .selectable_label(self.tool == Tool::Select, "Select text")
                    .on_hover_text("Drag to select text, Ctrl+C to copy, Ctrl+A to select all")
                    .clicked()
                {
                    self.tool = Tool::Select;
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

    fn password_dialog(&mut self, ctx: &egui::Context) {
        let Some(prompt) = &mut self.password else {
            return;
        };
        let (mut submit, mut cancel) = (false, false);
        let name = prompt
            .path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        egui::Window::new("Password required")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.label(format!(
                    "“{name}” is protected. Enter its password to open it."
                ));
                if prompt.wrong {
                    ui.colored_label(Color32::LIGHT_RED, "That password was not correct.");
                }
                let r = ui.add(
                    egui::TextEdit::singleline(&mut prompt.input)
                        .password(true)
                        .hint_text("Password")
                        .desired_width(260.0),
                );
                if prompt.focus {
                    r.request_focus();
                    prompt.focus = false;
                }
                if r.lost_focus() && ctx.input(|i| i.key_pressed(Key::Enter)) {
                    submit = true;
                }
                ui.horizontal(|ui| {
                    if ui.button("Open").clicked() {
                        submit = true;
                    }
                    if ui.button("Cancel").clicked() {
                        cancel = true;
                    }
                });
            });
        if ctx.input(|i| i.key_pressed(Key::Escape)) {
            cancel = true;
        }
        if cancel {
            self.password = None;
        } else if submit {
            if let Some(p) = self.password.take() {
                self.open(ctx, p.path, Some(&p.input));
            }
        }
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
        let rot = self.rotation;
        let avail_w = ui.available_width();

        // Page sizes as displayed (a quarter turn swaps width and height).
        let vsizes: Vec<(f32, f32)> = d
            .sizes
            .iter()
            .map(|&(w, h)| if rot % 2 == 1 { (h, w) } else { (w, h) })
            .collect();
        let max_w = vsizes.iter().map(|s| s.0).fold(1.0, f32::max);
        let max_h = vsizes.iter().map(|s| s.1).fold(1.0, f32::max);

        // Work out the scale: fit to the window width, or the user's zoom.
        if self.fit_width {
            self.scale = (avail_w - 24.0 - 2.0 * MARGIN) / max_w;
        }
        let max_scale = MAX_TEXTURE_EDGE / ppp / max_w.max(max_h);
        self.scale = self.scale.clamp(0.1, max_scale.max(0.1));

        // Keep the same place in the document when the scale changes.
        if (self.scale - self.last_scale).abs() > 1e-4 {
            if self.jump.is_none() {
                self.jump = Some(Jump::Y(self.scroll_y * self.scale / self.last_scale));
            }
            // The toolbar was drawn with the old value; redraw so the % label catches up.
            ctx.request_repaint();
        }
        self.last_scale = self.scale;
        let scale = self.scale;

        let lay = layout(&vsizes, scale);
        let affines = &mut self.affines;
        let mut area = egui::ScrollArea::both()
            .auto_shrink([false, false])
            .drag_to_scroll(false);
        if let Some(jump) = self.jump.take() {
            let y = match jump {
                Jump::Y(y) => y,
                Jump::Page(p) => lay.tops[p.min(lay.tops.len() - 1)] - MARGIN,
                Jump::Match(m) => self
                    .search
                    .matches
                    .get(m)
                    .and_then(|hit| {
                        let aff = cached_affine(affines, &d.doc, hit.page, rot)?;
                        let top = hit
                            .rects
                            .iter()
                            .map(|r| aff.rect_to_view(*r).0[1])
                            .fold(f32::MAX, f32::min);
                        Some(lay.tops[hit.page] + top * scale - self.viewport_h / 3.0)
                    })
                    .unwrap_or(self.scroll_y),
            };
            area = area.vertical_scroll_offset(y.max(0.0));
        }

        let mut menu_action: Option<MenuAction> = None;
        let mut rendered_this_frame = 0;
        let mut missing = false;
        let mut visible = (usize::MAX, 0usize);
        let tool = self.tool;
        let current_hit = self.search.current;
        let matches = &self.search.matches;
        let textures = &mut self.textures;
        let selection = &mut self.selection;
        let selection_rects = &mut self.selection_rects;

        let out = area.show_viewport(ui, |ui, viewport| {
            let content_w = (max_w * scale + 2.0 * MARGIN).max(viewport.width());
            let (content, resp) = ui.allocate_exact_size(
                Vec2::new(content_w, lay.total_height),
                Sense::click_and_drag(),
            );
            let painter = ui.painter();
            let page_rect = |i: usize| -> Rect {
                let (w, h) = (vsizes[i].0 * scale, vsizes[i].1 * scale);
                Rect::from_min_size(
                    content.min + Vec2::new((content_w - w) / 2.0, lay.tops[i]),
                    Vec2::new(w, h),
                )
            };
            // Which character is under a screen position?
            let hit_test =
                |affines: &mut HashMap<(usize, u8), Affine>, pos: Pos2| -> Option<CharPos> {
                    let i = page_at(&lay, pos.y - content.min.y);
                    let r = page_rect(i);
                    let aff = cached_affine(affines, &d.doc, i, rot)?;
                    let p = aff.to_pdf([(pos.x - r.min.x) / scale, (pos.y - r.min.y) / scale]);
                    pdf::char_at(&d.doc, i, p).map(|c| (i, c))
                };

            // Dragging: pan the document, or select text. Middle-drag always pans.
            let pan = resp.dragged_by(PointerButton::Middle)
                || (tool == Tool::Scroll && resp.dragged_by(PointerButton::Primary));
            if pan {
                ui.scroll_with_delta_animation(
                    resp.drag_delta(),
                    egui::style::ScrollAnimation::none(),
                );
            }
            if resp.hovered() || resp.dragged() {
                ctx.set_cursor_icon(match (pan, tool) {
                    (true, _) => CursorIcon::Grabbing,
                    (false, Tool::Scroll) => CursorIcon::Grab,
                    (false, Tool::Select) => CursorIcon::Text,
                });
            }
            if tool == Tool::Select {
                if resp.drag_started_by(PointerButton::Primary) {
                    let origin = ui.input(|i| i.pointer.press_origin());
                    if let Some(c) = origin.and_then(|pos| hit_test(affines, pos)) {
                        *selection = Some(Selection { anchor: c, head: c });
                        selection_rects.clear();
                    }
                } else if resp.dragged_by(PointerButton::Primary) {
                    if let (Some(sel), Some(pos)) =
                        (selection.as_mut(), resp.interact_pointer_pos())
                    {
                        if let Some(c) = hit_test(affines, pos) {
                            if c != sel.head {
                                sel.head = c;
                                selection_rects.clear();
                            }
                        }
                        // Scroll while dragging past the top or bottom edge.
                        let clip = ui.clip_rect();
                        let edge = 28.0;
                        let speed = if pos.y < clip.top() + edge {
                            ((clip.top() + edge - pos.y) * 0.5).min(30.0)
                        } else if pos.y > clip.bottom() - edge {
                            -((pos.y - (clip.bottom() - edge)) * 0.5).min(30.0)
                        } else {
                            0.0
                        };
                        if speed != 0.0 {
                            ui.scroll_with_delta_animation(
                                Vec2::new(0.0, speed),
                                egui::style::ScrollAnimation::none(),
                            );
                            ctx.request_repaint();
                        }
                    }
                } else if resp.clicked() {
                    *selection = None;
                    selection_rects.clear();
                }
            }
            let sel_now = *selection;

            // Right-click menu.
            let has_selection = sel_now.is_some();
            resp.context_menu(|ui| {
                if ui.radio(tool == Tool::Scroll, "Scroll").clicked() {
                    menu_action = Some(MenuAction::SetTool(Tool::Scroll));
                }
                if ui.radio(tool == Tool::Select, "Select text").clicked() {
                    menu_action = Some(MenuAction::SetTool(Tool::Select));
                }
                ui.separator();
                let item = |ui: &mut egui::Ui, label: &str, shortcut: &str, enabled: bool| {
                    ui.add_enabled(enabled, egui::Button::new(label).shortcut_text(shortcut))
                        .clicked()
                };
                if item(ui, "Copy", "Ctrl+C", has_selection) {
                    menu_action = Some(MenuAction::Copy);
                }
                if item(ui, "Select all", "Ctrl+A", true) {
                    menu_action = Some(MenuAction::SelectAll);
                }
                ui.separator();
                if item(ui, "Rotate left", "Ctrl+[", true) {
                    menu_action = Some(MenuAction::Rotate(-1));
                }
                if item(ui, "Rotate right", "Ctrl+]", true) {
                    menu_action = Some(MenuAction::Rotate(1));
                }
                ui.separator();
                if item(ui, "Zoom in", "Ctrl++", true) {
                    menu_action = Some(MenuAction::Zoom(1.25));
                }
                if item(ui, "Zoom out", "Ctrl+−", true) {
                    menu_action = Some(MenuAction::Zoom(0.8));
                }
                if item(ui, "Fit width", "Ctrl+0", true) {
                    menu_action = Some(MenuAction::FitWidth);
                }
                ui.separator();
                if item(ui, "Find…", "Ctrl+F", true) {
                    menu_action = Some(MenuAction::Find);
                }
                if item(ui, "Print…", "Ctrl+P", true) {
                    menu_action = Some(MenuAction::Print);
                }
                if menu_action.is_some() {
                    ui.close_menu();
                }
            });

            // Render the visible pages plus roughly half a screen either side.
            let lo = viewport.min.y - viewport.height() * 0.5;
            let hi = viewport.max.y + viewport.height() * 0.5;
            for (i, page_size) in vsizes.iter().enumerate() {
                let h = page_size.1 * scale;
                let top = lay.tops[i];
                if top + h < lo {
                    continue;
                }
                if top > hi {
                    break;
                }
                if top + h >= viewport.min.y && top <= viewport.max.y {
                    visible.0 = visible.0.min(i);
                    visible.1 = visible.1.max(i);
                }
                let rect = page_rect(i);
                painter.rect_filled(
                    rect.translate(Vec2::new(2.0, 2.0)),
                    0.0,
                    Color32::from_black_alpha(70),
                );
                painter.rect_filled(rect, 0.0, Color32::WHITE);

                let width_px = (rect.width() * ppp).round().max(1.0) as u32;
                let key = (i, width_px, rot);
                if !textures.contains_key(&key) && rendered_this_frame < 2 {
                    if let Ok(img) = pdf::render_page(&d.doc, i, width_px, rot) {
                        let size = [img.width() as usize, img.height() as usize];
                        let image = egui::ColorImage::from_rgba_unmultiplied(size, img.as_raw());
                        textures.insert(
                            key,
                            ctx.load_texture(
                                format!("page-{i}-{width_px}-{rot}"),
                                image,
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
                            rect,
                            Rect::from_min_max(Pos2::ZERO, Pos2::new(1.0, 1.0)),
                            Color32::WHITE,
                        );
                    }
                    None => missing = true,
                }

                let Some(aff) = cached_affine(affines, &d.doc, i, rot) else {
                    continue;
                };
                let to_screen = |r: &[f32; 4]| -> Rect {
                    let (mn, mx) = aff.rect_to_view(*r);
                    Rect::from_min_max(
                        rect.min + Vec2::new(mn[0] * scale, mn[1] * scale),
                        rect.min + Vec2::new(mx[0] * scale, mx[1] * scale),
                    )
                };

                // Selection highlight.
                if let Some((from, to)) = sel_now.and_then(|s| s.range_on(i)) {
                    let rects = selection_rects
                        .entry(i)
                        .or_insert_with(|| pdf::selection_rects(&d.doc, i, from, to));
                    for r in rects.iter() {
                        painter.rect_filled(
                            to_screen(r),
                            0.0,
                            Color32::from_rgba_unmultiplied(51, 132, 255, 90),
                        );
                    }
                }

                // Search highlights for this page.
                let first = matches.partition_point(|m| m.page < i);
                for (offset, hit) in matches[first..]
                    .iter()
                    .take_while(|m| m.page == i)
                    .enumerate()
                {
                    let color = if current_hit == Some(first + offset) {
                        Color32::from_rgba_unmultiplied(255, 140, 0, 150)
                    } else {
                        Color32::from_rgba_unmultiplied(255, 230, 0, 110)
                    };
                    for r in &hit.rects {
                        painter.rect_filled(to_screen(r), 1.0, color);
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
        // Drop textures that are far from view or at an outdated zoom level or rotation.
        if self.textures.len() > 12 && visible.0 != usize::MAX {
            let (a, b) = (visible.0.saturating_sub(4), visible.1 + 4);
            self.textures.retain(|&(page, width, r), _| {
                page >= a
                    && page <= b
                    && r == rot
                    && vsizes
                        .get(page)
                        .is_some_and(|s| width == (s.0 * scale * ppp).round().max(1.0) as u32)
            });
        }
        if let Some(action) = menu_action {
            self.apply(ctx, action);
            ctx.request_repaint();
        }
    }
}

/// A button showing a circular arrow, clockwise or anticlockwise.
fn rotate_button(ui: &mut egui::Ui, clockwise: bool, tooltip: &str) -> egui::Response {
    let size = Vec2::new(28.0, ui.spacing().interact_size.y);
    let (rect, resp) = ui.allocate_exact_size(size, Sense::click());
    if ui.is_rect_visible(rect) {
        let visuals = ui.style().interact(&resp);
        ui.painter().rect(
            rect,
            visuals.corner_radius,
            visuals.weak_bg_fill,
            visuals.bg_stroke,
            egui::StrokeKind::Inside,
        );
        let stroke = Stroke::new(1.6_f32, visuals.fg_stroke.color);
        let (center, radius) = (rect.center(), 6.5_f32);
        // A 270° arc ending near the top, with an arrow head at the end.
        let dir = if clockwise { 1.0_f32 } else { -1.0 };
        let end = if clockwise { -45.0_f32 } else { -135.0 }.to_radians();
        let start = end - dir * 270.0_f32.to_radians();
        let at = |a: f32| center + Vec2::new(a.cos(), a.sin()) * radius;
        let arc: Vec<Pos2> = (0..=24)
            .map(|k| at(start + (end - start) * k as f32 / 24.0))
            .collect();
        ui.painter().add(egui::Shape::line(arc, stroke));
        let tangent = Vec2::new(-end.sin(), end.cos()) * dir;
        let radial = Vec2::new(end.cos(), end.sin());
        let tip_base = at(end);
        ui.painter().add(egui::Shape::convex_polygon(
            vec![
                tip_base + tangent * 5.5,
                tip_base + radial * 3.8,
                tip_base - radial * 3.8,
            ],
            visuals.fg_stroke.color,
            Stroke::NONE,
        ));
    }
    resp.on_hover_text(tooltip)
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, frame: &mut eframe::Frame) {
        if let Some(path) = self.startup.take() {
            self.open(ctx, path, None);
        }
        if let Some(file) = ctx.input(|i| i.raw.dropped_files.first().and_then(|f| f.path.clone()))
        {
            self.open(ctx, file, None);
        }
        self.handle_keys(ctx);
        if std::mem::take(&mut self.want_print) {
            self.begin_print(frame);
        }
        self.print_step(ctx);
        self.pump_search(ctx);

        egui::TopBottomPanel::top("toolbar").show(ctx, |ui| self.toolbar(ctx, ui));
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(Color32::from_gray(64)))
            .show(ctx, |ui| self.document_view(ctx, ui));
        self.password_dialog(ctx);
        self.print_progress(ctx);
    }
}

/// The native window handle, so the print dialog opens on top of this window.
#[cfg(windows)]
fn owner_window(frame: &eframe::Frame) -> Option<isize> {
    use raw_window_handle::{HasWindowHandle, RawWindowHandle};
    match frame.window_handle().ok()?.as_raw() {
        RawWindowHandle::Win32(h) => Some(h.hwnd.get()),
        _ => None,
    }
}

#[cfg(not(windows))]
fn owner_window(_: &eframe::Frame) -> Option<isize> {
    None
}

/// The window/taskbar icon: the largest image in the bundled .ico file.
fn window_icon() -> Option<egui::IconData> {
    let bytes = include_bytes!("../assets/icon.ico");
    let img = image::load_from_memory_with_format(bytes, image::ImageFormat::Ico)
        .ok()?
        .to_rgba8();
    let (width, height) = img.dimensions();
    Some(egui::IconData {
        rgba: img.into_raw(),
        width,
        height,
    })
}

fn main() -> eframe::Result {
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([1100.0, 900.0])
        .with_min_inner_size([480.0, 320.0]);
    if let Some(icon) = window_icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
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

    #[test]
    fn window_icon_uses_the_largest_size_in_the_ico() {
        let icon = window_icon().expect("assets/icon.ico decodes");
        assert_eq!((icon.width, icon.height), (256, 256));
        assert_eq!(icon.rgba.len(), 256 * 256 * 4);
        assert!(
            icon.rgba.chunks(4).any(|px| px[3] == 0),
            "keeps transparency"
        );
    }

    #[test]
    fn selection_ranges_cover_whole_middle_pages() {
        let sel = Selection {
            anchor: (3, 5),
            head: (1, 2),
        };
        assert_eq!(sel.ordered(), ((1, 2), (3, 5)));
        assert_eq!(sel.range_on(0), None);
        assert_eq!(sel.range_on(1), Some((2, usize::MAX)));
        assert_eq!(sel.range_on(2), Some((0, usize::MAX)));
        assert_eq!(sel.range_on(3), Some((0, 5)));
        assert_eq!(sel.range_on(4), None);
    }
}
