<p align="center">
  <img src="docs/img/banner.png" alt="PVNC – schneller, sicherer Remote-Desktop mit eingebautem WireGuard" width="100%">
</p>

<p align="center">
  <a href="../../releases/latest"><img alt="Download" src="https://img.shields.io/github/v/release/Seppel4201/pvnc?label=Download&color=22d3ee"></a>
  <a href="../../actions/workflows/ci.yml"><img alt="CI" src="https://github.com/Seppel4201/pvnc/actions/workflows/ci.yml/badge.svg"></a>
  <a href="LICENSE"><img alt="Lizenz: GPL-3.0" src="https://img.shields.io/badge/Lizenz-GPL--3.0-a78bfa"></a>
  <img alt="Plattformen" src="https://img.shields.io/badge/macOS%20%C2%B7%20Windows%20%C2%B7%20Linux-1f2a44">
</p>

<p align="center">
  <b>Remote-Desktop, der sich wie lokal anfühlt.</b><br>
  Bildübertragung als H.264-Video mit niedriger Latenz, verschlüsselt mit eingebautem WireGuard.<br>
  Ein Programm. Keine Portfreigaben, kein Server, kein Konto, kein Abo.
</p>

<p align="center">
  <a href="#download">Download</a> ·
  <a href="#in-einer-minute-verbunden">Schnellstart</a> ·
  <a href="#sicherheit">Sicherheit</a> ·
  <a href="https://seppel4201.github.io/pvnc/">Website</a> ·
  <a href="#english">English</a>
</p>

---

<p align="center">
  <img src="docs/img/viewer.png" alt="PVNC-Viewer-Fenster: ein entfernter Linux-Desktop mit 60 fps, die Titelleiste zeigt Bildrate, Datenrate und Latenz" width="900">
  <br><sub>Der Viewer zeigt einen entfernten Linux-Desktop. In der Titelleiste stehen Bildrate, Datenrate und Umlaufzeit live.</sub>
</p>

## Warum PVNC?

Klassisches VNC schickt Bildkacheln über TCP. Bei Bewegung ruckelt es, und ein verlorenes Paket hält alles auf. PVNC arbeitet wie Streaming- und Spiele-Tools: Der Bildschirm wird als Video kodiert und über UDP verschickt.

- ⚡ **Niedrige Latenz.** Hardware-Encoding auf dem Mac (VideoToolbox), schlanke Pipeline auf Windows und Linux. Der Empfänger verwirft alte Bilder, statt auf sie zu warten.
- 🔒 **WireGuard eingebaut.** Jede Verbindung läuft durch einen WireGuard-Tunnel im Programm selbst. Kein VPN-Client, keine Treiber, keine Admin-Rechte.
- 🏠 **Keine Portfreigaben.** Geräte finden sich im lokalen Netz von selbst (mDNS). Am Router wird nichts eingestellt.
- 🖥️ **macOS, Windows, Linux.** Jeder Rechner kann steuern und gesteuert werden, mit einem einzigen Programm.
- ⌨️ **Deine Tastatur zählt.** QWERTZ, Umlaute, AltGr: Es kommt an, was du tippst, egal welches Layout der andere Rechner hat.
- 🆓 **Frei und offen.** GPL-3.0, geschrieben in Rust. Kein Konto, keine Telemetrie, keine Cloud dazwischen.

| | Klassisches VNC | PVNC |
|---|---|---|
| Bild | Kacheln, Software-Kompression | H.264-Video (Hardware auf dem Mac) |
| Transport | TCP, der Viewer fragt Bilder an | UDP, der Host schickt jedes Bild sofort |
| Paketverlust | blockiert alles | betroffenes Bild wird verworfen, neues Keyframe angefordert |
| Verschlüsselung | je nach Server und Einstellung | WireGuard, immer an |
| Einrichtung | IP-Adresse, Port, Passwort | automatische Suche, einmal koppeln |

## Download

| System | Datei | Hinweis |
|---|---|---|
| **Windows** 10/11 (64 Bit) | [`pvnc-windows-x64.zip`](../../releases/latest/download/pvnc-windows-x64.zip) | Einzelne exe, keine Installation |
| **macOS** (Apple Silicon) | [`pvnc-macos-arm64.zip`](../../releases/latest/download/pvnc-macos-arm64.zip) | Beim ersten Start: Rechtsklick > Öffnen |
| **Linux** (x86-64) | [`pvnc-linux-x64.tar.gz`](../../releases/latest/download/pvnc-linux-x64.tar.gz) | X11 und Wayland, braucht PipeWire (bei aktuellen Distributionen dabei) |

Alle Versionen stehen unter [Releases](../../releases). Entpacken und `pvnc` bzw. `pvnc.exe` starten, ein Doppelklick genügt.

> **macOS:** Das Programm ist noch nicht von Apple signiert. Öffne es beim ersten Mal per Rechtsklick > Öffnen, oder führe im Terminal `xattr -d com.apple.quarantine pvnc` aus. Der Host braucht die Berechtigungen **Bildschirmaufnahme** und **Bedienungshilfen** (Systemeinstellungen > Datenschutz & Sicherheit).

> **Linux mit Wayland:** Beim Start des Hosts fragt der Desktop einmal, ob der Bildschirm und die Eingabe freigegeben werden dürfen. Die Erlaubnis wird gespeichert.

> **Windows:** Beim ersten Start des Hosts fragt die Windows-Firewall nach. Für „Private Netzwerke“ erlauben. Fenster mit Administratorrechten nehmen Eingaben nur an, wenn auch pvnc als Administrator läuft.

### Stand der Plattformen

| System | Steuern (Viewer) | Gesteuert werden (Host) |
|---|:---:|---|
| macOS (Apple Silicon) | ✅ | ✅ ScreenCaptureKit + VideoToolbox (Hardware) |
| Windows 10/11 | ✅ | ✅ Desktop Duplication + OpenH264 |
| Linux, X11 | ✅ | ✅ X11 (MIT-SHM) + OpenH264 |
| Linux, Wayland | ✅ | ✅ Desktop-Portal + PipeWire (GNOME, KDE; bei wlroots nur Bild) |

## In einer Minute verbunden

**1. Auf dem Rechner, der gesteuert werden soll:** `pvnc host --pair` starten (oder im Menü die Taste `h`). PVNC zeigt einen 6-stelligen Kopplungscode, der 5 Minuten gilt.

<p align="center"><img src="docs/img/host.png" alt="Terminal: PVNC-Host läuft, zeigt Fingerprint und Kopplungscode 929 829" width="560"></p>

**2. Auf deinem Rechner:** `pvnc` per Doppelklick starten. Das Menü listet alle PVNC-Rechner im Netz. Nummer wählen, beim ersten Mal den Code eintippen, fertig.

<p align="center"><img src="docs/img/menu.png" alt="Geführtes Menü: gefundene Geräte, IP-Eingabe und Tastatur-Umschaltung" width="740"></p>

**3. Loslegen.** Das Fenster öffnet sich mit dem entfernten Bildschirm, Maus und Tastatur funktionieren sofort. Ab jetzt reicht ein Doppelklick, ein Code ist nicht mehr nötig.

<details>
<summary><b>Lieber per Kommandozeile?</b></summary>

```sh
# Rechner, der gesteuert werden soll
pvnc host --pair                  # zeigt einen Kopplungscode

# Dein Rechner
pvnc discover                     # PVNC-Rechner im Netz anzeigen
pvnc pair "Mac mini" 123456       # einmalig koppeln (Name oder IP-Adresse)
pvnc view "Mac mini"              # Fenster öffnen und steuern
```

| Befehl | Zweck |
|---|---|
| `pvnc host --fps 60 --bitrate 20` | Bildrate und Bitrate (Mbit/s) des Hosts |
| `pvnc host --bench 30` | Test-Stream statt Bildschirm, um das Netz zu messen |
| `pvnc connect "Mac mini"` | Verbindung ohne Fenster: zeigt fps, Datenrate, Umlaufzeit, Verluste |
| `pvnc devices` / `pvnc unpair "Name"` | gekoppelte Geräte anzeigen oder entfernen |
| `pvnc id` | eigenen Namen und Fingerprint anzeigen |

</details>

## Tastatur

Standard ist der **Zeichen-Modus**: Was du tippst, kommt als Zeichen an. Es zählt das Tastaturlayout des Rechners, an dem du sitzt, also zum Beispiel QWERTZ mit ä, ö, ü, ß und @ über AltGr, egal welches Layout der andere Rechner eingestellt hat. Tastenkürzel (Strg, Cmd oder Win plus Taste) und Sondertasten (Enter, Pfeile, F-Tasten) gehen als Tastenposition.

Für Spiele, oder wenn beide Seiten dasselbe Layout haben, gibt es den Modus **Tastenpositionen**. Dann entscheidet das Layout des Hosts. Umschalten im Menü mit `t` oder mit `pvnc view --keyboard scancode "Name"` bzw. `--keyboard text`. Die Wahl wird gespeichert.

## Sicherheit

- **WireGuard** (Noise IK, Curve25519, ChaCha20-Poly1305) über Mullvads [GotaTun](https://github.com/mullvad/gotatun), direkt im Programm.
- **Kopplung per 6-stelligem Code** mit SPAKE2. Der Code wird nie übertragen und lässt sich nicht offline erraten. Nach 3 Fehlversuchen oder 5 Minuten schließt der Host das Kopplungsfenster.
- **Nur gekoppelte Geräte** kommen durch. Fremde Handshakes verwirft der Endpunkt, bevor er Zustand anlegt.
- Die LAN-Suche (mDNS/Bonjour) verrät nur Name, Port und öffentlichen Schlüssel.
- **Ports:** UDP 47500 für Sitzungen, TCP 47500 nur während der Kopplung. Im LAN ist keine Router-Einstellung nötig. Beim ersten Start fragt eventuell die Firewall.
- Schlüssel und gekoppelte Geräte liegen nur für deinen Benutzer lesbar unter `~/Library/Application Support/de.pvnc.pvnc/` (macOS), `%APPDATA%\pvnc\pvnc\config\` (Windows) bzw. `~/.config/pvnc/` (Linux).

## Selbst bauen

Voraussetzung: [Rust](https://rustup.rs) 1.95 oder neuer, unter Linux zusätzlich ein C++-Compiler, clang und die PipeWire-Header (Debian/Ubuntu: `sudo apt install build-essential clang libpipewire-0.3-dev`).

```sh
git clone https://github.com/Seppel4201/pvnc
cd pvnc
cargo build --release      # Ergebnis: target/release/pvnc
```

Aufbau des Codes (Details in [docs/ARCHITEKTUR.md](docs/ARCHITEKTUR.md)):

| Crate | Aufgabe |
|---|---|
| `pvnc-proto` | Nachrichten, Eingabe-Events, Video-Fragmentierung und verlusttolerante Reassemblierung |
| `pvnc-net` | verschlüsselter UDP-Endpunkt auf Basis von WireGuard |
| `pvnc-pair` | Kopplung (SPAKE2) und Liste vertrauter Geräte |
| `pvnc-discovery` | LAN-Suche per mDNS |
| `pvnc-media` | Bildschirmaufnahme, Encoding, Eingabe, Videoanzeige je Betriebssystem |
| `pvnc-viewer` | Viewer-Fenster: Anzeige und Erfassung von Maus und Tastatur |
| `pvnc-cli` | `pvnc`: Host und Viewer in einem Programm |

Beiträge sind willkommen. Fehler und Wünsche bitte als [Issue](../../issues) melden.

## English

**PVNC** is a fast, secure remote desktop for macOS, Windows and Linux on your local network. It streams the screen as low-latency H.264 video over UDP, encrypted with WireGuard built into the program. There is one standalone binary per system: no port forwarding, no server, no account, no subscription.

Download the [latest release](../../releases/latest), run `pvnc` (double-click opens a menu), and pair two computers once with the 6-digit code shown by `pvnc host --pair`. The keyboard defaults to text mode, so your local layout (QWERTZ, AZERTY, …) is what arrives on the other side. Licensed under GPL-3.0-or-later.

## Lizenz

PVNC steht unter der [GNU General Public License v3.0 oder später](LICENSE). Du darfst es frei nutzen, verändern und weitergeben. Weitergegebene, auch veränderte Versionen müssen ebenfalls unter der GPL quelloffen sein.

Eingebaute Bibliotheken: unter anderem [GotaTun](https://github.com/mullvad/gotatun) (WireGuard, BSD-3-Clause), [OpenH264](https://github.com/cisco/openh264) (BSD-2-Clause) sowie Rust-Crates unter MIT, Apache-2.0 und verwandten Lizenzen.
