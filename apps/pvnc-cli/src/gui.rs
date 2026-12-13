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
            if std::env::var_os(RESUME_HOST_ENV).is_some() {
                app.toggle_host(&cc.egui_ctx);
            }
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| anyhow::anyhow!("Fenster konnte nicht geöffnet werden: {e}"))
}

/// Set when the window restarts after an update: start sharing right away.
const RESUME_HOST_ENV: &str = "PVNC_RESUME_HOST";

/// Start the (updated) program again with the same arguments and end this one.
fn restart_window() -> ! {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if let Ok(exe) = std::env::current_exe() {
        let _ = Command::new(exe)
            .args(&args)
            .env(RESUME_HOST_ENV, "1")
            .spawn();
    }
    std::process::exit(0)
}

#[derive(Clone)]
struct Entry {
    name: String,
    /// Address to connect or log in to.
    addr: Option<String>,
    key: Option<PeerKey>,
    /// We logged in to this host before.
    known: bool,
    /// "Stay logged in" was ticked: connect without asking.
    stays: bool,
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
            .env("NO_COLOR", "1")
            // An updated host leaves the restart to us.
            .env(crate::host::GUI_CHILD_ENV, "1");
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

/// Login dialog for a host (account of the host computer).
struct LoginPrompt {
    label: String,
    addr: String,
    /// Key the host is known by; the password goes to no other.
    key: Option<PeerKey>,
    /// Show the fingerprint: first login to this host.
    first_time: bool,
    user: String,
    password: String,
    keep: bool,
    focus: bool,
    busy: Option<Receiver<Result<String>>>,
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
    login: Option<LoginPrompt>,
    install_os: crate::install::TargetOs,
    install_share: bool,
    copied: bool,
    /// Account name of this computer, shown as a hint while sharing.
    host_user: Option<String>,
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
            login: None,
            install_os: crate::install::TargetOs::Windows,
            install_share: true,
            copied: false,
            host_user: pvnc_auth::current_user(),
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

    /// Found hosts plus known hosts that did not answer.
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
                known: known.is_some(),
                stays: known.as_ref().is_some_and(|d| !d.login_each_time),
                online: true,
            });
        }
        for d in self.ctx.trust.list() {
            if !list.iter().any(|e| e.known && e.name == d.name) {
                list.push(Entry {
                    name: d.name.clone(),
                    addr: d.last_addr.clone(),
                    key: d.key(),
                    known: true,
                    stays: !d.login_each_time,
                    online: false,
                });
            }
        }
        list.sort_by(|a, b| b.online.cmp(&a.online).then(a.name.cmp(&b.name)));
        list
    }

    fn connect(&mut self, e: &Entry, ui_ctx: &egui::Context) {
        if e.known && e.stays {
            self.open_viewer(&e.name, ui_ctx);
        } else if let Some(addr) = &e.addr {
            self.ask_login(addr.clone(), e.name.clone(), e.key, !e.known);
        }
    }

    fn connect_ip(&mut self, ui_ctx: &egui::Context) {
        let ip = self.ip.trim().to_owned();
        if ip.is_empty() {
            return;
        }
        // Logged in to the device at this address before?
        match crate::known_device(&self.ctx, &ip) {
            Some(d) if !d.login_each_time => self.open_viewer(&d.name, ui_ctx),
            Some(d) => {
                let addr = d.last_addr.clone().unwrap_or(ip);
                self.ask_login(addr, d.name.clone(), d.key(), false);
            }
            None => self.ask_login(ip.clone(), ip, None, true),
        }
    }

    fn ask_login(&mut self, addr: String, label: String, key: Option<PeerKey>, first_time: bool) {
        let user = key
            .and_then(|k| self.ctx.trust.get(&k))
            .and_then(|d| d.user)
            .unwrap_or_default();
        self.login = Some(LoginPrompt {
            label,
            addr,
            key,
            first_time,
            user,
            password: String::new(),
            keep: false,
            focus: true,
            busy: None,
            error: None,
        });
    }

    fn submit_login(&mut self) {
        let Some(p) = &mut self.login else { return };
        let (tx, rx) = std::sync::mpsc::channel();
        let ctx = self.ctx.clone();
        let repaint = self.repaint.clone();
        let (addr, key, user, keep) = (p.addr.clone(), p.key, p.user.trim().to_owned(), p.keep);
        let mut password = std::mem::take(&mut p.password);
        self.rt.spawn(async move {
            let res = crate::login_to(&ctx, &addr, key, &user, &password, keep).await;
            // SAFETY: zero bytes are valid UTF-8.
            unsafe { password.as_bytes_mut().fill(0) };
            let _ = tx.send(res);
            repaint.request_repaint();
        });
        p.busy = Some(rx);
        p.error = None;
    }

    fn open_viewer(&mut self, name: &str, ui_ctx: &egui::Context) {
        let mut args = self.base_args();
        args.extend(["view".into(), name.to_owned(), "--logged-in".into()]);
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
            let updated = h.child.try_wait().ok().flatten().and_then(|s| s.code())
                == Some(pvnc_update::EXIT_UPDATED);
            if updated {
                // The program file is new: restart the whole window and share again.
                restart_window();
            }
            let last = h.last_lines(1).join(" ");
            self.message = Some(format!("Freigabe beendet: {last}"));
            self.host = None;
        }
        let mut logged_in = None;
        if let Some(p) = &mut self.login
            && let Some(rx) = &p.busy
        {
            match rx.try_recv() {
                Ok(Ok(name)) => logged_in = Some(name),
                Ok(Err(e)) => {
                    p.error = Some(format!("{e:#}"));
                    p.busy = None;
                    p.focus = true;
                }
                Err(TryRecvError::Disconnected) => p.busy = None,
                Err(TryRecvError::Empty) => {}
            }
        }
        if let Some(name) = logged_in {
            self.login = None;
            self.open_viewer(&name, ui_ctx);
        }
        // Child output and scans arrive from other threads; poll the processes now and then.
        if !self.viewers.is_empty() || self.host.is_some() {
            ui_ctx.request_repaint_after(Duration::from_millis(500));
        }
    }

    fn login_dialog(&mut self, ui_ctx: &egui::Context) {
        let Some(p) = &mut self.login else { return };
        let mut close = false;
        let mut submit = false;
        egui::Modal::new(egui::Id::unique("pvnc-login")).show(ui_ctx, |ui| {
            ui.set_width(360.0);
            ui.label(
                egui::RichText::new(format!("Anmelden bei „{}“", p.label))
                    .size(18.0)
                    .strong(),
            );
            ui.add_space(4.0);
            ui.label("Benutzername und Passwort des anderen Rechners.");
            if p.first_time
                && let Some(k) = p.key
            {
                ui.label(egui::RichText::new(format!("Gerät {}", fingerprint(&k))).weak());
            }
            ui.add_space(8.0);
            let busy = p.busy.is_some();
            egui::Grid::new("pvnc-login-grid")
                .num_columns(2)
                .spacing([8.0, 6.0])
                .show(ui, |ui| {
                    ui.label("Benutzername");
                    let u = ui.add_enabled(
                        !busy,
                        egui::TextEdit::singleline(&mut p.user).desired_width(220.0),
                    );
                    ui.end_row();
                    ui.label("Passwort");
                    let pw = ui.add_enabled(
                        !busy,
                        egui::TextEdit::singleline(&mut p.password)
                            .password(true)
                            .desired_width(220.0),
                    );
                    ui.end_row();
                    if p.focus {
                        if p.user.is_empty() {
                            u.request_focus();
                        } else {
                            pw.request_focus();
                        }
                        p.focus = false;
                    }
                    if pw.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                        submit = true;
                    }
                });
            ui.add_enabled(
                !busy,
                egui::Checkbox::new(&mut p.keep, "Angemeldet bleiben"),
            );
            if let Some(e) = &p.error {
                ui.add_space(6.0);
                ui.colored_label(ui.visuals().error_fg_color, e);
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let ready = !busy && !p.user.trim().is_empty() && !p.password.is_empty();
                if ui
                    .add_enabled(ready, egui::Button::new("Anmelden"))
                    .clicked()
                {
                    submit = true;
                }
                if ui.button("Abbrechen").clicked() {
                    close = true;
                }
                if busy {
                    ui.spinner();
                }
            });
        });
        let ready = p.busy.is_none() && !p.user.trim().is_empty() && !p.password.is_empty();
        if close {
            // A running login finishes in the background; its result is ignored.
            self.login = None;
        } else if submit && ready {
            self.submit_login();
        }
    }

    fn install_section(&mut self, ui: &mut egui::Ui) {
        use crate::install::{TargetOs, command};
        let before = (self.install_os, self.install_share);
        ui.horizontal(|ui| {
            ui.label("System:");
            egui::ComboBox::from_id_salt("pvnc-install-os")
                .selected_text(self.install_os.label())
                .show_ui(ui, |ui| {
                    for os in TargetOs::ALL {
                        ui.selectable_value(&mut self.install_os, os, os.label());
                    }
                });
        });
        ui.checkbox(
            &mut self.install_share,
            "Dort automatisch freigeben (nach jeder Anmeldung am Rechner)",
        );
        if before != (self.install_os, self.install_share) {
            self.copied = false;
        }
        ui.label(
            egui::RichText::new(format!(
                "Diesen Befehl auf dem anderen Rechner in {} einfügen und Enter drücken:",
                self.install_os.shell()
            ))
            .weak(),
        );
        let mut cmd = command(self.install_os, self.install_share);
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::multiline(&mut cmd)
                    .code_editor()
                    .desired_rows(2)
                    .desired_width(ui.available_width() - 90.0),
            );
            let label = if self.copied { "Kopiert" } else { "Kopieren" };
            if ui.button(label).clicked() {
                ui.ctx().copy_text(cmd.clone());
                self.copied = true;
            }
        });
        ui.label(
            egui::RichText::new(
                "Der Befehl lädt die neueste Version von GitHub, legt eine Verknüpfung an und \
                 startet PVNC. Ein freigegebener Rechner aktualisiert sich später von selbst \
                 auf deine Version.",
            )
            .weak(),
        );
    }

    fn forget(&mut self, e: &Entry) {
        if let Some(k) = e.key {
            let _ = self.ctx.trust.remove(&k);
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
        self.login_dialog(&ui_ctx);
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
                    let state = match (e.known, e.stays, e.online) {
                        (false, ..) => "neu",
                        (true, true, true) => "angemeldet",
                        (true, false, true) => "Passwort bei jeder Verbindung",
                        (true, true, false) => "angemeldet, nicht gefunden",
                        (true, false, false) => "nicht gefunden",
                    };
                    let addr = e.addr.as_deref().unwrap_or("");
                    ui.label(egui::RichText::new(format!("{addr}  ·  {state}")).weak());
                });
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let label = "Verbinden";
                    if ui
                        .add_enabled(e.addr.is_some() || e.stays, egui::Button::new(label))
                        .clicked()
                    {
                        self.connect(e, ui_ctx);
                    }
                    if e.known
                        && ui
                            .small_button("Vergessen")
                            .on_hover_text("Anmeldung auf diesem Gerät löschen")
                            .clicked()
                    {
                        self.forget(e);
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
                let hint = match &self.host_user {
                    Some(u) => format!("Anmeldung mit dem Konto dieses Rechners („{u}“)."),
                    None => "Anmeldung mit dem Konto dieses Rechners.".to_owned(),
                };
                ui.label(hint);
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

        // Install on another computer
        egui::CollapsingHeader::new("PVNC auf einem anderen Rechner installieren")
            .default_open(false)
            .show(ui, |ui| self.install_section(ui));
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
