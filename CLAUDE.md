# PVNC

Remote-Desktop für macOS und Windows mit eingebautem WireGuard. Fokus: niedrige Latenz,
Zuverlässigkeit, keine Portfreigaben im LAN. Antworten an den Nutzer auf Deutsch.

- Rust-Workspace; plattformneutraler Kern in `crates/`, Apps in `apps/`.
- Vor jedem Commit: `cargo fmt`, `cargo clippy --all-targets -- -D warnings`, `cargo test`.
- Plattformcode kommt in eigene Crates/Module hinter `cfg(target_os = ...)`; der Kern bleibt plattformneutral.
- Sicherheitsrelevante Änderungen (Anmeldung, Trust-Liste, Endpoint) immer mit Test für den Ablehnungsfall.
