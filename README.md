# <picture><source media="(prefers-color-scheme: dark)" srcset="src/brand/wordmark-dark.svg"><img src="src/brand/wordmark.svg" width="234" alt="Freefall"></picture>

[![CI](https://github.com/colonelpanic8/freefall/actions/workflows/ci.yml/badge.svg)](https://github.com/colonelpanic8/freefall/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-edition%202024-orange.svg)](Cargo.toml)
[![Platforms](https://img.shields.io/badge/platform-Linux%20%7C%20Windows%20%7C%20Android-informational.svg)](#supported-environments)

**freefall** is a native Rust client that connects a Linux, Windows, or Android device directly to **OpenAI Skydive's WebRTC wire protocol (`/realtime/sd`)**, rather than wrapping a screenshot API. It streams H.264 video and Opus audio over WebRTC, receives commands on the pre-negotiated SCTP data channel, renders transparent click-through ink annotations on your desktop without stealing keyboard focus, and executes keyboard, pointer, and launcher actions. Ask a question by voice or text and it can highlight a control, draw an explanation on screen, or operate apps directly.

> **Disclaimer:** This is an unofficial client for an undocumented service. You need a signed-in Codex account with Skydive access. Live sessions stream screen video to the service, can interact with windows and signed-in apps, and consume account usage. Close sensitive windows before connecting.

[Watch two spoken requests](https://drive.google.com/file/d/11KsSPFSgt5A0PW3ROkW3tcYDNkO2HjT8/view) · [See the browser, editor, and drawing demos](https://drive.google.com/drive/folders/1OHyPtXl04xBm7VXD9hBJHuG6OQ30b1xZ)

[**Download Freefall for Linux or Windows**](https://github.com/colonelpanic8/freefall/releases/latest)

---

## Supported environments

| Environment | Screen capture | Click-through ink overlay | Input & hotkeys | Audio (`--mic` / playback) |
|---|---|---|---|---|
| **Linux — Hyprland** *(Wayland)* | `grim` (focused output) | `wlr-layer-shell` + fractional scaling | `hyprctl`, `freefall-wayland`, `wtype`/`ydotool`, launcher (`dms`/`fuzzel`/`rofi`/`wofi`), auto Super shortcut discovery | PulseAudio / PipeWire-Pulse (`pacat`) |
| **Linux — Sway** *(Wayland)* | `grim` | `wlr-layer-shell` + fractional scaling | Compositor-scoped `freefall-wayland` + `wtype` | PulseAudio / PipeWire-Pulse (`pacat`) |
| **Linux — KDE Plasma** *(Wayland)* | XDG Desktop Portal `ScreenCast` + PipeWire (`restore_token`) | `wlr-layer-shell` (`xdg-output` monitor matching + fractional scaling) | Combined `RemoteDesktop` + `libei` (EIS) with D-Bus fallback; KRunner & KWin hotkeys | PulseAudio / PipeWire-Pulse (`pacat`) |
| **Linux — GNOME** *(Wayland)* | XDG Desktop Portal `ScreenCast` + PipeWire (`restore_token`) | Optional GNOME Shell 45–50 extension (`freefall --install-gnome-extension`) | Combined `RemoteDesktop` + `libei` (EIS) with D-Bus fallback; GNOME Overview & workspace hotkeys | PulseAudio / PipeWire-Pulse (`pacat`) |
| **Linux — X11** | `xcap` (primary monitor) | Not available | XTest (`enigo`) | PulseAudio / PipeWire-Pulse (`pacat`) |
| **Windows** *(x86_64)* | `xcap` (primary monitor) | Native Win32 layered window (`WS_EX_LAYERED \| WS_EX_TRANSPARENT`) | `enigo` (SendInput) | Native WASAPI (`cpal`) |
| **Android** *(ADB)* | `adb exec-out screencap` (540×1200 portrait) | Not available | `adb shell input` (taps, swipes, ASCII text, nav keys) | — |
| **Sandbox** *(default)* | Built-in synthetic two-button desktop (pure Rust) | Rendered directly into the sandbox stream | Virtual pointer, keyboard, and buttons | Optional |

### Platform notes

- **GNOME Wayland overlay:** GNOME Mutter does not implement `wlr-layer-shell`. Run `freefall --install-gnome-extension` and enable `freefall-overlay@freefall.local` (log out/in if GNOME Shell has not discovered it yet) for click-through ink overlays on `Main.uiGroup`. Without the extension, freefall runs cleanly with capture, voice, and input.
- **KDE Plasma & GNOME permissions:** Portal sessions save a single-use `restore_token` under `$XDG_STATE_HOME/freefall/` (mode `0600`) so subsequent connections skip repeating the share dialog.
- **Linux modifiers:** Skydive's `cmd` maps to `Super` on Linux (window manager shortcuts), while `Ctrl` remains the application shortcut modifier.
- **Android:** Verified on a fresh Android 16 emulator (Settings search, scrolling, drag gestures); physical devices remain untested. Set `ANDROID_SERIAL` to the intended device from `adb devices` before running:
  ```sh
  ANDROID_SERIAL=emulator-5554 freefall --mode android --interactive --timeout 60
  ```
- **Sandbox (default mode):** Running `freefall` with no flags starts a real Skydive session against a synthetic two-button task without sharing your desktop. With `--ui`, `--mic`, or `--interactive`, the sandbox waits for your request instead.

---

## Quick start

### 1. Try the click-through overlay offline (no account needed)

```sh
# Linux (Nix flake, or replace `nix run . --` with `freefall`)
nix run . -- --mode linux --demo

# Windows
freefall.exe --mode windows --demo
```

This draws sample strokes, labels, and eraser passes over your desktop without reading credentials, opening a network connection, or injecting input.

### 2. Launch the native floating control bar (`--bar`)

```sh
nix run . -- --mode linux --bar
# or on Windows:
freefall.exe --mode windows --bar
```

- **Test overlay** works offline before connecting.
- **Connect** starts a live session; the button turns into **Cancel** while connecting and **Stop** once connected.
- **Wake** toggles offline hands-free voice triggering on or off (off by default): say **“hey freefall”** to start a voice session and **“stop freefall”** to immediately stop it locally, release held input, and clear the overlay.
- Pressing `Esc` twice while the bar is focused immediately stops the session, releases any held input, and clears the overlay.
- Uses a light theme by default; pass `--bar-theme dark` for dark mode.

### 3. Run from the terminal with voice and text (`--mic --interactive`)

```sh
nix run . -- --mode linux --mic --interactive --timeout 300
```

Wait for `[READY]`, switch to the window you want help with, and speak (“What am I looking at?”, “Show me where to click”) or type in the terminal. Use `/clear` to erase ink and `/quit`, `EOF`, or `Ctrl+C` to disconnect. The default terminal time limit is 35 seconds (unlimited in `--bar` and `--ui`). Add `--no-overlay` if you want Skydive to draw directly inside a paint app without the annotation layer.

Live tests used a synthetic voice routed into a private microphone and received text ink and drawing commands (no incoming speech audio packets were observed). Optional local label readback is available with `--speak-labels` (eSpeak NG on Linux, Windows Speech API on Windows).

### 4. Optional Chrome control page (`--ui`)

```sh
nix run . -- --mode linux --ui --timeout 300
```

Open the printed loopback URL in Chrome or Chromium. **Test Overlay** and **Clear Overlay** work offline. The desktop preview starts hidden to avoid infinite mirror capture (**Show Preview** reveals it). Use **Cancel** / **Stop** to end a session while keeping the control page open for reconnection.

---

## Install

Download the package for your `x86_64` system from the [latest GitHub Release](https://github.com/colonelpanic8/freefall/releases/latest).

### Prebuilt Linux packages

- **Ubuntu / Debian (`.deb`)**:
  ```sh
  sudo apt install ./freefall_*_amd64.deb
  ```
- **Fedora / RHEL / openSUSE (`.rpm`)**:
  ```sh
  sudo dnf install ./freefall-*.x86_64.rpm
  ```
- **Single-file AppImage**:
  ```sh
  chmod +x Freefall-*-x86_64.AppImage
  ./Freefall-*-x86_64.AppImage --mode linux --bar
  ```
- **Arch Linux (AUR `freefall-bin`)**. The `freefall-*-aur.tar.gz` archive contains a `PKGBUILD` and `.SRCINFO` targeting the release tarball.
- **Nix Flake**:
  ```sh
  nix run github:colonelpanic8/freefall -- --mode linux --bar
  ```

### Prebuilt Windows binaries

Extract `freefall-*-windows-x86_64.zip`, keep `freefall.exe` and `freefall-rtc.exe` together, and launch the control bar from PowerShell:

```powershell
.\freefall.exe --mode windows --bar
```

If Windows reports that `VCRUNTIME140.dll` is missing, install the [Microsoft Visual C++ Redistributable for x64](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist/).

The [release workflow](.github/workflows/release.yml) publishes automatically when a push to `main` contains a new version in `Cargo.toml`. It creates the version tag and uploads the packages and `SHA256SUMS` to GitHub Releases.

### Build from source

freefall builds with a standard stable Rust toolchain (1.85+ for Rust edition 2024), `curl`, `tar`, `patch`, and the native headers for OpenH264 and Opus. Ink and sandbox rendering are pure Rust (`tiny-skia` + `cosmic-text`) and do **not** require Cairo or Pango.

#### Linux

Install system build dependencies:

- **Ubuntu / Debian**:
  ```sh
  sudo apt-get update && sudo apt-get install -y \
    build-essential nasm pkg-config libclang-dev \
    libopus-dev libpipewire-0.3-dev \
    libwayland-dev libxkbcommon-dev libxcb1-dev libegl-dev libgbm-dev libdrm-dev \
    libgl-dev libx11-dev libxcursor-dev libxi-dev libxrandr-dev
  ```
- **Arch Linux**:
  ```sh
  sudo pacman -S --needed base-devel nasm pkgconf clang \
    opus libpipewire wayland libxkbcommon libxcb libglvnd mesa libdrm \
    libx11 libxcursor libxi libxrandr
  ```
- **Fedora**:
  ```sh
  sudo dnf install -y \
    gcc gcc-c++ nasm pkgconf-pkg-config clang-devel \
    opus-devel pipewire-devel \
    wayland-devel libxkbcommon-devel libxcb-devel libglvnd-devel mesa-libgbm-devel libdrm-devel \
    libX11-devel libXcursor-devel libXi-devel libXrandr-devel
  ```

Prepare the patched `webrtc-sctp` crate in `.deps/webrtc-sctp` (applying [`reserve-stream-zero.patch`](reserve-stream-zero.patch)) and compile all three binaries:

```sh
./scripts/prepare-deps.sh && cargo build --release --locked --bins
```

This produces `target/release/freefall`, `target/release/freefall-rtc`, and `target/release/freefall-wayland`. Keep the two helper binaries next to `freefall` when moving or installing them.

Optional runtime tools on `PATH`: `pacat` (`pulseaudio-utils` / `pipewire-pulse`) for `--mic` and audio playback; `espeak-ng` for `--speak-labels`; `grim`, `wtype`, `ydotool` (with `ydotoold`), and a launcher (`fuzzel`, `rofi`, `wofi`, or `dms`) for Hyprland/Sway. GNOME and KDE Plasma Wayland use XDG Desktop Portals and PipeWire directly.

#### Windows

Install Rust (`x86_64-pc-windows-msvc`), Visual Studio C++ Build Tools, CMake, NASM, and Git for Windows:

```powershell
pwsh -File scripts\prepare-deps.ps1
$env:CMAKE_POLICY_VERSION_MINIMUM = "3.5"
cargo build --release --locked --bin freefall --bin freefall-rtc
```

Keep `freefall-rtc.exe` next to `freefall.exe`.

---

## Configuration: shortcuts, custom context, and `@ff` actions

### Session config & Hyprland shortcuts

On Hyprland, freefall reads `hyprctl -j binds` automatically on each connection and shares up to 16 KiB of described `Super` shortcuts with Skydive, preferring simpler chords. It omits command arguments, Lua callbacks, submaps, mouse bindings, and shortcuts without descriptions.

Disable shortcut discovery with `--no-hyprland-bindings`, the **Shortcuts** toggle in `--bar`, or `"hyprland_bindings": false` in `$XDG_CONFIG_HOME/freefall/session.json` (pass `--hyprland-bindings` to override a config file).

Pass `--context 'Keep answers brief.'` for extra instructions, `--prompt '...'` for the initial request, or save defaults in `$XDG_CONFIG_HOME/freefall/session.json` (default `~/.config/freefall/session.json`, or `--session-config FILE`):

```json
{
  "hyprland_bindings": true,
  "wake_word": false,
  "context": "Use my terminal binding for a new terminal. Ask before closing windows."
}
```

### Hands-free wake word (`--wake-word` and **Wake** toggle)

Freefall includes an optional pure-Rust offline keyword spotter (streaming Zipformer KWS via `tract-onnx`, no external C++ runtime) so you can start and stop live voice sessions completely hands-free:

- **Default state:** Off by default. Enable live from the **Wake** toggle on `--bar`, from the CLI with `--wake-word`, or make it the default in `$XDG_CONFIG_HOME/freefall/session.json` (or `%APPDATA%\freefall\session.json` on Windows):
  ```json
  {
    "wake_word": true
  }
  ```
  Or customize the phrases, threshold, chimes, or offline model path:
  ```json
  {
    "wake_word": {
      "enabled": true,
      "start_phrases": ["hey freefall"],
      "stop_phrases": ["stop freefall"],
      "threshold": 0.25,
      "chimes": true
    }
  }
  ```
- **Standby vs. live:** In standby, microphone audio is processed strictly locally (no video capture or network session). Saying **“hey freefall”** plays a wake chime and connects a live `--mic` session (followed by a ready chime on `session.created`). Saying **“stop freefall”** at any time immediately stops the session locally (same emergency teardown as `Esc Esc`), plays a stop chime, and returns to standby. You can also ask Skydive to hang up (`computer.hangup`).
- **Headless standby mode:** Run `freefall --mode linux --wake-word` (or `--no-wake-word` to override `session.json`). Override phrases on the CLI with `--wake-phrase`, `--stop-phrase`, `--wake-threshold`, `--no-wake-chimes`, or `--wake-model-dir`.
- **Offline model cache:** The first time wake-word mode is enabled, freefall downloads and SHA-256 verifies the ~17 MB `sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01` model into `$XDG_DATA_HOME/freefall/models/` (`%LOCALAPPDATA%\freefall\models\` on Windows). Pass `--wake-model-dir` or `FREEFALL_WAKE_MODEL_DIR` for pre-staged offline installs.

Inspect the exact generated instructions locally without authenticating or streaming:

```sh
freefall --mode linux --print-context
```

### Named local actions (`@ff`)

On Linux or Windows with an active overlay, you can expose a fixed allowlist of local commands in `session.json` (see [examples/hyprland.json](examples/hyprland.json)):

```sh
freefall --mode linux --session-config examples/hyprland.json --print-context
freefall --mode linux --bar --session-config examples/hyprland.json
```

Each action maps an exact name and short description to a fixed `argv` array. When Skydive sends `@ff os` as a single typing command, freefall runs that exact command (never accepting extra arguments) and displays up to 512 bytes of stdout on the overlay. Commands time out after 3 seconds.

> **Security note:** Configured actions run automatically as your user. Only add commands you trust to run repeatedly, and keep sensitive information out of descriptions and command output.

---

## Diagnostics, authentication, and tracing

- **Diagnostics (`--probe` / `--doctor`):** Checks installed helper binaries, display session, `wlr-layer-shell`, XDG Desktop Portal `ScreenCast` / `RemoteDesktop` (`ConnectToEIS`), GNOME overlay extension status, local tools, and Codex/Skydive account endpoints without starting a WebRTC session or capturing the screen:
  ```sh
  freefall --probe
  ```
- **Authentication (`--login`):** Signs in via Codex and verifies credentials. Signaling resolves tokens from `FREEFALL_ACCESS_TOKEN`, `$CODEX_HOME/auth.json` / `~/.codex/auth.json`, or a `codex app-server` fallback. Neither `freefall-rtc` nor the Chrome UI ever receives the OAuth token.
- **Session traces (`--trace`):** Appends timestamped events, command results, and audio stats to a mode-`0600` JSONL file. Traces can contain prompts, labels, typed text, and session IDs—keep them private. See [docs/protocol.md](docs/protocol.md) for wire protocol and transport details.

---

## Develop and verify

The package builds three binaries on Linux (`freefall`, `freefall-rtc`, `freefall-wayland`) and two on Windows (`freefall.exe`, `freefall-rtc.exe`). Acceptance drivers live under `examples/`.

Enter the Nix dev shell at the checkout root (or run `./scripts/prepare-deps.sh` / `just prepare-deps` outside Nix), then run:

```sh
direnv allow
direnv exec . just check
direnv exec . just build-native
nix build
```

Without direnv, use `nix develop --command just check`. Additional offline verification targets:

- `just test-headless` — exercises real apps, typing, click-through ink, and overlay cleanup inside an isolated headless Sway compositor.
- `just test-ui` — exercises Chrome control-page cancellation and reconnection (requires Chrome or Chromium on `PATH`).
- `just test-audio` — verifies Opus WebRTC loopback against a private audio sink.

The following examples **start live metered Skydive sessions** inside an isolated compositor, temporary app profiles, and virtual audio devices (sharing the host filesystem and network):

```sh
just test-live --web guide --record
just test-live --conversation --record
just test-live --paint lake --record
just test-live --web haiku --record
```
