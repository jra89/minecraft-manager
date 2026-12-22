//! Minecraft-themed egui styling and the shared widget kit.
//!
//! Everything the views use for interactive elements lives here so the
//! look stays coherent: a dark charcoal palette with grass-green and gold
//! accents, blocky 2px raised bevels (light top/left, dark bottom/right —
//! inverted when pressed), zero corner radius, an 8px spacing grid and
//! the bundled Silkscreen pixel font (SIL OFL, `assets/fonts/`) for
//! headings and titles only — body text stays on the default font for
//! readability.
//!
//! Widgets: [`BlockButton`], [`GrassButton`], [`BlockPanel`],
//! [`BlockProgressBar`], [`BlockCheckbox`], [`BlockDropdown`],
//! [`blocky_scroll`], [`separator`], plus the pixel [`creeper_block`]
//! identity art.

use eframe::egui::{
    self, Align2, Color32, FontData, FontFamily, FontId, Margin, Painter, Rounding, Sense, Stroke,
    Ui, Vec2,
};

// ---------------------------------------------------------------------------
// Palette
// ---------------------------------------------------------------------------

/// Grass green — the primary accent (selection, links, highlights).
pub const ACCENT: Color32 = Color32::from_rgb(0x5F, 0xB0, 0x49);
/// Grass green — the primary button fill (Play, Create, Send, Add…).
pub const GRASS: Color32 = Color32::from_rgb(0x54, 0xA3, 0x3F);
/// Light grass — the lit top strip of a [`GrassButton`] / progress fill.
pub const GRASS_TOP: Color32 = Color32::from_rgb(0x6F, 0xBE, 0x55);
/// Bright green — success toasts and "available/ok" marks.
pub const GREEN: Color32 = Color32::from_rgb(0x5A, 0xC0, 0x50);
/// Gold — titles and highlights.
pub const GOLD: Color32 = Color32::from_rgb(0xFC, 0xDB, 0x05);
/// Window / top-bar background (dark charcoal).
pub const CHARCOAL: Color32 = Color32::from_rgb(0x19, 0x1A, 0x19);
/// Central panel background (slightly lighter charcoal).
pub const PANEL: Color32 = Color32::from_rgb(0x22, 0x24, 0x22);
/// Block panel fill (darker than the pane so panels read as blocks).
pub const BLOCK: Color32 = Color32::from_rgb(0x1B, 0x1D, 0x1B);
/// Default widget background (buttons, inputs).
pub const WIDGET: Color32 = Color32::from_rgb(0x2C, 0x2F, 0x2C);
/// Panel borders (muted green-gray).
pub const BORDER: Color32 = Color32::from_rgb(0x45, 0x4A, 0x45);
/// Primary (strong) text color.
pub const TEXT: Color32 = Color32::from_rgb(0xE8, 0xE6, 0xDC);
/// Weak/secondary text color.
pub const TEXT_WEAK: Color32 = Color32::from_rgb(0x9A, 0xA0, 0x9A);
/// Text-field background (the near-black Minecraft chat box).
pub const INPUT_BG: Color32 = Color32::from_rgb(0x0F, 0x10, 0x0F);
/// Text-field outline (idle).
pub const INPUT_BORDER: Color32 = Color32::from_rgb(0x5C, 0x62, 0x5C);
/// Text-field outline (hovered).
pub const INPUT_BORDER_HOVER: Color32 = Color32::from_rgb(0x9A, 0xA0, 0x9A);
/// Inner padding of every text field (roomier than egui's 4x2 default).
pub const INPUT_MARGIN: Margin = Margin {
    left: 8.0,
    right: 8.0,
    top: 5.0,
    bottom: 5.0,
};
/// Red — destructive buttons.
pub const DANGER: Color32 = Color32::from_rgb(0xC8, 0x40, 0x32);
/// Red — error text and error toasts.
pub const ERROR: Color32 = Color32::from_rgb(0xE8, 0x5A, 0x4A);
/// Orange — warnings and "files missing" notes.
pub const ORANGE: Color32 = Color32::from_rgb(0xE0, 0x8A, 0x2E);

/// The kind of a toast (drives the left-border color of the dark block).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToastKind {
    /// Informational (gold left border).
    Info,
    /// Success (green left border).
    Success,
    /// Error (red left border).
    Error,
}

impl ToastKind {
    /// The left-border / accent color of this toast kind.
    pub fn color(self) -> Color32 {
        match self {
            ToastKind::Info => GOLD,
            ToastKind::Success => GREEN,
            ToastKind::Error => ERROR,
        }
    }
}

/// Lighten (factor > 1) or darken (factor < 1) a color in gamma space.
pub fn adjust_gamma(color: Color32, factor: f32) -> Color32 {
    color.gamma_multiply(factor)
}

// ---------------------------------------------------------------------------
// Fonts (bundled Silkscreen pixel font — SIL OFL, assets/fonts/OFL.txt)
// ---------------------------------------------------------------------------

/// The Silkscreen family name (regular) registered with egui.
pub const FONT: &str = "Silkscreen";
/// The Silkscreen family name (bold) registered with egui.
pub const FONT_BOLD: &str = "Silkscreen Bold";

const SILKSCREEN_REGULAR: &[u8] = include_bytes!("../assets/fonts/silkscreen-regular.ttf");
const SILKSCREEN_BOLD: &[u8] = include_bytes!("../assets/fonts/silkscreen-bold.ttf");

/// The heading/title font (Silkscreen regular).
pub fn title_font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(FONT.into()))
}

/// The bold heading/title font (Silkscreen bold).
pub fn title_bold_font(size: f32) -> FontId {
    FontId::new(size, FontFamily::Name(FONT_BOLD.into()))
}

// ---------------------------------------------------------------------------
// Theme application
// ---------------------------------------------------------------------------

/// Apply the Minecraft theme (style + fonts) to the given context.
pub fn apply(ctx: &egui::Context) {
    ctx.style_mut(apply_style);
    apply_fonts(ctx);
}

fn apply_style(style: &mut egui::Style) {
    style.visuals = egui::Visuals::dark();
    style.visuals.window_fill = CHARCOAL;
    style.visuals.window_stroke = Stroke::new(2.0_f32, BORDER);
    style.visuals.window_rounding = Rounding::ZERO;
    style.visuals.menu_rounding = Rounding::ZERO;
    style.visuals.window_shadow = egui::epaint::Shadow {
        offset: Vec2::new(6.0, 6.0),
        blur: 0.0,
        spread: 0.0,
        color: Color32::from_black_alpha(140),
    };
    style.visuals.popup_shadow = egui::epaint::Shadow {
        offset: Vec2::new(4.0, 4.0),
        blur: 0.0,
        spread: 0.0,
        color: Color32::from_black_alpha(120),
    };
    style.visuals.panel_fill = PANEL;
    // Text fields: the Minecraft chat/sign look — near-black inset with a
    // gray outline that turns gold while focused.
    style.visuals.extreme_bg_color = INPUT_BG;
    style.visuals.faint_bg_color = WIDGET;
    style.visuals.override_text_color = Some(TEXT);
    style.visuals.selection.bg_fill = adjust_gamma(ACCENT, 0.75);
    style.visuals.selection.stroke = Stroke::new(1.5_f32, GOLD);
    style.visuals.hyperlink_color = GOLD;
    style.visuals.text_cursor.stroke = Stroke::new(2.0_f32, GOLD);
    style.visuals.widgets.noninteractive = widget_visuals(WIDGET, TEXT, BORDER);
    style.visuals.widgets.inactive = widget_visuals(WIDGET, TEXT, INPUT_BORDER);
    style.visuals.widgets.hovered =
        widget_visuals(adjust_gamma(WIDGET, 1.15), TEXT, INPUT_BORDER_HOVER);
    style.visuals.widgets.active = widget_visuals(adjust_gamma(WIDGET, 1.30), TEXT, GOLD);
    style.visuals.widgets.open = widget_visuals(adjust_gamma(WIDGET, 1.15), TEXT, GOLD);
    // 8px spacing grid; blocky buttons; comfortable (28px) input rows.
    style.spacing.button_padding = Vec2::new(14.0, 8.0);
    style.spacing.item_spacing = Vec2::new(8.0, 8.0);
    style.spacing.interact_size.y = 26.0;
    // Chunky floating scroll bars.
    style.spacing.scroll.floating = true;
    style.spacing.scroll.bar_width = 12.0;
    // Slightly larger body text: easier to read on a 1080p+ screen.
    use egui::TextStyle;
    style
        .text_styles
        .insert(TextStyle::Body, FontId::proportional(14.0));
    style
        .text_styles
        .insert(TextStyle::Button, FontId::proportional(14.0));
    style
        .text_styles
        .insert(TextStyle::Small, FontId::proportional(11.5));
    style
        .text_styles
        .insert(TextStyle::Monospace, FontId::monospace(13.0));
}

fn widget_visuals(fill: Color32, text: Color32, outline: Color32) -> egui::style::WidgetVisuals {
    egui::style::WidgetVisuals {
        bg_fill: fill,
        weak_bg_fill: fill,
        bg_stroke: Stroke::new(1.5_f32, outline),
        rounding: Rounding::ZERO,
        fg_stroke: Stroke::new(1.0_f32, text),
        expansion: 0.0,
    }
}

fn apply_fonts(ctx: &egui::Context) {
    let mut fonts = egui::FontDefinitions::default();
    // Body text keeps the default font (readability); Silkscreen is the
    // heading/title family only.
    fonts.font_data.insert(
        "silkscreen-regular".to_string(),
        FontData::from_static(SILKSCREEN_REGULAR),
    );
    fonts.font_data.insert(
        "silkscreen-bold".to_string(),
        FontData::from_static(SILKSCREEN_BOLD),
    );
    fonts.families.insert(
        FontFamily::Name(FONT.into()),
        vec!["silkscreen-regular".to_string()],
    );
    fonts.families.insert(
        FontFamily::Name(FONT_BOLD.into()),
        vec!["silkscreen-bold".to_string()],
    );
    ctx.set_fonts(fonts);
}

// ---------------------------------------------------------------------------
// Bevel drawing (the blocky raised edge shared by every widget)
// ---------------------------------------------------------------------------

/// Draw the raised-block bevel: a light 2px edge on top/left, a dark 2px
/// edge on bottom/right. `pressed` inverts the light/dark split (the block
/// looks pushed in).
pub fn bevel_edges(
    painter: &Painter,
    rect: egui::Rect,
    base: Color32,
    light: f32,
    dark: f32,
    pressed: bool,
) {
    let light_c = adjust_gamma(base, light);
    let dark_c = adjust_gamma(base, dark);
    paint_bevel(painter, rect, light_c, dark_c, pressed);
}

/// The bevel of [`BlockButton`] and [`GrassButton`]: edges mixed toward
/// white and black rather than scaled, so the highlight still shows on a
/// dark fill (scaling barely lightens it, leaving mostly shadow).
fn button_bevel(painter: &Painter, rect: egui::Rect, base: Color32, pressed: bool) {
    let light = mix(base, Color32::WHITE, 0.22);
    let dark = mix(base, Color32::BLACK, 0.35);
    paint_bevel(painter, rect, light, dark, pressed);
}

/// `color` moved `amount` (0–1) of the way toward `toward`.
fn mix(color: Color32, toward: Color32, amount: f32) -> Color32 {
    let channel = |from: u8, to: u8| {
        (f32::from(from) + (f32::from(to) - f32::from(from)) * amount).round() as u8
    };
    Color32::from_rgb(
        channel(color.r(), toward.r()),
        channel(color.g(), toward.g()),
        channel(color.b(), toward.b()),
    )
}

/// Light 2px edges top/left and dark ones bottom/right (swapped when
/// `pressed`).
fn paint_bevel(
    painter: &Painter,
    rect: egui::Rect,
    light_c: Color32,
    dark_c: Color32,
    pressed: bool,
) {
    let (light_c, dark_c) = if pressed {
        (dark_c, light_c)
    } else {
        (light_c, dark_c)
    };
    let e = 2.0_f32;
    // Filled edge rects (no stroke centering ambiguity), drawn so the
    // dark edges win the three shared corners.
    painter.rect_filled(
        egui::Rect::from_min_max(rect.left_top(), egui::pos2(rect.right(), rect.top() + e)),
        Rounding::ZERO,
        light_c,
    );
    painter.rect_filled(
        egui::Rect::from_min_max(rect.left_top(), egui::pos2(rect.left() + e, rect.bottom())),
        Rounding::ZERO,
        light_c,
    );
    painter.rect_filled(
        egui::Rect::from_min_max(
            egui::pos2(rect.left(), rect.bottom() - e),
            rect.right_bottom(),
        ),
        Rounding::ZERO,
        dark_c,
    );
    painter.rect_filled(
        egui::Rect::from_min_max(
            egui::pos2(rect.right() - e, rect.top()),
            rect.right_bottom(),
        ),
        Rounding::ZERO,
        dark_c,
    );
}

/// A Silkscreen title with the classic Minecraft hard drop shadow
/// (the text repeated 2px down-right in a darkened tint).
pub fn shadow_title(ui: &mut Ui, text: &str, size: f32, color: Color32) -> egui::Response {
    let font = title_bold_font(size);
    let galley = ui
        .ctx()
        .fonts(|f| f.layout_no_wrap(text.to_owned(), font.clone(), color));
    let (rect, response) = ui.allocate_exact_size(galley.size() + Vec2::splat(2.0), Sense::hover());
    let painter = ui.painter_at(rect);
    let shadow = ui
        .ctx()
        .fonts(|f| f.layout_no_wrap(text.to_owned(), font, adjust_gamma(color, 0.25)));
    painter.galley(
        rect.min + Vec2::splat(2.0),
        shadow,
        adjust_gamma(color, 0.25),
    );
    painter.galley(rect.min, galley, color);
    response
}

// ---------------------------------------------------------------------------
// BlockButton — the neutral raised-bevel button
// ---------------------------------------------------------------------------

/// Internal spec shared by [`BlockButton`] and [`GrassButton`].
#[derive(Clone, Copy)]
struct ButtonSpec {
    size: f32,
    base: Color32,
    fg: Color32,
    enabled: bool,
    fill_width: bool,
    /// A fixed width (overrides the content width; used by dropdowns).
    fixed_width: Option<f32>,
    /// A minimum width (0 = content width).
    min_width: f32,
    /// An extra lit strip below the top bevel (the grass block's top face).
    top_strip: bool,
    /// Drawn in the "open/active" bevel state (dropdowns while open).
    forced_active: bool,
}

/// Draw a raised-bevel block button. Returns the interaction response
/// (clickable only while enabled).
fn draw_block_button(ui: &mut Ui, spec: &ButtonSpec, label: &str) -> egui::Response {
    let font_id = FontId::proportional(spec.size);
    let galley = ui
        .ctx()
        .fonts(|f| f.layout_no_wrap(label.to_owned(), font_id.clone(), spec.fg));
    let padding = ui.spacing().button_padding;
    let mut size = galley.size() + padding * 2.0;
    if let Some(width) = spec.fixed_width {
        size.x = width;
    }
    size.x = size.x.max(spec.min_width);
    if spec.fill_width {
        size.x = ui.available_width().max(size.x);
    }

    let sense = if spec.enabled {
        Sense::click()
    } else {
        Sense::hover()
    };
    let (rect, response) = ui.allocate_exact_size(size, sense);

    let pressed = spec.forced_active || response.is_pointer_button_down_on();
    // Mixed, not scaled: scaling also scales the alpha, and the dark
    // background showing through looked like a shade over the button.
    let state_color = |color: Color32| {
        if !spec.enabled {
            mix(color, WIDGET, 0.6)
        } else if pressed {
            mix(color, Color32::BLACK, 0.12)
        } else if response.hovered() {
            mix(color, Color32::WHITE, 0.08)
        } else {
            color
        }
    };
    let base = state_color(spec.base);
    let fg = if spec.enabled { spec.fg } else { TEXT_WEAK };

    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, Rounding::ZERO, base);
    if spec.top_strip {
        let strip = egui::Rect::from_min_max(
            egui::pos2(rect.left(), rect.top() + 2.0),
            egui::pos2(rect.right(), rect.top() + 5.0),
        );
        painter.rect_filled(strip, Rounding::ZERO, state_color(GRASS_TOP));
    }
    button_bevel(&painter, rect, base, pressed);
    if !label.is_empty() {
        let offset = if pressed {
            Vec2::splat(1.0)
        } else {
            Vec2::ZERO
        };
        // The Minecraft GUI drop shadow under button labels.
        if spec.enabled {
            painter.text(
                rect.center() + offset + Vec2::splat(1.0),
                Align2::CENTER_CENTER,
                label,
                font_id.clone(),
                Color32::from_black_alpha(70),
            );
        }
        painter.text(
            rect.center() + offset,
            Align2::CENTER_CENTER,
            label,
            font_id,
            fg,
        );
    }

    response
}

/// A neutral raised-bevel button (Minecraft block: light top/left edges,
/// dark bottom/right; the bevel inverts while pressed).
pub struct BlockButton {
    label: String,
    spec: ButtonSpec,
}

impl BlockButton {
    /// A content-sized neutral button (13pt, [`WIDGET`] fill).
    pub fn new(label: impl Into<String>) -> Self {
        let spec = ButtonSpec {
            size: 13.0,
            base: WIDGET,
            fg: TEXT,
            enabled: true,
            fill_width: false,
            fixed_width: None,
            min_width: 0.0,
            top_strip: false,
            forced_active: false,
        };
        Self {
            label: label.into(),
            spec,
        }
    }

    /// The accent-green variant (selection-style rows, active tabs).
    pub fn accent(mut self) -> Self {
        self.spec.base = ACCENT;
        self
    }

    /// The gold variant (badges, decorative highlights).
    pub fn gold(mut self) -> Self {
        self.spec.base = GOLD;
        self.spec.fg = CHARCOAL;
        self
    }

    /// The red destructive variant (Delete, Stop).
    pub fn danger(mut self) -> Self {
        self.spec.base = DANGER;
        self.spec.fg = Color32::WHITE;
        self
    }

    /// Override the fill color.
    pub fn base_color(mut self, c: Color32) -> Self {
        self.spec.base = c;
        self
    }

    /// Override the label color.
    pub fn text_color(mut self, c: Color32) -> Self {
        self.spec.fg = c;
        self
    }

    /// Override the label font size.
    pub fn size(mut self, size: f32) -> Self {
        self.spec.size = size;
        self
    }

    /// Stretch to the remaining width of the enclosing column.
    pub fn fill_width(mut self) -> Self {
        self.spec.fill_width = true;
        self
    }

    /// A minimum width (the label stays centered).
    pub fn min_width(mut self, width: f32) -> Self {
        self.spec.min_width = width;
        self
    }

    /// Disable the button (dimmed, not clickable).
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.spec.enabled = enabled;
        self
    }
}

impl BlockButton {
    /// Show the button in `ui` (returns the interaction response).
    pub fn show(self, ui: &mut Ui) -> egui::Response {
        <Self as eframe::egui::Widget>::ui(self, ui)
    }
}

impl eframe::egui::Widget for BlockButton {
    fn ui(self, ui: &mut Ui) -> egui::Response {
        let spec = self.spec;
        draw_block_button(ui, &spec, &self.label)
    }
}

// ---------------------------------------------------------------------------
// GrassButton — the primary green action button (Play, Create, Send…)
// ---------------------------------------------------------------------------

/// The primary green action button: a grass block — green fill with a lit
/// top strip, raised bevel, white label. Use for the main action of a
/// view (Play, Create, Send, Add Selected).
pub struct GrassButton {
    label: String,
    size: f32,
    min_width: f32,
    enabled: bool,
    fill_width: bool,
}

impl GrassButton {
    pub fn new(label: impl Into<String>) -> Self {
        Self {
            label: label.into(),
            size: 14.0,
            min_width: 0.0,
            enabled: true,
            fill_width: false,
        }
    }

    /// Override the label font size.
    pub fn size(mut self, size: f32) -> Self {
        self.size = size;
        self
    }

    /// Stretch to the remaining width of the enclosing column.
    #[allow(dead_code)]
    pub fn fill_width(mut self) -> Self {
        self.fill_width = true;
        self
    }

    /// A minimum width (the label stays centered).
    pub fn min_width(mut self, width: f32) -> Self {
        self.min_width = width;
        self
    }

    /// Disable the button (dimmed, not clickable).
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
}

impl GrassButton {
    /// Show the button in `ui` (returns the interaction response).
    pub fn show(self, ui: &mut Ui) -> egui::Response {
        <Self as eframe::egui::Widget>::ui(self, ui)
    }
}

impl eframe::egui::Widget for GrassButton {
    fn ui(self, ui: &mut Ui) -> egui::Response {
        let spec = ButtonSpec {
            size: self.size,
            base: GRASS,
            fg: Color32::WHITE,
            enabled: self.enabled,
            fill_width: self.fill_width,
            fixed_width: None,
            min_width: self.min_width,
            top_strip: true,
            forced_active: false,
        };
        draw_block_button(ui, &spec, &self.label)
    }
}

// ---------------------------------------------------------------------------
// BlockPanel — a dark panel block with a 2px border + inner highlight
// ---------------------------------------------------------------------------

/// A dark panel "block": darker-than-palette fill, a 2px border, a subtle
/// 1px inner highlight along the top and a (optional) Silkscreen title.
pub struct BlockPanel {
    fill_width: bool,
    fill: Color32,
    border: Color32,
    title: Option<String>,
    title_color: Color32,
}

impl BlockPanel {
    pub fn new() -> Self {
        Self {
            fill_width: true,
            fill: BLOCK,
            border: BORDER,
            title: None,
            title_color: GOLD,
        }
    }

    /// A Silkscreen title rendered at the panel's top-left.
    pub fn title(mut self, title: impl Into<String>) -> Self {
        self.title = Some(title.into());
        self
    }

    /// Override the title color.
    #[allow(dead_code)]
    pub fn title_color(mut self, color: Color32) -> Self {
        self.title_color = color;
        self
    }

    /// Override the panel fill.
    pub fn fill(mut self, fill: Color32) -> Self {
        self.fill = fill;
        self
    }

    /// Override the 2px border color.
    pub fn border(mut self, border: Color32) -> Self {
        self.border = border;
        self
    }

    /// Size the panel to its contents instead of the full column width.
    #[allow(dead_code)]
    pub fn shrink(mut self) -> Self {
        self.fill_width = false;
        self
    }

    /// Show the panel with its contents. By default the panel spans the
    /// full width of the enclosing column so stacked panels line up.
    pub fn show(self, ui: &mut Ui, add: impl FnOnce(&mut Ui)) -> egui::InnerResponse<()> {
        let frame = egui::Frame::none()
            .fill(self.fill)
            .inner_margin(Margin::same(14.0))
            .outer_margin(Margin {
                left: 1.0,
                right: 1.0,
                top: 1.0,
                bottom: 1.0,
            })
            .stroke(Stroke::new(2.0_f32, self.border));
        let fill_width = self.fill_width;
        let inner = frame.show(ui, |ui| {
            if fill_width {
                ui.set_min_width(ui.available_width());
            }
            if let Some(title) = &self.title {
                ui.horizontal(|ui| {
                    // A small gold "block" pip before the title.
                    let (pip, _) = ui.allocate_exact_size(Vec2::new(8.0, 8.0), Sense::hover());
                    let painter = ui.painter_at(pip);
                    painter.rect_filled(pip, Rounding::ZERO, self.title_color);
                    bevel_edges(&painter, pip, self.title_color, 1.2, 0.55, false);
                    ui.label(
                        eframe::egui::RichText::new(title)
                            .font(title_bold_font(13.0))
                            .color(self.title_color),
                    );
                });
                ui.add_space(6.0);
            }
            add(ui);
        });
        // The subtle inner highlight along the top/left edge (light
        // catching the block's inside edge), painted on the panel's
        // actual rect — never the (unbounded) available rect.
        let r = inner.response.rect.shrink(2.0);
        let painter = ui.painter();
        painter.rect_filled(
            egui::Rect::from_min_max(r.left_top(), egui::pos2(r.right(), r.top() + 1.0)),
            Rounding::ZERO,
            adjust_gamma(self.fill, 2.2),
        );
        painter.rect_filled(
            egui::Rect::from_min_max(r.left_top(), egui::pos2(r.left() + 1.0, r.bottom())),
            Rounding::ZERO,
            adjust_gamma(self.fill, 1.5),
        );
        if crate::christmas::is_active(ui.ctx()) {
            crate::christmas::paint_snow_cap(painter, inner.response.rect, 6.0);
        }
        inner
    }
}

// ---------------------------------------------------------------------------
// BlockProgressBar — the blocky segmented progress bar
// ---------------------------------------------------------------------------

/// One beveled fill segment of the progress bar.
fn paint_block_segment(painter: &Painter, rect: egui::Rect, fill: Color32) {
    painter.rect_filled(rect, Rounding::ZERO, fill);
    painter.rect_filled(
        egui::Rect::from_min_max(rect.left_top(), egui::pos2(rect.right(), rect.top() + 1.0)),
        Rounding::ZERO,
        adjust_gamma(fill, 1.35),
    );
    painter.rect_filled(
        egui::Rect::from_min_max(
            egui::pos2(rect.left(), rect.bottom() - 1.0),
            rect.right_bottom(),
        ),
        Rounding::ZERO,
        adjust_gamma(fill, 0.60),
    );
}

/// A blocky segmented progress bar (Minecraft XP-bar style): a dark
/// channel with 2px borders and discrete beveled segments.
pub struct BlockProgressBar {
    fraction: f32,
    indeterminate: bool,
    segments: usize,
    fill: Color32,
    width: Option<f32>,
    height: f32,
}

impl BlockProgressBar {
    /// A determinate bar (fraction 0.0..=1.0) in 16 segments.
    pub fn new(fraction: f32) -> Self {
        Self {
            fraction: fraction.clamp(0.0, 1.0),
            indeterminate: false,
            segments: 16,
            fill: GRASS,
            width: None,
            height: 16.0,
        }
    }

    /// An indeterminate bar: a single beveled block sweeping the channel.
    pub fn indeterminate() -> Self {
        Self {
            fraction: 0.0,
            indeterminate: true,
            segments: 16,
            fill: GRASS,
            width: None,
            height: 16.0,
        }
    }

    /// The number of segments (default 16).
    #[allow(dead_code)]
    pub fn segments(mut self, n: usize) -> Self {
        self.segments = n.max(1);
        self
    }

    /// The segment fill color (default grass green).
    #[allow(dead_code)]
    pub fn fill_color(mut self, c: Color32) -> Self {
        self.fill = c;
        self
    }

    /// A fixed width (default: fill the available width).
    pub fn width(mut self, w: f32) -> Self {
        self.width = Some(w);
        self
    }

    /// The bar height (default 16).
    #[allow(dead_code)]
    pub fn height(mut self, h: f32) -> Self {
        self.height = h;
        self
    }
}

impl eframe::egui::Widget for BlockProgressBar {
    fn ui(self, ui: &mut Ui) -> egui::Response {
        let width = self
            .width
            .unwrap_or_else(|| ui.available_width())
            .clamp(64.0, ui.available_width().max(64.0));
        let size = Vec2::new(width, self.height);
        let (rect, response) = ui.allocate_exact_size(size, Sense::hover());
        let painter = ui.painter_at(rect);

        painter.rect_filled(rect.shrink2(egui::vec2(2.0, 2.0)), Rounding::ZERO, CHARCOAL);
        let inner = rect.shrink2(egui::vec2(3.0, 3.0));

        if self.indeterminate {
            // A block sweeping across, on the UI clock.
            let t = ui.ctx().input(|i| i.time) as f32;
            let phase = (t * 0.8).rem_euclid(1.4) - 0.2;
            let block_w = (inner.width() * 0.25).max(16.0);
            let x0 = (inner.min.x + phase * (inner.width() - block_w)).max(inner.min.x);
            let seg = egui::Rect::from_min_size(
                egui::pos2(x0, inner.min.y),
                Vec2::new(block_w, inner.height()),
            );
            paint_block_segment(&painter, seg, self.fill);
        } else {
            let n = self.segments;
            let gap = 2.0;
            let seg_w = ((inner.width() - gap * (n as f32 - 1.0)) / n as f32).max(1.0);
            let filled = ((self.fraction * n as f32).round() as usize).min(n);
            for i in 0..n {
                let seg = egui::Rect::from_min_size(
                    egui::pos2(inner.min.x + i as f32 * (seg_w + gap), inner.min.y),
                    Vec2::new(seg_w, inner.height()),
                );
                if i < filled {
                    paint_block_segment(&painter, seg, self.fill);
                }
            }
        }

        bevel_edges(
            &painter,
            rect,
            adjust_gamma(CHARCOAL, 1.4),
            0.9,
            0.45,
            false,
        );
        response
    }
}

// ---------------------------------------------------------------------------
// BlockCheckbox — the themed checkbox (blocky square, pixel check)
// ---------------------------------------------------------------------------

/// The 12x12 pixel check drawn inside a checked box (2px pixels).
const PIXEL_CHECK: [&str; 12] = [
    "............",
    "............",
    ".........XX.",
    "........XXX.",
    ".......XXX..",
    ".XX...XXX...",
    ".XXX.XXX....",
    "..XXXXX.....",
    "...XXX......",
    "....X.......",
    "............",
    "............",
];

/// A themed checkbox: a raised blocky square that turns grass green with
/// a pixel checkmark when ticked. The whole row (box + label) is the
/// click target.
pub struct BlockCheckbox<'a> {
    value: &'a mut bool,
    label: String,
    label_color: Color32,
}

impl<'a> BlockCheckbox<'a> {
    pub fn new(value: &'a mut bool, label: impl Into<String>) -> Self {
        Self {
            value,
            label: label.into(),
            label_color: TEXT,
        }
    }

    /// Override the label color.
    #[allow(dead_code)]
    pub fn label_color(mut self, c: Color32) -> Self {
        self.label_color = c;
        self
    }
}

impl<'a> BlockCheckbox<'a> {
    /// Show the checkbox in `ui` (returns the interaction response).
    pub fn show(self, ui: &mut Ui) -> egui::Response {
        <Self as eframe::egui::Widget>::ui(self, ui)
    }
}

impl eframe::egui::Widget for BlockCheckbox<'_> {
    fn ui(self, ui: &mut Ui) -> egui::Response {
        let box_size = 24.0;
        let font_id = FontId::proportional(
            ui.style()
                .text_styles
                .get(&eframe::egui::TextStyle::Body)
                .map(|f| f.size)
                .unwrap_or(14.0),
        );
        let galley =
            if self.label.is_empty() {
                None
            } else {
                Some(ui.ctx().fonts(|f| {
                    f.layout_no_wrap(self.label.clone(), font_id.clone(), self.label_color)
                }))
            };
        let spacing = 8.0;
        let width = box_size + galley.as_ref().map(|g| g.size().x + spacing).unwrap_or(0.0);
        let height = box_size.max(galley.as_ref().map(|g| g.size().y).unwrap_or(0.0));
        let (rect, mut response) = ui.allocate_exact_size(Vec2::new(width, height), Sense::click());

        let box_rect = egui::Rect::from_min_size(
            rect.left_top() + egui::vec2(0.0, (height - box_size) / 2.0),
            egui::vec2(box_size, box_size),
        );
        let painter = ui.painter_at(rect);
        if *self.value {
            let base = adjust_gamma(GRASS, if response.hovered() { 1.10 } else { 1.0 });
            painter.rect_filled(box_rect, Rounding::ZERO, base);
            bevel_edges(
                &painter,
                box_rect,
                base,
                1.35,
                0.60,
                response.is_pointer_button_down_on(),
            );
            // The pixel checkmark (2px pixels on the 12x12 grid).
            let px = box_size / PIXEL_CHECK.len() as f32;
            for (row, line) in PIXEL_CHECK.iter().enumerate() {
                for (col, ch) in line.chars().enumerate() {
                    if ch == 'X' {
                        let cell = egui::Rect::from_min_size(
                            egui::pos2(
                                box_rect.min.x + col as f32 * px,
                                box_rect.min.y + row as f32 * px,
                            ),
                            egui::vec2(px, px),
                        );
                        painter.rect_filled(cell, Rounding::ZERO, Color32::WHITE);
                    }
                }
            }
        } else {
            let base = if response.hovered() {
                adjust_gamma(WIDGET, 1.15)
            } else {
                WIDGET
            };
            painter.rect_filled(box_rect, Rounding::ZERO, base);
            bevel_edges(&painter, box_rect, base, 1.35, 0.60, false);
        }
        if let Some(galley) = &galley {
            let text_pos = box_rect.right_top() + egui::vec2(spacing, 0.0);
            painter.galley(text_pos, galley.clone(), self.label_color);
        }

        if response.clicked() {
            *self.value = !*self.value;
            response.mark_changed();
        }
        response
    }
}

// ---------------------------------------------------------------------------
// BlockDropdown — the themed dropdown (beveled button + popup rows)
// ---------------------------------------------------------------------------

/// A blocky pixel chevron (3 rows of 2px "pixels") centered at `c`,
/// pointing down (or up while `open`).
pub fn paint_chevron(painter: &Painter, c: egui::Pos2, open: bool) {
    let px = 2.0;
    for row in 0..3 {
        let half = (3 - row) as f32 * px;
        let step = if open { 2 - row } else { row };
        let y = c.y - 1.5 * px + step as f32 * px;
        painter.rect_filled(
            egui::Rect::from_min_max(egui::pos2(c.x - half, y), egui::pos2(c.x + half, y + px)),
            Rounding::ZERO,
            GOLD,
        );
    }
}

/// One selectable row inside the dropdown popup.
fn dropdown_row(ui: &mut Ui, label: &str, selected: bool) -> bool {
    let row_h = 26.0;
    let (rect, response) =
        ui.allocate_exact_size(Vec2::new(ui.available_width(), row_h), Sense::click());
    let base = if selected {
        ACCENT
    } else if response.hovered() {
        adjust_gamma(WIDGET, 1.30)
    } else {
        WIDGET
    };
    let painter = ui.painter_at(rect);
    painter.rect_filled(rect, Rounding::ZERO, base);
    painter.text(
        rect.left_center() + Vec2::new(10.0, 0.0),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(13.0),
        if selected { Color32::WHITE } else { TEXT },
    );
    if response.hovered() {
        bevel_edges(
            &painter,
            rect,
            base,
            1.20,
            0.75,
            response.is_pointer_button_down_on(),
        );
    }
    response.clicked()
}

/// A themed dropdown: a beveled button showing the current value plus a
/// blocky popup of selectable rows (Minecraft "difficulty selector" style).
pub struct BlockDropdown {
    id_salt: String,
    options: Vec<String>,
    width: f32,
    /// The current value when it is not among the options (a "(custom)"
    /// row is offered so it can be kept but never lost).
    custom: Option<String>,
}

impl BlockDropdown {
    pub fn new(id_salt: impl Into<String>) -> Self {
        Self {
            id_salt: id_salt.into(),
            options: Vec::new(),
            width: 130.0,
            custom: None,
        }
    }

    /// The selectable values.
    pub fn options(mut self, options: impl IntoIterator<Item = impl AsRef<str>>) -> Self {
        self.options = options
            .into_iter()
            .map(|o| o.as_ref().to_string())
            .collect();
        self
    }

    /// The button width (default 130).
    pub fn width(mut self, width: f32) -> Self {
        self.width = width;
        self
    }

    /// If the current value is not among the options, offer a "(custom)"
    /// row that keeps it.
    pub fn keep_custom(mut self, current: &str) -> Self {
        if !self.options.iter().any(|o| o == current) && !current.is_empty() {
            self.custom = Some(current.to_string());
        }
        self
    }

    /// Show the dropdown bound to `value`.
    pub fn show(self, ui: &mut Ui, value: &mut String) -> egui::Response {
        let shown: String = value.chars().take(22).collect();
        let popup_id = ui.make_persistent_id(("block-dropdown", self.id_salt));
        let open = ui.memory(|m| m.is_popup_open(popup_id));

        let spec = ButtonSpec {
            size: 13.0,
            base: WIDGET,
            fg: TEXT,
            enabled: true,
            fill_width: false,
            fixed_width: Some(self.width),
            min_width: 0.0,
            top_strip: false,
            forced_active: open,
        };
        let response = draw_block_button(ui, &spec, "");
        // The value sits on the left, a pixel chevron on the right.
        let painter = ui.painter_at(response.rect);
        let r = response.rect;
        painter.text(
            r.left_center() + Vec2::new(12.0, 0.0),
            Align2::LEFT_CENTER,
            &shown,
            FontId::proportional(13.0),
            TEXT,
        );
        paint_chevron(&painter, egui::pos2(r.right() - 18.0, r.center().y), open);
        if response.clicked() {
            ui.memory_mut(|m| m.toggle_popup(popup_id));
        }

        // A row pick: `Some(option)` replaces the value; `None` keeps the
        // current non-listed "(custom)" value.
        let mut picked: Option<Option<String>> = None;
        egui::popup::popup_above_or_below_widget(
            ui,
            popup_id,
            &response,
            egui::AboveOrBelow::Below,
            egui::popup::PopupCloseBehavior::CloseOnClick,
            |ui| {
                for option in &self.options {
                    let selected = option == value;
                    if dropdown_row(ui, option, selected) {
                        picked = Some(Some(option.clone()));
                    }
                }
                if let Some(custom) = &self.custom {
                    let selected = custom == value;
                    if dropdown_row(ui, "(custom)", selected) {
                        picked = Some(None);
                    }
                }
            },
        );
        if let Some(Some(option)) = picked {
            *value = option;
        }
        response
    }
}

// ---------------------------------------------------------------------------
// blocky_scroll — the themed scroll area
// ---------------------------------------------------------------------------

/// A vertical scroll area sitting on a dark block background with a 2px
/// border (the content scrolls inside the block; the scrollbar floats).
///
/// `area` carries the usual `ScrollArea` configuration (`max_height`,
/// `auto_shrink`, `stick_to_bottom`, `id_salt`, …).
pub fn blocky_scroll<R>(
    ui: &mut Ui,
    area: egui::ScrollArea,
    add: impl FnOnce(&mut Ui) -> R,
) -> egui::containers::scroll_area::ScrollAreaOutput<R> {
    let frame = egui::Frame::none()
        .fill(BLOCK)
        .inner_margin(Margin::same(8.0))
        .stroke(Stroke::new(2.0_f32, BORDER));
    frame.show(ui, |ui| area.show(ui, add)).inner
}

// ---------------------------------------------------------------------------
// separator — the beveled groove
// ---------------------------------------------------------------------------

/// A full-width beveled groove (2px dark line with a 1px light line
/// beneath it) — the themed replacement for `ui.separator()`.
pub fn separator(ui: &mut Ui) {
    let width = ui.available_width();
    let (rect, _) = ui.allocate_exact_size(Vec2::new(width, 3.0), Sense::hover());
    let painter = ui.painter_at(rect);
    painter.rect_filled(
        egui::Rect::from_min_max(rect.left_top(), egui::pos2(rect.right(), rect.top() + 2.0)),
        Rounding::ZERO,
        adjust_gamma(BLOCK, 0.8),
    );
    painter.rect_filled(
        egui::Rect::from_min_max(
            egui::pos2(rect.left(), rect.top() + 2.0),
            rect.right_bottom(),
        ),
        Rounding::ZERO,
        adjust_gamma(BLOCK, 1.9),
    );
}

// ---------------------------------------------------------------------------
// The pixel creeper — empty-state art and the app identity
// ---------------------------------------------------------------------------

/// The 8x8 creeper face (X = dark pixel).
const CREEPER_FACE: [&str; 8] = [
    "........", ".XX..XX.", ".XX..XX.", "...XX...", "..XXXX..", "..XXXX..", "..X..X..", "..X..X..",
];

/// The creeper face's dark pixel color.
const CREEPER_FACE_PX: Color32 = Color32::from_rgb(0x16, 0x22, 0x12);
/// The 16x16 camo background (each face pixel = 2x2 camo pixels).
const CREEPER_CAMO: [&str; 16] = [
    "AABBCAABCBAADABB",
    "BAACBBDACBBAACBD",
    "CBBDACBBDACBBDAB",
    "CABBCAABCBBCBAAA",
    "AABCBBABCABBBCAA",
    "BCAACCBABCBBAAAA",
    "BBCACAAACABBBCCA",
    "CAABBCBAABCAABBA",
    "ABBCAABCABBBCAAA",
    "BAACBBAABBACBBAA",
    "ACBAACBBACBBACBB",
    "ABBCAABCBBACBAAA",
    "BBACBBAABCBBBCAA",
    "CABBACBBAACBBACB",
    "AACCBAABCBBCCAAA",
    "BBBABCBAAABABBCC",
];
/// The camo palette (index by letter).
const CREEPER_GREENS: [Color32; 4] = [
    Color32::from_rgb(0x6F, 0xBF, 0x5A), // A — light
    Color32::from_rgb(0x57, 0xA8, 0x44), // B — mid
    Color32::from_rgb(0x43, 0x8A, 0x33), // C — dark
    Color32::from_rgb(0x35, 0x6B, 0x28), // D — darkest
];

fn camo_color(ch: char) -> Color32 {
    match ch {
        'A' => CREEPER_GREENS[0],
        'B' => CREEPER_GREENS[1],
        'C' => CREEPER_GREENS[2],
        _ => CREEPER_GREENS[3],
    }
}

/// Draw the dark 8x8 creeper face pixels over whatever background is in
/// `rect` (call after [`creeper_camo`], or over any surface).
pub fn creeper_face(painter: &Painter, rect: egui::Rect) {
    let px = rect.width() / CREEPER_FACE.len() as f32;
    for (row, line) in CREEPER_FACE.iter().enumerate() {
        for (col, ch) in line.chars().enumerate() {
            if ch == 'X' {
                let cell = egui::Rect::from_min_size(
                    egui::pos2(rect.min.x + col as f32 * px, rect.min.y + row as f32 * px),
                    egui::vec2(px, px),
                );
                painter.rect_filled(cell, Rounding::ZERO, CREEPER_FACE_PX);
            }
        }
    }
}

/// Draw the creeper's 16x16 camo-green background in `rect`.
pub fn creeper_camo(painter: &Painter, rect: egui::Rect) {
    let px = rect.width() / CREEPER_CAMO.len() as f32;
    for (row, line) in CREEPER_CAMO.iter().enumerate() {
        for (col, ch) in line.chars().enumerate() {
            let cell = egui::Rect::from_min_size(
                egui::pos2(rect.min.x + col as f32 * px, rect.min.y + row as f32 * px),
                egui::vec2(px, px),
            );
            painter.rect_filled(cell, Rounding::ZERO, camo_color(ch));
        }
    }
}

/// Draw the full creeper "block": camo-green beveled block with the face —
/// the app's identity (top bar, pane headers, empty states).
pub fn creeper_block(painter: &Painter, rect: egui::Rect) {
    creeper_camo(painter, rect);
    creeper_face(painter, rect);
    let base = CREEPER_GREENS[1];
    bevel_edges(painter, rect, base, 1.25, 0.60, false);
}

// ---------------------------------------------------------------------------
// Pixel textures (tiled block backgrounds) and the grass edge
// ---------------------------------------------------------------------------

/// The tiled block textures used for the chrome backgrounds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum BlockTexture {
    /// Dark deepslate — the top bar and navigation background.
    Deepslate,
    /// The side of a grass block (16x8: grass with drips over dirt).
    GrassSide,
}

/// Deterministic per-pixel noise (0..n) for the generated textures.
fn pixel_noise(x: u32, y: u32, seed: u32, n: u32) -> u32 {
    let mut h = x
        .wrapping_mul(374_761_393)
        .wrapping_add(y.wrapping_mul(668_265_263))
        .wrapping_add(seed.wrapping_mul(2_246_822_519));
    h = (h ^ (h >> 13)).wrapping_mul(1_274_126_177);
    (h ^ (h >> 16)) % n
}

fn texture_image(kind: BlockTexture) -> egui::ColorImage {
    let (w, h) = match kind {
        BlockTexture::GrassSide => (16, 8),
        _ => (16, 16),
    };
    let mut pixels = Vec::with_capacity(w * h);
    for y in 0..h as u32 {
        for x in 0..w as u32 {
            let c = match kind {
                BlockTexture::Deepslate => {
                    // Horizontal strata with a little speckle.
                    let band = if (y / 2 + pixel_noise(x / 4, y / 2, 7, 3)).is_multiple_of(4) {
                        3
                    } else {
                        0
                    };
                    let v = 0x1B + band + pixel_noise(x, y, 1, 5) as u8;
                    Color32::from_rgb(v, v + 1, v + 2)
                }
                BlockTexture::GrassSide => {
                    // Grass on top; irregular drips down into the dirt.
                    let drip = 2 + pixel_noise(x, 0, 11, 3); // 2..=4 rows
                    if y < drip {
                        let greens = [
                            Color32::from_rgb(0x6F, 0xBF, 0x55),
                            Color32::from_rgb(0x5E, 0xAE, 0x47),
                            Color32::from_rgb(0x4E, 0x96, 0x3A),
                        ];
                        greens[pixel_noise(x, y, 3, 3) as usize]
                    } else {
                        dirt_pixel(x, y)
                    }
                }
            };
            pixels.push(c);
        }
    }
    egui::ColorImage {
        size: [w, h],
        pixels,
    }
}

fn dirt_pixel(x: u32, y: u32) -> Color32 {
    let browns = [
        Color32::from_rgb(0x86, 0x5F, 0x40),
        Color32::from_rgb(0x74, 0x52, 0x37),
        Color32::from_rgb(0x5E, 0x42, 0x2C),
        Color32::from_rgb(0x96, 0x6C, 0x4A),
    ];
    browns[pixel_noise(x, y, 5, 4) as usize]
}

/// The (lazily created, context-cached) texture for `kind`: nearest
/// filtering + repeat wrapping, so one quad tiles a whole area.
pub fn block_texture(ctx: &egui::Context, kind: BlockTexture) -> egui::TextureHandle {
    let id = egui::Id::new(("mc-block-texture", kind));
    if let Some(handle) = ctx.data(|d| d.get_temp::<egui::TextureHandle>(id)) {
        return handle;
    }
    let options = egui::TextureOptions {
        magnification: egui::TextureFilter::Nearest,
        minification: egui::TextureFilter::Nearest,
        wrap_mode: egui::TextureWrapMode::Repeat,
        mipmap_mode: None,
    };
    let handle = ctx.load_texture(format!("mc-{kind:?}"), texture_image(kind), options);
    ctx.data_mut(|d| d.insert_temp(id, handle.clone()));
    handle
}

/// Tile `kind` over `rect` with `px`-sized texture pixels, multiplied by
/// `tint`. UVs are anchored to the screen origin so neighbouring areas
/// line up seamlessly.
pub fn paint_tiled(
    ctx: &egui::Context,
    painter: &Painter,
    rect: egui::Rect,
    kind: BlockTexture,
    px: f32,
    tint: Color32,
) {
    let tex = block_texture(ctx, kind);
    let [tw, th] = tex.size();
    let (tw, th) = (tw as f32 * px, th as f32 * px);
    let uv = egui::Rect::from_min_max(
        egui::pos2(rect.min.x / tw, rect.min.y / th),
        egui::pos2(rect.max.x / tw, rect.max.y / th),
    );
    painter.image(tex.id(), rect, uv, tint);
}

/// The grass-block edge: a strip of grass (with drips) over dirt, used
/// as the bottom border of the top bar. `rect` height should be 8*px.
pub fn grass_edge(ctx: &egui::Context, painter: &Painter, rect: egui::Rect, px: f32) {
    let tex = block_texture(ctx, BlockTexture::GrassSide);
    let tw = 16.0 * px;
    let uv = egui::Rect::from_min_max(
        egui::pos2(rect.min.x / tw, 0.0),
        egui::pos2(rect.max.x / tw, 1.0),
    );
    painter.image(tex.id(), rect, uv, Color32::WHITE);
    // A dark line under the dirt grounds the strip.
    painter.rect_filled(
        egui::Rect::from_min_max(
            egui::pos2(rect.left(), rect.bottom() - 1.0),
            rect.right_bottom(),
        ),
        Rounding::ZERO,
        Color32::from_black_alpha(120),
    );
}

// ---------------------------------------------------------------------------
// Pixel icons (8x8) for navigation and headers
// ---------------------------------------------------------------------------

/// The small pixel icons drawn next to navigation entries and headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PixelIcon {
    /// A grass block (installations).
    GrassBlock,
    /// A bookshelf (library).
    Bookshelf,
    /// A server rack with status lights (dedicated server).
    Server,
    /// A speech bubble (chat).
    Chat,
    /// A crafting table (settings).
    CraftingTable,
}

impl PixelIcon {
    fn art(self) -> ([&'static str; 8], &'static [(char, Color32)]) {
        const G1: Color32 = Color32::from_rgb(0x6F, 0xBF, 0x55);
        const G2: Color32 = Color32::from_rgb(0x4E, 0x96, 0x3A);
        const D1: Color32 = Color32::from_rgb(0x86, 0x5F, 0x40);
        const D2: Color32 = Color32::from_rgb(0x5E, 0x42, 0x2C);
        const W1: Color32 = Color32::from_rgb(0xA8, 0x86, 0x54);
        const W2: Color32 = Color32::from_rgb(0x6B, 0x51, 0x2F);
        const S1: Color32 = Color32::from_rgb(0x8A, 0x8A, 0x8A);
        const S2: Color32 = Color32::from_rgb(0x4A, 0x4A, 0x4A);
        const K: Color32 = Color32::from_rgb(0x1A, 0x1A, 0x1A);
        const WH: Color32 = Color32::from_rgb(0xF0, 0xF0, 0xE8);
        const R: Color32 = Color32::from_rgb(0xC8, 0x40, 0x32);
        const B: Color32 = Color32::from_rgb(0x3C, 0x6E, 0xC8);
        const Y: Color32 = Color32::from_rgb(0xFC, 0xDB, 0x05);
        const L: Color32 = Color32::from_rgb(0x5A, 0xE0, 0x50);
        match self {
            PixelIcon::GrassBlock => (
                [
                    "gGgggGgg", "ggGgGggG", "dgdGdgdg", "ddDdddDd", "dDddDddd", "ddddDdDd",
                    "dDdddddD", "ddDdDddd",
                ],
                &[('g', G1), ('G', G2), ('d', D1), ('D', D2)],
            ),
            PixelIcon::Bookshelf => (
                [
                    "wwwwwwww", "WrbyWgrW", "WrbyWgrW", "wwwwwwww", "WbgWrybW", "WbgWrybW",
                    "wwwwwwww", "WWWWWWWW",
                ],
                &[
                    ('w', W1),
                    ('W', W2),
                    ('r', R),
                    ('b', B),
                    ('y', Y),
                    ('g', G2),
                ],
            ),
            PixelIcon::Server => (
                [
                    "ssssssss", "sKKKKlKs", "ssssssss", "sKKKKlKs", "ssssssss", "sKKKKyKs",
                    "ssssssss", "SSSSSSSS",
                ],
                &[('s', S1), ('S', S2), ('K', K), ('l', L), ('y', Y)],
            ),
            PixelIcon::Chat => (
                [
                    "........", ".wwwwww.", "wwwwwwww", "wkwkwkww", "wwwwwwww", ".wwwwww.",
                    ".ww.....", ".w......",
                ],
                &[('w', WH), ('k', K)],
            ),
            PixelIcon::CraftingTable => (
                [
                    "wWwWwWwW", "WkwkwkwW", "wwWwwWww", "WkwkwkwW", "dddddddd", "dSdddSdd",
                    "dSdDdSdD", "DDDDDDDD",
                ],
                &[
                    ('w', W1),
                    ('W', W2),
                    ('k', D2),
                    ('d', D1),
                    ('D', D2),
                    ('S', S2),
                ],
            ),
        }
    }
}

/// Paint an 8x8 pixel icon filling `rect` (square).
pub fn pixel_icon(painter: &Painter, rect: egui::Rect, icon: PixelIcon) {
    let (rows, palette) = icon.art();
    let px = rect.width() / 8.0;
    for (row, line) in rows.iter().enumerate() {
        for (col, ch) in line.chars().enumerate() {
            if let Some((_, c)) = palette.iter().find(|(k, _)| *k == ch) {
                painter.rect_filled(
                    egui::Rect::from_min_size(
                        egui::pos2(rect.min.x + col as f32 * px, rect.min.y + row as f32 * px),
                        Vec2::splat(px),
                    ),
                    Rounding::ZERO,
                    *c,
                );
            }
        }
    }
}

/// A full-width navigation entry: a block button with a pixel icon and a
/// left-aligned label; `active` renders it as the grass-green selection.
pub fn nav_button(ui: &mut Ui, label: &str, icon: PixelIcon, active: bool) -> egui::Response {
    let spec = ButtonSpec {
        size: 14.0,
        base: if active { GRASS } else { WIDGET },
        fg: TEXT,
        enabled: true,
        fill_width: true,
        fixed_width: None,
        min_width: 0.0,
        top_strip: active,
        forced_active: false,
    };
    let response = {
        // Taller than a normal button (comfortable click target).
        let old = ui.spacing().button_padding;
        ui.spacing_mut().button_padding = Vec2::new(old.x, 11.0);
        let r = draw_block_button(ui, &spec, "");
        ui.spacing_mut().button_padding = old;
        r
    };
    let rect = response.rect;
    let painter = ui.painter_at(rect);
    let icon_rect = egui::Rect::from_min_size(
        egui::pos2(rect.left() + 12.0, rect.center().y - 8.0),
        Vec2::splat(16.0),
    );
    pixel_icon(&painter, icon_rect, icon);
    painter.text(
        egui::pos2(icon_rect.right() + 12.0, rect.center().y),
        Align2::LEFT_CENTER,
        label,
        FontId::proportional(14.5),
        if active { Color32::WHITE } else { TEXT },
    );
    response
}

#[cfg(test)]
mod art_tests {
    use super::*;

    #[test]
    fn pixel_icons_are_8x8_with_known_colors() {
        for icon in [
            PixelIcon::GrassBlock,
            PixelIcon::Bookshelf,
            PixelIcon::Server,
            PixelIcon::Chat,
            PixelIcon::CraftingTable,
        ] {
            let (rows, palette) = icon.art();
            for row in rows {
                assert_eq!(row.chars().count(), 8, "{icon:?} row {row}");
                for ch in row.chars() {
                    assert!(
                        ch == '.' || palette.iter().any(|(k, _)| *k == ch),
                        "{icon:?}: unknown pixel {ch}"
                    );
                }
            }
        }
    }

    #[test]
    fn block_textures_have_expected_sizes() {
        assert_eq!(texture_image(BlockTexture::Deepslate).size, [16, 16]);
        assert_eq!(texture_image(BlockTexture::GrassSide).size, [16, 8]);
        // Deterministic: the same texture twice is identical.
        assert_eq!(
            texture_image(BlockTexture::GrassSide).pixels,
            texture_image(BlockTexture::GrassSide).pixels
        );
    }
}

#[cfg(test)]
mod glyph_tests {
    #[test]
    fn ui_glyphs_exist_in_body_font() {
        let ctx = eframe::egui::Context::default();
        super::apply(&ctx);
        let _ = ctx.run(Default::default(), |_| {});
        let missing: Vec<char> = "—…›»·–▶”“✖✔⚠◀⏷⏵⬇🔍⚙★"
            .chars()
            .filter(|c| !ctx.fonts(|f| f.has_glyph(&eframe::egui::FontId::proportional(13.0), *c)))
            .collect();
        assert!(missing.is_empty(), "missing glyphs: {missing:?}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The fills a button paints, for each `enabled` state.
    fn button_fills(enabled: bool) -> Vec<Color32> {
        let ctx = egui::Context::default();
        let out = ctx.run(egui::RawInput::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| {
                GrassButton::new("PLAY").enabled(enabled).show(ui);
                BlockButton::new("Restore").enabled(enabled).show(ui);
            });
        });
        out.shapes
            .iter()
            .filter_map(|clipped| match &clipped.shape {
                egui::Shape::Rect(rect) => Some(rect.fill),
                _ => None,
            })
            .collect()
    }

    /// A see-through fill let the background darken the button, which
    /// looked like a shade over it (the disabled Play button).
    #[test]
    fn buttons_paint_solid_colors_in_every_state() {
        for enabled in [true, false] {
            let fills = button_fills(enabled);
            assert!(fills.len() > 4, "{fills:?}");
            for fill in fills.iter().filter(|fill| **fill != Color32::TRANSPARENT) {
                assert_eq!(fill.a(), 255, "enabled {enabled}: {fills:?}");
            }
        }
    }

    #[test]
    fn mixing_moves_part_of_the_way() {
        let base = Color32::from_rgb(0x2C, 0x2F, 0x2C);
        assert_eq!(mix(base, Color32::WHITE, 0.0), base);
        assert_eq!(mix(base, Color32::WHITE, 1.0), Color32::WHITE);
        assert_eq!(
            mix(Color32::from_rgb(0, 100, 200), Color32::BLACK, 0.5),
            Color32::from_rgb(0, 50, 100)
        );
        // The highlight on a dark fill is clearly lighter, unlike scaling.
        let scaled = adjust_gamma(base, 1.35).r();
        assert!(mix(base, Color32::WHITE, 0.22).r() >= scaled + 30);
    }
}
