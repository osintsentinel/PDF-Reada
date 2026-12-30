//! The About box: what this is, which versions are running, and who to thank.

use eframe::egui::{self, Vec2};
use std::path::{Path, PathBuf};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const PROJECT_URL: &str = "https://github.com/osintsentinel/PDF-Reada";
/// Width of the box's contents, and the size of its icon, in points.
const WIDTH: f32 = 420.0;
const ICON: f32 = 72.0;

/// What the box shows. Gathered when it opens, so nothing is read before it's wanted.
pub struct About {
    icon: Option<egui::TextureHandle>,
    pdfium_version: Option<String>,
    /// Licence files shipped beside the program; `None` if this copy hasn't got them.
    notices: Option<PathBuf>,
    pdfium_licences: Option<PathBuf>,
    copied: bool,
}

/// Turns pdfium-binaries' `VERSION` file (`MAJOR=1`, `MINOR=2`, ...) into `1.2.3.4`.
fn parse_pdfium_version(text: &str) -> Option<String> {
    let part = |key: &str| {
        text.lines()
            .filter_map(|line| line.trim().split_once('='))
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.trim())
            .filter(|v| !v.is_empty() && v.bytes().all(|b| b.is_ascii_digit()))
    };
    Some(format!(
        "{}.{}.{}.{}",
        part("MAJOR")?,
        part("MINOR")?,
        part("BUILD")?,
        part("PATCH")?
    ))
}

/// The version file sits with the licences in a release, and one folder above the
/// library in an unpacked pdfium download (the development layout).
fn pdfium_version(app_dir: Option<&Path>) -> Option<String> {
    let shipped = app_dir.map(|d| d.join("licenses/pdfium/VERSION.txt"));
    let development = std::env::var_os("PDFIUM_DYNAMIC_LIB_PATH")
        .and_then(|d| Path::new(&d).parent().map(|p| p.join("VERSION")));
    [shipped, development]
        .into_iter()
        .flatten()
        .find_map(|path| parse_pdfium_version(&std::fs::read_to_string(path).ok()?))
}

#[cfg(windows)]
fn system() -> String {
    use windows_sys::Wdk::System::SystemServices::RtlGetVersion;
    use windows_sys::Win32::System::SystemInformation::OSVERSIONINFOW;
    // SAFETY: an all-zero OSVERSIONINFOW is valid, and we set its size as required.
    let mut info: OSVERSIONINFOW = unsafe { std::mem::zeroed() };
    info.dwOSVersionInfoSize = std::mem::size_of::<OSVERSIONINFOW>() as u32;
    // SAFETY: `info` is a properly sized, writable structure.
    if unsafe { RtlGetVersion(&mut info) } != 0 {
        return format!("Windows ({})", std::env::consts::ARCH);
    }
    // Windows 11 still calls itself 10.0; only the build number tells them apart.
    let name = if info.dwBuildNumber >= 22000 {
        "11"
    } else {
        "10 or earlier"
    };
    format!(
        "Windows {name}, build {} ({})",
        info.dwBuildNumber,
        std::env::consts::ARCH
    )
}

#[cfg(not(windows))]
fn system() -> String {
    format!("{} ({})", std::env::consts::OS, std::env::consts::ARCH)
}

/// The lines to paste into a bug report. Deliberately nothing about the user or their files.
fn details(pdfium_version: Option<&str>) -> String {
    format!(
        "PDF-Reada {VERSION}\npdfium {}\n{}",
        pdfium_version.unwrap_or("version unknown"),
        system()
    )
}

impl About {
    pub fn new(ctx: &egui::Context) -> Self {
        let dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_path_buf));
        let beside = |name: &str| dir.as_ref().map(|d| d.join(name)).filter(|p| p.exists());
        let icon = crate::window_icon().and_then(|i| {
            let full = image::RgbaImage::from_raw(i.width, i.height, i.rgba)?;
            let small =
                image::imageops::resize(&full, 144, 144, image::imageops::FilterType::Triangle);
            let pixels = egui::ColorImage::from_rgba_unmultiplied([144, 144], small.as_raw());
            Some(ctx.load_texture("about-icon", pixels, Default::default()))
        });
        Self {
            icon,
            pdfium_version: pdfium_version(dir.as_deref()),
            notices: beside("THIRD_PARTY_NOTICES.txt"),
            pdfium_licences: beside("licenses"),
            copied: false,
        }
    }

    /// Draws the box. Returns false once it has been closed; `open` gets a web address or
    /// file the user asked to see.
    pub fn show(&mut self, ctx: &egui::Context, open: &mut Option<String>) -> bool {
        let mut close = false;
        let frame = egui::Frame::window(&ctx.style()).inner_margin(24);
        egui::Window::new("About PDF-Reada")
            .title_bar(false)
            .resizable(false)
            .frame(frame)
            .anchor(egui::Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_width(WIDTH);
                self.header(ui);
                ui.add_space(14.0);
                ui.separator();
                ui.add_space(10.0);
                self.facts(ui, open);
                ui.add_space(10.0);
                ui.separator();
                ui.add_space(8.0);
                ui.vertical_centered(|ui| {
                    ui.label(
                        egui::RichText::new(
                            "Thank you to the authors of PDFium, egui and the other libraries \
                             this is built on. Provided “as is”, without warranty of any kind.",
                        )
                        .small()
                        .weak(),
                    );
                });
                ui.add_space(16.0);
                close = self.buttons(ui);
            });
        !close && !ctx.input(|i| i.key_pressed(egui::Key::Escape))
    }

    fn header(&self, ui: &mut egui::Ui) {
        ui.vertical_centered(|ui| {
            if let Some(icon) = &self.icon {
                ui.image((icon.id(), Vec2::splat(ICON)));
                ui.add_space(6.0);
            }
            ui.label(egui::RichText::new("PDF-Reada").size(24.0).strong());
            ui.label(egui::RichText::new(format!("Version {VERSION}")).weak());
            ui.add_space(8.0);
            ui.label("A small, open source PDF viewer for Windows.");
            ui.label("No network code, no telemetry, no tracking.");
        });
    }

    /// The details, as a table: what on the left, the answer on the right.
    fn facts(&self, ui: &mut egui::Ui, open: &mut Option<String>) {
        egui::Grid::new("about-facts")
            .num_columns(2)
            .spacing(Vec2::new(20.0, 8.0))
            .show(ui, |ui| {
                let name = |ui: &mut egui::Ui, text: &str| {
                    ui.label(egui::RichText::new(text).weak());
                };

                name(ui, "Licence");
                ui.label("MIT © 2026 PDF-Reada contributors");
                ui.end_row();

                name(ui, "PDF engine");
                ui.label(format!(
                    "pdfium {}",
                    self.pdfium_version
                        .as_deref()
                        .unwrap_or("(version unknown)")
                ));
                ui.end_row();

                name(ui, "");
                ui.label("BSD-3-Clause / Apache-2.0, built by pdfium-binaries");
                ui.end_row();

                name(ui, "Licence files");
                ui.horizontal(|ui| {
                    for (label, path) in [
                        ("Third-party notices", &self.notices),
                        ("Licences folder", &self.pdfium_licences),
                    ] {
                        if ui
                            .add_enabled(path.is_some(), egui::Link::new(label))
                            .on_disabled_hover_text("Not found beside the program")
                            .clicked()
                        {
                            *open = path.as_ref().map(|p| p.display().to_string());
                        }
                        ui.add_space(6.0);
                    }
                });
                ui.end_row();

                name(ui, "Project");
                if ui
                    .link("Updates and bug reports")
                    .on_hover_text(PROJECT_URL)
                    .clicked()
                {
                    *open = Some(PROJECT_URL.into());
                }
                ui.end_row();
            });
    }

    /// "Copy details" on the left, "Close" on the right. Returns true for Close.
    fn buttons(&mut self, ui: &mut egui::Ui) -> bool {
        let mut close = false;
        ui.horizontal(|ui| {
            // The toolbar's buttons are flat; in a dialog they should look like buttons.
            let v = ui.visuals_mut();
            v.widgets.inactive.weak_bg_fill = v.widgets.inactive.bg_fill;
            let size = Vec2::new(110.0, 30.0);
            let label = if self.copied {
                "Copied ✔"
            } else {
                "Copy details"
            };
            if ui
                .add(egui::Button::new(label).min_size(size))
                .on_hover_text("Versions of PDF-Reada, pdfium and Windows")
                .clicked()
            {
                ui.ctx().copy_text(details(self.pdfium_version.as_deref()));
                self.copied = true;
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let v = ui.visuals_mut();
                v.widgets.inactive.weak_bg_fill = v.selection.bg_fill;
                v.widgets.hovered.weak_bg_fill = v.selection.bg_fill.gamma_multiply(0.85);
                v.widgets.active.weak_bg_fill = v.selection.bg_fill.gamma_multiply(0.7);
                let ink = v.selection.stroke.color;
                let text = egui::RichText::new("Close").color(ink);
                close = ui.add(egui::Button::new(text).min_size(size)).clicked();
            });
        });
        close
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_the_pdfium_version_file() {
        let text = "MAJOR=141\r\nMINOR=0\r\nBUILD=7390\r\nPATCH=0\r\n";
        assert_eq!(parse_pdfium_version(text).as_deref(), Some("141.0.7390.0"));
        assert_eq!(parse_pdfium_version("MAJOR=141\nMINOR=0\n"), None);
        assert_eq!(
            parse_pdfium_version("MAJOR=x\nMINOR=0\nBUILD=1\nPATCH=0"),
            None
        );
    }

    #[test]
    fn copied_details_name_both_versions() {
        let text = details(Some("1.2.3.4"));
        assert!(text.contains(&format!("PDF-Reada {VERSION}")));
        assert!(text.contains("pdfium 1.2.3.4"));
    }
}
