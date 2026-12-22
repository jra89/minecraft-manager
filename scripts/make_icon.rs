//! Icon generator for MC Manager.
//!
//! Draws a 16x16 pixel-art grass block with a creeper face and writes:
//!
//! - `assets/icon/icon.png` — 256x256 window icon (also embedded into the
//!   binary via `include_bytes!` as a runtime fallback), and
//! - `assets/icon/icon.ico` — multi-size Windows icon (16/32/48/64/256,
//!   PNG-compressed entries) that `build.rs` embeds into the `.exe`.
//!
//! Run from the repository root:
//!
//! ```sh
//! cargo run --features icon-gen --bin make_icon
//! ```
//!
//! The script is deliberately self-contained: the art is a 16x16 grid, the
//! PNG (RGBA8, filter type 0, zlib via `flate2`) and the ICO container are
//! written by hand — no image tools or extra crates are required to keep
//! the icons reproducible. `cargo test --features icon-gen` verifies the
//! output by decoding it with the `png` crate.

use std::io::Write;
use std::path::Path;

use flate2::write::ZlibEncoder;
use flate2::Compression;

type Rgb = (u8, u8, u8);

const GRID: usize = 16;
const GRASS_ROWS: usize = 5;

/// Classic creeper face on an 8x8 grid (1 = dark face pixel).
const CREEPER_FACE: [[u8; 8]; 8] = [
    [0, 0, 0, 0, 0, 0, 0, 0],
    [0, 0, 0, 0, 0, 0, 0, 0],
    [0, 1, 1, 0, 0, 1, 1, 0], // eyes
    [0, 1, 1, 0, 0, 1, 1, 0], // eyes
    [0, 0, 0, 1, 1, 0, 0, 0], // nose
    [0, 0, 1, 1, 1, 1, 0, 0], // mouth
    [0, 0, 1, 0, 0, 1, 0, 0], // mouth corners
    [0, 0, 0, 0, 0, 0, 0, 0],
];

// Palette (classic Minecraft grass/dirt tones).
const GRASS_A: Rgb = (125, 200, 90);
const GRASS_B: Rgb = (100, 176, 66);
const GRASS_EDGE: Rgb = (86, 148, 54);
const DIRT_A: Rgb = (135, 95, 67);
const DIRT_B: Rgb = (119, 83, 57);
const DIRT_C: Rgb = (147, 107, 75);
const DIRT_SHADOW: Rgb = (88, 60, 42);
const FACE_COLOR: Rgb = (25, 45, 20);

/// Base color of grid cell `(row, col)` before the creeper face overlay.
fn base_cell(row: usize, col: usize) -> Rgb {
    if row < GRASS_ROWS - 1 {
        // Grass top: two-tone speckle.
        let v = (row * 5 + col * 3 + (row * col) % 7) % 8;
        if v < 5 {
            GRASS_A
        } else {
            GRASS_B
        }
    } else if row == GRASS_ROWS - 1 {
        // Ragged grass-to-dirt transition row.
        if (col * 7 + 3).is_multiple_of(5) {
            GRASS_A
        } else {
            GRASS_EDGE
        }
    } else if row < GRID - 1 {
        // Dirt: three-tone speckle.
        let v = (row * 7 + col * 13 + row * col * 3) % 10;
        if v < 6 {
            DIRT_A
        } else if v < 9 {
            DIRT_B
        } else {
            DIRT_C
        }
    } else {
        DIRT_SHADOW // bottom edge row
    }
}

/// Final color of grid cell `(row, col)`: base + block shading + face.
fn cell(row: usize, col: usize) -> Rgb {
    let (mut r, mut g, mut b) = base_cell(row, col);

    // Simple block shading: right edge a bit darker, bottom-right corner
    // darkest. (The face never reaches the last column/row.)
    if col == GRID - 1 {
        let f = 87u16; // ~13% darker
        r = (r as u16 * f / 100) as u8;
        g = (g as u16 * f / 100) as u8;
        b = (b as u16 * f / 100) as u8;
    }
    if col == GRID - 1 && row == GRID - 1 {
        let f = 90u16; // stacked ~12% extra
        r = (r as u16 * f / 100) as u8;
        g = (g as u16 * f / 100) as u8;
        b = (b as u16 * f / 100) as u8;
    }

    // Creeper face: 2x scale of the 8x8, centered in the dirt area
    // (face rows 7..=14, cols 4..=11).
    if (7..=14).contains(&row) && (4..=11).contains(&col) && CREEPER_FACE[row - 7][col - 4] == 1 {
        FACE_COLOR
    } else {
        (r, g, b)
    }
}

/// Render the icon at `scale` pixels per grid cell as RGBA8 (opaque).
fn render(scale: usize) -> (Vec<u8>, usize) {
    let dim = GRID * scale;
    let mut px = vec![0u8; dim * dim * 4];
    for y in 0..dim {
        for x in 0..dim {
            let (r, g, b) = cell(y / scale, x / scale);
            let i = (y * dim + x) * 4;
            px[i] = r;
            px[i + 1] = g;
            px[i + 2] = b;
            px[i + 3] = 255;
        }
    }
    (px, dim)
}

/// CRC-32 (zlib/ISO 3309, polynomial 0xEDB88320) as used by PNG chunks.
fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

fn png_chunk(tag: &[u8; 4], data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + data.len());
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(data);
    out.extend_from_slice(&crc32(&out[4..]).to_be_bytes());
    out
}

/// Encode RGBA8 pixels as a PNG (8-bit, color type 6, no interlace,
/// filter type 0 on every scanline, zlib-compressed IDAT).
fn encode_png(rgba: &[u8], dim: usize) -> Vec<u8> {
    let row_len = dim * 4;
    let mut raw = Vec::with_capacity((row_len + 1) * dim);
    for y in 0..dim {
        raw.push(0); // filter: none
        raw.extend_from_slice(&rgba[y * row_len..(y + 1) * row_len]);
    }

    let mut encoder = ZlibEncoder::new(Vec::new(), Compression::fast());
    encoder.write_all(&raw).expect("zlib write");
    let idat = encoder.finish().expect("zlib finish");

    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&(dim as u32).to_be_bytes());
    ihdr.extend_from_slice(&(dim as u32).to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(6); // color type: RGBA
    ihdr.push(0); // compression
    ihdr.push(0); // filter
    ihdr.push(0); // interlace

    let mut out = Vec::with_capacity(8 + idat.len() + 64);
    out.extend_from_slice(&[0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A]);
    out.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
    out.extend_from_slice(&png_chunk(b"IDAT", &idat));
    out.extend_from_slice(&png_chunk(b"IEND", &[]));
    out
}

/// Encode a Windows ICO with one PNG-compressed entry per size
/// (supported by Windows since Vista; required for 256x256).
fn encode_ico(pngs: &[Vec<u8>], sizes: &[usize]) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(&0u16.to_le_bytes()); // reserved
    out.extend_from_slice(&1u16.to_le_bytes()); // type: icon
    out.extend_from_slice(&(sizes.len() as u16).to_le_bytes());

    let mut offset = 6usize + 16 * sizes.len();
    for (i, size) in sizes.iter().enumerate() {
        let dim = if *size >= 256 { 0 } else { *size as u8 };
        out.push(dim); // width (0 => 256)
        out.push(dim); // height (0 => 256)
        out.push(0); // no color palette
        out.push(0); // reserved
        out.extend_from_slice(&1u16.to_le_bytes()); // planes
        out.extend_from_slice(&32u16.to_le_bytes()); // bits per pixel
        out.extend_from_slice(&(pngs[i].len() as u32).to_le_bytes());
        out.extend_from_slice(&(offset as u32).to_le_bytes());
        offset += pngs[i].len();
    }
    for png in pngs {
        out.extend_from_slice(png);
    }
    out
}

fn main() {
    let out_dir = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("assets")
        .join("icon");
    std::fs::create_dir_all(&out_dir).expect("create assets/icon/");

    let sizes = [16usize, 32, 48, 64, 256];
    let pngs: Vec<Vec<u8>> = sizes
        .iter()
        .map(|s| encode_png(&render(s / GRID).0, *s))
        .collect();

    let big = out_dir.join("icon.png");
    std::fs::write(&big, &pngs[4]).expect("write icon.png");
    let ico = out_dir.join("icon.ico");
    std::fs::write(&ico, encode_ico(&pngs, &sizes)).expect("write icon.ico");

    println!("wrote {} ({} bytes)", big.display(), pngs[4].len());
    println!(
        "wrote {} ({} bytes, sizes {})",
        ico.display(),
        std::fs::metadata(&ico).unwrap().len(),
        sizes
            .iter()
            .map(usize::to_string)
            .collect::<Vec<_>>()
            .join("/"),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn decode_png_rgba(bytes: &[u8]) -> (usize, usize, Vec<u8>) {
        let mut reader = png::Decoder::new(Cursor::new(bytes))
            .read_info()
            .expect("read png header");
        let size = reader.output_buffer_size().expect("buffer size");
        let mut buf = vec![0u8; size];
        let info = reader.next_frame(&mut buf).expect("decode frame");
        assert_eq!(
            (info.color_type, info.bit_depth),
            (png::ColorType::Rgba, png::BitDepth::Eight),
            "our PNGs are always RGBA8"
        );
        (
            info.width as usize,
            info.height as usize,
            buf[..info.buffer_size()].to_vec(),
        )
    }

    #[test]
    fn crc32_matches_known_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn grid_is_a_grass_block_with_creeper_face() {
        // Grass zone (rows 0..=3): green-dominant.
        for c in 0..GRID {
            for r in 0..GRASS_ROWS - 1 {
                let (cr, cg, cb) = cell(r, c);
                assert!(cg > cr && cg > cb, "grass cell ({r},{c}) is green");
            }
        }
        // Dirt zone away from the face: brown-dominant.
        for (r, c) in [(6, 0), (6, 15), (13, 0), (14, 15), (8, 13)] {
            let (cr, cg, cb) = cell(r, c);
            assert!(cr > cg && cg > cb, "dirt cell ({r},{c}) is brown");
        }
        // Eyes: 2x2 blocks at face rows 2..=3, cols 1..=2 / 5..=6.
        for (dr, dc) in [
            (2, 1),
            (2, 2),
            (3, 1),
            (3, 2),
            (2, 5),
            (2, 6),
            (3, 5),
            (3, 6),
        ] {
            assert_eq!(cell(7 + dr, 4 + dc), FACE_COLOR, "eye at face ({dr},{dc})");
        }
        // Between the eyes is not face.
        assert_ne!(cell(9, 7), FACE_COLOR);
        // Mouth: nose (4, 3..=4), bar (5, 2..=5), corners (6, 2) and (6, 5).
        for (dr, dc) in [
            (4, 3),
            (4, 4),
            (5, 2),
            (5, 3),
            (5, 4),
            (5, 5),
            (6, 2),
            (6, 5),
        ] {
            assert_eq!(
                cell(7 + dr, 4 + dc),
                FACE_COLOR,
                "mouth at face ({dr},{dc})"
            );
        }
        // The mouth center is open (the frown).
        assert_ne!(cell(7 + 6, 4 + 3), FACE_COLOR);
        // Opaque square: corners fully opaque, no transparency anywhere.
        let (px, dim) = render(1);
        assert_eq!(dim, GRID);
        assert!(px.iter().enumerate().all(|(i, v)| i % 4 != 3 || *v == 255));
    }

    #[test]
    fn png_roundtrips_through_a_real_decoder() {
        let (rgba, dim) = render(16);
        let bytes = encode_png(&rgba, dim);
        let (w, h, decoded) = decode_png_rgba(&bytes);
        assert_eq!((w, h), (256, 256));
        assert_eq!(decoded, rgba);
    }

    #[test]
    fn every_ico_size_is_a_valid_scaled_png() {
        let sizes = [16usize, 32, 48, 64, 256];
        for s in sizes {
            assert_eq!(s % GRID, 0, "{s} is a whole multiple of the 16x16 grid");
        }
        let pngs: Vec<Vec<u8>> = sizes
            .iter()
            .map(|s| encode_png(&render(s / GRID).0, *s))
            .collect();
        let ico = encode_ico(&pngs, &sizes);

        assert_eq!(&ico[0..2], &0u16.to_le_bytes()); // reserved
        assert_eq!(&ico[2..4], &1u16.to_le_bytes()); // type: icon
        assert_eq!(&ico[4..6], &5u16.to_le_bytes()); // 5 entries

        let mut offset = 6usize + 16 * sizes.len();
        for (i, size) in sizes.iter().enumerate() {
            let e = 6 + i * 16;
            let dim = if *size >= 256 { 0 } else { *size as u8 };
            assert_eq!(ico[e], dim, "width field of entry {i}");
            assert_eq!(ico[e + 1], dim, "height field of entry {i}");
            assert_eq!(&ico[e + 4..e + 6], &1u16.to_le_bytes(), "planes");
            assert_eq!(&ico[e + 6..e + 8], &32u16.to_le_bytes(), "bpp");
            let blob_len = u32::from_le_bytes(ico[e + 8..e + 12].try_into().unwrap()) as usize;
            let blob_off = u32::from_le_bytes(ico[e + 12..e + 16].try_into().unwrap()) as usize;
            assert_eq!(blob_off, offset, "offset of entry {i}");
            assert_eq!(&ico[blob_off..blob_off + blob_len], pngs[i], "blob {i}");
            let (w, h, decoded) = decode_png_rgba(&ico[blob_off..blob_off + blob_len]);
            assert_eq!((w, h), (*size, *size), "entry {i} dimensions");
            let (expected, _) = render(size / GRID);
            assert_eq!(decoded, expected, "entry {i} pixels");
            offset += blob_len;
        }
        assert_eq!(offset, ico.len(), "no trailing bytes");
    }
}
