//! 2nd-cursor image: the user's XCursor theme pointer, mirrored; drawn arrow as fallback.

use crate::config::Ghost;

#[derive(Clone, Debug)]
pub struct CursorImage {
    /// ARGB8888 little-endian (B,G,R,A bytes), premultiplied.
    pub pixels: Vec<u8>,
    /// Buffer size in px (multiple of scale).
    pub buf_size: (u32, u32),
    /// Surface size in logical px.
    pub logical: (u32, u32),
    /// Hotspot in logical px.
    pub hot: (f64, f64),
}

fn parse_tint(s: &str) -> Option<[u8; 3]> {
    let h = s.trim().trim_start_matches('#');
    if h.len() != 6 {
        return None;
    }
    let v = u32::from_str_radix(h, 16).ok()?;
    Some([(v >> 16) as u8, (v >> 8) as u8, v as u8])
}

/// niri's own cursor settings (`cursor { xcursor-theme ..; xcursor-size .. }`), defaults
/// "default"/24. niri sets $XCURSOR_* only for processes it spawns, so a systemd service can see
/// different values than the cursor niri draws.
fn niri_cursor() -> Option<(Option<String>, Option<u32>)> {
    std::env::var_os("NIRI_SOCKET")?;
    let path = std::env::var_os("NIRI_CONFIG").map(std::path::PathBuf::from).or_else(|| {
        let base =
            std::env::var_os("XDG_CONFIG_HOME").map(std::path::PathBuf::from).or_else(|| {
                std::env::var_os("HOME").map(|h| std::path::Path::new(&h).join(".config"))
            })?;
        Some(base.join("niri/config.kdl"))
    })?;
    let (mut theme, mut size) = (None, None);
    scan_niri(&path, &mut theme, &mut size, 0);
    Some((Some(theme.unwrap_or_else(|| "default".into())), Some(size.unwrap_or(24))))
}

fn scan_niri(
    path: &std::path::Path,
    theme: &mut Option<String>,
    size: &mut Option<u32>,
    depth: u32,
) {
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let quoted = |s: &str| s.split('"').nth(1).map(str::to_string);
    for line in text.lines() {
        let l = line.trim();
        if l.starts_with("//") {
            continue;
        }
        let mut words = l.split_whitespace();
        match words.next() {
            Some("xcursor-theme") => *theme = quoted(l).or(theme.take()),
            Some("xcursor-size") => {
                if let Some(n) =
                    words.next().and_then(|w| w.trim_end_matches([';', '}']).parse().ok())
                {
                    *size = Some(n);
                }
            }
            Some("include") if depth < 8 => {
                if let Some(inc) = quoted(l) {
                    let p = path.parent().unwrap_or(std::path::Path::new(".")).join(inc);
                    scan_niri(&p, theme, size, depth + 1);
                }
            }
            _ => {}
        }
    }
}

/// Config > compositor (niri) > $XCURSOR_* > "default"/24.
fn theme_and_size(g: &Ghost) -> (String, u32) {
    let (n_theme, n_size) = niri_cursor().unwrap_or((None, None));
    let theme = if !g.theme.is_empty() {
        g.theme.clone()
    } else {
        n_theme.or_else(|| std::env::var("XCURSOR_THEME").ok()).unwrap_or_else(|| "default".into())
    };
    let size = if g.size > 0 {
        g.size
    } else {
        n_size
            .or_else(|| std::env::var("XCURSOR_SIZE").ok().and_then(|s| s.parse().ok()))
            .unwrap_or(24)
    };
    (theme, size)
}

/// Raw image: (w, h, hot_x, hot_y, BGRA premultiplied).
type Raw = (u32, u32, u32, u32, Vec<u8>);

fn load_xcursor(theme: &str, icon: &str, target: u32) -> Option<Raw> {
    let t = xcursor::CursorTheme::load(theme);
    let path = [icon, "left_ptr", "default"]
        .iter()
        .find_map(|n| t.load_icon(n))?;
    let data = std::fs::read(&path).ok()?;
    let images = xcursor::parser::parse_xcursor(&data)?;
    // Nearest nominal size, first frame of that size.
    let best = images.iter().min_by_key(|i| (i.size as i64 - target as i64).abs())?;
    log::info!(
        "ghost cursor: {} size {} ({}x{}, wanted {target})",
        path.display(),
        best.size,
        best.width,
        best.height
    );
    // xcursor stores ARGB32 little-endian → file bytes are already B,G,R,A.
    Some((best.width, best.height, best.xhot, best.yhot, best.pixels_rgba.clone()))
}

/// Simple arrow (premultiplied, black outline, white fill) at `size` px tall.
fn draw_arrow(size: u32) -> Raw {
    let h = size.max(8);
    let w = (h * 2).div_ceil(3);
    let pts = [(0.0, 0.0), (0.0, 0.85), (0.24, 0.66), (0.4, 1.0), (0.52, 0.95), (0.37, 0.62), (0.66, 0.62)];
    let poly: Vec<(f64, f64)> = pts.iter().map(|(x, y)| (x * h as f64, y * h as f64)).collect();
    let inside = |x: f64, y: f64| {
        let mut c = false;
        let n = poly.len();
        for i in 0..n {
            let (xi, yi) = poly[i];
            let (xj, yj) = poly[(i + n - 1) % n];
            if (yi > y) != (yj > y) && x < (xj - xi) * (y - yi) / (yj - yi) + xi {
                c = !c;
            }
        }
        c
    };
    let mut px = vec![0u8; (w * h * 4) as usize];
    let ss = 4;
    let border = (h as f64 / 16.0).max(1.0);
    for y in 0..h {
        for x in 0..w {
            let (mut cov, mut fill) = (0.0, 0.0);
            for sy in 0..ss {
                for sx in 0..ss {
                    let fx = x as f64 + (sx as f64 + 0.5) / ss as f64;
                    let fy = y as f64 + (sy as f64 + 0.5) / ss as f64;
                    if inside(fx, fy) {
                        cov += 1.0;
                        // Interior if all neighbors at border distance are inside too.
                        if inside(fx - border, fy)
                            && inside(fx + border, fy)
                            && inside(fx, fy - border)
                            && inside(fx, fy + border)
                        {
                            fill += 1.0;
                        }
                    }
                }
            }
            let n = (ss * ss) as f64;
            let a = cov / n;
            let white = fill / n;
            let i = ((y * w + x) * 4) as usize;
            let v = (white * 255.0) as u8;
            px[i..i + 4].copy_from_slice(&[v, v, v, (a * 255.0) as u8]);
        }
    }
    (w, h, 0, 0, px)
}

pub fn load(g: &Ghost, scale: i32) -> CursorImage {
    let scale = scale.max(1) as u32;
    let (theme, size) = theme_and_size(g);
    let target = size * scale;
    let (w, h, hx, hy, mut px) = load_xcursor(&theme, &g.icon, target).unwrap_or_else(|| {
        log::warn!("cursor theme '{theme}' icon '{}' not found, drawing arrow", g.icon);
        draw_arrow(target)
    });

    let mut hx = hx;
    if g.mirror {
        for row in px.chunks_exact_mut((w * 4) as usize) {
            for x in 0..(w / 2) as usize {
                let (a, b) = (x * 4, (w as usize - 1 - x) * 4);
                for k in 0..4 {
                    row.swap(a + k, b + k);
                }
            }
        }
        hx = w.saturating_sub(1).saturating_sub(hx);
    }

    let tint = parse_tint(&g.tint);
    let alpha = g.alpha as u32;
    for p in px.as_chunks_mut::<4>().0 {
        if let Some([r, gg, b]) = tint {
            p[0] = (p[0] as u32 * b as u32 / 255) as u8;
            p[1] = (p[1] as u32 * gg as u32 / 255) as u8;
            p[2] = (p[2] as u32 * r as u32 / 255) as u8;
        }
        for c in p.iter_mut() {
            *c = (*c as u32 * alpha / 255) as u8;
        }
    }

    // Pad to a multiple of the buffer scale (protocol requirement).
    let bw = w.div_ceil(scale) * scale;
    let bh = h.div_ceil(scale) * scale;
    let mut pixels = vec![0u8; (bw * bh * 4) as usize];
    for y in 0..h as usize {
        let src = &px[y * w as usize * 4..(y + 1) * w as usize * 4];
        pixels[y * bw as usize * 4..y * bw as usize * 4 + src.len()].copy_from_slice(src);
    }
    CursorImage {
        pixels,
        buf_size: (bw, bh),
        logical: (bw / scale, bh / scale),
        hot: (hx as f64 / scale as f64, hy as f64 / scale as f64),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fallback_arrow_mirrored_and_padded() {
        let g = Ghost { theme: "definitely-not-a-theme-xyz".into(), size: 25, ..Ghost::default() };
        let img = load(&g, 2);
        assert_eq!(img.buf_size.0 % 2, 0);
        assert_eq!(img.buf_size.1 % 2, 0);
        assert_eq!(img.pixels.len() as u32, img.buf_size.0 * img.buf_size.1 * 4);
        // Mirrored: hotspot at the right edge.
        assert!(img.hot.0 > 0.0);
    }
}
