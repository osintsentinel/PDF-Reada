//! Everything that talks to pdfium: loading, rendering, search, text selection and
//! coordinate conversion. Kept free of UI code so it can be unit-tested.

use pdfium_render::prelude::*;
use std::path::PathBuf;

pub fn bind_pdfium() -> Result<Pdfium, PdfiumError> {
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

/// Whether the document's security settings allow printing. We print rendered pages, which
/// is the low-quality route the PDF specification permits even when high quality is denied.
///
/// Limitation: the PDF library can only read these flags for encryption revisions 2 to 4
/// (RC4 and AES-128). For AES-256 files it reports an error, and we then allow printing
/// rather than block every modern encrypted PDF. PDF permission flags are advisory anyway.
pub fn may_print(doc: &PdfDocument) -> bool {
    let permissions = doc.permissions();
    permissions.can_print_high_quality().unwrap_or(true)
        || permissions.can_print_only_low_quality().unwrap_or(false)
}

pub fn is_password_error(e: &PdfiumError) -> bool {
    matches!(
        e,
        PdfiumError::PdfiumLibraryInternalError(PdfiumInternalError::PasswordError)
    )
}

/// View rotation in quarter turns clockwise (0..=3).
pub fn rotation_of(quarter_turns: u8) -> PdfPageRenderRotation {
    match quarter_turns % 4 {
        0 => PdfPageRenderRotation::None,
        1 => PdfPageRenderRotation::Degrees90,
        2 => PdfPageRenderRotation::Degrees180,
        _ => PdfPageRenderRotation::Degrees270,
    }
}

/// Renders a page so that it is `width_px` wide *as displayed*, after the view rotation.
pub fn render_page(
    doc: &PdfDocument,
    index: usize,
    width_px: u32,
    rotation: u8,
) -> Result<image::RgbaImage, PdfiumError> {
    let page = doc.pages().get(index as i32)?;
    // pdfium-render applies the target width to the page *before* rotation, so for a
    // quarter turn the displayed width is the unrotated height: convert accordingly.
    let target = if rotation % 2 == 1 {
        width_px as f32 * page.width().value / page.height().value
    } else {
        width_px as f32
    };
    let config = PdfRenderConfig::new()
        .set_target_width(target.round().max(1.0) as i32)
        .rotate(rotation_of(rotation), true);
    let image = page.render_with_config(&config)?.as_image()?.to_rgba8();
    Ok(image)
}

// ---------------------------------------------------------------------------
// Coordinates
// ---------------------------------------------------------------------------

/// Maps PDF page coordinates (points, origin bottom-left) to view coordinates
/// (points, origin top-left of the displayed, rotated page) and back.
///
/// It is derived from pdfium's own page-to-device conversion, so it accounts for the
/// page's built-in /Rotate entry, its crop box and our extra view rotation.
#[derive(Clone, Copy, Debug)]
pub struct Affine {
    o: [f32; 2],
    a: [f32; 2],
    b: [f32; 2],
}

impl Affine {
    pub fn to_view(self, p: [f32; 2]) -> [f32; 2] {
        [
            self.o[0] + self.a[0] * p[0] + self.b[0] * p[1],
            self.o[1] + self.a[1] * p[0] + self.b[1] * p[1],
        ]
    }

    /// The linear part is a rotation/reflection, so its inverse is its transpose.
    pub fn to_pdf(self, v: [f32; 2]) -> [f32; 2] {
        let w = [v[0] - self.o[0], v[1] - self.o[1]];
        [
            self.a[0] * w[0] + self.a[1] * w[1],
            self.b[0] * w[0] + self.b[1] * w[1],
        ]
    }

    /// Converts a PDF rect (left, bottom, right, top) to a view-space (min, max) pair.
    pub fn rect_to_view(self, r: [f32; 4]) -> ([f32; 2], [f32; 2]) {
        let p = self.to_view([r[0], r[1]]);
        let q = self.to_view([r[2], r[3]]);
        (
            [p[0].min(q[0]), p[1].min(q[1])],
            [p[0].max(q[0]), p[1].max(q[1])],
        )
    }
}

pub fn page_affine(doc: &PdfDocument, index: usize, rotation: u8) -> Option<Affine> {
    // A huge virtual bitmap keeps pdfium's integer rounding negligible.
    const REF_WIDTH: i32 = 100_000;
    const STEP: f32 = 1000.0;
    let page = doc.pages().get(index as i32).ok()?;
    let config = PdfRenderConfig::new()
        .set_target_width(REF_WIDTH)
        .rotate(rotation_of(rotation), true);
    let device = |x: f32, y: f32| -> Option<[f32; 2]> {
        let (px, py) = page
            .points_to_pixels(PdfPoints::new(x), PdfPoints::new(y), &config)
            .ok()?;
        Some([px as f32, py as f32])
    };
    let d0 = device(0.0, 0.0)?;
    let dx = device(STEP, 0.0)?;
    let dy = device(0.0, STEP)?;
    let ax = [(dx[0] - d0[0]) / STEP, (dx[1] - d0[1]) / STEP];
    let ay = [(dy[0] - d0[0]) / STEP, (dy[1] - d0[1]) / STEP];
    // Device pixels per PDF point; dividing by it gives view coordinates in points.
    let s = ax[0].hypot(ax[1]);
    if s < 1e-6 {
        return None;
    }
    Some(Affine {
        o: [d0[0] / s, d0[1] / s],
        a: [ax[0] / s, ax[1] / s],
        b: [ay[0] / s, ay[1] / s],
    })
}

// ---------------------------------------------------------------------------
// Search
// ---------------------------------------------------------------------------

/// One search hit. Rects are in PDF points: (left, bottom, right, top).
pub struct Match {
    pub page: usize,
    pub rects: Vec<[f32; 4]>,
}

pub fn find_matches(doc: &PdfDocument, page_index: usize, query: &str) -> Vec<Match> {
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
// Text selection
// ---------------------------------------------------------------------------

/// A character position: (page index, character index within the page's text).
pub type CharPos = (usize, usize);

pub fn char_count(doc: &PdfDocument, page_index: usize) -> usize {
    doc.pages()
        .get(page_index as i32)
        .ok()
        .and_then(|p| p.text().ok().map(|t| t.chars().len()))
        .unwrap_or(0)
}

/// The character at (or nearest to, within a generous tolerance) a PDF-space point.
pub fn char_at(doc: &PdfDocument, page_index: usize, p: [f32; 2]) -> Option<usize> {
    let page = doc.pages().get(page_index as i32).ok()?;
    let text = page.text().ok()?;
    let chars = text.chars();
    for tolerance in [2.0, 8.0, 20.0, 50.0] {
        let tol = PdfPoints::new(tolerance);
        if let Some(c) =
            chars.get_char_near_point(PdfPoints::new(p[0]), tol, PdfPoints::new(p[1]), tol)
        {
            return Some(c.index());
        }
    }
    None
}

/// Highlight rectangles (PDF points) for characters `from..=to` of a page, merged per line.
pub fn selection_rects(
    doc: &PdfDocument,
    page_index: usize,
    from: usize,
    to: usize,
) -> Vec<[f32; 4]> {
    let mut rects: Vec<[f32; 4]> = Vec::new();
    let Ok(page) = doc.pages().get(page_index as i32) else {
        return rects;
    };
    let Ok(text) = page.text() else { return rects };
    let count = to.saturating_sub(from).saturating_add(1);
    for ch in text.chars().iter().skip(from).take(count) {
        let Ok(b) = ch.loose_bounds() else { continue };
        let r = [
            b.left().value,
            b.bottom().value,
            b.right().value,
            b.top().value,
        ];
        let (w, h) = (r[2] - r[0], r[3] - r[1]);
        if w <= 0.0 || h <= 0.0 {
            continue; // generated line breaks and the like
        }
        if let Some(last) = rects.last_mut() {
            let min_h = (last[3] - last[1]).min(h);
            let overlap = last[3].min(r[3]) - last[1].max(r[1]);
            let same_line = overlap > 0.5 * min_h;
            if same_line && r[0] >= last[0] - 1.0 && r[0] <= last[2] + h {
                last[0] = last[0].min(r[0]);
                last[1] = last[1].min(r[1]);
                last[2] = last[2].max(r[2]);
                last[3] = last[3].max(r[3]);
                continue;
            }
        }
        rects.push(r);
    }
    rects
}

/// The plain text between two positions (inclusive), in reading order.
pub fn selection_text(doc: &PdfDocument, start: CharPos, end: CharPos) -> String {
    let mut out = String::new();
    for page_index in start.0..=end.0 {
        let Ok(page) = doc.pages().get(page_index as i32) else {
            continue;
        };
        let Ok(text) = page.text() else { continue };
        let from = if page_index == start.0 { start.1 } else { 0 };
        let to = if page_index == end.0 {
            end.1
        } else {
            usize::MAX
        };
        let count = to.saturating_sub(from).saturating_add(1);
        if page_index > start.0 && !out.ends_with('\n') {
            out.push('\n');
        }
        for ch in text.chars().iter().skip(from).take(count) {
            match ch.unicode_char() {
                Some('\r') | None => {}
                Some(c) if c.is_control() && c != '\n' && c != '\t' => {}
                Some(c) => out.push(c),
            }
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Links and the document outline
// ---------------------------------------------------------------------------

/// Where a link or an outline entry leads.
#[derive(Clone, Debug, PartialEq)]
pub enum Target {
    /// A page, and optionally a height on it (PDF points, from the bottom of the page)
    /// that should land at the top of the window.
    Page { page: usize, y: Option<f32> },
    /// A web or mail address that passed [`safe_url`].
    Url(String),
}

/// A clickable area on a page. The rect is in PDF points: (left, bottom, right, top).
pub struct Link {
    pub rect: [f32; 4],
    pub target: Target,
}

/// One line of the outline (the "bookmarks" or table of contents).
pub struct OutlineItem {
    pub title: String,
    pub target: Option<Target>,
    pub children: Vec<OutlineItem>,
}

/// A PDF can ask a viewer to open anything, so only ordinary web and mail links are passed
/// on to Windows. `file:`, `javascript:`, program launches and the like are ignored.
pub fn safe_url(uri: &str) -> Option<String> {
    let uri = uri.trim();
    let lower = uri.to_ascii_lowercase();
    let allowed = ["http://", "https://", "mailto:"]
        .iter()
        .any(|scheme| lower.starts_with(scheme));
    let clean = uri.len() <= 2048 && uri.chars().all(|c| !c.is_control() && c != ' ');
    (allowed && clean).then(|| uri.to_string())
}

fn destination_target(dest: &PdfDestination) -> Option<Target> {
    let page = usize::try_from(dest.page_index().ok()?).ok()?;
    let y = match dest.view_settings() {
        Ok(PdfDestinationViewSettings::SpecificCoordinatesAndZoom(_, y, _))
        | Ok(PdfDestinationViewSettings::FitPageHorizontallyToWindow(y))
        | Ok(PdfDestinationViewSettings::FitBoundsHorizontallyToWindow(y)) => y.map(|v| v.value),
        _ => None,
    };
    Some(Target::Page { page, y })
}

fn action_target(action: &PdfAction) -> Option<Target> {
    if let Some(local) = action.as_local_destination_action() {
        return destination_target(&local.destination().ok()?);
    }
    if let Some(uri) = action.as_uri_action() {
        return safe_url(&uri.uri().ok()?).map(Target::Url);
    }
    None
}

/// Every link on a page that goes somewhere we can follow.
pub fn page_links(doc: &PdfDocument, index: usize) -> Vec<Link> {
    let Ok(page) = doc.pages().get(index as i32) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for link in page.links().iter() {
        let target = match link.action() {
            Some(action) => action_target(&action),
            None => link.destination().and_then(|d| destination_target(&d)),
        };
        let (Some(target), Ok(r)) = (target, link.rect()) else {
            continue;
        };
        let (l, b, rt, t) = (
            r.left().value,
            r.bottom().value,
            r.right().value,
            r.top().value,
        );
        out.push(Link {
            rect: [l.min(rt), b.min(t), l.max(rt), b.max(t)],
            target,
        });
    }
    out
}

/// The document's outline as a tree. Capped so a hostile file can't make it huge.
pub fn outline(doc: &PdfDocument) -> Vec<OutlineItem> {
    const MAX_ITEMS: usize = 5000;
    const MAX_DEPTH: usize = 12;

    fn level(first: Option<PdfBookmark>, depth: usize, budget: &mut usize) -> Vec<OutlineItem> {
        let mut items = Vec::new();
        let mut next = first;
        while let Some(b) = next {
            if *budget == 0 {
                break;
            }
            *budget -= 1;
            let target = match b.action() {
                Some(action) => action_target(&action),
                None => b.destination().and_then(|d| destination_target(&d)),
            };
            let children = if depth < MAX_DEPTH {
                level(b.first_child(), depth + 1, budget)
            } else {
                Vec::new()
            };
            items.push(OutlineItem {
                title: b.title().unwrap_or_default().trim().to_string(),
                target,
                children,
            });
            next = b.next_sibling();
        }
        items
    }

    let mut budget = MAX_ITEMS;
    level(doc.bookmarks().root(), 0, &mut budget)
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// pdfium can be bound once per process and is not thread-safe, so every test takes
    /// this session, which shares one instance and runs the tests one at a time.
    pub struct Session {
        _guard: std::sync::MutexGuard<'static, ()>,
        pub pdfium: &'static Pdfium,
    }

    struct Shared(&'static Pdfium);
    // SAFETY: access is serialised by LOCK; no two threads use pdfium at once.
    unsafe impl Send for Shared {}
    unsafe impl Sync for Shared {}

    pub fn session() -> Session {
        use std::sync::{Mutex, OnceLock};
        static LOCK: Mutex<()> = Mutex::new(());
        static PDFIUM: OnceLock<Shared> = OnceLock::new();
        let guard = LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let shared = PDFIUM.get_or_init(|| {
            let p = bind_pdfium().expect("pdfium library not found");
            Shared(Box::leak(Box::new(p)))
        });
        Session {
            _guard: guard,
            pdfium: shared.0,
        }
    }

    /// Builds an A4 PDF with the given lines of text on each page and returns its path.
    pub fn make_pdf(pdfium: &Pdfium, name: &str, pages: &[&[&str]]) -> PathBuf {
        let mut doc = pdfium.create_new_pdf().unwrap();
        let font = doc.fonts_mut().helvetica();
        for lines in pages {
            let mut page = doc
                .pages_mut()
                .create_page_at_end(PdfPagePaperSize::a4())
                .unwrap();
            for (n, line) in lines.iter().enumerate() {
                page.objects_mut()
                    .create_text_object(
                        PdfPoints::new(72.0),
                        PdfPoints::new(700.0 - 30.0 * n as f32),
                        *line,
                        font,
                        PdfPoints::new(18.0),
                    )
                    .unwrap();
            }
        }
        let path = std::env::temp_dir().join(format!("pdf-reada-{name}.pdf"));
        doc.save_to_file(&path).unwrap();
        path
    }

    #[test]
    fn renders_and_rotates() {
        let s = session();
        let pdfium = s.pdfium;
        let path = make_pdf(pdfium, "render", &[&["Hello"]]);
        let doc = pdfium.load_pdf_from_file(&path, None).unwrap();
        let upright = render_page(&doc, 0, 400, 0).unwrap();
        assert_eq!(upright.width(), 400);
        assert!(upright.height() > upright.width(), "A4 portrait");
        // A4 is 595 x 842 pt: displayed sideways it must be 400 wide and about 283 tall.
        for rot in [1, 3] {
            let img = render_page(&doc, 0, 400, rot).unwrap();
            assert!(
                (img.width() as i32 - 400).abs() <= 2,
                "rotation {rot}: {}",
                img.width()
            );
            assert!(
                (img.height() as i32 - 283).abs() <= 3,
                "rotation {rot}: {}",
                img.height()
            );
        }
        let flipped = render_page(&doc, 0, 400, 2).unwrap();
        assert_eq!((flipped.width(), flipped.height()), (400, upright.height()));
    }

    #[test]
    fn finds_text_case_insensitively_and_reports_geometry() {
        let s = session();
        let pdfium = s.pdfium;
        let path = make_pdf(pdfium, "search", &[&["Alpha beta"], &["gamma BETA delta"]]);
        let doc = pdfium.load_pdf_from_file(&path, None).unwrap();
        let mut hits = find_matches(&doc, 0, "beta");
        hits.extend(find_matches(&doc, 1, "beta"));
        assert_eq!(hits.len(), 2);
        assert_eq!((hits[0].page, hits[1].page), (0, 1));
        let r = hits[0].rects[0];
        assert!(r[0] > 72.0 && r[2] > r[0] && r[3] > r[1], "{r:?}");
        assert!(r[1] > 650.0 && r[3] < 760.0, "{r:?}");
        assert!(find_matches(&doc, 0, "zzz").is_empty());
    }

    #[test]
    fn affine_maps_corners_for_every_rotation_and_round_trips() {
        let s = session();
        let pdfium = s.pdfium;
        let path = make_pdf(pdfium, "affine", &[&["x"]]);
        let doc = pdfium.load_pdf_from_file(&path, None).unwrap();
        let size = doc.pages().page_size(0).unwrap();
        let (w, h) = (size.width().value, size.height().value);
        let near =
            |a: [f32; 2], b: [f32; 2]| (a[0] - b[0]).abs() < 0.2 && (a[1] - b[1]).abs() < 0.2;

        let a0 = page_affine(&doc, 0, 0).unwrap();
        assert!(
            near(a0.to_view([0.0, 0.0]), [0.0, h]),
            "bottom-left -> bottom-left"
        );
        assert!(near(a0.to_view([w, h]), [w, 0.0]), "top-right -> top-right");

        // One clockwise quarter turn: the PDF's top-left ends up top-right.
        let a1 = page_affine(&doc, 0, 1).unwrap();
        assert!(
            near(a1.to_view([0.0, h]), [h, 0.0]),
            "{:?}",
            a1.to_view([0.0, h])
        );
        assert!(near(a1.to_view([0.0, 0.0]), [0.0, 0.0]));

        for rot in 0..4 {
            let a = page_affine(&doc, 0, rot).unwrap();
            let p = [123.0, 456.0];
            assert!(
                near(a.to_pdf(a.to_view(p)), p),
                "round trip, rotation {rot}"
            );
        }
    }

    #[test]
    fn hit_testing_and_copying_text() {
        let s = session();
        let pdfium = s.pdfium;
        let path = make_pdf(pdfium, "select", &[&["Alpha beta", "second line"]]);
        let doc = pdfium.load_pdf_from_file(&path, None).unwrap();

        // The "A" of "Alpha" sits just right of x=72 and just above the 700pt baseline.
        let idx = char_at(&doc, 0, [74.0, 706.0]).expect("a character under the pointer");
        assert_eq!(selection_text(&doc, (0, idx), (0, idx)), "A");

        let last = char_count(&doc, 0) - 1;
        let all = selection_text(&doc, (0, 0), (0, last));
        assert!(all.starts_with("Alpha beta"), "{all:?}");
        assert!(all.contains('\n'), "lines are separated: {all:?}");
        assert!(all.trim_end().ends_with("second line"), "{all:?}");

        // Highlights merge into one rectangle per line.
        let rects = selection_rects(&doc, 0, 0, usize::MAX);
        assert_eq!(rects.len(), 2, "{rects:?}");
        assert!(
            rects[0][3] > rects[1][3],
            "first line is higher on the page"
        );
    }

    #[test]
    fn respects_the_documents_no_printing_setting() {
        let s = session();
        let dir = env!("CARGO_MANIFEST_DIR");
        let locked = s
            .pdfium
            .load_pdf_from_file(&format!("{dir}/tests/fixtures/no-print.pdf"), None)
            .unwrap();
        assert!(!may_print(&locked), "AES-128 fixture forbids printing");
        let open = s
            .pdfium
            .load_pdf_from_file(
                &format!("{dir}/tests/fixtures/encrypted.pdf"),
                Some("secret"),
            )
            .unwrap();
        assert!(may_print(&open), "encrypted but printing allowed");
        let plain = make_pdf(s.pdfium, "may-print", &[&["x"]]);
        assert!(may_print(
            &s.pdfium.load_pdf_from_file(&plain, None).unwrap()
        ));
    }

    #[test]
    fn selection_can_span_pages() {
        let s = session();
        let pdfium = s.pdfium;
        let path = make_pdf(pdfium, "span", &[&["one"], &["two"]]);
        let doc = pdfium.load_pdf_from_file(&path, None).unwrap();
        let last = char_count(&doc, 1) - 1;
        let text = selection_text(&doc, (0, 0), (1, last));
        assert!(text.starts_with("one"), "{text:?}");
        assert!(text.trim_end().ends_with("two"), "{text:?}");
    }

    #[test]
    fn only_ordinary_links_are_followed() {
        assert_eq!(
            safe_url("https://example.com/a?b=1").as_deref(),
            Some("https://example.com/a?b=1")
        );
        assert_eq!(
            safe_url("HTTP://EXAMPLE.COM").as_deref(),
            Some("HTTP://EXAMPLE.COM")
        );
        assert_eq!(
            safe_url(" mailto:me@example.com ").as_deref(),
            Some("mailto:me@example.com")
        );
        for bad in [
            "javascript:alert(1)",
            "file:///C:/Windows/System32/calc.exe",
            "C:\\Windows\\System32\\cmd.exe",
            "ftp://example.com",
            "https://exa mple.com",
            "https://example.com/\nnext",
            "",
        ] {
            assert_eq!(safe_url(bad), None, "{bad:?} should be refused");
        }
        assert_eq!(
            safe_url(&format!("https://example.com/{}", "a".repeat(3000))),
            None
        );
    }

    #[test]
    fn reads_links_and_the_outline() {
        let s = session();
        let path =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/links.pdf");
        let doc = s.pdfium.load_pdf_from_file(&path, None).unwrap();

        // Page 1 has a web link, a link to page 3 and a `javascript:` link that is dropped.
        let links = page_links(&doc, 0);
        assert_eq!(links.len(), 2);
        assert_eq!(
            links[0].target,
            Target::Url("https://example.com/docs".into())
        );
        assert_eq!(links[0].rect, [72.0, 695.0, 250.0, 715.0]);
        assert!(matches!(links[1].target, Target::Page { page: 2, .. }));
        assert!(page_links(&doc, 1).is_empty());
        assert!(page_links(&doc, 99).is_empty());

        let tree = outline(&doc);
        assert_eq!(tree.len(), 2);
        assert_eq!(tree[0].title, "Chapter 1");
        assert!(matches!(tree[0].target, Some(Target::Page { page: 0, .. })));
        assert_eq!(tree[0].children.len(), 1);
        assert_eq!(tree[0].children[0].title, "Section 1.1");
        // That entry points 500 points up page 2.
        assert_eq!(
            tree[0].children[0].target,
            Some(Target::Page {
                page: 1,
                y: Some(500.0)
            })
        );
        assert_eq!(tree[1].title, "Chapter 2");
        assert!(tree[1].children.is_empty());

        // Documents without an outline or links are simply empty.
        let plain = make_pdf(s.pdfium, "plain", &[&["x"]]);
        let doc = s.pdfium.load_pdf_from_file(&plain, None).unwrap();
        assert!(outline(&doc).is_empty());
        assert!(page_links(&doc, 0).is_empty());
    }

    #[test]
    fn password_protected_documents() {
        let path = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/encrypted.pdf");
        let s = session();
        let pdfium = s.pdfium;
        let Err(err) = pdfium.load_pdf_from_file(path, None) else {
            panic!("needs a password")
        };
        assert!(is_password_error(&err), "{err:?}");
        let Err(err) = pdfium.load_pdf_from_file(path, Some("wrong")) else {
            panic!("wrong password accepted")
        };
        assert!(is_password_error(&err), "{err:?}");
        let doc = pdfium.load_pdf_from_file(path, Some("secret")).unwrap();
        assert_eq!(doc.pages().len(), 1);
    }
}
