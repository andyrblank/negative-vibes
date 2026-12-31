//! The 1:1 loupe (DESIGN.md §7.3, F§6 "1:1 loupe preview"): a window onto
//! the picture at the scan's own resolution, around the pointer, rendered
//! with every filter at full quality. The whole-frame preview works on a
//! reduced copy and leaves noise reduction out; this is where sharpening,
//! grain reduction and dust repair are judged.

use crate::i18n::tr;
use std::time::Duration;

use adw::prelude::*;
use adw::subclass::prelude::ObjectSubclassIsExt;
use gtk::gdk;
use nv_process::{ProcessParams, Proxy, tiles::freeze};
use nv_store::RawReader;

use super::Window;
use crate::canvas_geom as geom;

/// Side of the loupe in pixels of the finished picture.
const SIZE: u32 = 360;
/// Context read around the block, for what looks at neighbours (dust repair
/// 24, noise reduction 5), at least: a wide sharpening radius needs more.
const MARGIN: u32 = 40;
/// Wait for the pointer to rest before rendering.
const SETTLE: Duration = Duration::from_millis(120);

impl Window {
    /// The loupe's frame, an overlay in the corner of the canvas.
    pub(super) fn build_loupe(&self) -> gtk::Frame {
        let picture = gtk::Picture::builder().content_fit(gtk::ContentFit::ScaleDown).can_shrink(false).width_request(SIZE as i32).height_request(SIZE as i32).build();
        let frame =
            gtk::Frame::builder().child(&picture).halign(gtk::Align::End).valign(gtk::Align::End).margin_end(12).margin_bottom(12).visible(false).css_classes(["card"]).build();
        frame.set_tooltip_text(Some(tr("1:1 at the scan's resolution, with every filter at full quality")));
        *self.imp().loupe_picture.borrow_mut() = Some(picture);
        frame
    }

    /// Show or hide the loupe.
    pub(super) fn set_loupe(&self, on: bool) {
        self.imp().loupe_on.set(on);
        if let Some(f) = self.imp().loupe_frame.borrow().as_ref() {
            f.set_visible(on);
        }
        if on {
            self.schedule_loupe();
        }
    }

    /// The pointer moved over the picture: where the loupe looks.
    pub(super) fn setup_loupe_pointer(&self, area: &gtk::DrawingArea) {
        let motion = gtk::EventControllerMotion::new();
        let weak = self.downgrade();
        motion.connect_motion(move |ctrl, x, y| {
            let (Some(win), Some(widget)) = (weak.upgrade(), ctrl.widget()) else { return };
            if !win.imp().loupe_on.get() && !win.imp().densi_on.get() {
                return;
            }
            let Some((iw, ih)) = win.canvas_image_size() else { return };
            let c = geom::content_rect(widget.width() as f64, widget.height() as f64, iw, ih);
            if let Some(p) = geom::point_to_frac(x, y, c) {
                win.imp().loupe_pointer.set(Some(p));
                win.update_densitometer(p);
                win.schedule_loupe();
            }
        });
        area.add_controller(motion);
    }

    /// Render the loupe soon, once the pointer (or the settings) have settled.
    pub(super) fn schedule_loupe(&self) {
        let imp = self.imp();
        if !imp.loupe_on.get() {
            return;
        }
        if let Some(id) = imp.loupe_timer.take() {
            id.remove();
        }
        let weak = self.downgrade();
        let id = glib::timeout_add_local_once(SETTLE, move || {
            if let Some(win) = weak.upgrade() {
                let _ = win.imp().loupe_timer.take();
                win.update_loupe();
            }
        });
        *imp.loupe_timer.borrow_mut() = Some(id);
    }

    fn update_loupe(&self) {
        let imp = self.imp();
        let (Some(proxy), Some(params), Some((sw, sh))) = (imp.proxy.borrow().clone(), imp.proc_params.borrow().clone(), self.scan_image_size().map(|(w, h)| (w as u32, h as u32)))
        else {
            return;
        };
        // The pointer is on the picture as shown; the scan may be turned.
        let (fx, fy) = imp.loupe_pointer.get().unwrap_or((0.5, 0.5));
        let (fx, fy) = self.unstraighten(fx, fy);
        let o = self.orientation();
        let p = o.rect_to_source([fx, fy, fx, fy]);
        let (cx, cy) = ((p[0] * sw as f64) as i64, (p[1] * sh as f64) as i64);

        // A whole block, even at the edge: slide it inwards rather than shrink it.
        let (bw, bh) = (SIZE.min(sw), SIZE.min(sh));
        let x0 = (cx - (SIZE / 2) as i64).clamp(0, (sw - bw) as i64) as u32;
        let y0 = (cy - (SIZE / 2) as i64).clamp(0, (sh - bh) as i64) as u32;
        self.render_in_background((x0, y0, bw, bh), proxy, params, o, None);
    }

    /// Render the scan block `(x0, y0, w, h)` at full quality in the
    /// background and show it in the loupe, or (`hq`) over the canvas.
    fn render_in_background(&self, (x0, y0, bw, bh): (u32, u32, u32, u32), proxy: std::sync::Arc<Proxy>, params: ProcessParams, o: nv_process::Orientation, hq: Option<HqPlace>) {
        let imp = self.imp();
        let Some((sw, sh)) = self.scan_image_size().map(|(w, h)| (w as u32, h as u32)) else { return };
        let margin = MARGIN.max(nv_process::detail::margin(&params.detail, 1) as u32);
        let (rx0, ry0) = (x0.saturating_sub(margin), y0.saturating_sub(margin));
        let (rw, rh) = ((x0 + bw + margin).min(sw) - rx0, (y0 + bh + margin).min(sh) - ry0);

        // A preview is in memory; a big scan is read from disk, just this block.
        let in_memory = imp.scan_buf.borrow().as_ref().map(|b| b.crop(rx0, ry0, rw, rh));
        let path = imp.displayed_file.borrow().clone();
        let aperture = imp.aperture.get().map_or((0, 0), |[x, y, _, _]| (x, y));
        let cached = imp.loupe_frozen.borrow().clone();

        let gen_cell = if hq.is_some() { &imp.hq_gen } else { &imp.loupe_gen };
        gen_cell.set(gen_cell.get() + 1);
        let generation = gen_cell.get();
        let slow = hq.is_some().then(|| self.slow_job());
        let cache = hq.is_some().then(|| imp.hq_cache.borrow().clone());
        // On screen a scan pixel is smaller than a screen pixel: average, not skip.
        let shrink = hq.map_or(1, |p| (1.0 / p.zoom).floor().max(1.0) as usize);
        let shown = params.clone();
        if hq.is_some() {
            imp.hq_busy.set(true);
        }
        let weak = self.downgrade();
        glib::MainContext::default().spawn_local(async move {
            let result = gio::spawn_blocking(move || {
                render_block(&proxy, &params, cached, in_memory, path, (sw, sh), (rx0, ry0, rw, rh), (x0, y0, bw, bh), o, aperture, cache.as_deref(), shrink)
            })
            .await;
            drop(slow);
            let Some(win) = weak.upgrade() else { return };
            if hq.is_some() {
                win.imp().hq_busy.set(false);
                if win.imp().hq_dirty.replace(false) {
                    win.schedule_hq();
                }
            }
            let current = if hq.is_some() { win.imp().hq_gen.get() } else { win.imp().loupe_gen.get() };
            if current != generation {
                return; // the pointer or the view moved on
            }
            if let Ok(Some((frozen_key, w, h, rgb))) = result {
                *win.imp().loupe_frozen.borrow_mut() = Some(frozen_key);
                if let Some(place) = hq {
                    win.show_hq(place, shown, w, h, &rgb);
                } else {
                    win.show_loupe(w, h, &rgb);
                }
            }
        });
    }

    fn show_loupe(&self, w: usize, h: usize, rgb: &[u8]) {
        let Some(pic) = self.imp().loupe_picture.borrow().clone() else { return };
        let rgba: Vec<u8> = rgb.as_chunks::<3>().0.iter().flat_map(|p| [p[0], p[1], p[2], 255]).collect();
        let texture = gdk::MemoryTexture::new(w as i32, h as i32, gdk::MemoryFormat::R8g8b8a8, &glib::Bytes::from_owned(rgba), w * 4);
        pic.set_paintable(Some(texture.upcast_ref::<gdk::Paintable>()));
    }
}

// ── Densitometer ──────────────────────────────────────────────────────────────

impl Window {
    /// Read the colour at `(fx, fy)` of the picture as shown: the scan's own
    /// (reduced) values, and the rendered picture's, side by side.
    fn update_densitometer(&self, (fx, fy): (f64, f64)) {
        let imp = self.imp();
        if !imp.densi_on.get() {
            return;
        }
        let Some(label) = imp.densi_label.borrow().clone() else { return };
        let (fx, fy) = self.unstraighten(fx, fy);
        let p = self.orientation().rect_to_source([fx, fy, fx, fy]);
        let before = imp.proxy.borrow().as_ref().and_then(|px| nv_process::densitometer::sample(&px.pixels, px.width, px.height, 3, p[0], p[1], 1));
        let after = {
            let last = imp.last_rgb.borrow();
            nv_process::densitometer::sample(&last.2, last.0, last.1, 3, p[0], p[1], 1)
        };
        label.set_label(&match (before, after) {
            (Some(b), Some(a)) => format!("R {:4.1}→{:3.0}  G {:4.1}→{:3.0}  B {:4.1}→{:3.0}", b[0] * 100.0, a[0], b[1] * 100.0, a[1], b[2] * 100.0, a[2]),
            _ => String::new(),
        });
    }
}

// ── Full-quality view of the visible region ──────────────────────────────────

/// Largest region the HQ view renders, in scan pixels: more than a screenful at
/// 1:1 on a large display, and bounded so that a mistake does not render a frame.
const HQ_MAX_PIXELS: f64 = 8_000_000.0;

/// Where on the canvas an HQ picture belongs.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HqPlace {
    zoom: f64,
    orientation: nv_process::Orientation,
    margin: (i32, i32),
    size: (i32, i32),
}

/// What the HQ view keeps between two renders of the same part of the scan, so
/// that moving a sharpening slider neither reads nor repairs it again.
#[derive(Default)]
pub struct HqCache {
    #[allow(clippy::type_complexity)]
    block: std::sync::Mutex<Option<((u64, (u32, u32, u32, u32)), std::sync::Arc<Proxy>)>>,
    render: nv_process::RenderCache,
}

impl HqCache {
    #[cfg(test)]
    pub fn repairs(&self) -> usize {
        self.render.repairs()
    }
}

/// `w × h` linear RGB with `k × k` pixels averaged into one.
fn averaged(px: Vec<f32>, w: usize, h: usize, k: usize) -> (Vec<f32>, usize, usize) {
    if k <= 1 {
        return (px, w, h);
    }
    let (ow, oh) = (w.div_ceil(k), h.div_ceil(k));
    let mut out = Vec::with_capacity(ow * oh * 3);
    for y in 0..oh {
        for x in 0..ow {
            let (x1, y1) = (((x + 1) * k).min(w), ((y + 1) * k).min(h));
            let mut sum = [0f32; 3];
            for yy in y * k..y1 {
                for p in px[(yy * w + x * k) * 3..(yy * w + x1) * 3].as_chunks::<3>().0 {
                    (0..3).for_each(|c| sum[c] += p[c]);
                }
            }
            let n = ((x1 - x * k) * (y1 - y * k)) as f32;
            out.extend(sum.map(|s| s / n));
        }
    }
    (out, ow, oh)
}

impl Window {
    /// The HQ picture, laid over the canvas under the frame and the brush
    /// strokes. It is not clickable: the canvas under it still gets the pointer.
    pub(super) fn build_hq(&self) -> gtk::Picture {
        let pic = gtk::Picture::builder().content_fit(gtk::ContentFit::Fill).halign(gtk::Align::Start).valign(gtk::Align::Start).visible(false).can_target(false).build();
        *self.imp().hq_picture.borrow_mut() = Some(pic.clone());
        pic
    }

    pub(super) fn set_hq(&self, on: bool) {
        self.imp().hq_on.set(on);
        if !on {
            self.hide_hq();
            self.imp().hq_gen.set(self.imp().hq_gen.get() + 1);
            self.update_sharp_note();
        } else {
            if self.angle().abs() >= 0.005 {
                self.show_toast(tr("The full-quality view needs the straightening set to zero"));
            } else if self.imp().zoom.get().is_none() {
                self.show_toast(tr("Zoom in for the full-quality view"));
            }
            self.schedule_hq();
        }
    }

    fn hide_hq(&self) {
        if let Some(p) = self.imp().hq_picture.borrow().as_ref() {
            p.set_visible(false);
        }
        self.imp().hq_shown.take();
    }

    /// The canvas has a newer picture: an HQ view with other tones or colours
    /// must not cover it. One that differs in sharpening only may stay until
    /// its successor is ready, or it would flicker at every step.
    pub(super) fn drop_outdated_hq(&self) {
        let imp = self.imp();
        let same = match (imp.hq_shown.borrow().as_ref(), imp.proc_params.borrow().as_ref()) {
            (Some((_, shown)), Some(now)) => ProcessParams { detail: now.detail.clone(), ..shown.clone() } == *now,
            _ => return,
        };
        if !same {
            self.hide_hq();
        }
    }

    /// Whether the canvas can show what the filters do to the scan at this
    /// zoom, and why not if it cannot.
    fn update_sharp_note(&self) {
        let imp = self.imp();
        let Some(row) = imp.usm_rows.borrow().as_ref().map(|r| r.0.clone()) else { return };
        // From about half a pixel up, the copy shows it well enough.
        let reduced = match (imp.proxy.borrow().as_ref(), imp.proc_params.borrow().as_ref()) {
            (Some(p), Some(params)) => p.factor > 1 && params.detail.usm_radius(p.factor) < 0.6,
            _ => false,
        };
        let note = if !reduced || !row.is_active() {
            ""
        } else if self.angle().abs() >= 0.005 {
            tr("Turn on 1:1 at the bottom to see the full effect")
        } else if !imp.hq_on.get() {
            tr("Turn on HQ at the bottom and zoom in to see the full effect")
        } else if self.hq_view().is_none() {
            tr("Zoom in to see the full effect")
        } else {
            ""
        };
        if row.subtitle().as_deref().unwrap_or("") != note {
            row.set_subtitle(note);
        }
    }

    /// The view scrolled, zoomed or changed: render the visible region soon.
    pub(super) fn schedule_hq(&self) {
        let imp = self.imp();
        self.update_sharp_note();
        // Zoomed or turned, the picture that is there is in the wrong place.
        let moved = imp.hq_shown.borrow().as_ref().is_some_and(|(p, _)| Some(p.zoom) != imp.zoom.get() || p.orientation != self.orientation());
        if moved || self.angle().abs() >= 0.005 {
            self.hide_hq();
        }
        if !imp.hq_on.get() {
            return;
        }
        if let Some(id) = imp.hq_timer.take() {
            id.remove();
        }
        let weak = self.downgrade();
        let id = glib::timeout_add_local_once(Duration::from_millis(250), move || {
            if let Some(win) = weak.upgrade() {
                let _ = win.imp().hq_timer.take();
                win.update_hq();
            }
        });
        *imp.hq_timer.borrow_mut() = Some(id);
    }

    /// The part of the scan on screen, and where it goes on the canvas, if the
    /// quick picture leaves out something that would be seen there. It is made
    /// from a copy that may be smaller than the scan, without noise reduction.
    fn hq_view(&self) -> Option<((u32, u32, u32, u32), HqPlace)> {
        let imp = self.imp();
        if self.angle().abs() >= 0.005 {
            return None;
        }
        let (z, scroll, (iw, ih)) = (imp.zoom.get()?, imp.canvas_scroll.borrow().clone()?, self.canvas_image_size()?);
        let factor = imp.proxy.borrow().as_ref()?.factor.max(1) as f64;
        let noise = imp.proc_params.borrow().as_ref()?.detail.noise != nv_process::NoiseLevel::Off;
        if !(factor > 1.0 && z * factor > 1.01 || noise && z >= 1.0) {
            return None;
        }
        // The visible part of the picture, in pixels of the picture as shown.
        let (hadj, vadj) = (scroll.hadjustment(), scroll.vadjustment());
        let (fw, fh) = (iw * z, ih * z);
        let (vx, vy) = (hadj.value().max(0.0).min((fw - hadj.page_size()).max(0.0)), vadj.value().max(0.0).min((fh - vadj.page_size()).max(0.0)));
        let (vw, vh) = (hadj.page_size().min(fw), vadj.page_size().min(fh));
        // Whole pixels, so that the picture lands exactly on the one under it.
        let (dx0, dy0) = ((vx / z).floor(), (vy / z).floor());
        let (dx1, dy1) = (((vx + vw) / z).ceil().min(iw), ((vy + vh) / z).ceil().min(ih));
        let (dw, dh) = (dx1 - dx0, dy1 - dy0);
        if dw * dh > HQ_MAX_PIXELS || dw < 8.0 || dh < 8.0 {
            return None;
        }
        // The same region of the scan.
        let o = self.orientation();
        let r = o.rect_to_source([dx0 / iw, dy0 / ih, dx1 / iw, dy1 / ih]);
        let (sw, sh) = self.scan_image_size()?;
        let (x0, y0) = ((r[0] * sw).round().max(0.0) as u32, (r[1] * sh).round().max(0.0) as u32);
        let (x1, y1) = ((r[2] * sw).round().min(sw) as u32, (r[3] * sh).round().min(sh) as u32);
        let px = |v: f64| (v * z).round() as i32;
        let place = HqPlace { zoom: z, orientation: o, margin: (px(dx0), px(dy0)), size: (px(dx1) - px(dx0), px(dy1) - px(dy0)) };
        (x1 > x0 && y1 > y0).then_some(((x0, y0, x1 - x0, y1 - y0), place))
    }

    fn update_hq(&self) {
        let imp = self.imp();
        self.update_sharp_note();
        let (Some(proxy), Some(params), Some((block, place))) = (imp.proxy.borrow().clone(), imp.proc_params.borrow().clone(), self.hq_view()) else {
            // The memory it needs is worth having back.
            imp.hq_cache.take();
            return self.hide_hq();
        };
        if imp.hq_shown.borrow().as_ref().is_some_and(|(p, shown)| *p == place && *shown == params) {
            return;
        }
        // The quick picture first, and one full-quality render at a time.
        if imp.render_busy.get() || imp.render_timer.borrow().is_some() {
            return self.schedule_hq();
        }
        if imp.hq_busy.get() {
            imp.hq_gen.set(imp.hq_gen.get().wrapping_add(1));
            imp.hq_dirty.set(true);
            return;
        }
        self.render_in_background(block, proxy, params, place.orientation, Some(place));
    }

    fn show_hq(&self, place: HqPlace, params: ProcessParams, w: usize, h: usize, rgb: &[u8]) {
        let imp = self.imp();
        let Some(pic) = imp.hq_picture.borrow().clone() else { return };
        // Changed meanwhile: its successor is on the way.
        if imp.zoom.get() != Some(place.zoom) || self.orientation() != place.orientation || imp.proc_params.borrow().as_ref() != Some(&params) {
            return self.schedule_hq();
        }
        pic.set_margin_start(place.margin.0);
        pic.set_margin_top(place.margin.1);
        pic.set_size_request(place.size.0, place.size.1);
        imp.hq_shown.replace(Some((place, params)));
        let rgba: Vec<u8> = rgb.as_chunks::<3>().0.iter().flat_map(|p| [p[0], p[1], p[2], 255]).collect();
        let texture = gdk::MemoryTexture::new(w as i32, h as i32, gdk::MemoryFormat::R8g8b8a8, &glib::Bytes::from_owned(rgba), w * 4);
        pic.set_paintable(Some(texture.upcast_ref::<gdk::Paintable>()));
        pic.set_visible(true);
    }
}

/// What the worker thread does: read the block, render it with the frozen
/// parameters, and cut out the loupe's block, turned as the picture is.
/// Returns the frozen parameters too, so they are not measured again while
/// nothing changes.
#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn render_block(
    proxy: &std::sync::Arc<Proxy>,
    params: &ProcessParams,
    cached: Option<(u64, ProcessParams, ProcessParams)>,
    in_memory: Option<nv_image::FrameBuf>,
    path: Option<std::path::PathBuf>,
    scan: (u32, u32),
    (rx0, ry0, rw, rh): (u32, u32, u32, u32),
    (x0, y0, bw, bh): (u32, u32, u32, u32),
    orientation: nv_process::Orientation,
    // Where the picture starts in the file. The canvas, and so every
    // coordinate here, is the picture alone (DESIGN.md §7.9); the file still
    // has the holder around it, so a seek into it has to add that back. The
    // in-memory buffer was cut to the picture when it was loaded, so it does
    // not.
    (ax, ay): (u32, u32),
    cache: Option<&HqCache>,
    shrink: usize,
) -> Option<((u64, ProcessParams, ProcessParams), usize, usize, Vec<u8>)> {
    let key = (proxy.id, (rx0, ry0, rw, rh));
    let kept = cache.and_then(|c| c.block.lock().ok()?.as_ref().filter(|(k, _)| *k == key).map(|(_, b)| b.clone()));
    let block = match kept {
        Some(b) => b,
        None => {
            let region = match in_memory {
                Some(r) => r,
                None => RawReader::region(&path?, rx0 + ax, ry0 + ay, rw, rh).ok()?,
            };
            if region.width == 0 {
                return None;
            }
            // Brush strokes and local contrast are kept for the whole scan: say where this is.
            let block = Proxy::from_raw_region(&region, 0, 0, region.width as usize, region.effective_height() as usize)
                .placed((rx0 as usize, ry0 as usize), (scan.0 as usize, scan.1 as usize));
            let block = std::sync::Arc::new(block);
            if let Some(mut slot) = cache.and_then(|c| c.block.lock().ok()) {
                *slot = Some((key, block.clone()));
            }
            block
        }
    };
    let frozen = match cached {
        Some((id, p, f)) if id == proxy.id && p == *params => f,
        _ => freeze(proxy, params),
    };
    let toned = match cache {
        Some(c) => nv_process::render_toned_cached(&block, &frozen, &c.render),
        None => nv_process::render_toned(&block, &frozen),
    };

    // Cut the block out of the region that was rendered with context around it.
    let (ox, oy) = ((x0 - rx0) as usize, (y0 - ry0) as usize);
    let (cw, ch) = ((bw as usize).min(block.width - ox), (bh as usize).min(block.height - oy));
    let mut cut = Vec::with_capacity(cw * ch * 3);
    for y in 0..ch {
        let row = ((oy + y) * block.width + ox) * 3;
        cut.extend_from_slice(&toned[row..row + cw * 3]);
    }
    let (cut, cw, ch) = averaged(cut, cw, ch, shrink);
    let rgb = nv_process::encode_srgb8(&cut);
    let (w, h, rgb) = orientation.apply(&rgb, cw, ch, 3);
    Some(((proxy.id, params.clone(), frozen), w, h, rgb))
}

#[cfg(test)]
mod tests {
    use super::*;
    use nv_film::builtin_profiles;
    use nv_process::{DustMode, NoiseLevel, Orientation, UsmParams, default_params_for};
    use std::sync::Arc;

    fn tulip() -> nv_image::FrameBuf {
        RawReader::read(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/fixtures/plustek8200i/tulip-600.pnm")).unwrap()
    }

    /// The loupe's block is the same block of the whole picture, rendered at
    /// full quality: same colours, sharpening and noise reduction as an
    /// export would give there, with the right orientation, and only the
    /// block (not the margin it was rendered with) comes back.
    #[test]
    fn the_loupe_shows_what_the_whole_picture_shows_at_that_place() {
        let raw = tulip();
        let proxy = Arc::new(Proxy::from_raw(&raw, nv_process::DEFAULT_PROXY_PIXELS));
        let mut params = default_params_for(&builtin_profiles()[0]);
        params.dust.mode = DustMode::Off; // dust measures each region for itself
        params.detail.usm = UsmParams { enabled: true, amount: 200.0, radius: 1.6, threshold: 0 };
        params.detail.noise = NoiseLevel::Light;
        let frozen = freeze(&proxy, &params);

        let (x0, y0, bw, bh) = (300u32, 200u32, 180u32, 120u32);
        let (rx0, ry0) = (x0 - MARGIN, y0 - MARGIN);
        let (rw, rh) = (bw + 2 * MARGIN, bh + 2 * MARGIN);
        for o in [Orientation::IDENTITY, Orientation { rotation: 1, flip_h: true, flip_v: false }] {
            let (_, w, h, got) = render_block(&proxy, &params, None, Some(raw.crop(rx0, ry0, rw, rh)), None, (raw.width, raw.effective_height()), (rx0, ry0, rw, rh), (x0, y0, bw, bh), o, (0, 0), None, 1).expect("a block");
            assert_eq!(o.output_size(bw as usize, bh as usize), (w, h), "{o:?}");

            // The same block, cut from the whole picture rendered at once.
            let whole = nv_process::render_toned(&Proxy::from_raw(&raw, usize::MAX), &frozen);
            let mut cut = Vec::new();
            for y in y0..y0 + bh {
                cut.extend_from_slice(&whole[((y * raw.width + x0) * 3) as usize..][..bw as usize * 3]);
            }
            let (_, _, want) = o.apply(&nv_process::encode_srgb8(&cut), bw as usize, bh as usize, 3);
            let worst = got.iter().zip(&want).map(|(a, b)| (*a as i32 - *b as i32).abs()).max().unwrap();
            assert!(worst <= 1, "{o:?}: the loupe differs from the picture by {worst} levels");
        }
    }

    /// The canvas shows the picture with the holder cut off (DESIGN.md §7.9),
    /// so every coordinate the loupe is given counts from the picture's corner
    /// -- but the file on disk still has the holder around it. A seek into it
    /// has to add that back, or the loupe lands somewhere else entirely: on
    /// this fixture the picture starts 37 rows down, so a block would come
    /// back 37 rows high in the wrong place.
    #[test]
    fn the_loupe_seeks_past_the_holder_to_reach_the_picture() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/fixtures/plustek8200i/tulip-600.pnm");
        let raw = tulip();
        let whole = Proxy::from_raw(&raw, nv_process::DEFAULT_PROXY_PIXELS);
        let [ax, ay, x1, y1] = nv_process::aperture::picture_window_of(&whole).expect("an aperture");
        assert!(ay > 0, "the fixture no longer has a holder to seek past");

        // What the window does when it loads this scan.
        let (pw, ph) = (x1 - ax + 1, y1 - ay + 1);
        let f = whole.factor.max(1);
        let picture = Arc::new(whole.cropped(ax as usize / f, ay as usize / f, pw as usize / f, ph as usize / f));
        let cut = raw.crop(ax, ay, pw, ph);

        let mut params = default_params_for(&builtin_profiles()[0]);
        params.dust.mode = DustMode::Off;
        let (x0, y0, bw, bh) = (200u32, 150u32, 160u32, 110u32);
        let (rx0, ry0) = (x0 - MARGIN, y0 - MARGIN);
        let (rw, rh) = (bw + 2 * MARGIN, bh + 2 * MARGIN);
        let o = Orientation::IDENTITY;

        // Read from the file, which still holds the holder: the offset is the
        // only thing that puts the block in the right place.
        let (_, w, h, from_disk) = render_block(&picture, &params, None, None, Some(path), (pw, ph), (rx0, ry0, rw, rh), (x0, y0, bw, bh), o, (ax, ay), None, 1).expect("a block from the file");
        // The same block from the buffer the window keeps, already cut.
        let (_, _, _, from_memory) =
            render_block(&picture, &params, None, Some(cut.crop(rx0, ry0, rw, rh)), None, (pw, ph), (rx0, ry0, rw, rh), (x0, y0, bw, bh), o, (ax, ay), None, 1).expect("a block from memory");

        assert_eq!((w, h), (bw as usize, bh as usize));
        let worst = from_disk.iter().zip(&from_memory).map(|(a, b)| (*a as i32 - *b as i32).abs()).max().unwrap();
        assert!(worst <= 1, "the loupe reads {worst} levels away from where the canvas is looking");
    }

    /// Local contrast and brush strokes belong to a place in the scan, and
    /// sharpening again neither reads nor converts the block again.
    #[test]
    fn a_block_knows_its_place_and_is_kept_while_it_is_sharpened() {
        let raw = tulip();
        let proxy = Arc::new(Proxy::from_raw(&raw, nv_process::DEFAULT_PROXY_PIXELS));
        let mut params = default_params_for(&builtin_profiles()[0]);
        params.dust.mode = DustMode::Mark;
        // Only the stroke: what the detector finds depends on how much it sees.
        params.image_type = nv_process::ImageType::BwNegative;
        params.dust.method = nv_process::DustMethod::Infrared;
        params.dust.include = vec![nv_process::Stroke { points: vec![[0.5, 0.5]], radius: 0.02 }];
        params.detail.local_contrast = 60.0;
        let (block, scan) = ((raw.width / 2 - 60, raw.effective_height() / 2 - 50, 120u32, 100u32), (raw.width, raw.effective_height()));
        let read = (block.0 - MARGIN, block.1 - MARGIN, block.2 + 2 * MARGIN, block.3 + 2 * MARGIN);
        let cache = HqCache::default();
        let show = |params: &ProcessParams, source: Option<nv_image::FrameBuf>, shrink| {
            render_block(&proxy, params, None, source, None, scan, read, block, Orientation::IDENTITY, (0, 0), Some(&cache), shrink)
        };
        let source = || Some(raw.crop(read.0, read.1, read.2, read.3));
        let whole = nv_process::render_toned(&Proxy::from_raw(&raw, usize::MAX), &freeze(&proxy, &params));
        let mut cut = Vec::new();
        for y in block.1..block.1 + block.3 {
            cut.extend_from_slice(&whole[((y * raw.width + block.0) * 3) as usize..][..block.2 as usize * 3]);
        }
        let (_, _, _, got) = show(&params, source(), 1).unwrap();
        let worst = got.iter().zip(nv_process::encode_srgb8(&cut)).map(|(a, b)| (*a as i32 - b as i32).abs()).max().unwrap();
        assert!(worst <= 1, "{worst} levels away from the whole picture");

        params.detail.usm = UsmParams { enabled: true, amount: 300.0, radius: 1.4, threshold: 0 };
        let (_, w, h, sharper) = show(&params, None, 1).expect("the block was kept");
        assert_eq!((w, h, cache.repairs(), cache.render.conversions()), (120, 100, 1, 1));
        assert_ne!(sharper, got);
        let (_, w, h, smaller) = show(&params, None, 2).unwrap();
        assert_eq!((w, h, smaller.len()), (60, 50, 60 * 50 * 3));
        assert_eq!(averaged(vec![0.0, 0.0, 0.0, 1.0, 1.0, 1.0, 0.5, 0.5, 0.5], 3, 1, 2), (vec![0.5; 6], 2, 1));
    }

    #[test]
    fn a_block_outside_the_scan_gives_nothing() {
        let raw = tulip();
        let proxy = Arc::new(Proxy::from_raw(&raw, nv_process::DEFAULT_PROXY_PIXELS));
        let params = default_params_for(&builtin_profiles()[0]);
        assert!(
            render_block(
                &proxy,
                &params,
                None,
                Some(raw.crop(5000, 5000, 100, 100)),
                None,
                (raw.width, raw.effective_height()),
                (5000, 5000, 100, 100),
                (5000, 5000, 100, 100),
                Orientation::IDENTITY,
                (0, 0),
                None,
                1
            )
            .is_none()
        );
    }
}
