use std::fs;
use std::path::Path;

fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xffff_ffff;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xedb8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let mut a: u32 = 1;
    let mut b: u32 = 0;
    for &byte in data {
        a = (a + byte as u32) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

fn png_chunk(kind: &[u8; 4], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(12 + payload.len());
    out.extend_from_slice(&(payload.len() as u32).to_be_bytes());
    out.extend_from_slice(kind);
    out.extend_from_slice(payload);
    let mut crc_input = Vec::with_capacity(4 + payload.len());
    crc_input.extend_from_slice(kind);
    crc_input.extend_from_slice(payload);
    out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
    out
}

/// 生成 32x32 鲸鱼蓝图标像素（RGBA）。
fn make_icon_rgba() -> Vec<u8> {
    let size = 32usize;
    let mut rgba = vec![0u8; size * size * 4];
    for y in 0..size {
        for x in 0..size {
            let idx = (y * size + x) * 4;
            let dx = (x as f32) - 15.5;
            let dy = (y as f32) - 15.5;
            let dist = (dx * dx + dy * dy).sqrt();
            if dist <= 14.5 {
                // 渐变海蓝底 + 白色小鲸鱼气泡高光
                let t = y as f32 / 31.0;
                let r = (24.0 + t * 20.0) as u8;
                let g = (118.0 + t * 48.0) as u8;
                let b = (232.0 - t * 22.0) as u8;
                let inner_eye = ((x as f32 - 12.0).powi(2) + (y as f32 - 13.0).powi(2)).sqrt() < 2.2
                    || ((x as f32 - 20.0).powi(2) + (y as f32 - 13.0).powi(2)).sqrt() < 2.2;
                let smile = y >= 18 && y <= 21 && x >= 11 && x <= 20;
                if inner_eye || smile {
                    rgba[idx] = 240;
                    rgba[idx + 1] = 248;
                    rgba[idx + 2] = 255;
                    rgba[idx + 3] = 255;
                } else {
                    rgba[idx] = r;
                    rgba[idx + 1] = g;
                    rgba[idx + 2] = b;
                    rgba[idx + 3] = 255;
                }
            }
        }
    }
    rgba
}

fn encode_png_32x32(rgba: &[u8]) -> Vec<u8> {
    let mut raw = Vec::with_capacity(32 * (1 + 32 * 4));
    for y in 0..32 {
        raw.push(0); // filter type 0
        let row_start = y * 32 * 4;
        raw.extend_from_slice(&rgba[row_start..row_start + 32 * 4]);
    }
    // 无压缩 zlib store block
    let mut zlib = Vec::with_capacity(2 + 5 + raw.len() + 4);
    zlib.push(0x78);
    zlib.push(0x01);
    zlib.push(0x01); // final stored block
    let len = raw.len() as u16;
    zlib.extend_from_slice(&len.to_le_bytes());
    zlib.extend_from_slice(&(!len).to_le_bytes());
    zlib.extend_from_slice(&raw);
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = Vec::new();
    png.extend_from_slice(&[137, 80, 78, 71, 13, 10, 26, 10]);
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&32u32.to_be_bytes());
    ihdr.extend_from_slice(&32u32.to_be_bytes());
    ihdr.push(8); // bit depth
    ihdr.push(6); // RGBA
    ihdr.push(0);
    ihdr.push(0);
    ihdr.push(0);
    png.extend_from_slice(&png_chunk(b"IHDR", &ihdr));
    png.extend_from_slice(&png_chunk(b"IDAT", &zlib));
    png.extend_from_slice(&png_chunk(b"IEND", &[]));
    png
}

fn encode_ico_from_png(png: &[u8]) -> Vec<u8> {
    let mut ico = Vec::with_capacity(22 + png.len());
    // ICONDIR
    ico.extend_from_slice(&0u16.to_le_bytes());
    ico.extend_from_slice(&1u16.to_le_bytes());
    ico.extend_from_slice(&1u16.to_le_bytes());
    // ICONDIRENTRY (PNG-in-ICO, Windows Vista+ & Tauri native support)
    ico.push(32); // width
    ico.push(32); // height
    ico.push(0); // color count
    ico.push(0); // reserved
    ico.extend_from_slice(&1u16.to_le_bytes()); // planes
    ico.extend_from_slice(&32u16.to_le_bytes()); // bpp
    ico.extend_from_slice(&(png.len() as u32).to_le_bytes());
    ico.extend_from_slice(&22u32.to_le_bytes()); // offset
    ico.extend_from_slice(png);
    ico
}

fn ensure_icons() {
    let icons_dir = Path::new("icons");
    let png_path = icons_dir.join("icon.png");
    let ico_path = icons_dir.join("icon.ico");
    if png_path.is_file() && ico_path.is_file() {
        return;
    }
    let _ = fs::create_dir_all(icons_dir);
    let rgba = make_icon_rgba();
    let png = encode_png_32x32(&rgba);
    let ico = encode_ico_from_png(&png);
    let _ = fs::write(&png_path, &png);
    let _ = fs::write(&ico_path, &ico);
}

fn main() {
    ensure_icons();
    tauri_build::build();
}
