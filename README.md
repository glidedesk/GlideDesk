<p align="center">
  <img src="src-tauri/icons/128x128@2x.png" width="100" alt="GlideDesk icon">
</p>

<h1 align="center"><a href="https://github.com/glidedesk/GlideDesk">GlideDesk</a></h1>

<p align="center">
  <b>Your iPhone's messages, calls, notifications and files - on Windows or Linux. No Mac. No relay.</b><br>
  The desktop side of Apple's Continuity, for people who don't run a Mac.<br>
  <b>No account. No third-party relay in someone's closet. Open source (GPL-3.0).</b><br>
  <b>15x Lower RAM. Zero-GC Latency.</b>
</p>

<p align="center">
  <a href="https://github.com/glidedesk/GlideDesk/releases/latest"><img alt="Release" src="https://img.shields.io/github/v/release/glidedesk/GlideDesk?color=00c853&label=Release"></a>
  <a href="https://github.com/glidedesk/GlideDesk/actions"><img alt="Build Status" src="https://img.shields.io/github/actions/workflow/status/glidedesk/GlideDesk/build-tauri.yml?branch=main&label=CI%20Build"></a>
  <img alt="Rust" src="https://img.shields.io/badge/Rust-1.78%2B-dea584?logo=rust">
  <img alt="Tauri v2" src="https://img.shields.io/badge/Tauri-v2.0-24c8db?logo=tauri">
  <img alt="Platforms" src="https://img.shields.io/badge/macOS%20%7C%20Windows%20%7C%20Linux-Supported-blue">
  <a href="LICENSE"><img alt="License: GPL-3.0" src="https://img.shields.io/badge/license-GPL--3.0-blue"></a>
</p>

<p align="center">
  <a href="#-installation--setup"><b>Quick Install</b></a> •
  <a href="#-what-is-glidedesk"><b>Architecture</b></a> •
  <a href="#-features"><b>Key Features</b></a> •
  <a href="#-building--development"><b>Build from Source</b></a> •
  <a href="CHANGELOG.md"><b>Changelog</b></a>
</p>

---

## 🚀 What's New in v3.3.0

GlideDesk `v3.3.0` introduces the **gRPC + HTTP/2 + TLS 1.3** transport layer and expands mobile continuity:

- **gRPC + HTTP/2 + TLS 1.3 Transport (`port 47802`)** — replaces the legacy WebSocket control/data channel with multiplexed `tonic` gRPC services (`GlideDeskControl`, `FileTransfer`, `ScreenStream`, `AudioStream`), Protobuf (`glidedesk.v1`) payloads, SHA-256 certificate pinning, and default-deny authentication (`PKT_HELLO` + `PKT_MESH_REFUSED`).
- **Android Companion gRPC (`grpc-okhttp`)** — migrated Android `Link.kt` / `GrpcSession.kt` to `grpc-okhttp` with shared `glidedesk.proto` codegen.
- **iPhone Continuity (AirPlay + WDA)** — adds AirPlay mirroring and WebDriverAgent (WDA) iPhone control modules.
- **Live gRPC & Cross-OS Verification** — adds `scripts/e2e/cross-os-matrix.js` (live TLS gRPC stream tests + 10-pair OS feature matrix), `scripts/e2e/mac-loopback-real.js` (authenticated macOS loopback), and `scripts/e2e/mac-win-tailnet-e2e.js` / `scripts/e2e/mac-win-fullproof.js` — a live Mac ⇄ Windows two-way proof over a Tailscale tailnet: real apps mutually authenticated, KVM takeover, clipboard and file transfer in **both directions** (SHA-256 verified on disk on each side), screen streaming, and a 10-minute authenticated gRPC soak (7/7, run 2026-12-28).

### Previous Release (v3.2.0)

- **Android companion** — a Kotlin/Compose app (Android 10+) that pairs over the `glidedesk://pair` QR scheme, shares input and files with the desktop, and ships in standard and full flavors.
- **Native Windows ARM64** — dedicated `arm64` installers and portable builds for Snapdragon X Elite and other Windows on Arm machines.
- **Linux RPM** — native `.rpm` bundles alongside `.deb` and `.AppImage`, covering Fedora, RHEL, openSUSE, and Rocky.
- **Built-in in-app updater** — streams downloads directly with visible progress (%, MB), verifies payload size and SHA-256 integrity against release notes, and safely executes in-place OS installation and relaunch.
- **Linux input & capture, native and helper-free** — keyboard/mouse injection and X11 capture are implemented directly against the X server with pure-Rust [`x11rb`](https://crates.io/crates/x11rb) (XTest + X11 query/record). The KVM engine carries no runtime dependency on `libxdo` or `libX11`.
- **Background mode on every platform** — closing the window (or launching with `--daemon`) keeps GlideDesk running in the tray. macOS becomes a menu-bar agent (no Dock icon, and no "App Running in Background" notice); Windows and Linux hide from the taskbar/Alt+Tab.
- **Honest capability reporting & safe fallback** — update progress transitions cleanly to completion or error with an instant "Release page" fallback link; Linux capture stops and downgrades its reported state if the X connection drops.

See the full [CHANGELOG](CHANGELOG.md) for details.

---

## ⚡ What is GlideDesk?

**GlideDesk** puts the desktop side of Apple's Continuity on Windows and Linux: your iPhone's iMessage/SMS, notifications, calls, camera and files, on your desktop - **no Mac, no third-party relay, no account**. It is built on **Tauri v2 and asynchronous Rust**, and it is also a full multi-device workspace: one keyboard, mouse and clipboard across Mac, Windows and Linux, with screen and audio both directions, up to three machines.

```mermaid
flowchart LR
    subgraph Desk["Physical Workspace Grid"]
        direction LR
        Mac["🍎 macOS Workstation<br/><code>(M1–M4 / Intel)</code>"]
        Win["🪟 Windows PC<br/><code>(10 / 11 64-bit)</code>"]
        Linux["🐧 Linux Rig<br/><code>(X11 / Wayland)</code>"]
    end

    Mac <===>|"gRPC HTTP/2 + TLS 1.3 (Port 47802)"| Win
    Win <===>|"Real-Time Clipboard & Input Hopping"| Linux
    Mac <===>|"UDP LAN Discovery (Port 47801)"| Linux
```

### Why not the other tools?

The honest answer, in one table. The rows that matter most to most people are at the top.

| | Jump Desktop | Parsec / TeamViewer | InputWeave / ZeroG (free KVM tools) | **GlideDesk** |
|---|---|---|---|---|
| Your iPhone's iMessage, SMS, notifications & calls on the desktop | ✗ | ✗ | ✗ | **✓ (via the open-source `tetherd` bridge)** |
| No Mac anywhere, no third-party relay in someone's closet, no account | needs macOS/iOS license | account + relay | ✓ (no phone involved) | **✓** |
| Free, open source (GPL-3.0) | ✗ (paid) | ✗ (paid) | ✓ | **✓** |
| One keyboard & mouse across Mac / Windows / Linux (the classic KVM) | ✓ | ✓ (remote-control) | ✓ | **✓** |
| Screen + audio, both directions | paid tiers | game-focused | ✗ | **✓** |
| Files + clipboard across machines | partial | ✗ | ✗ | **✓ both directions** |

The classic KVM half is the *commodity* everyone ships for free; the iPhone-bridge half is what is hard to get - and it stays in the app at no extra cost. The pointer/keyboard sharing is still fully there (Cursor and Keyboard tabs), for desks that use it.

Nothing about this is hand-waving. The cross-OS claims in the table are backed by a recorded, two-way Mac ⇄ Windows run over a Tailscale tailnet - real apps on both ends, mutually authenticated, KVM takeover, clipboard and files verified SHA-256 on disk on each side, screen streaming, and a 10-minute authenticated gRPC soak:

- Full proof (7/7) recorded: <https://jam.dev/c/77a9523f-befb-4b3b-83db-8a50feaa1898>
- Reproduce it yourself: `scripts/e2e/mac-win-fullproof.js` and `scripts/e2e/cross-os-matrix.js`

> Note: the iPhone-bridge features require the separately installed, open-source `tetherd` daemon ([zackb/tether](https://github.com/zackb/tether)); everything else in the table works with the app alone.

---

## 📥 Installation & Setup

### 🍎 macOS (Apple Silicon M1/M2/M3/M4 & Intel x86_64)

#### Option 1: 1-Line Terminal Installer (Recommended)
Automatically detects your Mac's CPU architecture (Apple Silicon vs. Intel), downloads the latest DMG, bypasses Gatekeeper quarantine, and cleanly updates running instances:
```bash
curl -fsSL https://raw.githubusercontent.com/glidedesk/GlideDesk/main/mac/scripts/install.sh | bash
```

#### Option 2: Homebrew Cask
```bash
brew install --cask glidedesk/tap/glidedesk
```
Or add the tap first:
```bash
brew tap glidedesk/tap
brew install --cask glidedesk
```

#### Option 3: Manual Direct Download
- **Universal Build (Apple Silicon & Intel Macs):** [`GlideDesk_3.2.0_universal.dmg`](https://github.com/glidedesk/GlideDesk/releases/download/v3.2.0/GlideDesk_3.2.0_universal.dmg) (21 MB)

---

### 🪟 Windows (10 / 11 64-bit)

#### Option 1: 1-Line PowerShell Silent Installer (Fastest & Recommended)
Automatically downloads, verifies, and silently installs or updates GlideDesk without reboot prompts.

In **PowerShell**:
```powershell
irm https://raw.githubusercontent.com/glidedesk/GlideDesk/main/windows/scripts/install.ps1 | iex
```

Or from **Command Prompt (`cmd.exe`)** / **Win + R Run Dialog**:
```cmd
powershell -ExecutionPolicy Bypass -Command "iex (irm https://raw.githubusercontent.com/glidedesk/GlideDesk/main/windows/scripts/install.ps1)"
```

#### Option 2: WinGet (Windows Package Manager)
Once indexed in the Microsoft Community Repository:
```powershell
winget install GlideDesk.GlideDesk
```
Or install immediately via the direct manifest:
```powershell
winget install --manifest "https://raw.githubusercontent.com/glidedesk/GlideDesk/main/winget/GlideDesk.GlideDesk.singleton.yaml"
```

#### Option 3: Manual Direct Download
- **Standard Installer (`.exe`, x64):** [`GlideDesk_3.2.0_x64-setup.exe`](https://github.com/glidedesk/GlideDesk/releases/download/v3.2.0/GlideDesk_3.2.0_x64-setup.exe)
- **Standard Installer (`.exe`, ARM64):** [`GlideDesk_3.2.0_arm64-setup.exe`](https://github.com/glidedesk/GlideDesk/releases/download/v3.2.0/GlideDesk_3.2.0_arm64-setup.exe)
- **Portable Standalone (`.exe`, Zero-Install, x64):** [`GlideDesk-portable-x64.exe`](https://github.com/glidedesk/GlideDesk/releases/download/v3.2.0/GlideDesk-portable-x64.exe)
- **Portable Standalone (`.exe`, Zero-Install, ARM64):** [`GlideDesk-portable-arm64.exe`](https://github.com/glidedesk/GlideDesk/releases/download/v3.2.0/GlideDesk-portable-arm64.exe)

---

### 🐧 Linux (Ubuntu, Debian, Fedora, Arch, openSUSE)

#### Option 1: Universal 1-Line Installer (Recommended)
Auto-detects your distribution's native package manager (`apt` for `.deb`, or installs standalone `.AppImage` with desktop entry):
```bash
curl -fsSL https://raw.githubusercontent.com/glidedesk/GlideDesk/main/linux/scripts/install.sh | bash
```

#### Option 2: Manual Package Download & Terminal Commands
- **Universal AppImage (Recommended for all Linux distros — Fedora, Arch, openSUSE, Ubuntu, Debian):**
  ```bash
  curl -fSL -O https://github.com/glidedesk/GlideDesk/releases/download/v3.2.0/GlideDesk_3.2.0_amd64.AppImage
  chmod +x GlideDesk_3.2.0_amd64.AppImage
  ./GlideDesk_3.2.0_amd64.AppImage
  ```
- **Debian / Ubuntu / Pop!_OS / Linux Mint (`.deb` Package):**
  ```bash
  curl -fSL -O https://github.com/glidedesk/GlideDesk/releases/download/v3.2.0/GlideDesk_3.2.0_amd64.deb
  sudo dpkg -i GlideDesk_3.2.0_amd64.deb || sudo apt-get install -f -y
  ```
- **Fedora / RHEL / openSUSE / Rocky (`.rpm` Package):**
  ```bash
  curl -fSL -O https://github.com/glidedesk/GlideDesk/releases/download/v3.2.0/GlideDesk-3.2.0-1.x86_64.rpm
  sudo rpm -i GlideDesk-3.2.0-1.x86_64.rpm || sudo dnf install -y GlideDesk-3.2.0-1.x86_64.rpm
  ```

---

### 📱 Android Companion (Android 10+)

Two builds ship for the Android companion (same application id and signature, so one installs over the other):

| Build | Permissions | Purpose |
| :--- | :--- | :--- |
| **Standard** (`GlideDesk-3.2.0.apk`) | None beyond the basics | What most people download. No notification access, SMS, or Accessibility — so Play Protect never blocks it. |
| **Full** (`GlideDesk-3.2.0-full.apk`) | Notifications, Messages, Accessibility | Installed by the computer over wireless debugging, which Play Protect does not check. Adds phone notifications, Messages, and mouse/keyboard without ADB. |

#### Option 1: Install the Computer-Side Companion
Open **GlideDesk on your computer → Phone → Install**, which pushes the matching build over wireless debugging.

#### Option 2: Manual APK Sideload
- **Standard:** [`GlideDesk-3.2.0.apk`](https://github.com/glidedesk/GlideDesk/releases/download/v3.2.0/GlideDesk-3.2.0.apk)
- **Full:** [`GlideDesk-3.2.0-full.apk`](https://github.com/glidedesk/GlideDesk/releases/download/v3.2.0/GlideDesk-3.2.0-full.apk)

Pair by scanning the QR code shown under **GlideDesk on your computer → Pair with a QR code**, or by typing the 6-digit code.

---

## ✨ Features

The headline half is the **iPhone bridge** - iMessage/SMS, notifications, calls, camera and files on your desktop, with no Mac and no relay (the open-source `tetherd` daemon; see [Installation](#-installation--setup)). Everything below is the multi-device workspace it rides on: one keyboard, mouse, screen, audio and clipboard across Mac / Windows / Linux.

- **Single-Window Edge Handoff (Move Any App to Another PC)**:
  - Drag any window's titlebar across your screen edge while holding `Ctrl` (Windows/Linux) or `Cmd` (macOS) to move just that application to your adjacent computer.
  - Source window is safely parked offscreen at `(-32000, -32000)` without render throttling or GPU slowdown.
  - Target machine displays a dedicated floating canvas with full bi-directional input forwarding (mouse, keyboard, scroll wheel).
- **Dual-Input & Touchpad Gesture Isolation (No Minimization Echoes)**:
  - Strict 3-state machine (`home`, `driving`, `driven`) resolves input collisions when an external mouse on one machine is used alongside a laptop touchpad on another.
  - Windows multi-finger touchpad gestures (like 3-finger swipe down / `Win+D`) stay local and are isolated from triggering destructive `Cmd+M` / `Cmd+H` minimize/hide actions on macOS.
- **Multi-Device Mesh Grid (3+ Workstations Simultaneously)**:
  - Connect 3+ Macs, Windows PCs, and Linux workstations into an interconnected workspace grid.
- **Crash-Safe Self-Healing Watchdog**:
  - Continuous 12-second heartbeat watchdog monitors connection stability.
  - If a remote computer disconnects or loses network link while a window is parked, GlideDesk automatically unparks and restores all windows to your local monitor.
- **Seamless Monitor Edge-Crossing**:
  - Glide your cursor naturally across physical screens (Left, Right, Top, Bottom) with configurable border zones.
- **Zero-GC Determinism**:
  - High-performance Rust async engine with bounded channel streaming and motion delta coalescing for fluid 144Hz+ tracking.
- **Unified Real-Time Clipboard**:
  - Copy text or images on Mac, paste immediately on Windows or Linux, with built-in loopback echo suppression.
- **Instant LAN Discovery & Conflict Detection**:
  - Automatic peer discovery on UDP port `47801` without typing IP addresses, with intelligent detection and user notifications for busy ports.
- **Ultra-Light System Tray & Background Presentation**:
  - Runs in the background using under 30 MB of RAM.
  - Background presentation dynamically adapts per platform when the window is closed or launched daemonized (`--daemon`):
    - **macOS**: Switches to `ActivationPolicy::Accessory` (menu-bar agent without Dock icon or Cmd+Tab entry).
    - **Windows**: Excludes the window from the Taskbar and Alt+Tab switcher (`set_skip_taskbar(true)`).
    - **Linux**: Sets the window manager `_NET_WM_STATE_SKIP_TASKBAR` hint (note: some Wayland compositors ignore client-side taskbar hints; standard X11 window managers respect it).
- **Built-in In-App Updater & Seamless Upgrades**:
  - **In-App Flow**: Detects newer versions via GitHub Releases API, streams downloads directly to a per-user temporary directory with visible progress (% and MB) without memory buffering, verifies payload size and SHA-256 integrity, and performs automated in-place installation and relaunch.
  - **Identical UI & Safe Fallback**: The About tab never gets stuck in "Checking...". It cleanly presents downloading, verifying, installing, and restarting states. On any network, checksum, or filesystem error, a dedicated "Release page" fallback button appears to open the release in your browser.
  - **Platform-Specific Installation**:
    - **macOS**: Mounts the DMG, checks write access to `/Applications` (failing fast with instructions to move GlideDesk to `/Applications` if non-writable), replaces `/Applications/GlideDesk.app`, strips quarantine flags (`xattr -cr`), ad-hoc re-signs, terminates the running instance, and relaunches the upgraded application.
      > *Gatekeeper Note*: Community builds are ad-hoc signed and not Apple-notarized; first launch after install may require approval under *System Settings → Privacy & Security → Open Anyway*.
    - **Windows**: Executes the NSIS `-setup.exe` installer with `/SILENT /FORCECLOSEAPPLICATIONS /RESTARTAPPLICATIONS`, prompting UAC elevation if required. The zero-install portable executable (`GlideDesk-portable-x64.exe`) is rejected from auto-install since it ignores silent installer flags.
    - **Linux**: Installs `.AppImage` directly to a user-writable, executable directory (`$XDG_DATA_HOME` or `~/.local/bin`, avoiding `/tmp` which may be mounted `noexec`), marks it executable (`chmod +x`), spawns the new version, and terminates the running instance (handling both `glidedesk` and `GlideDesk.AppImage` process names).
  - *Observation Status*: Automated installer scripts and plan generation are covered by unit tests across all three platforms; actual live binary replacement on physical hardware is verified on macOS development hosts and *awaiting real-device observation* on bare-metal Windows and Linux targets.

---

### 📱 Mobile Companion (Android & iPhone)

- **Android Companion (Shipped)**: Kotlin/Compose app using `grpc-okhttp` over TLS 1.3 (`port 47802`) for cursor/keyboard input, clipboard sync, notifications, and chunked file transfer.
- **iPhone Continuity (Beta)**: AirPlay mirroring and WebDriverAgent (WDA) control modules.

---

## 🛠️ Building & Development

### Prerequisites
- [Rust toolchain](https://rustup.rs/) (stable)
- Node.js 18+
- On Linux: `libwebkit2gtk-4.1-dev libayatana-appindicator3-dev`
- On Windows: WebView2 (pre-installed on Windows 10/11)

### Quick Start
```bash
# Clone the repository
git clone https://github.com/glidedesk/GlideDesk.git
cd glidedesk

# Install dependencies
npm install

# Run in development mode
npm run dev

# Run all test suites (Rust engine + JS suites)
npm test

# Fast tests (Rust backend + JS suites)
npm run test:fast

# Build production package
npm run build
```

---

## 📜 License

GlideDesk is free and open-source software licensed under the [GNU General Public License v3.0](LICENSE).
