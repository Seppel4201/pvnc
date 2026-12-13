# PVNC

Schneller, sicherer Remote-Desktop für macOS und Windows. Gedacht für das lokale Netz:
keine Portfreigaben, kein Server, kein Abo.

**Status:** Kern fertig (Protokoll, WireGuard-Transport, Kopplung, LAN-Suche).
Bildschirmaufnahme, Hardware-Encoding und der grafische Viewer folgen.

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

## Ausprobieren (Kommandozeile)

Voraussetzung: [Rust](https://rustup.rs) ≥ 1.95.

```sh
cargo build --release
# Auf dem Rechner, der gesteuert werden soll:
./target/release/pvnc host --pair --bench 30      # zeigt Kopplungscode, sendet Test-Stream mit 30 Mbit/s
# Auf dem anderen Rechner:
./target/release/pvnc discover                    # Hosts im LAN anzeigen
./target/release/pvnc pair "Mac mini" 123456      # Code vom Host eingeben
./target/release/pvnc connect "Mac mini"          # misst fps, Datenrate, RTT, Verluste
```

`--bench` sendet synthetische Frames in realistischer Größe, um das Netz zu messen,
solange die echte Bildschirmaufnahme noch nicht eingebaut ist.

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
| `pvnc-cli` | Kommandozeilen-Host/-Viewer zum Testen |

Lizenz: MPL-2.0
