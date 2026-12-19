//! Look and feel: Windows 11-style colours, rounding and spacing, set in code so it costs
//! no bytes of assets. On Windows the system's Segoe UI is used for text (read from the
//! Fonts folder at start-up, never bundled); elsewhere egui's own font stays.

use eframe::egui::{self, Color32, CornerRadius, Stroke, TextStyle, Theme, Vec2};

pub fn install(ctx: &egui::Context) {
    use_system_font(ctx);
    ctx.all_styles_mut(|style| {
        let s = &mut style.spacing;
        s.button_padding = Vec2::new(10.0, 4.0);
        s.interact_size.y = 28.0;
        s.item_spacing = Vec2::new(8.0, 6.0);
        s.menu_margin = egui::Margin::same(6);
        for (text, size) in [
            (TextStyle::Small, 12.0),
            (TextStyle::Body, 14.0),
            (TextStyle::Button, 14.0),
            (TextStyle::Heading, 18.0),
            (TextStyle::Monospace, 13.0),
        ] {
            if let Some(f) = style.text_styles.get_mut(&text) {
                f.size = size;
            }
        }
        let v = &mut style.visuals;
        let small = CornerRadius::same(4);
        for w in [
            &mut v.widgets.noninteractive,
            &mut v.widgets.inactive,
            &mut v.widgets.hovered,
            &mut v.widgets.active,
            &mut v.widgets.open,
        ] {
            w.corner_radius = small;
            w.expansion = 0.0;
        }
        v.window_corner_radius = CornerRadius::same(8);
        v.menu_corner_radius = CornerRadius::same(6);
        v.window_stroke = Stroke::new(1.0_f32, Color32::from_gray(128).gamma_multiply(0.35));
        v.window_shadow.blur = 24;
        v.window_shadow.spread = 0;
        v.popup_shadow = v.window_shadow;
        // Flat buttons: no fill or outline until you point at them.
        v.widgets.inactive.weak_bg_fill = Color32::TRANSPARENT;
        v.widgets.inactive.bg_stroke = Stroke::NONE;
        v.widgets.hovered.bg_stroke = Stroke::NONE;
        v.widgets.active.bg_stroke = Stroke::NONE;
        v.striped = false;
    });
    ctx.style_mut_of(Theme::Dark, |s| palette(&mut s.visuals, true));
    ctx.style_mut_of(Theme::Light, |s| palette(&mut s.visuals, false));
}

fn rgb(hex: u32) -> Color32 {
    Color32::from_rgb((hex >> 16) as u8, (hex >> 8) as u8, hex as u8)
}

fn palette(v: &mut egui::Visuals, dark: bool) {
    let (panel, window, field, text, strong, hover, press, accent, on_accent) = if dark {
        (
            0x2B2B2B, 0x2B2B2B, 0x1F1F1F, 0xD8D8D8, 0xFFFFFF, 0x3C3C3C, 0x474747, 0x60CDFF,
            0x000000,
        )
    } else {
        (
            0xF3F3F3, 0xFBFBFB, 0xFFFFFF, 0x3A3A3A, 0x000000, 0xE5E5E5, 0xD6D6D6, 0x0067C0,
            0xFFFFFF,
        )
    };
    v.panel_fill = rgb(panel);
    v.window_fill = rgb(window);
    v.extreme_bg_color = rgb(field);
    v.faint_bg_color = rgb(hover);
    v.override_text_color = None;
    v.widgets.noninteractive.bg_fill = rgb(panel);
    v.widgets.noninteractive.fg_stroke = Stroke::new(1.0_f32, rgb(text));
    v.widgets.noninteractive.bg_stroke = Stroke::new(1.0_f32, rgb(hover));
    v.widgets.inactive.bg_fill = rgb(hover);
    v.widgets.inactive.fg_stroke = Stroke::new(1.0_f32, rgb(text));
    v.widgets.hovered.bg_fill = rgb(hover);
    v.widgets.hovered.weak_bg_fill = rgb(hover);
    v.widgets.hovered.fg_stroke = Stroke::new(1.0_f32, rgb(strong));
    v.widgets.active.bg_fill = rgb(press);
    v.widgets.active.weak_bg_fill = rgb(press);
    v.widgets.active.fg_stroke = Stroke::new(1.0_f32, rgb(strong));
    v.widgets.open.weak_bg_fill = rgb(hover);
    v.selection.bg_fill = rgb(accent);
    v.selection.stroke = Stroke::new(1.0_f32, rgb(on_accent));
    v.hyperlink_color = rgb(accent);
}

/// The darker band behind the tabs.
pub fn strip_fill(v: &egui::Visuals) -> Color32 {
    if v.dark_mode {
        rgb(0x1F1F1F)
    } else {
        rgb(0xE3E3E3)
    }
}

/// The backdrop the pages sit on.
pub fn document_fill(v: &egui::Visuals) -> Color32 {
    if v.dark_mode {
        rgb(0x3A3A3A)
    } else {
        rgb(0xD9D9D9)
    }
}

#[cfg(windows)]
fn use_system_font(ctx: &egui::Context) {
    use std::sync::Arc;
    let dir = std::env::var_os("WINDIR").unwrap_or_else(|| r"C:\Windows".into());
    let path = std::path::Path::new(&dir).join("Fonts").join("segoeui.ttf");
    let Ok(bytes) = std::fs::read(path) else {
        return; // keep egui's built-in font
    };
    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "Segoe UI".into(),
        Arc::new(egui::FontData::from_owned(bytes)),
    );
    if let Some(family) = fonts.families.get_mut(&egui::FontFamily::Proportional) {
        family.insert(0, "Segoe UI".into());
    }
    ctx.set_fonts(fonts);
}

#[cfg(not(windows))]
fn use_system_font(_: &egui::Context) {}
