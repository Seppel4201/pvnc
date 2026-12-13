//! `pvnc`: host and viewer in one binary.

mod gui;
mod host;
mod interactive;
mod session;
mod settings;

use std::net::{IpAddr, SocketAddr};
use std::path::PathBuf;
use std::time::Duration;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use pvnc_discovery::DiscoveredHost;
use pvnc_net::{Identity, PeerKey, fingerprint};
use pvnc_pair::{PairingCode, TrustStore, TrustedDevice, load_or_create_identity};

pub const DEFAULT_PORT: u16 = 47500;

#[derive(Parser)]
#[command(
    name = "pvnc",
    version,
    about = "PVNC: schneller Remote-Desktop mit WireGuard"
)]
struct Cli {
    /// Konfigurationsordner (Standard: Benutzer-Konfigurationsordner)
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Gerätename (Standard: Rechnername)
    #[arg(long, global = true)]
    name: Option<String>,
    /// Ohne Befehl startet ein geführter Modus (auch per Doppelklick).
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Eigene Geräte-ID anzeigen
    Id,
    /// Diesen Rechner freigeben, damit er ferngesteuert werden kann
    Host {
        #[arg(long, default_value_t = DEFAULT_PORT)]
        port: u16,
        /// Kopplungscode anzeigen, damit sich ein neues Gerät koppeln kann
        #[arg(long)]
        pair: bool,
        /// Statt des Bildschirms einen Test-Stream mit so vielen Mbit/s senden
        #[arg(long)]
        bench: Option<f64>,
        #[arg(long, default_value_t = 60)]
        fps: u32,
        /// Bitrate in Mbit/s
        #[arg(long, default_value_t = 20.0)]
        bitrate: f64,
    },
    /// Hosts im lokalen Netz suchen
    Discover {
        #[arg(long, default_value_t = 2)]
        seconds: u64,
    },
    /// Mit einem Host koppeln (Name aus `discover` oder IP[:Port])
    ///
    /// Ohne Code: Anfrage, die am Host bestätigt wird (beide Geräte zeigen dieselbe Zahl).
    /// Mit Code: der Code, den `pvnc host --pair` anzeigt.
    Pair { host: String, code: Option<String> },
    /// Fenster öffnen und einen gekoppelten Host steuern
    View {
        host: String,
        /// Tastatur: text = Layout dieses Rechners (Standard), scancode = Layout des Hosts.
        /// Wird gespeichert und gilt auch für spätere Verbindungen.
        #[arg(long, value_enum)]
        keyboard: Option<settings::Keyboard>,
    },
    /// Verbindung ohne Fenster testen: misst fps, Datenrate, RTT und Verluste
    Connect {
        host: String,
        /// Messdauer in Sekunden (0 = bis Strg+C)
        #[arg(long, default_value_t = 0)]
        seconds: u64,
    },
    /// Gekoppelte Geräte anzeigen
    Devices,
    /// Kopplung entfernen
    Unpair { name: String },
}

pub struct Ctx {
    /// Config folder (identity, trusted devices, settings).
    pub dir: std::path::PathBuf,
    pub identity: Identity,
    pub trust: TrustStore,
    pub name: String,
}

fn load_ctx(cli: &Cli) -> Result<Ctx> {
    let dir = match &cli.config {
        Some(d) => d.clone(),
        None => directories::ProjectDirs::from("de", "pvnc", "pvnc")
            .context("kein Konfigurationsordner")?
            .config_dir()
            .to_path_buf(),
    };
    let identity = load_or_create_identity(&dir.join("identity.key"))?;
    let trust = TrustStore::open(dir.join("trusted.json"))?;
    let name = cli.name.clone().unwrap_or_else(|| {
        let h = gethostname::gethostname().to_string_lossy().into_owned();
        h.trim_end_matches(".local").to_owned()
    });
    Ok(Ctx {
        dir,
        identity,
        trust,
        name,
    })
}

fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let cli = Cli::parse();
    if cli.cmd.is_none() {
        // Double-click: the start window. Without a display (SSH, server) the menu in
        // the terminal takes over.
        match start_window(&cli) {
            Ok(()) => return Ok(()),
            Err(e) => eprintln!("{e:#}\nWeiter im Terminal-Menü.\n"),
        }
        // Guided mode: keep the console open so errors stay readable.
        if let Err(e) = guided(&cli) {
            eprintln!("\nFehler: {e:#}");
        }
        interactive::pause();
        return Ok(());
    }
    let ctx = load_ctx(&cli)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    match cli.cmd {
        // The window must own the main thread (macOS requirement).
        Some(Cmd::View { host, keyboard }) => {
            if let Some(k) = keyboard {
                let mut s = settings::Settings::load(&ctx.dir);
                s.keyboard = k;
                s.save(&ctx.dir)?;
            }
            session::view(rt, ctx, &host)
        }
        Some(cmd) => rt.block_on(run(ctx, cmd)),
        None => unreachable!("handled above"),
    }
}

fn start_window(cli: &Cli) -> Result<()> {
    let ctx = load_ctx(cli)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    #[cfg(windows)]
    hide_own_console();
    gui::run(rt, ctx)
}

/// Started by double-click, Windows opens a console just for us. Close it: the
/// window is the interface. A console shared with a shell (started from cmd) stays.
#[cfg(windows)]
fn hide_own_console() {
    use windows::Win32::System::Console::{FreeConsole, GetConsoleProcessList};
    let mut pids = [0u32; 4];
    let n = unsafe { GetConsoleProcessList(&mut pids) };
    if n == 1 {
        unsafe {
            let _ = FreeConsole();
        }
    }
}

fn guided(cli: &Cli) -> Result<()> {
    let ctx = load_ctx(cli)?;
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    interactive::run(rt, ctx)
}

async fn run(ctx: Ctx, cmd: Cmd) -> Result<()> {
    match cmd {
        Cmd::Id => {
            println!("Name:        {}", ctx.name);
            println!("Fingerprint: {}", fingerprint(&ctx.identity.public_key()));
            Ok(())
        }
        Cmd::Host {
            port,
            pair,
            bench,
            fps,
            bitrate,
        } => {
            host::run(
                ctx,
                host::Options {
                    port,
                    pair,
                    bench_mbit: bench,
                    fps,
                    bitrate_bps: (bitrate * 1e6) as u32,
                },
            )
            .await
        }
        Cmd::Discover { seconds } => {
            let hosts = discover(Duration::from_secs(seconds)).await?;
            if hosts.is_empty() {
                println!("Keine Hosts gefunden.");
            }
            for h in hosts {
                let paired = if ctx.trust.get(&h.key).is_some() {
                    "gekoppelt"
                } else {
                    "neu"
                };
                let pairing = if h.pairing_open {
                    ", Kopplung offen"
                } else {
                    ""
                };
                let addr = h.addrs.first().map(|a| a.to_string()).unwrap_or_default();
                println!(
                    "{:<24} {:<22} {} ({paired}{pairing})",
                    h.name,
                    addr,
                    fingerprint(&h.key)
                );
            }
            Ok(())
        }
        Cmd::Pair {
            host,
            code: Some(code),
        } => pair(&ctx, &host, &code).await.map(drop),
        Cmd::Pair { host, code: None } => pair_confirm(&ctx, &host, confirm_in_terminal)
            .await
            .map(drop),
        Cmd::Connect { host, seconds } => session::measure(ctx, &host, seconds).await,
        Cmd::Devices => {
            for d in ctx.trust.list() {
                println!(
                    "{:<24} {}  {}",
                    d.name,
                    d.fingerprint,
                    d.last_addr.unwrap_or_default()
                );
            }
            Ok(())
        }
        Cmd::Unpair { name } => {
            let d = ctx
                .trust
                .find_by_name(&name)
                .context("Gerät nicht gefunden")?;
            ctx.trust
                .remove(&d.key().context("ungültiger Schlüssel")?)?;
            println!("Kopplung mit {} entfernt.", d.name);
            Ok(())
        }
        Cmd::View { .. } => unreachable!("handled in main"),
    }
}

pub async fn discover(wait: Duration) -> Result<Vec<DiscoveredHost>> {
    tokio::task::spawn_blocking(move || pvnc_discovery::browse(wait)).await?
}

/// Resolve a name (via mDNS) or "ip:port" / "ip" to an address.
pub async fn resolve(host: &str, expected_key: Option<PeerKey>) -> Result<SocketAddr> {
    if let Ok(a) = host.parse::<SocketAddr>() {
        return Ok(a);
    }
    if let Ok(ip) = host.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, DEFAULT_PORT));
    }
    let hosts = discover(Duration::from_secs(2)).await?;
    let found = hosts
        .iter()
        .find(|h| expected_key.is_some_and(|k| k == h.key))
        .or_else(|| hosts.iter().find(|h| h.name.eq_ignore_ascii_case(host)))
        .with_context(|| format!("Host „{host}“ nicht im Netz gefunden"))?;
    found.addrs.first().copied().context("Host ohne Adresse")
}

/// Pair with `host` using the code shown there. Returns the host's name.
/// Show the number and ask in the terminal whether the host shows the same one.
pub async fn confirm_in_terminal(code: pvnc_pair::ConfirmCode, host: String) -> bool {
    println!(
        "\nAm Rechner „{host}“ erscheint jetzt eine Anfrage. Dort muss der Code {code} stehen.\n\
         Bitte dort erlauben. Steht dort derselbe Code? [J/n]"
    );
    tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
        !matches!(line.trim().to_lowercase().as_str(), "n" | "nein" | "no")
    })
    .await
    .unwrap_or(false)
}

/// Pair by confirmation: `on_code` shows the number and resolves to true once the
/// person confirmed it matches the host's. Returns the host's name.
pub async fn pair_confirm<F, Fut>(ctx: &Ctx, host: &str, on_code: F) -> Result<String>
where
    F: FnOnce(pvnc_pair::ConfirmCode, String) -> Fut,
    Fut: std::future::Future<Output = bool>,
{
    let addr = resolve(host, None).await?;
    let dev = pvnc_pair::pair_by_confirmation(addr, &ctx.identity.public_key(), &ctx.name, on_code)
        .await?;
    let mut t = TrustedDevice::new(&dev.name, &dev.key);
    t.last_addr = Some(addr.to_string());
    ctx.trust.add(t)?;
    println!("Gekoppelt mit „{}“ ({}).", dev.name, fingerprint(&dev.key));
    Ok(dev.name)
}

pub async fn pair(ctx: &Ctx, host: &str, code: &str) -> Result<String> {
    let code = PairingCode::parse(code)?;
    let addr = resolve(host, None).await?;
    let dev = pvnc_pair::pair_with_host(addr, &code, &ctx.identity.public_key(), &ctx.name).await?;
    let mut t = TrustedDevice::new(&dev.name, &dev.key);
    t.last_addr = Some(addr.to_string());
    ctx.trust.add(t)?;
    println!(
        "Gekoppelt mit „{}“ ({}). Verbinden mit: pvnc view \"{}\"",
        dev.name,
        fingerprint(&dev.key),
        dev.name
    );
    Ok(dev.name)
}
