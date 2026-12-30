//! Scanners that see several frames at once, such as a flatbed with a film holder: one preview
//! shows the whole holder, and every negative on it gets a box. A box is an ordinary frame of
//! the roll; the boxes of a holder are the frames that share its preview file.

use crate::i18n::tr;
use adw::prelude::*;
use adw::subclass::prelude::ObjectSubclassIsExt;
use nv_process::Orientation;
use nv_store::{Frame, FrameState};

use super::{HANDLE_REACH, Window, imp};
use crate::canvas_geom as geom;

/// 35 mm film: a picture, and the film between two pictures of a strip.
const PICTURE_MM: [f64; 2] = [36.0, 24.0];
const GAP_MM: f64 = 2.0;
/// Between the pictures of two strips there is more: both rows of perforations and the holder.
const STRIP_GAP_MM: f64 = 12.0;

/// The bar over the holder: what is on it, and the way back to it from a scan.
pub struct HolderBar {
    bar: gtk::Box,
    back: gtk::Button,
    message: gtk::Label,
    remove: gtk::Button,
}

/// What a press on the holder starts.
pub(super) enum Press {
    /// Move or resize the selected box, which was here.
    Grab(geom::Grab, [f64; 4]),
    /// Draw a new box.
    Draw,
    Nothing,
}

struct FilmBox {
    idx: u32,
    /// Fractions of the holder as shown.
    rect: [f64; 4],
    scanned: bool,
}

fn overlap(a: [f64; 4], b: [f64; 4]) -> bool {
    a[0] < b[2] && b[0] < a[2] && a[1] < b[3] && b[1] < a[3]
}

/// Where the box after `last` goes: the next free place along the strip, then the next strip.
/// The last picture of a strip may be a little closer than the steps add up to: a box that
/// would stick out by less than a sixth is moved in instead, and may touch the one before.
fn next_slot(boxes: &[[f64; 4]], last: [f64; 4], gap: [f64; 2]) -> Option<[f64; 4]> {
    let (w, h) = (last[2] - last[0], last[3] - last[1]);
    let left = boxes.iter().map(|b| b[0]).fold(last[0], f64::min);
    let (mut x, mut y) = (last[2] + gap[0], last[1]);
    loop {
        if x + w > 1.0 && x + w - 1.0 <= w / 6.0 {
            x = 1.0 - w;
        }
        if x + w > 1.0 + 1e-9 {
            (x, y) = (left, y + h + gap[1]);
        }
        if y + h > 1.0 || x + w > 1.0 + 1e-9 {
            return None;
        }
        let slot = [x, y, x + w, y + h];
        let core = [x + w * 0.15, y, x + w * 0.85, y + h];
        match boxes.iter().find(|b| overlap(**b, core)) {
            Some(b) => x = b[2] + gap[0],
            None => return Some(slot),
        }
    }
}

/// Whether two boxes are on one strip: the middle of either is within the other.
fn same_strip(a: [f64; 4], b: [f64; 4]) -> bool {
    let within = |p: [f64; 4], q: [f64; 4]| (q[1]..=q[3]).contains(&((p[1] + p[3]) / 2.0));
    within(a, b) || within(b, a)
}

/// `rect` made `w` by `h` around its middle, inside the picture.
fn resized(rect: [f64; 4], w: f64, h: f64) -> [f64; 4] {
    let x = ((rect[0] + rect[2] - w) / 2.0).clamp(0.0, 1.0 - w);
    let y = ((rect[1] + rect[3] - h) / 2.0).clamp(0.0, 1.0 - h);
    [x, y, x + w, y + h]
}

impl Window {
    /// Whether the canvas shows a holder with boxes, rather than one frame.
    pub(super) fn holder_view(&self) -> bool {
        let imp = self.imp();
        if imp.manual_advance.get() || !(imp.preview_ready.get() || self.holder_arriving()) {
            return false;
        }
        imp.multi_frame.get() || self.shares_preview()
    }

    /// The preview of a holder is coming in on its own, still empty canvas.
    fn holder_arriving(&self) -> bool {
        self.imp().arriving_size.get().is_some() && self.selected() == self.imp().scan_target.get() && !self.has_image()
    }

    /// Without a scanner to ask: several boxes were drawn on the selected frame's preview.
    fn shares_preview(&self) -> bool {
        let roll = self.imp().roll.borrow();
        let Some((roll, frame)) = roll.as_ref().and_then(|r| Some((r, r.frame(self.selected()?)?))) else { return false };
        frame.preview.is_some() && roll.frames.iter().any(|f| f.preview == frame.preview && f.geometry.crop != frame.geometry.crop)
    }

    /// The holder is shown lying down, and stays so however its pictures are turned.
    pub(super) fn holder_orientation(&self) -> Orientation {
        let size = if self.imp().preview_ready.get() { self.scan_image_size() } else { self.imp().arriving_size.get() };
        Orientation { rotation: if size.is_some_and(|(w, h)| h > w) { 3 } else { 0 }, ..Orientation::IDENTITY }
    }

    /// The preview of the film that is in the scanner now: the latest one made, or the last of a
    /// roll that was opened.
    fn loaded_holder(&self) -> Option<String> {
        let roll = self.imp().roll.borrow();
        let frames = &roll.as_ref()?.frames;
        let latest = self.imp().loaded_holder.borrow().clone().filter(|p| frames.iter().any(|f| f.preview.as_ref() == Some(p)));
        latest.or_else(|| frames.iter().filter(|f| f.preview.is_some()).max_by_key(|f| f.index)?.preview.clone())
    }

    /// The frames a batch scans: previewed, and not scanned yet. With a holder those are its
    /// boxes; what was left on an earlier holder is no longer in the scanner.
    pub(super) fn frames_to_scan(&self) -> Vec<u32> {
        let holder = self.imp().multi_frame.get().then(|| self.loaded_holder());
        let roll = self.imp().roll.borrow();
        let Some(roll) = roll.as_ref() else { return Vec::new() };
        let mut frames = roll.frames_to_scan();
        if let Some(holder) = holder {
            frames.retain(|i| roll.frame(*i).is_some_and(|f| f.preview == holder && f.geometry.crop.is_some()));
        }
        frames
    }

    /// Whether the selected box can be scanned; says why not.
    pub(super) fn box_can_scan(&self) -> bool {
        if !self.imp().multi_frame.get() || self.selected_indices().len() > 1 {
            return true;
        }
        let Some((boxed, preview)) =
            self.selected().and_then(|i| self.imp().roll.borrow().as_ref()?.frame(i).filter(|f| f.preview.is_some()).map(|f| (f.geometry.crop.is_some(), f.preview.clone())))
        else {
            return true;
        };
        if !boxed {
            self.show_toast(tr("Drag a box around the first negative"));
        } else if preview != self.loaded_holder() {
            self.show_toast(tr("This frame is from an earlier holder. Put that film back and preview it again."));
            return false;
        }
        boxed
    }

    fn film_boxes(&self) -> Vec<FilmBox> {
        let o = self.holder_orientation();
        let roll = self.imp().roll.borrow();
        let Some((roll, shown)) = roll.as_ref().and_then(|r| Some((r, r.frame(self.selected()?)?.preview.clone()?))) else { return Vec::new() };
        roll.frames
            .iter()
            .filter(|f| f.preview.as_ref() == Some(&shown))
            .filter_map(|f| {
                let [w, h] = f.preview_size?;
                Some(FilmBox { idx: f.index, rect: o.rect_from_source(geom::crop_to_rect(f.geometry.crop?, w, h)?), scanned: f.raw.is_some() })
            })
            .collect()
    }

    /// Millimetres across the holder as shown.
    fn holder_mm(&self) -> Option<[f64; 2]> {
        let (w, h) = self.scan_image_size()?;
        let dpi = self.selected().and_then(|i| self.imp().roll.borrow().as_ref()?.frame(i)?.preview_dpi).filter(|d| *d > 0)?;
        let (w, h) = if self.holder_orientation().swaps_axes() { (h, w) } else { (w, h) };
        Some([w, h].map(|px| px / f64::from(dpi) * 25.4))
    }

    /// The same, the way the scanner sees it.
    pub(super) fn holder_window_mm(&self) -> Option<[f64; 2]> {
        let [w, h] = self.holder_mm().filter(|_| self.holder_view())?;
        Some(if self.holder_orientation().swaps_axes() { [h, w] } else { [w, h] })
    }

    fn being_scanned(&self, idx: u32) -> bool {
        self.imp().busy.get() && self.imp().scan_target.get() == Some(idx)
    }

    // ── Drawing ───────────────────────────────────────────────────────────────

    pub(super) fn draw_holder(&self, cr: &gtk::cairo::Context, (cx, cy, cw, ch): (f64, f64, f64, f64)) {
        let imp = self.imp();
        let (selection, focus, drafting) = (self.selected_indices(), self.selected(), imp.drafting.get());
        let live = self.frame_rect().map(|r| self.holder_orientation().rect_from_source(r));
        let mut boxes = self.film_boxes();
        // The box being dragged is where the pointer has it, not yet where the roll has it.
        if let (false, Some(live), Some(b)) = (drafting, live, boxes.iter_mut().find(|b| Some(b.idx) == focus)) {
            b.rect = live;
        }
        // The selected ones go on top.
        boxes.sort_by_key(|b| (selection.contains(&b.idx), Some(b.idx) == focus));
        let place = |r: [f64; 4]| (cx + r[0] * cw, cy + r[1] * ch, (r[2] - r[0]) * cw, (r[3] - r[1]) * ch);
        let draft = live.filter(|_| drafting);

        if !boxes.is_empty() || draft.is_some() {
            cr.push_group();
            cr.set_source_rgba(0.0, 0.0, 0.0, 0.4);
            cr.rectangle(cx, cy, cw, ch);
            let _ = cr.fill();
            cr.set_operator(gtk::cairo::Operator::Clear);
            for r in boxes.iter().map(|b| b.rect).chain(draft) {
                let (x, y, w, h) = place(r);
                cr.rectangle(x, y, w, h);
                let _ = cr.fill();
            }
            let _ = cr.pop_group_to_source();
            let _ = cr.paint();
        }
        let outline = |r: [f64; 4], chosen: bool| {
            let (x, y, w, h) = place(r);
            cr.set_source_rgba(0.0, 0.0, 0.0, 0.8);
            cr.set_line_width(if chosen { 5.0 } else { 3.0 });
            cr.rectangle(x, y, w, h);
            let _ = cr.stroke();
            if chosen { cr.set_source_rgb(1.0, 0.75, 0.2) } else { cr.set_source_rgb(1.0, 1.0, 1.0) }
            cr.set_line_width(if chosen { 3.0 } else { 1.5 });
            cr.rectangle(x, y, w, h);
            let _ = cr.stroke();
        };
        for b in &boxes {
            let (x, y, w, h) = place(b.rect);
            let scanning = self.being_scanned(b.idx) && imp.scan_kind.get() == imp::ScanKind::Final;
            if imp.batch.borrow().contains(&b.idx) {
                cr.set_source_rgba(0.0, 0.0, 0.0, 0.4);
                cr.rectangle(x, y, w, h);
                let _ = cr.fill();
            }
            outline(b.rect, selection.contains(&b.idx) || scanning);
            if Some(b.idx) == focus && !drafting && !scanning && imp.canvas_tool.get() == imp::CanvasTool::Frame && w > 40.0 && h > 40.0 {
                for (hx, hy) in [(x, y), (x + w / 2.0, y), (x + w, y), (x, y + h / 2.0), (x + w, y + h / 2.0), (x, y + h), (x + w / 2.0, y + h), (x + w, y + h)] {
                    cr.rectangle(hx - 3.5, hy - 3.5, 7.0, 7.0);
                    cr.set_source_rgb(1.0, 1.0, 1.0);
                    let _ = cr.fill_preserve();
                    cr.set_source_rgba(0.0, 0.0, 0.0, 0.8);
                    cr.set_line_width(1.0);
                    let _ = cr.stroke();
                }
            }
            // The frame's number, with a tick once it is scanned.
            let text = if scanning { format!("{} …", b.idx) } else { b.idx.to_string() };
            cr.select_font_face("sans-serif", gtk::cairo::FontSlant::Normal, gtk::cairo::FontWeight::Bold);
            cr.set_font_size(13.0);
            let advance = cr.text_extents(&text).map_or(10.0, |e| e.x_advance());
            let (tx, ty) = (x + 6.0, y + 6.0);
            let green = b.scanned && !scanning;
            if green { cr.set_source_rgb(0.1, 0.43, 0.24) } else { cr.set_source_rgb(0.1, 0.1, 0.12) }
            cr.rectangle(tx, ty, advance + if green { 28.0 } else { 12.0 }, 20.0);
            let _ = cr.fill();
            cr.set_source_rgb(1.0, 1.0, 1.0);
            cr.move_to(tx + 6.0, ty + 14.5);
            let _ = cr.show_text(&text);
            if green {
                let x = tx + advance + 11.0;
                cr.set_line_width(2.0);
                cr.move_to(x, ty + 10.0);
                cr.line_to(x + 3.5, ty + 13.5);
                cr.line_to(x + 10.0, ty + 6.0);
                let _ = cr.stroke();
            }
        }
        if let Some(r) = draft {
            outline(r, true);
        }
    }

    // ── The pointer ───────────────────────────────────────────────────────────

    /// The box under a point of the canvas, and what a press there would grab. The selected box
    /// comes first and is the only one whose edges can be dragged.
    fn box_at(&self, x: f64, y: f64, content: (f64, f64, f64, f64)) -> Option<(FilmBox, geom::Grab)> {
        let focus = self.selected();
        let mut boxes = self.film_boxes();
        boxes.sort_by_key(|b| Some(b.idx) != focus);
        boxes.into_iter().find_map(|b| {
            let on_focus = Some(b.idx) == focus;
            let grab = geom::hit_test(b.rect, x, y, content, if on_focus { HANDLE_REACH } else { 0.0 })?;
            Some((b, if on_focus { grab } else { geom::Grab::Move }))
        })
    }

    pub(super) fn holder_cursor(&self, x: f64, y: f64, content: (f64, f64, f64, f64)) -> Option<geom::Grab> {
        self.box_at(x, y, content).filter(|(b, _)| !self.being_scanned(b.idx)).map(|(_, grab)| grab)
    }

    pub(super) fn holder_press(&self, x: f64, y: f64, content: (f64, f64, f64, f64)) -> Press {
        let imp = self.imp();
        imp.open_on_release.set(None);
        let Some((b, grab)) = self.box_at(x, y, content) else {
            imp.drafting.set(true);
            return Press::Draw;
        };
        if b.scanned {
            imp.open_on_release.set(Some(b.idx));
            // A scanned box moves only once it was brought up on the holder on purpose.
            if self.selected() != Some(b.idx) {
                return Press::Nothing;
            }
        } else if self.selected() != Some(b.idx) {
            self.select_frame(b.idx);
        }
        if self.being_scanned(b.idx) { Press::Nothing } else { Press::Grab(grab, b.rect) }
    }

    /// The end of what [`holder_press`](Self::holder_press) started. Without `moved` it was a click.
    pub(super) fn holder_release(&self, grabbed: Option<[f64; 4]>, moved: bool) {
        let imp = self.imp();
        let open = imp.open_on_release.take();
        if imp.drafting.replace(false) {
            match self.frame_rect().filter(|[x0, y0, x1, y1]| moved && x1 - x0 >= geom::MIN_SIDE && y1 - y0 >= geom::MIN_SIDE) {
                Some(rect) => self.add_box_at(rect),
                None => self.set_frame_rect(self.stored_rect()),
            }
        } else if moved {
            if grabbed.is_some() {
                self.persist_frame_rect();
            }
        } else {
            if let Some(rect) = grabbed {
                self.set_frame_rect(Some(self.holder_orientation().rect_to_source(rect)));
            }
            if let Some(idx) = open {
                imp.preview_view.borrow_mut().remove(&idx);
                self.select_frame(idx);
            }
        }
    }

    /// Right-click on a box takes it away.
    pub(super) fn holder_right_click(&self, x: f64, y: f64, content: (f64, f64, f64, f64)) {
        if let Some((b, _)) = self.box_at(x, y, content) {
            self.remove_box(b.idx);
        }
    }

    // ── Boxes ─────────────────────────────────────────────────────────────────

    /// The selected frame's box as the roll has it.
    fn stored_rect(&self) -> Option<[f64; 4]> {
        let roll = self.imp().roll.borrow();
        let f = roll.as_ref()?.frame(self.selected()?)?;
        let [w, h] = f.preview_size?;
        geom::crop_to_rect(f.geometry.crop?, w, h)
    }

    /// A box at `rect` of the preview: for the frame the preview was made for while that has
    /// none, else for a new frame.
    fn add_box_at(&self, rect: [f64; 4]) {
        let imp = self.imp();
        let (Some(shown), Some((iw, ih))) = (self.selected(), self.scan_image_size()) else { return };
        let turned = self.holder_orientation();
        let idx = {
            let mut roll = imp.roll.borrow_mut();
            let Some(roll) = roll.as_mut() else { return };
            let Some(base) = roll.frame(shown).filter(|f| f.preview.is_some()).cloned() else { return };
            let boxless = roll.frames.iter().find(|f| f.preview == base.preview && f.raw.is_none() && f.geometry.crop.is_none()).map(|f| f.index);
            let idx = boxless.unwrap_or_else(|| {
                let next = roll.frames.iter().map(|f| f.index).max().unwrap_or(0) + 1;
                let mut f = Frame::new(next);
                f.preview = base.preview.clone();
                f.preview_size = base.preview_size;
                f.preview_dpi = base.preview_dpi;
                f.state = FrameState::Previewed;
                f.geometry.rotation = base.geometry.rotation;
                f.geometry.flip_h = base.geometry.flip_h;
                f.geometry.flip_v = base.geometry.flip_v;
                // The kind of film goes along. What was measured does not: the next strip may be another roll.
                f.overrides.image_type = base.overrides.image_type;
                f.overrides.profile = base.overrides.profile.clone();
                roll.frames.push(f);
                next
            });
            let Some(f) = roll.frame_mut(idx) else { return };
            f.geometry.crop = Some(geom::rect_to_crop(rect, iw as u32, ih as u32));
            // The first picture starts the way the holder is shown, and the next ones follow it.
            if boxless.is_some() && f.geometry.rotation == 0 && !f.geometry.flip_h && !f.geometry.flip_v {
                f.geometry.rotation = turned.rotation;
            }
            idx
        };
        self.set_frame_rect(Some(rect));
        self.select_only(Some(idx));
        self.rebuild_frame_list();
        self.load_params_for(Some(idx));
        self.spawn_thumbnails(vec![idx]);
        self.schedule_autosave();
    }

    /// One more box, as large as the last and next to it.
    pub(super) fn add_box(&self) {
        if !self.holder_view() {
            self.back_to_holder();
        }
        let (Some(_), true, Some(mm)) = (self.selected(), self.imp().preview_ready.get() && self.holder_view(), self.holder_mm()) else {
            self.show_toast(tr("Preview the film first"));
            return;
        };
        let boxes = self.film_boxes();
        let last = boxes.iter().find(|b| Some(b.idx) == self.selected()).or(boxes.last()).map(|b| b.rect);
        let rects: Vec<_> = boxes.iter().map(|b| b.rect).collect();
        let slot = match last {
            Some(last) => next_slot(&rects, last, [GAP_MM / mm[0], STRIP_GAP_MM / mm[1]]),
            None => {
                let [w, h] = [PICTURE_MM[0] / mm[0], PICTURE_MM[1] / mm[1]].map(|v| v.min(0.9));
                Some([0.05, 0.05, 0.05 + w, 0.05 + h])
            }
        };
        match slot {
            Some(rect) => self.add_box_at(self.holder_orientation().rect_to_source(rect)),
            None => self.show_toast(tr("There is no room for another box here. Drag one on the film instead.")),
        }
    }

    /// Take a box, and the frame it stands for, off the holder. A scan is only deleted by Delete.
    pub(super) fn remove_box(&self, idx: u32) {
        let imp = self.imp();
        let Some((scanned, preview)) = imp.roll.borrow().as_ref().and_then(|r| r.frame(idx)).map(|f| (f.raw.is_some(), f.preview.clone())) else { return };
        if scanned {
            self.show_toast(tr("This frame is scanned. Use Delete in the frame menu to remove it."));
            return;
        }
        if !self.removable(&[idx]) {
            return;
        }
        let shared = imp.roll.borrow().as_ref().is_some_and(|r| r.frames.iter().any(|f| f.index != idx && f.preview == preview));
        if shared {
            self.delete_frames(&[idx]);
            return;
        }
        // The last box: its frame keeps the preview, for the next one.
        if let Some(f) = imp.roll.borrow_mut().as_mut().and_then(|r| r.frame_mut(idx)) {
            f.geometry.crop = None;
        }
        self.set_frame_rect(None);
        self.refresh_region();
        self.rebuild_frame_list();
        self.spawn_thumbnails(vec![idx]);
        self.schedule_autosave();
    }

    /// The frame to show once the frames that used `preview` are gone: another one of that holder.
    pub(super) fn left_on_holder(&self, roll: &nv_store::Roll, preview: Option<&String>) -> Option<u32> {
        let preview = preview.filter(|_| self.imp().multi_frame.get())?;
        roll.frames.iter().rev().find(|f| f.preview.as_ref() == Some(preview) && f.raw.is_none()).map(|f| f.index)
    }

    /// Give every box of the holder that is still to be scanned the selected box's size.
    fn same_size_for_all(&self) {
        let imp = self.imp();
        let Some(size) = self.stored_rect().filter(|_| self.holder_view()) else { return };
        let (w, h) = (size[2] - size[0], size[3] - size[1]);
        let todo: Vec<u32> = self.film_boxes().iter().filter(|b| !b.scanned && !self.being_scanned(b.idx)).map(|b| b.idx).collect();
        if let Some(roll) = imp.roll.borrow_mut().as_mut() {
            for idx in &todo {
                let Some(f) = roll.frame_mut(*idx) else { continue };
                let (Some([pw, ph]), Some(crop)) = (f.preview_size, f.geometry.crop) else { continue };
                if let Some(r) = geom::crop_to_rect(crop, pw, ph) {
                    f.geometry.crop = Some(geom::rect_to_crop(resized(r, w, h), pw, ph));
                }
            }
        }
        self.set_frame_rect(self.stored_rect());
        self.refresh_region();
        self.rebuild_frame_list();
        self.spawn_thumbnails(todo);
        self.schedule_autosave();
    }

    /// Match the frames on the selected frame's strip, and only those: a holder can carry strips
    /// of different films.
    fn match_strip(&self) {
        if self.imp().busy.get() || self.imp().analysing.get() {
            self.show_toast(tr("A selected frame is in use. Wait for it to finish."));
            return;
        }
        let boxes = self.film_boxes();
        let Some(this) = boxes.iter().find(|b| Some(b.idx) == self.selected()) else {
            self.show_toast(tr("Select a frame with a box on the holder first."));
            return;
        };
        let strip: Vec<u32> = boxes.iter().filter(|b| same_strip(b.rect, this.rect)).map(|b| b.idx).collect();
        if strip.len() < 2 {
            self.show_toast(tr("This strip has one frame: there is nothing to match it with."));
            return;
        }
        // Selected, so that it shows which ones, and Undo and Reset work on the same ones.
        self.set_selection(strip, self.selected());
        self.sync_list_selection();
        self.analyse_roll();
    }

    // ── Holders ───────────────────────────────────────────────────────────────

    /// From a finished scan back to the holder it was on.
    pub(super) fn back_to_holder(&self) {
        let imp = self.imp();
        let Some(idx) = self.selected() else { return };
        let to_do = {
            let roll = imp.roll.borrow();
            let Some((roll, frame)) = roll.as_ref().and_then(|r| Some((r, r.frame(idx)?))) else { return };
            if frame.preview.is_none() {
                return;
            }
            roll.frames.iter().find(|f| f.preview == frame.preview && f.raw.is_none()).map(|f| f.index)
        };
        if to_do.is_none() {
            imp.preview_view.borrow_mut().insert(idx);
        }
        self.select_frame(to_do.unwrap_or(idx));
    }

    /// The frame a new preview is for. Boxes still to be scanned keep their places on it, so
    /// Preview again is a second look at the same holder; `None` adds a frame.
    pub(super) fn preview_target(&self, next_holder: bool) -> Option<u32> {
        let roll = self.imp().roll.borrow();
        let roll = roll.as_ref()?;
        let selected = self.selected().and_then(|i| roll.frame(i));
        if let Some(f) = selected.filter(|f| f.preview.is_none() && f.raw.is_none()) {
            return Some(f.index);
        }
        let holder = selected.filter(|f| f.raw.is_none()).map_or_else(|| self.loaded_holder(), |f| f.preview.clone());
        let to_do: Vec<&Frame> = roll.frames.iter().filter(|f| f.preview.is_some() && f.preview == holder && f.raw.is_none()).collect();
        if next_holder && to_do.iter().any(|f| f.geometry.crop.is_some()) {
            return None;
        }
        to_do.iter().find(|f| Some(f.index) == self.selected()).or(to_do.first()).map(|f| f.index)
    }

    /// A new preview for frame `idx` replaced `old`: the other boxes waiting there move along.
    /// Returns the old preview when nothing uses it any more.
    pub(super) fn move_boxes(&self, idx: u32, old: Option<String>) -> Option<String> {
        let imp = self.imp();
        if !imp.multi_frame.get() {
            return None;
        }
        let mut roll = imp.roll.borrow_mut();
        let roll = roll.as_mut()?;
        let new = roll.frame(idx)?.clone();
        imp.loaded_holder.replace(new.preview.clone());
        let old = old.filter(|o| new.preview.as_ref() != Some(o));
        for f in &mut roll.frames {
            let waiting = f.raw.is_none() && f.index != idx && (f.preview == new.preview || (old.is_some() && f.preview == old));
            if waiting {
                if f.preview_size != new.preview_size {
                    f.geometry.crop = None;
                }
                f.preview = new.preview.clone();
                f.preview_size = new.preview_size;
                f.preview_dpi = new.preview_dpi;
            }
        }
        old.filter(|o| !roll.frames.iter().any(|f| f.preview.as_ref() == Some(o)))
    }

    /// Preview the film put in next, in the same roll.
    pub(super) fn next_holder(&self) {
        let left = self.frames_to_scan().len();
        if left == 0 {
            self.preview_next_holder();
            return;
        }
        let dialog = adw::MessageDialog::builder()
            .transient_for(self)
            .modal(true)
            .heading(tr("Go On to the Next Holder?"))
            .body(tr_format!("Boxes on this holder still to be scanned: {left}. They stay in the roll.", left = left))
            .build();
        dialog.add_response("cancel", tr("Cancel"));
        dialog.add_response("next", tr("Preview Next Holder"));
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        let weak = self.downgrade();
        dialog.connect_response(Some("next"), move |_, _| {
            if let Some(win) = weak.upgrade() {
                win.preview_next_holder();
            }
        });
        dialog.present();
    }

    fn preview_next_holder(&self) {
        self.outside_guide();
        self.imp().next_holder.set(true);
        self.start_preview();
        self.imp().next_holder.set(false);
    }

    /// As a batch goes on, the holder's selection goes with it, until the person looks elsewhere.
    pub(super) fn follow_batch(&self, idx: u32) {
        let scanned = |i: u32| self.imp().roll.borrow().as_ref().and_then(|r| r.frame(i)).is_some_and(|f| f.raw.is_some());
        if self.holder_view() && !self.imp().drafting.get() && self.selected_indices().len() <= 1 && self.selected().is_some_and(scanned) {
            self.select_frame(idx);
        }
    }

    // ── Widgets ───────────────────────────────────────────────────────────────

    pub(super) fn build_holder_bar(&self) -> gtk::Box {
        let bar = gtk::Box::builder().spacing(8).margin_start(10).margin_end(10).margin_top(6).margin_bottom(6).visible(false).build();
        let back = gtk::Button::builder().label(tr("Back to Holder")).build();
        let message = gtk::Label::builder().xalign(0.0).hexpand(true).wrap(true).css_classes(["heading"]).build();
        let remove = gtk::Button::builder().label(tr("Remove Box")).tooltip_text(tr("Take the selected box off the holder")).build();
        bar.append(&back);
        bar.append(&message);
        bar.append(&remove);
        let weak = self.downgrade();
        back.connect_clicked(move |_| {
            if let Some(win) = weak.upgrade() {
                win.back_to_holder();
            }
        });
        let weak = self.downgrade();
        remove.connect_clicked(move |_| {
            if let Some(win) = weak.upgrade()
                && let Some(idx) = win.selected()
            {
                win.remove_box(idx);
            }
        });
        self.imp().holder_bar.replace(Some(HolderBar { bar: bar.clone(), back, message, remove }));
        bar
    }

    /// The selected box's size, for the inspector's Scan half.
    pub(super) fn build_box_row(&self) -> adw::ActionRow {
        let row = adw::ActionRow::builder().title(tr("Box Size")).visible(false).build();
        let same = gtk::Button::builder().label(tr("Use for All")).valign(gtk::Align::Center).tooltip_text(tr("Give every box still to be scanned this size")).build();
        row.add_suffix(&same);
        let weak = self.downgrade();
        same.connect_clicked(move |_| {
            if let Some(win) = weak.upgrade() {
                win.same_size_for_all();
            }
        });
        self.imp().box_row.replace(Some(row.clone()));
        row
    }

    pub(super) fn build_strip_row(&self) -> adw::ActionRow {
        let row = adw::ActionRow::builder().title(tr("Match This Strip")).subtitle(tr("The frames beside this one on the holder, and no others")).visible(false).build();
        let go = gtk::Button::builder().label(tr("Match")).valign(gtk::Align::Center).build();
        row.add_suffix(&go);
        let weak = self.downgrade();
        go.connect_clicked(move |_| {
            if let Some(win) = weak.upgrade() {
                win.match_strip();
            }
        });
        self.imp().strip_row.replace(Some(row.clone()));
        row
    }

    /// Another scanner: give the window the buttons for one frame at a time, or for a holder.
    pub(super) fn set_multi_frame(&self, multi: bool) {
        let imp = self.imp();
        imp.multi_frame.set(multi);
        if let Some(b) = imp.next_frame_btn.borrow().as_ref() {
            b.set_label(if multi { tr("Next Holder") } else { tr("Next Frame") });
            b.set_action_name(Some(if multi { "win.next-holder" } else { "win.advance-holder" }));
            b.set_tooltip_text(Some(if multi { tr("Preview more film for this roll") } else { tr("Move the holder to the next frame") }));
        }
        if let Some(b) = imp.add_frame_btn.borrow().as_ref() {
            b.set_label(if multi { tr("Add Box") } else { tr("Add Frame") });
        }
        if let Some(a) = imp.frame_overlay.borrow().as_ref() {
            a.set_tooltip_text(Some(if multi {
                tr("Drag around a negative to add a box; right-click a box to remove it")
            } else {
                tr("Drag to choose the area to scan; right-click to scan the whole window")
            }));
        }
        if !multi && let Some(b) = imp.scan_btn.borrow().as_ref() {
            b.set_label(tr("Scan"));
            b.set_action_name(Some("win.scan-selected"));
            b.set_tooltip_text(Some(tr("Scan the current frame (Ctrl+Return)")));
        }
        self.holder_changed();
    }

    /// Bring what is said about the holder up to date: the bar, the Scan button and the boxes.
    pub(super) fn holder_changed(&self) {
        let imp = self.imp();
        let (holder, multi) = (self.holder_view(), imp.multi_frame.get());
        let shown = self.selected().and_then(|i| imp.roll.borrow().as_ref()?.frame(i).map(|f| (f.raw.is_some(), f.preview.is_some(), f.preview.clone())));
        if let Some(b) = imp.holder_bar.borrow().as_ref() {
            let ready = holder && imp.preview_ready.get();
            let from_holder = !holder && self.has_image() && shown.as_ref().is_some_and(|(scanned, previewed, _)| *scanned && *previewed) && (multi || (!imp.manual_advance.get() && self.shares_preview()));
            b.bar.set_visible(ready || from_holder);
            b.back.set_visible(from_holder);
            b.remove.set_visible(ready);
            let boxes = if ready { self.film_boxes() } else { Vec::new() };
            let (done, all) = (boxes.iter().filter(|x| x.scanned).count(), boxes.len());
            b.remove.set_sensitive(boxes.iter().any(|x| Some(x.idx) == self.selected() && !x.scanned));
            b.message.set_label(&if !ready {
                self.selected().map(|idx| tr_format!("Frame {idx}", idx = idx)).unwrap_or_default()
            } else if all == 0 {
                tr("Drag a box around the first negative").to_owned()
            } else if done == all {
                tr("Every box is scanned. Click one to open it.").to_owned()
            } else {
                tr_format!("Boxes: {all}. Scanned: {done}.", all = all, done = done)
            });
        }
        if multi && let Some(b) = imp.scan_btn.borrow().as_ref() {
            let n = self.frames_to_scan().len();
            b.set_label(&if n > 1 { tr_format!("Scan {n} Frames", n = n) } else { tr("Scan").to_owned() });
            b.set_action_name(Some(if n > 0 { "win.scan-all" } else { "win.scan-selected" }));
            b.set_tooltip_text(Some(if n > 0 { tr("Scan every box that is not scanned yet (Ctrl+Shift+Return)") } else { tr("Scan the current frame (Ctrl+Return)") }));
        }
        if let Some(row) = imp.strip_row.borrow().as_ref() {
            row.set_visible(multi || holder || (!imp.manual_advance.get() && self.shares_preview()));
        }
        self.update_box_row();
        if let Some(a) = imp.frame_overlay.borrow().as_ref() {
            a.queue_draw();
        }
    }

    /// Follows the box as it is dragged.
    pub(super) fn update_box_row(&self) {
        let Some(row) = self.imp().box_row.borrow().clone() else { return };
        let size = self.holder_view().then(|| Some((self.frame_rect()?, self.holder_mm()?))).flatten();
        row.set_visible(size.is_some());
        if let Some((rect, mm)) = size {
            let r = self.holder_orientation().rect_from_source(rect);
            row.set_subtitle(&format!("{:.1} × {:.1} mm", (r[2] - r[0]) * mm[0], (r[3] - r[1]) * mm[1]));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_next_box_goes_along_the_strip_and_then_to_the_next_strip() {
        let gap = [0.02, 0.1];
        let first = [0.15, 0.1, 0.45, 0.4];
        let second = next_slot(&[first], first, gap).unwrap();
        assert!((second[0] - 0.47).abs() < 1e-9 && (second[2] - 0.77).abs() < 1e-9 && second[1] == 0.1);
        let third = next_slot(&[first, second], second, gap).unwrap();
        assert!((third[0] - 0.15).abs() < 1e-9 && (third[1] - 0.5).abs() < 1e-9);
        // From the first box again: the places that are taken are passed over.
        let again = next_slot(&[first, second], first, gap).unwrap();
        assert!(again.iter().zip(third).all(|(a, b)| (a - b).abs() < 1e-9));
        let low = [0.6, 0.7, 0.9, 1.0];
        assert_eq!(next_slot(&[low], low, gap), None);
        // The sixth picture of a real strip would end 33 pixels past the preview of 2790.
        let fifth = [1945.0 / 2790.0, 0.1, 2372.0 / 2790.0, 0.4];
        let sixth = next_slot(&[fifth], fifth, [24.0 / 2790.0, gap[1]]).unwrap();
        assert!((sixth[2] - 1.0).abs() < 1e-9 && sixth[1] == 0.1);
        // And after it comes the next strip, not the same place once more.
        assert_eq!(next_slot(&[fifth, sixth], sixth, gap).unwrap()[1], 0.5);
    }

    #[test]
    fn strips_are_told_apart_even_with_crooked_boxes() {
        let a = [0.1, 0.05, 0.2, 0.4];
        assert!(same_strip(a, [0.3, 0.1, 0.4, 0.45]));
        assert!(!same_strip(a, [0.1, 0.55, 0.2, 0.9]));
    }

    #[test]
    fn a_resized_box_stays_on_the_film() {
        assert_eq!(resized([0.0, 0.0, 0.1, 0.1], 0.5, 0.5), [0.0, 0.0, 0.5, 0.5]);
        let r = resized([0.4, 0.4, 0.6, 0.6], 0.1, 0.4);
        assert!((r[0] - 0.45).abs() < 1e-9 && (r[3] - 0.7).abs() < 1e-9);
    }
}
