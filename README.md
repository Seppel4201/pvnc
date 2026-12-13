<p align="center">
  <img src="docs/img/banner.png" alt="PVNC – fast, secure remote desktop with built-in WireGuard" width="100%">
</p>

<p align="center">
  <a href="../../releases/latest"><img alt="Download" src="https://img.shields.io/github/v/release/Seppel4201/pvnc?label=Download&color=22d3ee"></a>
  <a href="../../actions/workflows/ci.yml"><img alt="CI" src="https://github.com/Seppel4201/pvnc/actions/workflows/ci.yml/badge.svg"></a>
  <a href="LICENSE"><img alt="License: GPL-3.0" src="https://img.shields.io/badge/License-GPL--3.0-a78bfa"></a>
  <img alt="Platforms" src="https://img.shields.io/badge/macOS%20%C2%B7%20Windows%20%C2%B7%20Linux-1f2a44">
</p>

<p align="center">
  <b>Remote desktop that feels local.</b><br>
  The screen is streamed as low-latency H.264 video, encrypted with WireGuard built into the program.<br>
  One program. No port forwarding, no server, no account, no subscription.
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#connected-in-a-minute">Quick start</a> ·
  <a href="#security">Security</a> ·
  <a href="https://seppel4201.github.io/pvnc/">Website</a>
</p>

---

<p align="center">
  <img src="docs/img/viewer.png" alt="PVNC viewer window showing a remote Linux desktop at 60 fps; the title bar shows frame rate, data rate and latency" width="900">
  <br><sub>The viewer showing a remote Linux desktop. The title bar shows frame rate, data rate and round-trip time live.</sub>
</p>

## Why PVNC?

Classic VNC sends image tiles over TCP. Motion stutters, and one lost packet holds everything up. PVNC works like streaming and gaming tools: the screen is encoded as video and sent over UDP.

- ⚡ **Low latency.** Hardware encoding on the Mac (VideoToolbox), a lean pipeline on Windows and Linux. The viewer drops stale frames instead of waiting for them.
- 🔒 **WireGuard built in.** Every connection runs through a WireGuard tunnel inside the program itself. No VPN client, no drivers, no admin rights.
- 🏠 **No port forwarding.** Devices find each other on the local network automatically (mDNS and a network scan). Nothing to configure on the router.
- 🖥️ **macOS, Windows, Linux.** Every computer can control and be controlled, with a single program.
- 🔑 **Your existing account.** Log in with the user name and password of the other computer. No extra passwords to manage.
- ⌨️ **Your keyboard layout wins.** QWERTZ, AZERTY, umlauts, AltGr: what you type is what arrives, whatever layout the other computer uses.
- 🆓 **Free and open.** GPL-3.0, written in Rust. No account, no telemetry, no cloud in between.

| | Classic VNC | PVNC |
|---|---|---|
| Image | Tiles, software compression | H.264 video (hardware on the Mac) |
| Transport | TCP, the viewer requests frames | UDP, the host sends every frame right away |
| Packet loss | blocks everything | the affected frame is dropped, a new keyframe is requested |
| Encryption | depends on server and settings | WireGuard, always on |
| Setup | IP address, port, separate VNC password | automatic discovery, log in with the existing user account |

## Install

Paste one line and press Enter. It downloads the latest version, adds PVNC to the start menu (or Applications) and starts it. Run it again at any time to update.

**Windows** (in PowerShell):

```powershell
irm https://seppel4201.github.io/pvnc/install.ps1 | iex
```

**macOS and Linux** (in Terminal):

```sh
curl -fsSL https://seppel4201.github.io/pvnc/install.sh | sh
```

**For a computer you want to control** (it shares itself after every login):

```powershell
$env:PVNC_SHARE=1; irm https://seppel4201.github.io/pvnc/install.ps1 | iex
```

```sh
curl -fsSL https://seppel4201.github.io/pvnc/install.sh | sh -s -- --share
```

You don't have to look these up: the start window shows the right line for each system under *PVNC auf einem anderen Rechner installieren* (install PVNC on another computer), with a copy button.

**Updates follow you.** When you connect with a newer PVNC, the computer you control updates itself to exactly your version. It only installs files that were built and signed by this repository's release workflow (Ed25519 signature over version, system and SHA-256; see [`crates/pvnc-update`](crates/pvnc-update/src/lib.rs)), never an older version. Turn it off with `"no_auto_update": true` in `settings.json`.

### Manual download

| System | File | Note |
|---|---|---|
| **Windows** 10/11 (64-bit) | [`pvnc-windows-x64.zip`](../../releases/latest/download/pvnc-windows-x64.zip) | Single exe, no installation |
| **macOS** (Apple Silicon) | [`pvnc-macos-arm64.zip`](../../releases/latest/download/pvnc-macos-arm64.zip) | First start: right-click > Open |
| **Linux** (x86-64) | [`pvnc-linux-x64.tar.gz`](../../releases/latest/download/pvnc-linux-x64.tar.gz) | X11 and Wayland. Ubuntu 24.04, Debian 13, Fedora 40 or newer (needs PipeWire) |

All versions are listed under [Releases](../../releases). Unpack and start `pvnc` or `pvnc.exe`; a double-click is enough. No installation is needed.

> **macOS:** The app is not signed by Apple yet. A manual download has to be opened the first time with right-click > Open, or run `xattr -d com.apple.quarantine pvnc` in Terminal (the install line above does this for you). The host needs the **Screen Recording** and **Accessibility** permissions (System Settings > Privacy & Security). Because the app is not signed by Apple, macOS may ask for these permissions again after an update.

> **Linux with Wayland:** When the host starts, the desktop asks once whether the screen and input may be shared. The permission is remembered.

> **Windows:** The Windows firewall asks the first time the host starts. Allow it for "Private networks". Apps running with administrator rights only accept input if pvnc runs as administrator too.

### Platform status

| System | Control others (viewer) | Be controlled (host) |
|---|:---:|---|
| macOS (Apple Silicon) | ✅ | ✅ ScreenCaptureKit + VideoToolbox (hardware) |
| Windows 10/11 | ✅ | ✅ Desktop Duplication + OpenH264 |
| Linux, X11 | ✅ | ✅ X11 (MIT-SHM) + OpenH264 |
| Linux, Wayland | ✅ | ✅ Desktop portal + PipeWire (GNOME, KDE; view only on wlroots) |

## Connected in a minute

**1. Start `pvnc` on both computers with a double-click.** The start window opens. On the computer you want to control, click **Freigabe starten** (start sharing).

**2. On your computer:** The window lists every PVNC computer on the network (**Netzwerk scannen** scans again). Click **Verbinden** (connect) next to the computer you want, or enter its IP address by hand.

<p align="center"><img src="docs/img/start.png" alt="Start window: the computer Büro-PC was found, with network scan, connect by IP address, sharing and keyboard settings" width="460"></p>

**3. Log in.** Enter the user name and password you use to sign in on the other computer (its Windows, Mac or Linux account). Tick **Angemeldet bleiben** (stay logged in) and your device connects without asking from then on. Without it, PVNC asks for the password on every connection.

<p align="center"><img src="docs/img/login.png" alt="Login dialog for the computer Büro-PC: user name, password and a stay-logged-in checkbox" width="460"></p>

**4. Go.** The window with the remote screen opens; mouse and keyboard work right away.

**Other networks (VLANs):** Under *Weitere Netze scannen* (scan other networks) you can add networks behind the router, e.g. `192.168.20.0/24`. The firewall between the networks must allow UDP 47500 and 47501 as well as TCP 47500 (for logging in).

> The app's interface is currently in German. The labels above are given with their English meaning.

<details>
<summary><b>Prefer the command line?</b></summary>

```sh
# Computer to be controlled
pvnc host                              # share; log in with an account of this computer

# Your computer
pvnc discover                          # list PVNC computers on the network
pvnc login "Mac mini" -u anna --keep   # log in and stay logged in (name or IP)
pvnc view "Mac mini"                   # open the window and take control (asks for the password otherwise)
```

| Command | Purpose |
|---|---|
| `pvnc host --fps 60 --bitrate 20` | Host frame rate and bitrate (Mbit/s) |
| `pvnc host --bench 30` | Send a test stream instead of the screen to measure the network |
| `pvnc connect "Mac mini"` | Connect without a window: shows fps, data rate, round-trip time, loss |
| `pvnc devices` / `pvnc forget "Name"` | List known devices or forget one |
| `pvnc id` | Show this device's name and fingerprint |

</details>

## Keyboard

The default is **text mode**: what you type arrives as characters. The layout of the computer you sit at counts, for example QWERTZ with ä, ö, ü, ß and @ on AltGr, whatever layout the other computer uses. Shortcuts (Ctrl, Cmd or Win plus a key) and special keys (Enter, arrows, F keys) are sent as key positions.

For games, or when both sides use the same layout, there is **key position** mode. Then the host's layout decides. Switch it in the start window under *Tastatur* (keyboard) or with `pvnc view --keyboard scancode "Name"` or `--keyboard text`. The choice is remembered.

## Security

- **WireGuard** (Noise IK, Curve25519, ChaCha20-Poly1305) via Mullvad's [GotaTun](https://github.com/mullvad/gotatun), built into the program.
- **Login with the host's user account:** The host checks user name and password with its operating system (Windows `LogonUser`, PAM on macOS and Linux). PVNC stores no passwords.
- **The password only leaves your device encrypted,** to the host's public key (X25519 + ChaCha20-Poly1305), so only the real host can read it. If the viewer already knows the host and its key has changed, it does not send the password at all. On the very first login the start window shows the host's fingerprint (like SSH).
- **Protection against guessing:** The host waits 2 seconds after every wrong password. After 5 failed attempts the address is locked out for 10 minutes.
- **Stay logged in:** When ticked, the host remembers your device's key. Otherwise the login lasts for the next session only and is discarded afterwards (also after 2 minutes if no session follows).
- **Only logged-in devices** get through. The endpoint drops unknown handshakes before it creates any state.
- Discovery (mDNS/Bonjour and the network scan on UDP 47501) only reveals name, port and public key. The host answers scan requests from private networks only.
- **Ports:** UDP 47500 for sessions, UDP 47501 for the network scan, TCP 47500 for logging in. No router configuration is needed on the LAN. The firewall may ask on first start.
- Keys and known devices are stored readable only by your user in `~/Library/Application Support/de.pvnc.pvnc/` (macOS), `%APPDATA%\pvnc\pvnc\config\` (Windows) or `~/.config/pvnc/` (Linux).

## Building from source

Requirements: [Rust](https://rustup.rs) 1.95 or newer; on Linux also a C++ compiler, clang and the PipeWire headers (Debian/Ubuntu: `sudo apt install build-essential clang libpipewire-0.3-dev`).

```sh
git clone https://github.com/Seppel4201/pvnc
cd pvnc
cargo build --release      # result: target/release/pvnc
```

Code layout (details in [docs/ARCHITEKTUR.md](docs/ARCHITEKTUR.md), German):

| Crate | Purpose |
|---|---|
| `pvnc-proto` | Messages, input events, video fragmentation and loss-tolerant reassembly |
| `pvnc-net` | Encrypted UDP endpoint based on WireGuard |
| `pvnc-pair` | Encrypted login and the list of trusted devices |
| `pvnc-auth` | Password check against the operating system (Windows, PAM) |
| `pvnc-discovery` | LAN discovery via mDNS and network scan |
| `pvnc-media` | Screen capture, encoding, input and video display per operating system |
| `pvnc-viewer` | Viewer window: display and capture of mouse and keyboard |
| `pvnc-cli` | `pvnc`: host and viewer in one program |

Contributions are welcome. Please report bugs and requests as an [issue](../../issues).

## License

PVNC is licensed under the [GNU General Public License v3.0 or later](LICENSE). You may use, modify and share it freely. Distributed versions, modified or not, must also be open source under the GPL.

Bundled libraries include [GotaTun](https://github.com/mullvad/gotatun) (WireGuard, BSD-3-Clause), [OpenH264](https://github.com/cisco/openh264) (BSD-2-Clause) and Rust crates under MIT, Apache-2.0 and related licenses.
