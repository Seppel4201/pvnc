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
            app.repaint = cc.egui_ctx.clone();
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

/// A pairing request shown by the host child process.
#[derive(Clone)]
struct HostRequest {
    name: String,
    code: String,
    fingerprint: String,
    addr: String,
}

/// Output of a child process, collected by a reader thread.
#[derive(Default)]
struct Output {
    lines: Vec<String>,
    request: Option<HostRequest>,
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
            // The host reads answers to pairing requests from stdin.
            .stdin(Stdio::piped())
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

    fn request(&self) -> Option<HostRequest> {
        self.out.lock().unwrap().request.clone()
    }

    fn answer(&mut self, yes: bool) {
        use std::io::Write;
        self.out.lock().unwrap().request = None;
        if let Some(stdin) = self.child.stdin.as_mut() {
            let _ = writeln!(stdin, "{}", if yes { "j" } else { "n" });
            let _ = stdin.flush();
        }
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
            if let Some(rest) = line.strip_prefix(crate::host::REQUEST_TAG) {
                let f: Vec<&str> = rest.trim_start_matches('\t').split('\t').collect();
                if let [name, code, fingerprint, addr] = f[..] {
                    o.request = Some(HostRequest {
                        name: name.into(),
                        code: code.into(),
                        fingerprint: fingerprint.into(),
                        addr: addr.into(),
                    });
                }
                drop(o);
                ctx.request_repaint();
                continue;
            }
            if line.starts_with(crate::host::REQUEST_DONE_TAG) {
                o.request = None;
                drop(o);
                ctx.request_repaint();
                continue;
            }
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

/// Viewer side of pairing by confirmation.
struct PairPrompt {
    label: String,
    /// Number and host name, once the exchange got that far.
    code: Option<(String, String)>,
    /// The person's answer to "same number on the other computer?".
    answer: Option<tokio::sync::oneshot::Sender<bool>>,
    confirmed: bool,
    codes: Receiver<(String, String)>,
    result: Receiver<Result<String>>,
    error: Option<String>,
}

struct App {
    rt: tokio::runtime::Runtime,
    /// Set once the window exists; lets background tasks wake the UI.
    repaint: egui::Context,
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
            repaint: egui::Context::default(),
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
        let (code_tx, codes) = std::sync::mpsc::channel();
        let (answer_tx, answer_rx) = tokio::sync::oneshot::channel::<bool>();
        let (result_tx, result) = std::sync::mpsc::channel();
        let ctx = self.ctx.clone();
        let repaint = self.repaint.clone();
        self.rt.spawn(async move {
            let r2 = repaint.clone();
            let res = crate::pair_confirm(&ctx, &addr, move |code, host| async move {
                let _ = code_tx.send((code.to_string(), host));
                r2.request_repaint();
                answer_rx.await.unwrap_or(false)
            })
            .await;
            let _ = result_tx.send(res);
            repaint.request_repaint();
        });
        self.pair = Some(PairPrompt {
            label,
            code: None,
            answer: Some(answer_tx),
            confirmed: false,
            codes,
            result,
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
        args.extend(["host".into()]);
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
        if let Some(p) = &mut self.pair {
            if let Ok(c) = p.codes.try_recv() {
                p.code = Some(c);
            }
            match p.result.try_recv() {
                Ok(Ok(name)) => paired = Some(name),
                Ok(Err(e)) => p.error = Some(format!("{e:#}")),
                Err(_) => {}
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
        egui::Modal::new(egui::Id::unique("pvnc-pair")).show(ui_ctx, |ui| {
            ui.set_width(360.0);
            ui.label(
                egui::RichText::new(format!("Mit „{}“ koppeln", p.label))
                    .size(18.0)
                    .strong(),
            );
            ui.add_space(8.0);
            if let Some(e) = &p.error {
                ui.colored_label(ui.visuals().error_fg_color, e);
                ui.add_space(8.0);
                if ui.button("Schließen").clicked() {
                    close = true;
                }
                return;
            }
            match &p.code {
                None => {
                    ui.horizontal(|ui| {
                        ui.spinner();
                        ui.label("Frage den anderen Rechner an …");
                    });
                }
                Some((code, host)) => {
                    ui.label(format!(
                        "Auf „{host}“ erscheint jetzt eine Anfrage. Dort muss dieser Code stehen:"
                    ));
                    ui.add_space(6.0);
                    ui.vertical_centered(|ui| {
                        ui.label(egui::RichText::new(code).size(34.0).strong().monospace());
                    });
                    ui.add_space(6.0);
                    if p.confirmed {
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label("Warte auf „Erlauben“ am anderen Rechner …");
                        });
                    } else {
                        ui.horizontal(|ui| {
                            if ui.button("Code stimmt überein").clicked() {
                                if let Some(tx) = p.answer.take() {
                                    let _ = tx.send(true);
                                }
                                p.confirmed = true;
                            }
                            if ui.button("Abweichend, abbrechen").clicked() {
                                close = true;
                            }
                        });
                    }
                }
            }
            if p.code.is_none() || p.confirmed {
                ui.add_space(8.0);
                if ui.button("Abbrechen").clicked() {
                    close = true;
                }
            }
        });
        if close {
            if let Some(tx) = p.answer.take() {
                let _ = tx.send(false);
            }
            self.pair = None;
        }
    }

    /// The person at this computer decides about a pairing request.
    fn host_request_dialog(&mut self, ui_ctx: &egui::Context) {
        let Some(h) = &mut self.host else { return };
        let Some(req) = h.request() else { return };
        let mut answer = None;
        egui::Modal::new(egui::Id::unique("pvnc-request")).show(ui_ctx, |ui| {
            ui.set_width(380.0);
            ui.label(
                egui::RichText::new("Verbindungsanfrage")
                    .size(18.0)
                    .strong(),
            );
            ui.add_space(6.0);
            ui.label(format!(
                "„{}“ ({}) möchte diesen Rechner sehen und steuern.",
                req.name, req.addr
            ));
            ui.label(egui::RichText::new(format!("Gerät {}", req.fingerprint)).weak());
            ui.add_space(6.0);
            ui.label("Erlaube nur, wenn auf dem anderen Gerät derselbe Code steht:");
            ui.vertical_centered(|ui| {
                ui.label(
                    egui::RichText::new(&req.code)
                        .size(34.0)
                        .strong()
                        .monospace(),
                );
            });
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                if ui.button("Erlauben").clicked() {
                    answer = Some(true);
                }
                if ui.button("Ablehnen").clicked() {
                    answer = Some(false);
                }
            });
        });
        if let Some(yes) = answer {
            h.answer(yes);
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
        self.host_request_dialog(&ui_ctx);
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
                    let label = "Verbinden";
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
                ui.label("Neue Geräte fragen hier an, du bestätigst.");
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
