//! Start window (double-click): devices on the network, scan button, connect by IP,
//! share this computer, keyboard setting.
//!
//! winit allows one event loop per process, so the viewer and the host run as child
//! processes (`pvnc view …`, `pvnc host …`) of this window.

use std::io::{BufRead, BufReader, Read};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use eframe::egui;
use pvnc_discovery::{DiscoveredHost, Net};
use pvnc_net::{PeerKey, fingerprint};

use crate::Ctx;
use crate::settings::{Keyboard, Settings};

pub fn run(rt: tokio::runtime::Runtime, ctx: Ctx) -> Result<()> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("PVNC")
            .with_inner_size([560.0, 640.0])
            .with_min_inner_size([420.0, 420.0]),
        ..Default::default()
    };
    let app = App::new(rt, ctx);
    eframe::run_native(
        "PVNC",
        options,
        Box::new(|cc| {
            cc.egui_ctx.set_visuals(egui::Visuals::dark());
            let mut app = app;
            app.start_scan(&cc.egui_ctx);
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("Fenster konnte nicht geöffnet werden: {e}"))
}

#[derive(Clone)]
struct Entry {
    name: String,
    /// Address to connect or pair with.
    addr: Option<String>,
    key: Option<PeerKey>,
    paired: bool,
    online: bool,
}

/// Output of a child process, collected by a reader thread.
#[derive(Default)]
struct Output {
    lines: Vec<String>,
}

struct Proc {
    label: String,
    child: Child,
    out: Arc<Mutex<Output>>,
}

impl Proc {
    fn spawn(exe: &PathBuf, args: &[String], label: String, ctx: &egui::Context) -> Result<Self> {
        let mut cmd = Command::new(exe);
        cmd.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // Plain text in the log, no ANSI colors.
            .env("NO_COLOR", "1");
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            const CREATE_NO_WINDOW: u32 = 0x0800_0000;
            cmd.creation_flags(CREATE_NO_WINDOW);
        }
        let mut child = cmd.spawn()?;
        let out = Arc::new(Mutex::new(Output::default()));
        if let Some(s) = child.stdout.take() {
            collect(s, out.clone(), ctx.clone());
        }
        if let Some(s) = child.stderr.take() {
            collect(s, out.clone(), ctx.clone());
        }
        Ok(Self { label, child, out })
    }

    fn running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    fn last_lines(&self, n: usize) -> Vec<String> {
        let out = self.out.lock().unwrap();
        out.lines[out.lines.len().saturating_sub(n)..].to_vec()
    }
}

fn collect(stream: impl Read + Send + 'static, out: Arc<Mutex<Output>>, ctx: egui::Context) {
    std::thread::spawn(move || {
        for line in BufReader::new(stream).lines().map_while(Result::ok) {
            let line = strip_log_prefix(&line);
            if line.trim().is_empty() {
                continue;
            }
            let mut o = out.lock().unwrap();
            o.lines.push(line);
            if o.lines.len() > 200 {
                o.lines.remove(0);
            }
            drop(o);
            ctx.request_repaint();
        }
    });
}

/// "2026-…Z  INFO pvnc_cli::host: text" -> "text"
fn strip_log_prefix(line: &str) -> String {
    let is_log = line.len() > 30 && line.as_bytes()[4] == b'-' && line.contains("Z ");
    if is_log && let Some((_, msg)) = line.split_once(": ") {
        return msg.to_owned();
    }
    line.to_owned()
}

struct PairPrompt {
    addr: String,
    label: String,
    code: String,
    busy: Option<Receiver<Result<String>>>,
    error: Option<String>,
}

struct App {
    rt: tokio::runtime::Runtime,
    ctx: Arc<Ctx>,
    exe: PathBuf,
    me: PeerKey,
    settings: Settings,
    found: Vec<DiscoveredHost>,
    scan: Option<Receiver<Vec<DiscoveredHost>>>,
    ip: String,
    net_input: String,
    net_error: Option<String>,
    pair: Option<PairPrompt>,
    host: Option<Proc>,
    viewers: Vec<Proc>,
    /// Last error of an ended viewer.
    message: Option<String>,
}

impl App {
    fn new(rt: tokio::runtime::Runtime, ctx: Ctx) -> Self {
        let settings = Settings::load(&ctx.dir);
        Self {
            rt,
            exe: std::env::current_exe().unwrap_or_else(|_| PathBuf::from("pvnc")),
            me: ctx.identity.public_key(),
            ctx: Arc::new(ctx),
            settings,
            found: Vec::new(),
            scan: None,
            ip: String::new(),
            net_input: String::new(),
            net_error: None,
            pair: None,
            host: None,
            viewers: Vec::new(),
            message: None,
        }
    }

    fn base_args(&self) -> Vec<String> {
        vec![
            "--config".into(),
            self.ctx.dir.to_string_lossy().into_owned(),
            "--name".into(),
            self.ctx.name.clone(),
        ]
    }

    fn nets(&self) -> Vec<Net> {
        self.settings
            .scan_nets
            .iter()
            .filter_map(|n| n.parse().ok())
            .collect()
    }

    fn start_scan(&mut self, ui_ctx: &egui::Context) {
        if self.scan.is_some() {
            return;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let nets = self.nets();
        let repaint = ui_ctx.clone();
        std::thread::spawn(move || {
            let hosts =
                pvnc_discovery::scan(Duration::from_millis(2500), &nets).unwrap_or_default();
            let _ = tx.send(hosts);
            repaint.request_repaint();
        });
        self.scan = Some(rx);
    }

    /// Found hosts plus paired devices that did not answer.
    fn entries(&self) -> Vec<Entry> {
        let mut list: Vec<Entry> = Vec::new();
        for h in self.found.iter().filter(|h| h.key != self.me) {
            let known = self.ctx.trust.get(&h.key);
            list.push(Entry {
                name: known
                    .as_ref()
                    .map_or_else(|| h.name.clone(), |d| d.name.clone()),
                addr: h.addrs.first().map(|a| a.to_string()),
                key: Some(h.key),
                paired: known.is_some(),
                online: true,
            });
        }
        for d in self.ctx.trust.list() {
            if !list.iter().any(|e| e.paired && e.name == d.name) {
                list.push(Entry {
                    name: d.name.clone(),
                    addr: d.last_addr.clone(),
                    key: None,
                    paired: true,
                    online: false,
                });
            }
        }
        list.sort_by(|a, b| b.online.cmp(&a.online).then(a.name.cmp(&b.name)));
        list
    }

    fn connect(&mut self, e: &Entry, ui_ctx: &egui::Context) {
        if e.paired {
            self.open_viewer(&e.name, ui_ctx);
        } else if let Some(addr) = &e.addr {
            self.ask_pairing(addr.clone(), e.name.clone());
        }
    }

    fn connect_ip(&mut self, ui_ctx: &egui::Context) {
        let ip = self.ip.trim().to_owned();
        if ip.is_empty() {
            return;
        }
        // Already paired with the device at this address?
        let host = ip.split(':').next().unwrap_or(&ip).to_owned();
        let known = self.ctx.trust.list().into_iter().find(|d| {
            d.last_addr
                .as_deref()
                .is_some_and(|a| a.split(':').next() == Some(host.as_str()))
        });
        match known {
            Some(d) => self.open_viewer(&d.name, ui_ctx),
            None => self.ask_pairing(ip.clone(), ip),
        }
    }

    fn ask_pairing(&mut self, addr: String, label: String) {
        self.pair = Some(PairPrompt {
            addr,
            label,
            code: String::new(),
            busy: None,
            error: None,
        });
    }

    fn open_viewer(&mut self, name: &str, ui_ctx: &egui::Context) {
        let mut args = self.base_args();
        args.extend(["view".into(), name.to_owned()]);
        match Proc::spawn(&self.exe, &args, name.to_owned(), ui_ctx) {
            Ok(p) => {
                self.message = None;
                self.viewers.push(p);
            }
            Err(e) => self.message = Some(format!("Viewer startet nicht: {e:#}")),
        }
    }

    fn toggle_host(&mut self, ui_ctx: &egui::Context) {
        if let Some(mut h) = self.host.take() {
            let _ = h.child.kill();
            let _ = h.child.wait();
            return;
        }
        let mut args = self.base_args();
        args.extend(["host".into(), "--pair".into()]);
        match Proc::spawn(&self.exe, &args, "Host".into(), ui_ctx) {
            Ok(p) => self.host = Some(p),
            Err(e) => self.message = Some(format!("Freigabe startet nicht: {e:#}")),
        }
    }

    fn poll(&mut self, ui_ctx: &egui::Context) {
        if let Some(rx) = &self.scan {
            match rx.try_recv() {
                Ok(hosts) => {
                    self.found = hosts;
                    self.scan = None;
                }
                Err(TryRecvError::Disconnected) => self.scan = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        // Ended viewers: keep the error, if any.
        let mut ended = Vec::new();
        self.viewers.retain_mut(|v| {
            if v.running() {
                return true;
            }
            let failed = v
                .child
                .try_wait()
                .ok()
                .flatten()
                .is_some_and(|s| !s.success());
            if failed {
                ended.push(format!("{}: {}", v.label, v.last_lines(1).join(" ")));
            }
            false
        });
        if let Some(m) = ended.pop() {
            self.message = Some(m);
        }
        if let Some(h) = &mut self.host
            && !h.running()
        {
            let last = h.last_lines(1).join(" ");
            self.message = Some(format!("Freigabe beendet: {last}"));
            self.host = None;
        }
        let mut paired = None;
        if let Some(p) = &mut self.pair
            && let Some(rx) = &p.busy
        {
            match rx.try_recv() {
                Ok(Ok(name)) => paired = Some(name),
                Ok(Err(e)) => {
                    p.error = Some(format!("{e:#}"));
                    p.busy = None;
                }
                Err(TryRecvError::Disconnected) => p.busy = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(name) = paired {
            self.pair = None;
            self.open_viewer(&name, ui_ctx);
        }
        // Child output and scans arrive from other threads; poll the processes now and then.
        if !self.viewers.is_empty() || self.host.is_some() {
            ui_ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    fn pair_dialog(&mut self, ui_ctx: &egui::Context) {
        let Some(p) = &mut self.pair else { return };
        let mut close = false;
        let mut submit = false;
        egui::Modal::new(egui::Id::unique("pvnc-pair")).show(ui_ctx, |ui| {
            ui.set_width(340.0);
            ui.heading(format!("Mit „{}“ koppeln", p.label));
            ui.label(
                "Auf dem anderen Rechner muss die Freigabe laufen. Gib den 6-stelligen \
                 Code ein, der dort angezeigt wird.",
            );
            ui.add_space(8.0);
            let edit = ui.add(
                egui::TextEdit::singleline(&mut p.code)
                    .hint_text("123 456")
                    .font(egui::TextStyle::Heading)
                    .desired_width(160.0),
            );
            if p.busy.is_none() {
                edit.request_focus();
            }
            if edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                submit = true;
            }
            if let Some(e) = &p.error {
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if p.busy.is_some() {
                    ui.spinner();
                    ui.label("Kopple …");
                } else if ui.button("Koppeln").clicked() {
                    submit = true;
                }
                if ui.button("Abbrechen").clicked() {
                    close = true;
                }
            });
        });
        if submit && p.busy.is_none() {
            let (tx, rx) = std::sync::mpsc::channel();
            let (ctx, addr, code) = (self.ctx.clone(), p.addr.clone(), p.code.clone());
            let repaint = ui_ctx.clone();
            self.rt.spawn(async move {
                let _ = tx.send(crate::pair(&ctx, &addr, &code).await);
                repaint.request_repaint();
            });
            p.busy = Some(rx);
            p.error = None;
        }
        if close {
            self.pair = None;
        }
    }
}

impl Drop for App {
    fn drop(&mut self) {
        // A share must never outlive its window.
        if let Some(h) = &mut self.host {
            let _ = h.child.kill();
            let _ = h.child.wait();
        }
    }
}

impl eframe::App for App {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        let ui_ctx = ui.ctx().clone();
        self.poll(&ui_ctx);
        egui::CentralPanel::default_margins().show(ui, |ui| {
            egui::ScrollArea::vertical().show(ui, |ui| self.content(ui, &ui_ctx));
        });
        self.pair_dialog(&ui_ctx);
    }
}

impl App {
    fn content(&mut self, ui: &mut egui::Ui, ui_ctx: &egui::Context) {
        ui.label(egui::RichText::new("PVNC").size(26.0).strong());
        ui.label(
            egui::RichText::new(format!(
                "Dieses Gerät: {}  ·  {}",
                self.ctx.name,
                fingerprint(&self.me)
            ))
            .weak(),
        );
        ui.add_space(12.0);

        // Devices
        ui.horizontal(|ui| {
            ui.strong("Geräte im Netzwerk");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let scanning = self.scan.is_some();
                if ui
                    .add_enabled(!scanning, egui::Button::new("Netzwerk scannen"))
                    .clicked()
                {
                    self.start_scan(ui_ctx);
                }
                if scanning {
                    ui.spinner();
                }
            });
        });
        ui.separator();
        let entries = self.entries();
        if entries.is_empty() {
            ui.label(if self.scan.is_some() {
                "Suche läuft …"
            } else {
                "Kein PVNC-Gerät gefunden. Läuft auf dem anderen Rechner die Freigabe?"
            });
        }
        for e in &entries {
            ui.horizontal(|ui| {
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(12.0, 12.0), egui::Sense::hover());
                let color = if e.online {
                    egui::Color32::from_rgb(0x3d, 0xd6, 0x8c)
                } else {
                    ui.visuals().weak_text_color()
                };
                ui.painter().circle_filled(rect.center(), 5.0, color);
                ui.vertical(|ui| {
                    ui.strong(&e.name);
                    let state = match (e.paired, e.online) {
                        (true, true) => "gekoppelt",
                        (true, false) => "gekoppelt, nicht gefunden",
                        (false, _) => "neu",
                    };
                    let addr = e.addr.as_deref().unwrap_or("");
                    ui.label(egui::RichText::new(format!("{addr}  ·  {state}")).weak());
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let label = if e.paired { "Verbinden" } else { "Koppeln" };
                    if ui
                        .add_enabled(e.addr.is_some() || e.paired, egui::Button::new(label))
                        .clicked()
                    {
                        self.connect(e, ui_ctx);
                    }
                    if let Some(k) = e.key {
                        ui.label(egui::RichText::new(fingerprint(&k)).weak().small());
                    }
                });
            });
        }
        ui.add_space(12.0);

        // Manual IP
        ui.strong("Per IP-Adresse verbinden");
        ui.horizontal(|ui| {
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.ip)
                    .hint_text("192.168.1.20")
                    .desired_width(220.0),
            );
            let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
            if ui.button("Verbinden").clicked() || enter {
                self.connect_ip(ui_ctx);
            }
        });
        ui.add_space(12.0);

        // Other networks (VLANs)
        egui::CollapsingHeader::new("Weitere Netze scannen (VLANs)")
            .default_open(!self.settings.scan_nets.is_empty())
            .show(ui, |ui| {
                ui.label(
                    egui::RichText::new(
                        "Netze hinter dem Router, z. B. 192.168.20.0/24. Zwischen den Netzen \
                         müssen UDP 47500 und 47501 erlaubt sein.",
                    )
                    .weak(),
                );
                let mut remove = None;
                for (i, n) in self.settings.scan_nets.iter().enumerate() {
                    ui.horizontal(|ui| {
                        ui.monospace(n);
                        if ui.small_button("Entfernen").clicked() {
                            remove = Some(i);
                        }
                    });
                }
                if let Some(i) = remove {
                    self.settings.scan_nets.remove(i);
                    let _ = self.settings.save(&self.ctx.dir);
                }
                ui.horizontal(|ui| {
                    let edit = ui.add(
                        egui::TextEdit::singleline(&mut self.net_input)
                            .hint_text("192.168.20.0/24")
                            .desired_width(220.0),
                    );
                    let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                    if ui.button("Hinzufügen").clicked() || enter {
                        match self.net_input.parse::<Net>() {
                            Ok(n) => {
                                let s = n.to_string();
                                if !self.settings.scan_nets.contains(&s) {
                                    self.settings.scan_nets.push(s);
                                    let _ = self.settings.save(&self.ctx.dir);
                                }
                                self.net_input.clear();
                                self.net_error = None;
                                self.start_scan(ui_ctx);
                            }
                            Err(e) => self.net_error = Some(format!("{e:#}")),
                        }
                    }
                });
                if let Some(e) = &self.net_error {
                    ui.colored_label(ui.visuals().error_fg_color, e);
                }
            });
        ui.add_space(12.0);

        // Share this computer
        ui.strong("Diesen Rechner freigeben");
        let sharing = self.host.is_some();
        ui.horizontal(|ui| {
            let label = if sharing {
                "Freigabe beenden"
            } else {
                "Freigabe starten"
            };
            if ui.button(label).clicked() {
                self.toggle_host(ui_ctx);
            }
            if sharing {
                ui.label("Andere Geräte können sich jetzt verbinden.");
            }
        });
        if let Some(h) = &self.host {
            let lines = h.last_lines(12);
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.set_width(ui.available_width());
                for l in lines {
                    ui.monospace(l);
                }
            });
        }
        ui.add_space(12.0);

        // Keyboard
        ui.strong("Tastatur");
        let mut kb = self.settings.keyboard;
        ui.radio_value(&mut kb, Keyboard::Text, Keyboard::Text.describe());
        ui.radio_value(&mut kb, Keyboard::Scancode, Keyboard::Scancode.describe());
        if kb != self.settings.keyboard {
            self.settings.keyboard = kb;
            let _ = self.settings.save(&self.ctx.dir);
        }

        if !self.viewers.is_empty() {
            ui.add_space(12.0);
            let names: Vec<_> = self.viewers.iter().map(|v| v.label.as_str()).collect();
            ui.label(format!("Offene Verbindungen: {}", names.join(", ")));
        }
        if let Some(m) = &self.message {
            ui.add_space(8.0);
            ui.colored_label(ui.visuals().warn_fg_color, m);
        }
    }
}
