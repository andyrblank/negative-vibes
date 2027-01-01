//! What is particular to a flatbed with a film holder, with the limits measured on an Epson
//! Perfection V500 Photo: its preview shows the lamp and the opaque holder beside the film.
//! Other scanners pass through here unchanged, because they show neither.

use crate::{Proxy, Rendering, estimate_film_base_proxy, film_base_where};

/// The rendering a new roll starts with. By Film needs films measured on the scanner, which so far
/// there are for the V500.
pub fn default_rendering(scanner: &str) -> Rendering {
    if nv_film::epson_v500::is_v500(scanner) { Rendering::Print } else { Rendering::Classic }
}

/// Green density from which a place beside the film counts as the holder, once bare lamp is in
/// view. On a preview the film ends at 1.3 and the holder, in scattered light, begins at 1.5.
pub(crate) const HOLDER_DENSITY: f32 = 1.5;

/// At least this much of the lamp's light in every channel: no film in the way.
const BARE_LIGHT: f32 = 0.9;
/// Clear film on an unboosted preview stays below this. Measured: 0.45 at most on three films.
const CLEAR_FILM_MAX: f32 = 0.7;
/// Its blue is at most this share of its green. Measured: 0.55 to 0.86 on three films.
const ORANGE_MASK: f32 = 0.92;

/// The film base of one frame on a preview that shows more than that frame, where `region` is
/// its rectangle in fractions. Without one it is the base of all the film on the preview.
///
/// A flatbed's preview shows the lamp itself beside the film, and nothing is brighter: measured
/// over the whole preview, that is taken for the base. So look at the frame alone, as its scan
/// will, and leave out any bare light a loosely drawn rectangle still holds, with the pixels
/// next to it, which are part film and part light.
pub fn estimate_film_base_in(proxy: &Proxy, region: Option<[f32; 4]>) -> [f32; 3] {
    let Some([x0, y0, x1, y1]) = region else {
        // Before a frame is drawn. What is left without the lamp is the clear film if it is
        // orange. A scanner that puts white at the base itself has taken the orange out.
        let film = estimate_film_base_in(proxy, Some([0.0, 0.0, 1.0, 1.0]));
        return if film.iter().all(|v| *v < CLEAR_FILM_MAX) && film[2] < film[1] * ORANGE_MASK { film } else { estimate_film_base_proxy(proxy) };
    };
    let (w, h) = (proxy.width, proxy.height);
    let at = |f: f32, n: usize| ((f.clamp(0.0, 1.0) * n as f32).round() as usize).min(n);
    let (x0, x1, y0, y1) = (at(x0, w), at(x1, w), at(y0, h), at(y1, h));
    if x1 < x0 + 8 || y1 < y0 + 8 {
        return estimate_film_base_proxy(proxy);
    }
    let (cw, ch) = (x1 - x0, y1 - y0);
    let mut pixels = Vec::with_capacity(cw * ch * 3);
    for y in y0..y1 {
        pixels.extend_from_slice(&proxy.pixels[(y * w + x0) * 3..(y * w + x1) * 3]);
    }
    let frame = Proxy::new(cw, ch, proxy.factor, pixels);
    let bare: Vec<bool> = frame.pixels.chunks_exact(3).map(|p| p.iter().all(|v| *v >= BARE_LIGHT)).collect();
    let film: Vec<bool> = (0..cw * ch)
        .map(|i| {
            let (x, y) = (i % cw, i / cw);
            !(y.saturating_sub(2)..(y + 3).min(ch)).any(|y| (x.saturating_sub(2)..(x + 3).min(cw)).any(|x| bare[y * cw + x]))
        })
        .collect();
    // Hardly any film in it: a rectangle drawn on nothing, or a scan with its white at the base.
    if film.iter().filter(|f| **f).count() < cw * ch / 10 {
        return estimate_film_base_proxy(&frame);
    }
    film_base_where(&frame, |i| film[i])
}

/// How bright the clear film in and around `region` is, in the channel that passes most
/// light. Nothing of the film is brighter, so this says how much more light a scan can take.
///
/// `proxy` is a preview, `region` a frame's rectangle on it in fractions. A little more than
/// the frame is measured, because the clear film lies between the frames. Bare light beside
/// the film and in its perforations does not count. `None` if there is hardly any film.
pub fn clear_film_level(proxy: &Proxy, region: [f32; 4]) -> Option<f32> {
    let (w, h) = (proxy.width, proxy.height);
    let [x0, y0, x1, y1] = region;
    let margin = 0.08 * ((x1 - x0) * w as f32).max((y1 - y0) * h as f32);
    let at = |f: f32, by: f32, n: usize| (f * n as f32 + by).round().clamp(0.0, n as f32) as usize;
    let (x0, x1, y0, y1) = (at(x0, -margin, w), at(x1, margin, w), at(y0, -margin, h), at(y1, margin, h));
    if x1 < x0 + 8 || y1 < y0 + 8 {
        return None;
    }
    let pixel = |x: usize, y: usize| &proxy.pixels[(y * w + x) * 3..][..3];
    // Bare light also shines a little way into what is next to it.
    const REACH: usize = 3;
    let mut film = vec![true; w * h];
    for y in y0.saturating_sub(REACH)..(y1 + REACH).min(h) {
        for x in x0.saturating_sub(REACH)..(x1 + REACH).min(w) {
            if pixel(x, y).iter().all(|v| *v >= BARE_LIGHT) {
                for row in y.saturating_sub(REACH)..(y + REACH + 1).min(h) {
                    film[row * w + x.saturating_sub(REACH)..row * w + (x + REACH + 1).min(w)].fill(false);
                }
            }
        }
    }
    let mut levels: Vec<f32> =
        (y0..y1).flat_map(|y| (x0..x1).map(move |x| (x, y))).filter(|(x, y)| film[y * w + x]).map(|(x, y)| pixel(x, y).iter().copied().fold(0.0, f32::max)).collect();
    if levels.len() < (x1 - x0) * (y1 - y0) / 10 {
        return None;
    }
    // Dust and scratches let some light past the film.
    let i = (levels.len() - 1) * 995 / 1000;
    let level = *levels.select_nth_unstable_by(i, f32::total_cmp).1;
    (level > 0.02).then_some(level)
}

/// The exposure (a factor of the normal one, in steps of 0.1) that makes film whose clear
/// parts are at `level` as bright as it can be without cutting anything off.
pub fn safe_exposure(level: f32, max: f32) -> f32 {
    ((9.0 / level.max(0.01)).floor() / 10.0).clamp(1.0, max)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Two frames one above the other, clear film between and around them, a holder on the
    /// left, perforations, and the bare lamp on the right.
    fn preview(base: f32) -> Proxy {
        let (w, h) = (100, 200);
        let mut px = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            for x in 0..w {
                let v = match (x, y) {
                    (0..10, _) => 0.001,
                    (80.., _) => 1.0,
                    (12..14, _) if y % 12 < 4 => 1.0,
                    (20..70, 10..95) | (20..70, 105..190) => base * 0.3,
                    _ => base,
                };
                px.extend([v, v * if v == 1.0 { 1.0 } else { 0.85 }, v * if v == 1.0 { 1.0 } else { 0.5 }]);
            }
        }
        Proxy::new(w, h, 1, px)
    }

    #[test]
    fn the_exposure_follows_the_clear_film_and_not_the_lamp() {
        for (base, want) in [(0.39, 2.3), (0.335, 2.6), (0.95, 1.0), (0.1, 4.0)] {
            let p = preview(base);
            // Drawn tight to the picture, as loosely as the strip, and on the other frame.
            for region in [[0.2, 0.05, 0.7, 0.475], [0.1, 0.0, 0.8, 0.5], [0.2, 0.525, 0.7, 0.95]] {
                let level = clear_film_level(&p, region).unwrap();
                assert!((level - base).abs() < 1e-4, "{level} for {base} in {region:?}");
                assert!((safe_exposure(level, 4.0) - want).abs() < 1e-4);
            }
        }
    }

    #[test]
    fn no_film_gives_no_exposure() {
        let p = preview(0.39);
        assert_eq!(clear_film_level(&p, [0.9, 0.1, 1.0, 0.2]), None);
        assert_eq!(clear_film_level(&p, [0.5, 0.5, 0.5, 0.5]), None);
    }

    /// Film as a preview shows it: clear at the edge, a picture inside.
    fn strip(w: usize, h: usize) -> Vec<f32> {
        let (base, border) = ([0.43f32, 0.44, 0.35], h / 10);
        let line = nv_film::profile::GENERIC_NEUTRAL;
        let mut px = Vec::with_capacity(w * h * 3);
        for y in 0..h {
            for x in 0..w {
                let edge = x < border || y < border || x >= w - border || y >= h - border;
                let g = if edge { 0.0 } else { 0.2 + (x * 7 + y * 13) as f32 % 100.0 / 100.0 };
                let d = if edge { [0.0; 3] } else { [line[0][0] + line[0][1] * g, g, line[1][0] + line[1][1] * g] };
                px.extend((0..3).map(|c| base[c] * 10f32.powf(-d[c])));
            }
        }
        px
    }

    /// A preview without a box: the strip in its opaque holder, and an empty slot full of lamp.
    #[test]
    fn a_preview_without_a_box_is_converted_like_the_film_on_it() {
        let (fw, fh, w, h) = (240usize, 120usize, 400usize, 400usize);
        let film = strip(fw, fh);
        let mut px = vec![0.003f32; w * h * 3];
        for y in 0..fh {
            px[((60 + y) * w + 80) * 3..][..fw * 3].copy_from_slice(&film[y * fw * 3..][..fw * 3]);
            px[((220 + y) * w + 80) * 3..][..fw * 3].fill(1.0);
        }
        let mut p = crate::default_params_for(&nv_film::builtin_profiles()[0]);
        p.conversion.rendering = crate::Rendering::Print;
        let alone = crate::analyse_frame(&Proxy::new(fw, fh, 1, film), None, &p).unwrap();
        let whole = crate::analyse_frame(&Proxy::new(w, h, 1, px), None, &p).unwrap();
        for c in 0..3 {
            assert!((alone.film_base[c] - whole.film_base[c]).abs() < 0.02, "{:?} against {:?}", alone.film_base, whole.film_base);
        }
        assert!((alone.print.mid - whole.print.mid).abs() < 0.15, "{} against {}", alone.print.mid, whole.print.mid);
    }

    #[test]
    fn only_the_v500_starts_by_film() {
        assert_eq!(default_rendering("Epson Perfection V500 Photo"), Rendering::Print);
        assert!(["Plustek OpticFilm 8200i", "Epson Perfection V550 Photo", ""].iter().all(|s| default_rendering(s) == Rendering::Classic));
    }

    /// A scanner that puts white at the film base has bright film and no lamp to leave out.
    #[test]
    fn a_scan_with_its_white_at_the_base_keeps_it() {
        let px: Vec<f32> = strip(240, 120).chunks(3).flat_map(|v| [v[0] / 0.43, v[1] / 0.44, v[2] / 0.35]).collect();
        let base = estimate_film_base_in(&Proxy::new(240, 120, 1, px), None);
        assert!(base.iter().all(|v| *v > 0.95), "{base:?}");
    }
}
