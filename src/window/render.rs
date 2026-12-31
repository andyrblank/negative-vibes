//! Rendering the canvas from the editing proxy, off the UI thread, and the
//! histogram of what was rendered.

use adw::prelude::*;
use adw::subclass::prelude::ObjectSubclassIsExt;
use gtk::gdk;
use nv_process::Histogram;
use std::time::{Duration, Instant};

use super::Window;
use crate::i18n::tr;

/// A job may take this long before the window says that it is busy. Dragging a
/// slider renders many times a second and must not flash a message.
const SLOW: Duration = Duration::from_millis(800);
/// Once it is there, the message stays long enough to be read.
const SHOWN: Duration = Duration::from_millis(700);
/// How long a change waits for another before the picture is converted again:
/// clicking + several times is one change.
const SETTLE: Duration = Duration::from_millis(300);

/// One job the picture is waiting for. While it runs longer than [`SLOW`] the
/// window says "please wait"; dropping it takes the message down.
pub(super) struct SlowJob {
    win: glib::WeakRef<Window>,
    timer: std::rc::Rc<std::cell::RefCell<Option<glib::SourceId>>>,
    shown: std::rc::Rc<std::cell::Cell<Option<Instant>>>,
}

impl Drop for SlowJob {
    fn drop(&mut self) {
        if let Some(timer) = self.timer.take() {
            timer.remove(); // done before anyone had to wait
            return;
        }
        let win = self.win.clone();
        let take_down = move || {
            if let Some(win) = win.upgrade() {
                win.count_slow_jobs(-1);
            }
        };
        match SHOWN.checked_sub(self.shown.get().map_or(SHOWN, |t| t.elapsed())) {
            Some(rest) if !rest.is_zero() => _ = glib::timeout_add_local_once(rest, take_down),
            _ => take_down(),
        }
    }
}

impl Window {
    /// The message over the picture. It does not take clicks: the picture and
    /// the settings stay usable, and a change made meanwhile is not lost.
    pub(super) fn build_wait_box(&self) -> gtk::Box {
        let b = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(12)
            .halign(gtk::Align::Center)
            .valign(gtk::Align::Center)
            .can_target(false)
            .visible(false)
            .accessible_role(gtk::AccessibleRole::Status)
            .css_classes(["osd", "toolbar"])
            .build();
        b.append(&gtk::Spinner::builder().width_request(24).height_request(24).margin_start(12).margin_top(12).margin_bottom(12).build());
        b.append(&gtk::Label::builder().label(tr("Updating the picture. Please wait…")).margin_end(12).build());
        self.imp().wait_box.replace(Some(b.clone()));
        b
    }

    /// Say "please wait" if the job that begins now turns out to be slow.
    pub(super) fn slow_job(&self) -> SlowJob {
        let timer = std::rc::Rc::new(std::cell::RefCell::new(None));
        let shown = std::rc::Rc::new(std::cell::Cell::new(None));
        let (win, running, since) = (self.downgrade(), timer.clone(), shown.clone());
        *timer.borrow_mut() = Some(glib::timeout_add_local_once(SLOW, move || {
            running.take();
            since.set(Some(Instant::now()));
            if let Some(win) = win.upgrade() {
                win.count_slow_jobs(1);
            }
        }));
        SlowJob { win: self.downgrade(), timer, shown }
    }

    fn count_slow_jobs(&self, by: i32) {
        let imp = self.imp();
        let n = imp.slow_jobs.get().saturating_add_signed(by);
        imp.slow_jobs.set(n);
        if let Some(b) = imp.wait_box.borrow().as_ref() {
            b.set_visible(n > 0);
            if let Some(spinner) = b.first_child().and_downcast::<gtk::Spinner>() {
                spinner.set_spinning(n > 0);
            }
        }
        // The message has a spinner of its own.
        if let Some(loading) = imp.loading_picture.borrow().as_ref() {
            loading.set_visible(n == 0);
        }
    }

    /// Render the proxy with the current parameters. Only one render runs at
    /// a time; changes that arrive meanwhile collapse into one more render
    /// with the latest parameters, so a dragged slider never queues up work.
    /// A change that needs a new conversion first waits a moment for the next.
    pub(super) fn request_render(&self) {
        let imp = self.imp();
        if imp.render_busy.get() {
            imp.render_dirty.set(true);
            return;
        }
        if let Some(timer) = imp.render_timer.take() {
            timer.remove();
        }
        // A picture that is only just opening has nothing on screen to look at meanwhile.
        let opening = imp.last_rgb.borrow().2.is_empty();
        let quick = match (imp.proxy.borrow().as_ref(), imp.proc_params.borrow().as_ref()) {
            (Some(proxy), Some(params)) => imp.render_cache.is_converted(proxy, params),
            _ => return,
        };
        if opening || quick {
            self.render_now();
            return;
        }
        let weak = self.downgrade();
        let timer = glib::timeout_add_local_once(SETTLE, move || {
            if let Some(win) = weak.upgrade() {
                win.imp().render_timer.take();
                win.render_now();
            }
        });
        imp.render_timer.replace(Some(timer));
    }

    /// The picture on the canvas is not the latest yet.
    #[cfg(test)]
    pub(super) fn rendering(&self) -> bool {
        self.imp().render_busy.get() || self.imp().render_timer.borrow().is_some()
    }

    fn render_now(&self) {
        let imp = self.imp();
        let (Some(proxy), Some(params)) = (imp.proxy.borrow().clone(), imp.proc_params.borrow().clone()) else {
            return;
        };
        imp.render_busy.set(true);
        imp.render_dirty.set(false);
        let cache = imp.render_cache.clone();
        let generation = imp.load_gen.get();

        let slow = self.slow_job();
        let weak = self.downgrade();
        glib::MainContext::default().spawn_local(async move {
            let done = gio::spawn_blocking(move || {
                let out = nv_process::render_cached(&proxy, &params, &cache);
                let hist = Histogram::from_rgb8(&out.rgb);
                (proxy.width, proxy.height, out.rgb, hist, out.levels)
            })
            .await;
            drop(slow);
            let Some(win) = weak.upgrade() else { return };
            win.imp().render_busy.set(false);
            if win.imp().load_gen.get() == generation
                && let Some(loading) = win.imp().loading_picture.borrow().as_ref()
            {
                loading.stop();
            }
            if win.imp().load_gen.get() == generation
                && let Ok((w, h, rgb, hist, levels)) = done
            {
                win.show_rgb8(w, h, &rgb);
                win.drop_outdated_hq();
                *win.imp().histogram.borrow_mut() = Some(hist);
                *win.imp().levels.borrow_mut() = Some(levels);
                for area in [win.imp().levels_area.borrow(), win.imp().curve_area.borrow(), win.imp().wheel_area.borrow()] {
                    if let Some(a) = area.as_ref() {
                        a.queue_draw();
                    }
                }
                if let Some(area) = win.imp().histogram_area.borrow().as_ref() {
                    area.queue_draw();
                }
            }
            if win.imp().render_dirty.replace(false) {
                win.request_render();
            }
        });
    }

    /// Put 8-bit RGB pixels on the canvas.
    pub(super) fn show_rgb8(&self, w: usize, h: usize, rgb: &[u8]) {
        if w == 0 || h == 0 || rgb.len() < w * h * 3 {
            return;
        }
        *self.imp().last_rgb.borrow_mut() = (w, h, rgb[..w * h * 3].to_vec());
        // Show the picture through the frame's rotation and flips.
        let oriented;
        let (w, h, rgb) = {
            let o = self.orientation();
            if o.is_identity() {
                (w, h, rgb)
            } else {
                let (ow, oh, px) = o.apply(&rgb[..w * h * 3], w, h, 3);
                oriented = px;
                (ow, oh, &oriented[..])
            }
        };
        let straightened;
        let rgb = if self.angle().abs() >= 0.005 {
            straightened = nv_process::straighten::straighten_u8(&rgb[..w * h * 3], w, h, 3, self.angle());
            &straightened[..]
        } else {
            rgb
        };
        // R8G8B8 (3-byte packed) is not natively supported by most GPU
        // drivers, and GTK's conversion corrupts it on Wayland/Vulkan; R8G8B8A8
        // is universally supported.
        let rgba: Vec<u8> = rgb[..w * h * 3].as_chunks::<3>().0.iter().flat_map(|px| [px[0], px[1], px[2], 255u8]).collect();
        let texture = gdk::MemoryTexture::new(w as i32, h as i32, gdk::MemoryFormat::R8g8b8a8, &glib::Bytes::from_owned(rgba), w * 4);
        if let Some(pic) = self.imp().canvas_picture.borrow().as_ref() {
            pic.set_paintable(Some(texture.upcast_ref::<gdk::Paintable>()));
        }
    }

    /// The histogram strip at the top of the inspector.
    pub(super) fn build_histogram(&self) -> gtk::DrawingArea {
        let area = gtk::DrawingArea::builder().content_height(110).margin_start(12).margin_end(12).margin_bottom(6).build();
        area.add_css_class("card");

        let weak = self.downgrade();
        area.set_draw_func(move |area, cr, w, h| {
            let Some(win) = weak.upgrade() else { return };
            let hist = win.imp().histogram.borrow();
            let Some(hist) = hist.as_ref() else { return };
            let (w, h) = (w as f64, h as f64);
            let peak = hist.peak().max(1) as f64;
            let bar = w / 256.0;

            for (chan, rgb) in [(&hist.r, (0.9, 0.2, 0.2)), (&hist.g, (0.2, 0.7, 0.3)), (&hist.b, (0.25, 0.4, 0.95))] {
                cr.set_source_rgba(rgb.0, rgb.1, rgb.2, 0.45);
                cr.move_to(0.0, h);
                for (i, n) in chan.iter().enumerate() {
                    // A square root keeps a few tall bins from hiding the rest.
                    let y = h - (*n as f64 / peak).sqrt().min(1.0) * (h - 4.0);
                    cr.line_to(i as f64 * bar, y);
                    cr.line_to((i + 1) as f64 * bar, y);
                }
                cr.line_to(w, h);
                cr.close_path();
                let _ = cr.fill();
            }

            let c = area.color();
            cr.set_source_rgba(c.red() as f64, c.green() as f64, c.blue() as f64, 0.8);
            cr.set_line_width(1.0);
            for (i, n) in hist.luma.iter().enumerate() {
                let y = h - (*n as f64 / peak).sqrt().min(1.0) * (h - 4.0);
                if i == 0 { cr.move_to(0.0, y) } else { cr.line_to(i as f64 * bar, y) }
            }
            let _ = cr.stroke();
        });
        area
    }
}
