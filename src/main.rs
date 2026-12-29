#![cfg_attr(all(not(debug_assertions), windows), windows_subsystem = "windows")]

mod about;
mod cli;
mod pdf;
mod print;
#[cfg(windows)]
mod single;
mod style;

use eframe::egui::{
    self, Color32, CursorIcon, Key, Modifiers, PointerButton, Pos2, Rect, Sense, Stroke, Vec2,
};
use pdf::{Affine, CharPos, Match};
use pdfium_render::prelude::*;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

/// Gap between pages and around the document, in points (logical pixels).
const MARGIN: f32 = 12.0;
/// 100% zoom means actual size at 96 dpi: one PDF point is 96/72 logical pixels.
const ACTUAL_SIZE: f32 = 96.0 / 72.0;
/// Largest texture edge we are willing to create, in physical pixels.
const MAX_TEXTURE_EDGE: f32 = 8192.0;

// ---------------------------------------------------------------------------
// Layout
// ---------------------------------------------------------------------------

/// How pages sit on the screen.
#[derive(Clone, Copy, Debug, PartialEq)]
enum PageLayout {
    /// One page across, scrolling down.
    Single,
    /// Two pages side by side, like an open book: 1-2, 3-4, ...
    Facing,
    /// Like `Facing`, but the first page stands alone as the cover: 1, 2-3, 4-5, ...
    Book,
}

impl PageLayout {
    fn columns(self) -> usize {
        if self == PageLayout::Single {
            1
        } else {
            2
        }
    }

    fn next(self) -> Self {
        match self {
            PageLayout::Single => PageLayout::Facing,
            PageLayout::Facing => PageLayout::Book,
            PageLayout::Book => PageLayout::Single,
        }
    }

    fn label(self) -> &'static str {
        match self {
            PageLayout::Single => "1 page",
            PageLayout::Facing => "2 pages",
            PageLayout::Book => "Book",
        }
    }
}

/// The first page of the row (spread) that holds `page`.
fn row_start(mode: PageLayout, page: usize) -> usize {
    match mode {
        PageLayout::Single => page,
        PageLayout::Facing => page & !1,
        PageLayout::Book if page == 0 => 0,
        PageLayout::Book => page - (page - 1) % 2,
    }
}

/// How many pages the row starting at `start` holds, out of `count` pages.
fn row_len(mode: PageLayout, start: usize, count: usize) -> usize {
    let room = count.saturating_sub(start);
    match mode {
        PageLayout::Single => room.min(1),
        PageLayout::Book if start == 0 => room.min(1),
        _ => room.min(2),
    }
}

struct Layout {
    /// Top edge of each page in content coordinates (pages in a row share one).
    tops: Vec<f32>,
    /// Left edge of each page, measured from the horizontal centre of the content.
    lefts: Vec<f32>,
    total_height: f32,
    /// Narrowest content that holds every row.
    min_width: f32,
}

fn layout(sizes: &[(f32, f32)], scale: f32, mode: PageLayout) -> Layout {
    let n = sizes.len();
    let mut tops = vec![0.0; n];
    let mut lefts = vec![0.0; n];
    let mut y = MARGIN;
    let mut half = 0.0f32;
    let mut start = 0;
    while start < n {
        let len = row_len(mode, start, n);
        let mut row_h = 0.0f32;
        for i in start..start + len {
            let (w, h) = (sizes[i].0 * scale, sizes[i].1 * scale);
            tops[i] = y;
            row_h = row_h.max(h);
            // The gutter is the centre line. A lone page takes the right-hand side when
            // it is a cover and the left-hand side when it is the last one.
            let right_side = if len == 2 {
                i > start
            } else {
                mode == PageLayout::Book && start == 0
            };
            lefts[i] = match (mode, right_side) {
                (PageLayout::Single, _) => -w / 2.0,
                (_, true) => MARGIN / 2.0,
                (_, false) => -(MARGIN / 2.0 + w),
            };
            half = half.max(-lefts[i]).max(lefts[i] + w);
        }
        y += row_h + MARGIN;
        start += len;
    }
    Layout {
        tops,
        lefts,
        total_height: y,
        min_width: 2.0 * half + 2.0 * MARGIN,
    }
}

/// Index of the first page of the row that contains (or is nearest above) content-space `y`.
fn page_at(layout: &Layout, y: f32) -> usize {
    let Some(last) = layout
        .tops
        .partition_point(|&top| top <= y + MARGIN / 2.0)
        .checked_sub(1)
    else {
        return 0;
    };
    let top = layout.tops[last];
    layout.tops.partition_point(|&t| t < top)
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

/// A file's size and last-change time, used to notice when another program rewrites it.
type Stamp = (SystemTime, u64);

fn stamp(path: &Path) -> Option<Stamp> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len()))
}

/// What to do about a file, given how it looked when loaded, how it looked at the last
/// check (if that already differed), and how it looks now. A change must hold still for
/// one check before we reload, so a file that is still being written isn't read half-done.
#[derive(Debug, PartialEq)]
enum Reload {
    Idle,
    Wait,
    Now,
}

fn reload_step(loaded: Option<Stamp>, settling: Option<Stamp>, now: Option<Stamp>) -> Reload {
    match now {
        None => Reload::Idle,
        Some(n) if Some(n) == loaded => Reload::Idle,
        Some(n) if Some(n) == settling => Reload::Now,
        Some(_) => Reload::Wait,
    }
}

/// Files up to this size are read into memory, which leaves the file free for other
/// programs to replace or delete while it's open. Bigger ones are streamed from disk.
const IN_MEMORY_LIMIT: u64 = 100 * 1024 * 1024;

fn load_doc(
    pdfium: &'static Pdfium,
    path: &Path,
    password: Option<&str>,
) -> Result<PdfDocument<'static>, PdfiumError> {
    if std::fs::metadata(path).is_ok_and(|m| m.len() <= IN_MEMORY_LIMIT) {
        if let Ok(bytes) = std::fs::read(path) {
            return pdfium.load_pdf_from_byte_vec(bytes, password);
        }
    }
    pdfium.load_pdf_from_file(path, password)
}

struct Doc {
    doc: PdfDocument<'static>,
    path: PathBuf,
    /// Kept (in memory only) so the file can be reloaded without asking again.
    password: Option<String>,
    stamp: Option<Stamp>,
    /// A newer stamp seen at the last check, waiting to hold still.
    settling: Option<Stamp>,
    /// File name, shown in the title bar and given to the print spooler.
    name: String,
    /// Page (width, height) in points, as pdfium reports them (before our view rotation).
    sizes: Vec<(f32, f32)>,
    /// The table of contents, empty if the file has none.
    outline: Vec<pdf::OutlineItem>,
}

/// An open document that isn't on screen. The one on screen keeps its state in `App`'s
/// fields; switching tabs swaps the two. Rendered pages aren't kept, so background tabs
/// only cost their pdfium document, and they re-render when you come back.
struct Tab {
    doc: Doc,
    scale: f32,
    fit_width: bool,
    fit_page: bool,
    rotation: u8,
    page_layout: PageLayout,
    scroll_y: f32,
    current_page: usize,
    search: Search,
    selection: Option<Selection>,
}

/// One entry in the tab strip.
struct TabSlot {
    path: PathBuf,
    name: String,
    /// `None` for the tab on screen.
    stored: Option<Tab>,
}

/// Which tab is shown after closing tab `closed` (of `len_before` tabs, `active` shown):
/// the same one if it survives, otherwise the neighbour that slides into its place.
fn active_after_close(active: usize, closed: usize, len_before: usize) -> Option<usize> {
    let len = len_before.checked_sub(1).filter(|&n| n > 0)?;
    Some(if closed < active {
        active - 1
    } else if closed == active {
        closed.min(len - 1)
    } else {
        active
    })
}

/// The "Go to page" box.
struct GoTo {
    input: String,
    wrong: bool,
    focus: bool,
}

/// Turns what was typed in the "Go to page" box into a zero-based page index.
fn parse_page(input: &str, page_count: usize) -> Option<usize> {
    let n: usize = input.trim().parse().ok()?;
    (1..=page_count).contains(&n).then(|| n - 1)
}

/// The link containing a point (PDF points on the page), if any.
fn link_at(links: &[pdf::Link], p: [f32; 2]) -> Option<&pdf::Link> {
    links
        .iter()
        .find(|l| p[0] >= l.rect[0] && p[0] <= l.rect[2] && p[1] >= l.rect[1] && p[1] <= l.rect[3])
}

/// Opens a web or mail link in the default program. Only called with [`pdf::safe_url`] output.
#[cfg(windows)]
fn open_url(url: &str) -> Result<(), String> {
    use windows_sys::Win32::UI::Shell::ShellExecuteW;
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    let wide = |s: &str| s.encode_utf16().chain(Some(0)).collect::<Vec<u16>>();
    let (verb, target) = (wide("open"), wide(url));
    // SAFETY: both strings are NUL-terminated and outlive the call.
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            verb.as_ptr(),
            target.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    };
    // ShellExecute reports success with any value above 32.
    if result as isize > 32 {
        Ok(())
    } else {
        Err("Windows could not open that link.".into())
    }
}

#[cfg(not(windows))]
fn open_url(url: &str) -> Result<(), String> {
    std::process::Command::new("xdg-open")
        .arg(url)
        .spawn()
        .map(|_| ())
        .map_err(|e| format!("Could not open the link: {e}"))
}

struct PasswordPrompt {
    path: PathBuf,
    view: cli::View,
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
    FitPage,
    ActualSize,
    GoToPage,
    Find,
    Print,
    Layout(PageLayout),
    FullScreen,
}

enum Jump {
    Page(usize),
    /// A link or outline target: a page and, if given, a height on it (PDF points).
    Dest {
        page: usize,
        y: Option<f32>,
    },
    Match(usize),
    Y(f32),
}

struct App {
    pdfium: Result<&'static Pdfium, String>,
    doc: Option<Doc>,
    tabs: Vec<TabSlot>,
    active: usize,
    /// Set when the active tab changed, so the strip scrolls it into view.
    reveal_tab: bool,
    /// Logical pixels per PDF point.
    scale: f32,
    last_scale: f32,
    fit_width: bool,
    /// Zoom so a whole page fits the window.
    fit_page: bool,
    /// View rotation in quarter turns clockwise.
    rotation: u8,
    page_layout: PageLayout,
    tool: Tool,
    textures: HashMap<(usize, u32, u8), egui::TextureHandle>,
    affines: HashMap<(usize, u8), Affine>,
    jump: Option<Jump>,
    /// Clickable areas per page for the tab on screen, loaded when first pointed at.
    links: HashMap<usize, Vec<pdf::Link>>,
    show_outline: bool,
    goto: Option<GoTo>,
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
    startup: cli::Args,
    /// Command lines handed over by later launches (see `single.rs`).
    incoming: Option<mpsc::Receiver<String>>,
    /// Bring the window to the front on the next frame.
    raise: bool,
    last_poll: Instant,
    /// Full screen, one page at a time, no toolbar.
    presentation: bool,
    /// The zoom before full screen, if it was a fixed one.
    pres_scale: Option<f32>,
    pres_step_at: Instant,
    pres_cursor_at: Instant,
    print_job: Option<print::Job>,
    want_print: bool,
    /// The About box, while it is open.
    about: Option<about::About>,
}

impl App {
    fn new() -> Self {
        // The library must outlive every document, so keep it for the whole run.
        let pdfium = pdf::bind_pdfium()
            .map(|p| &*Box::leak(Box::new(p)))
            .map_err(|e| format!("Could not load pdfium: {e}"));
        Self::with_pdfium(pdfium)
    }

    fn with_pdfium(pdfium: Result<&'static Pdfium, String>) -> Self {
        Self {
            pdfium,
            doc: None,
            tabs: Vec::new(),
            active: 0,
            reveal_tab: false,
            scale: ACTUAL_SIZE,
            last_scale: ACTUAL_SIZE,
            fit_width: true,
            fit_page: false,
            rotation: 0,
            page_layout: PageLayout::Single,
            tool: Tool::Scroll,
            textures: HashMap::new(),
            affines: HashMap::new(),
            jump: None,
            links: HashMap::new(),
            show_outline: false,
            goto: None,
            scroll_y: 0.0,
            viewport_h: 0.0,
            current_page: 0,
            search: Search::default(),
            focus_search: false,
            selection: None,
            selection_rects: HashMap::new(),
            password: None,
            error: None,
            startup: cli::parse(std::env::args_os().skip(1)),
            incoming: None,
            raise: false,
            last_poll: Instant::now(),
            presentation: false,
            pres_scale: None,
            pres_step_at: Instant::now(),
            pres_cursor_at: Instant::now(),
            print_job: None,
            want_print: false,
            about: None,
        }
    }

    fn open(&mut self, ctx: &egui::Context, path: PathBuf, password: Option<&str>) {
        self.open_with(ctx, path, password, &cli::View::default());
    }

    /// Opens `path` (or shows its tab if it is already open), then applies `view`.
    fn open_with(
        &mut self,
        ctx: &egui::Context,
        path: PathBuf,
        password: Option<&str>,
        view: &cli::View,
    ) {
        let Ok(pdfium) = self.pdfium else { return };
        // Already open? Just show that tab.
        let same = |a: &Path, b: &Path| match (a.canonicalize(), b.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => a == b,
        };
        if let Some(i) = self.tabs.iter().position(|t| same(&t.path, &path)) {
            self.password = None;
            self.switch_to(ctx, i);
            self.apply_view(view);
            return;
        }
        let file_stamp = stamp(&path);
        let loaded = load_doc(pdfium, &path, password).and_then(|doc| {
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
                self.park_active();
                self.tabs.push(TabSlot {
                    path: path.clone(),
                    name: name.clone(),
                    stored: None,
                });
                self.active = self.tabs.len() - 1;
                self.reveal_tab = true;
                self.show(
                    ctx,
                    Tab {
                        doc: Doc {
                            outline: pdf::outline(&doc),
                            doc,
                            path,
                            password: password.map(str::to_owned),
                            stamp: file_stamp,
                            settling: None,
                            sizes,
                            name,
                        },
                        scale: ACTUAL_SIZE,
                        fit_width: true,
                        fit_page: false,
                        rotation: 0,
                        page_layout: PageLayout::Single,
                        scroll_y: 0.0,
                        current_page: 0,
                        search: Search::default(),
                        selection: None,
                    },
                );
                self.password = None;
                self.apply_view(view);
            }
            Ok(_) => self.error = Some("This PDF has no pages.".into()),
            Err(e) if pdf::is_password_error(&e) => {
                self.password = Some(PasswordPrompt {
                    path,
                    view: *view,
                    input: String::new(),
                    wrong: password.is_some(),
                    focus: true,
                });
            }
            Err(e) => self.error = Some(format!("Could not open PDF: {e}")),
        }
    }

    fn pick_file(&mut self, ctx: &egui::Context) {
        if let Some(files) = rfd::FileDialog::new()
            .add_filter("PDF", &["pdf"])
            .pick_files()
        {
            for p in files {
                self.open(ctx, p, None);
            }
        }
    }

    /// Moves the tab on screen into its slot, leaving the view empty.
    fn park_active(&mut self) {
        self.print_job = None; // a print job reads the document, so it ends with the view
        self.textures.clear();
        self.affines.clear();
        self.links.clear();
        self.selection_rects.clear();
        self.goto = None;
        let Some(doc) = self.doc.take() else { return };
        let tab = Tab {
            doc,
            scale: self.scale,
            fit_width: self.fit_width,
            fit_page: self.fit_page,
            rotation: self.rotation,
            page_layout: self.page_layout,
            scroll_y: self.scroll_y,
            current_page: self.current_page,
            search: std::mem::take(&mut self.search),
            selection: self.selection.take(),
        };
        if let Some(slot) = self.tabs.get_mut(self.active) {
            slot.stored = Some(tab);
        }
    }

    /// Puts `tab` on screen.
    fn show(&mut self, ctx: &egui::Context, tab: Tab) {
        ctx.send_viewport_cmd(egui::ViewportCommand::Title(format!(
            "{} — PDF-Reada",
            tab.doc.name
        )));
        self.scale = tab.scale;
        self.last_scale = tab.scale;
        self.fit_width = tab.fit_width;
        self.fit_page = tab.fit_page;
        self.rotation = tab.rotation;
        self.page_layout = tab.page_layout;
        self.pres_scale = None;
        self.scroll_y = tab.scroll_y;
        self.current_page = tab.current_page;
        self.search = tab.search;
        self.selection = tab.selection;
        self.selection_rects.clear();
        self.jump = Some(Jump::Y(tab.scroll_y));
        self.doc = Some(tab.doc);
        self.error = None;
    }

    fn switch_to(&mut self, ctx: &egui::Context, index: usize) {
        if index == self.active || index >= self.tabs.len() {
            return;
        }
        self.park_active();
        self.active = index;
        self.reveal_tab = true;
        if let Some(tab) = self.tabs[index].stored.take() {
            self.show(ctx, tab);
        }
    }

    fn close_tab(&mut self, ctx: &egui::Context, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        let next = active_after_close(self.active, index, self.tabs.len());
        if index == self.active {
            self.park_active();
        }
        self.tabs.remove(index);
        let Some(next) = next else {
            self.active = 0;
            self.jump = None;
            self.search = Search::default();
            self.selection = None;
            self.rotation = 0;
            self.page_layout = PageLayout::Single;
            self.current_page = 0;
            self.scroll_y = 0.0;
            self.error = None;
            ctx.send_viewport_cmd(egui::ViewportCommand::Title("PDF-Reada".into()));
            return;
        };
        self.active = next;
        self.reveal_tab = true;
        if let Some(tab) = self.tabs[next].stored.take() {
            self.show(ctx, tab);
        }
    }

    /// Show the tab `step` places along (wrapping round).
    fn cycle_tab(&mut self, ctx: &egui::Context, step: isize) {
        let n = self.tabs.len() as isize;
        if n > 1 {
            let next = (self.active as isize + step).rem_euclid(n) as usize;
            self.switch_to(ctx, next);
        }
    }

    /// Browser-style tabs: the one on screen is joined to the toolbar below it, the others
    /// sit back in the darker strip. Drawn by hand so it needs nothing beyond egui.
    fn tab_strip(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        const HEIGHT: f32 = 28.0;
        let v = ui.visuals().clone();
        let strip = style::strip_fill(&v);
        let (mut show, mut close) = (None, None);
        let reveal = std::mem::take(&mut self.reveal_tab);
        ui.spacing_mut().item_spacing = Vec2::new(2.0, 0.0);
        egui::ScrollArea::horizontal()
            .id_salt("tabs")
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
            .show(ui, |ui| {
                // The mouse wheel scrolls a strip that has run out of room.
                if ui.ui_contains_pointer() {
                    let dy = ctx.input(|i| i.smooth_scroll_delta.y);
                    ui.scroll_with_delta(Vec2::new(dy, 0.0));
                }
                ui.horizontal(|ui| {
                    for (i, t) in self.tabs.iter().enumerate() {
                        let current = i == self.active;
                        let font = egui::TextStyle::Body.resolve(ui.style());
                        let color = if current {
                            v.strong_text_color()
                        } else {
                            v.weak_text_color()
                        };
                        let natural = ui
                            .fonts(|f| f.layout_no_wrap(t.name.clone(), font.clone(), color))
                            .size()
                            .x;
                        let width = (natural + 44.0).clamp(110.0, 220.0);
                        let (rect, resp) =
                            ui.allocate_exact_size(Vec2::new(width, HEIGHT), Sense::click());
                        let close_rect = Rect::from_center_size(
                            Pos2::new(rect.right() - 15.0, rect.center().y + 1.0),
                            Vec2::splat(18.0),
                        );
                        let x =
                            ui.interact(close_rect, ui.id().with(("tab-close", i)), Sense::click());
                        let resp = resp.on_hover_text(t.path.display().to_string());
                        if current && reveal {
                            resp.scroll_to_me(None);
                        }
                        if resp.clicked() {
                            show = Some(i);
                        }
                        if resp.middle_clicked() || x.clicked() {
                            close = Some(i);
                        }

                        let top = egui::CornerRadius {
                            nw: 7,
                            ne: 7,
                            sw: 0,
                            se: 0,
                        };
                        let painter = ui.painter();
                        if current {
                            painter.rect_filled(rect, top, v.panel_fill);
                            let accent = Rect::from_min_max(
                                rect.min + Vec2::new(7.0, 0.0),
                                Pos2::new(rect.max.x - 7.0, rect.min.y + 2.0),
                            );
                            painter.rect_filled(accent, 1.0, v.selection.bg_fill);
                        } else {
                            let mix = if resp.hovered() || x.hovered() {
                                0.9
                            } else {
                                0.6
                            };
                            painter.rect_filled(
                                rect.with_min_y(rect.min.y + 4.0),
                                top,
                                strip.lerp_to_gamma(v.panel_fill, mix),
                            );
                        }
                        let mut job =
                            egui::text::LayoutJob::simple_singleline(t.name.clone(), font, color);
                        job.wrap = egui::text::TextWrapping {
                            max_width: width - 40.0,
                            max_rows: 1,
                            break_anywhere: true,
                            overflow_character: Some('…'),
                        };
                        let galley = ui.fonts(|f| f.layout_job(job));
                        let text_y = rect.center().y + if current { 1.0 } else { 3.0 };
                        let pos = Pos2::new(rect.left() + 12.0, text_y - galley.size().y / 2.0);
                        let painter = ui.painter();
                        painter.galley(pos, galley, color);
                        if x.hovered() {
                            painter.circle_filled(
                                close_rect.center(),
                                9.0,
                                v.widgets.hovered.bg_fill,
                            );
                        }
                        let ink = if current || x.hovered() {
                            v.strong_text_color()
                        } else {
                            v.weak_text_color()
                        };
                        let c = close_rect.center();
                        let stroke = egui::Stroke::new(1.4_f32, ink);
                        painter.line_segment(
                            [c + Vec2::new(-3.5, -3.5), c + Vec2::new(3.5, 3.5)],
                            stroke,
                        );
                        painter.line_segment(
                            [c + Vec2::new(-3.5, 3.5), c + Vec2::new(3.5, -3.5)],
                            stroke,
                        );
                        x.on_hover_text("Close (Ctrl+W)");
                    }
                });
            });
        if let Some(i) = close {
            self.close_tab(ctx, i);
        } else if let Some(i) = show {
            self.switch_to(ctx, i);
        }
    }

    /// Applies a command line's `-page` and `-zoom` to the tab on screen.
    fn apply_view(&mut self, view: &cli::View) {
        if self.doc.is_none() {
            return;
        }
        match view.zoom {
            Some(cli::Zoom::FitWidth) => self.set_fit(true, false),
            Some(cli::Zoom::FitPage) => self.set_fit(false, true),
            Some(cli::Zoom::Actual) => self.actual_size(),
            Some(cli::Zoom::Percent(p)) => {
                self.set_fit(false, false);
                self.scale = p / 100.0 * ACTUAL_SIZE;
                self.jump = Some(Jump::Page(self.current_page));
            }
            None => {}
        }
        if let Some(page) = view.page {
            let last = self.page_count().saturating_sub(1);
            self.jump = Some(Jump::Page((page - 1).min(last)));
        }
    }

    /// Opens what another launch of the program asked for, and brings the window forward.
    fn handle_message(&mut self, ctx: &egui::Context, message: &str) {
        let mut args = cli::parse(message.split('\n').filter(|l| !l.is_empty()));
        // Anything can reach the pipe, so only things that look like PDFs are opened.
        args.files
            .retain(|f| f.extension().is_some_and(|e| e.eq_ignore_ascii_case("pdf")));
        for file in args.files {
            self.open_with(ctx, file, None, &args.view);
        }
        self.raise = true;
    }

    fn drain_incoming(&mut self, ctx: &egui::Context) {
        let messages: Vec<String> = self
            .incoming
            .as_ref()
            .map(|rx| rx.try_iter().collect())
            .unwrap_or_default();
        for message in messages {
            self.handle_message(ctx, &message);
        }
    }

    /// Reloads the tab on screen if another program has changed its file.
    fn check_reload(&mut self) {
        let Ok(pdfium) = self.pdfium else { return };
        let Some(d) = &mut self.doc else { return };
        let now = stamp(&d.path);
        match reload_step(d.stamp, d.settling, now) {
            Reload::Idle => d.settling = None,
            Reload::Wait => d.settling = now,
            Reload::Now => {
                d.settling = None;
                // Whatever happens, don't try this version of the file again.
                d.stamp = now;
                let fresh = load_doc(pdfium, &d.path, d.password.as_deref())
                    .and_then(|doc| {
                        let sizes = doc
                            .pages()
                            .page_sizes()?
                            .iter()
                            .map(|r| (r.width().value, r.height().value))
                            .collect::<Vec<_>>();
                        Ok((doc, sizes))
                    })
                    .ok()
                    .filter(|(_, sizes)| !sizes.is_empty());
                // A half-written or broken file leaves the old view in place.
                let Some((doc, sizes)) = fresh else { return };
                d.outline = pdf::outline(&doc);
                d.doc = doc;
                d.sizes = sizes;
                self.print_job = None;
                self.textures.clear();
                self.affines.clear();
                self.links.clear();
                self.selection = None;
                self.selection_rects.clear();
                // Search again on the new text, if a search was showing.
                let query = std::mem::take(&mut self.search.active);
                self.search.clear();
                self.search.active = query;
                self.current_page = self.current_page.min(self.page_count() - 1);
                self.jump = Some(Jump::Y(self.scroll_y));
            }
        }
    }

    fn set_page_layout(&mut self, mode: PageLayout) {
        if mode != self.page_layout && self.doc.is_some() {
            self.page_layout = mode;
            self.jump = Some(Jump::Page(self.current_page));
        }
    }

    /// Moves a row of pages (a spread in the two-page layouts) forwards or back.
    fn step_page(&mut self, forward: bool) {
        let n = self.page_count();
        if n == 0 {
            return;
        }
        let mode = self.page_layout;
        let start = row_start(mode, self.current_page);
        let target = if forward {
            start + row_len(mode, start, n)
        } else {
            row_start(mode, start.saturating_sub(1))
        };
        self.jump = Some(Jump::Page(target.min(n - 1)));
    }

    /// Full screen: no toolbar, one page (or spread) at a time, fitted to the screen.
    fn set_presentation(&mut self, ctx: &egui::Context, on: bool) {
        if on == self.presentation || (on && self.doc.is_none()) {
            return;
        }
        self.presentation = on;
        self.about = None;
        ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(on));
        if on {
            self.pres_scale = Some(self.scale);
            self.pres_cursor_at = Instant::now();
        } else if let Some(scale) = self.pres_scale.take() {
            if !self.fit_width && !self.fit_page {
                self.scale = scale;
            }
        }
        self.jump = Some(Jump::Page(self.current_page));
    }

    fn presentation_keys(&mut self, ctx: &egui::Context) {
        if ctx.wants_keyboard_input()
            || self.password.is_some()
            || self.goto.is_some()
            || self.print_job.is_some()
        {
            return;
        }
        let (esc, next, prev, home, end, wheel) = ctx.input(|i| {
            let any = |keys: &[Key]| keys.iter().any(|k| i.key_pressed(*k));
            (
                any(&[Key::Escape]),
                any(&[
                    Key::PageDown,
                    Key::Space,
                    Key::Enter,
                    Key::ArrowRight,
                    Key::ArrowDown,
                ]),
                any(&[Key::PageUp, Key::Backspace, Key::ArrowLeft, Key::ArrowUp]),
                any(&[Key::Home]),
                any(&[Key::End]),
                i.raw_scroll_delta.y,
            )
        });
        let moved = ctx.input(|i| i.pointer.delta() != Vec2::ZERO || i.pointer.any_pressed());
        if moved {
            self.pres_cursor_at = Instant::now();
        }
        if esc {
            self.set_presentation(ctx, false);
        } else if next {
            self.step_page(true);
        } else if prev {
            self.step_page(false);
        } else if home {
            self.jump = Some(Jump::Page(0));
        } else if end {
            self.jump = Some(Jump::Page(self.page_count().saturating_sub(1)));
        } else if wheel.abs() > 1.0 && self.pres_step_at.elapsed() > Duration::from_millis(180) {
            // One notch of the wheel turns one page.
            self.pres_step_at = Instant::now();
            self.step_page(wheel < 0.0);
        }
    }

    fn zoom_by(&mut self, factor: f32) {
        self.fit_width = false;
        self.fit_page = false;
        self.scale *= factor;
    }

    /// Chooses how the zoom follows the window: to its width, to a whole page, or neither.
    fn set_fit(&mut self, width: bool, page: bool) {
        self.fit_width = width;
        self.fit_page = page;
        if page {
            // Land on the top of the page being read.
            self.jump = Some(Jump::Page(self.current_page));
        }
    }

    fn actual_size(&mut self) {
        self.set_fit(false, false);
        self.scale = ACTUAL_SIZE;
        self.jump = Some(Jump::Page(self.current_page));
    }

    /// Goes where a link or outline entry points.
    fn follow(&mut self, target: pdf::Target) {
        match target {
            pdf::Target::Page { page, y } if page < self.page_count() => {
                self.jump = Some(Jump::Dest { page, y });
            }
            pdf::Target::Page { .. } => {}
            pdf::Target::Url(url) => {
                if let Err(e) = open_url(&url) {
                    self.error = Some(e);
                }
            }
        }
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
            MenuAction::FitWidth => self.set_fit(true, false),
            MenuAction::FitPage => self.set_fit(false, true),
            MenuAction::ActualSize => self.actual_size(),
            MenuAction::GoToPage => self.open_goto(),
            MenuAction::Find => self.focus_search = true,
            MenuAction::Print => self.want_print = true,
            MenuAction::Layout(mode) => self.set_page_layout(mode),
            MenuAction::FullScreen => self.set_presentation(ctx, true),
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
        let (full_screen, full_screen_alt) = ctx.input_mut(|i| {
            (
                i.consume_key(Modifiers::NONE, Key::F11),
                i.consume_key(Modifiers::NONE, Key::F5),
            )
        });
        if full_screen || full_screen_alt {
            self.set_presentation(ctx, !self.presentation);
        }
        if self.presentation {
            self.presentation_keys(ctx);
            return;
        }
        if ctx.input_mut(|i| i.consume_key(Modifiers::NONE, Key::F1)) {
            self.toggle_about(ctx);
        }
        // Shift+Tab first, so Ctrl+Shift+Tab isn't taken for Ctrl+Tab.
        let (prev_tab, next_tab, close_tab) = ctx.input_mut(|i| {
            (
                i.consume_key(Modifiers::COMMAND | Modifiers::SHIFT, Key::Tab),
                i.consume_key(Modifiers::COMMAND, Key::Tab),
                i.consume_key(Modifiers::COMMAND, Key::W),
            )
        });
        if prev_tab {
            self.cycle_tab(ctx, -1);
        } else if next_tab {
            self.cycle_tab(ctx, 1);
        }
        if close_tab {
            self.close_tab(ctx, self.active);
        }
        let (actual, fit_page, goto, contents) = ctx.input_mut(|i| {
            (
                i.consume_key(Modifiers::COMMAND, Key::Num1),
                i.consume_key(Modifiers::COMMAND, Key::Num2),
                i.consume_key(Modifiers::COMMAND, Key::G),
                i.consume_key(Modifiers::COMMAND, Key::B),
            )
        });
        let modes = ctx.input_mut(|i| {
            [
                (Key::Num6, PageLayout::Single),
                (Key::Num7, PageLayout::Facing),
                (Key::Num8, PageLayout::Book),
            ]
            .into_iter()
            .find(|(k, _)| i.consume_key(Modifiers::COMMAND, *k))
            .map(|(_, m)| m)
        });
        if let Some(mode) = modes {
            self.set_page_layout(mode);
        }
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
            self.set_fit(true, false);
        }
        if actual {
            self.actual_size();
        }
        if fit_page {
            self.set_fit(false, true);
        }
        if goto {
            self.open_goto();
        }
        if contents {
            self.show_outline = !self.show_outline;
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
        // Esc closes the About box first, leaving the selection alone.
        if esc && self.about.is_none() {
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
            let has_outline = self.doc.as_ref().is_some_and(|d| !d.outline.is_empty());
            ui.add_enabled_ui(has_outline, |ui| {
                if ui
                    .selectable_label(self.show_outline && has_outline, "Contents")
                    .on_hover_text("Table of contents (Ctrl+B)")
                    .clicked()
                {
                    self.show_outline = !self.show_outline;
                }
            });
            ui.add_enabled_ui(n > 0, |ui| {
                ui.separator();
                if ui.button("◀").on_hover_text("Previous page").clicked() {
                    self.step_page(false);
                }
                let first = self.current_page + 1;
                let last = first + row_len(self.page_layout, self.current_page, n).max(1) - 1;
                let shown = if last > first {
                    format!("{first}–{last}")
                } else {
                    first.to_string()
                };
                if ui
                    .add(egui::Button::new(format!("{shown} / {}", n.max(1))).frame(false))
                    .on_hover_text("Go to page (Ctrl+G)")
                    .clicked()
                {
                    self.open_goto();
                }
                if ui.button("▶").on_hover_text("Next page").clicked() {
                    self.step_page(true);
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
                    self.set_fit(true, false);
                }
                ui.separator();
                if rotate_button(ui, false, "Rotate left (Ctrl+[)").clicked() {
                    self.rotate(-1);
                }
                if rotate_button(ui, true, "Rotate right (Ctrl+])").clicked() {
                    self.rotate(1);
                }
                if ui
                    .button(self.page_layout.label())
                    .on_hover_text("Page layout: 1 page, 2 pages, book (Ctrl+6, 7, 8)")
                    .clicked()
                {
                    self.set_page_layout(self.page_layout.next());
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
                // First in a right-to-left row, so it sits at the far right.
                if ui
                    .selectable_label(self.about.is_some(), "About")
                    .on_hover_text("About PDF-Reada (F1)")
                    .clicked()
                {
                    self.toggle_about(ctx);
                }
                ui.separator();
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
                self.open_with(ctx, p.path, Some(&p.input), &p.view);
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
        // Full screen always fits whole pages.
        let presenting = self.presentation;
        let fit_width = self.fit_width && !presenting;
        let fit_page = self.fit_page || presenting;
        let cols = self.page_layout.columns() as f32;
        let by_width = (avail_w - 24.0 - (cols + 1.0) * MARGIN) / (cols * max_w);
        if fit_width {
            self.scale = by_width;
        } else if fit_page && self.viewport_h > 50.0 {
            let by_height = (self.viewport_h - 2.0 * MARGIN) / max_h;
            self.scale = by_width.min(by_height);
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

        let lay = layout(&vsizes, scale, self.page_layout);
        let affines = &mut self.affines;
        let mut area = egui::ScrollArea::both()
            .auto_shrink([false, false])
            .drag_to_scroll(false)
            .enable_scrolling(!presenting);
        if let Some(jump) = self.jump.take() {
            let y = match jump {
                Jump::Y(y) => y,
                Jump::Page(p) => lay.tops[p.min(lay.tops.len() - 1)] - MARGIN,
                Jump::Dest { page, y } => {
                    let page = page.min(lay.tops.len() - 1);
                    // Convert the target height to view space, so rotation is respected.
                    let below_top = y
                        .and_then(|y| {
                            let aff = cached_affine(affines, &d.doc, page, rot)?;
                            Some(aff.to_view([0.0, y])[1] * scale)
                        })
                        .unwrap_or(0.0);
                    lay.tops[page] + below_top.max(0.0) - MARGIN
                }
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
        let page_layout = self.page_layout;
        let current_hit = self.search.current;
        let matches = &self.search.matches;
        let textures = &mut self.textures;
        let links = &mut self.links;
        let mut follow: Option<pdf::Target> = None;
        let mut page_step: Option<bool> = None;
        let hide_cursor = presenting && self.pres_cursor_at.elapsed() > Duration::from_secs(2);
        let selection = &mut self.selection;
        let selection_rects = &mut self.selection_rects;

        let out = area.show_viewport(ui, |ui, viewport| {
            let content_w = lay.min_width.max(viewport.width());
            let (content, resp) = ui.allocate_exact_size(
                Vec2::new(content_w, lay.total_height),
                Sense::click_and_drag(),
            );
            let painter = ui.painter();
            let page_rect = |i: usize| -> Rect {
                let (w, h) = (vsizes[i].0 * scale, vsizes[i].1 * scale);
                Rect::from_min_size(
                    content.min + Vec2::new(content_w / 2.0 + lay.lefts[i], lay.tops[i]),
                    Vec2::new(w, h),
                )
            };
            // The page under a screen position; in a spread, the side of the gutter decides.
            let page_for = |pos: Pos2| -> usize {
                let i = page_at(&lay, pos.y - content.min.y);
                let partner = i + 1 < vsizes.len() && lay.tops[i + 1] == lay.tops[i];
                if partner && pos.x >= content.min.x + content_w / 2.0 {
                    i + 1
                } else {
                    i
                }
            };
            // Which character is under a screen position?
            let hit_test =
                |affines: &mut HashMap<(usize, u8), Affine>, pos: Pos2| -> Option<CharPos> {
                    let i = page_for(pos);
                    let r = page_rect(i);
                    let aff = cached_affine(affines, &d.doc, i, rot)?;
                    let p = aff.to_pdf([(pos.x - r.min.x) / scale, (pos.y - r.min.y) / scale]);
                    pdf::char_at(&d.doc, i, p).map(|c| (i, c))
                };

            // The link under the pointer, if any.
            let link_at_pos = |affines: &mut HashMap<(usize, u8), Affine>,
                               links: &mut HashMap<usize, Vec<pdf::Link>>,
                               pos: Pos2|
             -> Option<pdf::Target> {
                let i = page_for(pos);
                let r = page_rect(i);
                if !r.contains(pos) {
                    return None;
                }
                let aff = cached_affine(affines, &d.doc, i, rot)?;
                let p = aff.to_pdf([(pos.x - r.min.x) / scale, (pos.y - r.min.y) / scale]);
                let page_links = links.entry(i).or_insert_with(|| pdf::page_links(&d.doc, i));
                link_at(page_links, p).map(|l| l.target.clone())
            };
            let over_link = if resp.hovered() && !resp.dragged() {
                resp.hover_pos()
                    .and_then(|pos| link_at_pos(affines, links, pos))
            } else {
                None
            };
            if let Some(target) = &over_link {
                if let pdf::Target::Url(url) = target {
                    // Show where a web link goes before it is clicked.
                    resp.clone().on_hover_text(url);
                }
                if resp.clicked_by(PointerButton::Primary) {
                    follow = Some(target.clone());
                }
            }

            // Full screen: click for the next page, right-click for the one before.
            if presenting {
                if over_link.is_none() && resp.clicked_by(PointerButton::Primary) {
                    page_step = Some(true);
                }
                if resp.clicked_by(PointerButton::Secondary) {
                    page_step = Some(false);
                }
            }

            // Dragging: pan the document, or select text. Middle-drag always pans.
            let pan = !presenting
                && (resp.dragged_by(PointerButton::Middle)
                    || (tool == Tool::Scroll && resp.dragged_by(PointerButton::Primary)));
            if pan {
                ui.scroll_with_delta_animation(
                    resp.drag_delta(),
                    egui::style::ScrollAnimation::none(),
                );
            }
            if resp.hovered() || resp.dragged() {
                ctx.set_cursor_icon(match (pan, tool) {
                    _ if hide_cursor => CursorIcon::None,
                    _ if presenting && over_link.is_none() => CursorIcon::Default,
                    (true, _) => CursorIcon::Grabbing,
                    (false, _) if over_link.is_some() => CursorIcon::PointingHand,
                    (false, Tool::Scroll) => CursorIcon::Grab,
                    (false, Tool::Select) => CursorIcon::Text,
                });
            }
            if tool == Tool::Select && !presenting {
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
                } else if resp.clicked() && over_link.is_none() {
                    *selection = None;
                    selection_rects.clear();
                }
            }
            let sel_now = *selection;

            // Right-click menu.
            let has_selection = sel_now.is_some();
            let menu_resp = resp.clone();
            menu_resp.context_menu(|ui| {
                if presenting {
                    ui.close_menu();
                    return;
                }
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
                if item(ui, "Fit page", "Ctrl+2", true) {
                    menu_action = Some(MenuAction::FitPage);
                }
                if item(ui, "Actual size", "Ctrl+1", true) {
                    menu_action = Some(MenuAction::ActualSize);
                }
                ui.separator();
                for (mode, label, keys) in [
                    (PageLayout::Single, "One page", "Ctrl+6"),
                    (PageLayout::Facing, "Two pages", "Ctrl+7"),
                    (PageLayout::Book, "Book view", "Ctrl+8"),
                ] {
                    if ui
                        .add(
                            egui::Button::new(format!(
                                "{} {label}",
                                if page_layout == mode { "●" } else { "○" }
                            ))
                            .shortcut_text(keys),
                        )
                        .clicked()
                    {
                        menu_action = Some(MenuAction::Layout(mode));
                    }
                }
                if item(ui, "Full screen", "F11", true) {
                    menu_action = Some(MenuAction::FullScreen);
                }
                ui.separator();
                if item(ui, "Go to page…", "Ctrl+G", true) {
                    menu_action = Some(MenuAction::GoToPage);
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
        if let Some(target) = follow {
            self.follow(target);
            ctx.request_repaint();
        }
        if let Some(forward) = page_step {
            self.step_page(forward);
            ctx.request_repaint();
        }
        if hide_cursor || presenting {
            ctx.request_repaint_after(Duration::from_secs(1));
        }
        if let Some(action) = menu_action {
            self.apply(ctx, action);
            ctx.request_repaint();
        }
    }

    fn toggle_about(&mut self, ctx: &egui::Context) {
        self.about = match self.about {
            Some(_) => None,
            None => Some(about::About::new(ctx)),
        };
    }

    fn about_dialog(&mut self, ctx: &egui::Context) {
        let Some(about) = &mut self.about else { return };
        let mut open = None;
        if !about.show(ctx, &mut open) {
            self.about = None;
        }
        if let Some(target) = open {
            if let Err(e) = open_url(&target) {
                self.error = Some(e);
            }
        }
    }

    fn open_goto(&mut self) {
        if self.doc.is_some() {
            self.goto = Some(GoTo {
                input: String::new(),
                wrong: false,
                focus: true,
            });
        }
    }

    fn goto_dialog(&mut self, ctx: &egui::Context) {
        let pages = self.page_count();
        let Some(g) = &mut self.goto else { return };
        let (mut submit, mut cancel) = (false, false);
        egui::Window::new("Go to page")
            .collapsible(false)
            .resizable(false)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.horizontal(|ui| {
                    let r = ui.add(
                        egui::TextEdit::singleline(&mut g.input)
                            .hint_text("Page")
                            .desired_width(70.0),
                    );
                    if g.focus {
                        r.request_focus();
                        g.focus = false;
                    }
                    ui.label(format!("of {pages}"));
                    if r.lost_focus() && ctx.input(|i| i.key_pressed(Key::Enter)) {
                        submit = true;
                    }
                });
                if g.wrong {
                    ui.colored_label(
                        Color32::LIGHT_RED,
                        format!("Enter a number from 1 to {pages}."),
                    );
                }
                ui.horizontal(|ui| {
                    if ui.button("Go").clicked() {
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
            self.goto = None;
        } else if submit {
            match parse_page(&g.input, pages) {
                Some(page) => {
                    self.jump = Some(Jump::Page(page));
                    self.goto = None;
                }
                None => {
                    g.wrong = true;
                    g.focus = true;
                }
            }
        }
    }

    /// The table of contents, as a tree that opens and closes.
    fn outline_panel(&mut self, ctx: &egui::Context, ui: &mut egui::Ui) {
        fn items(
            ui: &mut egui::Ui,
            list: &[pdf::OutlineItem],
            id: egui::Id,
            clicked: &mut Option<pdf::Target>,
        ) {
            for (i, item) in list.iter().enumerate() {
                let id = id.with(i);
                let title = if item.title.is_empty() {
                    "(untitled)"
                } else {
                    item.title.as_str()
                };
                let mut entry = |ui: &mut egui::Ui| {
                    let r = ui
                        .add_enabled(item.target.is_some(), egui::Button::new(title).frame(false));
                    if r.clicked() {
                        *clicked = item.target.clone();
                    }
                };
                if item.children.is_empty() {
                    ui.horizontal(|ui| {
                        ui.add_space(ui.spacing().icon_width + ui.spacing().icon_spacing);
                        entry(ui);
                    });
                } else {
                    egui::collapsing_header::CollapsingState::load_with_default_open(
                        ui.ctx(),
                        id,
                        false,
                    )
                    .show_header(ui, |ui| entry(ui))
                    .body(|ui| items(ui, &item.children, id, clicked));
                }
            }
        }

        let mut clicked = None;
        ui.add_space(4.0);
        ui.strong("Contents");
        ui.separator();
        if let Some(d) = &self.doc {
            egui::ScrollArea::both()
                .auto_shrink([false, false])
                .show(ui, |ui| {
                    items(
                        ui,
                        &d.outline,
                        egui::Id::new(("outline", self.active)),
                        &mut clicked,
                    );
                });
        }
        if let Some(target) = clicked {
            self.follow(target);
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
        let startup = std::mem::take(&mut self.startup);
        for path in startup.files {
            self.open_with(ctx, path, None, &startup.view);
        }
        self.drain_incoming(ctx);
        if std::mem::take(&mut self.raise) {
            ctx.send_viewport_cmd(egui::ViewportCommand::Minimized(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
            #[cfg(windows)]
            if let Some(hwnd) = owner_window(frame) {
                single::raise(hwnd);
            }
        }
        // Notice when another program rewrites the open file (a once-a-second stat call).
        if self.last_poll.elapsed() >= Duration::from_secs(1) {
            self.last_poll = Instant::now();
            self.check_reload();
        }
        ctx.request_repaint_after(Duration::from_secs(1));
        if self.presentation && self.doc.is_none() {
            self.set_presentation(ctx, false);
        }
        let dropped: Vec<PathBuf> = ctx.input(|i| {
            i.raw
                .dropped_files
                .iter()
                .filter_map(|f| f.path.clone())
                .collect()
        });
        for file in dropped {
            self.open(ctx, file, None);
        }
        self.handle_keys(ctx);
        if std::mem::take(&mut self.want_print) {
            self.begin_print(frame);
        }
        self.print_step(ctx);
        self.pump_search(ctx);

        // The strip only appears once there is something to switch between.
        let chrome = !self.presentation;
        if chrome && self.tabs.len() > 1 {
            let frame = egui::Frame::new()
                .fill(style::strip_fill(&ctx.style().visuals))
                .inner_margin(egui::Margin {
                    left: 6,
                    right: 6,
                    top: 4,
                    bottom: 0,
                });
            egui::TopBottomPanel::top("tabs")
                .frame(frame)
                .show_separator_line(false)
                .show(ctx, |ui| self.tab_strip(ctx, ui));
        }
        if chrome {
            egui::TopBottomPanel::top("toolbar").show(ctx, |ui| self.toolbar(ctx, ui));
        }
        if chrome && self.show_outline && self.doc.as_ref().is_some_and(|d| !d.outline.is_empty()) {
            egui::SidePanel::left("outline")
                .default_width(250.0)
                .width_range(160.0..=500.0)
                .show(ctx, |ui| self.outline_panel(ctx, ui));
        }
        let backdrop = if self.presentation {
            Color32::BLACK
        } else {
            style::document_fill(&ctx.style().visuals)
        };
        egui::CentralPanel::default()
            .frame(egui::Frame::NONE.fill(backdrop))
            .show(ctx, |ui| self.document_view(ctx, ui));
        self.password_dialog(ctx);
        self.goto_dialog(ctx);
        self.print_progress(ctx);
        self.about_dialog(ctx);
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
    // One window for every launch: hand our files to the one that's open, if any.
    #[cfg(windows)]
    let listener = {
        let args = cli::parse(std::env::args_os().skip(1));
        match single::claim(&args.to_message()) {
            single::Role::Forwarded => return Ok(()),
            single::Role::Primary(listener) => Some(listener),
            single::Role::Alone => None,
        }
    };
    let mut viewport = egui::ViewportBuilder::default()
        .with_inner_size([1200.0, 900.0])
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
        Box::new(|cc| {
            style::install(&cc.egui_ctx);
            #[allow(unused_mut)]
            let mut app = App::new();
            #[cfg(windows)]
            if let Some(listener) = listener {
                let (tx, rx) = mpsc::channel();
                let ctx = cc.egui_ctx.clone();
                listener.spawn(single::forwarder(tx, move || ctx.request_repaint()));
                app.incoming = Some(rx);
            }
            Ok(Box::new(app))
        }),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_places_pages_in_order_and_finds_current_page() {
        let sizes = vec![(600.0, 800.0); 3];
        let l = layout(&sizes, 1.0, PageLayout::Single);
        assert_eq!(l.tops, vec![12.0, 824.0, 1636.0]);
        assert_eq!(l.lefts, vec![-300.0; 3]);
        assert_eq!(l.min_width, 624.0);
        assert_eq!(l.total_height, 2448.0);
        assert_eq!(page_at(&l, 0.0), 0);
        assert_eq!(page_at(&l, 900.0), 1);
        assert_eq!(page_at(&l, 99999.0), 2);
    }

    #[test]
    fn rows_pair_up_pages_the_way_a_book_does() {
        use PageLayout::*;
        let rows = |mode, n| {
            let (mut out, mut start) = (Vec::new(), 0);
            while start < n {
                let len = row_len(mode, start, n);
                out.push((start, len));
                start += len;
            }
            out
        };
        assert_eq!(rows(Single, 3), [(0, 1), (1, 1), (2, 1)]);
        assert_eq!(rows(Facing, 5), [(0, 2), (2, 2), (4, 1)]);
        assert_eq!(rows(Book, 5), [(0, 1), (1, 2), (3, 2)]);
        assert_eq!(rows(Book, 4), [(0, 1), (1, 2), (3, 1)]);
        // Every page maps back to the start of its own row.
        for mode in [Single, Facing, Book] {
            for n in 1..9 {
                for (start, len) in rows(mode, n) {
                    for page in start..start + len {
                        assert_eq!(row_start(mode, page), start, "{mode:?} {n} {page}");
                    }
                }
            }
        }
    }

    #[test]
    fn spreads_sit_either_side_of_the_gutter() {
        let sizes = vec![
            (600.0, 800.0),
            (600.0, 800.0),
            (600.0, 900.0),
            (600.0, 800.0),
        ];
        let l = layout(&sizes, 1.0, PageLayout::Facing);
        // Pages 1-2 share a row; the row is as tall as its tallest page.
        assert_eq!(
            l.tops,
            vec![12.0, 12.0, 824.0, 824.0]
                .into_iter()
                .collect::<Vec<f32>>()
        );
        assert_eq!(l.lefts, vec![-606.0, 6.0, -606.0, 6.0]);
        assert_eq!(l.total_height, 824.0 + 900.0 + 12.0);
        assert_eq!(l.min_width, 2.0 * 606.0 + 24.0);
        // Either page of a row finds the row's first page.
        assert_eq!(page_at(&l, 100.0), 0);
        assert_eq!(page_at(&l, 900.0), 2);

        // A book's cover stands on the right-hand side, alone.
        let l = layout(&sizes, 1.0, PageLayout::Book);
        assert_eq!(l.tops, vec![12.0, 824.0, 824.0, 1736.0]);
        assert_eq!(l.lefts, vec![6.0, -606.0, 6.0, -606.0]);
    }

    #[test]
    fn stepping_moves_by_whole_spreads() {
        let s = pdf::tests::session();
        let path = pdf::tests::make_pdf(
            s.pdfium,
            "step.pdf",
            &[&["1"], &["2"], &["3"], &["4"], &["5"]],
        );
        let ctx = egui::Context::default();
        let mut app = App::with_pdfium(Ok(s.pdfium));
        app.open(&ctx, path, None);
        let target = |app: &mut App, forward| {
            app.step_page(forward);
            match app.jump.take() {
                Some(Jump::Page(p)) => p,
                _ => panic!("no jump"),
            }
        };
        assert_eq!(target(&mut app, true), 1);
        assert_eq!(target(&mut app, false), 0);

        app.set_page_layout(PageLayout::Facing);
        assert!(matches!(app.jump.take(), Some(Jump::Page(0))));
        assert_eq!(target(&mut app, true), 2);
        app.current_page = 2;
        assert_eq!(target(&mut app, true), 4);
        assert_eq!(target(&mut app, false), 0);
        app.current_page = 4;
        assert_eq!(target(&mut app, true), 4); // the end stays put
        assert_eq!(target(&mut app, false), 2);

        app.set_page_layout(PageLayout::Book);
        app.current_page = 0;
        assert_eq!(target(&mut app, true), 1);
        app.current_page = 1;
        assert_eq!(target(&mut app, true), 3);
        assert_eq!(target(&mut app, false), 0);
        app.current_page = 3;
        assert_eq!(target(&mut app, false), 1);
    }

    #[test]
    fn a_changed_file_is_reloaded_once_it_holds_still() {
        use std::time::UNIX_EPOCH;
        let at = |secs: u64, len: u64| Some((UNIX_EPOCH + Duration::from_secs(secs), len));
        // Unchanged, or gone: nothing to do.
        assert_eq!(reload_step(at(1, 10), None, at(1, 10)), Reload::Idle);
        assert_eq!(reload_step(at(1, 10), None, None), Reload::Idle);
        // A change waits for a second look; a file still growing keeps waiting.
        assert_eq!(reload_step(at(1, 10), None, at(2, 10)), Reload::Wait);
        assert_eq!(reload_step(at(1, 10), at(2, 10), at(2, 40)), Reload::Wait);
        assert_eq!(reload_step(at(1, 10), at(2, 40), at(2, 40)), Reload::Now);
        // Changed and then changed back before we looked.
        assert_eq!(reload_step(at(1, 10), at(2, 10), at(1, 10)), Reload::Idle);
    }

    #[test]
    fn the_open_file_is_reloaded_in_place_when_it_changes() {
        let s = pdf::tests::session();
        let path = pdf::tests::make_pdf(s.pdfium, "reload.pdf", &[&["one"], &["two"]]);
        let ctx = egui::Context::default();
        let mut app = App::with_pdfium(Ok(s.pdfium));
        app.open(&ctx, path.clone(), None);
        app.scale = 2.0;
        app.fit_width = false;
        app.scroll_y = 250.0;
        app.current_page = 1;
        assert_eq!(app.page_count(), 2);

        // Nothing changed: no reload, state untouched.
        app.check_reload();
        assert!(app.doc.as_ref().unwrap().settling.is_none());

        // Another program writes a longer version (and the clock moves on).
        let longer = pdf::tests::make_pdf(s.pdfium, "reload-new.pdf", &[&["a"], &["b"], &["c"]]);
        std::fs::copy(&longer, &path).unwrap();
        let later = SystemTime::now() + Duration::from_secs(5);
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(later)
            .unwrap();

        app.check_reload(); // sees the change, waits
        assert_eq!(app.page_count(), 2);
        app.check_reload(); // still the same: reloads
        assert_eq!(app.page_count(), 3);
        // Where you were, and how you were looking, is kept.
        assert_eq!(
            (app.scale, app.fit_width, app.current_page),
            (2.0, false, 1)
        );
        assert!(matches!(app.jump, Some(Jump::Y(y)) if y == 250.0));
        assert_eq!(app.tabs.len(), 1);

        // A file that stops being a PDF leaves the good copy on screen.
        std::fs::write(&path, b"not a pdf at all").unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(later + Duration::from_secs(5))
            .unwrap();
        app.check_reload();
        app.check_reload();
        assert_eq!(app.page_count(), 3);
        app.check_reload(); // and isn't retried every second
        assert!(app.doc.as_ref().unwrap().settling.is_none());
    }

    #[test]
    fn later_launches_open_tabs_and_apply_page_and_zoom() {
        let s = pdf::tests::session();
        let a = pdf::tests::make_pdf(s.pdfium, "msg-a.pdf", &[&["a"], &["b"], &["c"], &["d"]]);
        let b = pdf::tests::make_pdf(s.pdfium, "msg-b.pdf", &[&["x"]]);
        let ctx = egui::Context::default();
        let mut app = App::with_pdfium(Ok(s.pdfium));
        let (tx, rx) = mpsc::channel();
        app.incoming = Some(rx);

        tx.send(format!("{}\n-page=3\n-zoom=150", a.display()))
            .unwrap();
        tx.send(format!("{}\n/etc/passwd\nnotes.txt", b.display()))
            .unwrap();
        app.drain_incoming(&ctx);
        // Only the PDFs became tabs; the window is asked to come forward.
        assert_eq!(app.tabs.len(), 2);
        assert!(app.raise);
        app.raise = false;

        // The same file again just shows its tab, and the page option still applies.
        tx.send(format!("{}\n-page=99", a.display())).unwrap();
        app.drain_incoming(&ctx);
        assert_eq!(app.tabs.len(), 2);
        assert_eq!(app.active, 0);
        assert!(matches!(app.jump, Some(Jump::Page(3)))); // past the end: the last page
        assert_eq!(app.page_count(), 4);

        // An empty message (a bare second launch) only brings the window forward.
        tx.send(String::new()).unwrap();
        app.drain_incoming(&ctx);
        assert!(app.raise && app.tabs.len() == 2);
    }

    #[test]
    fn zoom_and_page_options_apply_to_a_new_tab() {
        let s = pdf::tests::session();
        let a = pdf::tests::make_pdf(s.pdfium, "view-a.pdf", &[&["a"], &["b"], &["c"]]);
        let ctx = egui::Context::default();
        let mut app = App::with_pdfium(Ok(s.pdfium));
        let view = cli::View {
            page: Some(2),
            zoom: Some(cli::Zoom::Percent(200.0)),
        };
        app.open_with(&ctx, a, None, &view);
        assert!(!app.fit_width && !app.fit_page);
        assert_eq!(app.scale, 2.0 * ACTUAL_SIZE);
        assert!(matches!(app.jump, Some(Jump::Page(1))));
        app.apply_view(&cli::View {
            page: None,
            zoom: Some(cli::Zoom::FitPage),
        });
        assert!(app.fit_page);
    }

    #[test]
    fn full_screen_remembers_and_restores_the_zoom() {
        let s = pdf::tests::session();
        let a = pdf::tests::make_pdf(s.pdfium, "full-a.pdf", &[&["a"], &["b"]]);
        let ctx = egui::Context::default();
        let mut app = App::with_pdfium(Ok(s.pdfium));
        app.set_presentation(&ctx, true);
        assert!(!app.presentation, "nothing to show yet");
        app.open(&ctx, a, None);
        app.zoom_by(1.5);
        let zoom = app.scale;
        app.set_presentation(&ctx, true);
        assert!(app.presentation);
        app.scale = 0.7; // what fitting the screen would do
        app.set_presentation(&ctx, false);
        assert!(!app.presentation);
        assert_eq!(app.scale, zoom);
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

    #[test]
    fn closing_a_tab_picks_the_neighbour() {
        // (active, closed, tabs before) -> tab shown afterwards
        assert_eq!(active_after_close(0, 0, 1), None);
        assert_eq!(active_after_close(1, 1, 3), Some(1)); // the next one slides in
        assert_eq!(active_after_close(2, 2, 3), Some(1)); // last tab: step back
        assert_eq!(active_after_close(2, 0, 3), Some(1)); // same document, new index
        assert_eq!(active_after_close(0, 2, 3), Some(0)); // unaffected
        assert_eq!(active_after_close(1, 2, 3), Some(1));
    }

    #[test]
    fn tabs_open_switch_keep_their_place_and_close() {
        let s = pdf::tests::session();
        let a = pdf::tests::make_pdf(s.pdfium, "tabs-a.pdf", &[&["alpha"], &["alpha 2"]]);
        let b = pdf::tests::make_pdf(s.pdfium, "tabs-b.pdf", &[&["bravo"]]);
        let c = pdf::tests::make_pdf(s.pdfium, "tabs-c.pdf", &[&["charlie"], &["c2"], &["c3"]]);
        let ctx = egui::Context::default();
        let mut app = App::with_pdfium(Ok(s.pdfium));
        let name = |app: &App| app.doc.as_ref().map(|d| d.name.clone());

        app.open(&ctx, a.clone(), None);
        app.open(&ctx, b.clone(), None);
        app.open(&ctx, c.clone(), None);
        assert_eq!(app.tabs.len(), 3);
        assert_eq!(name(&app).as_deref(), Some("pdf-reada-tabs-c.pdf.pdf"));
        assert_eq!(app.page_count(), 3);

        // Opening a file that is already open shows its tab instead of adding another.
        app.open(&ctx, a.clone(), None);
        assert_eq!(app.tabs.len(), 3);
        assert_eq!(name(&app).as_deref(), Some("pdf-reada-tabs-a.pdf.pdf"));

        // Each tab keeps its own rotation, zoom, search and page.
        app.rotate(1);
        app.zoom_by(2.0);
        app.search.input = "alpha".into();
        app.current_page = 1;
        app.scroll_y = 321.0;
        let zoomed = app.scale;
        app.switch_to(&ctx, 1);
        assert_eq!(name(&app).as_deref(), Some("pdf-reada-tabs-b.pdf.pdf"));
        assert_eq!((app.rotation, app.fit_width), (0, true));
        assert!(app.search.input.is_empty());
        assert!(app.textures.is_empty());
        app.switch_to(&ctx, 0);
        assert_eq!(app.rotation, 1);
        assert!(!app.fit_width);
        assert_eq!(app.scale, zoomed);
        assert_eq!(app.search.input, "alpha");
        assert_eq!(app.current_page, 1);
        assert!(matches!(app.jump, Some(Jump::Y(y)) if y == 321.0));

        // Ctrl+Tab order wraps round.
        app.cycle_tab(&ctx, -1);
        assert_eq!(name(&app).as_deref(), Some("pdf-reada-tabs-c.pdf.pdf"));
        app.cycle_tab(&ctx, 1);
        assert_eq!(name(&app).as_deref(), Some("pdf-reada-tabs-a.pdf.pdf"));

        // Closing a background tab leaves the one on screen alone.
        app.close_tab(&ctx, 2);
        assert_eq!((app.tabs.len(), app.active), (2, 0));
        assert_eq!(name(&app).as_deref(), Some("pdf-reada-tabs-a.pdf.pdf"));
        // Closing the active one shows its neighbour; closing the last empties the view.
        app.close_tab(&ctx, 0);
        assert_eq!(name(&app).as_deref(), Some("pdf-reada-tabs-b.pdf.pdf"));
        app.close_tab(&ctx, 0);
        assert!(app.doc.is_none() && app.tabs.is_empty());
        assert_eq!(app.page_count(), 0);
        // ...and it still works afterwards.
        app.open(&ctx, b, None);
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.rotation, 0);
    }

    #[test]
    fn go_to_page_accepts_only_real_pages() {
        assert_eq!(parse_page("1", 56), Some(0));
        assert_eq!(parse_page(" 56 ", 56), Some(55));
        for bad in ["0", "57", "-3", "", "two", "1.5"] {
            assert_eq!(parse_page(bad, 56), None, "{bad:?}");
        }
        assert_eq!(parse_page("1", 0), None);
    }

    #[test]
    fn fit_modes_exclude_each_other() {
        let s = pdf::tests::session();
        let a = pdf::tests::make_pdf(s.pdfium, "fit-a.pdf", &[&["a"], &["b"]]);
        let ctx = egui::Context::default();
        let mut app = App::with_pdfium(Ok(s.pdfium));
        app.open(&ctx, a, None);
        assert!(app.fit_width && !app.fit_page);

        app.set_fit(false, true);
        assert!(!app.fit_width && app.fit_page);
        assert!(matches!(app.jump, Some(Jump::Page(0))));
        // A fit mode belongs to its tab, like the rest of the zoom state.
        app.zoom_by(1.25);
        assert!(!app.fit_width && !app.fit_page);
        app.set_fit(false, true);
        app.actual_size();
        assert!(!app.fit_width && !app.fit_page);
        assert_eq!(app.scale, ACTUAL_SIZE);
    }

    #[test]
    fn links_and_outline_open_with_the_document() {
        let s = pdf::tests::session();
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/links.pdf");
        let ctx = egui::Context::default();
        let mut app = App::with_pdfium(Ok(s.pdfium));
        app.open(&ctx, path, None);
        let d = app.doc.as_ref().unwrap();
        assert_eq!(d.outline.len(), 2);

        // Hit-testing a page's links, in PDF points.
        let links = pdf::page_links(&d.doc, 0);
        assert!(link_at(&links, [100.0, 705.0])
            .is_some_and(|l| matches!(l.target, pdf::Target::Url(_))));
        assert!(link_at(&links, [100.0, 655.0])
            .is_some_and(|l| matches!(l.target, pdf::Target::Page { page: 2, .. })));
        assert!(link_at(&links, [100.0, 605.0]).is_none()); // the javascript: link was dropped
        assert!(link_at(&links, [10.0, 10.0]).is_none());

        // Following a page target jumps; a target past the end is ignored.
        app.follow(pdf::Target::Page { page: 2, y: None });
        assert!(matches!(app.jump, Some(Jump::Dest { page: 2, y: None })));
        app.jump = None;
        app.follow(pdf::Target::Page { page: 9, y: None });
        assert!(app.jump.is_none());

        // The outline travels with its tab.
        app.show_outline = true;
        let b = pdf::tests::make_pdf(s.pdfium, "links-b.pdf", &[&["b"]]);
        app.open(&ctx, b, None);
        assert!(app.doc.as_ref().unwrap().outline.is_empty());
        app.switch_to(&ctx, 0);
        assert_eq!(app.doc.as_ref().unwrap().outline.len(), 2);
        assert!(app.links.is_empty()); // the cache is per tab
    }
}
