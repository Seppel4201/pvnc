# Architektur

## Ziele

1. **Latenz:** < 20 ms Glas-zu-Glas im LAN bei 60 fps (1080p bis 4K).
2. **Zuverlässigkeit:** Paketverlust darf nie zum Einfrieren führen; kurze Aussetzer
   heilen sich mit dem nächsten Keyframe selbst.
3. **Sicherheit:** Ende-zu-Ende verschlüsselt und authentifiziert, ohne dass der Nutzer
   etwas konfigurieren muss.
4. **Plattformen:** macOS und Windows, jeweils Host und Viewer.

## Datenfluss

```
Host                                                         Viewer
Capture ─► Encoder ─► Fragmenter ─► WireGuard/UDP ─► Reassembler ─► Decoder ─► GPU
  ▲                                                                              │
  └──────────── Input-Injektion ◄── WireGuard/UDP ◄── Tastatur/Maus ◄────────────┘
```

| Stufe | macOS | Windows |
|---|---|---|
| Capture | ScreenCaptureKit (nur geänderte Frames, IOSurface ohne Kopie) | Desktop Duplication API / Windows.Graphics.Capture |
| Encoder | VideoToolbox, Real-Time, keine B-Frames | Media Foundation: NVENC / QuickSync / AMF |
| Decoder | VideoToolbox | Media Foundation / D3D11VA |
| Rendering | Metal | Direct3D 11 |
| Eingabe | CGEvent | SendInput |

## Transport

- Jedes Datagramm (≤ 1400 Byte Klartext) wird als WireGuard-Datenpaket verschickt.
  Eine Längenangabe (2 Byte) vor der Nutzlast trennt sie vom WireGuard-Padding.
- Ein `Endpoint` bedient beliebig viele Peers über einen UDP-Socket. Handshakes werden
  mit `parse_handshake_anon` dem Absender zugeordnet und gegen die Trust-Liste geprüft,
  bevor ein Tunnel angelegt wird. MAC1/Cookie-Prüfung und Rate-Limiting kommen von GotaTun.
- Adresswechsel (WLAN ↔ LAN, neue DHCP-Adresse) werden beim nächsten Handshake übernommen.

## Video über UDP

- Ein kodierter Frame wird in Fragmente mit 18-Byte-Kopf zerlegt
  (Frame-ID, Index, Anzahl, Keyframe-Flag, Zeitstempel).
- Der Reassembler wartet nie auf alte Daten: Ist ein neuerer Frame vollständig, gelten
  ältere unvollständige als verloren. Danach werden P-Frames bis zum nächsten Keyframe
  verworfen (kurzes Standbild statt Bildmüll) und genau einmal ein Keyframe angefordert.
- Geplant: Vorwärtsfehlerkorrektur (FEC) für große Keyframes, Intra-Refresh statt
  voller IDR-Frames, adaptive Bitrate anhand der Receiver-Reports, Paket-Pacing.

## Kopplung

1. Host zeigt einen 6-stelligen Code und öffnet TCP auf demselben Port.
2. Viewer und Host führen SPAKE2 (Ed25519) mit dem Code aus und erhalten einen
   gemeinsamen Schlüssel, ohne den Code zu übertragen.
3. Beide schicken ihren WireGuard-Public-Key verschlüsselt (ChaCha20-Poly1305) mit
   diesem Schlüssel. Ein falscher Code führt zu einem Entschlüsselungsfehler.
4. Nach 3 Fehlversuchen oder 5 Minuten schließt der Host das Kopplungsfenster.

## Fernzugriff von außen (später)

Hauptziel ist das LAN. Für Zugriff von unterwegs ohne Portfreigabe ist ein optionaler
Rendezvous-Dienst mit UDP-Hole-Punching geplant; die Verbindung bleibt dabei
Ende-zu-Ende WireGuard-verschlüsselt.
