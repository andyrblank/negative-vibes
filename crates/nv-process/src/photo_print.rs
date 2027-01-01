//! The By Film balance of a colour negative, a photo print (DESIGN.md §7.4): the film's own neutral line,
//! then one S-curve for every film. It does not depend on the scanner.

use crate::{
    conversion::{IDENTITY, interior},
    params::{PrintFit, ProcessParams},
};

/// How steep the print is: the slope of its S-curve, in logits of the encoded
/// picture per unit of green density. Fitted to a photo lab's prints of the
/// same negatives; six of seven frames lie between 6 and 7.
const PRINT_CONTRAST: f32 = 6.5;
/// One stop on a colour negative of average gamma (0.6), in green density.
const STOP_DENSITY: f32 = 0.18;
/// How much each channel counts when the picture's brightness is measured.
const PRINT_WEIGHTS: [f32; 3] = [0.25, 0.65, 0.10];
/// The share of a picture's own cast the print takes out unless told
/// otherwise: how far its middle colour is moved towards [`TYPICAL_CAST`].
pub(crate) const PRINT_CAST: f32 = 0.45;
/// The middle colour of an ordinary picture, red and blue density less green.
/// It is not grey: skin, wood, leaves and sunlight are yellowish. Taking grey
/// for it makes a picture with little yellow in it, such as people in dark
/// clothes, cold and its skin pink. This and the share were fitted to a photo
/// lab's prints of 15 frames on two films.
const TYPICAL_CAST: [f32; 2] = [0.0, -0.06];
/// Blue density less green of skin in daylight on the lab's prints is about
/// -0.05. Above this it is pink, whatever the rest of the picture looks like.
const SKIN_BLUE: f32 = -0.03;
/// The most a picture is warmed for its skin. It may be a pink dress.
const SKIN_REACH: f32 = 0.09;
/// Skin counts from this share of the picture, and fully at twice that.
const SKIN_SHARE: f32 = 0.05;

/// Whether this may be skin: clearly more red than green, blue not far from
/// green, and neither dark nor nearly white.
fn like_skin(d: [f32; 3], light: f32) -> bool {
    let (red, blue) = (d[0] - d[1], d[2] - d[1]);
    red > 0.08 && red < 0.24 && blue > -0.16 && blue < 0.09 && light > -0.12 && light < 0.30
}

/// Density above base on the scale of green, by the film's neutral line: grey
/// things come out with three equal values.
struct NeutralLine {
    base: [f32; 3],
    line: [[f32; 2]; 3],
}

impl NeutralLine {
    fn of(params: &ProcessParams) -> Self {
        let base = params.conversion.film_base.unwrap_or(params.profile.base_rgb).map(|b| b.max(0.001));
        let [red, blue] = params.profile.neutral.unwrap_or(nv_film::profile::GENERIC_NEUTRAL);
        Self { base, line: [red, [0.0, 1.0], blue] }
    }

    fn apply(&self, px: &[f32]) -> [f32; 3] {
        [0, 1, 2].map(|c| {
            let d = (self.base[c] / px[c].max(0.0001)).log10().max(0.0);
            (d - self.line[c][0]) / self.line[c][1]
        })
    }
}

/// The brightness and cast of a picture for the print, over its interior.
/// Film holder (opaque) and bare lamp are not picture and do not count.
pub(crate) fn measure_print(pixels: &[f32], w: usize, h: usize, params: &ProcessParams) -> PrintFit {
    const SAMPLES: usize = 1 << 18;
    let line = NeutralLine::of(params);
    let (x0, x1, y0, y1) = interior(w, h, params.conversion.region);
    let step = (((x1 - x0) * (y1 - y0)) as f32 / SAMPLES as f32).sqrt().ceil().max(1.0) as usize;
    let seen: Vec<&[f32]> = (y0..y1).step_by(step).flat_map(|y| (x0..x1).step_by(step).map(move |x| &pixels[(y * w + x) * 3..][..3])).collect();
    let lamp = |px: &[f32]| (0..3).all(|c| px[c] > line.base[c] * 1.15);
    // Bare lamp in view means a preview of more than one frame, and the holder is in view as
    // well. Scattered light makes it far from black: it starts just above the densest film.
    let holder = seen.iter().filter(|px| lamp(px)).count() * 50 > seen.len();
    let darkest = line.base[1] * 10f32.powf(if holder { -crate::epson_v500::HOLDER_DENSITY } else { -3.0 });
    let (mut light, mut red, mut blue, mut all) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
    for px in seen {
        if lamp(px) || px[1] < darkest {
            continue;
        }
        let d = line.apply(px);
        let l = (0..3).map(|c| PRINT_WEIGHTS[c] * d[c]).sum::<f32>();
        light.push(l);
        all.push((d, l));
        red.push(d[0] - d[1]);
        blue.push(d[2] - d[1]);
    }
    if light.len() < 100 {
        return PrintFit { mid: 0.6, cast: [0.0; 2], skin: None };
    }
    let at = |v: &mut Vec<f32>, p: f32| {
        let k = ((v.len() - 1) as f32 * p) as usize;
        *v.select_nth_unstable_by(k, f32::total_cmp).1
    };
    let mean = (light.iter().map(|v| *v as f64).sum::<f64>() / light.len() as f64) as f32;
    // Halfway between the mean and the middle of the range. Each is off by
    // about 0.07 against the lab's exposure, but seldom in the same direction.
    let middle = (at(&mut light, 0.05) + at(&mut light, 0.95)) / 2.0;
    let mid = (mean + middle) / 2.0;
    let mut skin: Vec<f32> = all.iter().filter(|(d, l)| like_skin(*d, l - mid)).map(|(d, _)| d[2] - d[1]).collect();
    let share = skin.len() as f32 / all.len() as f32;
    let skin = (share > SKIN_SHARE).then(|| [at(&mut skin, 0.5) - SKIN_BLUE, ((share - SKIN_SHARE) / SKIN_SHARE).min(1.0)]);
    PrintFit { mid, cast: [at(&mut red, 0.5), at(&mut blue, 0.5)], skin }
}

/// Stage 4 as a photo print: density on the film's neutral line, the part of
/// the picture's cast that `cast_removal` says, the mix that separates the colours,
/// then one S-curve in the perceptual encoding for all channels. A channel
/// keeps its distance from the others, which is the colour of the picture.
pub(crate) fn print_negative(pixels: &[f32], w: usize, h: usize, params: &ProcessParams) -> Vec<f32> {
    let p = &params.conversion;
    let line = NeutralLine::of(params);
    let fit = p.print.unwrap_or_else(|| measure_print(pixels, w, h, params));
    let k = p.cast_removal.clamp(0.0, 1.0);
    let cast = [(fit.cast[0] - TYPICAL_CAST[0]) * k, 0.0, (fit.cast[1] - TYPICAL_CAST[1]) * k];
    let cast = match fit.skin {
        // Only ever warmer, and not at all with the cast removal off.
        Some([blue, sure]) => [cast[0], 0.0, cast[2] + sure * (k / PRINT_CAST).min(1.0) * (blue - cast[2]).clamp(0.0, SKIN_REACH)],
        None => cast,
    };
    let mid = fit.mid - (0..3).map(|c| PRINT_WEIGHTS[c] * cast[c]).sum::<f32>() - STOP_DENSITY * p.exposure;
    let m = if p.auto_ccr { params.profile.mix() } else { IDENTITY };

    // The curve ends in linear light, like every conversion.
    const LUT: usize = 4096;
    const REACH: f32 = 12.0;
    let curve: Vec<f32> = (0..=LUT + 1).map(|i| srgb_eotf(1.0 / (1.0 + (REACH - i as f32 * 2.0 * REACH / LUT as f32).exp()))).collect();
    let n = pixels.len() / 3;
    let mut out = vec![0.0f32; n * 3];
    crate::par::zip_pixels(&mut out, &pixels[..n * 3], |out, pixels| {
        for (px, src) in out.chunks_exact_mut(3).zip(pixels.chunks_exact(3)) {
            let d = line.apply(src);
            let d = [d[0] - cast[0], d[1], d[2] - cast[2]];
            for c in 0..3 {
                let v = m[c][0] * d[0] + m[c][1] * d[1] + m[c][2] * d[2];
                let at = ((PRINT_CONTRAST * (v - mid) + REACH) / (2.0 * REACH)).clamp(0.0, 1.0) * LUT as f32;
                let i = at as usize;
                px[c] = curve[i] + (curve[i + 1] - curve[i]) * (at - i as f32);
            }
        }
    });
    out
}

fn srgb_eotf(e: f32) -> f32 {
    if e <= 0.040_45 { e / 12.92 } else { ((e + 0.055) / 1.055).powf(2.4) }
}

#[cfg(test)]
mod tests {
    use super::PRINT_CAST;
    use crate::conversion::convert_negative;
    use crate::params::{ProcessParams, Rendering};
    use nv_film::FilmProfile;

    fn params(base: [f32; 3], cast_removal: f32) -> ProcessParams {
        let mut p = crate::default_params_for(&FilmProfile::identity());
        p.conversion.film_base = Some(base);
        p.conversion.cast_removal = cast_removal;
        p
    }

    /// Transmission of film with these densities on the scale of green.
    fn film(d: &[[f32; 3]], base: [f32; 3]) -> Vec<f32> {
        let [r, b] = nv_film::profile::GENERIC_NEUTRAL;
        let line = [r, [0.0, 1.0], b];
        d.iter().flat_map(|d| [0, 1, 2].map(|c| base[c] * 10f32.powf(-(line[c][0] + line[c][1] * d[c])))).collect()
    }

    fn print_params(base: [f32; 3], cast_removal: f32) -> ProcessParams {
        let mut p = params(base, cast_removal);
        p.conversion.rendering = Rendering::Print;
        p
    }

    #[test]
    fn a_print_keeps_grey_grey_and_rises_with_density() {
        let base = [0.43f32, 0.38, 0.28];
        let grey: Vec<[f32; 3]> = (0..3600).map(|i| [0.1 + 1.2 * (i % 60) as f32 / 59.0; 3]).collect();
        // A wholly grey picture is not an ordinary one, and would be warmed.
        let out = convert_negative(&film(&grey, base), 60, 60, &print_params(base, 0.0));
        for px in out.chunks(3) {
            assert!((px[0] - px[1]).abs() < 0.01 && (px[2] - px[1]).abs() < 0.01, "{px:?}");
        }
        assert!(out[..180].chunks(3).collect::<Vec<_>>().windows(2).all(|p| p[1][1] > p[0][1]));
        assert!(out[1] < 0.02 && out[178] > 0.85, "{} to {}", out[1], out[178]);
    }

    /// The fault this rendering is for: a picture that is mostly one colour
    /// used to have that colour taken out as a cast.
    #[test]
    fn a_print_does_not_take_a_green_picture_for_a_cast() {
        let base = [0.43f32, 0.38, 0.28];
        let leaves: Vec<[f32; 3]> = (0..3600).map(|i| 0.3 + 0.8 * (i % 60) as f32 / 59.0).map(|d| [d * 0.85, d, d * 0.75]).collect();
        let px = film(&leaves, base);
        let green = |p: &ProcessParams| {
            let out = convert_negative(&px, 60, 60, p);
            let v = &out[40 * 3..][..3];
            (v[1] - v[2]) / v[1]
        };
        let (print, classic) = (green(&print_params(base, PRINT_CAST)), green(&params(base, 1.0)));
        assert!(print > 0.3 && classic < 0.1, "print {print}, classic {classic}");
    }

    /// The cast is measured against an ordinary picture, which is a little
    /// yellow. That one stays as it is; one without yellow gets some.
    #[test]
    fn a_print_warms_a_picture_that_is_colder_than_most() {
        let base = [0.43f32, 0.38, 0.28];
        let scene = |blue: f32| film(&(0..3600).map(|i| 0.3 + 0.6 * (i % 60) as f32 / 59.0).map(|d| [d, d, d + blue]).collect::<Vec<_>>(), base);
        let yellow = |px: &[f32], cast: f32| {
            let out = convert_negative(px, 60, 60, &print_params(base, cast));
            out[30 * 3 + 1] - out[30 * 3 + 2]
        };
        let (ordinary, cold) = (scene(super::TYPICAL_CAST[1]), scene(0.02));
        assert!((yellow(&ordinary, PRINT_CAST) - yellow(&ordinary, 0.0)).abs() < 0.005);
        assert!(yellow(&cold, PRINT_CAST) > yellow(&cold, 0.0) + 0.02);
    }

    /// People in black and white: the picture as a whole has no cast to go by, the skin has.
    #[test]
    fn a_print_warms_pink_skin_and_leaves_good_skin() {
        let base = [0.43f32, 0.38, 0.28];
        let scene = |share: usize, blue: f32| {
            let px: Vec<[f32; 3]> = (0..3600).map(|i| if i % 100 < share { [0.84, 0.7, 0.7 + blue] } else { [if i % 2 == 0 { 0.3 } else { 1.0 }; 3] }).collect();
            film(&px, base)
        };
        let p = print_params(base, PRINT_CAST);
        let blue = |px: &[f32], p: &ProcessParams| convert_negative(px, 60, 60, p)[2];
        let without = |px: &[f32]| {
            let mut p = p.clone();
            p.conversion.print = Some(crate::params::PrintFit { skin: None, ..super::measure_print(px, 60, 60, &p) });
            blue(px, &p)
        };
        let (pink, good, little) = (scene(20, 0.03), scene(20, -0.06), scene(3, 0.03));
        assert!(blue(&pink, &p) < without(&pink) * 0.9, "{} {}", blue(&pink, &p), without(&pink));
        assert_eq!(blue(&good, &p), without(&good));
        assert_eq!(blue(&little, &p), without(&little));
        let off = print_params(base, 0.0);
        assert_eq!(super::measure_print(&pink, 60, 60, &off).skin.map(|s| s[1]), Some(1.0));
        let plain = ProcessParams { conversion: crate::params::ConversionParams { print: Some(crate::params::PrintFit { skin: None, ..super::measure_print(&pink, 60, 60, &off) }), ..off.conversion.clone() }, ..off.clone() };
        assert_eq!(blue(&pink, &off), blue(&pink, &plain), "no cast removal, no warming");
    }

    #[test]
    fn a_print_ignores_the_lamp_and_the_holder() {
        let base = [0.43f32, 0.38, 0.28];
        let p = print_params(base, PRINT_CAST);
        let grey: Vec<[f32; 3]> = (0..3600).map(|i| [0.3 + 0.6 * (i % 60) as f32 / 59.0; 3]).collect();
        let clean = film(&grey, base);
        let mut edged = clean.clone();
        edged[20 * 60 * 3..24 * 60 * 3].fill(1.0);
        edged[30 * 60 * 3..34 * 60 * 3].fill(1e-5);
        let (a, b) = (super::measure_print(&clean, 60, 60, &p), super::measure_print(&edged, 60, 60, &p));
        assert!((a.mid - b.mid).abs() < 0.01, "{a:?} {b:?}");
    }

    #[test]
    fn exposure_makes_a_print_brighter() {
        let base = [0.43f32, 0.38, 0.28];
        let px = film(&[[0.6; 3]; 3600], base);
        let mut p = print_params(base, 0.0);
        let plain = convert_negative(&px, 60, 60, &p)[1];
        p.conversion.exposure = 1.0;
        let up = convert_negative(&px, 60, 60, &p)[1];
        assert!(up > plain * 1.5, "{plain} {up}");
    }

    /// The window shows tiles and the export renders blocks: with the
    /// measurements fixed, a part is the same as in the whole picture.
    #[test]
    fn a_part_of_a_frozen_print_is_the_whole_pictures() {
        let base = [0.43f32, 0.38, 0.28];
        let px = film(&(0..3600).map(|i| [0.2 + 0.9 * (i / 60) as f32 / 59.0, 0.2 + 0.8 * (i % 60) as f32 / 59.0, 0.5]).collect::<Vec<_>>(), base);
        let mut p = print_params(base, PRINT_CAST);
        let whole = convert_negative(&px, 60, 60, &p);
        p.conversion.print = Some(crate::conversion::freeze_negative(&px, 60, 60, &p).print);
        assert_eq!(convert_negative(&px[..10 * 180], 60, 10, &p), whole[..10 * 180]);
    }

    #[test]
    fn auto_levels_leave_the_brightness_of_a_print() {
        let base = [0.43f32, 0.38, 0.28];
        let px = film(&(0..3600).map(|i| [0.9 + 0.3 * (i % 60) as f32 / 59.0; 3]).collect::<Vec<_>>(), base);
        let proxy = crate::Proxy::new(60, 60, 1, px);
        assert_eq!(crate::auto_tone(&proxy, &print_params(base, PRINT_CAST)).midtone, 1.0);
        assert_ne!(crate::auto_tone(&proxy, &params(base, 1.0)).midtone, 1.0);
    }

    #[test]
    fn a_roll_that_does_not_say_keeps_the_classic_rendering() {
        let mut p = crate::default_params_for(&FilmProfile::generic_colour_negative());
        let before = p.clone();
        serde_json::from_str::<crate::Settings>("{}").unwrap().apply_to(&mut p);
        assert_eq!(p, before);
        assert_eq!(p.conversion.rendering, Rendering::Classic);
    }
}
