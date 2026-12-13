# PVNC

Schneller, sicherer Remote-Desktop für macOS, Windows und Linux. Gedacht für das lokale Netz:
keine Portfreigaben, kein Server, kein Abo. Ein einziges Programm, WireGuard ist eingebaut:
keine zusätzliche VPN-App, keine Treiber, keine Installation.

*Fast, secure remote desktop for macOS, Windows and Linux on your local network. One standalone
binary with WireGuard built in; no port forwarding, no server, no account. GPL-3.0.*

Website: <https://seppel4201.github.io/pvnc/>

## Download

Fertige Programme gibt es unter [Releases](../../releases): `pvnc-windows-x64.zip`,
`pvnc-macos-arm64.zip` und `pvnc-linux-x64.tar.gz`. Entpacken und `pvnc` bzw. `pvnc.exe` starten (Doppelklick öffnet
ein Menü).

macOS: Die Datei ist (noch) nicht von Apple signiert. Beim ersten Start daher im Finder
Rechtsklick > Öffnen, oder im Terminal `xattr -d com.apple.quarantine pvnc` ausführen.

**Status:**

| System | Viewer | Host |
|---|---|---|
| macOS (Apple Silicon) | ✅ | ✅ ScreenCaptureKit + VideoToolbox (Hardware) |
| Windows 10/11 | ✅ | in Arbeit |
| Linux (X11) | ✅ | ✅ X11 + OpenH264 (Software) |
| Linux (Wayland) | ✅ | in Arbeit (in X11-Sitzungen läuft es schon) |

## Warum schneller als VNC

| | klassisches VNC (z. B. TigerVNC) | PVNC |
|---|---|---|
| Bild | Kacheln, Software-Kompression | Hardware-H.264/HEVC (VideoToolbox, NVENC, QuickSync, AMF) |
| Transport | TCP, Viewer fragt Bilder an | UDP, Host schiebt Frames sofort raus |
| Paketverlust | blockiert alles (Head-of-Line) | betroffener Frame wird verworfen, Keyframe angefordert |
| Verschlüsselung | optional, oft TLS-Tunnel extra | WireGuard eingebaut, immer an |

## Sicherheit

- **WireGuard-Protokoll** (Noise IK, Curve25519, ChaCha20-Poly1305) über Mullvads
  [GotaTun](https://github.com/mullvad/gotatun), direkt in der App. Kein VPN-Client,
  keine virtuelle Netzwerkkarte, keine Admin-Rechte.
- **Kopplung per 6-stelligem Code** (SPAKE2). Der Code wird nie übertragen; ein Angreifer
  im Netz hat genau einen Rateversuch pro Anlauf, nach 3 Fehlversuchen schließt der Host.
- Danach dürfen sich **nur gekoppelte Geräte** verbinden. Fremde Handshakes werden
  verworfen, bevor Zustand angelegt wird.
- Die LAN-Suche (mDNS/Bonjour) verrät nur Name, Port und öffentlichen Schlüssel.

## Schnellstart per Doppelklick

`pvnc` (bzw. `pvnc.exe`) ohne Argumente starten, z. B. per Doppelklick. Ein geführter Modus
sucht Geräte im LAN, fragt bei ungekoppelten Hosts nach dem Kopplungscode und öffnet dann
das Fenster. Eine IP-Adresse lässt sich auch von Hand eingeben. Fehler bleiben sichtbar,
bis Enter gedrückt wird.

## Tastatur

Standard ist der **Zeichen-Modus**: Was du tippst, kommt als Zeichen an. Es zählt also das
Tastaturlayout des Rechners, an dem du sitzt (z. B. QWERTZ mit ä, ö, ü, ß, @ über AltGr),
egal welches Layout der Host eingestellt hat. Tastenkürzel (Strg/Cmd/Win + Taste) und
Sondertasten (Enter, Pfeile, F-Tasten) gehen als Tastenposition.

Für Spiele oder wenn beide Seiten dasselbe Layout haben, gibt es den Modus
**Tastenpositionen**: Dann entscheidet das Layout des Hosts. Umschalten im Menü (Taste `t`)
oder mit `pvnc view --keyboard scancode "Name"` bzw. `--keyboard text`. Die Wahl wird
gespeichert.

## Ausprobieren (Kommandozeile)

Voraussetzung: [Rust](https://rustup.rs) ≥ 1.95.

```sh
cargo build --release
# Auf dem Rechner, der gesteuert werden soll:
./target/release/pvnc host --pair                 # zeigt einen Kopplungscode
# Auf dem anderen Rechner:
./target/release/pvnc discover                    # Hosts im LAN anzeigen
./target/release/pvnc pair "Mac mini" 123456      # Code vom Host eingeben
./target/release/pvnc view "Mac mini"             # Fenster öffnen und steuern
```

Weitere Optionen:

- `pvnc host --fps 60 --bitrate 20` – Bildrate und Bitrate (Mbit/s)
- `pvnc host --bench 30` – synthetischer Test-Stream statt Bildschirm, um das Netz zu messen
- `pvnc connect "Mac mini"` – Verbindung ohne Fenster, zeigt fps, Datenrate, RTT, Verluste

Unter macOS braucht der Host beim ersten Start die Berechtigungen **Bildschirmaufnahme**
und **Bedienungshilfen** (Systemeinstellungen > Datenschutz & Sicherheit).

Konfiguration liegt unter `~/Library/Application Support/de.pvnc.pvnc/` (macOS) bzw.
`%APPDATA%\pvnc\pvnc\config\` (Windows): `identity.key` (privater Schlüssel, nur für den
Benutzer lesbar) und `trusted.json` (gekoppelte Geräte).

Ports: UDP 47500 (Sitzung) und TCP 47500 (nur während der Kopplung). Im LAN ist keine
Router-Konfiguration nötig; ggf. fragt die macOS- bzw. Windows-Firewall beim ersten Start.

## Aufbau

Siehe [docs/ARCHITEKTUR.md](docs/ARCHITEKTUR.md).

| Crate | Aufgabe |
|---|---|
| `pvnc-proto` | Nachrichten, Eingabe-Events, Video-Fragmentierung und verlusttolerante Reassemblierung |
| `pvnc-net` | Verschlüsselter UDP-Endpunkt auf Basis von WireGuard |
| `pvnc-pair` | Kopplung (SPAKE2) und Liste vertrauter Geräte |
| `pvnc-discovery` | LAN-Suche per mDNS |
| `pvnc-media` | Bildschirmaufnahme, Hardware-Encoding, Eingabe, Videoanzeige (je Betriebssystem) |
| `pvnc-viewer` | Viewer-Fenster: Anzeige und Erfassung von Maus/Tastatur |
| `pvnc-cli` | `pvnc`: Host und Viewer in einem Programm |

## Lizenz

PVNC steht unter der [GNU General Public License v3.0 oder später](LICENSE)
(GPL-3.0-or-later). Du darfst es frei nutzen, verändern und weitergeben. Weitergegebene,
auch veränderte Versionen müssen ebenfalls unter der GPL quelloffen sein.

Eingebaute Bibliotheken: u. a. [GotaTun](https://github.com/mullvad/gotatun) (WireGuard,
BSD-3-Clause) sowie Rust-Crates unter MIT/Apache-2.0 und verwandten Lizenzen.
