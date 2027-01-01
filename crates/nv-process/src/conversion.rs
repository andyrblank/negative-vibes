use crate::params::{PrintFit, ProcessParams};

/// What a picture says about its own conversion: the range and the colour
/// axis. Roll analysis collects these over a roll and fixes their median.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Measured {
    pub d_max: [f32; 3],
    /// `(offset, slope)` per channel; green is `(0, 1)`.
    pub cast_fit: [[f32; 2]; 3],
    pub print: PrintFit,
}

const IDENTITY: [[f32; 3]; 3] = [[1.0, 0.0, 0.0], [0.0, 1.0, 0.0], [0.0, 0.0, 1.0]];

/// Density above base, profile gamma, dye crosstalk and cast alignment: stage 4 up to the
/// point where the range is measured. Also returns the cast fit used.
fn density_stage(pixels: &[f32], w: usize, h: usize, params: &ProcessParams) -> (Vec<f32>, [[f32; 2]; 3]) {
    let p = &params.conversion;
    let profile = &params.profile;

    // Film base: the override (set from the rebate, a pipette or roll
    // analysis), or the profile's.
    let base = p.film_base.unwrap_or(profile.base_rgb);
    let base = [base[0].max(0.001), base[1].max(0.001), base[2].max(0.001)];

    let n = pixels.len() / 3;
    let mut density = vec![0.0f32; n * 3];

    // Step 1: density above base D_c = log10(b_c / T_c), clamped >= 0.
    // Step 2: dye-gamma alignment from the film profile.
    let gamma = p.auto_ccr.then_some(profile.gamma);
    crate::par::zip_pixels(&mut density, &pixels[..n * 3], |density, pixels| {
        for (out, px) in density.chunks_exact_mut(3).zip(pixels.chunks_exact(3)) {
            for c in 0..3 {
                let d = (base[c] / px[c].max(0.0001)).log10().max(0.0);
                out[c] = gamma.map_or(d, |g| d.powf(g[c]));
            }
        }
    });

    // Step 2a: dye crosstalk. Each dye absorbs a little in the other
    // channels; the profile's matrix takes that back out of the density.
    if p.auto_ccr && profile.crosstalk != IDENTITY {
        let m = profile.crosstalk;
        for px in density.chunks_exact_mut(3) {
            let d = [px[0], px[1], px[2]];
            for c in 0..3 {
                px[c] = (m[c][0] * d[0] + m[c][1] * d[1] + m[c][2] * d[2]).max(0.0);
            }
        }
    }

    // Step 2b: colour cast removal. Line red and blue density up with green
    // along the picture's own neutral axis (or the roll's), so neutral things
    // come out neutral through the midtones as well as at the ends.
    let fit = p.cast_fit.unwrap_or_else(|| {
        let f = cast_fit(&density, w, h, p.region);
        [[f[0].0, f[0].1], [f[1].0, f[1].1], [f[2].0, f[2].1]]
    });
    if p.cast_removal > 0.0 {
        let k = p.cast_removal.clamp(0.0, 1.0);
        crate::par::each_pixels(&mut density, |density| {
            for px in density.chunks_exact_mut(3) {
                for c in [0usize, 2] {
                    let d = px[c];
                    let aligned = (d - fit[c][0]) / fit[c][1];
                    px[c] = (d + (aligned - d) * k).max(0.0);
                }
            }
        });
    }
    (density, fit)
}

/// Measure a picture's own range and colour axis, ignoring any roll-wide
/// values in `params`.
pub fn measure_negative(pixels: &[f32], w: usize, h: usize, params: &ProcessParams) -> Measured {
    let mut own = params.clone();
    own.conversion.d_max = None;
    own.conversion.cast_fit = None;
    own.conversion.print = None;
    freeze_negative(pixels, w, h, &own)
}

/// The range and colour axis `params` convert with: the values it fixes, and
/// for the rest, those measured on this picture.
pub fn freeze_negative(pixels: &[f32], w: usize, h: usize, params: &ProcessParams) -> Measured {
    let mut p = params.clone();
    p.conversion.d_max = None;
    let (density, cast_fit) = density_stage(pixels, w, h, &p);
    let d_max = params.conversion.d_max.unwrap_or_else(|| interior_percentile(&density, w, h, 1.0 - params.conversion.tolerance, params.conversion.region));
    let print = params.conversion.print.unwrap_or_else(|| measure_print(pixels, w, h, params));
    Measured { d_max, cast_fit, print }
}

/// Stage 4 — colour negative inversion (§7.4 of DESIGN.md).
///
/// Input:  linear f32 [0,1] transmission values (T_c).
/// Output: linear f32 [0,1] positive light values ready for tone stage.
pub fn convert_negative(pixels: &[f32], w: usize, h: usize, params: &ProcessParams) -> Vec<f32> {
    let p = &params.conversion;
    if params.is_print() {
        return print_negative(pixels, w, h, params);
    }
    let profile = &params.profile;
    let (density, _) = density_stage(pixels, w, h, params);
    let n = pixels.len() / 3;

    // Step 3: D_max per channel from a high percentile of the IMAGE.
    //
    // The scan window is wider than the film frame, so its edges are the
    // black surround -- about 11% of the pixels on this scanner. Those are
    // the densest thing in the buffer by a wide margin (transmission near
    // zero gives density near the 1e-4 clamp, about 3.7), so taking the
    // percentile over the whole buffer measured the surround rather than
    // the picture and squashed the real image into the bottom fifth of the
    // range. Sample the interior only, the same region estimate_film_base()
    // treats as "not border".
    let tol = p.tolerance;
    let d_max = p.d_max.unwrap_or_else(|| interior_percentile(&density, w, h, 1.0 - tol, p.region));

    // Step 4: exposure offset (stops).
    let exp_scale = 2.0f32.powf(p.exposure);

    // Step 5: normalise density to [0,1] and apply a simple S-curve (toe+shoulder).
    let toe = profile.curve_toe;
    let shoulder = profile.curve_shoulder;

    let mut out = vec![0.0f32; n * 3];
    crate::par::zip_pixels(&mut out, &density, |out, density| {
        for (px, d) in out.chunks_exact_mut(3).zip(density.chunks_exact(3)) {
            for c in 0..3 {
                // Floor at 0.3 density units: prevents noise amplification when
                // the film base estimate is wrong or the image has very low contrast.
                let dmax = d_max[c].max(0.3);
                let dn = (d[c] / dmax * exp_scale).clamp(0.0, 1.0);
                px[c] = scurve(dn, toe, shoulder);
            }
        }
    });
    out
}

/// How steep the print is: the slope of its S-curve, in logits of the encoded
/// picture per unit of green density. Fitted to a photo lab's prints of the
/// same negatives; six of seven frames lie between 6 and 7.
const PRINT_CONTRAST: f32 = 6.5;
/// One stop on a colour negative of average gamma (0.6), in green density.
const STOP_DENSITY: f32 = 0.18;
/// How much each channel counts when the picture's brightness is measured.
const PRINT_WEIGHTS: [f32; 3] = [0.25, 0.65, 0.10];
/// The share of a picture's own cast the print takes out unless told
/// otherwise. Against the lab's prints 0.25 is as close as 0 and keeps the
/// colours; 0.5 costs 30% of their strength, and 1 half of it.
pub(crate) const PRINT_CAST: f32 = 0.25;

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
fn measure_print(pixels: &[f32], w: usize, h: usize, params: &ProcessParams) -> PrintFit {
    const SAMPLES: usize = 1 << 18;
    let line = NeutralLine::of(params);
    let (x0, x1, y0, y1) = interior(w, h, params.conversion.region);
    let step = (((x1 - x0) * (y1 - y0)) as f32 / SAMPLES as f32).sqrt().ceil().max(1.0) as usize;
    let (mut light, mut red, mut blue) = (Vec::new(), Vec::new(), Vec::new());
    for y in (y0..y1).step_by(step) {
        for x in (x0..x1).step_by(step) {
            let px = &pixels[(y * w + x) * 3..][..3];
            let lamp = (0..3).all(|c| px[c] > line.base[c] * 1.15);
            if lamp || px[1] < line.base[1] * 0.001 {
                continue;
            }
            let d = line.apply(px);
            light.push((0..3).map(|c| PRINT_WEIGHTS[c] * d[c]).sum::<f32>());
            red.push(d[0] - d[1]);
            blue.push(d[2] - d[1]);
        }
    }
    if light.len() < 100 {
        return PrintFit { mid: 0.6, cast: [0.0; 2] };
    }
    let at = |v: &mut Vec<f32>, p: f32| {
        let k = ((v.len() - 1) as f32 * p) as usize;
        *v.select_nth_unstable_by(k, f32::total_cmp).1
    };
    let mean = (light.iter().map(|v| *v as f64).sum::<f64>() / light.len() as f64) as f32;
    // Halfway between the mean and the middle of the range. Each is off by
    // about 0.07 against the lab's exposure, but seldom in the same direction.
    let middle = (at(&mut light, 0.05) + at(&mut light, 0.95)) / 2.0;
    PrintFit { mid: (mean + middle) / 2.0, cast: [at(&mut red, 0.5), at(&mut blue, 0.5)] }
}

/// Stage 4 as a photo print: density on the film's neutral line, the part of
/// the picture's cast that `cast_removal` says, the profile's dye crosstalk,
/// then one S-curve in the perceptual encoding for all channels. A channel
/// keeps its distance from the others, which is the colour of the picture.
fn print_negative(pixels: &[f32], w: usize, h: usize, params: &ProcessParams) -> Vec<f32> {
    let p = &params.conversion;
    let line = NeutralLine::of(params);
    let fit = p.print.unwrap_or_else(|| measure_print(pixels, w, h, params));
    let k = p.cast_removal.clamp(0.0, 1.0);
    let cast = [fit.cast[0] * k, 0.0, fit.cast[1] * k];
    let mid = fit.mid - (0..3).map(|c| PRINT_WEIGHTS[c] * cast[c]).sum::<f32>() - STOP_DENSITY * p.exposure;
    // Each row sums to one, so grey stays grey.
    let m = params.profile.crosstalk.map(|r| {
        let sum: f32 = r.iter().sum();
        if p.auto_ccr && sum > 0.1 { r.map(|v| v / sum) } else { r }
    });
    let m = if p.auto_ccr { m } else { IDENTITY };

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

/// How much of each end of a positive's range is ignored when it is measured:
/// the dust, specks and hot pixels of a full-resolution scan (a few dozen
/// pixels in two million) would otherwise set the maximum and darken the whole
/// frame against its own, smaller preview.
const RANGE_TRIM: f64 = 0.0001;
/// The most samples per channel looked at to find the trimmed range.
const RANGE_SAMPLES: usize = 1 << 20;

/// The `(min, max)` per channel a positive is scaled by: the fixed range, or
/// the one found in `pixels`, with the outermost 0.01% at each end ignored.
pub fn positive_range(pixels: &[f32], params: &ProcessParams) -> ([f32; 3], [f32; 3]) {
    if let Some(r) = params.conversion.positive_range {
        return ([r[0][0], r[1][0], r[2][0]], [r[0][1], r[1][1], r[2][1]]);
    }
    let n = pixels.len() / 3;
    if n == 0 {
        return ([f32::MAX; 3], [f32::MIN; 3]);
    }
    let step = n.div_ceil(RANGE_SAMPLES);
    let mut min = [0.0f32; 3];
    let mut max = [0.0f32; 3];
    for c in 0..3 {
        let mut v: Vec<f32> = pixels.chunks_exact(3).step_by(step).map(|px| px[c]).collect();
        let last = v.len() - 1;
        let k = (v.len() as f64 * RANGE_TRIM) as usize;
        let (_, lo, _) = v.select_nth_unstable_by(k, f32::total_cmp);
        min[c] = *lo;
        let (_, hi, _) = v.select_nth_unstable_by(last - k, f32::total_cmp);
        max[c] = *hi;
    }
    (min, max)
}

/// Stage 4 — positive normalisation (slides / direct positives).
/// Scales each channel to [0,1] using per-channel min/max.
pub fn normalise_positive(pixels: &[f32], params: &ProcessParams) -> Vec<f32> {
    let n = pixels.len() / 3;
    let (min, max) = positive_range(pixels, params);
    let mut out = vec![0.0f32; n * 3];
    for i in 0..n {
        for c in 0..3 {
            let range = (max[c] - min[c]).max(0.001);
            out[i * 3 + c] = ((pixels[i * 3 + c] - min[c]) / range).clamp(0.0, 1.0);
        }
    }
    out
}

/// Stage 4 for a positive that has been through the scanner's IT8 profile.
///
/// The profile already says what colour and how much light each value is, so
/// nothing is stretched to fit: stretching each channel to its own range, as
/// `normalise_positive` does for an uncalibrated scan, is an automatic white
/// balance and contrast change, and it undoes the calibration (a real IT8
/// scan came back at an average error of 17 through that stretch against
/// 2.8 for the profile alone). Only the exposure offset applies.
pub fn calibrated_positive(pixels: &[f32], params: &ProcessParams) -> Vec<f32> {
    let scale = 2.0f32.powf(params.conversion.exposure);
    pixels.iter().map(|v| (v * scale).clamp(0.0, 1.0)).collect()
}

/// S-curve with configurable toe and shoulder fractions.
/// toe/shoulder in [0, 0.5]; sharpens the midtones, compresses extremes.
fn scurve(t: f32, toe: f32, shoulder: f32) -> f32 {
    // Piecewise: linear toe, cubic mid, linear shoulder.
    if t < toe {
        // Slope 0.5: the toe compresses the shadows and meets the cubic
        // segment exactly at toe*0.5, which is where the mid branch starts.
        // This was `t * 0.5 / toe`, slope 4.17 for the default toe of 0.12 --
        // it expanded the shadows instead of compressing them, and jumped
        // from 0.50 to 0.06 across t = toe. Pixels either side of that edge
        // landed eight stops apart, which is what put the colour speckle
        // through the dark parts of every frame.
        t * 0.5
    } else if t > 1.0 - shoulder {
        let s = (t - (1.0 - shoulder)) / shoulder;
        1.0 - shoulder * 0.5 + s * shoulder * 0.5
    } else {
        // Smooth cubic between toe and shoulder.
        let lo = toe;
        let hi = 1.0 - shoulder;
        let range = hi - lo;
        let x = (t - lo) / range;
        // Hermite smoothstep: 3x²-2x³
        let smooth = x * x * (3.0 - 2.0 * x);
        // Map [0,1] → [toe*0.5, 1.0-shoulder*0.5]
        let out_lo = toe * 0.5;
        let out_hi = 1.0 - shoulder * 0.5;
        out_lo + smooth * (out_hi - out_lo)
    }
}

/// Fit `D_c = a_c + s_c · D_g` for red and blue over the interior of the
/// picture, using the middle 80% of green density (the ends are clipped
/// highlights and shadows, which are not on the neutral axis). Returns
/// `(a, s)` per channel; green is the reference and the identity.
///
/// Least squares on a natural scene follows the dominant axis, which is
/// brightness: most of the picture is closer to neutral than to any one
/// colour. Slopes outside 0.5–2 are not film, they are a failed fit, and
/// are not applied.
fn cast_fit(density: &[f32], w: usize, h: usize, region: Option<[f32; 4]>) -> [(f32, f32); 3] {
    let identity = [(0.0, 1.0); 3];
    let (x0, x1, y0, y1) = interior(w, h, region);

    // Green's 10th and 90th percentiles, from a histogram.
    let scale = DENSITY_BINS as f32 / DENSITY_RANGE;
    let mut hist = vec![0u32; DENSITY_BINS];
    for y in y0..y1 {
        for x in x0..x1 {
            hist[((density[(y * w + x) * 3 + 1] * scale) as usize).min(DENSITY_BINS - 1)] += 1;
        }
    }
    let total: u32 = hist.iter().sum();
    if total < 100 {
        return identity;
    }
    let at = |frac: f32| -> f32 {
        let target = (total as f32 * frac) as u32;
        let mut seen = 0;
        for (i, n) in hist.iter().enumerate() {
            seen += n;
            if seen >= target.max(1) {
                return i as f32 / scale;
            }
        }
        DENSITY_RANGE
    };
    let (lo, hi) = (at(0.10), at(0.90));
    if hi - lo < 0.05 {
        return identity;
    }

    // Sums in f64: millions of values near 1 lose digits in f32.
    let (mut n, mut sg, mut sgg) = (0f64, 0f64, 0f64);
    let (mut sc, mut sgc) = ([0f64; 3], [0f64; 3]);
    for y in y0..y1 {
        for x in x0..x1 {
            let i = (y * w + x) * 3;
            let g = density[i + 1];
            if g < lo || g > hi {
                continue;
            }
            let g = g as f64;
            n += 1.0;
            sg += g;
            sgg += g * g;
            for c in [0usize, 2] {
                let v = density[i + c] as f64;
                sc[c] += v;
                sgc[c] += g * v;
            }
        }
    }
    let var = sgg / n - (sg / n) * (sg / n);
    if n < 100.0 || var < 1e-6 {
        return identity;
    }
    let mut fit = identity;
    for c in [0usize, 2] {
        let slope = (sgc[c] / n - (sg / n) * (sc[c] / n)) / var;
        if (0.5..=2.0).contains(&slope) {
            fit[c] = ((sc[c] / n - slope * sg / n) as f32, slope as f32);
        }
    }
    fit
}

/// Pixel bounds `(x0, x1, y0, y1)` of the part of the image to measure: the
/// frame's region with a tenth of it trimmed off every side, or, with no
/// region, the whole image less its outer twelfth (rebate and holder).
pub(crate) fn interior(w: usize, h: usize, region: Option<[f32; 4]>) -> (usize, usize, usize, usize) {
    let (x0, x1, y0, y1) = match region {
        Some([a, b, c, d]) => {
            let (rw, rh) = ((c - a).max(0.0), (d - b).max(0.0));
            (a + rw * 0.1, c - rw * 0.1, b + rh * 0.1, d - rh * 0.1)
        }
        None => (1.0 / 12.0, 11.0 / 12.0, 1.0 / 12.0, 11.0 / 12.0),
    };
    let px = |f: f32, n: usize| ((f.clamp(0.0, 1.0) * n as f32).round() as usize).min(n);
    let (ix0, ix1, iy0, iy1) = (px(x0, w), px(x1, w), px(y0, h), px(y1, h));
    // Too small to measure (a tiny proxy or a sliver): use everything.
    if ix1 < ix0 + 4 || iy1 < iy0 + 4 { (0, w, 0, h) } else { (ix0, ix1, iy0, iy1) }
}

/// Largest density the histogram resolves; transmission is clamped at 1e-4,
/// which is density 4.
const DENSITY_RANGE: f32 = 4.5;
const DENSITY_BINS: usize = 4096;

/// Per-channel `p`-th percentile (p in [0,1]) over the interior of the frame,
/// excluding the outer twelfth on each side -- the film rebate and the black
/// surround beyond it, which are not picture.
///
/// Uses a histogram rather than a sort: this runs on every parameter change,
/// and the answer is only needed to a thousandth of a density unit.
fn interior_percentile(pixels: &[f32], w: usize, h: usize, p: f32, region: Option<[f32; 4]>) -> [f32; 3] {
    let (x0, x1, y0, y1) = interior(w, h, region);

    let mut hist = vec![[0u32; 3]; DENSITY_BINS];
    let scale = DENSITY_BINS as f32 / DENSITY_RANGE;
    for y in y0..y1 {
        for x in x0..x1 {
            let i = (y * w + x) * 3;
            for c in 0..3 {
                let bin = ((pixels[i + c] * scale) as usize).min(DENSITY_BINS - 1);
                hist[bin][c] += 1;
            }
        }
    }

    let total = ((x1 - x0) * (y1 - y0)) as f32;
    let target = (total * p).ceil() as u32;
    let mut result = [0.0f32; 3];
    for c in 0..3 {
        let mut seen = 0u32;
        for (bin, counts) in hist.iter().enumerate() {
            seen += counts[c];
            if seen >= target.max(1) {
                result[c] = (bin as f32 + 1.0) / scale;
                break;
            }
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::scurve;
    use crate::params::{ConversionParams, ImageType, ProcessParams, Rendering, ToneParams};
    use nv_film::FilmProfile;

    /// A grey ramp in green density, with red and blue sitting on lines of
    /// their own: the cast of a scan whose film base was a little off.
    fn cast_ramp(w: usize, h: usize) -> (Vec<f32>, [f32; 3]) {
        let base = [0.6f32, 0.3, 0.18];
        let mut px = Vec::new();
        for _y in 0..h {
            for x in 0..w {
                let dg = 0.1 + 1.6 * x as f32 / w as f32;
                let d = [0.30 + 1.35 * dg, dg, 0.10 + 0.70 * dg];
                for c in 0..3 {
                    px.push(base[c] * 10f32.powf(-d[c].max(0.0)));
                }
            }
        }
        (px, base)
    }

    fn params(base: [f32; 3], cast_removal: f32) -> ProcessParams {
        ProcessParams {
            image_type: ImageType::ColourNegative,
            profile: FilmProfile::identity(),
            conversion: ConversionParams {
                rendering: Rendering::Classic,
                print: None,
                film_base: Some(base),
                exposure: 0.0,
                tolerance: 0.0016,
                auto_ccr: false,
                cast_removal,
                d_max: None,
                cast_fit: None,
                region: None,
                positive_range: None,
            },
            tone: ToneParams::default(),
            deconv: crate::deconv::DeconvParams::default(),
            dust: Default::default(),
            detail: Default::default(),
            colour: Default::default(),
            input: None,
        }
    }

    fn spread(out: &[f32], w: usize, h: usize) -> f32 {
        // Largest channel difference over the middle of the ramp.
        let mut worst = 0f32;
        for y in h / 4..h * 3 / 4 {
            for x in w / 4..w * 3 / 4 {
                let p = &out[(y * w + x) * 3..][..3];
                worst = worst.max((p[0] - p[1]).abs()).max((p[2] - p[1]).abs());
            }
        }
        worst
    }

    #[test]
    fn cast_removal_makes_a_biased_ramp_neutral() {
        let (w, h) = (240, 60);
        let (px, base) = cast_ramp(w, h);
        let off = super::convert_negative(&px, w, h, &params(base, 0.0));
        let on = super::convert_negative(&px, w, h, &params(base, 1.0));
        assert!(spread(&off, w, h) > 0.08, "test image has no cast: {}", spread(&off, w, h));
        assert!(spread(&on, w, h) < 0.02, "cast left: {}", spread(&on, w, h));
    }

    #[test]
    fn cast_removal_is_continuous_in_its_strength() {
        let (w, h) = (240, 60);
        let (px, base) = cast_ramp(w, h);
        let s = |k| spread(&super::convert_negative(&px, w, h, &params(base, k)), w, h);
        assert!(s(0.0) > s(0.5) && s(0.5) > s(1.0), "{} {} {}", s(0.0), s(0.5), s(1.0));
    }

    #[test]
    fn a_flat_picture_is_left_alone() {
        let (w, h) = (60, 60);
        let px = vec![0.3f32; w * h * 3];
        let a = super::convert_negative(&px, w, h, &params([0.6, 0.3, 0.18], 0.0));
        let b = super::convert_negative(&px, w, h, &params([0.6, 0.3, 0.18], 1.0));
        assert_eq!(a, b);
    }

    const TOE: f32 = 0.12;
    const SHOULDER: f32 = 0.18;

    /// The three segments have to meet. They did not: the toe ended at 0.5
    /// while the cubic started at 0.06, so pixels a hair either side of
    /// t = toe came out eight stops apart and every shadow was full of
    /// colour speckle.
    #[test]
    fn segments_join_without_a_step() {
        let below = scurve(TOE - 1e-4, TOE, SHOULDER);
        let above = scurve(TOE + 1e-4, TOE, SHOULDER);
        assert!((below - above).abs() < 1e-3, "toe join: {below} vs {above}");

        let below = scurve(1.0 - SHOULDER - 1e-4, TOE, SHOULDER);
        let above = scurve(1.0 - SHOULDER + 1e-4, TOE, SHOULDER);
        assert!((below - above).abs() < 1e-3, "shoulder join: {below} vs {above}");
    }

    /// A toe compresses the shadows; it must not amplify them.
    #[test]
    fn the_toe_compresses() {
        let t = TOE * 0.5;
        assert!(scurve(t, TOE, SHOULDER) < t, "toe should darken, not lift");
    }

    #[test]
    fn monotonic_over_the_whole_range() {
        let mut prev = -1.0f32;
        for i in 0..=1000 {
            let v = scurve(i as f32 / 1000.0, TOE, SHOULDER);
            assert!(v >= prev - 1e-6, "not monotonic at t={}", i as f32 / 1000.0);
            prev = v;
        }
    }

    #[test]
    fn endpoints_are_sane() {
        assert!(scurve(0.0, TOE, SHOULDER).abs() < 1e-6);
        assert!(scurve(1.0, TOE, SHOULDER) <= 1.0);
    }
}

#[cfg(test)]
mod crosstalk_tests {
    use super::*;
    use crate::params::*;
    use nv_film::FilmProfile;

    fn params(m: [[f32; 3]; 3]) -> ProcessParams {
        let mut profile = FilmProfile::identity();
        profile.crosstalk = m;
        ProcessParams {
            image_type: ImageType::ColourNegative,
            profile,
            conversion: ConversionParams {
                rendering: Default::default(),
                print: None,
                film_base: Some([1.0; 3]),
                exposure: 0.0,
                tolerance: 0.0016,
                auto_ccr: true,
                cast_removal: 0.0,
                d_max: Some([1.0; 3]),
                cast_fit: Some([[0.0, 1.0]; 3]),
                region: None,
                positive_range: None,
            },
            tone: ToneParams::default(),
            deconv: crate::deconv::DeconvParams::default(),
            dust: Default::default(),
            detail: Default::default(),
            colour: Default::default(),
            input: None,
        }
    }

    #[test]
    fn a_matrix_removes_leaked_density() {
        // Red carries 0.4 density; the dyes leak 0.25 of it into green.
        let t = [10f32.powf(-0.4), 10f32.powf(-0.1), 1.0];
        let plain = convert_negative(&t, 1, 1, &params(IDENTITY));
        let m = [[1.0, 0.0, 0.0], [-0.25, 1.0, 0.0], [0.0, 0.0, 1.0]];
        let fixed = convert_negative(&t, 1, 1, &params(m));
        assert!(plain[1] > 0.0);
        assert!(fixed[1].abs() < 1e-4, "green should lose all its density: {:?}", fixed);
        assert_eq!(plain[0], fixed[0]);
    }

    #[test]
    fn a_few_hot_pixels_do_not_set_a_positives_range() {
        let mut p = params(IDENTITY);
        p.image_type = ImageType::Positive;
        // 100 000 pixels in [0, 0.2], then 5 specks (0.005%) at 0.66.
        let mut px: Vec<f32> = (0..100_000).flat_map(|i| [0.2 * i as f32 / 99_999.0; 3]).collect();
        for i in 1..=5 {
            px[i * 3000..i * 3000 + 3].fill(0.66);
        }
        let (min, max) = positive_range(&px, &p);
        assert!(min.iter().all(|&m| m < 0.001), "{min:?}");
        assert!(max.iter().all(|&m| (0.19..=0.2).contains(&m)), "{max:?}");
        // The same picture without the specks gives the same range.
        let clean: Vec<f32> = (0..100_000).flat_map(|i| [0.2 * i as f32 / 99_999.0; 3]).collect();
        let (_, max2) = positive_range(&clean, &p);
        assert!((max[0] - max2[0]).abs() < 0.001);
    }
}

#[cfg(test)]
mod print_tests {
    use super::{PRINT_CAST, convert_negative};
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
        let out = convert_negative(&film(&grey, base), 60, 60, &print_params(base, PRINT_CAST));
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
        p.conversion.print = Some(super::freeze_negative(&px, 60, 60, &p).print);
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
