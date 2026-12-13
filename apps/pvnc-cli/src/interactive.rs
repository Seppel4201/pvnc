//! Guided mode when `pvnc` is started without arguments (e.g. by double-click).

use std::io::{BufRead, Write};
use std::time::Duration;

use anyhow::{Context, Result};
use pvnc_net::fingerprint;

use crate::settings::{Keyboard, Settings};
use crate::{Ctx, DEFAULT_PORT, discover, session};

fn ask(prompt: &str) -> Result<String> {
    print!("{prompt}");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim().to_owned())
}

/// Keep the console window open so the user can read the last message.
pub fn pause() {
    let _ = ask("\nEnter drücken zum Beenden …");
}

pub fn run(rt: tokio::runtime::Runtime, ctx: Ctx) -> Result<()> {
    println!("PVNC – schneller Remote-Desktop");
    println!(
        "Dieses Gerät: {} ({})\n",
        ctx.name,
        fingerprint(&ctx.identity.public_key())
    );
    println!("Suche Geräte im lokalen Netz …");
    let hosts = rt
        .block_on(discover(Duration::from_secs(2)))
        .unwrap_or_default();

    let mut options: Vec<(String, Option<String>, bool)> = Vec::new(); // (name, addr, paired)
    for h in &hosts {
        // Paired hosts are addressed by the name stored at pairing time.
        let known = ctx.trust.get(&h.key);
        let paired = known.is_some();
        let name = known.map_or_else(|| h.name.clone(), |d| d.name);
        options.push((name, h.addrs.first().map(|a| a.to_string()), paired));
    }
    for d in ctx.trust.list() {
        if !options
            .iter()
            .any(|(n, _, _)| n.eq_ignore_ascii_case(&d.name))
        {
            options.push((d.name.clone(), d.last_addr.clone(), true));
        }
    }

    if options.is_empty() {
        println!("Kein Gerät gefunden.");
    } else {
        for (i, (name, addr, paired)) in options.iter().enumerate() {
            let state = if *paired {
                "gekoppelt"
            } else {
                "noch nicht gekoppelt"
            };
            println!(
                "  {}) {name}  {}  [{state}]",
                i + 1,
                addr.as_deref().unwrap_or("")
            );
        }
    }
    let can_host = cfg!(any(target_os = "macos", target_os = "linux", windows));
    let choice = loop {
        let keyboard = Settings::load(&ctx.dir).keyboard;
        println!("  i) IP-Adresse von Hand eingeben");
        if can_host {
            println!("  h) Diesen Rechner freigeben (Host)");
        }
        println!("  t) Tastatur umschalten, jetzt: {}", keyboard.describe());
        let choice = ask("\nAuswahl: ")?;
        if !choice.eq_ignore_ascii_case("t") {
            break choice;
        }
        let keyboard = match keyboard {
            Keyboard::Text => Keyboard::Scancode,
            Keyboard::Scancode => Keyboard::Text,
        };
        let mut settings = Settings::load(&ctx.dir);
        settings.keyboard = keyboard;
        settings.save(&ctx.dir)?;
        println!("\nTastatur: {}\n", keyboard.describe());
    };
    match choice.as_str() {
        "h" | "H" if can_host => {
            println!("\nStarte Host mit Kopplungscode. Beenden mit Strg+C.\n");
            return rt.block_on(crate::host::run(
                ctx,
                crate::host::Options {
                    port: DEFAULT_PORT,
                    pair: true,
                    bench_mbit: None,
                    fps: 60,
                    bitrate_bps: 20_000_000,
                },
            ));
        }
        "i" | "I" => {
            let ip = ask("IP-Adresse des Hosts: ")?;
            let name = pair_with(&rt, &ctx, &ip)?;
            return session::view(rt, ctx, &name);
        }
        _ => {}
    }

    let idx: usize = choice
        .parse()
        .ok()
        .filter(|n| (1..=options.len()).contains(n))
        .context("ungültige Auswahl")?;
    let (name, addr, paired) = options[idx - 1].clone();
    let name = if paired {
        name
    } else {
        let addr = addr.context("Gerät hat keine Adresse")?;
        pair_with(&rt, &ctx, &addr)?
    };
    println!("\nVerbinde mit „{name}“ …");
    session::view(rt, ctx, &name)
}

/// Ask for the code shown on the host and pair. Returns the host's name.
fn pair_with(rt: &tokio::runtime::Runtime, ctx: &Ctx, addr: &str) -> Result<String> {
    println!("\nAuf dem Host muss gerade ein Kopplungscode angezeigt werden.");
    let code = ask("Kopplungscode (6 Ziffern): ")?;
    rt.block_on(crate::pair(ctx, addr, &code))
}
