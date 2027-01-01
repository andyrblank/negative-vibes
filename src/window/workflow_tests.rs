//! GTK integration test. The app here has no worker; synthetic SANE events
//! exercise the real UI, TIFF writers and asynchronous frame loader.
use super::*;
use std::time::{Duration, Instant};

#[track_caller]
pub(super) fn wait_for(ready: impl Fn() -> bool) {
    let start = Instant::now();
    while !ready() {
        assert!(start.elapsed() < Duration::from_secs(45), "UI did not settle");
        glib::MainContext::default().iteration(false);
        std::thread::sleep(Duration::from_millis(2));
    }
}

pub(super) fn snapshot(widget: &impl IsA<gtk::Window>, name: &str) {
    let Some(dir) = std::env::var_os("NV_UI_SNAPSHOTS") else { return };
    let widget = widget.upcast_ref::<gtk::Window>();
    let start = Instant::now();
    wait_for(|| start.elapsed() > Duration::from_millis(220));
    let image = gtk::WidgetPaintable::new(Some(widget));
    let shot = gtk::Snapshot::new();
    image.snapshot(&shot, f64::from(widget.width()), f64::from(widget.height()));
    if let Some(node) = shot.to_node() {
        let texture = widget.renderer().unwrap().render_texture(&node, None);
        texture.save_to_png(std::path::Path::new(&dir).join(format!("{name}.png"))).unwrap();
    }
}

pub(super) fn feed_image(win: &Window, value: u8) {
    win.handle_scan_event(ScanEvent::ScanStarted { width_px: 96, height_px: Some(64), bytes_per_line: 96 * 3, depth: 8, channels: 3 });
    win.handle_scan_event(ScanEvent::DataChunk { offset: 0, data: vec![value; 96 * 64 * 3] });
}

#[test]
#[ignore = "Needs a GTK display: run with xvfb-run and dbus-run-session"]
fn edit_selection_during_scan_and_switch_rolls() {
    // The test changes preferences: never the person's own.
    let config = std::env::temp_dir().join(format!("nv-config-{}", glib::uuid_string_random()));
    // SAFETY: the first thing this test does, and it is run on its own.
    unsafe { std::env::set_var("XDG_CONFIG_HOME", &config) };
    assert!(crate::prefs::path().starts_with(&config), "the settings folder was already in use");
    adw::init().unwrap();
    let app = gtk::Application::builder().application_id("io.github.cschalle.NegativeVibes.UITest").flags(gio::ApplicationFlags::NON_UNIQUE).build();
    app.register(None::<&gio::Cancellable>).unwrap();
    for name in ["preview", "scan", "cancel-scan"] {
        app.add_action(&gio::SimpleAction::new(name, None));
    }
    let win = Window::new(&app);
    let imp = win.imp();
    imp.scan_state.replace(imp::ScanUiState::Ready { device_name: "test:0".into() });
    imp.prefs.borrow_mut().completion_sound = false;
    imp.google_token_checked.set(true);
    let dir = std::env::temp_dir().join(format!("nv-window-{}", glib::uuid_string_random()));
    assert!(win.create_named_roll(&dir, "Estiu", false));
    let old = imp.roll_root.borrow().clone().unwrap();
    imp.roll.borrow_mut().as_mut().unwrap().settings.export.after_scan = false;
    win.present();
    // Let libadwaita apply its responsive breakpoints before the test
    // starts toggling sidebars or feeding synthetic acquisition events.
    let ticks = std::rc::Rc::new(std::cell::Cell::new(0));
    let count = ticks.clone();
    win.add_tick_callback(move |_, _| {
        count.set(count.get() + 1);
        if count.get() >= 2 { glib::ControlFlow::Break } else { glib::ControlFlow::Continue }
    });
    wait_for(|| ticks.get() >= 2);
    imp.scanner_name.replace("Plustek OpticFilm 8200i".into());
    snapshot(&win, "start");
    // No film was measured on this scanner, so a new roll is balanced by picture. The other is a choice.
    {
        use nv_process::Rendering;
        let row = imp.rendering_row.borrow().clone().unwrap();
        let now = || (win.effective_params(1).conversion.rendering, win.effective_params(1).conversion.cast_removal, win.effective_params(1).colour.acr);
        assert!(row.is_visible());
        assert_eq!((row.selected(), now()), (1, (Rendering::Classic, 1.0, 40.0)));
        row.set_selected(0);
        assert_eq!(now(), (Rendering::Print, 0.25, 0.0));
        row.set_selected(1);
        assert_eq!(now(), (Rendering::Classic, 1.0, 40.0));
        assert!(row.tooltip_text().is_some_and(|t| t.contains('\n')));
    }
    imp.image_type_row.borrow().as_ref().unwrap().set_selected(1);
    assert_eq!(win.effective_params(1).image_type, nv_process::params::ImageType::BwNegative);
    assert!(!imp.rendering_row.borrow().as_ref().unwrap().is_visible(), "only colour negatives are printed");
    for idx in 1..=3 {
        win.start_preview();
        assert_eq!(imp.scan_target.get(), Some(idx));
        feed_image(&win, 20 * idx as u8);
        if idx == 3 {
            win.select_frame(1);
            wait_for(|| win.has_image());
        }
        win.handle_scan_event(ScanEvent::ScanDone);
        wait_for(|| !imp.busy.get());
        if idx == 3 {
            assert_eq!(win.selected(), Some(1));
            win.select_frame(3);
            wait_for(|| win.has_image());
        }
        assert!(imp.preview_ready.get());
        win.start_final_scan();
        assert_eq!(imp.scan_target.get(), Some(idx));
        feed_image(&win, 30 * idx as u8);
        if idx == 3 {
            let list = imp.frame_list.borrow().clone().unwrap();
            assert!(list.is_sensitive());
            assert!(!list.activates_on_single_click());
            win.select_frame(1);
            wait_for(|| win.has_image());
            assert_eq!(win.selected_indices(), [1]);
            let mut first = imp.proc_params.borrow().clone().unwrap();
            first.conversion.exposure = 0.5;
            win.commit_params(first);
            win.handle_scan_event(ScanEvent::Progress(0.75));
            assert_eq!(win.effective_params(1).conversion.exposure, 0.5);
            assert_ne!(win.effective_params(3).conversion.exposure, 0.5);
            assert_eq!(imp.scan_target.get(), Some(3));
            list.select_row(Some(&list.row_at_index(1).unwrap()));
            assert_eq!(win.selected_indices(), [1, 2]);
            wait_for(|| win.has_image());
            assert!(!win.create_named_roll(&dir, "Busy", false));
            rotate_from_context_menu(&win);
            assert_eq!([win.orientation_of(1).rotation, win.orientation_of(2).rotation, win.orientation_of(3).rotation], [1, 1, 0]);
            let mut params = imp.proc_params.borrow().clone().unwrap();
            params.conversion.exposure = 1.25;
            win.commit_params(params);
            for i in [1, 2] {
                assert_eq!(win.effective_params(i).conversion.exposure, 1.25);
            }
            assert_ne!(win.effective_params(3).conversion.exposure, 1.25);
            win.do_undo();
            assert_eq!(win.effective_params(1).conversion.exposure, 0.5);
            assert_ne!(win.effective_params(2).conversion.exposure, 1.25);
            win.do_undo();
            assert_eq!(win.orientation_of(1).rotation, 0);
            win.do_redo();
            win.do_redo();
            assert_eq!(win.orientation_of(2).rotation, 1);
            assert_eq!(win.effective_params(1).conversion.exposure, 1.25);
            snapshot(&win, "scanning");
        }
        let first = imp.thumb_widgets.borrow()[&1].0.clone();
        win.handle_scan_event(ScanEvent::ScanDone);
        wait_for(|| !imp.busy.get());
        if idx == 3 {
            assert_eq!(imp.thumb_widgets.borrow()[&1].0, first);
            assert_eq!(imp.scan_target.get(), None);
        }
    }
    assert_eq!(win.selected_indices(), [1, 2]);
    assert_eq!(imp.frame_list.borrow().as_ref().unwrap().selected_rows().len(), 2);
    assert!(!imp.preview_ready.get());
    check_metadata(&win);
    check_mixed_locations(&win);
    imp.roll.borrow_mut().as_mut().unwrap().settings.export.folder = Some(dir.join("exports"));
    imp.prefs.borrow_mut().open_after_export = false;
    win.queue_export(&[1, 2]);
    assert!(win.create_named_roll(&dir, "Estiu", false));
    wait_for(|| imp.export_jobs.borrow().iter().all(|job| matches!(job.state, super::export::JobState::Done(_))));
    assert_eq!(RollStore::open(&old).unwrap().exports().len(), 2);
    assert!(RollStore::open(imp.roll_root.borrow().as_ref().unwrap()).unwrap().exports().is_empty());
    assert_ne!(imp.roll_root.borrow().as_ref(), Some(&old));
    assert!(!win.has_image());
    assert!(win.selected_indices().is_empty());
    assert!(imp.roll.borrow().as_ref().unwrap().frames.is_empty());
    let saved = RollStore::open(&old).unwrap();
    for f in &saved.roll.frames {
        let buf = nv_store::RawReader::read(&saved.raw_path(&f.raw.as_ref().unwrap().filename)).unwrap();
        assert_eq!(buf.as_bytes()[0], f.index as u8 * 30);
    }
    win.open_roll_at(&old);
    wait_for(|| win.has_image());
    assert_eq!(win.orientation_of(1).rotation, 1);
    assert_eq!(win.effective_params(2).conversion.exposure, 1.25);
    assert_eq!(win.orientation_of(3).rotation, 0);
    assert_eq!(win.frame_metadata(1, &win.export_settings()).1.scanner, "Plustek OpticFilm 8200i");
    gio::prelude::ActionGroupExt::activate_action(&win, "copy-look", None);
    win.select_frame(3);
    wait_for(|| win.has_image());
    gio::prelude::ActionGroupExt::activate_action(&win, "paste-look", None);
    assert_eq!(win.effective_params(3).conversion.exposure, 1.25);
    assert_eq!(win.orientation_of(3).rotation, 0);
    gio::prelude::ActionGroupExt::activate_action(&win, "lock-film-base", None);
    assert!(win.effective_params(2).conversion.film_base.is_some());
    check_immich_queue(&win);
    if let Some(split) = imp.inner_split.borrow().as_ref() {
        split.set_show_sidebar(true);
    }
    snapshot(&win, "editing");
    for name in ["immich", "new-roll", "rename-roll", "rename-frame", "selection-metadata", "metadata", "export", "preferences"] {
        gio::prelude::ActionGroupExt::activate_action(&win, name, None);
        let dialogs = gtk::Window::list_toplevels();
        for dialog in dialogs.iter().filter_map(|w| w.downcast_ref::<gtk::Window>()) {
            if dialog.transient_for().is_some() && dialog.is_visible() {
                snapshot(dialog, name);
                dialog.close();
            }
        }
    }
    check_matching_selected_frames(&win);
    check_shared_raw(&win);
    check_window_buttons(&win);
    check_scanner_search(&win);
    check_scanner_picker(&win);
    // Two actual Plustek negatives supplied with the project, in a fresh
    // named roll. This also covers importing into a just-created directory.
    assert!(win.create_named_roll(&dir, "Tulipes", false));
    let samples = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/fixtures/plustek8200i");
    win.import_raw_files(vec![samples.join("tulip-600.pnm"), samples.join("tulip-600-repeat.pnm")]);
    wait_for(|| !imp.busy.get() && win.has_image() && imp.thumbs.borrow().len() == 2);
    assert_eq!(win.roll_name(), "Tulipes");
    gio::prelude::ActionGroupExt::activate_action(&win, "select-all-frames", None);
    assert_eq!(win.selected_indices(), [1, 2]);
    assert!(win.frame_metadata(2, &win.export_settings()).0.scanner.is_empty());
    assert_eq!(win.effective_params(1).image_type, nv_process::params::ImageType::ColourNegative);
    wait_for(|| imp.histogram.borrow().is_some() && !win.rendering());
    assert!(imp.canvas_picture.borrow().as_ref().unwrap().paintable().is_some());
    assert!(imp.last_rgb.borrow().2.len() > 300_000);
    check_inspector_halves(&win);
    snapshot(&win, "tulipes");
    check_canvas_help(&win);
    check_dust_pair_export(&win);
    super::batch::check_advance_buttons(&win);
    check_infrared_guard(&win);
    check_holder(&win, &dir);
    win.close();
    std::fs::remove_dir_all(dir).unwrap();
}

fn check_dust_pair_export(win: &Window) {
    let imp = win.imp();
    let dir = imp.roll_root.borrow().clone().unwrap().join("retouch");
    imp.roll.borrow_mut().as_mut().unwrap().settings.export.folder = Some(dir.clone());
    let settings = win.export_settings();
    let switch = |dialog: &gtk::Window, name: &str| find(dialog, &|r: &adw::SwitchRow| r.title() == tr(name)).unwrap();
    let button = |dialog: &gtk::Window| find(dialog, &|b: &gtk::Button| b.label().as_deref() == Some(tr("Export"))).unwrap();
    // Only the first input has a matching infrared file. Never substitute
    // software silently for the second member of a mixed selection.
    let dialog = show_dialog(win, "export");
    switch(&dialog, "Photo and dust mask").set_active(true);
    assert!(!button(&dialog).is_sensitive());
    dialog.close();

    imp.roll.borrow_mut().as_mut().unwrap().frame_mut(2).unwrap().overrides.dust_method = Some(nv_process::DustMethod::Software);
    let dialog = show_dialog(win, "export");
    switch(&dialog, "Send to Google Photos").set_active(true);
    switch(&dialog, "Send this export to Immich").set_active(true);
    set_field(&dialog, "File Name", "photo-{frame}");
    switch(&dialog, "Photo and dust mask").set_active(true);
    assert!(button(&dialog).is_sensitive());
    snapshot(&dialog, "dust-pair");
    let first = imp.export_jobs.borrow().len();
    button(&dialog).emit_clicked();
    assert_eq!(win.export_settings(), settings);
    assert_eq!(imp.export_jobs.borrow().len(), first + 2);
    wait_for(|| !win.exports_active());
    for job in &imp.export_jobs.borrow()[first..] {
        assert!(job.spec.is_none() && job.immich.is_none() && !job.settings.google_photos);
        let super::export::JobState::Done(photo) = &job.state else { panic!("{:?}", job.state) };
        assert!(photo.starts_with(&dir) && photo.is_file());
        assert!(photo.with_file_name(format!("photo-{}-dust-mask.png", job.frame)).is_file());
    }
    imp.roll.borrow_mut().as_mut().unwrap().frame_mut(2).unwrap().overrides.dust_method = None;
}

/// The defect type belongs to software detection. Its row is hidden for
/// infrared, where "bright" would find no dust at all.
fn check_defect_type(win: &Window) {
    use nv_process::{DefectType, DustMethod};
    let imp = win.imp();
    let method = imp.dust_method_row.borrow().clone().unwrap();
    let defect = imp.dust_defect_row.borrow().clone().unwrap();
    let used = || {
        let shown = imp.proc_params.borrow().as_ref().unwrap().dust.clone();
        let saved = win.effective_params(1).dust;
        assert_eq!((shown.method, shown.defect), (saved.method, saved.defect), "the window and the export differ");
        (saved.method, saved.defect)
    };
    method.set_selected(1);
    defect.set_selected(1);
    assert_eq!(used(), (DustMethod::Software, DefectType::Bright));
    method.set_selected(0);
    assert_eq!(used(), (DustMethod::Infrared, DefectType::Dark));

    // A roll saved with the hidden setting still on "bright".
    imp.roll.borrow_mut().as_mut().unwrap().frame_mut(1).unwrap().overrides.dust_defect = Some(DefectType::Bright);
    win.load_params_for(Some(1));
    assert_eq!(used(), (DustMethod::Infrared, DefectType::Dark));
    method.set_selected(1);
    used();
    defect.set_selected(0);
    method.set_selected(0);
    assert_eq!(used(), (DustMethod::Infrared, DefectType::Dark));
}

/// A scanner and an imported four-channel file both offer IR. Film type
/// must still gate acquisition and detection independently of the editor.
fn check_infrared_guard(win: &Window) {
    use nv_process::{DustMethod, params::ImageType};
    let imp = win.imp();
    assert_eq!(win.ensure_roll_and_frame(false), Some(1));
    win.set_scope(history::Scope::Frame);
    let mut buf = nv_image::FrameBuf::new(96, Some(64), 8, 4);
    buf.append(&[150; 96 * 64 * 4]);
    win.load_frame_buf_for_test(buf);
    let film = imp.image_type_row.borrow().clone().unwrap();
    let ir = imp.ir_row.borrow().clone().unwrap();
    let method = imp.dust_method_row.borrow().clone().unwrap();
    let mode = imp.dust_mode_row.borrow().clone().unwrap();
    let note = imp.dust_note_row.borrow().clone().unwrap();
    let toast = || imp.notification.borrow().as_ref().unwrap().title().unwrap();
    ir.set_active(true);
    assert!(win.scan_with_ir() && ir.is_sensitive() && mode.is_sensitive());
    for (index, kind) in [(1, ImageType::BwNegative), (2, ImageType::Positive), (3, ImageType::Kodachrome)] {
        film.set_selected(index);
        assert_eq!(win.effective_params(1).image_type, kind);
        assert_eq!(toast(), scan_settings::infrared_warning());
        assert!(!win.scan_with_ir() && !ir.is_active() && !ir.is_sensitive());
        assert!(!method.is_sensitive() && !mode.is_sensitive());
        assert!(note.property::<bool>("visible"));
        assert_eq!(note.subtitle().as_deref(), Some(scan_settings::infrared_warning()));
        ir.set_active(true);
        assert!(!ir.is_active() && !win.scan_with_ir());
        win.start_final_scan_of(1, None);
        assert!(!win.scan_with_ir());
        assert_eq!(toast(), tr("Scanning without infrared. Only colour negatives support infrared."));
        win.handle_scan_event(ScanEvent::Cancelled);
    }
    film.set_selected(0);
    check_defect_type(win);
    film.set_selected(3);
    // Blocking IR does not edit the preference or silently run another filter.
    assert_eq!(win.effective_params(1).dust.method, DustMethod::Infrared);
    film.set_selected(0);
    assert!(ir.is_active() && win.scan_with_ir() && mode.is_sensitive());
    win.do_undo();
    assert!(!ir.is_active() && !mode.is_sensitive());
    note.activatable_widget().and_downcast::<gtk::Button>().unwrap().emit_clicked();
    assert_eq!(win.effective_params(1).dust.method, DustMethod::Software);
    assert!(mode.is_sensitive() && !method.is_sensitive());
    method.set_selected(0);
    assert_eq!(method.selected(), 1);
    assert_eq!(win.effective_params(1).dust.method, DustMethod::Software);

    // The preview being scanned may belong to a different film type.
    imp.roll.borrow_mut().as_mut().unwrap().add_frame();
    win.start_final_scan_of(2, None);
    assert!(win.scan_with_ir() && !ir.is_active());
    win.handle_scan_event(ScanEvent::Cancelled);
    film.set_selected(0);
    imp.roll.borrow_mut().as_mut().unwrap().frame_mut(2).unwrap().overrides.image_type = Some(ImageType::Positive);
    win.set_selection(vec![1, 2], Some(1));
    assert!(!ir.is_sensitive() && !method.is_sensitive());
    win.select_only(Some(1));
    assert!(ir.is_active() && method.is_sensitive());
    win.start_final_scan_of(2, None);
    assert!(!win.scan_with_ir() && ir.is_active());
    win.handle_scan_event(ScanEvent::Cancelled);

    // Choosing B&W before the next preview must apply to the empty frame,
    // even on a roll which already contains colour images.
    win.start_preview();
    feed_image(win, 120);
    win.handle_scan_event(ScanEvent::ScanDone);
    wait_for(|| !imp.busy.get());
    win.add_frame();
    let blank = win.selected().unwrap();
    film.set_selected(1);
    assert_eq!(win.effective_params(blank).image_type, ImageType::BwNegative);
    assert_eq!(win.effective_params(1).image_type, ImageType::ColourNegative);
    win.start_preview();
    assert_eq!(imp.scan_target.get(), Some(blank));
    assert!(!win.scan_with_ir() && !ir.is_sensitive());
    win.handle_scan_event(ScanEvent::Cancelled);

    // Several passes: the label tells which scan is running, the infrared too.
    win.start_final_scan_of(1, None);
    let label = || imp.progress_label.borrow().as_ref().unwrap().text();
    win.handle_scan_event(ScanEvent::PassStarted { index: 0, total: 2, exposure: 1.0, long: false });
    let first = label();
    win.handle_scan_event(ScanEvent::InfraredPassStarted);
    assert!(label().contains(tr("IR scan running")) && !first.contains(tr("IR scan running")));
    win.handle_scan_event(ScanEvent::PassStarted { index: 1, total: 2, exposure: 1.0, long: false });
    assert!(!label().contains(tr("IR scan running")));
    win.handle_scan_event(ScanEvent::Cancelled);

    // A frame without its final scan does not look as if infrared were missing.
    film.set_selected(0);
    let software = note.activatable_widget().unwrap();
    assert!(win.scan_with_ir() && note.property::<bool>("visible") && !software.property::<bool>("visible"));
    assert_eq!(note.subtitle().as_deref(), Some(tr("Previews have no infrared. The final scan will capture it.")));
    ir.set_active(false);
    assert!(!win.scan_with_ir() && software.property::<bool>("visible"));
    assert_eq!(note.subtitle().as_deref(), Some(tr("This scan has no infrared plane")));
    ir.set_active(true);
    assert!(win.scan_with_ir() && !software.property::<bool>("visible"));
}

#[path = "../../tests/support/immich.rs"]
mod mock_immich;

fn find<T: IsA<gtk::Widget>>(root: &impl IsA<gtk::Widget>, predicate: &impl Fn(&T) -> bool) -> Option<T> {
    let widget = root.upcast_ref::<gtk::Widget>();
    if let Some(result) = widget.clone().downcast::<T>().ok().filter(predicate) {
        return Some(result);
    }
    let mut child = widget.first_child();
    while let Some(w) = child {
        if let Some(result) = find(&w, predicate) {
            return Some(result);
        }
        child = w.next_sibling();
    }
    None
}

fn show_dialog(win: &Window, action: &str) -> gtk::Window {
    gio::prelude::ActionGroupExt::activate_action(win, action, None);
    gtk::Window::list_toplevels()
        .into_iter()
        .filter_map(|w| w.downcast::<gtk::Window>().ok())
        .find(|w| w.transient_for().as_ref() == Some(win.upcast_ref()) && w.is_visible())
        .unwrap()
}

fn set_field(dialog: &gtk::Window, name: &str, text: &str) {
    find(dialog, &|r: &adw::EntryRow| r.title() == tr(name)).unwrap_or_else(|| panic!("missing field {name}")).set_text(text);
}

fn apply(dialog: &gtk::Window) {
    find(dialog, &|b: &gtk::Button| b.label().as_deref() == Some(tr("Apply"))).unwrap().emit_clicked();
}

fn check_metadata(win: &Window) {
    let dialog = show_dialog(win, "metadata");
    set_field(&dialog, "Description", "El primer carrete");
    set_field(&dialog, "Date Taken", "1987/02/29");
    apply(&dialog);
    assert!(dialog.is_visible());
    set_field(&dialog, "Date Taken", "1987/06");
    set_field(&dialog, "Place or address", "Pont de Pedra");
    set_field(&dialog, "Latitude, longitude", "https://www.openstreetmap.org/?mlat=41.98&mlon=2.82#map=12/41.9/2.5");
    let share = find(&dialog, &|r: &adw::SwitchRow| r.title() == tr("Include location in exports")).unwrap();
    assert!(!share.is_active());
    share.set_active(true);
    apply(&dialog);
    assert!(!dialog.is_visible());
    let dialog = show_dialog(win, "selection-metadata");
    assert_eq!(find(&dialog, &|r: &adw::ComboRow| r.title() == tr("Apply to")).unwrap().selected(), 1);
    set_field(&dialog, "Date Taken", "1990");
    set_field(&dialog, "Description", "La selecció");
    set_field(&dialog, "Latitude, longitude", "40,5; -2,25");
    set_field(&dialog, "Place or address", "Local");
    find(&dialog, &|r: &adw::SwitchRow| r.title() == tr("Include location in exports")).unwrap().set_active(false);
    apply(&dialog);
    assert!(!dialog.is_visible());
    let settings = win.export_settings();
    for i in [1, 2] {
        let (m, info) = win.frame_metadata(i, &settings);
        assert!(m.gps.is_empty() && m.place.is_empty());
        assert_eq!(m.caption, "La selecció");
        assert_eq!(m.date_taken, "1990");
        assert_eq!(info.scanner, "Plustek OpticFilm 8200i");
    }
    assert!(win.upload_description(1, &settings).contains("La selecció"));
    let disabled = nv_export::ExportSettings { embed_metadata: false, ..settings.clone() };
    assert!(win.upload_description(1, &disabled).is_empty());
    let general = win.frame_metadata(3, &settings).0;
    assert_eq!(general.place, "Pont de Pedra");
    assert_eq!(general.coordinates(), Some([41.98, 2.82]));
    assert_eq!(general.date_taken, "1987-06");
    assert_eq!(general.caption, "El primer carrete");
    let roll = win.imp().roll_root.borrow().clone().unwrap();
    let saved = RollStore::open(&roll).unwrap();
    assert_eq!(saved.roll.frame(2).unwrap().metadata.gps.as_deref(), Some("40.5, -2.25"));
}

fn check_mixed_locations(win: &Window) {
    // The first location is private. The third follows a public roll default.
    let saved = win.imp().roll.borrow().as_ref().unwrap().frames.clone();
    let focus = win.selected();
    win.set_selection(vec![1, 3], Some(1));
    win.sync_list_selection();
    let change = |mode: u32| {
        let d = show_dialog(win, "selection-metadata");
        let choices = find(&d, &|r: &adw::ComboRow| r.title() == tr("Location in exports")).unwrap();
        assert!(choices.is_visible());
        assert_eq!(choices.selected(), 0);
        choices.set_selected(mode);
        set_field(&d, "Photographer", "Test");
        apply(&d);
    };
    let exported = |i| win.frame_metadata(i, &win.export_settings()).0;
    change(0);
    assert!(exported(1).gps.is_empty());
    assert_eq!(exported(3).coordinates(), Some([41.98, 2.82]));
    change(1);
    assert!(exported(1).gps.is_empty() && exported(3).gps.is_empty());
    change(2);
    assert_eq!(exported(1).coordinates(), Some([40.5, -2.25]));
    assert_eq!(exported(3).coordinates(), Some([41.98, 2.82]));
    let d = show_dialog(win, "selection-metadata");
    find(&d, &|r: &adw::ActionRow| r.title() == tr("Clear location")).unwrap().emit_by_name::<()>("activated", &[]);
    apply(&d);
    for idx in [1, 3] {
        assert!(exported(idx).gps.is_empty());
        assert_eq!(exported(idx).creator, "Test");
        assert_eq!(win.imp().roll.borrow().as_ref().unwrap().frame(idx).unwrap().metadata.gps.as_deref(), Some(""));
    }
    assert_eq!(exported(1).date_taken, "1990");
    assert_eq!(exported(3).date_taken, "1987-06");
    win.imp().roll.borrow_mut().as_mut().unwrap().frames = saved;
    win.set_selection(vec![1, 2], focus);
    win.sync_list_selection();
    win.save_roll().unwrap();
}

fn check_immich_queue(win: &Window) {
    use crate::immich::State;
    use mock_immich::{ALBUM, ASSET, ME, server};
    let (url, requests) = server(vec![(200, r#"{"major":3}"#), (200, ME), (201, ASSET), (200, r#"[{"success":true,"id":"photo-1"}]"#), (503, "{}"), (200, "{}")]);
    let client = nv_immich::Client::connect(&url, nv_immich::SignIn::ApiKey("only-a-test-key".into())).unwrap();
    let imp = win.imp();
    imp.immich_client.replace(Some(client));
    imp.immich_album.replace(Some(serde_json::from_str(ALBUM).unwrap()));
    let destination = win.immich_destination(true, false).unwrap();
    win.queue_destinations(&[3], Some(destination), true);
    assert!(win.exports_active());
    let state = || imp.export_jobs.borrow().last().unwrap().immich.as_ref().unwrap().state.clone();
    wait_for(|| matches!(state(), State::Failed(_)));
    assert!(matches!(state(), State::Failed(nv_immich::Error::Http(503))));
    let list = imp.queue_list.borrow().clone().unwrap();
    find(&list, &|b: &gtk::Button| b.tooltip_text().as_deref() == Some(tr("Retry Immich upload"))).unwrap().emit_clicked();
    wait_for(|| !win.exports_active());
    assert!(matches!(state(), State::Done { duplicate: false }));
    let requests = requests.join().unwrap();
    assert!(requests[2].contains("El primer carrete") && requests[2].contains("1987-06"));
    assert!(requests[2].contains("Plustek OpticFilm 8200i"));
    assert!(!requests[2].contains("Pont de Pedra") && !requests[2].contains("GPSLatitude"));
    assert!(requests[3].starts_with("PUT /photos/api/albums/album-1/assets "));
    for request in &requests[4..] {
        assert!(request.starts_with("PUT /photos/api/assets/photo-1 "));
        assert!(!request.contains("latitude") && !request.contains("dateTimeOriginal"));
    }
    assert_eq!(win.frame_metadata(3, &win.export_settings()).0.coordinates(), Some([41.98, 2.82]));
    imp.immich_client.take();
    imp.immich_album.take();
}

/// Strips from different rolls can share a holder: matching some frames leaves the rest alone.
fn check_matching_selected_frames(win: &Window) {
    let base = |idx: u32| win.effective_params(idx).conversion.film_base;
    let all = win.all_frame_indices();
    assert_eq!(all.len(), 3);
    let (selection, focus) = (win.selected_indices(), win.selected());
    let before = [base(1), base(2), base(3)];
    let matched = nv_process::Settings { film_base: Some([0.4, 0.3, 0.2]), ..Default::default() };

    win.set_selection(vec![1, 2], Some(1));
    let targets = win.analysis_targets();
    assert_eq!(targets, Some(vec![1, 2]));
    win.set_analysis(targets.as_deref(), Some(matched));
    assert_eq!([base(1), base(2), base(3)], [Some([0.4, 0.3, 0.2]), Some([0.4, 0.3, 0.2]), before[2]]);
    win.reset_analysis();
    assert_eq!([base(1), base(2), base(3)], before);

    // One frame, or all of them, is the whole roll.
    win.set_selection(vec![1], Some(1));
    assert_eq!(win.analysis_targets(), None);
    win.set_selection(all, Some(1));
    assert_eq!(win.analysis_targets(), None);
    win.set_selection(selection, focus);
}

/// A finished scan brings up Edit; what needs a new scan is on the other half.
fn check_inspector_halves(win: &Window) {
    let imp = win.imp();
    let (scan, edit) = imp.mode_buttons.borrow().clone().unwrap();
    let split = imp.inner_split.borrow().clone().unwrap();
    split.set_show_sidebar(true);
    let resolution = imp.scan_res_row.borrow().clone().unwrap();
    let exposure = imp.exposure_row.borrow().clone().unwrap();
    assert!(edit.is_active() && !scan.is_active(), "both frames are scans");
    wait_for(|| exposure.is_mapped() && !resolution.is_mapped());
    let film = imp.film_type_btn.borrow().clone().unwrap();
    assert!(!film.is_visible(), "the Edit half has its own");
    scan.set_active(true);
    wait_for(|| resolution.is_mapped() && !exposure.is_mapped());
    assert!(film.is_visible(), "infrared depends on it");
    snapshot(win, "inspector-scan");
    // The next scan leaves the choice alone; a frame still to be scanned, and then a scan, do not.
    win.inspector_follows(true);
    assert!(scan.is_active());
    win.inspector_follows(false);
    win.inspector_follows(true);
    assert!(edit.is_active());
}

/// Two strips of film between the lamp's bare light: 68.6 by 236.2 mm at 300 dpi.
fn feed_holder(win: &Window) {
    let (w, h) = (810usize, 2790usize);
    let mut px = vec![250u8; w * h * 3];
    for (y, row) in px.chunks_mut(w * 3).enumerate() {
        for (x, p) in row.chunks_mut(3).enumerate() {
            let on_film = (20..790).contains(&x) && !(385..425).contains(&x);
            if on_film {
                let across = if x < 400 { x - 20 } else { x - 425 };
                let picture = (40..320).contains(&across) && y > 60 && (y - 60) % 449 < 425;
                let shade = (y / 7 + x / 5) % 60;
                p.copy_from_slice(&if picture { [150 - shade as u8, 80 - shade as u8 / 2, 45 - shade as u8 / 3] } else { [170, 95, 55] });
            }
        }
    }
    win.handle_scan_event(ScanEvent::ScanStarted { width_px: w as u32, height_px: Some(h as u32), bytes_per_line: w * 3, depth: 8, channels: 3 });
    win.handle_scan_event(ScanEvent::DataChunk { offset: 0, data: px });
}

/// A flatbed: one preview, a box around each negative, one button that scans them all.
fn check_holder(win: &Window, dir: &std::path::Path) {
    use nv_device::{DeviceCapabilities, HolderKind, IrStyle};
    let imp = win.imp();
    let idle = || wait_for(|| !imp.busy.get() && !imp.analysing.get());
    let action = |name: &str| gio::prelude::ActionGroupExt::activate_action(win, name, None);
    let label = || imp.scan_btn.borrow().as_ref().unwrap().label().unwrap().to_string();
    let crop = |i: u32| imp.roll.borrow().as_ref().unwrap().frame(i).unwrap().geometry.crop;
    let preview = |i: u32| imp.roll.borrow().as_ref().unwrap().frame(i).unwrap().preview.clone().unwrap();
    win.use_scanner(&DeviceCapabilities {
        device_name: "epson_v500:libusb:001:003".into(),
        vendor: "Epson".into(),
        model: "Perfection V500 Photo".into(),
        has_film_source: true,
        film_source_value: Some("Transparency Unit".into()),
        ir_source_value: None,
        ir: IrStyle::SecondImage,
        ir_registered: false,
        depths: vec![8, 16],
        resolutions: vec![300, 3200],
        scan_area_mm: Some([0., 0., 68.6, 236.2]),
        film_window_mm: None,
        has_preview_option: true,
        exposure_option: None,
        holder: HolderKind::MultiFrame,
        streaming_progress: false,
        recommended_dpi: None,
        neutralise: vec![],
        buttons: vec![],
    });
    assert!(win.create_named_roll(dir, "Holder", false));
    // Films were measured on this scanner: they are offered, and a new roll uses them.
    let films = || -> Vec<String> {
        let model = imp.profile_row.borrow().as_ref().unwrap().model().unwrap();
        (0..gio::prelude::ListModelExt::n_items(&model)).map(|i| gio::prelude::ListModelExt::item(&model, i).unwrap().downcast::<gtk::StringObject>().unwrap().string().to_string()).collect()
    };
    assert!(films().ends_with(&["Kodak T-MAX 400".into(), "Kodak Gold 200".into(), "Kodak GC 400 (UltraMax 400)".into()]), "{:?}", films());
    assert_eq!(imp.rendering_row.borrow().as_ref().unwrap().selected(), 0);
    assert_eq!(win.effective_params(1).conversion.rendering, nv_process::Rendering::Print);
    // A roll that uses another film keeps it, and the list shows it.
    {
        let was = imp.proc_params.borrow().clone().unwrap();
        let mut p = was.clone();
        p.profile = nv_film::find_profile("kodak-portra-400").unwrap();
        win.sync_widgets(&p);
        let row = imp.profile_row.borrow().clone().unwrap();
        assert_eq!(films()[row.selected() as usize], "Kodak Portra 400");
        win.sync_widgets(&was);
        assert_eq!(row.selected(), 0);
    }
    assert!(!imp.detect_btn.borrow().as_ref().unwrap().is_visible());
    let next = imp.next_frame_btn.borrow().clone().unwrap();
    assert!(next.is_visible() && next.action_name().as_deref() == Some("win.next-holder"));

    win.start_preview();
    feed_holder(win);
    assert_eq!(win.orientation().rotation, 3, "lies down while it comes in");
    win.handle_scan_event(ScanEvent::ScanDone);
    idle();
    wait_for(|| win.has_image());
    assert!(win.holder_view() && win.orientation().rotation == 3);
    // Nothing to scan before there is a box, not even the whole bed.
    assert!(!imp.scan_btn.borrow().as_ref().unwrap().is_sensitive());
    action("scan-selected");
    assert!(!imp.busy.get());

    // Draw the first box, in the coordinates of the holder as shown.
    let content = (0.0, 0.0, 1000.0, 290.0);
    let draw = |r: [f64; 4]| {
        assert!(matches!(win.holder_press(r[0] * 1000.0, r[1] * 290.0, content), super::holder::Press::Draw));
        win.set_frame_rect(Some(win.orientation().rect_to_source(r)));
        win.holder_release(None, true);
    };
    draw([0.022, 0.06, 0.174, 0.41]);
    assert_eq!((win.selected_indices(), win.all_frame_indices()), (vec![1], vec![1]));
    assert_eq!(win.orientation_of(1).rotation, 3, "the picture starts as the holder is shown");
    assert_eq!(label(), "Scan");
    // A click on bare film draws nothing.
    win.holder_press(900.0, 280.0, content);
    win.holder_release(None, false);
    assert_eq!(win.all_frame_indices(), [1]);

    // The next five of the strip, of the same size, and one on the other strip.
    for _ in 0..5 {
        win.add_box();
    }
    assert_eq!(win.all_frame_indices(), [1, 2, 3, 4, 5, 6]);
    let [_, y1, w1, h1] = crop(1).unwrap();
    let [x2, y2, w2, h2] = crop(2).unwrap();
    assert!(w1.abs_diff(w2) <= 1 && h1.abs_diff(h2) <= 1 && y2 > y1 + h1 && x2 == crop(1).unwrap()[0]);
    win.add_box();
    assert!(crop(7).unwrap()[0] < x2 && crop(7).unwrap()[1].abs_diff(y1) <= 1, "the second strip");
    assert!((1..=7).all(|i| preview(i) == preview(1)));
    assert_eq!((label(), win.frames_to_scan().len()), ("Scan 7 Frames".into(), 7));
    let header = find(win.upcast_ref::<gtk::Widget>(), &|_: &adw::HeaderBar| true).unwrap();
    let scale = gtk::Settings::default().map(|s| f64::from(s.gtk_xft_dpi()) / 1024.0 / 96.0).filter(|s| *s > 0.0).unwrap_or(1.0);
    let least = f64::from(header.measure(gtk::Orientation::Horizontal, -1).0);
    assert!(least <= 1000.0 * scale, "{least} at text scale {scale}");

    // Turning a picture leaves the holder as it is.
    action("rotate-right");
    assert_eq!((win.orientation_of(7).rotation, win.orientation().rotation), (0, 3));
    // Move a box with the pointer, through the canvas's own gesture.
    let area = imp.frame_overlay.borrow().clone().unwrap();
    let drag = area.observe_controllers().iter::<glib::Object>().filter_map(Result::ok).find_map(|o| o.downcast::<gtk::GestureDrag>().ok()).unwrap();
    let (iw, ih) = win.canvas_image_size().unwrap();
    let (cx, cy, cw, ch) = crate::canvas_geom::content_rect(area.width() as f64, area.height() as f64, iw, ih);
    let before = crop(2).unwrap();
    let r = win.orientation().rect_from_source(crate::canvas_geom::crop_to_rect(before, 810, 2790).unwrap());
    let (x, y) = (cx + (r[0] + r[2]) / 2.0 * cw, cy + (r[1] + r[3]) / 2.0 * ch);
    drag.emit_by_name::<()>("drag-begin", &[&x, &y]);
    assert_eq!(win.selected(), Some(2));
    drag.emit_by_name::<()>("drag-update", &[&0.0f64, &10.0f64]);
    drag.emit_by_name::<()>("drag-end", &[&0.0f64, &10.0f64]);
    assert!(crop(2).unwrap()[0] < before[0] && crop(2).unwrap()[1].abs_diff(before[1]) <= 1);
    assert_eq!(win.all_frame_indices().len(), 7);
    wait_for(|| !win.rendering());
    snapshot(win, "holder");
    let size = imp.scan_size_row.borrow().as_ref().unwrap().subtitle().unwrap();
    assert!(size.starts_with("30") && size.contains(" × 45"), "{size}");

    // Matching takes the strip, not the other film.
    win.select_frame(2);
    find(&imp.strip_row.borrow().clone().unwrap(), &|_: &gtk::Button| true).unwrap().emit_clicked();
    idle();
    assert_eq!(win.selected_indices(), [1, 2, 3, 4, 5, 6]);
    let base = |i: u32| imp.roll.borrow().as_ref().unwrap().frame(i).unwrap().overrides.film_base;
    assert!(base(1).is_some() && base(1) == base(6) && base(7).is_none());

    // Take one away again, then preview the same holder once more: the boxes stay.
    win.remove_box(6);
    assert_eq!(win.all_frame_indices(), [1, 2, 3, 4, 5, 7]);
    for i in [3, 4, 5] {
        win.remove_box(i);
    }
    let (first, kept) = (preview(1), crop(7));
    let file = win.raw_file(&first).unwrap();
    win.start_preview();
    feed_holder(win);
    win.handle_scan_event(ScanEvent::ScanDone);
    idle();
    assert_eq!(win.all_frame_indices(), [1, 2, 7]);
    assert!(preview(1) != first && preview(1) == preview(7) && crop(7) == kept && !file.exists());

    // Scan them all; the holder stays on screen and the selection goes along.
    win.select_frame(1);
    imp.scan_btn.borrow().as_ref().unwrap().emit_by_name::<()>("clicked", &[]);
    if !imp.busy.get() {
        action("scan-all");
    }
    for (n, i) in [1, 2, 7].into_iter().enumerate() {
        assert_eq!((imp.scan_target.get(), win.selected()), (Some(i), Some(i)));
        assert!(win.holder_view());
        feed_image(win, 40 + i as u8);
        if n == 1 {
            wait_for(|| !win.rendering());
            snapshot(win, "holder-scanning");
        }
        win.handle_scan_event(ScanEvent::ScanDone);
        wait_for(|| imp.scan_target.get() != Some(i));
    }
    idle();
    // The last one opens, and the way back shows the holder with all of them done.
    wait_for(|| win.has_image() && !imp.preview_ready.get());
    assert!(!win.holder_view() && win.frames_to_scan().is_empty());
    win.back_to_holder();
    wait_for(|| win.holder_view() && win.has_image());
    wait_for(|| !win.rendering());
    snapshot(win, "holder-done");
    // A click on a scanned box opens that scan.
    let r = win.orientation().rect_from_source(crate::canvas_geom::crop_to_rect(crop(1).unwrap(), 810, 2790).unwrap());
    win.holder_press((r[0] + 0.03) * 1000.0, (r[1] + 0.1) * 290.0, content);
    win.holder_release(None, false);
    wait_for(|| win.selected() == Some(1) && !imp.preview_ready.get() && win.has_image());

    // The Plustek's blur is not undone on this scanner, at a resolution where it would be on its own.
    let undoes_blur = |scanner: &str| {
        let scan = |name: &str, dpi: u32| {
            let mut roll = imp.roll.borrow_mut();
            let s = &mut roll.as_mut().unwrap().frames.iter_mut().find(|f| f.index == 1).unwrap().raw.as_mut().unwrap().scan;
            (std::mem::replace(&mut s.scanner, name.into()), std::mem::replace(&mut s.resolution_dpi, dpi))
        };
        let (name, dpi) = scan(scanner, 3200);
        win.load_params_for(Some(1));
        let params = imp.proc_params.borrow().clone().unwrap();
        let offered = imp.deconv_rows.borrow().as_ref().unwrap().2.get_sensitive();
        scan(&name, dpi);
        win.load_params_for(Some(1));
        assert_eq!(offered, nv_process::deconv::kernels(&params.deconv, 1).is_some());
        assert_eq!((params.detail.scan_dpi, win.effective_params(1).detail.scan_dpi), (Some(3200), Some(dpi).filter(|d| *d > 0)), "screen and export sharpen alike");
        (name, offered)
    };
    assert_eq!(undoes_blur("Epson Perfection V500 Photo"), ("Epson Perfection V500 Photo".into(), false));
    assert!(undoes_blur("Plustek OpticFilm 8200i").1);
    idle();

    // The next holder goes on in the same roll, and what is left on it is never scanned as this one.
    win.next_holder();
    assert_eq!(imp.scan_target.get(), Some(8));
    feed_holder(win);
    win.handle_scan_event(ScanEvent::ScanDone);
    idle();
    draw([0.022, 0.06, 0.174, 0.41]);
    assert_eq!((win.all_frame_indices(), win.frames_to_scan()), (vec![1, 2, 7, 8], vec![8]));
    let dialog = show_dialog(win, "next-holder").downcast::<adw::MessageDialog>().unwrap();
    dialog.response("next");
    assert_eq!(imp.scan_target.get(), Some(9));
    feed_holder(win);
    win.handle_scan_event(ScanEvent::ScanDone);
    idle();
    win.select_frame(8);
    wait_for(|| win.has_image());
    assert!(win.frames_to_scan().is_empty());
    action("scan-selected");
    assert!(!imp.busy.get(), "its film is no longer in the scanner");
}

/// The side panels must not take the window's own buttons away.
fn check_window_buttons(win: &Window) {
    let split = win.imp().inner_split.borrow().clone().unwrap();
    let was_visible = split.shows_sidebar();
    for show in [true, false] {
        split.set_show_sidebar(show);
        let header = find(win.upcast_ref::<gtk::Widget>(), &|_: &adw::HeaderBar| true).unwrap();
        assert!(header.shows_end_title_buttons() && !header.is_ancestor(&split));
        wait_for(|| find(&header, &|w: &gtk::WindowControls| w.side() == gtk::PackType::End && w.is_mapped()).is_some());
    }
    // Everything in the header fits the narrowest window that shows all of it.
    let header = find(win.upcast_ref::<gtk::Widget>(), &|_: &adw::HeaderBar| true).unwrap();
    let scale = gtk::Settings::default().map(|s| f64::from(s.gtk_xft_dpi()) / 1024.0 / 96.0).filter(|s| *s > 0.0).unwrap_or(1.0);
    let least = f64::from(header.measure(gtk::Orientation::Horizontal, -1).0);
    eprintln!("header: at least {least} px at text scale {scale:.2}");
    assert!(least <= 1000.0 * scale);
    split.set_show_sidebar(true);
    snapshot(win, "inspector-open");
    split.set_show_sidebar(was_visible);
}

fn rotate_from_context_menu(win: &Window) {
    let imp = win.imp();
    let split = imp.outer_split.borrow().clone().unwrap();
    let was_visible = split.shows_sidebar();
    split.set_show_sidebar(true);
    let list = imp.frame_list.borrow().clone().unwrap();
    let row = list.row_at_index(0).unwrap();
    // A mapped row can still have a stale allocation after the sidebar opens.
    // Wait until GTK hit-tests the actual point used by the secondary click.
    let center = || row.allocation().y() + row.height() / 2;
    wait_for(|| row.is_mapped() && row.height() > 0 && list.row_at_y(center()).as_ref() == Some(&row));
    let click = list
        .observe_controllers()
        .iter::<glib::Object>()
        .filter_map(Result::ok)
        .filter_map(|obj| obj.downcast::<gtk::GestureClick>().ok())
        .find(|c| c.button() == gtk::gdk::BUTTON_SECONDARY)
        .unwrap();
    let y = f64::from(center());
    click.emit_by_name::<()>("pressed", &[&1i32, &12.0f64, &y]);
    let popup = find(&split.sidebar().unwrap(), &|w: &gtk::PopoverMenu| w.is_visible()).unwrap();
    assert_eq!(win.selected_indices(), [1, 2]);
    assert!(popup.menu_model().is_some_and(|m| m.n_items() >= 3));
    // GTK closes the popover before asking its ancestor for the action.
    popup.popdown();
    popup.activate_action("win.rotate-right", None).unwrap();
    wait_for(|| popup.parent().is_none());
    split.set_show_sidebar(was_visible);
}

fn check_shared_raw(win: &Window) {
    win.select_frame(1);
    wait_for(|| win.has_image());
    let original = win.frame_source(1).unwrap().path;
    gio::prelude::ActionGroupExt::activate_action(win, "duplicate-frame", None);
    let copy = win.selected().unwrap();
    assert_ne!(copy, 1);
    assert_eq!(win.frame_source(copy).unwrap().path, original);
    let dialog = show_dialog(win, "delete-frame").downcast::<adw::MessageDialog>().unwrap();
    dialog.response("delete");
    assert!(win.frame_source(copy).is_none());
    assert!(original.is_file());
    assert_eq!(win.frame_source(1).unwrap().path, original);
}

/// While a scanner is looked for or getting ready there is nothing to choose.
fn check_scanner_search(win: &Window) {
    let page = || win.imp().no_scanner_page.borrow().clone().unwrap();
    let shown = |title: &str, choose: bool, again: bool| {
        let (p, try_again, choose_btn) = page();
        assert_eq!(p.title(), tr(title));
        assert_eq!((choose_btn.get_visible(), try_again.get_visible()), (choose, again), "{title}");
        assert_eq!(win.imp().scanner_spinner.borrow().as_ref().unwrap().is_spinning(), !choose);
    };
    win.handle_scan_event(ScanEvent::Probing);
    shown("Looking for Scanners…", false, false);
    win.handle_scan_event(ScanEvent::OpeningScanner("Epson Perfection V500 Photo".into()));
    shown("Getting the Scanner Ready", false, false);
    assert!(page().0.description().unwrap().contains("Epson Perfection V500 Photo"));
    win.handle_scan_event(ScanEvent::Unreachable(vec!["Epson Perfection V500 Photo".into()]));
    win.handle_scan_event(ScanEvent::DeviceList(vec![]));
    shown("Scanner Not Responding", true, true);
    win.handle_scan_event(ScanEvent::Probing);
    win.handle_scan_event(ScanEvent::DeviceList(vec![]));
    shown("Choose a Scanner", true, false);
    win.handle_scan_event(ScanEvent::Probing);
    win.handle_scan_event(ScanEvent::Error("sane_get_devices: test".into()));
    shown("Choose a Scanner", true, false);
}

/// The pointer says what it does here, the pipettes measure in the background,
/// and only a slow job asks to wait.
fn check_canvas_help(win: &Window) {
    use imp::CanvasTool;
    let imp = win.imp();
    wait_for(|| win.has_image() && !win.rendering() && imp.proxy.borrow().is_some());
    let ready = imp.preview_ready.replace(false);
    assert_eq!(win.canvas_tip(), None, "a finished scan has no area to choose");
    win.set_canvas_tool(CanvasTool::White);
    assert_eq!(win.canvas_tip(), Some(tool_tip(CanvasTool::White)));

    let before = imp.proc_params.borrow().clone().unwrap();
    let converted = imp.render_cache.conversions();
    win.pick_pixel(CanvasTool::White, 0.5, 0.5);
    assert_eq!(imp.canvas_tool.get(), CanvasTool::Frame);
    assert_eq!(imp.proc_params.borrow().as_ref(), Some(&before), "the window waited for the measurement");
    wait_for(|| imp.proc_params.borrow().as_ref().unwrap().tone != before.tone);
    wait_for(|| !win.rendering());
    assert_eq!(imp.render_cache.conversions(), converted, "the picture was converted again to read one place");
    win.commit_params(before);
    imp.preview_ready.set(true);
    assert!(win.canvas_tip().is_some());
    imp.preview_ready.set(ready);

    wait_for(|| !win.rendering());
    // Three quick clicks on "+" are one conversion, and do not repair the dust again.
    let (converted, repairs) = (imp.render_cache.conversions(), imp.render_cache.repairs());
    let before = imp.proc_params.borrow().clone().unwrap();
    for step in 1..=3 {
        let mut params = before.clone();
        params.conversion.exposure += 0.1 * step as f32;
        win.commit_params(params);
    }
    assert!(!imp.render_busy.get(), "it did not wait for the next click");
    wait_for(|| !win.rendering());
    assert_eq!((imp.render_cache.conversions(), imp.render_cache.repairs()), (converted + 1, repairs));
    win.commit_params(before);
    wait_for(|| !win.rendering());

    check_sharpening_is_seen(win);

    let waiting = || imp.wait_box.borrow().as_ref().unwrap().get_visible();
    drop(win.slow_job());
    let job = win.slow_job();
    assert!(!waiting());
    wait_for(waiting);
    snapshot(win, "please-wait");
    drop(job);
    wait_for(|| !waiting() && imp.slow_jobs.get() == 0);
    // Done just after the message came up: it does not vanish again in a flash.
    let job = win.slow_job();
    wait_for(waiting);
    let up = Instant::now();
    drop(job);
    assert!(waiting());
    wait_for(|| !waiting());
    assert!(up.elapsed() >= Duration::from_millis(500), "the message flashed: {:?}", up.elapsed());
}

/// On a scan bigger than the editing copy, sharpening shows as soon as the
/// view is zoomed in, without touching a button, and says so when it is not.
fn check_sharpening_is_seen(win: &Window) {
    let imp = win.imp();
    let (proxy, before) = (imp.proxy.borrow().clone(), imp.proc_params.borrow().clone().unwrap());
    let small = nv_process::Proxy::from_raw(&nv_store::RawReader::read(imp.displayed_file.borrow().as_ref().expect("a scan")).unwrap(), 60_000);
    assert!(small.factor > 1);
    let factor = small.factor as f64;
    // Cut to the picture, as the canvas is.
    let small = match imp.aperture.get() {
        Some([x0, y0, x1, y1]) => small.cropped(x0 as usize / small.factor, y0 as usize / small.factor, (x1 - x0 + 1) as usize / small.factor, (y1 - y0 + 1) as usize / small.factor),
        None => small,
    };
    imp.proxy.replace(Some(std::sync::Arc::new(small)));
    let mut params = before.clone();
    params.detail.usm = nv_process::UsmParams { enabled: true, amount: 200.0, radius: 0.5, threshold: 0 };
    params.detail.scan_dpi = None;
    win.commit_params(params.clone());
    let note = || imp.usm_rows.borrow().as_ref().unwrap().0.subtitle().unwrap_or_default().to_string();
    let shown = || imp.hq_picture.borrow().as_ref().unwrap().get_visible();
    let texture = || imp.hq_picture.borrow().as_ref().unwrap().paintable();
    wait_for(|| !win.rendering());
    assert_eq!((note().as_str(), shown()), (tr("Zoom in to see the full effect"), false));

    win.set_zoom(Some(1.0));
    wait_for(shown);
    assert_eq!(note(), "");
    snapshot(win, "sharpened");
    // The next step replaces the picture without taking it away first.
    let (first, repairs) = (texture(), imp.hq_cache.borrow().repairs());
    params.detail.usm.amount = 400.0;
    win.commit_params(params.clone());
    wait_for(|| {
        assert!(shown(), "it flickered");
        texture() != first
    });
    assert_eq!(imp.hq_cache.borrow().repairs(), repairs);
    // Other tones are shown at once, sharp again a moment later.
    params.tone.black_point += 0.05;
    win.commit_params(params);
    wait_for(|| !shown());
    wait_for(shown);

    win.set_zoom(Some(0.9 / factor));
    assert!(!shown(), "a picture for another zoom stayed");
    wait_for(|| note() == tr("Zoom in to see the full effect"));
    win.set_zoom(None);
    imp.proxy.replace(proxy);
    win.commit_params(before);
    wait_for(|| !win.rendering());
    win.schedule_hq();
    assert_eq!(note(), "");
}

fn check_scanner_picker(win: &Window) {
    use nv_device::{DeviceCapabilities, HolderKind, IrStyle};
    let plustek = DeviceCapabilities {
        device_name: "genesys:libusb:001:002".into(),
        vendor: "Plustek".into(),
        model: "OpticFilm 8200i".into(),
        has_film_source: true,
        film_source_value: Some("Transparency Adapter".into()),
        ir_source_value: Some("Transparency Adapter Infrared".into()),
        ir: IrStyle::SeparateScan,
        ir_registered: false,
        depths: vec![16],
        resolutions: vec![900, 1800, 3600, 7200],
        scan_area_mm: None,
        film_window_mm: Some([36.33, 25.]),
        has_preview_option: false,
        exposure_option: None,
        holder: HolderKind::ManualAdvance,
        streaming_progress: false,
        recommended_dpi: Some(3600),
        neutralise: vec![],
        buttons: vec![],
    };
    let other = DeviceCapabilities { device_name: "test:1".into(), vendor: "Test".into(), model: "Other".into(), ..plustek.clone() };
    win.imp().choose_requested.set(true);
    let devices = vec![other, plustek];
    win.handle_scan_event(ScanEvent::DeviceList(devices.clone()));
    assert_eq!(*win.imp().scanner_name.borrow(), "Plustek OpticFilm 8200i");
    let dialog = gtk::Window::list_toplevels().into_iter().filter_map(|w| w.downcast::<adw::MessageDialog>().ok()).find(|w| w.is_visible()).unwrap();
    assert_eq!(find(&dialog, &|_: &gtk::DropDown| true).unwrap().selected(), 1);
    find(&dialog, &|_: &gtk::CheckButton| true).unwrap().set_active(true);
    snapshot(&dialog, "scanner");
    dialog.response("use");
    assert_eq!(win.scan_dpi(), 3600);
    assert_eq!(win.preview_dpi(), 900);
    assert!(win.imp().manual_advance.get() && win.imp().device_ir.get());
    check_remembered_settings(win);

    // The choice outlives the program, and the port the scanner was on.
    use super::scan_settings::preferred_scanner;
    assert_eq!(crate::prefs::Prefs::load().scanner.as_deref(), Some("Plustek OpticFilm 8200i"));
    assert_eq!(preferred_scanner(&devices, None, None), 1);
    assert_eq!(preferred_scanner(&devices, None, Some("Test Other")), 0);
    assert_eq!(preferred_scanner(&devices, None, Some("Not connected")), 1);
    assert_eq!(preferred_scanner(&devices, Some("genesys:libusb:001:002"), Some("Test Other")), 1);
}

/// What was last chosen in the window is what the next start begins with.
fn check_remembered_settings(win: &Window) {
    let imp = win.imp();
    assert_eq!(crate::prefs::Prefs::load().scan_dpi, 3600, "the recommended resolution");
    let res = imp.scan_res_row.borrow().clone().unwrap();
    let ir = imp.ir_row.borrow().clone().unwrap();
    let (samples, _, _) = imp.passes_rows.borrow().clone().unwrap();
    let (was_ir, was_samples) = (ir.is_active(), samples.value());
    // The header and the inspector are one setting.
    let header = imp.header_dpi.borrow().clone().unwrap();
    assert_eq!((header.selected(), header.model().map(|m| m.n_items())), (2, Some(4)));
    header.set_selected(3);
    assert_eq!((win.scan_dpi(), res.selected()), (7200, 3));
    res.set_selected(1);
    assert_eq!(header.selected(), 1);
    let scanner = imp.header_scanner.borrow().clone().unwrap();
    assert!(scanner.is_visible() && find(&scanner, &|l: &gtk::Label| l.label() == "Plustek OpticFilm 8200i").is_some());
    samples.set_value(2.0);
    if ir.is_sensitive() {
        ir.set_active(!was_ir);
    }
    let saved = crate::prefs::Prefs::load();
    assert_eq!((saved.scan_dpi, saved.samples), (1800, 2));
    if ir.is_sensitive() {
        assert_eq!(saved.scan_ir, !was_ir);
        ir.set_active(was_ir);
    }
    samples.set_value(was_samples);
    res.set_selected(2);
    check_exposure_rows(win);
}

/// Automatic until it is set by hand, which the roll keeps, and never on a scanner without the setting.
fn check_exposure_rows(win: &Window) {
    let imp = win.imp();
    let (auto, value) = imp.exposure_rows.borrow().clone().unwrap();
    let was = imp.device_exposure.replace(false);
    win.update_scan_size();
    assert!(!auto.is_visible() && !value.is_visible() && win.scan_passes().exposure == 1.0);
    imp.device_exposure.set(true);
    win.update_scan_size();
    assert!(auto.is_visible() && auto.is_active() && !value.is_visible());
    auto.set_active(false);
    assert!(value.is_visible());
    value.set_value(2.5);
    assert_eq!(win.scan_passes().exposure, 2.5);
    if let Some(roll) = imp.roll.borrow().as_ref() {
        assert_eq!(roll.settings.exposure, Some(2.5));
    }
    auto.set_active(true);
    assert!(!value.is_visible() && imp.roll.borrow().as_ref().is_none_or(|r| r.settings.exposure.is_none()));
    imp.device_exposure.set(was);
    win.update_scan_size();
}
