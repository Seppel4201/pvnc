//! Guided mode when `pvnc` is started without arguments (e.g. by double-click).

use std::io::{BufRead, Write};
use std::time::Duration;

use anyhow::{Context, Result};
use pvnc_net::{PeerKey, fingerprint};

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

    // (name, address, key, stays logged in)
    let mut options: Vec<(String, Option<String>, Option<PeerKey>, bool)> = Vec::new();
    for h in &hosts {
        // Known hosts are addressed by the name stored at login.
        let known = ctx.trust.get(&h.key);
        let stays = known.as_ref().is_some_and(|d| !d.login_each_time);
        let name = known.map_or_else(|| h.name.clone(), |d| d.name);
        options.push((
            name,
            h.addrs.first().map(|a| a.to_string()),
            Some(h.key),
            stays,
        ));
    }
    for d in ctx.trust.list() {
        if !options
            .iter()
            .any(|(n, ..)| n.eq_ignore_ascii_case(&d.name))
        {
            options.push((
                d.name.clone(),
                d.last_addr.clone(),
                d.key(),
                !d.login_each_time,
            ));
        }
    }

    if options.is_empty() {
        println!("Kein Gerät gefunden.");
    } else {
        for (i, (name, addr, _, stays)) in options.iter().enumerate() {
            let state = if *stays {
                "angemeldet"
            } else {
                "Anmeldung nötig"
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
            println!("\nStarte die Freigabe. Beenden mit Strg+C.\n");
            return rt.block_on(crate::host::run(
                ctx,
                crate::host::Options {
                    port: DEFAULT_PORT,
                    bench_mbit: None,
                    fps: 60,
                    bitrate_bps: 20_000_000,
                },
            ));
        }
        "i" | "I" => {
            let ip = ask("IP-Adresse des Hosts: ")?;
            let name = crate::ensure_login_in_terminal(&rt, &ctx, &ip, None)?;
            return session::view(rt, ctx, &name);
        }
        _ => {}
    }

    let idx: usize = choice
        .parse()
        .ok()
        .filter(|n| (1..=options.len()).contains(n))
        .context("ungültige Auswahl")?;
    let (name, addr, key, _) = options[idx - 1].clone();
    let target = match key.and_then(|k| ctx.trust.get(&k)) {
        Some(_) => name,
        None => addr.context("Gerät hat keine Adresse")?,
    };
    let name = crate::ensure_login_in_terminal(&rt, &ctx, &target, key)?;
    println!("\nVerbinde mit „{name}“ …");
    session::view(rt, ctx, &name)
}
