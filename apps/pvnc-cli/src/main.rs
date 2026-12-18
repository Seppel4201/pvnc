//! `pvnc`: host and viewer in one binary.

mod direct;
mod dump;
mod gui;
mod host;
mod install;
mod interactive;
mod session;
mod settings;
mod sim;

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
    about = "PVNC: fast remote desktop with WireGuard"
)]
struct Cli {
    /// Config folder (default: the user's config folder)
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    /// Device name (default: computer name)
    #[arg(long, global = true)]
    name: Option<String>,
    /// Without a command, a guided mode starts (also on double-click).
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Show this device's ID
    Id,
    /// Share this computer so it can be controlled remotely
    Host {
        #[arg(long, default_value_t = DEFAULT_PORT)]
        port: u16,
        /// Send a test stream with this many Mbit/s instead of the screen
        #[arg(long)]
        bench: Option<f64>,
        #[arg(long, default_value_t = 60)]
        fps: u32,
        /// Bitrate in Mbit/s
        #[arg(long, default_value_t = 20.0)]
        bitrate: f64,
    },
    /// Find hosts on the local network
    Discover {
        #[arg(long, default_value_t = 2)]
        seconds: u64,
    },
    /// Log in to a host (name from `discover` or IP[:port])
    ///
    /// With a user name and password of the host computer. The password is prompted for.
    Login {
        host: String,
        /// User name on the host computer
        #[arg(long, short)]
        user: Option<String>,
        /// Stay logged in (otherwise the login only holds for the next session)
        #[arg(long)]
        keep: bool,
    },
    /// Open a window and control a host (asks for a login if needed)
    View {
        host: String,
        /// Keyboard: text = layout of this computer (default), scancode = layout of the host.
        /// Saved and used for later connections too.
        #[arg(long, value_enum)]
        keyboard: Option<settings::Keyboard>,
        /// Do not ask for a login (the start window has logged in already)
        #[arg(long, hide = true)]
        logged_in: bool,
    },
    /// Control a computer through its built-in screen sharing (Mac: Screen Sharing).
    ///
    /// Nothing has to be installed on the target. Log in with the target's account; the
    /// password is asked for (or read from standard input when that is not a terminal).
    Direct {
        /// IP address or name of the target, optionally with :port
        target: String,
        /// User name on the target
        #[arg(long, short)]
        user: Option<String>,
        /// Keyboard: text = this computer's layout (default), scancode = the target's layout
        #[arg(long, value_enum)]
        keyboard: Option<settings::Keyboard>,
        /// What the target speaks; auto tries RDP (port 3389), then VNC (port 5900)
        #[arg(long, value_enum, default_value = "auto")]
        protocol: direct::Protocol,
        /// Accept a changed Remote Desktop certificate (after the target was reinstalled)
        #[arg(long)]
        new_certificate: bool,
    },
    /// Practice target: a simulated Mac with screen sharing on this computer, with an
    /// adjustable network, to compare viewer settings under the same conditions
    Sim(sim::SimArgs),
    /// Test a connection without a window: measures fps, data rate, RTT and losses
    Connect {
        host: String,
        /// Duration in seconds (0 = until Ctrl+C)
        #[arg(long, default_value_t = 0)]
        seconds: u64,
    },
    /// List known devices
    Devices,
    /// Forget a device (deletes the login)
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
            .context("no config folder")?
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
            Err(e) => eprintln!("{e:#}\nContinuing in the terminal menu.\n"),
        }
        // Guided mode: keep the console open so errors stay readable.
        if let Err(e) = guided(&cli) {
            eprintln!("\nError: {e:#}");
        }
        interactive::pause();
        return Ok(());
    }
    if let Some(Cmd::Sim(args)) = cli.cmd {
        // No device identity needed; the window owns the main thread.
        return sim::run(args, pvnc_viewer::KeyboardMode::default());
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
        Some(Cmd::Direct {
            target,
            user,
            keyboard,
            protocol,
            new_certificate,
        }) => {
            if new_certificate && direct::forget_certificate(&ctx.dir, &target)? {
                eprintln!("Forgot the old certificate of {target}.");
            }
            let mut s = settings::Settings::load(&ctx.dir);
            if let Some(k) = keyboard {
                s.keyboard = k;
                s.save(&ctx.dir)?;
            }
            let user = match user {
                Some(u) => u,
                None => ask_line("User name: ")?,
            };
            // Find out what the target speaks before asking for the password, so a
            // connection problem shows up right away.
            let protocol = match protocol {
                direct::Protocol::Auto => match direct::detect(&target) {
                    Ok(p) => p,
                    Err(e) => {
                        eprintln!("{e:#}");
                        std::process::exit(1);
                    }
                },
                p => p,
            };
            let password = read_password_for_direct()?;
            if let Err(e) = direct::view(
                &ctx.dir,
                &target,
                &user,
                &password,
                s.keyboard.mode(),
                protocol,
            ) {
                // One line: the start window shows the last line of our output.
                eprintln!("{e:#}");
                std::process::exit(1);
            }
            Ok(())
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
                println!("No hosts found.");
            }
            for h in hosts {
                let state = match ctx.trust.get(&h.key) {
                    Some(d) if !d.login_each_time => "logged in",
                    Some(_) => "known",
                    None => "new",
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
                None => tokio::task::spawn_blocking(|| ask_line("User name: ")).await??,
            };
            let password = tokio::task::spawn_blocking(ask_password).await??;
            let name = login_to(&ctx, &host, None, &user, &password, keep).await?;
            println!("Connect with: pvnc view \"{name}\"");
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
            let d = ctx.trust.find_by_name(&name).context("device not found")?;
            ctx.trust.remove(&d.key().context("invalid key")?)?;
            println!("Forgot “{}”.", d.name);
            Ok(())
        }
        Cmd::View { .. } | Cmd::Direct { .. } | Cmd::Sim(_) => unreachable!("handled in main"),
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
        .with_context(|| format!("host “{host}” not found on the network"))?;
    found.addrs.first().copied().context("host has no address")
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
    println!("Logged in to “{}” ({}).", info.name, fingerprint(&info.key));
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
    println!("\nLog in to “{label}” with a user name and password of the host computer.");
    let user = ask_line("User name: ")?;
    let password = ask_password()?;
    let keep = matches!(
        ask_line("Stay logged in? [y/N] ")?.to_lowercase().as_str(),
        "y" | "yes" | "j" | "ja"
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
    rpassword::prompt_password("Password: ").context("read password")
}

/// The password for a direct connection: from the start window through standard input,
/// or typed in the terminal without echo. Never from the command line, where other
/// programs could read it.
fn read_password_for_direct() -> Result<String> {
    use std::io::{BufRead, IsTerminal};
    if std::io::stdin().is_terminal() {
        return rpassword::prompt_password("Password: ").context("reading the password");
    }
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}
