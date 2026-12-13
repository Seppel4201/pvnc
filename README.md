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
  <b>Remote desktop with just an address, a user name and a password.</b><br>
  Connect to the screen sharing that the other computer already has built in: nothing to install there.<br>
  For the last bit of speed, PVNC's own host mode streams low-latency H.264 through built-in WireGuard.<br>
  One program. No port forwarding, no server, no account, no subscription.
</p>

<p align="center">
  <a href="#install">Install</a> ·
  <a href="#two-ways-to-connect">Direct or host mode</a> ·
  <a href="#connected-in-a-minute">Quick start</a> ·
  <a href="#security">Security</a> ·
  <a href="https://seppel4201.github.io/pvnc/">Website</a>
</p>

---

<p align="center">
  <img src="docs/img/viewer.png" alt="PVNC viewer window showing a remote Linux desktop at 60 fps; the title bar shows frame rate, data rate and latency" width="900">
  <br><sub>The viewer showing a remote Linux desktop. The title bar shows frame rate, data rate and round-trip time live.</sub>
</p>

## Two ways to connect

| | **Direct** (default) | **PVNC host mode** |
|---|---|---|
| On the other computer | nothing: its built-in screen sharing | PVNC, sharing turned on |
| Targets | macOS (Screen Sharing), Windows Pro (Remote Desktop), Linux (GNOME Remote Desktop, xrdp, VNC servers) | macOS, Windows, Linux |
| Login | that computer's user name and password | that computer's user name and password |
| Picture | RDP (RemoteFX) or VNC (ZRLE), drawn on the GPU | H.264 video over UDP, hardware encoding on the Mac |
| Encryption | RDP: whole session (TLS). Mac/VNC: login only; use it in your own network or through a VPN | WireGuard, always on |
| Best for | quick help, servers you do not want to install anything on | daily work, video, the smoothest feel |

**Direct** is the start window's main form: type the address, user name and password, click **Connect**. PVNC finds out by itself whether the other computer speaks Remote Desktop (RDP, port 3389) or VNC (port 5900).

## Why PVNC?

Classic VNC sends image tiles over TCP. Motion stutters, and one lost packet holds everything up. PVNC works like streaming and gaming tools: the screen is encoded as video and sent over UDP.

- ⚡ **Low latency.** Hardware encoding on the Mac (VideoToolbox), a lean pipeline on Windows and Linux. The viewer drops stale frames instead of waiting for them.
- 🔒 **WireGuard built in.** Every connection runs through a WireGuard tunnel inside the program itself. No VPN client, no drivers, no admin rights.
- 🏠 **No port forwarding.** Devices find each other on the local network automatically (mDNS and a network scan). Nothing to configure on the router.
- 🧩 **Nothing to install on the target.** In direct mode PVNC talks to the screen sharing the system already has: Screen Sharing on macOS, Remote Desktop on Windows and GNOME. Turn it on once and connect.
- 🖥️ **macOS, Windows, Linux.** Every computer can control others with a single program; in host mode every computer can also be controlled.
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

You don't have to look these up: the start window shows the right line for each system under *Install PVNC on another computer*, with a copy button.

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

| System | Control others | Be controlled directly (nothing installed) | Be controlled in host mode |
|---|:---:|---|---|
| macOS | ✅ | ✅ built-in Screen Sharing | ✅ ScreenCaptureKit + VideoToolbox (hardware) |
| Windows 10/11 | ✅ | ✅ built-in Remote Desktop (Pro, Enterprise, Education; not Home) | ✅ Desktop Duplication + OpenH264 |
| Linux, X11 | ✅ | ✅ xrdp, or a VNC server (x11vnc, TigerVNC) | ✅ X11 (MIT-SHM) + OpenH264 |
| Linux, Wayland | ✅ | ✅ GNOME Remote Desktop (RDP), KDE Desktop Sharing (VNC) | ✅ Desktop portal + PipeWire (GNOME, KDE; view only on wlroots) |

## Connected in a minute

**1. On the computer you want to control,** turn on its built-in screen sharing once. Nothing gets installed there.

| Target | Where to turn it on | Log in with |
|---|---|---|
| Mac | System Settings > General > Sharing > **Screen Sharing** (the *i* next to it limits access to certain users) | the Mac's user name and password |
| Windows Pro | Settings > System > **Remote Desktop** | the Windows user name and password (Microsoft account: its e-mail address and password) |
| Ubuntu / GNOME | Settings > System > **Remote Desktop** (Remote Login, or Desktop Sharing with its own user name and password) | the user name and password shown there |
| Linux with xrdp | `sudo apt install xrdp` | the Linux user name and password |
| KDE, x11vnc, other VNC servers | the server's own settings | leave the user name empty, enter the VNC password |

**2. On your computer:** start `pvnc` with a double-click. Enter the address (IP or name, e.g. `mac-mini.local`), the user name and password, and click **Connect**.

<p align="center"><img src="docs/img/connect.png" alt="Start window: Connect to a computer with the fields Computer, User name and Password and a Connect button" width="460"></p>

**3. Go.** The window with the remote screen opens; mouse and keyboard work right away. The title bar shows pictures per second and the data rate.

PVNC remembers the address and user name, never the password.

### Host mode: PVNC on both computers

For the smoothest picture, or to control a computer without built-in screen sharing (e.g. Windows Home), run PVNC on both sides. Open *PVNC host mode* in the start window:

1. On the computer you want to control, click **Start sharing** (or install it with the `--share` line above, then it shares after every login).
2. On your computer, the list shows every PVNC computer on the network (**Scan network** scans again). Click **Connect**, or enter its IP address by hand.
3. Log in with the user name and password of the other computer. Tick **Stay logged in** and your device connects without asking from then on.

<p align="center"><img src="docs/img/login.png" alt="Login dialog for the computer Office-PC: user name, password and a stay-logged-in checkbox" width="460"></p>

**Other networks (VLANs):** Under *Scan more networks (VLANs)* you can add networks behind the router, e.g. `192.168.20.0/24`. The firewall between the networks must allow UDP 47500 and 47501 as well as TCP 47500 (for logging in).


<details>
<summary><b>Prefer the command line?</b></summary>

```sh
# Direct: the target's built-in screen sharing, nothing installed there
pvnc direct 192.168.1.20 -u anna      # asks for the password; finds out RDP or VNC
pvnc direct 192.168.1.30 -u anna --protocol rdp

# Host mode: computer to be controlled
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

For games, or when both sides use the same layout, there is **key position** mode. Then the host's layout decides. Switch it in the start window under *Keyboard* or with `pvnc view --keyboard scancode "Name"` or `--keyboard text`. The choice is remembered.

## Security

**Direct mode, Remote Desktop (Windows, GNOME, xrdp)**

- The whole session runs through TLS. The login uses Network Level Authentication (CredSSP) where the target supports it, so the password is checked before a desktop is even started, and it is bound to the target's TLS key.
- These computers use self-signed certificates. PVNC remembers each target's certificate on the first connection (like SSH) and refuses to connect if it changes later. After reinstalling a target, accept its new certificate once with `pvnc direct <address> --new-certificate`.
- PVNC never offers the old "standard RDP security", which has no real encryption.

**Direct mode, Mac and VNC**

- On a Mac the login uses Apple's own method for Screen Sharing: user name and password are encrypted with a key agreed by Diffie-Hellman (AES-128) and checked by macOS itself. PVNC never stores the password.
- PVNC never sends an account password over the classic VNC password method (DES, 8 characters). That method is only used when you leave the user name empty, for servers that have their own VNC password.
- The picture and the keystrokes after the login are **not encrypted**, as with any standard VNC connection. Use direct mode in your own network, or through a VPN (for example WireGuard on your router) when you are away.

**Host mode**

- **WireGuard** (Noise IK, Curve25519, ChaCha20-Poly1305) via Mullvad's [GotaTun](https://github.com/mullvad/gotatun), built into the program.
- **Login with the host's user account:** The host checks user name and password with its operating system (Windows `LogonUser`, PAM on macOS and Linux). PVNC stores no passwords.
- **The password only leaves your device encrypted,** to the host's public key (X25519 + ChaCha20-Poly1305), so only the real host can read it. If the viewer already knows the host and its key has changed, it does not send the password at all. On the very first login the start window shows the host's fingerprint (like SSH).
- **Protection against guessing:** The host waits 2 seconds after every wrong password. After 5 failed attempts the address is locked out for 10 minutes.
- **Stay logged in:** When ticked, the host remembers your device's key. Otherwise the login lasts for the next session only and is discarded afterwards (also after 2 minutes if no session follows).
- **Only logged-in devices** get through. The endpoint drops unknown handshakes before it creates any state.
- Discovery (mDNS/Bonjour and the network scan on UDP 47501) only reveals name, port and public key. The host answers scan requests from private networks only.
- **Ports:** direct mode uses TCP 3389 (Remote Desktop) or TCP 5900 (Screen Sharing, VNC) on the target. Host mode uses UDP 47500 for sessions, UDP 47501 for the network scan, TCP 47500 for logging in. No router configuration is needed on the LAN. The firewall may ask on first start.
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
| `pvnc-rdp` | Remote Desktop client (built on [IronRDP](https://github.com/Devolutions/IronRDP)) for Windows, GNOME and xrdp targets |
| `pvnc-rfb` | VNC client for the screen sharing built into the target, including Apple's login |
| `pvnc-proto` | Messages, input events, video fragmentation and loss-tolerant reassembly |
| `pvnc-net` | Encrypted UDP endpoint based on WireGuard |
| `pvnc-pair` | Encrypted login and the list of trusted devices |
| `pvnc-auth` | Password check against the operating system (Windows, PAM) |
| `pvnc-discovery` | LAN discovery via mDNS and network scan |
| `pvnc-media` | Screen capture, encoding, input and video display per operating system |
| `pvnc-viewer` | Viewer window: video or picture display on the GPU, capture of mouse and keyboard |
| `pvnc-cli` | `pvnc`: host and viewer in one program |

Contributions are welcome. Please report bugs and requests as an [issue](../../issues).

## License

PVNC is licensed under the [GNU General Public License v3.0 or later](LICENSE). You may use, modify and share it freely. Distributed versions, modified or not, must also be open source under the GPL.

Bundled libraries include [GotaTun](https://github.com/mullvad/gotatun) (WireGuard, BSD-3-Clause), [OpenH264](https://github.com/cisco/openh264) (BSD-2-Clause) and Rust crates under MIT, Apache-2.0 and related licenses.
