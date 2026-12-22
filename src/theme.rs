//! Dark graphite theme: a calm background, layered surfaces with hairline
//! borders, soft corner radii and a light blue accent.

use eframe::egui::{self, epaint, Color32, CornerRadius, Margin, Shadow, Stroke};

pub const ACCENT: Color32 = Color32::from_rgb(0x60, 0xcd, 0xff);
pub const GREEN: Color32 = Color32::from_rgb(0x6c, 0xcb, 0x5f);
pub const ORANGE: Color32 = Color32::from_rgb(0xf5, 0xb9, 0x4a);
pub const RED: Color32 = Color32::from_rgb(0xff, 0x8a, 0x8f);

/// Fill for destructive actions (text on it is white).
pub const DANGER: Color32 = Color32::from_rgb(0xc4, 0x2b, 0x1c);

pub const TEXT: Color32 = Color32::from_rgb(0xf3, 0xf5, 0xf7);
pub const TEXT_WEAK: Color32 = Color32::from_rgb(0xa9, 0xb0, 0xba);
const BASE: Color32 = Color32::from_rgb(0x15, 0x17, 0x1b);
const LAYER: Color32 = Color32::from_rgb(0x1e, 0x21, 0x26);
const RAISED: Color32 = Color32::from_rgb(0x26, 0x2a, 0x30);
/// Inputs and progress bar tracks.
const SUNKEN: Color32 = Color32::from_rgb(0x12, 0x14, 0x17);

/// Corner radius of buttons, inputs and other controls.
pub const RADIUS: u8 = 6;
/// Corner radius of cards, panels and dialogs.
pub const RADIUS_CARD: u8 = 10;

pub fn apply(ctx: &egui::Context) {
    load_system_font(ctx);

    // otherwise a system with light colours replaces everything below
    ctx.set_theme(egui::Theme::Dark);
    let mut v = egui::Visuals::dark();
    let control = CornerRadius::same(RADIUS);

    v.override_text_color = Some(TEXT);
    v.weak_text_color = Some(TEXT_WEAK);
    v.panel_fill = Color32::TRANSPARENT;
    v.faint_bg_color = Color32::from_white_alpha(4);
    v.extreme_bg_color = SUNKEN;
    v.code_bg_color = SUNKEN;
    v.hyperlink_color = ACCENT;
    v.selection.bg_fill = ACCENT.gamma_multiply(0.13);
    v.selection.stroke = Stroke::new(1.0, TEXT);

    v.window_fill = RAISED;
    v.window_stroke = Stroke::new(1.0, Color32::from_white_alpha(22));
    v.window_corner_radius = CornerRadius::same(RADIUS_CARD);
    v.menu_corner_radius = CornerRadius::same(8);
    v.window_shadow = Shadow {
        offset: [0, 8],
        blur: 32,
        spread: 0,
        color: Color32::from_black_alpha(110),
    };
    v.popup_shadow = Shadow {
        offset: [0, 6],
        blur: 18,
        spread: 0,
        color: Color32::from_black_alpha(90),
    };

    let w = &mut v.widgets;
    w.noninteractive.bg_stroke = Stroke::new(1.0, Color32::from_white_alpha(16));
    w.noninteractive.fg_stroke = Stroke::new(1.0, TEXT);
    w.noninteractive.corner_radius = control;

    for (state, fill, stroke) in [
        (&mut w.inactive, 15u8, 20u8),
        (&mut w.hovered, 22, 26),
        (&mut w.active, 10, 18),
        (&mut w.open, 22, 26),
    ] {
        // check boxes and radio buttons, which are drawn without an outline
        state.bg_fill = Color32::from_white_alpha(fill + 24);
        state.weak_bg_fill = Color32::from_white_alpha(fill);
        state.bg_stroke = Stroke::new(1.0, Color32::from_white_alpha(stroke));
        state.fg_stroke = Stroke::new(1.0, TEXT);
        state.corner_radius = control;
        state.expansion = 0.0;
    }

    ctx.set_visuals(v);
}

/// Inter (clear, screen-optimized UI font) for text, Phosphor as a fallback
/// for icons, and slightly larger default sizes so small text stays crisp.
fn load_system_font(ctx: &egui::Context) {
    use egui::{FontData, FontFamily, FontId, TextStyle};
    use std::sync::Arc;

    let mut fonts = egui::FontDefinitions::default();
    fonts.font_data.insert(
        "inter".into(),
        Arc::new(FontData::from_static(include_bytes!(
            "../assets/fonts/Inter-Regular.ttf"
        ))),
    );
    fonts.font_data.insert(
        "inter-semibold".into(),
        Arc::new(FontData::from_static(include_bytes!(
            "../assets/fonts/Inter-SemiBold.ttf"
        ))),
    );
    let mut icons = FontData::from_static(crate::icons::FONT);
    // Phosphor glyphs sit a bit high next to text
    icons.tweak.y_offset_factor = 0.08;
    fonts.font_data.insert("phosphor".into(), Arc::new(icons));

    // Phosphor first: it only contains icons (private use area), and Inter has
    // its own glyphs at some of those code points.
    if let Some(f) = fonts.families.get_mut(&FontFamily::Proportional) {
        f.insert(0, "inter".into());
        f.insert(0, "phosphor".into());
    }
    if let Some(f) = fonts.families.get_mut(&FontFamily::Monospace) {
        f.insert(0, "phosphor".into());
    }
    fonts.families.insert(
        FontFamily::Name(SEMIBOLD.into()),
        vec!["phosphor".into(), "inter-semibold".into()],
    );
    ctx.set_fonts(fonts);

    ctx.all_styles_mut(|style| {
        style.text_styles = [
            (TextStyle::Small, FontId::proportional(12.0)),
            (TextStyle::Body, FontId::proportional(14.0)),
            (TextStyle::Button, FontId::proportional(14.0)),
            (
                TextStyle::Heading,
                FontId::new(20.0, FontFamily::Name(SEMIBOLD.into())),
            ),
            (TextStyle::Monospace, FontId::monospace(12.5)),
        ]
        .into();

        // consistent spacing for the larger text sizes
        let sp = &mut style.spacing;
        sp.item_spacing = egui::vec2(8.0, 6.0);
        sp.button_padding = egui::vec2(12.0, 5.0);
        sp.interact_size = egui::vec2(40.0, 30.0);
        sp.icon_width = 16.0;
        sp.icon_width_inner = 8.0;
        sp.icon_spacing = 6.0;
        sp.window_margin = egui::Margin::same(16);
        sp.menu_margin = egui::Margin::same(8);
        sp.combo_height = 320.0;
    });
}

/// Font family name for headings and titles.
pub const SEMIBOLD: &str = "semibold";

/// Semibold text, used for titles.
pub fn title(text: impl Into<String>, size: f32) -> egui::RichText {
    egui::RichText::new(text)
        .family(egui::FontFamily::Name(SEMIBOLD.into()))
        .size(size)
}

/// Window background: almost flat with a faint cool tint at the top.
pub fn paint_backdrop(ui: &egui::Ui) {
    let rect = ui.max_rect();
    let mut mesh = epaint::Mesh::default();
    for (p, c) in [
        (rect.left_top(), Color32::from_rgb(0x1a, 0x1d, 0x22)),
        (rect.right_top(), Color32::from_rgb(0x18, 0x1b, 0x1f)),
        (rect.right_bottom(), BASE),
        (rect.left_bottom(), BASE),
    ] {
        mesh.colored_vertex(p, c);
    }
    mesh.add_triangle(0, 1, 2);
    mesh.add_triangle(0, 2, 3);
    ui.painter().add(mesh);
}

#[derive(Clone, Copy)]
pub enum Surface {
    /// Main content layer.
    Layer,
    /// Card inside a layer.
    Card,
    /// Dialogs and notices.
    Raised,
}

pub fn surface_frame(kind: Surface) -> egui::Frame {
    let (fill, stroke, margin, shadow) = match kind {
        Surface::Layer => (LAYER, Color32::from_white_alpha(10), 20, Shadow::NONE),
        Surface::Card => (
            Color32::from_white_alpha(6),
            Color32::from_white_alpha(12),
            14,
            Shadow::NONE,
        ),
        Surface::Raised => (
            RAISED,
            Color32::from_white_alpha(22),
            16,
            Shadow {
                offset: [0, 4],
                blur: 12,
                spread: 0,
                color: Color32::from_black_alpha(60),
            },
        ),
    };
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, stroke))
        .corner_radius(RADIUS_CARD)
        .inner_margin(Margin::same(margin))
        .shadow(shadow)
}

pub fn surface<R>(ui: &mut egui::Ui, kind: Surface, add: impl FnOnce(&mut egui::Ui) -> R) -> R {
    surface_frame(kind).show(ui, add).inner
}

/// Like [`surface`], but fills the whole available area.
pub fn surface_fill<R>(
    ui: &mut egui::Ui,
    kind: Surface,
    add: impl FnOnce(&mut egui::Ui) -> R,
) -> R {
    surface(ui, kind, |ui| {
        ui.set_min_size(ui.available_size());
        add(ui)
    })
}

/// Filled button. Light fills get dark text, dark fills white text.
pub fn accent_button(text: &str, color: Color32, enabled: bool) -> egui::Button<'static> {
    let (fill, text_color) = if enabled {
        let luminance =
            0.299 * color.r() as f32 + 0.587 * color.g() as f32 + 0.114 * color.b() as f32;
        let text = if luminance > 150.0 {
            Color32::from_rgb(0x08, 0x1a, 0x24)
        } else {
            Color32::WHITE
        };
        (color, text)
    } else {
        (
            Color32::from_white_alpha(12),
            Color32::from_white_alpha(110),
        )
    };
    egui::Button::new(
        egui::RichText::new(text.to_string())
            .color(text_color)
            .family(egui::FontFamily::Name(SEMIBOLD.into())),
    )
    .fill(fill)
    .stroke(Stroke::new(
        1.0,
        Color32::from_white_alpha(if enabled { 30 } else { 12 }),
    ))
    .corner_radius(RADIUS)
}
