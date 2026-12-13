//! `pvnc`: host and viewer in one binary.

mod gui;
mod host;
mod install;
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
use pvnc_pair::{TrustStore, TrustedDevice, load_or_create_identity};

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
    /// Bei einem Host anmelden (Name aus `discover` oder IP[:Port])
    ///
    /// Mit Benutzername und Passwort des Host-Rechners. Das Passwort wird abgefragt.
    Login {
        host: String,
        /// Benutzername auf dem Host-Rechner
        #[arg(long, short)]
        user: Option<String>,
        /// Angemeldet bleiben (sonst gilt die Anmeldung nur für die nächste Sitzung)
        #[arg(long)]
        keep: bool,
    },
    /// Fenster öffnen und einen Host steuern (fragt bei Bedarf nach der Anmeldung)
    View {
        host: String,
        /// Tastatur: text = Layout dieses Rechners (Standard), scancode = Layout des Hosts.
        /// Wird gespeichert und gilt auch für spätere Verbindungen.
        #[arg(long, value_enum)]
        keyboard: Option<settings::Keyboard>,
        /// Nicht nach der Anmeldung fragen (das Startfenster hat schon angemeldet)
        #[arg(long, hide = true)]
        logged_in: bool,
    },
    /// Verbindung ohne Fenster testen: misst fps, Datenrate, RTT und Verluste
    Connect {
        host: String,
        /// Messdauer in Sekunden (0 = bis Strg+C)
        #[arg(long, default_value_t = 0)]
        seconds: u64,
    },
    /// Bekannte Geräte anzeigen
    Devices,
    /// Gerät vergessen (Anmeldung wird gelöscht)
    #[command(alias = "unpair")]
    Forget { name: String },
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
    let trust = TrustStore::open_in_dir(&dir)?;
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
    pvnc_update::cleanup();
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
        Some(Cmd::View {
            host,
            keyboard,
            logged_in,
        }) => {
            if let Some(k) = keyboard {
                let mut s = settings::Settings::load(&ctx.dir);
                s.keyboard = k;
                s.save(&ctx.dir)?;
            }
            let host = if logged_in {
                host
            } else {
                ensure_login_in_terminal(&rt, &ctx, &host, None)?
            };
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
            bench,
            fps,
            bitrate,
        } => {
            host::run(
                ctx,
                host::Options {
                    port,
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
                let state = match ctx.trust.get(&h.key) {
                    Some(d) if !d.login_each_time => "angemeldet",
                    Some(_) => "bekannt",
                    None => "neu",
                };
                let addr = h.addrs.first().map(|a| a.to_string()).unwrap_or_default();
                println!(
                    "{:<24} {:<22} {} ({state})",
                    h.name,
                    addr,
                    fingerprint(&h.key)
                );
            }
            Ok(())
        }
        Cmd::Login { host, user, keep } => {
            let user = match user {
                Some(u) => u,
                None => tokio::task::spawn_blocking(|| ask_line("Benutzername: ")).await??,
            };
            let password = tokio::task::spawn_blocking(ask_password).await??;
            let name = login_to(&ctx, &host, None, &user, &password, keep).await?;
            println!("Verbinden mit: pvnc view \"{name}\"");
            Ok(())
        }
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
        Cmd::Forget { name } => {
            let d = ctx
                .trust
                .find_by_name(&name)
                .context("Gerät nicht gefunden")?;
            ctx.trust
                .remove(&d.key().context("ungültiger Schlüssel")?)?;
            println!("„{}“ vergessen.", d.name);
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

/// Log in to `host` with an account of the host computer and remember the host.
/// `expected` is the key the host is known by (from the device list or the scan); the
/// password is only sent to a host with that key. Returns the host's name.
pub async fn login_to(
    ctx: &Ctx,
    host: &str,
    expected: Option<PeerKey>,
    user: &str,
    password: &str,
    keep: bool,
) -> Result<String> {
    let addr = resolve(host, expected).await?;
    let trust = ctx.trust.clone();
    let check = |info: &pvnc_pair::HostInfo| check_host(&trust, expected, info);
    let info =
        pvnc_pair::login(addr, &ctx.identity, &ctx.name, user, password, keep, check).await?;
    let mut t = TrustedDevice::new(&info.name, &info.key);
    t.last_addr = Some(addr.to_string());
    t.login_each_time = !keep;
    t.user = Some(user.to_owned());
    ctx.trust.add(t)?;
    println!(
        "Angemeldet bei „{}“ ({}).",
        info.name,
        fingerprint(&info.key)
    );
    Ok(info.name)
}

/// Refuse to send the password to a host whose key is not the one we know it by.
fn check_host(
    trust: &TrustStore,
    expected: Option<PeerKey>,
    info: &pvnc_pair::HostInfo,
) -> Result<()> {
    let known = expected.or_else(|| trust.find_by_name(&info.name).and_then(|d| d.key()));
    match known {
        Some(k) if k != info.key => anyhow::bail!(
            "Der Schlüssel von „{}“ hat sich geändert (jetzt {}). Das Passwort wurde nicht \
             gesendet. Wurde der Rechner neu eingerichtet, das Gerät entfernen und neu anmelden.",
            info.name,
            fingerprint(&info.key)
        ),
        _ => Ok(()),
    }
}

/// Make sure we may connect to `host`: log in on the terminal unless we stay logged in.
/// Returns the name to connect to.
pub fn ensure_login_in_terminal(
    rt: &tokio::runtime::Runtime,
    ctx: &Ctx,
    host: &str,
    expected: Option<PeerKey>,
) -> Result<String> {
    let known = known_device(ctx, host).or_else(|| expected.and_then(|k| ctx.trust.get(&k)));
    if let Some(d) = &known
        && !d.login_each_time
    {
        return Ok(d.name.clone());
    }
    let label = known.as_ref().map_or(host, |d| d.name.as_str());
    println!("\nAnmeldung bei „{label}“ mit Benutzername und Passwort des Host-Rechners.");
    let user = ask_line("Benutzername: ")?;
    let password = ask_password()?;
    let keep = matches!(
        ask_line("Angemeldet bleiben? [j/N] ")?
            .to_lowercase()
            .as_str(),
        "j" | "ja" | "y" | "yes"
    );
    let addr = known
        .as_ref()
        .and_then(|d| d.last_addr.clone())
        .unwrap_or_else(|| host.to_owned());
    let expected = expected.or_else(|| known.and_then(|d| d.key()));
    rt.block_on(login_to(ctx, &addr, expected, &user, &password, keep))
}

/// A remembered device by name or address.
pub fn known_device(ctx: &Ctx, host: &str) -> Option<TrustedDevice> {
    ctx.trust.find_by_name(host).or_else(|| {
        ctx.trust.list().into_iter().find(|d| {
            d.last_addr.as_deref().is_some_and(|a| {
                a == host
                    || a.parse::<SocketAddr>()
                        .is_ok_and(|a| a.ip().to_string() == host)
            })
        })
    })
}

pub fn ask_line(prompt: &str) -> Result<String> {
    use std::io::{BufRead, Write};
    print!("{prompt}");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim().to_owned())
}

pub fn ask_password() -> Result<String> {
    rpassword::prompt_password("Passwort: ").context("Passwort lesen")
}
