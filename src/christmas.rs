//! The seasonal Christmas theme: falling pixel snow, snow drifts, snowy
//! grass, a string of blinking lights, snow caps on panels and a little
//! scene of Minecraft-style characters in Christmas outfits (Steve in a
//! Santa hat and Christmas sweater, a creeper with a scarf, a reindeer pig,
//! a snow golem) next to a decorated spruce with presents.
//!
//! Whether the theme is shown is decided once per minute by
//! [`AppState`](crate::app::AppState) from the `holiday_theme` setting
//! (`auto` = November 12 – January 1) and published into the egui context
//! with [`set_active`], so shared widgets ([`crate::theme::BlockPanel`],
//! pane headers) can ask [`is_active`] without access to the app state.
//!
//! Everything is drawn with plain rectangles (no textures), positioned in
//! screen coordinates so the snow flows seamlessly across the top bar, the
//! navigation and the main pane.

use eframe::egui::{self, Color32, Painter, Pos2, Rect, Rounding, Vec2};

/// Snow: the bright top of a drift / a snowflake.
pub const SNOW: Color32 = Color32::from_rgb(0xF2, 0xF6, 0xFB);
/// Snow in shade (the drift body, cap undersides).
pub const SNOW_SHADE: Color32 = Color32::from_rgb(0xC9, 0xD6, 0xE6);
/// Darkest snow shading (drift edges).
const SNOW_DEEP: Color32 = Color32::from_rgb(0xA4, 0xB4, 0xCA);
/// Santa red.
pub const RED: Color32 = Color32::from_rgb(0xC8, 0x2A, 0x2A);
const RED_DARK: Color32 = Color32::from_rgb(0x8E, 0x1C, 0x1C);

/// Frame interval while the snow animates (~20 fps keeps the pixel snow
/// smooth enough while staying light on the CPU).
pub const FRAME: std::time::Duration = std::time::Duration::from_millis(50);

fn flag_id() -> egui::Id {
    egui::Id::new("mcm-christmas-theme-active")
}

/// Publish whether the theme is active for this frame.
pub fn set_active(ctx: &egui::Context, active: bool) {
    ctx.data_mut(|d| d.insert_temp(flag_id(), active));
}

/// Whether the Christmas theme is active (see [`set_active`]).
pub fn is_active(ctx: &egui::Context) -> bool {
    ctx.data(|d| d.get_temp::<bool>(flag_id()).unwrap_or(false))
}

/// Today's local `(month, day)`; falls back to UTC when the local offset
/// is unavailable (the `time` crate refuses it in some multi-threaded
/// Unix processes).
pub fn today_month_day() -> (u8, u8) {
    let now = time::OffsetDateTime::now_local().unwrap_or_else(|_| time::OffsetDateTime::now_utc());
    (u8::from(now.month()), now.day())
}

// ---------------------------------------------------------------------------
// Deterministic noise
// ---------------------------------------------------------------------------

fn hash(a: u32, b: u32) -> u32 {
    let mut h = a
        .wrapping_mul(0x9E37_79B1)
        .wrapping_add(b.wrapping_mul(0x85EB_CA77))
        .wrapping_add(0x27D4_EB2F);
    h ^= h >> 15;
    h = h.wrapping_mul(0x2C1B_3C6D);
    h ^= h >> 12;
    h = h.wrapping_mul(0x297A_2D39);
    h ^ (h >> 15)
}

/// A deterministic value in `0.0..1.0`.
fn unit(a: u32, b: u32) -> f32 {
    (hash(a, b) % 10_000) as f32 / 10_000.0
}

// ---------------------------------------------------------------------------
// Falling snow
// ---------------------------------------------------------------------------

/// One flake's position at `time` (screen coordinates), its pixel size and
/// opacity. Flakes are generated over the whole `screen` so every panel
/// sees the same snowfall; three depth layers give a little parallax.
fn flake(i: u32, screen: Rect, time: f64) -> (Pos2, f32, f32) {
    let depth = hash(i, 1) % 3; // 0 = far, 2 = near
    let size = [2.0, 3.0, 4.0][depth as usize];
    let speed = [18.0, 30.0, 46.0][depth as usize] * (0.8 + 0.4 * unit(i, 2));
    let alpha = [0.45, 0.7, 0.9][depth as usize];
    let span_y = screen.height() + 40.0;
    let y0 = unit(i, 3) * span_y;
    let y = ((y0 as f64 + time * speed as f64) % span_y as f64) as f32 - 20.0;
    let sway_amp = 6.0 + 10.0 * unit(i, 4);
    let sway_freq = 0.4 + 0.6 * unit(i, 5);
    let phase = unit(i, 6) * std::f32::consts::TAU;
    let drift = 8.0 * time as f32 * (unit(i, 7) - 0.3); // a light breeze
    let span_x = screen.width() + 40.0;
    let x0 = unit(i, 8) * span_x;
    let x =
        (x0 + drift + sway_amp * (time as f32 * sway_freq + phase).sin()).rem_euclid(span_x) - 20.0;
    // Snap to whole pixels for the blocky look.
    (
        Pos2::new(screen.min.x + x.round(), screen.min.y + y.round()),
        size,
        alpha,
    )
}

/// How many flakes fall over a screen of this size.
fn flake_count(screen: Rect) -> u32 {
    ((screen.area() / 7_000.0) as u32).clamp(40, 400)
}

/// Paint the falling snow into `painter` (clipped to its clip rect).
pub fn paint_snowfall(ctx: &egui::Context, painter: &Painter) {
    let screen = ctx.screen_rect();
    let clip = painter.clip_rect().expand(4.0);
    let time = ctx.input(|i| i.time);
    for i in 0..flake_count(screen) {
        let (pos, size, alpha) = flake(i, screen, time);
        if !clip.contains(pos) {
            continue;
        }
        let color = SNOW.gamma_multiply(alpha);
        if size >= 4.0 {
            // Near flakes are little pixel crosses.
            let s = size / 2.0;
            painter.rect_filled(
                Rect::from_center_size(pos, Vec2::new(size + s, s)),
                Rounding::ZERO,
                color,
            );
            painter.rect_filled(
                Rect::from_center_size(pos, Vec2::new(s, size + s)),
                Rounding::ZERO,
                color,
            );
        } else {
            painter.rect_filled(
                Rect::from_center_size(pos, Vec2::splat(size)),
                Rounding::ZERO,
                color,
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Snow drifts, caps and snowy grass
// ---------------------------------------------------------------------------

/// Height of a drift column: smooth rolling mounds plus a little noise.
fn drift_height(col: i32, base: f32, amp: f32, seed: u32) -> f32 {
    let x = col as f32;
    let wave = (x * 0.11 + seed as f32).sin() * 0.5
        + (x * 0.037 + seed as f32 * 2.3).sin() * 0.35
        + (x * 0.23).sin() * 0.15;
    let noise = unit(col as u32, seed) * 0.25;
    (base + amp * (wave * 0.5 + 0.5 + noise)).round()
}

/// Paint a pixel snow drift along the bottom of `rect`: columns of `step`
/// px rising `base..base+amp` px, shaded like the snow block.
pub fn paint_drift(painter: &Painter, rect: Rect, base: f32, amp: f32, seed: u32) {
    let step = 4.0;
    let first = (rect.left() / step).floor() as i32;
    let last = (rect.right() / step).ceil() as i32;
    for col in first..last {
        let h = drift_height(col, base, amp, seed);
        let x = col as f32 * step;
        let column = Rect::from_min_max(
            Pos2::new(x, rect.bottom() - h),
            Pos2::new(x + step, rect.bottom()),
        );
        painter.rect_filled(column, Rounding::ZERO, SNOW_SHADE);
        // The bright top layer (4 px) and a darker speckle now and then.
        painter.rect_filled(
            Rect::from_min_size(column.min, Vec2::new(step, 4.0_f32.min(h))),
            Rounding::ZERO,
            SNOW,
        );
        if hash(col as u32, seed ^ 0x5A).is_multiple_of(5) && h > 12.0 {
            let sy = column.top() + 6.0 + (hash(col as u32, seed ^ 0x77) % 6) as f32;
            painter.rect_filled(
                Rect::from_min_size(Pos2::new(x + 1.0, sy), Vec2::splat(2.0)),
                Rounding::ZERO,
                SNOW_DEEP,
            );
        }
    }
}

/// The ground line (screen y) of the drift at `x` — characters stand on it.
fn ground_at(rect: Rect, x: f32, base: f32, amp: f32, seed: u32) -> f32 {
    let col = (x / 4.0).floor() as i32;
    rect.bottom() - drift_height(col, base, amp, seed) + 3.0
}

/// A soft snow cap sitting on the top edge of `rect` (panels): covers
/// the border and rises up to `rise` px above it in gentle pixel mounds,
/// tapering at the corners, with a few short drips.
pub fn paint_snow_cap(painter: &Painter, rect: Rect, rise: f32) {
    let step = 3.0;
    let cols = (rect.width() / step).floor() as i32;
    if cols < 6 {
        return;
    }
    let seed = (rect.left() as i32 as u32).wrapping_mul(31) ^ (rect.top() as i32 as u32);
    let phase = unit(seed, 1) * 10.0;
    for c in 0..cols {
        let x = rect.left() + c as f32 * step;
        // Taper towards the corners so the cap looks rounded.
        let edge = (c.min(cols - 1 - c) as f32 / 4.0).min(1.0);
        let t = c as f32 * step;
        let wave = 0.5 + 0.3 * (t * 0.045 + phase).sin() + 0.2 * (t * 0.13 + phase * 1.7).sin();
        let h = (rise * edge * wave).round().max(1.0);
        let top = rect.top() - h;
        let bottom = rect.top() + 2.0;
        painter.rect_filled(
            Rect::from_min_max(Pos2::new(x, top), Pos2::new(x + step, bottom)),
            Rounding::ZERO,
            SNOW,
        );
        painter.rect_filled(
            Rect::from_min_max(Pos2::new(x, bottom), Pos2::new(x + step, bottom + 1.0)),
            Rounding::ZERO,
            SNOW_SHADE,
        );
        // Now and then a short drip over the edge.
        if edge >= 1.0 && hash(c as u32, seed ^ 0xD1).is_multiple_of(41) {
            painter.rect_filled(
                Rect::from_min_max(
                    Pos2::new(x, bottom + 1.0),
                    Pos2::new(
                        x + step,
                        bottom + 3.0 + (hash(c as u32, seed) % 3) as f32 * 2.0,
                    ),
                ),
                Rounding::ZERO,
                SNOW_SHADE,
            );
        }
    }
}

/// Snow on the grass-block edge under the top bar (`rect` = the edge
/// strip, `px` = its texture pixel size): white top, drips into the dirt.
pub fn paint_snowy_grass(painter: &Painter, rect: Rect, px: f32) {
    let first = (rect.left() / px).floor() as i32;
    let last = (rect.right() / px).ceil() as i32;
    for col in first..last {
        let x = col as f32 * px;
        let rows = 2
            + (hash(col as u32, 0x5E).is_multiple_of(4)) as u32
            + (hash(col as u32, 0x5F).is_multiple_of(7)) as u32;
        painter.rect_filled(
            Rect::from_min_size(Pos2::new(x, rect.top()), Vec2::new(px, rows as f32 * px)),
            Rounding::ZERO,
            SNOW,
        );
        painter.rect_filled(
            Rect::from_min_size(
                Pos2::new(x, rect.top() + (rows as f32 - 1.0) * px),
                Vec2::new(px, px),
            ),
            Rounding::ZERO,
            SNOW_SHADE,
        );
    }
}

// ---------------------------------------------------------------------------
// Christmas lights
// ---------------------------------------------------------------------------

const BULB_COLORS: [Color32; 4] = [
    Color32::from_rgb(0xFF, 0x4A, 0x3D),
    Color32::from_rgb(0x4C, 0xD9, 0x5A),
    Color32::from_rgb(0xFF, 0xD3, 0x3A),
    Color32::from_rgb(0x4E, 0x9C, 0xFF),
];

/// Whether bulb `i` is lit at `time` (slow, staggered twinkle).
fn bulb_lit(i: i32, time: f64) -> bool {
    let period = 1.6 + unit(i as u32, 0xB1) as f64 * 1.4;
    let phase = unit(i as u32, 0xB2) as f64;
    ((time / period + phase) % 1.0) < 0.75
}

/// A string of blinking lights hanging from the bottom edge of the top bar
/// (`hang_y`), drawn into `painter` (clipped to its clip rect). Positions
/// are global, so the nav and the main pane draw one continuous string.
pub fn paint_lights(ctx: &egui::Context, painter: &Painter, hang_y: f32) {
    let time = ctx.input(|i| i.time);
    let clip = painter.clip_rect();
    let spacing = 34.0;
    let wire = Color32::from_rgb(0x1E, 0x3A, 0x22);
    let first = (clip.left() / spacing).floor() as i32 - 1;
    let last = (clip.right() / spacing).ceil() as i32 + 1;
    // The wire sags between hooks every `spacing * 3` px.
    let sag = |x: f32| -> f32 {
        let t = (x / (spacing * 3.0)).fract();
        hang_y + 1.0 + 7.0 * (std::f32::consts::PI * t).sin()
    };
    let mut x = clip.left().max(first as f32 * spacing);
    while x < clip.right() {
        let y = sag(x).round();
        painter.rect_filled(
            Rect::from_min_size(Pos2::new(x, y), Vec2::new(2.0, 2.0)),
            Rounding::ZERO,
            wire,
        );
        x += 2.0;
    }
    for i in first..last {
        let bx = i as f32 * spacing + spacing * 0.5;
        if bx < clip.left() - 6.0 || bx > clip.right() + 6.0 {
            continue;
        }
        let y = sag(bx).round() + 2.0;
        let color = BULB_COLORS[i.rem_euclid(4) as usize];
        // Socket.
        painter.rect_filled(
            Rect::from_min_size(Pos2::new(bx - 2.0, y), Vec2::new(4.0, 2.0)),
            Rounding::ZERO,
            Color32::from_rgb(0x30, 0x30, 0x30),
        );
        let bulb = Rect::from_min_size(Pos2::new(bx - 3.0, y + 2.0), Vec2::new(6.0, 7.0));
        if bulb_lit(i, time) {
            painter.rect_filled(bulb.expand(3.0), Rounding::ZERO, color.gamma_multiply(0.18));
            painter.rect_filled(bulb, Rounding::ZERO, color);
            painter.rect_filled(
                Rect::from_min_size(bulb.min + Vec2::new(1.0, 1.0), Vec2::new(2.0, 2.0)),
                Rounding::ZERO,
                Color32::from_white_alpha(170),
            );
        } else {
            painter.rect_filled(bulb, Rounding::ZERO, color.gamma_multiply(0.35));
        }
    }
}

// ---------------------------------------------------------------------------
// Pixel sprites
// ---------------------------------------------------------------------------

/// Sprite palette. `.` is transparent; `c` is creeper camo (picked per
/// pixel); `1`–`4` are twinkling tree bulbs.
fn palette(ch: char) -> Option<Color32> {
    Some(match ch {
        'R' => RED,
        'r' => RED_DARK,
        'W' => SNOW,
        'w' => SNOW_SHADE,
        'H' => Color32::from_rgb(0x3B, 0x26, 0x12), // hair
        'S' => Color32::from_rgb(0xC6, 0x92, 0x72), // skin
        's' => Color32::from_rgb(0xA6, 0x74, 0x58), // skin shade
        'E' => Color32::from_rgb(0xF4, 0xF4, 0xF4), // eye white
        'B' => Color32::from_rgb(0x4A, 0x3C, 0x9C), // eye
        'N' => Color32::from_rgb(0x8A, 0x56, 0x3E), // nose
        'M' => Color32::from_rgb(0x6A, 0x3A, 0x2A), // mouth
        'G' => Color32::from_rgb(0x2E, 0x8B, 0x3A), // green
        'g' => Color32::from_rgb(0x1E, 0x5E, 0x28), // dark green
        'P' => Color32::from_rgb(0x3A, 0x3C, 0x8E), // trousers
        'p' => Color32::from_rgb(0x2A, 0x2C, 0x6E),
        'K' => Color32::from_rgb(0x4A, 0x4A, 0x4A), // shoes
        'F' => Color32::from_rgb(0x16, 0x22, 0x12), // creeper face
        'O' => Color32::from_rgb(0xE0, 0x8A, 0x1E), // pumpkin
        'o' => Color32::from_rgb(0xB0, 0x64, 0x12),
        'Y' => Color32::from_rgb(0xFF, 0xD8, 0x4A), // candle glow / gold
        'T' => Color32::from_rgb(0x6B, 0x4A, 0x2B), // stick / trunk
        't' => Color32::from_rgb(0x4A, 0x32, 0x1C),
        'Q' => Color32::from_rgb(0xF0, 0xA4, 0xA4), // pig
        'q' => Color32::from_rgb(0xD4, 0x84, 0x8A),
        'A' => Color32::from_rgb(0x7A, 0x52, 0x30), // antler
        'X' => Color32::from_rgb(0xFF, 0x2E, 0x2E), // red nose
        'k' => Color32::from_rgb(0x14, 0x14, 0x14), // black
        'U' => Color32::from_rgb(0x3A, 0x6E, 0xC8), // blue present
        'u' => Color32::from_rgb(0x2A, 0x50, 0x9A),
        'V' => Color32::from_rgb(0x8E, 0x4C, 0xC8), // purple present
        _ => return None,
    })
}

const CREEPER_CAMO: [Color32; 4] = [
    Color32::from_rgb(0x6F, 0xBF, 0x5A),
    Color32::from_rgb(0x57, 0xA8, 0x44),
    Color32::from_rgb(0x43, 0x8A, 0x33),
    Color32::from_rgb(0x35, 0x6B, 0x28),
];

/// Steve in a Santa hat and a Christmas sweater (16 x 37).
const STEVE: &[&str] = &[
    "............WW..",
    "..........RRWW..",
    "........RRRR....",
    "......RRRRRR....",
    "....RRRRRRRRR...",
    "...WWWWWWWWWW...",
    "....HSSSSSSH....",
    "....SSSSSSSS....",
    "....SEBSSBES....",
    "....SSSNNSSS....",
    "....SSMSSMSS....",
    "....SSMMMMSS....",
    "....sSSSSSSs....",
    "RRRRRRRWWRRRRRRR",
    "RRRRRRRRRRRRRRRR",
    "RWRRRWRRRRWRRRWR",
    "WWWWWWWWWWWWWWWW",
    "GRGRGRGRGRGRGRGR",
    "WWWWWWWWWWWWWWWW",
    "RRRRRRRWWRRRRRRR",
    "RRRRRRWRRWRRRRRR",
    "RRRRRRRWWRRRRRRR",
    "GGGGRRRRRRRRGGGG",
    "SSSSRRRRRRRRSSSS",
    "sSSsGGGGGGGGsSSs",
    "....PPPPpPPP....",
    "....PPPPpPPP....",
    "....PPPPpPPP....",
    "....PPPPpPPP....",
    "....PPPPpPPP....",
    "....PPPPpPPP....",
    "....PPPPpPPP....",
    "....PPPPpPPP....",
    "....pPPPppPP....",
    "....pPPPppPP....",
    "....KKKKKKKK....",
    "....KKKKKKKK....",
];

/// A creeper in a Santa hat and a striped scarf (10 x 32).
const CREEPER: &[&str] = &[
    "........WW",
    "......RRWW",
    "....RRRRR.",
    "..RRRRRRR.",
    "WWWWWWWWWW",
    ".cccccccc.",
    ".cFFccFFc.",
    ".cFFccFFc.",
    ".cccFFccc.",
    ".ccFFFFcc.",
    ".ccFFFFcc.",
    ".ccFccFcc.",
    ".cccccccc.",
    ".RRWWRRWWR",
    ".cccccRWc.",
    ".cccccWRc.",
    ".cccccRWc.",
    ".cccccWRc.",
    ".cccccRWc.",
    ".cccccccc.",
    ".cccccccc.",
    ".cccccccc.",
    ".cccccccc.",
    ".cccccccc.",
    ".cccccccc.",
    ".cccccccc.",
    ".cccc.ccc.",
    ".cccc.ccc.",
    ".cccc.ccc.",
    ".cccc.ccc.",
    ".cccc.ccc.",
    ".cccc.ccc.",
];

/// A snow golem with a scarf (18 x 27).
const SNOW_GOLEM: &[&str] = &[
    "........Tt........",
    ".....oOOOOOOo.....",
    ".....OOOoOOOO.....",
    ".....OYYOOYYO.....",
    ".....OYYOOYYO.....",
    ".....OOOOOOOO.....",
    ".....OYOYYOYO.....",
    ".....OOYYYYOO.....",
    ".....oOOOOOOo.....",
    "....RRGGRRGGRR....",
    "T...wWWWWWWWWw...T",
    ".T..WWWWRGWWWW..T.",
    "..TTWWWWGRWWWWTT..",
    "....WWWWRGWWWW....",
    "....WWWWWWWWWW....",
    "....wWWWWWWWWw....",
    ".....wwwwwwww.....",
    "...wWWWWWWWWWWw...",
    "...WWWWWWWWWWWW...",
    "...WWWWWWWWWWWW...",
    "...WWWWWWWWWWWW...",
    "...WWWWWWWWWWWW...",
    "...WWWWWWWWWWWW...",
    "...WWWWWWWWWWWW...",
    "...wWWWWWWWWWWw...",
    "...wwWWWWWWWWww...",
    "....wwwwwwwwww....",
];

/// A pig dressed as a reindeer: antlers and a red nose (20 x 15).
const REINDEER_PIG: &[&str] = &[
    "A....A..............",
    "AA..AA..............",
    ".AAAA...............",
    "qQQQQQQq............",
    "QQQQQQQQqQQQQQQQQQQq",
    "QkEQQQQQQQQQQQQQQQQQ",
    "QQQQQQQQQQQQQQQQQQQQ",
    "XXXQQQQQRRRRRRRQQQQQ",
    "XXXQQQQQRYRRRYRQQQQq",
    "QQQQQQQQQQQQQQQQQQQQ",
    "qQQQQQQqqQQQQQQQQQQq",
    "....qq.qq....qq.qq..",
    "....qq.qq....qq.qq..",
    "....qq.qq....qq.qq..",
    "....kk.kk....kk.kk..",
];

/// Draw a sprite with its feet (bottom row) at `foot` (centered on x).
/// `dim` blends the colors towards `bg` so the scene stays a backdrop.
fn paint_sprite(
    painter: &Painter,
    rows: &[&str],
    foot: Pos2,
    px: f32,
    bg: Color32,
    dim: f32,
    time: f64,
) {
    let w = rows.iter().map(|r| r.len()).max().unwrap_or(0) as f32;
    let h = rows.len() as f32;
    let origin = Pos2::new((foot.x - w * px / 2.0).round(), (foot.y - h * px).round());
    for (y, row) in rows.iter().enumerate() {
        for (x, ch) in row.chars().enumerate() {
            let color = match ch {
                'c' => Some(CREEPER_CAMO[(hash(x as u32, y as u32) % 4) as usize]),
                '1'..='4' => {
                    let i = ch as i32 - '1' as i32;
                    let idx = (x * 7 + y * 3) as i32 + i;
                    Some(if bulb_lit(idx, time) {
                        BULB_COLORS[i as usize]
                    } else {
                        BULB_COLORS[i as usize].gamma_multiply(0.45)
                    })
                }
                _ => palette(ch),
            };
            if let Some(color) = color {
                painter.rect_filled(
                    Rect::from_min_size(
                        origin + Vec2::new(x as f32 * px, y as f32 * px),
                        Vec2::splat(px),
                    ),
                    Rounding::ZERO,
                    blend(color, bg, dim),
                );
            }
        }
    }
}

/// `a` blended `t` of the way towards `b` (opaque result).
fn blend(a: Color32, b: Color32, t: f32) -> Color32 {
    let mix = |x: u8, y: u8| (x as f32 + (y as f32 - x as f32) * t).round() as u8;
    Color32::from_rgba_unmultiplied(
        mix(a.r(), b.r()),
        mix(a.g(), b.g()),
        mix(a.b(), b.b()),
        a.a(),
    )
}

/// A decorated spruce (star, bulbs, snow on the branch tips), generated
/// as sprite rows: `tiers` stacked triangles.
fn tree_rows() -> Vec<String> {
    let width = 23usize;
    let mid = width / 2;
    let mut rows: Vec<String> = Vec::new();
    // The star.
    for pattern in ["...Y...", "..YYY..", "...Y..."] {
        let mut row = vec!['.'; width];
        for (i, ch) in pattern.chars().enumerate() {
            if ch == 'Y' {
                row[mid - 3 + i] = 'Y';
            }
        }
        rows.push(row.into_iter().collect());
    }
    // Three tiers of branches, each wider than the last.
    let tiers = [(1usize, 6usize), (3, 8), (5, 10)];
    let mut bulb = 0usize;
    for (t, &(top_half, bottom_half)) in tiers.iter().enumerate() {
        let height = bottom_half - top_half + 1;
        for r in 0..height {
            let half = top_half + r;
            let mut row = vec!['.'; width];
            for (x, px) in row
                .iter_mut()
                .enumerate()
                .take(mid + half + 1)
                .skip(mid - half)
            {
                *px = if (x + r + t) % 4 == 0 { 'g' } else { 'G' };
            }
            // Snow on the tier's lowest row tips.
            if r == height - 1 {
                row[mid - half] = 'W';
                row[mid + half] = 'W';
                row[mid - half + 1] = 'w';
                row[mid + half - 1] = 'w';
            }
            // Bulbs on alternating rows, spread across the width.
            if r % 2 == 1 {
                let mut x = mid - half + 1 + (r + t) % 3;
                while x < mid + half {
                    let ch = char::from(b'1' + (bulb % 4) as u8);
                    row[x] = ch;
                    bulb += 1;
                    x += 4;
                }
            }
            rows.push(row.into_iter().collect());
        }
    }
    // The trunk.
    for _ in 0..3 {
        let mut row = vec!['.'; width];
        row[mid - 1] = 'T';
        row[mid] = 'T';
        row[mid + 1] = 't';
        rows.push(row.into_iter().collect());
    }
    rows
}

/// A present: `body`/`shade` box with a `ribbon` cross and bow.
fn present_rows(w: usize, h: usize, body: char, shade: char, ribbon: char) -> Vec<String> {
    let mid = w / 2;
    let mut rows = Vec::new();
    let mut bow = vec!['.'; w];
    bow[mid - 1] = ribbon;
    bow[mid + 1] = ribbon;
    rows.push(bow.into_iter().collect::<String>());
    for y in 0..h {
        let row: String = (0..w)
            .map(|x| {
                if x == mid || y == h / 3 {
                    ribbon
                } else if x == w - 1 || y == h - 1 {
                    shade
                } else {
                    body
                }
            })
            .collect();
        rows.push(row);
    }
    rows
}

/// The festive scene along the bottom of the main pane: a snow drift with
/// the characters, the tree and presents standing on it. `bg` is the pane
/// color (sprites are blended slightly towards it so the scene reads as
/// a backdrop behind the content).
pub fn paint_scene(ctx: &egui::Context, painter: &Painter, rect: Rect, bg: Color32) {
    let time = ctx.input(|i| i.time);
    let (base, amp, seed) = (14.0, 16.0, 7);
    let dim = 0.22;
    let px = 3.0;
    let w = rect.width();
    let at = |frac: f32| rect.left() + w * frac;
    let ground = |x: f32| ground_at(rect, x, base, amp, seed);
    // A gentle idle bob (one pixel, staggered).
    let bob = |i: u32| -> f32 {
        if ((time * 0.9 + i as f64 * 0.37) % 2.0) < 1.0 {
            0.0
        } else {
            -px
        }
    };

    let tree = tree_rows();
    let tree_refs: Vec<&str> = tree.iter().map(String::as_str).collect();
    let presents = [
        present_rows(9, 7, 'R', 'r', 'Y'),
        present_rows(7, 6, 'U', 'u', 'W'),
        present_rows(7, 8, 'G', 'g', 'R'),
        present_rows(9, 6, 'V', 'u', 'Y'),
    ];

    // Narrow panes get fewer actors.
    let mut actors: Vec<(&[&str], f32, f32, Option<u32>)> = Vec::new(); // rows, x, px, bob
    if w >= 520.0 {
        actors.push((CREEPER, at(0.08), px, Some(1)));
        actors.push((REINDEER_PIG, at(0.24), px, Some(2)));
    }
    actors.push((STEVE, at(0.52), px, Some(0)));
    actors.push((&tree_refs, at(0.70), 4.0, None));
    actors.push((SNOW_GOLEM, at(0.88), px, Some(3)));

    for (rows, x, size, b) in &actors {
        let y = ground(*x) + b.map(bob).unwrap_or(0.0);
        paint_sprite(painter, rows, Pos2::new(*x, y), *size, bg, dim, time);
    }
    // Presents under the tree.
    for (i, offset) in [-46.0f32, -26.0, 30.0, 50.0].iter().enumerate() {
        let x = at(0.70) + offset;
        let rows: Vec<&str> = presents[i].iter().map(String::as_str).collect();
        paint_sprite(painter, &rows, Pos2::new(x, ground(x)), px, bg, dim, time);
    }
    paint_drift(painter, rect, base, amp, seed);
}

/// A Santa hat on top of a square pixel icon (`icon` = the icon rect; the
/// hat sits on its top third and pokes above it).
pub fn paint_santa_hat(painter: &Painter, icon: Rect) {
    const HAT: [&str; 6] = [
        "..........WW",
        "........RRWW",
        "......RRRR..",
        "...RRRRRRR..",
        ".RRRRRRRRRR.",
        "WWWWWWWWWWWW",
    ];
    let px = icon.width() / 10.0;
    let origin = Pos2::new(icon.left() - px, icon.top() - 4.0 * px);
    for (y, row) in HAT.iter().enumerate() {
        for (x, ch) in row.chars().enumerate() {
            if let Some(color) = palette(ch) {
                painter.rect_filled(
                    Rect::from_min_size(
                        origin + Vec2::new(x as f32 * px, y as f32 * px),
                        Vec2::splat(px),
                    ),
                    Rounding::ZERO,
                    color,
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check_sprite(name: &str, rows: &[&str]) {
        let w = rows[0].len();
        for (i, row) in rows.iter().enumerate() {
            assert_eq!(row.len(), w, "{name} row {i} has the wrong width");
            for ch in row.chars() {
                assert!(
                    ch == '.' || ch == 'c' || ('1'..='4').contains(&ch) || palette(ch).is_some(),
                    "{name} row {i}: unknown pixel {ch:?}"
                );
            }
        }
    }

    #[test]
    fn sprites_are_rectangular_with_known_colors() {
        check_sprite("steve", STEVE);
        check_sprite("creeper", CREEPER);
        check_sprite("snow golem", SNOW_GOLEM);
        check_sprite("reindeer pig", REINDEER_PIG);
        let tree = tree_rows();
        check_sprite("tree", &tree.iter().map(String::as_str).collect::<Vec<_>>());
        let present = present_rows(9, 7, 'R', 'r', 'Y');
        check_sprite(
            "present",
            &present.iter().map(String::as_str).collect::<Vec<_>>(),
        );
    }

    #[test]
    fn snowflakes_stay_on_screen_and_move() {
        let screen = Rect::from_min_size(Pos2::ZERO, Vec2::new(1280.0, 800.0));
        let n = flake_count(screen);
        assert!((40..=400).contains(&n));
        let mut moved = 0;
        for i in 0..n {
            let (a, size, alpha) = flake(i, screen, 10.0);
            let (b, _, _) = flake(i, screen, 10.5);
            assert!(a.x >= -20.0 && a.x <= 1300.0 && a.y >= -20.0 && a.y <= 820.0);
            assert!((2.0..=4.0).contains(&size) && alpha > 0.0 && alpha <= 1.0);
            if a != b {
                moved += 1;
            }
        }
        assert!(moved > n * 9 / 10, "snow must fall: {moved}/{n} moved");
    }

    #[test]
    fn today_is_a_valid_date() {
        let (month, day) = today_month_day();
        assert!((1..=12).contains(&month) && (1..=31).contains(&day));
    }

    #[test]
    fn the_flag_round_trips_through_the_context() {
        let ctx = egui::Context::default();
        assert!(!is_active(&ctx));
        set_active(&ctx, true);
        assert!(is_active(&ctx));
        set_active(&ctx, false);
        assert!(!is_active(&ctx));
    }
}
