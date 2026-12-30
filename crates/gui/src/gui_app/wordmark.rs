// SPDX-License-Identifier: GPL-3.0-or-later
//! The official wordmark, without the surrounding textured background.
use super::*;

const BRAND: &[u8] = include_bytes!("../../../../assets/brand/virage-wordmark.png");

fn image(p: &Palette) -> egui::ColorImage {
    let source = eframe::icon_data::from_png_bytes(BRAND).expect("bundled wordmark");
    // The VI and rage glyphs both have a bright green channel. Use it as
    // coverage and average 4x4 blocks before egui scales to the display DPI.
    let mut image = egui::ColorImage::filled([228, 56], Color32::TRANSPARENT);
    let vi = if p.dark {
        p.accent
    } else {
        Color32::from_rgb(99, 116, 0)
    };
    for y in 0..image.height() {
        for x in 0..image.width() {
            let ink = if x < 99 { vi } else { p.text_primary };
            let mut sum = 0u32;
            for dy in 0..4 {
                let row = (342 + 4 * y + dy) * source.width as usize;
                for dx in 0..4 {
                    let green = source.rgba[4 * (row + 434 + 4 * x + dx) + 1];
                    sum += u32::from(green.saturating_sub(25).min(210));
                }
            }
            image[(x, y)] = Color32::from_rgba_unmultiplied(
                ink.r(),
                ink.g(),
                ink.b(),
                (sum * 255 / (16 * 210)) as u8,
            );
        }
    }
    image
}

pub(super) fn show(ui: &mut Ui, p: &Palette) {
    let id = egui::Id::new(("virage-wordmark", p.dark));
    let handle = ui
        .ctx()
        .data(|d| d.get_temp::<egui::TextureHandle>(id))
        .unwrap_or_else(|| {
            let handle = ui
                .ctx()
                .load_texture("VIrage", image(p), egui::TextureOptions::LINEAR);
            ui.ctx().data_mut(|d| d.insert_temp(id, handle.clone()));
            handle
        });
    let width = ui.available_width().min(114.);
    ui.add(
        egui::Image::new((handle.id(), Vec2::new(width, width * 56. / 228.))).alt_text("VIrage"),
    );
}

#[test]
fn brand_has_transparent_edges_and_both_inks_in_each_theme() {
    for dark in [false, true] {
        let palette = Palette::for_mode(dark);
        let logo = image(&palette);
        assert!(
            logo.pixels
                .chunks(logo.width())
                .all(|row| row[0].a() == 0 && row[row.len() - 1].a() == 0)
        );
        assert!(
            logo.pixels
                .iter()
                .filter(|c| **c == palette.text_primary)
                .count()
                > 500
        );
        assert!(
            logo.pixels
                .iter()
                .filter(|c| c.a() == 255 && **c != palette.text_primary)
                .count()
                > 500
        );
    }
}
