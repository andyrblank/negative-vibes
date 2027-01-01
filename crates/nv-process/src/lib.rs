// Pixel loops index channels and rows directly; the iterator forms clippy suggests read worse here.
#![allow(unknown_lints, clippy::needless_range_loop, clippy::too_many_arguments, clippy::manual_memcpy, clippy::chunks_exact_to_as_chunks)]

pub mod analysis;
pub mod aperture;
pub mod colour;
mod conversion;
pub mod curves;
pub mod deconv;
mod deconv_psf;
pub mod densitometer;
pub mod detail;
pub mod dust;
pub mod histogram;
pub mod input;
pub mod orient;
pub(crate) mod par;
pub mod params;
pub mod proxy;
pub mod settings;
pub mod straighten;
pub mod tiles;
mod tone;

pub use analysis::{FrameAnalysis, analyse_frame, analysis_fields, roll_analysis};
pub use colour::{ColourParams, GREY_PRESETS, GreyMix};
pub use curves::{Curve, Curves};
pub use deconv::DeconvParams;
pub use detail::{AacoGrid, DetailParams, NoiseLevel, Placement, Quality, UsmParams};
pub use dust::{DefectType, DustMethod, DustMode, DustParams, Stroke};
pub use histogram::Histogram;
pub use input::InputProfile;
pub use orient::{DisplayOp, Orientation};
pub use params::ToneParams;
pub use params::{ImageType, ProcessParams, Rendering};
pub use proxy::{DEFAULT_PROXY_PIXELS, Proxy, ProxyBuilder};
pub use settings::{Look, Settings};
pub use tiles::render_toned_region_straightened;

use nv_film::FilmProfile;
use nv_image::FrameBuf;

/// Run the pipeline on a raw scan at full resolution and return display-ready
/// u8 sRGB pixels (`w × h × 3`, R8G8B8).
pub fn process(raw: &FrameBuf, params: &ProcessParams) -> Vec<u8> {
    render(&Proxy::from_raw(raw, usize::MAX), params)
}

/// A render and the histogram of what went into the tone stage.
pub struct Rendered {
    /// Display-ready sRGB, `w × h × 3`.
    pub rgb: Vec<u8>,
    /// 256-bin histogram of the converted picture's luminance, in the
    /// perceptual encoding, before black and white points: the levels
    /// widget draws it with the points on top.
    pub levels: [u32; 256],
}

/// Run the pipeline on a proxy: 4 Conversion → 5 Tone → 8 gamma-2.2 output.
pub fn render(proxy: &Proxy, params: &ProcessParams) -> Vec<u8> {
    render_detailed(proxy, params).rgb
}

/// [`render`], plus the levels histogram, from the same conversion.
pub fn render_detailed(proxy: &Proxy, params: &ProcessParams) -> Rendered {
    render_cached(proxy, params, &RenderCache::default())
}

/// What stage 4 depends on. Tone, balance and curves are not in it.
#[derive(Clone, PartialEq)]
struct ConvKey {
    proxy: u64,
    image_type: ImageType,
    profile: FilmProfile,
    conversion: params::ConversionParams,
    dust: dust::DustParams,
    deconv: deconv::DeconvParams,
    /// The scanner profile changes every value of a slide, so a different one
    /// is a different conversion.
    input: Option<input::InputProfile>,
}

impl ConvKey {
    fn new(proxy: &Proxy, params: &ProcessParams) -> Self {
        Self {
            proxy: proxy.id,
            image_type: params.image_type,
            profile: params.profile.clone(),
            conversion: params.conversion.clone(),
            dust: params.dust.clone(),
            deconv: params.deconv,
            input: params.input.clone(),
        }
    }
}

/// Remembers the last converted picture, so a change that only touches tone
/// (the common case: a slider, a curve, a pipette) skips the conversion, which
/// is most of the work. Changing the picture, film base, exposure, cast or
/// anything else stage 4 reads converts again.
///
/// The picture without its dust is remembered as well: repairing it takes far
/// longer than converting, and exposure, film base and cast do not touch it.
#[derive(Default)]
pub struct RenderCache {
    last: std::sync::Mutex<Option<(ConvKey, std::sync::Arc<Converted>)>>,
    repaired: std::sync::Mutex<Option<(RepairKey, std::sync::Arc<Repaired>)>>,
    conversions: std::sync::atomic::AtomicUsize,
    repairs: std::sync::atomic::AtomicUsize,
}

/// What stages 2 and 3b depend on.
#[derive(Clone, PartialEq)]
struct RepairKey {
    proxy: u64,
    infrared: bool,
    dust: dust::DustParams,
    deconv: deconv::DeconvParams,
}

/// The transmission stage 4 converts, where it is not simply the scan's own,
/// and in Mark mode what dust detection found.
struct Repaired {
    pixels: Option<Vec<f32>>,
    mask: Option<Vec<u8>>,
}

impl RenderCache {
    /// How many times stage 4 actually ran.
    pub fn conversions(&self) -> usize {
        self.conversions.load(std::sync::atomic::Ordering::Relaxed)
    }
}

impl RenderCache {
    /// How many times stages 2 and 3b actually ran.
    pub fn repairs(&self) -> usize {
        self.repairs.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Whether [`render_cached`] would only have to do the quick part: the
    /// conversion for these parameters is here. Never waits.
    pub fn is_converted(&self, proxy: &Proxy, params: &ProcessParams) -> bool {
        self.last.try_lock().is_ok_and(|last| last.as_ref().is_some_and(|(k, _)| *k == ConvKey::new(proxy, params)))
    }

    fn repaired(&self, proxy: &Proxy, params: &ProcessParams) -> std::sync::Arc<Repaired> {
        let key = RepairKey { proxy: proxy.id, infrared: params.uses_infrared(), dust: params.dust.clone(), deconv: params.deconv };
        let mut last = self.repaired.lock().unwrap_or_else(|e| e.into_inner());
        match last.as_ref() {
            Some((k, r)) if *k == key => r.clone(),
            _ => {
                self.repairs.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let r = std::sync::Arc::new(repair_stage(proxy, params));
                *last = Some((key, r.clone()));
                r
            }
        }
    }
}

/// The converted picture, from the cache when nothing stage 4 reads has changed.
fn converted(proxy: &Proxy, params: &ProcessParams, cache: &RenderCache) -> std::sync::Arc<Converted> {
    let key = ConvKey::new(proxy, params);
    let mut last = cache.last.lock().unwrap_or_else(|e| e.into_inner());
    match last.as_ref() {
        Some((k, c)) if *k == key => c.clone(),
        _ => {
            cache.conversions.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let repaired = cache.repaired(proxy, params);
            let pixels = convert_repaired(proxy, &repaired, params);
            let c = std::sync::Arc::new(Converted { pixels, mask: repaired.mask.clone() });
            *last = Some((key, c.clone()));
            c
        }
    }
}

/// [`render_detailed`] through a [`RenderCache`].
pub fn render_cached(proxy: &Proxy, params: &ProcessParams, cache: &RenderCache) -> Rendered {
    if proxy.is_empty() {
        return Rendered { rgb: Vec::new(), levels: [0; 256] };
    }
    let converted = converted(proxy, params, cache);

    let mut levels = [0u32; 256];
    let b = params.tone.balance;
    let parts = par::map_pixels(&converted.pixels, |pixels| {
        let mut levels = [0u32; 256];
        for px in pixels.chunks_exact(3) {
            let l = (0.2126 * px[0] * b[0] + 0.7152 * px[1] * b[1] + 0.0722 * px[2] * b[2]).clamp(0.0, 1.0);
            levels[((l.powf(1.0 / 2.2) * 255.0 + 0.5) as usize).min(255)] += 1;
        }
        levels
    });
    for part in parts {
        levels.iter_mut().zip(part).for_each(|(sum, n)| *sum += n);
    }

    Rendered { rgb: encode_output(&finish(proxy, &converted, params, Quality::Preview), false), levels }
}

/// [`render_toned`] through a [`RenderCache`], for a view that is rendered
/// again and again while its filters are being set.
pub fn render_toned_cached(proxy: &Proxy, params: &ProcessParams, cache: &RenderCache) -> Vec<f32> {
    if proxy.is_empty() {
        return Vec::new();
    }
    finish(proxy, &converted(proxy, params, cache), params, Quality::Full)
}

/// Everything after stage 4, in linear light.
fn finish(proxy: &Proxy, converted: &Converted, params: &ProcessParams, quality: Quality) -> Vec<f32> {
    let mut toned = tone::apply_tone(&converted.pixels, &params.tone);
    colour::apply(&mut toned, &params.colour);
    detail::apply(&mut toned, proxy.width, proxy.height, &params.detail, proxy.factor, quality, Placement { origin: proxy.origin, full: proxy.full });
    // B&W is one grey channel; collapse it before painting, or the marks go grey too.
    let grey = params.image_type == ImageType::BwNegative || params.colour.grey.enabled;
    if grey {
        grey_stage(&mut toned, params);
    }
    if let Some(mask) = &converted.mask {
        paint_marks(&mut toned, mask, params.dust.mark);
    }
    toned
}

/// The stage 4 result and, in Mark mode, what dust detection found.
struct Converted {
    pixels: Vec<f32>,
    mask: Option<Vec<u8>>,
}

/// Use the same detector, film guard and brush coordinates for rendering and
/// for the standalone mask. The latter must not depend on the overlay colour.
fn dust_stage(proxy: &Proxy, params: &ProcessParams) -> (Vec<f32>, Option<dust::DustReport>) {
    let ir = proxy.ir.as_deref().filter(|_| params.uses_infrared());
    dust::apply_placed(&proxy.pixels, ir, proxy.width, proxy.height, &params.dust, proxy.factor, proxy.origin, proxy.full)
}

/// Stage 2, then stage 4: dust removed from the transmission, then the
/// negative converted. In Mark mode the pixels are untouched and the mask
/// comes back, to be painted on the finished picture.
fn convert_stage(proxy: &Proxy, params: &ProcessParams) -> (Vec<f32>, Option<Vec<u8>>) {
    let repaired = repair_stage(proxy, params);
    (convert_repaired(proxy, &repaired, params), repaired.mask)
}

/// What is done to the transmission before it is converted: stages 2 and 3b.
fn repair_stage(proxy: &Proxy, params: &ProcessParams) -> Repaired {
    let (mut pixels, mask) = if params.dust_active(proxy.ir.is_some()) {
        let (px, report) = dust_stage(proxy, params);
        match params.dust.mode {
            dust::DustMode::Correct => (Some(px), None),
            _ => (None, report.map(|r| r.mask)),
        }
    } else {
        (None, None)
    };
    // Stage 3b: undo the scanner's own blur while the picture is still linear
    // light, which is the only place it can be undone rather than imitated.
    if !params.deconv.is_off() {
        let px = pixels.get_or_insert_with(|| proxy.pixels.clone());
        deconv::apply(px, proxy.width, proxy.height, &params.deconv, proxy.factor);
    }
    Repaired { pixels, mask }
}

/// Stage 4 on what [`repair_stage`] left.
fn convert_repaired(proxy: &Proxy, repaired: &Repaired, params: &ProcessParams) -> Vec<f32> {
    let src = repaired.pixels.as_deref().unwrap_or(&proxy.pixels);
    match params.image_type {
        ImageType::ColourNegative | ImageType::BwNegative => conversion::convert_negative(src, proxy.width, proxy.height, params),
        ImageType::Positive | ImageType::Kodachrome => match &params.input {
            // The scanner's own colour, from its IT8 profile, before the picture is normalised.
            Some(profile) => {
                let mut matched = src.to_vec();
                profile.apply(&mut matched);
                conversion::calibrated_positive(&matched, params)
            }
            None => conversion::normalise_positive(src, params),
        },
    }
}

/// Stage 4 only: the converted positive in linear light, before tone.
/// Auto levels measure this.
pub fn convert(proxy: &Proxy, params: &ProcessParams) -> Vec<f32> {
    convert_stage(proxy, params).0
}

/// Paint what dust detection found, for Mark mode, in the chosen colour
/// (bright magenta unless told otherwise).
fn paint_marks(toned: &mut [f32], mask: &[u8], colour: [f32; 3]) {
    for (px, m) in toned.chunks_exact_mut(3).zip(mask) {
        if *m != 0 {
            px.copy_from_slice(&colour);
        }
    }
}

/// Where auto levels measure the black and white points (F§5.1
/// `AutoThresholdBlack/White`), SilverFast's own values. What they cost per
/// channel is bounded separately, by `tone::CLIP_BUDGET`.
const AUTO_LEVELS_LOW: f32 = 0.02;
const AUTO_LEVELS_HIGH: f32 = 0.98;

/// Auto levels for the frame (F§5.1: the thresholds measure the black and white
/// points, which `tone::auto_tone` then maps to the targets a little inside the
/// ends, 10% border ignored): black and white points and the midtone that sets
/// the median to middle grey. Contrast is left as it was.
pub fn auto_tone(proxy: &Proxy, params: &ProcessParams) -> ToneParams {
    if proxy.is_empty() {
        return params.tone.clone();
    }
    auto_tone_cached(proxy, params, &RenderCache::default())
}

/// [`auto_tone`] through a [`RenderCache`]: the conversion on the canvas is
/// the one to measure, and making it again can take seconds.
pub fn auto_tone_cached(proxy: &Proxy, params: &ProcessParams, cache: &RenderCache) -> ToneParams {
    if proxy.is_empty() {
        return params.tone.clone();
    }
    let converted = converted(proxy, params, cache);
    let t = tone::auto_tone(
        &converted.pixels,
        proxy.width,
        proxy.height,
        params.conversion.region.or(Some([0.0, 0.0, 1.0, 1.0])),
        AUTO_LEVELS_LOW,
        AUTO_LEVELS_HIGH,
        params.tone.balance,
    );
    // The print has set its own brightness; moving the median again undoes it.
    let midtone = if params.is_print() { 1.0 } else { t.midtone };
    ToneParams { contrast: params.tone.contrast, midtone, ..t }
}

/// Estimate film base (the unexposed rebate) from a scan buffer.
pub fn estimate_film_base(raw: &FrameBuf) -> [f32; 3] {
    estimate_film_base_proxy(&Proxy::from_raw(raw, DEFAULT_PROXY_PIXELS))
}

/// The share of the picture allowed to be clearer than the film base before
/// the estimate is treated as too dark. Dust and scratches take emulsion off
/// and do pass more light than the base, so the constraint cannot be applied
/// to the single brightest pixel.
const BASE_PICTURE_TOLERANCE: f32 = 0.001;

/// Estimate film base from a proxy: the 98th-percentile transmission of the
/// outer twelfth on each side, raised if the picture itself says it must be.
///
/// The border is only a guess at where the rebate is, and on a scan framed
/// tight to the picture most of what it samples is not rebate at all. On
/// `bw-negative-glass-with-light` its 98th percentile lands on 0.249 while the
/// clear base is near 0.49 -- the rebate is under 1% of the sampled border, so
/// the percentile measures the picture's dark surround instead.
///
/// Nothing on the film can pass more light than its own unexposed base, so a
/// picture reaching past the estimate is proof the estimate is too dark. That
/// is the correction applied here. On a normally framed scan the picture stays
/// below the border estimate and nothing changes.
pub fn estimate_film_base_proxy(proxy: &Proxy) -> [f32; 3] {
    film_base_where(proxy, |_| true)
}

/// At least this much of the lamp's light in every channel: no film in the way.
const BARE_LIGHT: f32 = 0.9;

/// The film base of one frame on a preview that shows more than that frame, where `region` is
/// its rectangle in fractions. Without one this is [`estimate_film_base_proxy`].
///
/// A flatbed's preview shows the lamp itself beside the film, and nothing is brighter: measured
/// over the whole preview, that is taken for the base. So look at the frame alone, as its scan
/// will, and leave out any bare light a loosely drawn rectangle still holds, with the pixels
/// next to it, which are part film and part light.
pub fn estimate_film_base_in(proxy: &Proxy, region: Option<[f32; 4]>) -> [f32; 3] {
    let Some([x0, y0, x1, y1]) = region else { return estimate_film_base_proxy(proxy) };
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

fn film_base_where(proxy: &Proxy, film: impl Fn(usize) -> bool) -> [f32; 3] {
    let (w, h) = (proxy.width, proxy.height);
    if w == 0 || h == 0 {
        return [0.6, 0.3, 0.18];
    }
    let pixels = &proxy.pixels;
    let border_w = (w / 12).max(4);
    let border_h = (h / 12).max(4);

    let mut border: [Vec<f32>; 3] = [Vec::new(), Vec::new(), Vec::new()];
    let mut picture: [Vec<f32>; 3] = [Vec::new(), Vec::new(), Vec::new()];

    for y in 0..h {
        for x in 0..w {
            if !film(y * w + x) {
                continue;
            }
            let off = (y * w + x) * 3;
            let edge = x < border_w || x >= w.saturating_sub(border_w) || y < border_h || y >= h.saturating_sub(border_h);
            let into = if edge { &mut border } else { &mut picture };
            for c in 0..3 {
                into[c].push(pixels[off + c]);
            }
        }
    }

    let mut base = [0.0f32; 3];
    for c in 0..3 {
        // Either can be empty when only part of the image is film.
        let mut most = 0.0f32;
        if !border[c].is_empty() {
            most = percentile_98(&mut border[c]);
        }
        if !picture[c].is_empty() {
            most = most.max(percentile(&mut picture[c], 1.0 - BASE_PICTURE_TOLERANCE));
        }
        base[c] = if most > 0.0 { most } else { 1.0 };
    }
    base
}

fn percentile_98(vals: &mut [f32]) -> f32 {
    percentile(vals, 0.98)
}

fn percentile(vals: &mut [f32], frac: f32) -> f32 {
    if vals.is_empty() {
        return 1.0;
    }
    vals.sort_unstable_by(|a, b| a.partial_cmp(b).unwrap());
    let idx = ((vals.len() as f32 * frac) as usize).min(vals.len() - 1);
    vals[idx].max(0.01)
}

/// B&W negatives are one density channel: collapse to green-weighted
/// luminance, replicated to all three channels so every consumer can keep
/// treating the picture as RGB.
/// Grey by the chosen filter weights; a B&W negative with no filter chosen keeps
/// its usual green-weighted collapse.
fn grey_stage(pixels: &mut [f32], params: &ProcessParams) {
    if params.colour.grey.enabled {
        colour::to_grey(pixels, params.colour.grey.weights);
    } else {
        collapse_to_grey(pixels);
    }
}

fn collapse_to_grey(pixels: &mut [f32]) {
    for px in pixels.chunks_exact_mut(3) {
        let lum = 0.2126 * px[0] + 0.7152 * px[1] + 0.0722 * px[2];
        px.fill(lum);
    }
}

/// The picture after stage 5, as linear light in sRGB primaries, `w × h × 3`
/// in `[0, 1]`: what the exporters turn into 8- or 16-bit files in the
/// colour space the user chose. B&W negatives come out grey.
pub fn render_toned(proxy: &Proxy, params: &ProcessParams) -> Vec<f32> {
    render_toned_q(proxy, params, Quality::Full)
}

/// [`render_toned`] at a chosen quality: `Preview` leaves out the noise
/// reduction, which is too slow for the editing preview.
pub fn render_toned_q(proxy: &Proxy, params: &ProcessParams, quality: Quality) -> Vec<f32> {
    if proxy.is_empty() {
        return Vec::new();
    }
    let (pixels, mask) = convert_stage(proxy, params);
    finish(proxy, &Converted { pixels, mask }, params, quality)
}

/// The sRGB opto-electronic transfer function: linear light to encoded value.
#[inline]
pub fn srgb_oetf(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.003_130_8 { 12.92 * v } else { 1.055 * v.powf(1.0 / 2.4) - 0.055 }
}

/// Linear light to 8-bit sRGB, as the canvas shows it.
pub fn encode_srgb8(pixels: &[f32]) -> Vec<u8> {
    encode_output(pixels, false)
}

pub(crate) fn encode_output(pixels: &[f32], greyscale: bool) -> Vec<u8> {
    let mut linear;
    let pixels = if greyscale {
        linear = pixels.to_vec();
        collapse_to_grey(&mut linear);
        &linear[..]
    } else {
        pixels
    };
    let mut out = vec![0u8; pixels.len()];
    par::zip_pixels(&mut out, pixels, |out, pixels| {
        for (o, v) in out.iter_mut().zip(pixels) {
            *o = (srgb_oetf(*v) * 255.0 + 0.5) as u8;
        }
    });
    out
}

/// Build default ProcessParams for a given film profile.
/// The vibrance ([`ColourParams::acr`]) a frame starts with, by image type.
///
/// Colour negative stock loses chroma as its dyes age, and the conversion
/// cannot tell a faded dye from a dull subject: both arrive as a small spread
/// between the channels. This lifts the dull colours and leaves the vivid ones
/// alone (DESIGN.md §7.10). Slide film was never negative-converted and black
/// and white has no chroma to lift, so neither gets any.
///
/// Shared so that the application and `nv-cli render` cannot drift: the
/// command exists to show what the window would show, and it builds its
/// parameters by hand.
pub fn default_vibrance(image_type: ImageType) -> f32 {
    if image_type == ImageType::ColourNegative { 40.0 } else { 0.0 }
}

pub fn default_params_for(profile: &FilmProfile) -> ProcessParams {
    use params::{ConversionParams, ToneParams};
    let image_type = match profile.kind {
        nv_film::profile::FilmKind::BwNegative => ImageType::BwNegative,
        nv_film::profile::FilmKind::ColourNegative => ImageType::ColourNegative,
        _ => ImageType::Positive,
    };
    ProcessParams {
        image_type,
        profile: profile.clone(),
        conversion: ConversionParams {
            rendering: params::Rendering::Classic,
            print: None,
            film_base: None,
            exposure: 0.0,
            tolerance: 0.0016,
            auto_ccr: true,
            cast_removal: 1.0,
            d_max: None,
            cast_fit: None,
            region: None,
            positive_range: None,
        },
        tone: ToneParams::default(),
        deconv: deconv::DeconvParams::default(),
        detail: DetailParams::default(),
        colour: ColourParams { acr: default_vibrance(image_type), ..ColourParams::default() },
        input: None,
        dust: params::DustParams { mode: if image_type.supports_infrared() { dust::DustMode::Correct } else { dust::DustMode::Off }, ..Default::default() },
    }
}

/// Average of the `(2·radius+1)²` proxy pixels around `(fx, fy)` (fractions of
/// the image), as raw linear transmission. For the film base pipette.
pub fn sample_proxy(proxy: &Proxy, fx: f64, fy: f64, radius: usize) -> Option<[f32; 3]> {
    sample(&proxy.pixels, proxy.width, proxy.height, fx, fy, radius)
}

/// The same on the converted positive (stage 4 output, before tone), for the
/// white, grey and black pipettes. The conversion measures the whole picture,
/// so this converts all of it.
pub fn sample_converted(proxy: &Proxy, params: &ProcessParams, fx: f64, fy: f64, radius: usize) -> Option<[f32; 3]> {
    if proxy.is_empty() {
        return None;
    }
    sample_converted_cached(proxy, params, &RenderCache::default(), fx, fy, radius)
}

/// [`sample_converted`] through a [`RenderCache`].
pub fn sample_converted_cached(proxy: &Proxy, params: &ProcessParams, cache: &RenderCache, fx: f64, fy: f64, radius: usize) -> Option<[f32; 3]> {
    if proxy.is_empty() {
        return None;
    }
    sample(&converted(proxy, params, cache).pixels, proxy.width, proxy.height, fx, fy, radius)
}

fn sample(px: &[f32], w: usize, h: usize, fx: f64, fy: f64, radius: usize) -> Option<[f32; 3]> {
    if w == 0 || h == 0 || px.len() < w * h * 3 {
        return None;
    }
    let cx = ((fx.clamp(0.0, 1.0) * w as f64) as usize).min(w - 1);
    let cy = ((fy.clamp(0.0, 1.0) * h as f64) as usize).min(h - 1);
    let (x0, x1) = (cx.saturating_sub(radius), (cx + radius + 1).min(w));
    let (y0, y1) = (cy.saturating_sub(radius), (cy + radius + 1).min(h));
    let mut acc = [0f32; 3];
    for y in y0..y1 {
        for x in x0..x1 {
            for c in 0..3 {
                acc[c] += px[(y * w + x) * 3 + c];
            }
        }
    }
    let n = ((x1 - x0) * (y1 - y0)) as f32;
    Some([acc[0] / n, acc[1] / n, acc[2] / n])
}

/// What the pipettes change, as a new `ToneParams`.
pub mod pipette {
    use super::ToneParams;

    fn luma(rgb: [f32; 3], balance: [f32; 3]) -> f32 {
        0.2126 * rgb[0] * balance[0] + 0.7152 * rgb[1] * balance[1] + 0.0722 * rgb[2] * balance[2]
    }

    /// Grey pipette: gains that make `sample` neutral at the same luminance.
    pub fn grey(tone: &ToneParams, sample: [f32; 3]) -> ToneParams {
        let target = luma(sample, [1.0; 3]).max(1e-4);
        let gain = |c: usize| (target / sample[c].max(1e-4)).clamp(0.25, 4.0);
        ToneParams { balance: [gain(0), gain(1), gain(2)], ..tone.clone() }
    }

    /// White pipette: `sample` becomes white. Never at or below the black point.
    pub fn white(tone: &ToneParams, sample: [f32; 3]) -> ToneParams {
        let w = luma(sample, tone.balance).clamp(tone.black_point + 0.01, 1.0);
        ToneParams { white_point: w, ..tone.clone() }
    }

    /// Black pipette: `sample` becomes black. Never at or above the white point.
    pub fn black(tone: &ToneParams, sample: [f32; 3]) -> ToneParams {
        let b = luma(sample, tone.balance).clamp(0.0, tone.white_point - 0.01);
        ToneParams { black_point: b, ..tone.clone() }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn grey_makes_the_sample_neutral_and_keeps_its_brightness() {
            let t = grey(&ToneParams::default(), [0.6, 0.4, 0.2]);
            let out = [0.6 * t.balance[0], 0.4 * t.balance[1], 0.2 * t.balance[2]];
            assert!((out[0] - out[1]).abs() < 1e-3 && (out[1] - out[2]).abs() < 1e-3, "{out:?}");
            let before = 0.2126 * 0.6 + 0.7152 * 0.4 + 0.0722 * 0.2;
            assert!((out[1] - before).abs() < 0.01, "{} vs {before}", out[1]);
        }

        #[test]
        fn white_and_black_keep_the_points_ordered() {
            let t = ToneParams { black_point: 0.3, white_point: 0.8, ..ToneParams::default() };
            assert!(white(&t, [0.1, 0.1, 0.1]).white_point > 0.3);
            assert!(black(&t, [0.95, 0.95, 0.95]).black_point < 0.8);
            let w = white(&t, [0.7, 0.7, 0.7]);
            assert!((w.white_point - 0.7).abs() < 1e-3);
        }
    }
}

#[cfg(test)]
mod film_base_tests {
    use super::*;

    /// A scan framed tight to the picture, so the border the estimate samples
    /// is mostly dark surround with only a sliver of clear rebate -- the shape
    /// of `bw-negative-glass-with-light`, where the 98th percentile of the
    /// border landed at half the real base and crushed 17.8% of the picture.
    fn tight_framing(base: f32, bright: f32) -> Proxy {
        let (w, h) = (120, 90);
        let mut px = vec![0.0f32; w * h * 3];
        let (bw, bh) = (w / 12, h / 12);
        for y in 0..h {
            for x in 0..w {
                let edge = x < bw || x >= w - bw || y < bh || y >= h - bh;
                // Only the top row of the border is rebate; the rest is the
                // dark surround, so it dominates any percentile taken there.
                let v = if edge && y == 0 {
                    base
                } else if edge {
                    0.02
                } else if x % 3 == 0 {
                    bright
                } else {
                    0.05
                };
                for c in 0..3 {
                    px[(y * w + x) * 3 + c] = v;
                }
            }
        }
        Proxy { pixels: px, width: w, height: h, factor: 1, origin: (0, 0), full: (w, h), ir: None, id: 0 }
    }

    #[test]
    fn the_film_base_is_never_darker_than_the_picture_it_came_from() {
        // The picture reaches 0.40 while the rebate is a sliver, so the border
        // alone would put the base far below what the film passes.
        let p = tight_framing(0.45, 0.40);
        let base = estimate_film_base_proxy(&p);
        for c in 0..3 {
            assert!(base[c] >= 0.40, "channel {c}: base {} is darker than the picture", base[c]);
        }
    }

    #[test]
    fn a_normally_framed_scan_keeps_its_border_estimate() {
        // Rebate all round and a picture well inside it: the correction must
        // not fire, or every ordinary scan would have its base pulled up.
        let (w, h) = (120, 90);
        let mut px = vec![0.0f32; w * h * 3];
        let (bw, bh) = (w / 12, h / 12);
        for y in 0..h {
            for x in 0..w {
                let edge = x < bw || x >= w - bw || y < bh || y >= h - bh;
                let v = if edge { 0.50 } else { 0.05 + 0.1 * (x % 4) as f32 / 4.0 };
                for c in 0..3 {
                    px[(y * w + x) * 3 + c] = v;
                }
            }
        }
        let p = Proxy { pixels: px, width: w, height: h, factor: 1, origin: (0, 0), full: (w, h), ir: None, id: 0 };
        let base = estimate_film_base_proxy(&p);
        for c in 0..3 {
            assert!((base[c] - 0.50).abs() < 1e-3, "channel {c}: base moved to {}", base[c]);
        }
    }
}

#[cfg(test)]
mod exposure_tests {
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
}
