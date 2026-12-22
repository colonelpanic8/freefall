<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="src/brand/wordmark-dark.svg">
  <img src="src/brand/wordmark.svg" width="284" alt="Freefall">
</picture>

### Native Linux, Windows, and Android client for OpenAI Skydive

[![CI](https://github.com/colonelpanic8/freefall/actions/workflows/ci.yml/badge.svg)](https://github.com/colonelpanic8/freefall/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/colonelpanic8/freefall?color=096BFA)](https://github.com/colonelpanic8/freefall/releases/latest)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-edition%202024-orange.svg)](Cargo.toml)
[![Platforms](https://img.shields.io/badge/platform-Linux%20%7C%20Windows%20%7C%20Android-informational.svg)](#supported-environments)

**[Watch the 19-second demo](https://colonelpanic8.github.io/freefall/)** · **[Try the ink in your browser](https://colonelpanic8.github.io/freefall/#try)** · **[Download Latest](https://github.com/colonelpanic8/freefall/releases/latest)** · **[More demos](#demos)** · **[Quick Start](#quick-start)** · **[Android App](#android)** · **[Protocol Notes](docs/protocol.md)**

<br>

<table>
  <tr>
    <td align="center">
      <a href="#demos"><img src="docs/images/chart-overlay.webp" height="190" alt="Terminal wind forecast chart with a yellow click-through ink arrow pointing to 26 mph on Tuesday."></a>
      <br>
      <sub><strong>Click-through ink over any app</strong></sub>
    </td>
    <td align="center">
      <a href="#desktop-controls">
        <picture>
          <source media="(prefers-color-scheme: dark)" srcset="docs/images/desktop/dark-expanded.png">
          <img src="docs/images/desktop/light-expanded.png" width="380" alt="Expanded Freefall floating control bar.">
        </picture>
      </a>
      <br>
      <sub><strong>Floating control bar</strong></sub>
    </td>
    <td align="center">
      <a href="#standalone-android-overlay"><img src="docs/images/android-overlay.webp" height="190" alt="Freefall Android overlay with Skydive drawing a parachute over a falling Android beside the Listening HUD pill."></a>
      <br>
      <sub><strong>Standalone Android app</strong></sub>
    </td>
  </tr>
</table>

</div>

<br>

**Freefall** lets you ask OpenAI Skydive a question by voice or text and see the answer drawn over the app you’re using. You can click through the drawings, keep typing, or ask Skydive to operate the app. The Rust desktop client and standalone Kotlin Android app connect directly over WebRTC.

[Watch Skydive find the typo below, then try fixing it in your browser](https://colonelpanic8.github.io/freefall/). The example runs locally without sign-in or screen sharing.

> *“Why did the script fail? Box the typo in my editor and write the fix below it.”*

[![Skydive boxes the misspelled variable in Mousepad, underlines the original definition, and writes the fix on a click-through Wayland overlay next to the Python traceback in Alacritty.](docs/images/code-overlay.webp)](https://colonelpanic8.github.io/freefall/#demo)

*Live on Hyprland. Skydive switched workspaces and opened the terminal via described `Super` shortcuts, then boxed the typo and drew the fix on a click-through overlay — leaving the source file untouched.*

> [!WARNING]
> **Unofficial client:** Freefall targets OpenAI Skydive's undocumented WebRTC protocol and requires a signed-in Codex account with Skydive access. The backend is fixed to Skydive and cannot be pointed at standard OpenAI API keys or third-party/OpenAI-compatible providers (such as Ollama or OpenRouter). Live sessions stream screen video to the service, can interact with windows and signed-in apps, and consume account usage. **Close sensitive windows before connecting.**

---

## Demos

Every clip below is recorded at normal speed against live OpenAI Skydive sessions.

| Demo | Duration | What it shows |
|---|---|---|
| [**Freefall on Linux and Android**](https://www.youtube.com/shorts/pK75-wEBRNg) | `0:18` | Two captioned excerpts with synthetic voice prompts. Skydive marks a Python typo on Linux, then draws a parachute over a moving Android robot in Chrome. |
| [**Live Hyprland Voice Session**](https://drive.google.com/file/d/1s1kPdYUF7U28ya_ncuNvBRCNpV4N577b/view) | `0:37` | Real desktop voice workflow — playing *Free Fallin'*, tiling `fastfetch`/`htop`, and driving `hyprtasking` & `hyprwinview` |
| [**Live Android On-Device App**](https://drive.google.com/file/d/1I0YKMxVEWUll_I3lxqzXhACfKHETfMcG/view) | `0:38` | Standalone Kotlin/Compose app on Android — controlling Spotify, setting a timer, drawing a parachute over Android, and Q&A |
| [**30-second Launch Tour**](https://drive.google.com/file/d/1m-KsKLVV0Tjic3oqy6FVWxd-QHIhTKmc/view) | `0:30` | Fast overview pairing live click-through code debugging with a named `@ff` local action and typing |
| [**Hyprland Shortcuts & Code Overlay**](https://drive.google.com/file/d/1FiATwdxupuv4Fn8aEjUQyT0tcK0aZ61n/view) | `0:22` | Plain-language voice request triggers described `Super` keybinds, inspects a Python traceback, and draws the fix over the editor |
| [**Named `@ff` Actions & Typing**](https://drive.google.com/file/d/114aCZSqvqdl0CZtSn9FmukVY3Yztb_ah/view) | `0:21` | Skydive invokes an allowlisted `@ff roll` command, reads the result from the stream, types it into Mousepad, and circles it |
| [**Chart Q&A & Live Ink Follow-up**](https://drive.google.com/file/d/18RP8mQ5ON8n70hscYD-AeAPOVZA9ejBC/view) | `0:21` | Answering a question over a terminal chart, then replacing the annotation with a follow-up arrow on demand |
| [**Full 1-Minute Desktop Tour**](https://drive.google.com/file/d/1ki3NcJ6Y4-fbgE85KvFVPHXH19WGfB8y/view) | `0:59` | All three Hyprland launch demos back-to-back with captions |

[**Download the media kit**](https://github.com/colonelpanic8/freefall/releases/download/v0.5.0/freefall-media-kit.zip) (ZIP, 6.6 MB) · [One-page fact sheet](https://github.com/colonelpanic8/freefall/releases/download/v0.5.0/freefall-fact-sheet.pdf) · [More recordings on Google Drive](https://drive.google.com/drive/folders/1OHyPtXl04xBm7VXD9hBJHuG6OQ30b1xZ)

<table>
  <tr>
    <td width="50%">
      <img src="docs/images/actions-overlay.webp" alt="Named @ff roll local action displaying 760989 while Skydive types and circles the matching ticket number in Mousepad.">
      <br>
      <sub><strong>Named <code>@ff</code> local actions</strong> — allowlisted commands run locally and feed output back to Skydive (<a href="https://drive.google.com/file/d/114aCZSqvqdl0CZtSn9FmukVY3Yztb_ah/view">watch clip</a>).</sub>
    </td>
    <td width="50%">
      <img src="docs/images/chart-overlay.webp" alt="Terminal wind forecast chart with a yellow click-through ink arrow pointing to 26 mph on Tuesday.">
      <br>
      <sub><strong>Live ink follow-ups</strong> — click-through arrows, boxes, underlines, and labels directly over any app (<a href="https://drive.google.com/file/d/18RP8mQ5ON8n70hscYD-AeAPOVZA9ejBC/view">watch clip</a>).</sub>
    </td>
  </tr>
</table>

---

## Desktop controls

Freefall’s floating bar supports light and dark themes. Drag the `ff.` mark to move it.

### Text and voice

Click **Ask Skydive** to type, then press **Enter** or click the arrow. Click the microphone to choose whether to share your voice, then press the play button to connect. During a voice session, the bar folds down to **Listening** when the prompt is empty and unfocused. Click **Listening** to type, click the waveform to mute, or press the square to stop. Warnings and permission requests open automatically.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/desktop/dark-idle.png">
  <img src="docs/images/desktop/light-idle.png" alt="Freefall prompt, microphone, and start button.">
</picture>
<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/desktop/dark-voice.png">
  <img src="docs/images/desktop/light-voice.png" alt="Listening, with a live volume meter and stop button.">
</picture>

### Expanded controls & live settings

Click **…** for session switches, overlay tools, **Context**, **Planner**, **Log**, and **Settings**. Use the up chevron to collapse the panel. The close button in the expanded panel follows your tray preference.

<table>
  <tr>
    <td width="50%">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/desktop/dark-expanded.png">
        <img src="docs/images/desktop/light-expanded.png" alt="Expanded Freefall floating control bar showing prompt, toggles, overlay tests, log, and settings.">
      </picture>
      <br>
      <sub><strong>Expanded bar</strong> — prompt, mic, system audio, wake word, overlay/<code>@ff</code>, Hyprland shortcuts, and offline overlay test.</sub>
    </td>
    <td width="50%">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/desktop/dark-settings.png">
        <img src="docs/images/desktop/light-settings.png" alt="Freefall live Settings panel showing General, Audio, Wake, and Actions tabs.">
      </picture>
      <br>
      <sub><strong>Live Settings</strong> — theme, reasoning effort, FPS, typewriter animation, portal input, monitors, wake word, and <code>@ff</code> actions.</sub>
    </td>
  </tr>
</table>

### Standalone Android overlay

The native Kotlin/Compose Android app ([`android/`](android/)) runs directly on your phone or foldable with a click-through ink layer, tap ripples, and a draggable HUD pill (long-press the pill for live controls).

<div align="center">
  <img src="docs/images/android-overlay.webp" width="560" alt="Freefall Android overlay showing Skydive drawing a yellow parachute and label over a falling Android alongside the floating dark Listening HUD pill.">
  <br>
  <sub>Live on Android — Skydive drawing a parachute and <code>Parachute!</code> callout while the floating HUD listens (<a href="https://drive.google.com/file/d/1I0YKMxVEWUll_I3lxqzXhACfKHETfMcG/view">watch the Android demo</a>).</sub>
  <br>
  <sub>Android is a trademark of Google LLC. The robot is adapted from Google’s work under <a href="https://creativecommons.org/licenses/by/3.0/">CC BY 3.0</a>.</sub>
</div>

---

## Highlights

- **Direct native WebRTC (`/realtime/sd`)** — Written in Rust with OpenH264 video, Opus audio, and a pre-negotiated SCTP data channel. Pure-Rust ink rendering (`tiny-skia` + `cosmic-text`) with no Cairo or Pango dependency.
- **Click-through overlays everywhere** — `wlr-layer-shell` on Hyprland, Sway, Niri, and KDE Plasma; native GNOME Shell 45–51 extension; X SHAPE 1.1 on X11; Win32 layered transparent window on Windows; two-window native overlay on Android.
- **Offline hands-free wake word** — Pure-Rust streaming Zipformer keyword spotter (`tract-onnx`). Say **“hey freefall”** to connect and **“stop freefall”** to tear down immediately — zero cloud wake-word traffic while on standby.
- **Desktop-native integration** — Automatic described `Super` shortcut discovery on Hyprland, multi-monitor capture (`--monitors all`), allowlisted `@ff` local actions, system audio sharing, and an optional parent Codex model that directs Skydive (`--planner`).
- **Safety & transparency built in** — Offline `--demo` mode needs no account, `--print-context` previews exact instructions before connecting, `Esc Esc` immediately stops and releases all held input, and `--probe` / `--doctor` checks your environment without capturing the screen.

---

## Supported environments

| Environment | Screen capture | Click-through ink overlay | Input & hotkeys | Audio (`--mic` / playback) |
|---|---|---|---|---|
| **Linux — Hyprland** *(Wayland)* | `grim` (focused or `--monitors all`) | `wlr-layer-shell` + fractional scaling | `hyprctl`, `freefall-wayland`, `wtype`/`ydotool`, launcher (`dms`/`fuzzel`/`rofi`/`wofi`), auto `Super` shortcut discovery | PulseAudio / PipeWire-Pulse (`pacat`) + `--system-audio` |
| **Linux — Sway** *(Wayland)* | `grim` | `wlr-layer-shell` + fractional scaling | Compositor-scoped `freefall-wayland` + `wtype` | PulseAudio / PipeWire-Pulse (`pacat`) + `--system-audio` |
| **Linux — Niri** *(Wayland)* | `grim` (focused output) | `wlr-layer-shell` + fractional scaling | Output-scoped pointer via `freefall-wayland`, virtual keyboard, `wtype`, `niri msg` workspace hotkeys | PulseAudio / PipeWire-Pulse (`pacat`) + `--system-audio` |
| **Linux — KDE Plasma** *(Wayland)* | XDG Desktop Portal `ScreenCast` + PipeWire (`restore_token`) | `wlr-layer-shell` (`xdg-output` monitor matching + fractional scaling) | Combined `RemoteDesktop` + `libei` (EIS) with D-Bus fallback; KRunner & KWin hotkeys | PulseAudio / PipeWire-Pulse (`pacat`) + `--system-audio` |
| **Linux — GNOME** *(Wayland)* | XDG Desktop Portal `ScreenCast` + PipeWire (`restore_token`) | Optional GNOME Shell 45–51 extension (`freefall --install-gnome-extension`) | Combined `RemoteDesktop` + `libei` (EIS) with D-Bus fallback; GNOME Overview & workspace hotkeys | PulseAudio / PipeWire-Pulse (`pacat`) + `--system-audio` |
| **Linux — X11** | RandR 1.5 (primary, connector or all) | X SHAPE 1.1 click-through ink and floating bar replies | XTest (`enigo`) | PulseAudio / PipeWire-Pulse (`pacat`) + `--system-audio` |
| **Windows** *(x86_64)* | DXGI/GDI cursor capture (`--monitors` / `--monitors all`) | Persistent native Win32 layered window per monitor (`WS_EX_LAYERED \| WS_EX_TRANSPARENT`) | `enigo` (`SendInput`, virtual-desktop multi-monitor) | Native WASAPI (`cpal`) + WASAPI loopback (`--system-audio`) |
| **Android** *(on-device app, [`android/`](android/))* | Shizuku `UserService` (~100 ms) or Portal fallback (~400 ms) | Two-window native overlay: click-through ink, leader callouts & tap ripples + draggable HUD pill & controls card | Shizuku `UiAutomation` / Portal touch, swipe, typing & nav keys | Native Android WebRTC (`microphone` FGS) + dictation |
| **Android** *(PC via ADB)* | `adb exec-out screencap` (540×1200 portrait) | Not available | `adb shell input` (taps, swipes, ASCII text, nav keys) | — |
| **iPhone** *(via WebDriverAgent, experimental)* | WebDriverAgent MJPEG or `/screenshot` (540×1170 portrait) | Live phone window on your computer, or text only | WebDriverAgent taps, swipes, typing & Home/volume buttons | — |
| **Sandbox** *(default)* | Built-in synthetic two-button desktop (pure Rust) | Rendered directly into the sandbox stream | Virtual pointer, keyboard, and buttons | Optional |

<details>
<summary><strong>Platform-specific notes (Niri, GNOME, KDE Plasma, Android, Sandbox)</strong></summary>

- **Niri:** Requires `WAYLAND_DISPLAY`, a live `NIRI_SOCKET` served by the same process, and the `niri` CLI on `PATH` (check with `freefall --doctor`). Capture, ink, and pointer input target the output focused at startup, including rotated and flipped outputs. If the focused output is absent or disabled, Freefall selects the first enabled output by name. Multiple outputs require virtual pointer protocol v2. After each configured `@ff` action Freefall rechecks the focused output — for example, map `monitor next` to `["niri", "msg", "action", "focus-monitor-next"]` to switch capture, pointer, and ink together. Virtual `Super` chords do not trigger Niri bindings; use `Ctrl` for app shortcuts, `hotkey spotlight` for the launcher, and `@ff` actions for workspace changes.
- **GNOME Wayland overlay:** GNOME Mutter does not implement `wlr-layer-shell`. Run `freefall --install-gnome-extension` to install or update the click-through ink overlay; the extension also keeps the floating Wayland control bar (`freefall-bar`) above other windows and pinned across workspaces. If GNOME Shell has not discovered it yet, log out and back in, then run `gnome-extensions enable freefall-overlay@freefall.local`. Without the extension, Freefall still runs cleanly with capture, voice, and input.
- **KDE Plasma & GNOME portals:** Portal sessions save a single-use `restore_token` under `$XDG_STATE_HOME/freefall/` (mode `0600`) so subsequent connections skip repeating the share dialog. Input prefers `libei` (EIS) and falls back to RemoteDesktop D-Bus when EIS cannot provide the granted devices. Freefall strictly respects granted permissions (a view-only session still shows ink, and denied input never falls back to `ydotool`, `wtype`, or shortcuts). Override with `--portal-input dbus` or `--portal-input eis` (or `portal_input` in `config.toml` / **Settings → General → Portal input**).
- **Linux modifiers:** Skydive's `cmd` maps to `Super` on Linux, while `Ctrl` remains the application shortcut modifier.
- **Android (on-device app):** Published to the self-hosted F-Droid repo at `https://colonelpanic8.github.io/freefall/fdroid/repo` and attached to GitHub Releases as `freefall.apk`. Build and verify locally with `just android-check` or install via `just android-install`. Sign in with ChatGPT device-code login, authorize Shizuku (or local Portal), and grant "Display over other apps" for the click-through ink overlay and draggable HUD pill.
- **Android (PC via ADB):** Verified on an Android 16 emulator (Settings search, scrolling, drag gestures); physical devices over ADB remain untested. Set `ANDROID_SERIAL` from `adb devices`:
  ```sh
  ANDROID_SERIAL=emulator-5554 freefall --mode android --interactive --timeout 60
  ```
- **iPhone (via WebDriverAgent, experimental):** Freefall controls the phone over HTTP from Linux, Windows or macOS. iOS does not let apps draw over each other, so drawings and replies appear on your computer, over a live view of the phone. Use `--ios-view text` (or `ios_view = "text"` in `config.toml`) for written replies in the bar and terminal only, or `--no-overlay` for neither. Tested from Linux and macOS against an iPhone XS Max on iOS 18.
  Start a signed [WebDriverAgent](https://github.com/appium/WebDriverAgent) on the phone (building it needs Xcode once), then:
  ```sh
  freefall --mode ios --ios-wda-url http://PHONE_IP:8100 --interactive
  ```
  `FREEFALL_IOS_WDA_URL` and `ios_wda_url` in `config.toml` also set the address. Video comes from port 9100; change it with `ios_mjpeg_url`, or use `"off"` for screenshots only. Set **Auto-Lock** to **Never** while connected: the view goes black when the phone locks, and text typed just after that is lost. WebDriverAgent has no authentication, so anyone on the same network can control the phone while it runs.
- **Sandbox (default mode):** Running `freefall` with no flags starts a real Skydive session against a synthetic two-button task without sharing your desktop. With `--ui`, `--mic`, or `--interactive`, the sandbox waits for your request. Native desktop sessions enable the microphone by default when capture is available (`pacat` on Linux); pass `--no-mic` or set `mic = false` in `config.toml` to turn it off.

</details>

---

## Quick start

### 1. Try the click-through overlay offline (no account needed)

```sh
# Linux (Nix flake, or replace `nix run . --` with `freefall`)
nix run . -- --mode linux --demo

# Windows
freefall.exe --mode windows --demo
```

Draws sample strokes, labels, and eraser passes over your desktop without reading credentials, opening a network connection, or injecting input. Add `--typewriter` to preview progressive text replies on Wayland layer-shell desktops.

### 2. Launch the native floating control bar (`--bar`)

```sh
nix run . -- --mode linux --bar
# or on Windows:
freefall.exe --mode windows --bar
```

- Click the text field to type or click the play button to connect. Click **…** for the full controls. Click **Listening** to type a follow-up during a voice session.
- **Settings** manages your account (**Settings → Account**) and configures theme, reasoning effort, FPS, timeout, session defaults, context, audio devices, wake-word options, and `@ff` local actions — applying live and auto-saving to `$XDG_CONFIG_HOME/freefall/config.toml` (`%APPDATA%\freefall\config.toml` on Windows).
- **In-bar Sign-in:** If no account is signed in yet, the bar offers a **Sign in** button directly (browser PKCE OAuth with automatic device-code fallback) without needing a terminal or the `codex` CLI.
- **Hyprland window rule:** Because the window is transparent around a rounded panel, add a rule for class `freefall-bar` (`float`, `decorate = false`, `no_shadow`, `no_blur`) so the compositor does not draw a frame around it.
- **System audio** (Linux and Windows, off by default) shares playback from the default output; stop the session before changing it.
- **Wake** toggles offline hands-free voice triggering (`“hey freefall”` / `“stop freefall”`).
- Press `Esc` twice while the bar is focused to immediately stop the session, release any held input, and clear the overlay.
- On X11 the bar starts unpinned. **Settings → General → Keep on top** lasts until exit and appears on window managers advertising `_NET_WM_STATE_ABOVE`. While disconnected, **Save bar defaults** copies the current monitors, Mic, Wake, and Overlay into `config.toml`. Saving Wake on starts the listener on the next launch. Explicit launch flags still take priority.
- Pass `--bar-theme dark` for dark mode (or switch live in **Settings**).

Add `--idle-timeout 180` to disconnect after three minutes of inactivity and leave the bar ready to reconnect. The timer starts when the session connects. Speech in either direction, input in the bar, messages and Skydive actions restart it. The countdown pauses while an action runs. Screen updates, shared system audio and wait commands do not extend the session. Speech detection runs locally on existing audio streams and works with Wake off.

The idle timer is disabled by default. If you also set `--timeout`, it still limits the total session length.

**Native bar with Chromium (text only).** If the native WebRTC peer times out
but the browser control page works, try this on Windows:

```powershell
.\freefall.exe --mode windows --bar --transport chrome --monitors primary
```

Quit the previous bar first. Click **Connect** in the native bar. Freefall starts
a headless Chrome or Edge instance with a temporary profile and closes it on
**Stop**. The bar still handles typing, overlays and confirmations. Microphone,
system audio, wake word and remote audio playback are unavailable in this mode.
Omit `--transport chrome` to return to the default Rust peer.

### 3. Run from the terminal with voice and text (`--mic --interactive`)

```sh
nix run . -- --mode linux --mic --interactive --timeout 300
```

Wait for `[READY]`, switch to the window you want help with, and speak (*“What am I looking at?”*, *“Show me where to click”*) or type in the terminal.

- On Linux and Windows, add `--system-audio` to share playback from the default output (PulseAudio/PipeWire-Pulse monitor via `pacat` on Linux, WASAPI loopback on Windows). With both mic and system audio enabled, Freefall offers two Opus tracks and falls back to voice-activity switching if the server accepts one.
- Interactive commands: `/overlay off` and `/overlay on` hide/restore ink locally (keeping drawings received while hidden), `/clear` erases ink, and `/quit`, `EOF`, or `Ctrl+C` disconnects. Default terminal timeout is 35s (unlimited in `--bar` and `--ui`). Add `--no-overlay` to let Skydive draw directly inside a paint app.
- The native Rust transport emits `[SKYDIVE TEXT]`, `[SKYDIVE CLEAR]`, and `[DISCONNECTED]` on stdout for scripts and wrappers. Pass `--speak-labels` for optional local speech readback (`espeak-ng` on Linux, Windows Speech API on Windows). On Windows, labels play through the selected `--speaker-device` when SAPI exposes that device, with the default speaker as a fallback.

### 4. Optional Chrome control page (`--ui`)

```sh
nix run . -- --mode linux --ui --timeout 300
```

Open the printed loopback URL in Chrome or Chromium. **Test Overlay** and **Clear Overlay** work offline; the desktop preview starts hidden to avoid infinite mirror capture (**Show Preview** reveals it).

---

## Install

Grab the latest prebuilt release for your platform from [**GitHub Releases**](https://github.com/colonelpanic8/freefall/releases/latest).

### Linux (`x86_64`)

- **Ubuntu / Debian (`.deb`):**
  ```sh
  sudo apt install ./freefall_*_amd64.deb
  ```
- **Fedora / RHEL / openSUSE (`.rpm`):**
  ```sh
  sudo dnf install ./freefall-*.x86_64.rpm
  ```
- **AppImage:**
  ```sh
  chmod +x Freefall-*-x86_64.AppImage
  ./Freefall-*-x86_64.AppImage
  ```
- **Arch Linux (AUR [`freefall-bin`](https://aur.archlinux.org/packages/freefall-bin)):** `freefall-*-aur.tar.gz` bundles `PKGBUILD` and `.SRCINFO`.
- **Nix Flake:**
  ```sh
  nix run github:colonelpanic8/freefall -- --mode linux --bar
  ```

### Windows (`x86_64`)

Windows releases statically link the MSVC runtime (`+crt-static`), so no separate Visual C++ Redistributable (`VCRUNTIME140.dll`) is required.

- **Windows installer (recommended, `Freefall-*-x86_64-setup.exe`):** Double-click for per-user (no admin prompt) or all-users install; bundles `freefall.exe` and `freefall-rtc.exe`, creates a Start Menu shortcut, optionally adds `freefall` to `PATH` or starts Freefall at Windows sign-in, and supports in-app silent auto-updates.
- **Auto-updates (Windows installer & Linux AppImage):** The floating control bar checks GitHub Releases automatically on startup and every 6 hours, verifies downloads against `SHA256SUMS`, and upgrades and restarts in place via the update banner, system tray menu, or **Settings → General → Updates**. You can also run `freefall --check-update` or `freefall --update` from a terminal, or disable automatic checks with `auto_update = false` in `config.toml`, `--no-auto-update`, or `FREEFALL_NO_AUTO_UPDATE=1`. Checks use the GitHub API anonymously, or with `GH_TOKEN`/`GITHUB_TOKEN` when set (sent only to `api.github.com`). If the API's anonymous limit of 60 requests per hour is exhausted on a shared IP address, Freefall falls back to the public `github.com/.../releases/latest` redirect and the release's `SHA256SUMS`.
- **Scoop:**
  ```powershell
  scoop install https://github.com/colonelpanic8/freefall/releases/latest/download/freefall.json
  ```
- **WinGet manifests (`freefall-*-winget.zip`):** Ready-to-validate multi-file WinGet manifests (`colonelpanic8.Freefall`).
- **Portable `.zip` (`freefall-*-windows-x86_64.zip`):** Extract and double-click `freefall.exe` (keep `freefall-rtc.exe` in the same folder), or run `.\freefall.exe --mode windows --bar` from PowerShell.

### Android

- **F-Droid / Obtainium:** [Add Freefall to F-Droid](https://colonelpanic8.github.io/freefall/#fdroid) or enter the self-hosted repository address `https://colonelpanic8.github.io/freefall/fdroid/repo`.
- **Direct APK:** Download `freefall.apk` from the [latest GitHub Release](https://github.com/colonelpanic8/freefall/releases/latest).
- Sign in with ChatGPT device-code login, grant **Shizuku** (or configure local Portal), and allow **Display over other apps**.

#### Voice assistant on Android

Follow the [Android setup checklist and ADB runbook](android/SETUP.md) for installation, Shizuku pairing, permissions, lock-screen testing and recovery after a reboot.

Open **Settings → Voice assistant** in Freefall. Check your ChatGPT sign-in, microphone permission and Shizuku status. Choose Freefall as the default digital assistant to use Android's assistant gesture. Hands-free mode uses the microphone, spoken replies and a separate display with your signed-in apps. It requires Android 13 or later and Shizuku. The display shares your app data.

- **Headphone button** has its own Android default. Hold the button and choose **Freefall → Always**. This turns on the mic. On Android 17 and later, **Bluetooth headset → Allow** in Freefall's voice assistant settings lets Freefall request the paired headset's mic.
- **Home** on the virtual display opens a searchable Apps grid. Skydive can see the app names and icons displayed there. Some apps require authentication or block secondary displays.
- **Allow use while locked** starts off on a new install or when upgrading from a version without this setting. Anyone who can invoke Freefall can use your apps and hear replies without unlocking. Android may light the lock screen on phones where both displays share a power group. Freefall leaves physical panel power under Android's control.
- **Share notification summaries** is a separate opt-in. With notification access, it includes up to ten recent notifications in the starting prompt for a virtual session. Opening the notification list also shows its contents to Skydive. Actions that require authentication are unavailable while locked.
- **Interrupt** cuts off speech and pending actions. It opens a new Skydive conversation on the same display, preserving mute. A command already sent to Android can finish. Wait until **Listening** appears to speak again. **End** closes the session.
- A rising chime plays when the assistant starts listening and a falling chime when the session ends.
- Android must deliver the gesture. After a reboot, unlock the phone once and restart Shizuku if needed. A battery exemption may help network recovery from sleep. Startup stops after 20 seconds if the required services or network remain unavailable.

The [release workflow](.github/workflows/release.yml) publishes automatically whenever a push to `main` bumps the version in `Cargo.toml`, uploading all packages, `freefall.apk`, and `SHA256SUMS`.

<details>
<summary><strong>Build from source (Linux & Windows)</strong></summary>

Freefall builds with stable Rust (1.85+ for edition 2024), `curl`, `tar`, `patch`, and native headers for OpenH264 and Opus. Ink and sandbox rendering are pure Rust (`tiny-skia` + `cosmic-text`) and do **not** require Cairo or Pango.

#### Linux

- **Ubuntu / Debian:**
  ```sh
  sudo apt-get update && sudo apt-get install -y \
    build-essential nasm pkg-config libclang-dev \
    libopus-dev libpipewire-0.3-dev \
    libwayland-dev libxkbcommon-dev libxcb1-dev libegl-dev libgbm-dev libdrm-dev \
    libgl-dev libx11-dev libxcursor-dev libxi-dev libxrandr-dev
  ```
- **Arch Linux:**
  ```sh
  sudo pacman -S --needed base-devel nasm pkgconf clang \
    opus libpipewire wayland libxkbcommon libxcb libglvnd mesa libdrm \
    libx11 libxcursor libxi libxrandr
  ```
- **Fedora:**
  ```sh
  sudo dnf install -y \
    gcc gcc-c++ nasm pkgconf-pkg-config clang-devel \
    opus-devel pipewire-devel \
    wayland-devel libxkbcommon-devel libxcb-devel libglvnd-devel mesa-libgbm-devel libdrm-devel \
    libX11-devel libXcursor-devel libXi-devel libXrandr-devel
  ```

Build all three binaries:

```sh
cargo build --release --locked --bins
```

Keep `target/release/freefall`, `freefall-rtc`, and `freefall-wayland` together when moving or installing them.

Optional runtime tools on `PATH`: `pacat` (`pulseaudio-utils` / `pipewire-pulse`) for audio; `espeak-ng` for `--speak-labels`; `grim`, `wtype`, and a launcher (`dms`, `fuzzel`, `rofi`, or `wofi`) on Hyprland, Sway, and Niri. On Hyprland, clicks/scrolling prefer `freefall-wayland` and fall back to `ydotool` (`ydotoold`); `Super` shortcuts require `freefall-wayland`. GNOME and KDE Plasma Wayland use XDG Desktop Portals and PipeWire directly.

#### Windows

Install stable Rust (`x86_64-pc-windows-msvc`), Visual Studio C++ Build Tools with the Windows SDK, CMake, NASM, Git for Windows, and PowerShell 7. Leave `CMAKE_GENERATOR` unset so Cargo selects Visual Studio and builds Opus with the static MSVC runtime.

```powershell
$env:CMAKE_POLICY_VERSION_MINIMUM = "3.5"
cargo build --release --locked --bin freefall --bin freefall-rtc
```

Keep `freefall-rtc.exe` next to `freefall.exe`. Run `.\target\release\freefall.exe --list-displays` to check monitor names and indices. Try `.\target\release\freefall.exe --mode windows --demo --monitors 1` to test the overlay without opening a session.

The following optional tests require an interactive desktop, a speaker, and an installed Windows voice. They capture frames in memory, send silence to the speaker, and synthesize speech into a temporary WAV. They do not use the microphone or connect to Skydive.

```powershell
cargo test --release --locked --lib --bin freefall-rtc windows_ -- --ignored --nocapture --test-threads=1
```

</details>

---

## Configuration & power features

### Persistent config (`config.toml`), shortcuts & multi-monitor

Freefall reads defaults from `$XDG_CONFIG_HOME/freefall/config.toml` (`%APPDATA%\freefall\config.toml` on Windows), falling back to legacy `session.json` if `config.toml` does not exist. Pass `--config FILE` to target a specific file. Explicit CLI flags always keep precedence for the current run and are never saved over your config defaults.

- **Hyprland shortcut discovery:** Reads `hyprctl -j binds` on connect and shares up to 16 KiB of described `Super` shortcuts (omitting command arguments, Lua callbacks, submaps, mouse bindings, and undescribed binds). Disable with `--no-hyprland-bindings`, the **Shortcuts** chip, or `hyprland_bindings = false`.
- **X11 displays** — `freefall --list-displays` lists active connectors. Use `--mode linux --monitors DP-1` or `--monitors all` (`--display` is an alias). The default is the primary display. The expanded bar has a session selector and **Refresh**. **Settings → General** saves a default. An unplugged selection fails closed. After a layout change, refresh and reconnect. Capture, ink and pointer commands use the same root pixels. Gaps are black and reject input. X11 keyboard input still follows OS focus, so focus the intended app before typing.
- **X11 replies** — In the expanded bar, **Replies** opens settings for the caption monitor, top or bottom placement, text size, visibility and auto-hide. Drag the logo to position it, click to fold and hover to reveal. Only the logo accepts pointer input. Safety notices use the same surface. **Test overlay** draws the selected screens without a connection. Run `freefall --mode linux --demo --monitors all --no-wake-word` for an offline check or `cargo test --test x11_private` with Xvfb and xauth installed.
- **Multi-monitor (Hyprland & Windows):** Defaults to the focused Hyprland monitor on Linux or the primary monitor on Windows. Pass `--monitors all`, set `monitors = "all"`, or pick **all** in **Settings** to share every active monitor in its physical layout (including negative coordinates and mixed-DPI Windows displays) with ink layers on each display. Target a specific monitor with `--monitors 2`, `--monitors DISPLAY2`, or `--monitors DP-2`.
- **Typewriter animation:** Replies appear immediately by default. Enable progressive reveal on Wayland layer-shell desktops via **Settings → General → Typewriter animation**, `typewriter = true`, or `--typewriter` (`--no-typewriter` forces instant).
- **Speed:** Skydive's `reasoning_effort` (`none`, `xlow`, `low`, `medium`, `high`, `xhigh`) is the main latency control; `none` and `xlow` respond fastest. The service exposes no separate speed or service-tier field for the Skydive engine.
- **Preview context offline:** Inspect exact generated instructions before authenticating or streaming:
  ```sh
  freefall --mode linux --print-context
  ```

```toml
bar_theme = "dark"
reasoning_effort = "low"
fps = 10.0
mic = true
overlay = true
typewriter = false
hyprland_bindings = true
monitors = "focused"
auto_connect = false
context = "Use my terminal binding for a new terminal. Ask before closing windows."

[wake_word]
enabled = false
start_phrases = ["hey freefall"]
stop_phrases = ["stop freefall"]
threshold = 0.25
chimes = true
```

### Hands-free wake word (`--wake-word`)

Pure-Rust offline keyword spotter (streaming Zipformer KWS via `tract-onnx`, no C++ runtime):

- **Off by default.** Enable live from the **Wake** chip in `--bar`, permanently in **Settings** / `config.toml` (`wake_word = true` or `[wake_word]`), or headlessly with `freefall --mode linux --wake-word`.
- **Standby vs. live:** On standby, mic audio stays 100% local (no capture or network traffic). Say **“hey freefall”** to play a chime and connect a `--mic` session; say **“stop freefall”** at any time for immediate local teardown (same as `Esc Esc`), or ask Skydive to hang up (`computer.hangup`).
- **Offline model cache:** Downloads and SHA-256 verifies the ~17 MB `sherpa-onnx-kws-zipformer-gigaspeech-3.3M-2024-01-01` model once into `$XDG_DATA_HOME/freefall/models/` (`%LOCALAPPDATA%\freefall\models\` on Windows). Customize via `--wake-phrase`, `--stop-phrase`, `--wake-threshold`, `--no-wake-chimes`, or `--wake-model-dir` / `FREEFALL_WAKE_MODEL_DIR`.

### Named local actions (`@ff`)

Expose a fixed allowlist of local commands in `config.toml` (under `[actions.<name>]`, editable in **Settings → Actions**) or legacy `session.json` (see [examples/hyprland.json](examples/hyprland.json)):

```sh
freefall --mode linux --config examples/hyprland.json --print-context
freefall --mode linux --bar --config examples/hyprland.json
```

Each action maps an exact name and short description to a fixed `argv` array (extra arguments are never accepted). When Skydive sends `@ff os`, Freefall runs that exact command (3s timeout) and composites up to 512 bytes of stdout or error only into outbound video — keeping your desktop overlay clean. Disabled under `--no-overlay`.

> [!CAUTION]
> Configured `@ff` actions execute automatically as your user and their stdout is sent to Skydive in outbound video. Only allowlist commands you trust to run repeatedly, and keep secrets out of descriptions and output.

### Remember tasks across connections (experimental)

Set `task_memory = true` in `config.toml` (or `session.json`), enable **Task memory (beta)** in `--bar` (**Settings → General** or **Context** while disconnected), or override per run with `--task-memory` / `--no-task-memory`. Toggling it in the bar saves to `config.toml`, keeping configuration separate from the local task archive. Available for Linux, Windows and sandbox sessions (ignored in Android and iOS modes). Each user and account has a separate archive. Native and Chromium sessions share it. Sandbox sessions use their own archive.

When enabled, Freefall saves task records locally and sends the snapshot and requested history pages back to Skydive on reconnect. Freefall tries to resume unfinished work. [Live testing](docs/protocol.md#task-history-on-reconnect) confirmed text recall for a completed task. Voice recall and resuming unfinished tasks remain unverified.

> [!WARNING]
> Requests and task titles can be stored in plain text. Keep the archive private. It lives under `$XDG_STATE_HOME/freefall/task-memory` (default `~/.local/state/freefall/task-memory`) or `%LOCALAPPDATA%\freefall\task-memory` on Windows. On load, Freefall filters expired items and deletes archives at least 30 days old.

Turning off task memory stops future saves and uploads but keeps the local archive. **Clear on disconnect** clears only the temporary session notes. To delete a local archive, close the session and run the matching command while still signed in. Add `--account NAME` for a named account. This can refresh your login but does not start a Skydive session or delete server data.

```sh
freefall --mode linux --reset-task-memory
freefall.exe --mode windows --reset-task-memory
freefall --mode sandbox --reset-task-memory
```

### Advanced · parent-directed sessions (`--planner`)

Open **Planner** beside **Context** in the expanded bar and turn on **Direct Skydive** before connecting, or use `--planner` for one run. Type a goal in the bar, `--interactive` terminal, `--ui` page or `--prompt`. A parent Codex model decides what to do next and checks the result. Skydive waits for a directive, chooses individual actions and reports back. Each parent turn uses **additional Codex quota**.

```sh
freefall --mode linux --interactive --timeout 1800 --planner \
  --prompt 'Review the open queue and identify the three most urgent items.' \
  --planner-instructions 'Keep the queue read-only. Verify each item before summarizing.'
```

The **Planner** pane in the bar and Chrome shows the goal, latest correction, active directive, follow-up message and four most recent reports. Reports carry their directive number. **Received** means Skydive acknowledged delivery. Look for a report or the parent's final summary to see what happened. Collapse the pane to keep just the summary and pause control.

Type corrections or answer the parent in the same box. A correction puts Skydive on hold until the parent sets a new directive. **Pause** suspends work and queues typed updates for the parent. **Resume** asks it to reassess the screen. You can also type `/planner pause`, `/planner resume` or `/planner status`. Disconnect to end streaming.

Change **Review every** in the pane while connected. Clicking the interval beside **Pause** also opens the pane in the bar. Choose a preset or enter 5–3600 seconds. Both interfaces save your preference. The default is 15 seconds. Skydive reports can bring a review forward to five seconds after the last review started. Turn off earlier reviews to keep a fixed interval.

For a temporary change, type `/planner interval 30` and `/planner reports off` during a session. Use `/planner reports on` to restore earlier reviews. Typed corrections always request an immediate review.

<details>
<summary><strong>Planner configuration and data sharing</strong></summary>

Save the parent's standing instructions in **Settings → Planner → Persistent meta prompt** or in `config.toml`. Freefall includes them in every parent turn. The planner keeps its working memory for one goal.

```toml
[planner]
enabled = true
model = "gpt-6.3-astra"
interval_seconds = 15
review_on_report = true
use_audio_settings = false
reasoning_effort = "low"
service_tier = "fast"
instructions = "Keep track of milestones. Check the screen before declaring success."
```

- To start with a fixed 30-second interval, pass `--planner-interval 30 --planner-review-on-report false`. Command-line overrides apply at the start of each connection. Use `--planner-model`, `--planner-reasoning-effort`, `--planner-service-tier`, `--planner-instructions` (alias `--planner-meta-prompt`) or `--no-planner` to override other defaults.
- `service_tier = "fast"` (**Settings → Planner → Fast**, sent as Codex `priority`) shortened planner turns by about a quarter in testing and uses more Codex quota. Leave it empty for the default tier. `reasoning_effort` accepts the values the planner model supports, such as `low`, `medium`, `high` or `xhigh`.
- Microphone, system audio and wake-word defaults are off in this mode. Opt in with the pre-connection controls, explicit native audio flags, or `use_audio_settings = true` to inherit ordinary settings. Audio goes to Skydive only. Type any changes the parent should act on.
- The parent receives a shared frame, your goal, recent updates, context and session notes, plus Skydive reports, recent labels and ink replies, and a summary of command types and outcomes. Screenshots can contain sensitive information. The planner gets no raw keystrokes or audio.
- Reviews stop while paused or waiting for your answer. A review error pauses work for retry. A blocked safety check or denied confirmation ends the goal.
- See the [protocol notes](docs/protocol.md#parent-directed-sessions) for the tools, acknowledgment and feedback details.

</details>

---

### Native WebRTC through a local HTTP proxy

The native peer connects directly over UDP or ICE-TCP. If your network only allows outbound connections through a local HTTP CONNECT proxy, point the native peer at its loopback address with `--rtc-http-proxy`, `rtc_http_proxy` in `config.toml`, or `FREEFALL_RTC_HTTP_PROXY` (the flag overrides the variable, which overrides the file). Set `HTTPS_PROXY` separately for signaling. This example assumes a proxy listening on port 8080.

```sh
HTTPS_PROXY=http://127.0.0.1:8080 freefall --mode linux --bar --rtc-http-proxy 127.0.0.1:8080
```

```toml
rtc_http_proxy = "127.0.0.1:8080"
```

The native Rust peer connects to a passive ICE-TCP candidate on port 443. It requires a public IPv4 candidate and a loopback proxy that accepts CONNECT without authentication. A missing candidate or refused tunnel stops the connection without falling back to direct UDP. Leave the setting unset for direct connections. The Chrome peer and Android app use separate transports and ignore it.

## Diagnostics, authentication, and tracing

- **Diagnostics (`--probe` / `--doctor`):** Verifies helper binaries, display session, `wlr-layer-shell`, XDG Desktop Portal `ScreenCast`/`RemoteDesktop` (`ConnectToEIS`), GNOME overlay extension, local tools, and account endpoints without capturing the screen or starting WebRTC:
  ```sh
  freefall --probe
  ```
- **Authentication (`--login` & in-bar Sign in):** Sign in natively with ChatGPT OAuth (browser PKCE with automatic device-code fallback) directly from `--bar` (**Sign in** / **Settings → Account**) or `freefall --login` without needing the `codex` CLI. Tokens are saved privately (`0600`) and refresh automatically. For the **Default** profile, signaling resolves credentials from `FREEFALL_ACCESS_TOKEN`, Freefall's stored sign-in, `$CODEX_HOME/auth.json` / `~/.codex/auth.json`, or a `codex app-server` fallback. Standard OpenAI API keys and third-party/OpenAI-compatible endpoints are not supported — Freefall connects exclusively to OpenAI Skydive. Neither `freefall-rtc` nor the Chrome UI ever receives the OAuth token.
- **Named accounts on Linux and Windows** — While disconnected, open **Settings → Account → + Add account**, enter a profile name, and choose **Create**. Sign in with the browser or a device code. The profile menu saves the account for future connections, wake starts and diagnostics. Each named profile uses only its own Freefall sign-in. Signing out keeps the profile. Removing it requires confirmation and switches back to **Default**.
  - Run `freefall --login --account Work` to create or renew a profile from the terminal. Use `--account Work` or `--account default` with `--bar`, `--probe` or a session to override the selection for one run. The override leaves the saved selection unchanged.
  - Profiles share Freefall’s private `auth.json` in `$XDG_STATE_HOME/freefall` (usually `~/.local/state/freefall`) or `%LOCALAPPDATA%\freefall`. Your existing native sign-in stays under **Default**. Adding the first named profile upgrades this file. Older versions only understand the single-account format, so avoid signing in with an older build while profiles are saved.
- **Session traces (`--trace`):** Appends timestamped events, command results, and audio stats to a mode-`0600` JSONL file (keep private). See [docs/protocol.md](docs/protocol.md) for wire protocol and transport details.

---

## Develop and verify

Builds three binaries on Linux (`freefall`, `freefall-rtc`, `freefall-wayland`), two on Windows (`freefall.exe`, `freefall-rtc.exe`), and the standalone Android app under [`android/`](android/). Acceptance drivers live in [`examples/`](examples/).

```sh
direnv allow
direnv exec . just check          # fmt, clippy, unit tests (offline)
direnv exec . just build-native   # release binaries
direnv exec . just android-check  # Android lint, unit tests, debug APK
nix build
```

Additional offline verification targets (without direnv, prefix with `nix develop --command`):

- `just test-headless` — real apps, typing, click-through ink, and overlay cleanup in an isolated headless Sway compositor.
- `just test-ui` — Chrome control-page cancellation and reconnection.
- `just test-audio` — Opus WebRTC loopback against a private audio sink.

Live metered acceptance drivers (isolated compositor, temporary profiles, virtual audio):

```sh
just test-live --web guide --record
just test-live --conversation --record
just test-live --paint lake --record
just test-live --web haiku --record
```
