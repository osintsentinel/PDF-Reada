//! Printing.
//!
//! Pages are rendered by pdfium and sent to the printer through GDI, one page per call
//! to [`Job::step`], so the window stays responsive while a long document prints.
//! The maths (which pages, in what order, and where each lands on the paper) is portable
//! and unit-tested; the Windows print dialog and GDI calls live in `win`.

// The portable maths is only called from the Windows code (and the tests).
#![cfg_attr(not(windows), allow(dead_code))]

/// Where a page lands on the paper, in device pixels.
#[derive(Debug, PartialEq, Eq, Clone, Copy)]
pub struct Placement {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    /// The page had to be turned a quarter to fit the paper better.
    pub turned: bool,
}

/// Scale a page of `page_pt` points onto a printable `area_px` at `dpi`: never enlarged,
/// shrunk to fit when too big, centred, and turned a quarter if that makes it bigger.
pub fn placement(page_pt: (f32, f32), area_px: (i32, i32), dpi: (i32, i32)) -> Placement {
    let try_fit = |(pw, ph): (f32, f32), turned: bool| {
        let (nat_w, nat_h) = (pw * dpi.0 as f32 / 72.0, ph * dpi.1 as f32 / 72.0);
        let f = (area_px.0 as f32 / nat_w)
            .min(area_px.1 as f32 / nat_h)
            .min(1.0);
        let (w, h) = ((nat_w * f).round() as i32, (nat_h * f).round() as i32);
        (
            f,
            Placement {
                x: (area_px.0 - w) / 2,
                y: (area_px.1 - h) / 2,
                w: w.max(1),
                h: h.max(1),
                turned,
            },
        )
    };
    let (upright_f, upright) = try_fit(page_pt, false);
    let (turned_f, turned) = try_fit((page_pt.1, page_pt.0), true);
    // Only turn the page when it is clearly better, so square-ish pages stay put.
    if turned_f > upright_f * 1.05 {
        turned
    } else {
        upright
    }
}

/// Printers can be 600 or 1200 dpi; rendering the page that large only wastes memory.
pub const MAX_RENDER_DPI: i32 = 300;

/// The width to render a page at: its printed width, capped at [`MAX_RENDER_DPI`].
pub fn render_width(printed_w: i32, device_dpi_x: i32) -> i32 {
    if device_dpi_x <= MAX_RENDER_DPI {
        printed_w
    } else {
        (printed_w as f32 * MAX_RENDER_DPI as f32 / device_dpi_x as f32).round() as i32
    }
    .max(1)
}

/// The 0-based pages to send, in order, for the chosen range and number of copies.
pub fn page_sequence(first: usize, last: usize, copies: u32, collate: bool) -> Vec<usize> {
    let pages: Vec<usize> = (first..=last).collect();
    let copies = copies.max(1) as usize;
    if collate {
        pages.repeat(copies)
    } else {
        pages
            .iter()
            .flat_map(|&p| std::iter::repeat_n(p, copies))
            .collect()
    }
}

#[cfg(windows)]
pub use win::{start, Job};

#[cfg(not(windows))]
pub use other::{start, Job};

#[cfg(not(windows))]
mod other {
    use pdfium_render::prelude::PdfDocument;

    pub struct Job;

    impl Job {
        pub fn progress(&self) -> (usize, usize) {
            (0, 0)
        }
        pub fn step(&mut self, _: &PdfDocument, _: &[(f32, f32)]) -> Result<bool, String> {
            Ok(true)
        }
    }

    pub fn start(_: Option<isize>, _: &str, _: usize, _: u8) -> Result<Option<Job>, String> {
        Err("Printing is only available on Windows.".into())
    }
}

#[cfg(windows)]
mod win {
    use super::{page_sequence, placement, render_width};
    use crate::pdf;
    use pdfium_render::prelude::PdfDocument;
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::path::Path;
    use std::ptr::{null, null_mut};
    use windows_sys::Win32::Foundation::{GlobalFree, HWND};
    use windows_sys::Win32::Graphics::Gdi::{
        DeleteDC, GetDeviceCaps, SetStretchBltMode, StretchDIBits, BITMAPINFO, BITMAPINFOHEADER,
        BI_RGB, DIB_RGB_COLORS, HALFTONE, HDC, HORZRES, LOGPIXELSX, LOGPIXELSY, SRCCOPY, VERTRES,
    };
    use windows_sys::Win32::Storage::Xps::{
        AbortDoc, EndDoc, EndPage, StartDocW, StartPage, DOCINFOW,
    };
    use windows_sys::Win32::UI::Controls::Dialogs::{
        CommDlgExtendedError, PrintDlgW, PD_COLLATE, PD_NOSELECTION, PD_PAGENUMS, PD_RETURNDC,
        PRINTDLGW,
    };

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// A print job in progress. Dropping it before it finishes cancels it.
    pub struct Job {
        hdc: HDC,
        sequence: Vec<usize>,
        next: usize,
        area: (i32, i32),
        dpi: (i32, i32),
        rotation: u8,
        open: bool,
    }

    impl Job {
        fn begin(
            hdc: HDC,
            doc_name: &str,
            output: Option<&Path>,
            sequence: Vec<usize>,
            rotation: u8,
        ) -> Result<Job, String> {
            let name = wide(doc_name);
            let out = output.map(|p| wide(&p.to_string_lossy()));
            let info = DOCINFOW {
                cbSize: size_of::<DOCINFOW>() as i32,
                lpszDocName: name.as_ptr(),
                lpszOutput: out.as_ref().map_or(null(), |o| o.as_ptr()),
                lpszDatatype: null(),
                fwType: 0,
            };
            // SAFETY: `hdc` is a valid printer DC and `info` outlives the call.
            let ok = unsafe { StartDocW(hdc, &info) };
            if ok <= 0 {
                unsafe { DeleteDC(hdc) };
                return Err("The printer would not start the job.".into());
            }
            // SAFETY: querying capabilities of a valid DC.
            let (area, dpi) = unsafe {
                (
                    (
                        GetDeviceCaps(hdc, HORZRES as i32),
                        GetDeviceCaps(hdc, VERTRES as i32),
                    ),
                    (
                        GetDeviceCaps(hdc, LOGPIXELSX as i32),
                        GetDeviceCaps(hdc, LOGPIXELSY as i32),
                    ),
                )
            };
            Ok(Job {
                hdc,
                sequence,
                next: 0,
                area,
                dpi,
                rotation,
                open: true,
            })
        }

        /// (pages sent, pages in total)
        pub fn progress(&self) -> (usize, usize) {
            (self.next, self.sequence.len())
        }

        /// Sends the next page. Returns `true` once the whole job has been sent.
        /// `sizes` are the pages' sizes in points before the view rotation.
        pub fn step(&mut self, doc: &PdfDocument, sizes: &[(f32, f32)]) -> Result<bool, String> {
            if self.next >= self.sequence.len() {
                self.finish();
                return Ok(true);
            }
            let index = self.sequence[self.next];
            let (w, h) = sizes.get(index).copied().ok_or("Page out of range.")?;
            let (vw, vh) = if self.rotation % 2 == 1 {
                (h, w)
            } else {
                (w, h)
            };
            let place = placement((vw, vh), self.area, self.dpi);
            let rotation = if place.turned {
                (self.rotation + 1) % 4
            } else {
                self.rotation
            };
            let width = render_width(place.w, self.dpi.0);
            let image = pdf::render_page(doc, index, width as u32, rotation)
                .map_err(|e| format!("Could not render page {}: {e}", index + 1))?;
            // GDI wants BGRA, top-down.
            let (iw, ih) = (image.width() as i32, image.height() as i32);
            let mut bgra = image.into_raw();
            for px in bgra.chunks_exact_mut(4) {
                px.swap(0, 2);
            }
            let mut info: BITMAPINFO = unsafe { zeroed() };
            info.bmiHeader = BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: iw,
                biHeight: -ih,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB,
                ..unsafe { zeroed() }
            };
            // SAFETY: the DC is valid for the life of the job and `bgra` holds iw*ih
            // 32-bit pixels, as described by `info`.
            let drawn = unsafe {
                if StartPage(self.hdc) <= 0 {
                    return Err("The printer would not start a page.".into());
                }
                SetStretchBltMode(self.hdc, HALFTONE);
                let lines = StretchDIBits(
                    self.hdc,
                    place.x,
                    place.y,
                    place.w,
                    place.h,
                    0,
                    0,
                    iw,
                    ih,
                    bgra.as_ptr() as *const c_void,
                    &info,
                    DIB_RGB_COLORS,
                    SRCCOPY,
                );
                let ended = EndPage(self.hdc);
                lines > 0 && ended > 0
            };
            if !drawn {
                return Err(format!("Could not print page {}.", index + 1));
            }
            self.next += 1;
            if self.next >= self.sequence.len() {
                self.finish();
                return Ok(true);
            }
            Ok(false)
        }

        fn finish(&mut self) {
            if self.open {
                // SAFETY: the document was started on this DC.
                unsafe { EndDoc(self.hdc) };
                self.open = false;
            }
        }
    }

    impl Drop for Job {
        fn drop(&mut self) {
            // SAFETY: the DC is ours; abort anything unfinished, then release it.
            unsafe {
                if self.open {
                    AbortDoc(self.hdc);
                }
                DeleteDC(self.hdc);
            }
        }
    }

    /// Shows the Windows print dialog. `Ok(None)` means the user cancelled.
    pub fn start(
        owner: Option<isize>,
        doc_name: &str,
        page_count: usize,
        rotation: u8,
    ) -> Result<Option<Job>, String> {
        let last_page = page_count.clamp(1, u16::MAX as usize) as u16;
        // SAFETY: PRINTDLGW is plain data; all-zero is its documented starting state.
        let mut pd: PRINTDLGW = unsafe { zeroed() };
        pd.lStructSize = size_of::<PRINTDLGW>() as u32;
        pd.hwndOwner = owner.map_or(null_mut(), |h| h as HWND);
        pd.Flags = PD_RETURNDC | PD_NOSELECTION;
        pd.nMinPage = 1;
        pd.nMaxPage = last_page;
        pd.nFromPage = 1;
        pd.nToPage = last_page;
        pd.nCopies = 1;
        // SAFETY: `pd` is correctly initialised and outlives the call.
        let accepted = unsafe { PrintDlgW(&mut pd) };
        if accepted == 0 {
            return match unsafe { CommDlgExtendedError() } {
                0 => Ok(None),
                code => Err(format!("The print dialog failed (error {code:#x}).")),
            };
        }
        // SAFETY: the dialog allocated these; we are done with them.
        unsafe {
            if !pd.hDevMode.is_null() {
                GlobalFree(pd.hDevMode);
            }
            if !pd.hDevNames.is_null() {
                GlobalFree(pd.hDevNames);
            }
        }
        let (first, last) = if pd.Flags & PD_PAGENUMS != 0 {
            (pd.nFromPage as usize, pd.nToPage as usize)
        } else {
            (1, page_count)
        };
        let (first, last) = (first.clamp(1, page_count), last.clamp(1, page_count));
        let sequence = page_sequence(
            first.min(last) - 1,
            first.max(last) - 1,
            pd.nCopies as u32,
            pd.Flags & PD_COLLATE != 0,
        );
        Job::begin(pd.hDC, doc_name, None, sequence, rotation).map(Some)
    }

    /// Opens a named printer without any dialog. Used by tests, with "Microsoft Print to PDF".
    #[cfg(test)]
    pub fn open_printer(
        printer: &str,
        doc_name: &str,
        output: &Path,
        sequence: Vec<usize>,
        rotation: u8,
    ) -> Result<Job, String> {
        let (driver, name) = (wide("WINSPOOL"), wide(printer));
        // SAFETY: both strings are NUL-terminated and outlive the call.
        let hdc = unsafe {
            windows_sys::Win32::Graphics::Gdi::CreateDCW(
                driver.as_ptr(),
                name.as_ptr(),
                null(),
                null(),
            )
        };
        if hdc.is_null() {
            return Err(format!("Printer '{printer}' is not installed."));
        }
        Job::begin(hdc, doc_name, Some(output), sequence, rotation)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a4_page_on_a_slightly_smaller_printable_area_shrinks_a_little_and_centres() {
        // 595 x 842 pt at 600 dpi is 4958 x 7017 px; printable area is a bit smaller.
        let p = placement((595.0, 842.0), (4800, 6900), (600, 600));
        assert!(!p.turned);
        assert!(p.w < 4958 && p.w > 4700, "{p:?}");
        assert!(p.h <= 6900, "{p:?}");
        assert_eq!(p.x, (4800 - p.w) / 2);
        assert_eq!(p.y, (6900 - p.h) / 2);
    }

    #[test]
    fn small_pages_are_not_enlarged() {
        // A5 on A4 paper stays A5-sized, centred.
        let p = placement((420.0, 595.0), (2480, 3508), (300, 300));
        assert_eq!((p.w, p.h), (1750, 2479));
        assert!(p.x > 0 && p.y > 0);
    }

    #[test]
    fn landscape_pages_turn_to_fill_portrait_paper() {
        let p = placement((842.0, 595.0), (2400, 3400), (300, 300));
        assert!(p.turned, "{p:?}");
        assert!(p.w < p.h, "turned page is portrait: {p:?}");
        // Without turning, an A4 landscape page would only be ~2400 wide.
        assert!(p.h > 3000, "{p:?}");
    }

    #[test]
    fn near_square_pages_are_left_alone() {
        let p = placement((600.0, 590.0), (2480, 3508), (300, 300));
        assert!(!p.turned);
    }

    #[test]
    fn render_resolution_is_capped_at_300_dpi() {
        assert_eq!(render_width(2480, 300), 2480);
        assert_eq!(render_width(2480, 150), 2480);
        assert_eq!(render_width(4960, 600), 2480);
        assert_eq!(render_width(0, 600), 1);
    }

    #[test]
    fn page_ranges_copies_and_collation() {
        assert_eq!(page_sequence(2, 4, 1, false), vec![2, 3, 4]);
        assert_eq!(page_sequence(0, 1, 2, true), vec![0, 1, 0, 1]);
        assert_eq!(page_sequence(0, 1, 2, false), vec![0, 0, 1, 1]);
        assert_eq!(
            page_sequence(5, 5, 0, true),
            vec![5],
            "zero copies prints one"
        );
    }

    /// Prints through the real Windows print system into a PDF file and reads it back.
    /// Needs the "Microsoft Print to PDF" printer, so it only runs when asked (CI sets
    /// PDFREADA_PRINT_TEST=1) and says clearly if the printer is missing.
    #[cfg(windows)]
    #[test]
    fn prints_to_microsoft_print_to_pdf() {
        if std::env::var_os("PDFREADA_PRINT_TEST").is_none() {
            return;
        }
        use crate::pdf::tests::{make_pdf, session};
        let s = session();
        let path = make_pdf(s.pdfium, "print-src", &[&["one"], &["two"], &["three"]]);
        let doc = s.pdfium.load_pdf_from_file(&path, None).unwrap();
        let sizes: Vec<(f32, f32)> = doc
            .pages()
            .page_sizes()
            .unwrap()
            .iter()
            .map(|r| (r.width().value, r.height().value))
            .collect();
        let out = std::env::temp_dir().join("pdf-reada-printed.pdf");
        let _ = std::fs::remove_file(&out);
        let mut job = match win::open_printer(
            "Microsoft Print to PDF",
            "test",
            &out,
            page_sequence(0, 2, 1, true),
            0,
        ) {
            Ok(job) => job,
            Err(e) => {
                println!("::warning title=Print test skipped::{e}");
                return;
            }
        };
        while !job.step(&doc, &sizes).expect("printing a page") {}
        drop(job);
        let printed = s
            .pdfium
            .load_pdf_from_file(&out, None)
            .expect("printed file opens");
        assert_eq!(printed.pages().len(), 3);
        println!("::notice title=Print test::printed 3 pages through Microsoft Print to PDF");
    }
}
