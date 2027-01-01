//! The window. Draws a copy of the shared state each frame and turns clicks
//! into store edits and worker commands.

use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Command;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, Sender, channel};
use std::time::Duration;

use eframe::egui::containers::menu::MenuButton;
use eframe::egui::text::{LayoutJob, TextFormat};
use eframe::egui::{
    self, Align, Align2, Button, CentralPanel, Color32, ComboBox, CornerRadius, DragValue, FontId,
    Frame, Galley, Id, Label, Layout, Margin, Panel, Pos2, Rect, Response, RichText, ScrollArea,
    Sense, Stroke, TextEdit, TextStyle, Ui, Vec2, pos2, vec2,
};

use crate::engine::{Capture, Cmd, Handle, Level, Link, dump_dir};
use crate::flags::{self, Flag, Format, Status, Type, bare, infer_type};
use crate::runtimes::Runtime;
use crate::scan;
use crate::store::{Enforcement, Merge, Preset, Settings, Snapshot, Sort, Theme, local_time};

struct Palette {
    dark: bool,
    bg: Color32,
    panel: Color32,
    raised: Color32,
    text: Color32,
    dim: Color32,
    accent: Color32,
    good: Color32,
    warn: Color32,
    bad: Color32,
}

const fn hex(c: u32) -> Color32 {
    Color32::from_rgb((c >> 16) as u8, (c >> 8) as u8, c as u8)
}

fn palette(theme: Theme) -> Palette {
    match theme {
        Theme::Iodine => Palette {
            dark: true,
            bg: hex(0x14171a),
            panel: hex(0x1b2024),
            raised: hex(0x293138),
            text: hex(0xe6e2da),
            dim: hex(0x98a1a8),
            accent: hex(0xe08a3c),
            good: hex(0x6fbf9b),
            warn: hex(0xe3c05b),
            bad: hex(0xea716b),
        },
        Theme::Nitrile => Palette {
            dark: true,
            bg: hex(0x10141f),
            panel: hex(0x171d2c),
            raised: hex(0x263049),
            text: hex(0xe1e7f5),
            dim: hex(0x95a1be),
            accent: hex(0x7d98ff),
            good: hex(0x6cc7a4),
            warn: hex(0xe0c165),
            bad: hex(0xf0787f),
        },
        Theme::Saline => Palette {
            dark: false,
            bg: hex(0xf5f7f6),
            panel: hex(0xe9eeec),
            raised: hex(0xd7e0dd),
            text: hex(0x1d2a2b),
            dim: hex(0x526263),
            accent: hex(0x0c6f7c),
            good: hex(0x1c7347),
            warn: hex(0x7a5800),
            bad: hex(0xb02d27),
        },
    }
}

fn apply_theme(ctx: &egui::Context, p: &Palette) {
    let mut v = if p.dark {
        egui::Visuals::dark()
    } else {
        egui::Visuals::light()
    };
    v.panel_fill = p.bg;
    v.window_fill = p.panel;
    v.window_stroke = Stroke::new(1.0, p.raised);
    v.extreme_bg_color = if p.dark { p.bg } else { Color32::WHITE };
    v.text_edit_bg_color = Some(if p.dark { p.panel } else { Color32::WHITE });
    v.faint_bg_color = p.panel;
    v.hyperlink_color = p.accent;
    v.selection.bg_fill = p.accent.gamma_multiply(0.35);
    v.selection.stroke = Stroke::new(1.0, p.accent);
    v.override_text_color = Some(p.text);
    let radius = CornerRadius::same(3);
    for w in [
        &mut v.widgets.noninteractive,
        &mut v.widgets.inactive,
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
    ] {
        w.corner_radius = radius;
        w.fg_stroke.color = p.text;
    }
    v.widgets.noninteractive.bg_stroke.color = p.raised;
    v.widgets.inactive.bg_stroke = Stroke::new(1.0, p.raised);
    v.widgets.inactive.weak_bg_fill = p.raised;
    v.widgets.inactive.bg_fill = p.raised;
    v.widgets.hovered.bg_stroke = Stroke::new(1.0, p.accent);
    v.widgets.active.weak_bg_fill = p.accent.gamma_multiply(0.5);
    ctx.set_visuals(v);
    ctx.all_styles_mut(|s| {
        s.spacing.item_spacing = vec2(8.0, 6.0);
        s.spacing.button_padding = vec2(9.0, 4.0);
    });
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Flags,
    Catalog,
    Presets,
    Dumper,
    Runtimes,
    Settings,
    Log,
}

/// Where an imported or exported file goes.
enum FileJob {
    ImportFlags(PathBuf),
    ImportPresets(PathBuf),
    Export(PathBuf, String),
}

enum Dialog {
    Bind {
        /// None: the kill switch.
        flag: Option<String>,
        toggle: bool,
    },
    Cycle {
        flag: String,
        text: String,
    },
    Paste {
        text: String,
        presets: bool,
    },
    SavePreset {
        name: String,
    },
    EditPreset {
        id: String,
        name: String,
        flags: String,
    },
    Merge {
        merge: Merge,
        take: Vec<bool>,
    },
    History,
    /// Asks before a step that cannot be undone from the window.
    Confirm {
        question: String,
        action: Confirmed,
    },
}

#[derive(Clone)]
enum Confirmed {
    DeletePreset(String),
    ClearFlags,
    ClearHistory,
}

pub struct App {
    h: Handle,
    tab: Tab,
    theme: Option<Theme>,
    search: String,
    new_name: String,
    new_value: String,
    /// Values being typed, by flag name.
    edits: HashMap<String, String>,
    catalog_search: String,
    catalog_type: Option<Type>,
    picked: HashSet<String>,
    /// Bundled names, replaced by the attached client's own.
    names: Vec<String>,
    names_build: String,
    dialog: Option<Dialog>,
    error: String,
    files_tx: Sender<FileJob>,
    files_rx: Receiver<FileJob>,
    view: Option<Rc<View>>,
    /// Places of the flags to list, for a state, a search and an order.
    order: Cached<(u64, String, Sort), Vec<usize>>,
    /// Places in `names`, for a build, a type and a search.
    hits: Cached<(String, Option<Type>, String), Vec<usize>>,
    /// The log as one text, for a state, a width and a pixel size.
    log: Cached<(u64, f32, f32), Arc<Galley>>,
}

/// The last result of some work, and what it was made from.
type Cached<K, V> = Option<(K, Rc<V>)>;

fn cached<K: PartialEq, V>(slot: &mut Cached<K, V>, key: K, make: impl FnOnce() -> V) -> Rc<V> {
    match slot {
        Some((k, v)) if *k == key => v.clone(),
        _ => slot.insert((key, Rc::new(make()))).1.clone(),
    }
}

/// A copy of what the pages show, made once per change of the shared state.
struct View {
    revision: u64,
    /// The next ones are copied only for the page that needs them.
    presets: OnceCell<Vec<Preset>>,
    history: OnceCell<Vec<Snapshot>>,
    /// Roblox version of each runtime.
    versions: OnceCell<Vec<Option<String>>>,
    flags: Vec<Flag>,
    settings: Settings,
    link: Link,
    busy: Option<(String, f32)>,
    p: Palette,
}

pub fn run(h: Handle) -> Result<(), String> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1060.0, 700.0])
            .with_min_inner_size([760.0, 460.0])
            .with_app_id("syringe")
            .with_title("Syringe"),
        ..Default::default()
    };
    let app = |cc: &eframe::CreationContext| -> Box<dyn eframe::App> {
        Box::new(App::new(h, cc.egui_ctx.clone()))
    };
    eframe::run_native("syringe", options, Box::new(|cc| Ok(app(cc))))
        .map_err(|e| format!("cannot open the window: {e}"))
}

impl App {
    fn new(h: Handle, ctx: egui::Context) -> App {
        h.on_change(move || ctx.request_repaint());
        let (files_tx, files_rx) = channel();
        App {
            h,
            tab: Tab::Flags,
            theme: None,
            search: String::new(),
            new_name: String::new(),
            new_value: String::new(),
            edits: HashMap::new(),
            catalog_search: String::new(),
            catalog_type: None,
            picked: HashSet::new(),
            names: flags::BUNDLED_NAMES.lines().map(String::from).collect(),
            names_build: String::new(),
            dialog: None,
            error: String::new(),
            files_tx,
            files_rx,
            view: None,
            order: None,
            hits: None,
            log: None,
        }
    }

    fn view(&mut self) -> Rc<View> {
        let s = self.h.lock();
        // Read under the lock, so it belongs to what is copied.
        let revision = self.h.revision();
        if let Some(v) = self.view.as_ref().filter(|v| v.revision == revision) {
            return v.clone();
        }
        let view = Rc::new(View {
            revision,
            presets: OnceCell::new(),
            history: OnceCell::new(),
            versions: OnceCell::new(),
            flags: s.store.flags.clone(),
            settings: s.store.settings.clone(),
            link: s.link.clone(),
            busy: s.busy.clone(),
            p: palette(s.store.settings.theme),
        });
        self.view = Some(view.clone());
        view
    }

    /// After an edit of the list: apply it if the user wants that.
    fn changed(&self) {
        if self.h.lock().store.settings.auto_apply {
            self.h.send(Cmd::Apply { manual: false });
        }
    }

    fn report(&self, what: &str, added: usize, errors: Vec<String>) {
        let mut s = self.h.lock();
        let level = if errors.is_empty() {
            Level::Good
        } else {
            Level::Warn
        };
        s.say(
            level,
            format!("{what}: {added} added, {} skipped", errors.len()),
        );
        for e in errors.into_iter().take(20) {
            s.say(Level::Warn, e);
        }
    }

    fn import(&mut self, text: &str, name: &str, presets: bool) -> Result<(), String> {
        let sets = flags::import(text, name)?;
        if presets {
            let mut s = self.h.lock();
            for (name, flags) in &sets {
                let name = if name.ends_with("(Imported)") {
                    name.clone()
                } else {
                    format!("{name} (Imported)")
                };
                s.store.add_preset(&name, flags);
            }
            s.say(Level::Good, format!("Imported {} presets", sets.len()));
            return Ok(());
        }
        let [(_, flags)] = &sets[..] else {
            return Err("this file holds several presets; import it on the Presets page".into());
        };
        let (added, errors) = self
            .h
            .lock()
            .store
            .add_flags(flags.clone(), "Before import");
        self.report("Import", added, errors);
        self.changed();
        Ok(())
    }

    fn run_file_jobs(&mut self) {
        while let Ok(job) = self.files_rx.try_recv() {
            let result = match job {
                FileJob::ImportFlags(path) => self.import_file(&path, false),
                FileJob::ImportPresets(path) => self.import_file(&path, true),
                FileJob::Export(path, text) => std::fs::write(&path, text)
                    .map(|()| {
                        let text = format!("Saved {}", path.display());
                        self.h.lock().say(Level::Good, text);
                    })
                    .map_err(|e| format!("cannot write {}: {e}", path.display())),
            };
            if let Err(e) = result {
                self.h.lock().say(Level::Bad, e);
                self.tab = Tab::Log;
            }
        }
    }

    fn import_file(&mut self, path: &PathBuf, presets: bool) -> Result<(), String> {
        let text = std::fs::read_to_string(path)
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let name = path
            .file_stem()
            .map_or_else(|| "Imported".into(), |s| s.to_string_lossy().into_owned());
        self.import(&text, &name, presets)
    }

    /// Opens the desktop's file dialog without stopping the window.
    #[cfg(windows)]
    fn pick_file(
        &self,
        save_as: Option<&str>,
        job: impl FnOnce(PathBuf) -> FileJob + Send + 'static,
    ) {
        let (tx, h) = (self.files_tx.clone(), self.h.clone());
        let save_as = save_as.map(String::from);
        std::thread::spawn(move || {
            let dialog = rfd::FileDialog::new();
            let path = match save_as {
                Some(name) => dialog.set_file_name(name).save_file(),
                None => dialog.pick_file(),
            };
            if let Some(path) = path {
                let _ = tx.send(job(path));
                h.notify();
            }
        });
    }

    /// Opens the desktop's file dialog without stopping the window.
    #[cfg(unix)]
    fn pick_file(
        &self,
        save_as: Option<&str>,
        job: impl FnOnce(PathBuf) -> FileJob + Send + 'static,
    ) {
        let mut c = Command::new("zenity");
        c.arg("--file-selection");
        if let Some(name) = save_as {
            c.args(["--save", "--confirm-overwrite"])
                .arg(format!("--filename={name}"));
        }
        let (tx, h) = (self.files_tx.clone(), self.h.clone());
        std::thread::spawn(move || match c.output() {
            Ok(out) if out.status.success() => {
                let path = String::from_utf8_lossy(&out.stdout);
                let _ = tx.send(job(PathBuf::from(path.trim_end_matches('\n'))));
                h.notify();
            }
            Ok(_) => {} // cancelled
            Err(e) => h.lock().say(
                Level::Bad,
                format!("Cannot open a file dialog (is zenity installed?): {e}"),
            ),
        });
    }

    fn export_menu(&self, ui: &mut Ui, label: &str, name: &str, flags: &[Flag]) {
        ui.menu_button(label, |ui| {
            for (format, title, ext) in Format::ALL {
                ui.menu_button(title, |ui| {
                    if ui.button("Copy to clipboard").clicked() {
                        ui.ctx().copy_text(flags::export(name, flags, format));
                        ui.close();
                    }
                    if ui.button("Save to file…").clicked() {
                        let text = flags::export(name, flags, format);
                        let file = format!("{}.{ext}", name.replace('/', "-"));
                        self.pick_file(Some(&file), |p| FileJob::Export(p, text));
                        ui.close();
                    }
                });
            }
        });
    }
}

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.run_file_jobs();
        let theme = self.h.lock().store.settings.theme;
        if self.theme != Some(theme) {
            self.theme = Some(theme);
            apply_theme(ctx, &palette(theme));
        }
        let mut s = self.h.lock();
        if let Capture::Got(key) = s.capture.clone() {
            s.capture = Capture::Off;
            if let Some(Dialog::Bind { flag, toggle }) = &self.dialog {
                match flag.as_ref().map(|n| s.store.find(n)) {
                    None => s.store.settings.killswitch_bind = key,
                    Some(Some(i)) if *toggle => s.store.flags[i].unapply_bind = key,
                    Some(Some(i)) => s.store.flags[i].bind = key,
                    Some(None) => {}
                }
                s.store.save_flags();
                s.store.save_settings();
                self.dialog = None;
            }
        }
        if let Some(r) = s.registry.clone()
            && (r.build != self.names_build)
        {
            self.names = r.entries.iter().map(|e| e.name.clone()).collect();
            self.names
                .sort_by_cached_key(|n| bare(n).to_ascii_lowercase());
            self.names.dedup();
            self.names_build = r.build.clone();
        }
    }

    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        self.draw(ui);
    }
}

impl App {
    fn draw(&mut self, ui: &mut Ui) {
        let v = self.view();
        let bar = Frame::new()
            .fill(v.p.panel)
            .inner_margin(Margin::symmetric(14, 10));
        Panel::top("bar")
            .frame(bar)
            .show(ui, |ui| self.top_bar(ui, &v));
        Panel::left("nav")
            .resizable(false)
            .exact_size(132.0)
            .frame(
                Frame::new()
                    .fill(v.p.panel)
                    .inner_margin(Margin::symmetric(8, 10)),
            )
            .show(ui, |ui| self.nav(ui, &v));
        CentralPanel::default()
            .frame(Frame::new().fill(v.p.bg).inner_margin(Margin::same(14)))
            .show(ui, |ui| match self.tab {
                Tab::Flags => self.flags_page(ui, &v),
                Tab::Catalog => self.catalog_page(ui, &v),
                Tab::Presets => self.presets_page(ui, &v),
                Tab::Dumper => self.dumper_page(ui, &v),
                Tab::Runtimes => self.runtimes_page(ui, &v),
                Tab::Settings => self.settings_page(ui, &v),
                Tab::Log => self.log_page(ui, &v),
            });
        self.dialogs(ui.ctx(), &v);
    }
}

/// The signature: a syringe barrel that fills with the share of flags that
/// are live, or with the progress of the current work.
fn barrel(ui: &mut Ui, p: &Palette, share: f32) {
    let (rect, _) = ui.allocate_exact_size(vec2(230.0, 24.0), Sense::hover());
    let share = ui
        .ctx()
        .animate_value_with_time(Id::unique("barrel"), share.clamp(0.0, 1.0), 0.35);
    let paint = ui.painter();
    let line = Stroke::new(1.5, p.dim);
    let mid = rect.center().y;
    let body = Rect::from_min_max(
        pos2(rect.left() + 34.0, rect.top() + 3.0),
        pos2(rect.right() - 40.0, rect.bottom() - 3.0),
    );
    // Needle and hub on the left.
    paint.line_segment([pos2(rect.left(), mid), pos2(body.left() - 8.0, mid)], line);
    let hub = Rect::from_center_size(pos2(body.left() - 4.0, mid), vec2(8.0, 9.0));
    paint.rect_filled(hub, 1.0, p.dim);
    // Fluid, stopper, rod and thumb rest.
    let stop = body.left() + 2.0 + (body.width() - 8.0) * share;
    let fluid = Rect::from_min_max(body.min + vec2(2.0, 2.0), pos2(stop, body.bottom() - 2.0));
    paint.rect_filled(fluid, 1.0, p.accent);
    let stopper = Rect::from_min_size(pos2(stop, body.top() + 2.0), vec2(4.0, body.height() - 4.0));
    paint.rect_filled(stopper, 0.0, p.text);
    // More fluid pushes the rod further out.
    let end = body.right() + 5.0 + 32.0 * share;
    paint.line_segment(
        [pos2(stop + 4.0, mid), pos2(end, mid)],
        Stroke::new(3.0, p.dim),
    );
    paint.line_segment(
        [pos2(end, rect.top() + 4.0), pos2(end, rect.bottom() - 4.0)],
        Stroke::new(3.0, p.dim),
    );
    paint.rect_stroke(body, 2.0, line, egui::StrokeKind::Middle);
    for i in 1..10 {
        let x = body.left() + body.width() * i as f32 / 10.0;
        let len = if i == 5 { 8.0 } else { 5.0 };
        let top = Pos2::new(x, body.top());
        paint.line_segment([top, top + Vec2::new(0.0, len)], Stroke::new(1.0, p.dim));
    }
}

fn heading(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).size(19.0).strong());
}

fn section(ui: &mut Ui, p: &Palette, text: &str) {
    ui.add_space(14.0);
    ui.label(RichText::new(text).size(14.0).strong().color(p.accent));
    ui.add_space(2.0);
}

fn dim(ui: &mut Ui, p: &Palette, text: impl Into<String>) -> Response {
    ui.add(Label::new(RichText::new(text).color(p.dim)).wrap())
}

fn mono(text: &str) -> RichText {
    RichText::new(text).monospace().size(12.5)
}

fn status_text(p: &Palette, status: Status) -> (&'static str, Color32, &'static str) {
    match status {
        Status::Idle => ("not applied", p.dim, "Not written yet"),
        Status::Live => ("live", p.good, "Written to the client and read back"),
        Status::FileOnly => (
            "next launch",
            p.warn,
            "Saved in the runtime's flag file; the client reads it when it starts",
        ),
        Status::Unavailable => (
            "not native",
            p.dim,
            "Not a native flag of this client. Only the flag file can set it, \
             in case Lua code asks for it",
        ),
        Status::Failed => ("failed", p.bad, "Writing failed; see the log"),
    }
}

impl App {
    fn top_bar(&mut self, ui: &mut Ui, v: &View) {
        let p = &v.p;
        let enabled = v.flags.iter().filter(|f| f.enabled).count();
        let live = v
            .flags
            .iter()
            .filter(|f| f.enabled && f.status == Status::Live)
            .count();
        ui.horizontal(|ui| {
            ui.label(RichText::new("Syringe").size(20.0).strong());
            ui.add_space(6.0);
            let share = match &v.busy {
                Some((_, progress)) => *progress,
                None => live as f32 / enabled.max(1) as f32,
            };
            barrel(ui, p, share);
            let (text, color) = match (&v.busy, &v.link) {
                (Some((text, _)), _) => (text.clone(), p.accent),
                _ if v.settings.killswitch_active => ("Kill switch is on".into(), p.bad),
                (_, Link::Waiting) => ("No client running".into(), p.dim),
                (_, Link::NeedsAdmin(_)) => ("Client found, access refused".into(), p.warn),
                (_, Link::Loading(_)) => ("Client is loading".into(), p.accent),
                (_, Link::Attached(g)) => {
                    (format!("Pid {}: {live} of {enabled} live", g.pid), p.good)
                }
            };
            ui.label(RichText::new(text).color(color))
                .on_hover_text(format!(
                    "{} client writes undone since attaching",
                    self.h.held()
                ));
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let on = v.settings.killswitch_active;
                let label = if on { "Restore flags" } else { "Kill switch" };
                let kill = Button::new(RichText::new(label).color(p.bad));
                if ui
                    .add(kill)
                    .on_hover_text("Puts every flag back at once; press again to restore them")
                    .clicked()
                {
                    self.h.send(Cmd::KillSwitch);
                }
                let ink = if p.dark { p.bg } else { Color32::WHITE };
                let apply = Button::new(RichText::new("Apply").color(ink).strong()).fill(p.accent);
                if ui.add(apply).clicked() {
                    self.h.send(Cmd::Apply { manual: true });
                }
                let waiting = v.link == Link::Waiting;
                let refused = matches!(v.link, Link::NeedsAdmin(_));
                if waiting && ui.button("Launch").clicked() {
                    self.h.send(Cmd::Launch { link: None });
                }
                if refused && ui.button("Attach as administrator").clicked() {
                    self.h.send(Cmd::AttachAsAdmin);
                }
            });
        });
    }

    fn nav(&mut self, ui: &mut Ui, v: &View) {
        for (tab, name) in [
            (Tab::Flags, "Flags"),
            (Tab::Catalog, "Catalog"),
            (Tab::Presets, "Presets"),
            (Tab::Dumper, "Dumper"),
            (Tab::Runtimes, "Runtimes"),
            (Tab::Settings, "Settings"),
            (Tab::Log, "Log"),
        ] {
            let active = self.tab == tab;
            let mut text = RichText::new(name).size(14.0);
            if active {
                text = text.color(v.p.accent).strong();
            }
            let button = Button::selectable(active, text).min_size(vec2(116.0, 28.0));
            if ui.add(button).clicked() {
                self.tab = tab;
            }
        }
        ui.with_layout(Layout::bottom_up(Align::Min), |ui| {
            dim(ui, &v.p, concat!("Version ", env!("CARGO_PKG_VERSION")));
        });
    }

    // ---- flags ------------------------------------------------------------

    fn flags_page(&mut self, ui: &mut Ui, v: &View) {
        ui.horizontal(|ui| {
            heading(ui, "Flags");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.menu_button("More", |ui| {
                    if ui.button("Undo and history…").clicked() {
                        self.dialog = Some(Dialog::History);
                        ui.close();
                    }
                    if ui.button("Remove flags the client does not have").clicked() {
                        self.remove_where(v, "Before cleanup", |f| f.status == Status::Unavailable);
                        ui.close();
                    }
                    if ui.button("Remove all flags…").clicked() {
                        self.confirm("Remove all flags from the list?", Confirmed::ClearFlags);
                        ui.close();
                    }
                });
                self.export_menu(ui, "Export", "flags", &v.flags);
                ui.menu_button("Import", |ui| {
                    if ui.button("From file…").clicked() {
                        self.pick_file(None, FileJob::ImportFlags);
                        ui.close();
                    }
                    if ui.button("Paste text…").clicked() {
                        self.open_paste(false);
                        ui.close();
                    }
                });
                if ui.button("Save as preset").clicked() {
                    self.dialog = Some(Dialog::SavePreset {
                        name: String::new(),
                    });
                }
            });
        });
        self.add_row(ui, v);
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let hint = format!("Search {} flags", v.flags.len());
            ui.add(
                TextEdit::singleline(&mut self.search)
                    .hint_text(hint)
                    .desired_width(260.0),
            );
            let mut sort = v.settings.sort_mode;
            ComboBox::from_id_salt("sort")
                .selected_text(match sort {
                    Sort::Custom => "Your order",
                    Sort::Name => "By name",
                    Sort::Type => "By type",
                    Sort::Status => "By status",
                })
                .show_ui(ui, |ui| {
                    ui.selectable_value(&mut sort, Sort::Custom, "Your order");
                    ui.selectable_value(&mut sort, Sort::Name, "By name");
                    ui.selectable_value(&mut sort, Sort::Type, "By type");
                    ui.selectable_value(&mut sort, Sort::Status, "By status");
                });
            if sort != v.settings.sort_mode {
                let mut s = self.h.lock();
                s.store.settings.sort_mode = sort;
                s.store.save_settings();
            }
        });
        ui.separator();
        if v.flags.is_empty() {
            ui.add_space(24.0);
            dim(
                ui,
                &v.p,
                "No flags yet. Type a name above, pick some in the Catalog, or import a list.",
            );
            return;
        }
        let sort = v.settings.sort_mode;
        let key = (v.revision, self.search.to_ascii_lowercase(), sort);
        let needle = key.1.clone();
        let order = cached(&mut self.order, key, || {
            let mut order: Vec<usize> = (0..v.flags.len())
                .filter(|i| v.flags[*i].name.to_ascii_lowercase().contains(&needle))
                .collect();
            match sort {
                Sort::Custom => {}
                Sort::Name => {
                    order.sort_by_cached_key(|i| bare(&v.flags[*i].name).to_ascii_lowercase());
                }
                Sort::Type => order.sort_by_key(|i| v.flags[*i].kind.name()),
                Sort::Status => order.sort_by_key(|i| v.flags[*i].status as u8),
            }
            order
        });
        ScrollArea::vertical()
            .auto_shrink(false)
            .show_rows(ui, 28.0, order.len(), |ui, range| {
                for i in &order[range] {
                    self.flag_row(ui, v, *i);
                }
            });
    }

    fn add_row(&mut self, ui: &mut Ui, v: &View) {
        ui.horizontal(|ui| {
            let name = TextEdit::singleline(&mut self.new_name)
                .hint_text("Flag name, e.g. DFIntExample")
                .font(FontId::monospace(12.5))
                .desired_width(330.0);
            ui.add(name);
            let value = ui.add(
                TextEdit::singleline(&mut self.new_value)
                    .hint_text("Value")
                    .font(FontId::monospace(12.5))
                    .desired_width(150.0),
            );
            let enter = value.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            let ready = !self.new_name.trim().is_empty();
            if (ui.add_enabled(ready, Button::new("Add")).clicked() || enter) && ready {
                let flag = Flag::new(&self.new_name, self.new_value.trim());
                let (added, errors) = self.h.lock().store.add_flags(vec![flag], "Before adding");
                self.error = errors.first().cloned().unwrap_or_default();
                if added > 0 {
                    self.new_name.clear();
                    self.new_value.clear();
                    self.changed();
                }
            }
            if !self.error.is_empty() {
                ui.label(RichText::new(&self.error).color(v.p.bad));
            }
        });
    }

    fn flag_row(&mut self, ui: &mut Ui, v: &View, i: usize) {
        let (p, flag) = (&v.p, &v.flags[i]);
        let row = ui.horizontal(|ui| {
            ui.set_min_height(26.0);
            if v.settings.sort_mode == Sort::Custom && self.search.is_empty() {
                let id = Id::unique(("grip", &flag.name));
                ui.dnd_drag_source(id, i, |ui| {
                    ui.label(RichText::new("⠿").color(p.dim));
                })
                .response
                .on_hover_text("Drag to reorder");
            }
            let mut on = flag.enabled;
            if ui.checkbox(&mut on, "").clicked() {
                self.set_enabled(flag, on);
            }
            // From the right edge inwards; the name gets what is left.
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                // Room for the scroll bar.
                ui.add_space(8.0);
                ui.menu_button("…", |ui| {
                    if ui.button("Back to the client's value").clicked() {
                        self.h.send(Cmd::RevertToOriginal(flag.name.clone()));
                        ui.close();
                    }
                    if let Some(original) = &flag.original_value {
                        dim(ui, p, format!("Client's value: {original}"));
                    }
                    if ui.button("Copy name").clicked() {
                        ui.ctx().copy_text(flag.name.clone());
                        ui.close();
                    }
                    if ui.button("Remove").clicked() {
                        self.remove_where(v, "Before removing", |f| f.name == flag.name);
                        ui.close();
                    }
                });
                let binds = [&flag.bind, &flag.unapply_bind];
                let label = match binds.map(|b| b.as_str()) {
                    ["", ""] => "Bind".to_string(),
                    [a, ""] | ["", a] => a.to_string(),
                    [a, b] => format!("{a}, {b}"),
                };
                self.bind_menu(ui, flag, &label);
                let (text, color, why) = status_text(p, flag.status);
                ui.add_sized(
                    [82.0, 20.0],
                    Label::new(RichText::new(text).color(color).size(12.0)),
                )
                .on_hover_text(why);
                self.value_editor(ui, flag);
                let color = if flag.enabled { p.text } else { p.dim };
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    ui.add(Label::new(mono(&flag.name).color(color)).truncate());
                });
            });
        });
        // Dropping on a row moves the dragged flag there.
        let target = ui.interact(row.response.rect, Id::unique(("row", i)), Sense::hover());
        if target.dnd_hover_payload::<usize>().is_some() {
            let r = target.rect;
            ui.painter()
                .hline(r.x_range(), r.top(), Stroke::new(2.0, p.accent));
        }
        if let Some(from) = target.dnd_release_payload::<usize>() {
            let mut s = self.h.lock();
            if *from < s.store.flags.len() && i < s.store.flags.len() {
                let moved = s.store.flags.remove(*from);
                s.store.flags.insert(i, moved);
                s.store.save_flags();
            }
        }
    }

    fn value_editor(&mut self, ui: &mut Ui, flag: &Flag) {
        if flag.kind == Type::Bool {
            let mut on = flags::parse_bool(&flag.value) == Some(true);
            ComboBox::from_id_salt(("value", &flag.name))
                .width(100.0)
                .selected_text(mono(&on.to_string()))
                .show_ui(ui, |ui| {
                    for choice in [true, false] {
                        if ui
                            .selectable_value(&mut on, choice, choice.to_string())
                            .clicked()
                        {
                            self.set_value(&flag.name, &choice.to_string());
                        }
                    }
                });
            return;
        }
        let mut text = self
            .edits
            .get(&flag.name)
            .cloned()
            .unwrap_or_else(|| flag.value.clone());
        let bad = flags::validate(&flag.name, flag.kind, &text).err();
        let mut edit = TextEdit::singleline(&mut text)
            .font(FontId::monospace(12.5))
            .desired_width(100.0);
        if bad.is_some() {
            edit = edit.text_color(ui.visuals().error_fg_color);
        }
        let mut r = ui.add(edit);
        if let Some(e) = &bad {
            r = r.on_hover_text(e);
        }
        if r.changed() {
            self.edits.insert(flag.name.clone(), text.clone());
        }
        if r.lost_focus() && self.edits.remove(&flag.name).is_some() && bad.is_none() {
            self.set_value(&flag.name, &text);
        }
    }

    fn set_value(&self, name: &str, value: &str) {
        let result = {
            let mut s = self.h.lock();
            match s.store.find(name) {
                Some(i) => s.store.set_value(i, value),
                None => return,
            }
        };
        match result {
            Ok(()) => self.changed(),
            Err(e) => self.h.lock().say(Level::Bad, e),
        }
    }

    fn set_enabled(&self, flag: &Flag, on: bool) {
        {
            let mut s = self.h.lock();
            let Some(i) = s.store.find(&flag.name) else {
                return;
            };
            s.store.flags[i].enabled = on;
            s.store.flags[i].status = Status::Idle;
            s.store.save_flags();
        }
        if !on {
            self.h.send(Cmd::Revert(vec![flag.clone()]));
        }
        self.changed();
    }

    fn remove_where(&self, v: &View, action: &str, test: impl Fn(&Flag) -> bool) {
        let gone: Vec<Flag> = v.flags.iter().filter(|f| test(f)).cloned().collect();
        if gone.is_empty() {
            return;
        }
        {
            let names: HashSet<&str> = gone.iter().map(|g| g.name.as_str()).collect();
            let mut s = self.h.lock();
            s.store.snapshot(action);
            s.store.flags.retain(|f| !names.contains(f.name.as_str()));
            s.store.save_flags();
            s.say(Level::Info, format!("Removed {} flags", gone.len()));
        }
        self.h.send(Cmd::Revert(
            gone.into_iter().filter(|f| f.enabled).collect(),
        ));
        self.changed();
    }

    fn bind_menu(&mut self, ui: &mut Ui, flag: &Flag, label: &str) {
        // One width for all, or the columns beside it would not line up.
        let width = 84.0;
        let button = Button::new(RichText::new(label).size(12.0))
            .truncate()
            .min_size(vec2(width, 0.0));
        let menu = |ui: &mut Ui| {
            if ui
                .button("Key that changes the value…")
                .on_hover_text("Flips a bool, or steps through the values below")
                .clicked()
            {
                self.start_capture(Some(flag.name.clone()), false);
                ui.close();
            }
            if ui.button("Values to step through…").clicked() {
                self.dialog = Some(Dialog::Cycle {
                    flag: flag.name.clone(),
                    text: flag.cycle_states.join("\n"),
                });
                ui.close();
            }
            if ui.button("Key that turns the flag on and off…").clicked() {
                self.start_capture(Some(flag.name.clone()), true);
                ui.close();
            }
            if ui.button("Remove keys").clicked() {
                let mut s = self.h.lock();
                if let Some(i) = s.store.find(&flag.name) {
                    s.store.flags[i].bind.clear();
                    s.store.flags[i].unapply_bind.clear();
                    s.store.save_flags();
                }
                ui.close();
            }
        };
        ui.allocate_ui_with_layout(
            vec2(width, 24.0),
            Layout::left_to_right(Align::Center),
            |ui| {
                MenuButton::from_button(button)
                    .ui(ui, menu)
                    .0
                    .on_hover_text(label)
            },
        );
    }

    fn start_capture(&mut self, flag: Option<String>, toggle: bool) {
        self.h.lock().capture = Capture::Waiting;
        self.dialog = Some(Dialog::Bind { flag, toggle });
    }

    fn open_paste(&mut self, presets: bool) {
        self.error.clear();
        self.dialog = Some(Dialog::Paste {
            text: String::new(),
            presets,
        });
    }

    fn confirm(&mut self, question: &str, action: Confirmed) {
        self.dialog = Some(Dialog::Confirm {
            question: question.into(),
            action,
        });
    }

    // ---- catalog ----------------------------------------------------------

    fn catalog_page(&mut self, ui: &mut Ui, v: &View) {
        ui.horizontal(|ui| {
            heading(ui, "Catalog");
            let source = if self.names_build.is_empty() {
                "names from bundled scans of 2.736 and 2.749"
            } else {
                "read from the attached client"
            };
            dim(ui, &v.p, format!("{} flags, {source}", self.names.len()));
        });
        ui.horizontal(|ui| {
            ui.add(
                TextEdit::singleline(&mut self.catalog_search)
                    .hint_text("Search")
                    .desired_width(300.0),
            );
            for (kind, label) in [
                (None, "All"),
                (Some(Type::Bool), "Bool"),
                (Some(Type::Int), "Int"),
                (Some(Type::String), "String"),
            ] {
                ui.selectable_value(&mut self.catalog_type, kind, label);
            }
            let n = self.picked.len();
            let add = Button::new(format!("Add {n} selected"));
            if ui.add_enabled(n > 0, add).clicked() {
                self.add_picked();
            }
        });
        ui.separator();
        let needle = self.catalog_search.to_ascii_lowercase();
        let (kind, names) = (self.catalog_type, &self.names);
        let key = (self.names_build.clone(), kind, needle.clone());
        let hits = cached(&mut self.hits, key, || {
            let hit = |n: &String| {
                kind.is_none_or(|t| infer_type(n, "") == t)
                    && n.to_ascii_lowercase().contains(&needle)
            };
            (0..names.len()).filter(|i| hit(&names[*i])).collect()
        });
        if hits.is_empty() {
            dim(ui, &v.p, "No flag matches this search.");
        }
        let s = self.h.lock();
        let defaults = &s.store.defaults.values;
        ScrollArea::vertical()
            .auto_shrink(false)
            .show_rows(ui, 22.0, hits.len(), |ui, range| {
                for name in hits[range].iter().map(|i| &self.names[*i]) {
                    ui.horizontal(|ui| {
                        let owned = s.store.find(name).is_some();
                        let mut on = owned || self.picked.contains(name);
                        if ui
                            .add_enabled(!owned, egui::Checkbox::new(&mut on, mono(name)))
                            .on_disabled_hover_text("Already in your list")
                            .clicked()
                        {
                            if on {
                                self.picked.insert(name.clone());
                            } else {
                                self.picked.remove(name);
                            }
                        }
                        if let Some(value) = defaults.get(name) {
                            let short: String = value.chars().take(60).collect();
                            ui.label(mono(&short).color(v.p.dim));
                        }
                    });
                }
            });
    }

    fn add_picked(&mut self) {
        let mut names: Vec<String> = self.picked.drain().collect();
        names.sort();
        let (added, errors) = {
            let mut s = self.h.lock();
            let flags = names
                .iter()
                .map(|n| {
                    let known = s.store.defaults.values.get(n).cloned();
                    let value = known.unwrap_or_else(|| match infer_type(n, "") {
                        Type::Bool => "false".into(),
                        Type::String => String::new(),
                        _ => "0".into(),
                    });
                    // Off until the user has chosen a value.
                    Flag {
                        enabled: false,
                        ..Flag::new(n, &value)
                    }
                })
                .collect();
            s.store.add_flags(flags, "Before adding from the catalog")
        };
        self.report("Catalog", added, errors);
        self.tab = Tab::Flags;
    }

    // ---- presets ----------------------------------------------------------

    fn presets_page(&mut self, ui: &mut Ui, v: &View) {
        let presets = v
            .presets
            .get_or_init(|| self.h.lock().store.presets.clone());
        ui.horizontal(|ui| {
            heading(ui, "Presets");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.menu_button("Import", |ui| {
                    if ui.button("From file…").clicked() {
                        self.pick_file(None, FileJob::ImportPresets);
                        ui.close();
                    }
                    if ui.button("Paste text…").clicked() {
                        self.open_paste(true);
                        ui.close();
                    }
                });
                if ui.button("Save current flags").clicked() {
                    self.dialog = Some(Dialog::SavePreset {
                        name: String::new(),
                    });
                }
            });
        });
        ui.separator();
        if presets.is_empty() {
            dim(
                ui,
                &v.p,
                "No presets yet. Save your current flags, or import a shared list.",
            );
        }
        ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            for (i, preset) in presets.iter().enumerate() {
                self.preset_row(ui, v, i, preset, presets.len());
            }
        });
    }

    fn preset_row(&mut self, ui: &mut Ui, v: &View, i: usize, preset: &Preset, count: usize) {
        Frame::new()
            .fill(v.p.panel)
            .corner_radius(4)
            .inner_margin(10)
            .show(ui, |ui| {
                ui.horizontal(|ui| {
                    let old = Color32::from_hex(&preset.color).unwrap_or(v.p.accent);
                    let mut color = old;
                    ui.color_edit_button_srgba(&mut color);
                    if color != old {
                        self.edit_preset(&preset.id, |p| {
                            p.color =
                                format!("#{:02x}{:02x}{:02x}", color.r(), color.g(), color.b());
                        });
                    }
                    ui.label(RichText::new(&preset.name).strong());
                    dim(
                        ui,
                        &v.p,
                        match preset.flags.len() {
                            1 => "1 flag".to_string(),
                            n => format!("{n} flags"),
                        },
                    );
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        ui.menu_button("…", |ui| {
                            if ui.button("Edit…").clicked() {
                                self.error.clear();
                                self.dialog = Some(Dialog::EditPreset {
                                    id: preset.id.clone(),
                                    name: preset.name.clone(),
                                    flags: flags::export(
                                        &preset.name,
                                        &preset.flags,
                                        Format::JsonWithBinds,
                                    ),
                                });
                                ui.close();
                            }
                            if ui.button("Overwrite with current flags").clicked() {
                                let flags = v.flags.iter().map(Flag::portable).collect();
                                self.edit_preset(&preset.id, |p| p.flags = flags);
                                ui.close();
                            }
                            for (label, to, ok) in [
                                ("Move up", i.wrapping_sub(1), i > 0),
                                ("Move down", i + 1, i + 1 < count),
                            ] {
                                if ui.add_enabled(ok, Button::new(label)).clicked() {
                                    let mut s = self.h.lock();
                                    if to.max(i) < s.store.presets.len() {
                                        s.store.presets.swap(i, to);
                                        s.store.save_presets();
                                    }
                                    ui.close();
                                }
                            }
                            if ui.button("Delete…").clicked() {
                                self.confirm(
                                    &format!("Delete the preset \"{}\"?", preset.name),
                                    Confirmed::DeletePreset(preset.id.clone()),
                                );
                                ui.close();
                            }
                        });
                        self.export_menu(ui, "Export", &preset.name, &preset.flags);
                        if ui
                            .button("Merge")
                            .on_hover_text("Adds its flags to your list")
                            .clicked()
                        {
                            let merge = self.h.lock().store.analyze_merge(i);
                            if merge.conflicts.is_empty() {
                                self.finish_merge(merge, &[]);
                            } else {
                                let take = vec![true; merge.conflicts.len()];
                                self.dialog = Some(Dialog::Merge { merge, take });
                            }
                        }
                        if ui
                            .button("Use")
                            .on_hover_text("Replaces your list with this preset")
                            .clicked()
                        {
                            self.use_preset(i, &preset.name);
                        }
                    });
                });
            });
    }

    fn edit_preset(&self, id: &str, edit: impl FnOnce(&mut Preset)) {
        let mut s = self.h.lock();
        if let Some(p) = s.store.presets.iter_mut().find(|p| p.id == id) {
            edit(p);
            s.store.save_presets();
        }
    }

    fn use_preset(&mut self, index: usize, name: &str) {
        let (outgoing, auto) = {
            let mut s = self.h.lock();
            let outgoing = s.store.apply_preset(index);
            s.say(Level::Good, format!("Using preset \"{name}\""));
            (outgoing, s.store.settings.auto_apply)
        };
        self.edits.clear();
        self.h.send(Cmd::Revert(outgoing));
        // Without auto-apply the old preset must not return at next launch.
        self.h.send(if auto {
            Cmd::Apply { manual: false }
        } else {
            Cmd::ClearFiles
        });
        self.tab = Tab::Flags;
    }

    fn finish_merge(&mut self, merge: Merge, take: &[bool]) {
        {
            let mut s = self.h.lock();
            let text = format!(
                "Merge: {} added, {} replaced, {} kept, {} identical",
                merge.added.len(),
                take.iter().filter(|t| **t).count(),
                take.iter().filter(|t| !**t).count(),
                merge.identical
            );
            s.store.apply_merge(merge, take);
            s.say(Level::Good, text);
        }
        self.changed();
        self.tab = Tab::Flags;
    }

    // ---- dumper, runtimes, settings, log ----------------------------------

    fn dumper_page(&mut self, ui: &mut Ui, v: &View) {
        heading(ui, "Dumper");
        dim(
            ui,
            &v.p,
            "Reads the flag registry of the running client: names, types and offsets. It runs \
             by itself at every attach, so addresses always fit the build in use.",
        );
        let registry = self.h.lock().registry.clone();
        section(ui, &v.p, "Client");
        match &registry {
            None => {
                dim(ui, &v.p, "No client attached.");
            }
            Some(r) => {
                let mut counts = [0; scan::Kind::MsvcString as usize + 1];
                for e in &r.entries {
                    counts[e.kind as usize] += 1;
                }
                let count = |k: scan::Kind| counts[k as usize];
                ui.label(format!(
                    "{} flags: {} bool, {} int, {} string, {} log",
                    r.entries.len(),
                    count(scan::Kind::Bool),
                    count(scan::Kind::Int),
                    count(scan::Kind::String) + count(scan::Kind::MsvcString),
                    count(scan::Kind::Log),
                ));
                ui.add(Label::new(mono(&format!("build {}", r.build))).selectable(true));
                ui.add(Label::new(mono(&format!("base  {:#x}", r.base))).selectable(true));
            }
        }
        ui.horizontal(|ui| {
            let attached = registry.is_some();
            if ui
                .add_enabled(attached, Button::new("Scan again"))
                .clicked()
            {
                self.h.send(Cmd::Rescan);
            }
            if ui
                .button("Restart clean and dump")
                .on_hover_text(
                    "Restarts the client without your flags once, so the values recorded as \
                     originals are the client's own",
                )
                .clicked()
            {
                self.h.send(Cmd::CleanDump);
            }
        });
        section(ui, &v.p, "Export offsets");
        ui.horizontal(|ui| {
            for (format, label) in [("hpp", "C++ header"), ("json", "JSON"), ("txt", "Text")] {
                let button = Button::new(label);
                if let (true, Some(r)) = (
                    ui.add_enabled(registry.is_some(), button).clicked(),
                    &registry,
                ) {
                    let text = scan::export(r, format);
                    self.pick_file(Some(&format!("FFlags.{format}")), |p| {
                        FileJob::Export(p, text)
                    });
                }
            }
            if ui.button("Open dumps folder").clicked() {
                let dir = dump_dir();
                let _ = std::fs::create_dir_all(&dir);
                self.open(&dir.to_string_lossy());
            }
        });
        let s = self.h.lock();
        section(ui, &v.p, "Recorded originals");
        ui.label(format!("{} values", s.store.defaults.values.len()));
        dim(
            ui,
            &v.p,
            "Used to put a flag back when Syringe did not see its value itself.",
        );
    }

    fn open(&self, target: &str) {
        let opener = if cfg!(windows) {
            "explorer"
        } else {
            "xdg-open"
        };
        if let Err(e) = Command::new(opener).arg(target).spawn() {
            self.h
                .lock()
                .say(Level::Bad, format!("Cannot open {target}: {e}"));
        }
    }

    fn runtimes_page(&mut self, ui: &mut Ui, v: &View) {
        heading(ui, "Runtimes");
        let (runtimes, current) = {
            let s = self.h.lock();
            (s.runtimes.clone(), s.runtime().map(|r| r.id.clone()))
        };
        if runtimes.is_empty() {
            dim(
                ui,
                &v.p,
                if cfg!(windows) {
                    "None found. Install Roblox or Tophat, then restart Syringe."
                } else {
                    "None found. Install Sober, Mocktail, Nightcap or Tophat, then restart Syringe."
                },
            );
            return;
        }
        dim(
            ui,
            &v.p,
            "Launch starts the selected one. Its flag file is used only if Settings says so.",
        );
        ui.add_space(6.0);
        let versions = v
            .versions
            .get_or_init(|| runtimes.iter().map(Runtime::roblox_version).collect());
        for (r, version) in runtimes.iter().zip(versions) {
            Frame::new()
                .fill(v.p.panel)
                .corner_radius(4)
                .inner_margin(10)
                .show(ui, |ui| {
                    ui.set_min_width(ui.available_width());
                    let selected = current.as_ref() == Some(&r.id);
                    if ui
                        .radio(selected, RichText::new(&r.name).strong())
                        .clicked()
                    {
                        let mut s = self.h.lock();
                        s.store.settings.runtime = r.id.clone();
                        s.store.save_settings();
                    }
                    dim(
                        ui,
                        &v.p,
                        format!("Roblox {}", version.as_deref().unwrap_or("version unknown")),
                    );
                    ui.add(
                        Label::new(mono(&r.flag_file.to_string_lossy()).color(v.p.dim)).truncate(),
                    );
                });
        }
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            for (label, cmd) in [
                ("Launch", Cmd::Launch { link: None }),
                ("Restart and apply", Cmd::Relaunch),
                ("Stop client", Cmd::Kill),
                ("Update runtime", Cmd::UpdateRuntime),
            ] {
                if ui.button(label).clicked() {
                    self.h.send(cmd);
                }
            }
            if ui
                .button("Clear flag files")
                .on_hover_text("Removes only what Syringe wrote; your own entries stay")
                .clicked()
            {
                self.h.send(Cmd::ClearFiles);
            }
        });
    }

    fn settings_page(&mut self, ui: &mut Ui, v: &View) {
        heading(ui, "Settings");
        let mut n = v.settings.clone();
        ScrollArea::vertical().auto_shrink(false).show(ui, |ui| {
            section(ui, &v.p, "Applying");
            ui.checkbox(
                &mut n.auto_apply,
                "Apply changes, and apply when a client starts",
            );
            ui.horizontal(|ui| {
                ui.label("Wait after the client starts");
                ui.add(
                    DragValue::new(&mut n.scheduled_apply_delay)
                        .range(0.0..=600.0)
                        .suffix(" s"),
                );
            });
            let files = ui.checkbox(
                &mut n.flag_files,
                "Also write the runtimes' flag files, which clients read when they start",
            );
            if files
                .on_hover_text(
                    "Off: flags change in memory only. Some are read once during start-up, \
                     so they need the file.",
                )
                .changed()
            {
                self.save_settings(&n);
                self.h.send(if n.flag_files && n.auto_apply {
                    Cmd::Apply { manual: false }
                } else {
                    Cmd::ClearFiles
                });
            }
            ui.checkbox(
                &mut n.auto_clear_json,
                "Clear the flag files when the client closes (only without automatic apply)",
            );
            ui.checkbox(&mut n.apply_sound, "Play a sound after Apply");

            section(ui, &v.p, "Holding values");
            ui.radio_value(
                &mut n.enforcement_mode,
                Enforcement::Turbo,
                "Turbo: check without a break, up to 1000 times a second",
            );
            ui.radio_value(
                &mut n.enforcement_mode,
                Enforcement::Watchdog,
                "Watchdog: check at the interval below",
            );
            ui.radio_value(&mut n.enforcement_mode, Enforcement::Off, "Off: write once");
            ui.checkbox(
                &mut n.enforce_all_flags,
                "Turbo covers all flags, not only the dynamic (DF) ones",
            );
            ui.horizontal(|ui| {
                ui.label("Interval");
                ui.add(
                    DragValue::new(&mut n.watchdog_interval)
                        .range(0.5..=600.0)
                        .suffix(" s"),
                );
            });

            section(ui, &v.p, "Kill switch key");
            ui.horizontal(|ui| {
                let label = if n.killswitch_bind.is_empty() {
                    "Choose a key"
                } else {
                    &n.killswitch_bind
                };
                if ui.button(label).clicked() {
                    self.start_capture(None, false);
                }
                if !n.killswitch_bind.is_empty() && ui.button("Remove").clicked() {
                    n.killswitch_bind.clear();
                }
                if !self.h.lock().hotkeys_available {
                    ui.label(
                        RichText::new("Hotkeys need the input group: see the log").color(v.p.warn),
                    );
                }
            });

            section(ui, &v.p, "Client");
            let fps = ui.checkbox(
                &mut n.fps_unlocker_enabled,
                "Raise Roblox's frame cap and lock its settings file",
            );
            if fps
                .on_hover_text("In-game settings are not saved while the file is locked")
                .changed()
            {
                self.save_settings(&n);
                self.h.send(Cmd::FpsUnlock);
            }
            let mut links = n.auto_launch_enabled;
            if ui
                .checkbox(
                    &mut links,
                    "Open Play buttons on roblox.com through Syringe",
                )
                .changed()
            {
                self.h.send(Cmd::Links(links));
            }
            if cfg!(unix) {
                ui.checkbox(
                    &mut n.auto_elevate,
                    "Ask for the administrator password when a client refuses access",
                );
            }

            section(ui, &v.p, "Syringe");
            ui.horizontal(|ui| {
                ui.label("Theme");
                for (theme, name) in [
                    (Theme::Iodine, "Iodine"),
                    (Theme::Nitrile, "Nitrile"),
                    (Theme::Saline, "Saline"),
                ] {
                    ui.selectable_value(&mut n.theme, theme, name);
                }
            });
            ui.checkbox(&mut n.close_to_tray, "Keep running in the tray when closed");
            ui.horizontal(|ui| {
                ui.label("Undo steps");
                ui.add(DragValue::new(&mut n.history_limit).range(0..=200));
                ui.label("Dumps kept");
                ui.add(DragValue::new(&mut n.offset_dump_keep).range(0..=50));
            });
            ui.horizontal(|ui| {
                ui.checkbox(&mut n.auto_update, "Look for a new release at start");
                if ui.button("Check now").clicked() {
                    self.h.send(Cmd::CheckUpdate);
                }
            });
        });
        if n != v.settings {
            self.save_settings(&n);
        }
    }

    fn save_settings(&self, new: &Settings) {
        let mut s = self.h.lock();
        // The worker owns these; a stale copy must not undo its change.
        let old = &s.store.settings;
        s.store.settings = Settings {
            killswitch_active: old.killswitch_active,
            killswitch_prev_enabled: old.killswitch_prev_enabled.clone(),
            auto_launch_enabled: old.auto_launch_enabled,
            previous_handler: old.previous_handler.clone(),
            ..new.clone()
        };
        s.store.save_settings();
    }

    fn log_page(&mut self, ui: &mut Ui, v: &View) {
        let mut s = self.h.lock();
        ui.horizontal(|ui| {
            heading(ui, "Log");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("Copy").clicked() {
                    let lines: Vec<&str> = s.log.iter().map(|l| l.text.as_str()).collect();
                    ui.ctx().copy_text(lines.join("\n"));
                }
                if ui.button("Clear").clicked() {
                    s.log.clear();
                }
            });
        });
        ui.separator();
        // Room for the scroll bar.
        let width = ui.available_width() - 16.0;
        // One text for all lines: laid out once, and only visible rows are drawn.
        let key = (v.revision, width, ui.ctx().pixels_per_point());
        let text = cached(&mut self.log, key, || {
            let mut job = LayoutJob::default();
            job.wrap.max_width = width;
            let format = |font, color| TextFormat {
                line_height: Some(18.0),
                ..TextFormat::simple(font, color)
            };
            for line in &s.log {
                let color = match line.level {
                    Level::Info => v.p.text,
                    Level::Good => v.p.good,
                    Level::Warn => v.p.warn,
                    Level::Bad => v.p.bad,
                };
                let time = local_time(line.time) + "  ";
                job.append(&time, 0.0, format(FontId::monospace(12.5), v.p.dim));
                let font = TextStyle::Body.resolve(ui.style());
                job.append(&line.text, 0.0, format(font.clone(), color));
                job.append("\n", 0.0, format(font, color));
            }
            ui.painter().layout_job(job)
        });
        drop(s);
        ScrollArea::vertical()
            .auto_shrink(false)
            .stick_to_bottom(true)
            .show(ui, |ui| {
                ui.add(Label::new(Arc::clone(&text)).selectable(true));
            });
    }

    // ---- dialogs ----------------------------------------------------------

    fn dialogs(&mut self, ctx: &egui::Context, v: &View) {
        let Some(mut dialog) = self.dialog.take() else {
            return;
        };
        let title = match &dialog {
            Dialog::Bind { .. } => "Press a key",
            Dialog::Cycle { .. } => "Values to step through",
            Dialog::Paste { presets: true, .. } => "Import presets",
            Dialog::Paste { .. } => "Import flags",
            Dialog::SavePreset { .. } => "Save preset",
            Dialog::EditPreset { .. } => "Edit preset",
            Dialog::Merge { .. } => "Merge preset",
            Dialog::History => "History",
            Dialog::Confirm { .. } => "Please confirm",
        };
        // None: stays open. Some(true): confirmed.
        let mut done: Option<bool> = None;
        egui::Window::new(title)
            .collapsible(false)
            .resizable(false)
            .anchor(Align2::CENTER_CENTER, Vec2::ZERO)
            .show(ctx, |ui| {
                ui.set_width(460.0);
                let confirm = match &mut dialog {
                    Dialog::Bind { flag, .. } => {
                        ui.label(flag.as_deref().unwrap_or("Kill switch"));
                        if self.h.lock().hotkeys_available {
                            dim(ui, &v.p, "Press a key or a side mouse button now.");
                        } else {
                            dim(
                                ui,
                                &v.p,
                                "Syringe cannot read keys. Add yourself to the input group.",
                            );
                        }
                        None
                    }
                    Dialog::Cycle { flag, text } => {
                        dim(
                            ui,
                            &v.p,
                            format!("One value per line for {flag}. Empty: flip true and false."),
                        );
                        ui.add(TextEdit::multiline(text).desired_width(f32::INFINITY));
                        Some("Save")
                    }
                    Dialog::Paste { text, .. } => {
                        dim(ui, &v.p, "JSON, a Base64 export, or KEY=VALUE lines.");
                        ScrollArea::vertical().max_height(280.0).show(ui, |ui| {
                            ui.add(
                                TextEdit::multiline(text)
                                    .code_editor()
                                    .desired_rows(12)
                                    .desired_width(f32::INFINITY),
                            );
                        });
                        Some("Import")
                    }
                    Dialog::SavePreset { name } => {
                        ui.add(
                            TextEdit::singleline(name)
                                .hint_text("Name")
                                .desired_width(f32::INFINITY),
                        );
                        Some("Save")
                    }
                    Dialog::EditPreset { name, flags, .. } => {
                        ui.add(TextEdit::singleline(name).desired_width(f32::INFINITY));
                        ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
                            ui.add(
                                TextEdit::multiline(flags)
                                    .code_editor()
                                    .desired_width(f32::INFINITY),
                            );
                        });
                        Some("Save")
                    }
                    Dialog::Merge { merge, take } => {
                        merge_table(ui, &v.p, merge, take);
                        Some("Merge")
                    }
                    Dialog::History => {
                        self.history_list(ui, v, &mut done);
                        None
                    }
                    Dialog::Confirm { question, .. } => {
                        ui.label(question.as_str());
                        Some("Yes")
                    }
                };
                if !self.error.is_empty() {
                    ui.label(RichText::new(&self.error).color(v.p.bad));
                }
                ui.add_space(6.0);
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if let Some(label) = confirm
                            && ui.button(label).clicked()
                        {
                            done = Some(true);
                        }
                        if ui.button("Cancel").clicked() {
                            done = Some(false);
                        }
                    });
                });
            });
        match done {
            None => {
                // A row click may have opened another dialog meanwhile.
                self.dialog.get_or_insert(dialog);
            }
            Some(false) => {
                self.error.clear();
                self.h.lock().capture = Capture::Off;
            }
            Some(true) => {
                self.error.clear();
                if let Err((e, dialog)) = self.finish(dialog, v) {
                    self.error = e;
                    self.dialog = Some(dialog);
                }
            }
        }
    }

    /// Carries out a confirmed dialog; an error gives it back to stay open.
    fn finish(&mut self, dialog: Dialog, v: &View) -> Result<(), (String, Dialog)> {
        match dialog {
            Dialog::Cycle { flag, text } => {
                let states: Vec<String> = text
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .map(String::from)
                    .collect();
                let mut s = self.h.lock();
                if let Some(i) = s.store.find(&flag) {
                    let kind = s.store.flags[i].kind;
                    let bad = states
                        .iter()
                        .find_map(|x| flags::validate(&flag, kind, x).err());
                    if let Some(e) = bad {
                        return Err((e, Dialog::Cycle { flag, text }));
                    }
                    s.store.flags[i].cycle_states = states;
                    s.store.save_flags();
                }
            }
            Dialog::Paste { text, presets } => {
                if let Err(e) = self.import(&text, "Pasted", presets) {
                    return Err((e, Dialog::Paste { text, presets }));
                }
            }
            Dialog::SavePreset { name } => {
                let mut s = self.h.lock();
                let name = if name.trim().is_empty() {
                    "Preset"
                } else {
                    name.trim()
                };
                s.store.add_preset(name, &v.flags);
                s.say(Level::Good, format!("Saved preset \"{name}\""));
            }
            Dialog::EditPreset { id, name, flags } => match flags::import(&flags, &name) {
                Ok(sets) => {
                    let new = sets.into_iter().flat_map(|(_, f)| f).collect();
                    self.edit_preset(&id, |p| {
                        p.name = name;
                        p.flags = new;
                    });
                }
                Err(e) => return Err((e, Dialog::EditPreset { id, name, flags })),
            },
            Dialog::Merge { merge, take } => self.finish_merge(merge, &take),
            Dialog::Confirm { action, .. } => match action {
                Confirmed::ClearFlags => self.remove_where(v, "Before removing all", |_| true),
                Confirmed::ClearHistory => {
                    let mut s = self.h.lock();
                    s.store.history.clear();
                    s.store.save_history();
                }
                Confirmed::DeletePreset(id) => {
                    let mut s = self.h.lock();
                    s.store.presets.retain(|p| p.id != id);
                    s.store.save_presets();
                }
            },
            Dialog::Bind { .. } | Dialog::History => {}
        }
        Ok(())
    }

    fn history_list(&mut self, ui: &mut Ui, v: &View, done: &mut Option<bool>) {
        let p = &v.p;
        let history = v
            .history
            .get_or_init(|| self.h.lock().store.history.clone());
        if history.is_empty() {
            dim(ui, p, "Nothing to undo yet.");
            return;
        }
        // The ages shown grow without any event.
        ui.ctx().request_repaint_after(Duration::from_secs(1));
        ScrollArea::vertical().max_height(320.0).show(ui, |ui| {
            for snap in history {
                ui.horizontal(|ui| {
                    if ui.button("Restore").clicked() {
                        let outgoing = {
                            let mut s = self.h.lock();
                            s.store.snapshot("Before restoring");
                            let old = std::mem::replace(&mut s.store.flags, snap.flags.clone());
                            s.store.save_flags();
                            s.store.not_enabled(old)
                        };
                        self.h.send(Cmd::Revert(outgoing));
                        self.edits.clear();
                        self.changed();
                        *done = Some(false);
                    }
                    ui.label(&snap.action);
                    dim(
                        ui,
                        p,
                        format!("{}, {} flags", ago(snap.timestamp), snap.flags.len()),
                    );
                });
            }
        });
        if ui.button("Clear history…").clicked() {
            self.confirm("Delete all undo steps?", Confirmed::ClearHistory);
        }
    }
}

fn merge_table(ui: &mut Ui, p: &Palette, merge: &Merge, take: &mut [bool]) {
    ui.label(format!(
        "{} new, {} identical, {} differ. Choose per flag:",
        merge.added.len(),
        merge.identical,
        merge.conflicts.len()
    ));
    ui.horizontal(|ui| {
        if ui.button("Preset for all").clicked() {
            take.fill(true);
        }
        if ui.button("Mine for all").clicked() {
            take.fill(false);
        }
    });
    let show = |f: &Flag| {
        let mut text = f.value.clone();
        if !f.enabled {
            text += " (off)";
        }
        for key in [&f.bind, &f.unapply_bind] {
            if !key.is_empty() {
                text += &format!(" [{key}]");
            }
        }
        text
    };
    ScrollArea::vertical().max_height(300.0).show(ui, |ui| {
        for (c, take) in merge.conflicts.iter().zip(take) {
            ui.label(mono(&c.current.name));
            ui.horizontal(|ui| {
                ui.radio_value(take, true, mono(&show(&c.incoming)));
                dim(ui, p, "preset");
                ui.radio_value(take, false, mono(&show(&c.current)));
                dim(ui, p, "mine");
            });
        }
    });
}

fn ago(time: f64) -> String {
    let secs = (crate::store::now() - time).max(0.0) as u64;
    match secs {
        0..=59 => format!("{secs} s ago"),
        60..=3599 => format!("{} min ago", secs / 60),
        3600..=86399 => format!("{} h ago", secs / 3600),
        _ => format!("{} days ago", secs / 86400),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::Engine;
    use crate::store::Store;
    use egui::{Event, Modifiers, PointerButton, RawInput, Shape};

    /// Runs the pages without a window and clicks on what they show.
    struct Screen {
        app: App,
        ctx: egui::Context,
        texts: Vec<(String, Pos2)>,
        _engine: Engine,
    }

    impl Screen {
        fn open(name: &str) -> Screen {
            let dir = std::env::temp_dir().join(format!("syringe-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            // The engine never runs, so nothing outside `dir` is touched.
            let (h, engine) = Engine::new(Store::open(dir), vec![]);
            let ctx = egui::Context::default();
            let mut s = Screen {
                app: App::new(h, ctx.clone()),
                ctx,
                texts: vec![],
                _engine: engine,
            };
            s.settle();
            s
        }

        fn frame(&mut self, events: Vec<Event>) {
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1060.0, 700.0))),
                events,
                ..Default::default()
            };
            let app = &mut self.app;
            let mut out = self.ctx.run_ui(input, |ui| app.draw(ui));
            out.textures_delta.clear();
            self.texts.clear();
            for clipped in &out.shapes {
                collect(&clipped.shape, &mut self.texts);
            }
        }

        fn settle(&mut self) {
            for _ in 0..3 {
                self.frame(vec![]);
            }
        }

        fn shows(&self, text: &str) -> bool {
            self.texts.iter().any(|(t, _)| t == text)
        }

        /// The last match is the topmost: menus and dialogs come last.
        fn click(&mut self, text: &str) {
            let found = self.texts.iter().rev().find(|(t, _)| t == text);
            let Some((_, pos)) = found else {
                panic!("{text:?} is not on screen: {:?}", self.texts);
            };
            let pos = *pos;
            let button = |pressed| Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: Modifiers::NONE,
            };
            self.frame(vec![Event::PointerMoved(pos)]);
            self.frame(vec![button(true)]);
            self.frame(vec![button(false)]);
            self.settle();
        }

        fn type_in(&mut self, field: &str, text: &str) {
            self.click(field);
            self.frame(vec![Event::Text(text.into())]);
            self.settle();
        }

        fn flags(&self) -> Vec<(String, String, bool)> {
            let s = self.app.h.lock();
            let flags = s.store.flags.iter();
            flags
                .map(|f| (f.name.clone(), f.value.clone(), f.enabled))
                .collect()
        }
    }

    fn collect(shape: &Shape, texts: &mut Vec<(String, Pos2)>) {
        match shape {
            Shape::Text(t) => texts.push((
                t.galley.text().to_string(),
                t.visual_bounding_rect().center(),
            )),
            Shape::Vec(v) => v.iter().for_each(|s| collect(s, texts)),
            _ => {}
        }
    }

    #[test]
    fn edits_through_the_window() {
        let mut s = Screen::open("gui");
        s.type_in("Flag name, e.g. DFIntExample", "DFIntOne");
        s.type_in("Value", "5");
        s.click("Add");
        s.type_in("Flag name, e.g. DFIntExample", "FFlagTwo");
        s.type_in("Value", "true");
        s.click("Add");
        let both = vec![
            ("DFIntOne".to_string(), "5".to_string(), true),
            ("FFlagTwo".to_string(), "true".to_string(), true),
        ];
        assert_eq!(s.flags(), both);

        // A bad value is refused with a reason.
        s.type_in("Flag name, e.g. DFIntExample", "DFIntBad");
        s.type_in("Value", "abc");
        s.click("Add");
        assert_eq!(s.flags(), both);
        assert!(!s.app.error.is_empty());

        // Save as preset, empty the list, bring the preset back.
        s.click("Save as preset");
        s.type_in("Name", "Mine");
        s.click("Save");
        assert_eq!(s.app.h.lock().store.presets[0].name, "Mine");
        s.click("More");
        s.click("Remove all flags…");
        s.click("Cancel");
        assert_eq!(s.flags(), both);
        s.click("More");
        s.click("Remove all flags…");
        s.click("Yes");
        assert_eq!(s.flags(), []);
        s.click("Presets");
        s.click("Use");
        assert_eq!(s.flags(), both);

        // Merge with one changed value and keep mine.
        s.app.set_value("DFIntOne", "9");
        s.settle();
        s.click("Presets");
        s.click("Merge");
        s.click("Mine for all");
        s.click("Merge");
        assert_eq!(s.flags()[0].1, "9");

        // Undo goes back to an older list.
        s.click("More");
        s.click("Undo and history…");
        s.click("Restore");
        assert_ne!(s.flags(), both);

        s.click("Presets");
        s.click("…");
        s.click("Delete…");
        s.click("Yes");
        assert!(s.app.h.lock().store.presets.is_empty());
    }

    #[test]
    fn controls_sit_on_the_right() {
        let mut s = Screen::open("layout");
        for (name, value) in [("DFIntOne", "5"), ("DFIntWithAMuchLongerName", "7")] {
            s.type_in("Flag name, e.g. DFIntExample", name);
            s.type_in("Value", value);
            s.click("Add");
        }
        s.app.h.lock().store.flags[0].bind = "A key with a very long name".into();
        s.settle();
        let x = |s: &Screen, text: &str| -> Vec<f32> {
            let found = s.texts.iter().filter(|(t, _)| t == text);
            found.map(|(_, pos)| pos.x).collect()
        };
        let menus = x(&s, "…");
        assert_eq!(menus.len(), 2);
        assert!(menus.iter().all(|x| *x > 1000.0), "{menus:?}");
        assert!((x(&s, "5")[0] - x(&s, "7")[0]).abs() < 1.0);

        s.click("More");
        s.click("Remove all flags…");
        let (cancel, yes) = (x(&s, "Cancel")[0], x(&s, "Yes")[0]);
        // The window is 460 wide around the middle at 530.
        assert!(530.0 < cancel && cancel < yes && yes > 700.0);
    }

    #[test]
    fn every_page_draws() {
        let mut s = Screen::open("pages");
        s.click("Catalog");
        s.type_in("Search", "DebugSkyGray");
        s.click("FFlagDebugSkyGray");
        s.click("Add 1 selected");
        // Off until the user has chosen a value.
        let name = "FFlagDebugSkyGray".to_string();
        assert_eq!(s.flags(), [(name, "false".to_string(), false)]);
        for page in ["Dumper", "Runtimes", "Log"] {
            s.click(page);
            assert!(s.texts.iter().filter(|(t, _)| t == page).count() == 2);
        }
        // Showing a page is no change, or the window would redraw forever.
        for page in ["Flags", "Catalog", "Presets", "Dumper", "Runtimes", "Log"] {
            s.click(page);
            let before = s.app.h.revision();
            s.settle();
            assert_eq!(s.app.h.revision(), before, "{page}");
        }
        // A change by another thread does redraw it.
        assert!(!s.ctx.has_requested_repaint());
        let h = s.app.h.clone();
        let other = std::thread::spawn(move || h.lock().say(Level::Info, "news"));
        other.join().unwrap();
        assert!(s.ctx.has_requested_repaint());
        s.click("Settings");
        s.click("Saline");
        assert_eq!(s.app.h.lock().store.settings.theme, Theme::Saline);
        s.click("Choose a key");
        assert!(s.shows("Press a key"));
        assert!(s.app.h.lock().capture == Capture::Waiting);
        s.click("Cancel");
        assert!(s.app.h.lock().capture == Capture::Off);
    }
}
