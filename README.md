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
      <a href="#the-new-look">
        <picture>
          <source media="(prefers-color-scheme: dark)" srcset="docs/images/bar-expanded-dark.webp">
          <img src="docs/images/bar-expanded-light.webp" height="190" alt="Expanded Freefall floating control bar over a Hyprland desktop.">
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

## The New Look

Freefall now ships with the **Tandem brand identity** and a **transparent, collapsible floating control bar** in both Light and Dark themes (screenshots below adapt automatically to your GitHub color scheme).

### Collapsible floating pill

Starts as a minimal neutral capsule pill with the `ff.` mark, prompt, always-visible **Mic** toggle (animated level bars while listening), and circular play/stop button to connect or stop. Drag the `ff.` mark to reposition it, or click the chevron to reveal full controls. Ordinary status updates stay out of the pill; warnings and errors expand a status line underneath.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/bar-pill-dark.webp">
  <img src="docs/images/bar-pill-light.webp" alt="Freefall's transparent rounded floating pill bar hovering over a Hyprland desktop.">
</picture>

### Expanded controls & live settings

Expand the pill for switch toggles (**System audio**, **Wake**, **Overlay + `@ff`**, **Shortcuts**), offline **Test overlay** / **Clear overlay**, live **Log**, and **Settings** with underlined tabs and segmented controls that apply immediately and auto-save to `config.toml`.

<table>
  <tr>
    <td width="50%">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/bar-expanded-dark.webp">
        <img src="docs/images/bar-expanded-light.webp" alt="Expanded Freefall floating control bar showing prompt, toggles, overlay tests, log, and settings.">
      </picture>
      <br>
      <sub><strong>Expanded bar</strong> — prompt, mic, system audio, wake word, overlay/<code>@ff</code>, Hyprland shortcuts, and offline overlay test.</sub>
    </td>
    <td width="50%">
      <picture>
        <source media="(prefers-color-scheme: dark)" srcset="docs/images/bar-settings-dark.webp">
        <img src="docs/images/bar-settings-light.webp" alt="Freefall live Settings panel showing General, Audio, Wake, and Actions tabs.">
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
- **Math and right-to-left replies on desktop** — Replies and labels draw inline LaTeX such as `\(\frac{a}{b}\)` and center display equations such as `\[E=mc^2\]` on their own lines. Hebrew and Arabic replies align to the right. Unsupported formulas stay visible as written.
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
| **LG webOS TV** *(via local SSAP)* | Built-in `ssap://tv/executeOneShot` (960×540 landscape, no root) or optional MJPEG | Floating 16:9 live TV mirror window on your computer + optional native TV toast replies | Calibrated Magic Remote pointer, D-pad, Home/Back/media keys & IME typing | Desktop, or phone microphone in the Android app |
| **Sandbox** *(default)* | Built-in synthetic two-button desktop (pure Rust) | Rendered directly into the sandbox stream | Virtual pointer, keyboard, and buttons | Optional |

<details>
<summary><strong>Platform-specific notes (Niri, GNOME, KDE Plasma, Android, Sandbox)</strong></summary>

- **Niri:** Requires `WAYLAND_DISPLAY`, a live `NIRI_SOCKET` served by the same process, and the `niri` CLI on `PATH` (check with `freefall --doctor`). Capture, ink, and pointer input target the output focused at startup, including rotated and flipped outputs. If the focused output is absent or disabled, Freefall selects the first enabled output by name. Multiple outputs require virtual pointer protocol v2. After each configured `@ff` action Freefall rechecks the focused output — for example, map `monitor next` to `["niri", "msg", "action", "focus-monitor-next"]` to switch capture, pointer, and ink together. Virtual `Super` chords do not trigger Niri bindings; use `Ctrl` for app shortcuts, `hotkey spotlight` for the launcher, and `@ff` actions for workspace changes.
- **GNOME Wayland overlay:** GNOME Mutter does not implement `wlr-layer-shell`. Run `freefall --install-gnome-extension` to install or update the click-through ink overlay; the extension also keeps the floating Wayland control bar (`freefall-bar`) above other windows and pinned across workspaces. If GNOME Shell has not discovered it yet, log out and back in, then run `gnome-extensions enable freefall-overlay@freefall.local`. Without the extension, Freefall still runs cleanly with capture, voice, and input.
- **KDE Plasma & GNOME portals:** Portal sessions save a single-use `restore_token` under `$XDG_STATE_HOME/freefall/` (mode `0600`) so subsequent connections skip repeating the share dialog. Input prefers `libei` (EIS) and falls back to RemoteDesktop D-Bus when EIS cannot provide the granted devices. Freefall strictly respects granted permissions (a view-only session still shows ink, and denied input never falls back to `ydotool`, `wtype`, or shortcuts). Override with `--portal-input dbus` or `--portal-input eis` (or `portal_input` in `config.toml` / **Settings → General → Portal input**).
- **Linux modifiers:** Skydive's `cmd` maps to `Super` on Linux, while `Ctrl` remains the application shortcut modifier.
- **Android (on-device app):** Published to the self-hosted F-Droid repo at `https://colonelpanic8.github.io/freefall/fdroid/repo` and attached to GitHub Releases as `freefall.apk`. Build and verify locally with `just android-check` or install via `just android-install`. Sign in with ChatGPT device-code login, authorize Shizuku (with optional local Portal fallback), and grant "Display over other apps" for the click-through ink overlay and draggable HUD pill.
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
- **LG webOS TV (`--mode webos`):** Freefall drives an LG Smart TV over its local SSAP WebSocket API (`wss://<TV_IP>:3001`) without rooting the TV. Choose **LG TV…** in the control bar target dropdown to discover your TV on the LAN and accept the one-time pairing prompt on the TV screen; paired TVs (ID, name, last address, client key, and pinned leaf TLS certificate SHA-256 fingerprint) are saved in `$XDG_STATE_HOME/freefall/webos-tvs.json` (`0600`). Built-in `ssap://tv/executeOneShot` captures 960×540 frames (~2.5–3 FPS), or set `webos_mjpeg_url` / `--webos-mjpeg-url` for an external MJPEG stream. Brief `text1` replies also appear as native LG TV toast notifications unless disabled with `--no-webos-toasts`, `webos_toasts = false`, or **Settings → General → TV toasts**. For CLI use:
  ```sh
  freefall --mode webos --bar --fps 3
  ```
  Override the address or key with `--webos-url` / `FREEFALL_WEBOS_URL` / `webos_url` and `--webos-key` / `FREEFALL_WEBOS_KEY` / `webos_key`. DRM-protected streaming video may capture as black depending on the app.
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

- Opens as a compact transparent capsule pill with the `ff.` mark, an icon-only play/stop button, and an always-visible **Mic** toggle (on by default outside planner mode, with live level bars while listening and click-to-mute). Clicking the chevron expands switch toggles, **Test overlay**, **Log**, and **Settings**. Turn on **Details** in the log to also see each command, whether it worked and how long it took, plus connection events. It shows how much text was typed, never the text. Set `log_details = true` in `config.toml` to keep it on.
- **−** minimizes the bar to the system tray, where wake-word listening and any running session continue. The tray icon has a blue outline while listening for the wake word, and turns solid orange while connecting and solid green during a session. Click the tray icon to bring it back; it also returns when an action needs your approval. **−** appears only while a tray is available. On Wayland, Freefall supports hiding the bar on Hyprland and Umbriel. Umbriel requires a floating, unpinned bar and restores it on its original workspace. **×** always quits.
- **Settings** manages your account (**Settings → Account**) and configures theme, reasoning effort, FPS, timeout, session defaults, context, audio devices, wake-word options, and `@ff` local actions — applying live and auto-saving to `$XDG_CONFIG_HOME/freefall/config.toml` (`%APPDATA%\freefall\config.toml` on Windows).
- On Windows, **Settings → General → Action speed** sets the pace for the next connection. **Fast** (default) keeps direct pointer moves and the existing drag timing. **Balanced** and **Deliberate** glide the pointer from its current position, space out repeated clicks and type in smaller groups. Set `windows_action_speed` to `"fast"`, `"balanced"` or `"deliberate"` in `config.toml`. Capture FPS and model reasoning effort are independent.
- **In-bar Sign-in:** If no account is signed in yet, the bar offers a **Sign in** button directly (browser PKCE OAuth with automatic device-code fallback) without needing a terminal or the `codex` CLI.
- In the expanded Windows bar, **Pause actions** denies pending approval and lets the current action finish. Wait for **Actions paused** before taking over. Freefall releases held keys and buttons and reports skipped commands as failed. **Resume actions** accepts only commands that start arriving after you resume. Screen sharing and enabled audio stay live, and the remote task and usage can continue. Use **Stop** to disconnect.
- **Hyprland:** On Hyprland Wayland sessions, the bar uses `hyprctl` to float, pin itself across workspaces on the current monitor, clear compositor borders/shadows/blur around its transparent corners, and start near the top center below reserved panels (while preserving drags and resizing cleanly). Your Hyprland config stays unchanged; if `hyprctl` is unavailable, add a rule for class `freefall-bar` (`float`, `pin`, `decorate = false`, `no_shadow`, `no_blur`).
- **System audio** (Linux and Windows, off by default) shares playback from the default output; stop the session before changing it.
- On Windows, rest the pointer on a stroke, shape or reply card, then click **×** to dismiss it locally. Where drawings overlap, the topmost one is selected. Only the **×** receives clicks. Use **Clear overlay** for older ink that has been flattened into the background.
- When a safety check blocks an action, the "Blocked" notice stays until you dismiss it or Skydive reports a new status. Click **×** beside it in the bar, or on the notice itself on Wayland compositors with layer-shell. Either one clears both and keeps your drawings.
- **Wake** toggles offline hands-free voice triggering (`“hey freefall”` / `“stop freefall”`).
- Press `Esc` twice while the bar is focused to immediately stop the session, release any held input, and clear the overlay.
- On Windows, **Settings → General → Global shortcuts** lets you show and focus the bar or stop a session while another app has focus. Both default to **Off**. Stop never starts a session or brings the bar forward.
  - Use `Ctrl+Alt` or `Ctrl+Shift` with `A`–`Z` or `0`–`9`. For example, set `windows_show_hotkey = "Ctrl+Alt+F"` and `windows_stop_hotkey = "Ctrl+Alt+S"` at the top level of `config.toml`. Omit a setting to turn it off. If both use the same combination, only Stop can use it.
  - If another app owns a shortcut, choose a different one or release it in the other app and click **Reload** to retry.
- On X11 the bar starts unpinned. **Settings → General → Keep on top** lasts until exit and appears on window managers advertising `_NET_WM_STATE_ABOVE`. While disconnected, **Save bar defaults** copies the current monitors, Mic, Wake, and Overlay into `config.toml`. Saving Wake on starts the listener on the next launch. Explicit launch flags still take priority.
- Pass `--bar-theme dark` for dark mode (or switch live in **Settings**).
- For square corners on Linux or Windows, set `bar_corner_radius = 0` at the top level of `config.toml` and click **Reload** in **Settings**. Use a whole number from 0 to 25 logical pixels. The default of 25 gives the collapsed bar fully rounded ends. The expanded bar uses the same radius. Controls keep their own shapes.

To disconnect after three minutes of inactivity and leave the bar ready to reconnect, set **Settings → General → End when idle** to 180 seconds, add `idle_timeout = 180` to `config.toml`, or pass `--idle-timeout 180`. Changes apply on the next connection. The bar counts down the last 15 seconds (or the last half of a shorter timeout), and **Keep going** restarts the timer. The timer starts when the session connects. Speech in either direction, input in the bar, messages and Skydive actions restart it. The countdown pauses while an action runs. Screen updates, shared system audio and wait commands do not extend the session. Speech detection runs locally on existing audio streams and works with Wake off.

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

### Cargo (`crates.io`)

- **Prebuilt binaries via [`cargo-binstall`](https://github.com/cargo-bins/cargo-binstall) (recommended for Cargo users on Linux & Windows `x86_64`):**
  ```sh
  cargo binstall freefall
  ```
- **From source via `cargo install`:** Requires the native build dependencies listed in **Build from source** below (on Windows, set `CMAKE_POLICY_VERSION_MINIMUM=3.5` and pass `--no-default-features` to skip the Linux-only `freefall-wayland` helper):
  ```sh
  cargo install freefall --locked
  ```

### Android

- **F-Droid / Obtainium:** [Add Freefall to F-Droid](https://colonelpanic8.github.io/freefall/#fdroid) or enter the self-hosted repository address `https://colonelpanic8.github.io/freefall/fdroid/repo`.
- **Direct APK:** Download `freefall.apk` from the [latest GitHub Release](https://github.com/colonelpanic8/freefall/releases/latest).
- Sign in with ChatGPT device-code login, grant **Shizuku** (optionally add local Portal as a fallback), and allow **Display over other apps**.

> [!NOTE]
> **Known Android device and installer caveats:**
> - **Google Play Protect blocks direct APK installs (e.g. in India):** In some regions, Play Protect blocks APKs installed from a browser, messaging app, or file manager when the app declares notification access (Freefall declares it for optional notification features and leaves it off unless enabled). Leave Play Protect on and try installing via **F-Droid** or **Obtainium** instead; see [Play Protect blocks the install](android/SETUP.md#play-protect-blocks-the-install).
> - **Shizuku helper crashes on some MediaTek / ColorOS (OPPO) devices:** An upstream Shizuku/MediaTek bug ([Shizuku #1198](https://github.com/RikkaApps/Shizuku/issues/1198)) can crash Shizuku's helper inside `LoadedApkSocExtImpl.preloadRes` before Freefall loads, even when Shizuku shows Freefall as authorized. On Shizuku 13.6.0, try the official [Shizuku 13.5.4](https://github.com/RikkaApps/Shizuku/releases/tag/v13.5.4) release, or configure **Portal** and choose **Settings → Screen control → Portal first** (with **Virtual display** off) for regular screen sharing while keeping Shizuku running; see [Verify and troubleshoot](android/SETUP.md#verify-and-troubleshoot).

For full-screen apps, choose **Settings → Skydive overlay → Floating controls → Minimal**. A translucent sharing indicator stays small during actions and replies. Drag it to either edge, tap it to read the latest reply or select **End**, or hold it to change the controls. Freefall remembers the position separately for portrait and landscape. **Show Skydive's taps** and **Show drawings** work independently. Stream warnings and stop notices remain visible.

**Turn ended** means Skydive finished its current turn. Sharing stays active and you can speak or type a follow-up in the same session. **Interrupt** starts a fresh conversation. If the session closes, Freefall shows the reason when available. Skydive decides when a turn ends; Freefall never sends a follow-up on your behalf.

**Settings → Custom instructions** saves workflows, preferences or a reply language and sends them to Skydive at the start of every session: screen sharing, virtual display and voice assistant. Edits apply from the next session. The text is stored unencrypted in app settings and included in Android backups, so keep passwords out of it.

**LG TV** lets Freefall control an LG webOS TV on the same network instead of the phone. Tap **LG TV…** on the start screen, choose the TV and accept the prompt it shows. After that, pick **This phone** or the TV before you start. The session keeps running while the phone is locked, and Freefall shows a live preview you can tap, scroll and navigate. Replies also appear on the TV unless you turn off **Settings → LG TV → Show replies on the TV**. Drawings cannot be shown on the TV, and some video apps capture as black. Neither Shizuku nor the overlay permission is needed. Android 17 and later asks for access to nearby devices. The voice assistant always controls the phone.

#### Voice assistant on Android

Follow the [Android setup checklist and ADB runbook](android/SETUP.md) for installation, Shizuku pairing, permissions, lock-screen testing and recovery after a reboot.

Open **Settings → Voice assistant** in Freefall. Check your ChatGPT sign-in, microphone permission and Shizuku status. Choose Freefall as the default digital assistant to use Android's assistant gesture. Hands-free mode uses the microphone, spoken replies and a separate display with your signed-in apps. It requires Android 13 or later and Shizuku. The display shares your app data.

- **Headphone button** has its own Android default. Hold the button and choose **Freefall → Always**. This turns on the mic. On Android 17 and later, **Bluetooth headset → Allow** in Freefall's voice assistant settings lets Freefall request the paired headset's mic.
- **Home** on the virtual display opens a searchable Apps grid. Skydive can see the app names and icons displayed there. Some apps require authentication or block secondary displays.
- **Allow use while locked** starts off on a new install or when upgrading from a version without this setting. Anyone who can invoke Freefall can use your apps and hear replies without unlocking. Android may light the lock screen on phones where both displays share a power group. Freefall leaves physical panel power under Android's control.
- **Share notification summaries** is a separate opt-in. With notification access, it includes up to ten recent notifications in the starting prompt for a virtual session. Opening the notification list also shows its contents to Skydive. Actions that require authentication are unavailable while locked.
- **Interrupt** cuts off speech and pending actions. It opens a new Skydive conversation on the same display, preserving mute. A command already sent to Android can finish. When **New conversation** appears, unmute if needed and repeat any instructions you still want Skydive to follow. **End** closes the session.
- A rising chime plays when the assistant starts listening and a falling chime when the session ends.
- **Wear OS watch** — Install `freefall-wear.apk` on a paired watch and add the **Ask Freefall** complication. Tap it and start talking. The phone runs the session, even while locked, and the watch supplies the microphone. Replies appear on the watch. The speaker button chooses whether it also reads them aloud, and the phone button shows the screen Skydive is using. See [Use a Wear OS watch](android/SETUP.md#use-a-wear-os-watch).

- Android must deliver the gesture. After a reboot, unlock the phone once and restart Shizuku if needed. A battery exemption may help network recovery from sleep. Startup stops after 20 seconds if the required services or network remain unavailable.

The [release workflow](.github/workflows/release.yml) publishes automatically whenever a push to `main` bumps the version in `Cargo.toml`, uploading all packages, `freefall.apk`, and `SHA256SUMS`, and publishing the crate to [crates.io](https://crates.io/crates/freefall).

<details>
<summary><strong>Build from source (Linux & Windows)</strong></summary>

Freefall builds with current stable Rust (1.89+, edition 2024), `curl`, `tar`, `patch`, and native headers for OpenH264 and Opus. Ink and sandbox rendering are pure Rust (`tiny-skia` + `cosmic-text`) and do **not** require Cairo or Pango.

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
- **Wayland overlays** — When KDE shares the whole workspace, Freefall uses the compositor’s monitor layout automatically. On KDE workspace shares and Hyprland or Umbriel with `--monitors all`, replies wrap on the monitor where they start. Replies in gaps move to the nearest monitor. **Test overlay** draws a sample on each output. After changing the layout or unplugging a monitor, start a new session from the bar or restart the CLI.
- **Multi-monitor (Hyprland & Windows):** Defaults to the focused Hyprland monitor on Linux or the primary monitor on Windows. Pass `--monitors all`, set `monitors = "all"`, or pick **all** in **Settings** to share every active monitor in its physical layout (including negative coordinates and mixed-DPI Windows displays) with ink layers on each display. Target a specific monitor with `--monitors 2`, `--monitors DISPLAY2`, or `--monitors DP-2`.
- **Pause while you use the computer (Windows, off by default).** Turn on **Settings → General → Local input**, or set `windows_input_grace_ms = 1500` in `config.toml` (0–10000, 0 disables), then connect. Moving the mouse or typing makes Freefall release held inputs and skip waiting actions, and the bar shows that it is paused. New actions run once you have been idle for that long. Holding a mouse button keeps the pause active. After you allow a confirmation, the approved action waits for the same quiet period. While connected, Freefall installs system-wide mouse and keyboard hooks that check only whether input is physical and which mouse button changed, never key codes, text or pointer positions. Some antivirus software may flag hooks like these. Input already sent to Windows may complete, and screen and audio sharing continue. Use **Stop** to disconnect.
- **Hyprland display sleep** — With `--monitors all`, Freefall keeps the initial layout. Sleeping or failed displays appear black and reject pointer targets. They return automatically when capture resumes at the original position and size. Keyboard input still follows compositor focus. If every display is unavailable, the usual capture retries and disconnect timeout apply.
- **Typewriter animation:** Replies appear immediately by default. Enable progressive reveal on Wayland layer-shell desktops via **Settings → General → Typewriter animation**, `typewriter = true`, or `--typewriter` (`--no-typewriter` forces instant).
- **Speed:** Skydive's `reasoning_effort` (`none`, `xlow`, `low`, `medium`, `high`, `xhigh`) is the main latency control; `none` and `xlow` respond fastest. The service exposes no separate speed or service-tier field for the Skydive engine.
- **Preview context offline:** Inspect exact generated instructions before authenticating or streaming:
  ```sh
  freefall --mode linux --print-context
  ```

```toml
bar_theme = "dark"
bar_corner_radius = 25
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

Set `task_memory = true` in `config.toml` (or `session.json`), enable **Task memory (beta)** in `--bar` (**Settings → General** or **Context** while disconnected), or override per run with `--task-memory` / `--no-task-memory`. Toggling it in the bar saves to `config.toml`, keeping configuration separate from the local task archive. Available for Linux, Windows and sandbox sessions (ignored in Android, iOS and webOS modes). Each user and account has a separate archive. Native and Chromium sessions share it. Sandbox sessions use their own archive.

When enabled, Freefall saves task records locally and sends the snapshot and requested history pages back to Skydive on reconnect. Freefall tries to resume unfinished work. [Live testing](docs/protocol.md#task-history-on-reconnect) confirmed text recall for a completed task. Voice recall and resuming unfinished tasks remain unverified.

> [!WARNING]
> Requests and task titles can be stored in plain text. Keep the archive private. It lives under `$XDG_STATE_HOME/freefall/task-memory` (default `~/.local/state/freefall/task-memory`) or `%LOCALAPPDATA%\freefall\task-memory` on Windows. On load, Freefall filters expired items and deletes archives at least 30 days old.

While disconnected, open **Context → Local history** to search the first 256 characters of each plain text preview in the selected account’s desktop or sandbox archive. Reading the archive may refresh your login. Wait for loading or deletion to finish before connecting. **Delete locally** removes one item, or a task and archive entries explicitly linked by task ID. Unlinked items remain until removed separately. No remote data is deleted. Archives with active or queued tasks are read-only. Sealed content is never decoded.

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

The default **Step** mode waits for a fresh directive after each objective. For ongoing work with independent steps, choose **Continuous** in the bar before connecting or pass `--planner --planner-mode continuous`.

```sh
freefall --mode linux --interactive --timeout 300 --planner --planner-mode continuous \
  --prompt "Monitor the local build dashboard. Inspect failed jobs while others run. Stay read-only and report new failures."
```

In **Continuous** mode the parent manages strategy. The directive establishes the scenario, Skydive's role and the limits of the task. The parent queues up to six short-term orders and decides when to change course. Skydive handles selection, positioning and timing. If an order becomes impractical, it reports the change and continues other feasible work. When the queue runs out, it reports once and waits for more orders.

The parent can replace the queue without interrupting a gesture. The Planner pane shows the latest queue and its receipt. Skydive tracks completion itself, so the list can include finished items. Use **Pause** or type a correction to interrupt work immediately.

#### Prepare before connecting

`--planner-prepare` asks the local Codex CLI to research the goal with live web search and print a reusable brief. This uses Codex quota without opening a Freefall capture or Skydive connection. Review the brief, then pass it to the parent with `--planner-brief`. Reserve `--context` for shared information such as the scenario and controls.

```sh
goal='Triage the open support tickets in the visible browser window. Tag and assign them without replying.'
freefall --planner-prepare --prompt "$goal" > brief.txt
cat brief.txt
# Once the ticket queue is open
freefall --mode linux --planner --planner-mode continuous --planner-interval 10 \
  --prompt "$goal" --context "J and K move between tickets. L opens the label menu." \
  --planner-brief "$(cat brief.txt)" --timeout 420
```

**Limited** is the default. It runs preparation with a read-only Codex sandbox and gives the live parent only the planner decisions described in the [protocol notes](docs/protocol.md#parent-directed-sessions). For live web search and other tools during play, choose **Full access** in the Planner pane or pass `--planner-tools full` on the live command. The parent prioritizes the current screen and can use tools if it gets stuck. Both preparation and full access require a signed-in `codex` on `PATH`. The local account and configuration can differ from Freefall's.

> [!WARNING]
> Full access lets the parent run unrestricted shell commands, change files and use configured tools and the network without asking. Use it only for trusted tasks. This also applies to preparation if you pass `--planner-tools full` there. Skydive's input controls only govern commands sent through Freefall.

#### During a session

Type corrections or answer the parent in the same box. A correction puts Skydive on hold until the parent sets a new directive. **Pause** suspends work and queues typed updates for the parent. **Resume** asks it to reassess the screen. You can also type `/planner pause`, `/planner resume` or `/planner status`. Disconnect to end streaming.

Change **Review every** in the pane while connected. Clicking the interval beside **Pause** also opens the pane in the bar. Choose a preset or enter 5–3600 seconds. Both interfaces save your preference. The default is 15 seconds. Skydive reports can bring a review forward to five seconds after the last review started. In Continuous mode, so can two seconds without activity. Turn off earlier reviews to keep a fixed interval.

For a temporary change, type `/planner interval 30` and `/planner reports off` during a session. Use `/planner reports on` to restore earlier reviews. Typed corrections always request an immediate review.

To watch the exchange, start Freefall with `--trace session.jsonl`. From the checkout, run the following in another terminal.

```sh
tail -n +1 -F session.jsonl | python3 scripts/planner-trace.py --reviews
```

Use `python3 scripts/planner-trace.py session.jsonl` afterward for just the messages, receipts and Skydive reports. Add `--reviews` to see silent decisions, review latency and tool activity. Receipts confirm delivery. Check the screen or a report to verify progress. Keep the file and terminal output private.

To compare a planner run with a solo run, use `python3 scripts/planner-trace.py --stats session.jsonl`. Each session produces one JSON line with the longest input gap, the share of time spent in input gaps over two seconds (`idle_percent`), messages sent and acknowledged, and the number of inputs completed during reviews. Input APM counts successful clicks, drags, keypresses and holds per minute across the recorded session, including connection and teardown. Repeated inputs can count even if they had no effect in the application.

<details>
<summary><strong>Planner configuration and data sharing</strong></summary>

Save the parent's standing instructions in **Settings → Planner → Persistent meta prompt** or in `config.toml`. Freefall includes them in every parent turn. The planner keeps its working memory for one goal.

```toml
[planner]
enabled = true
mode = "step" # or "continuous"
tools = "limited" # or "full" for unrestricted local Codex
model = "gpt-6.3-astra"
interval_seconds = 15
review_on_report = true
use_audio_settings = false
reasoning_effort = "low"
service_tier = "fast"
instructions = "Keep track of milestones. Check the screen before declaring success."
brief = "" # Optional reference material for the parent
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

In **Settings → Account**, press **Refresh** to check the current profile's Skydive allowance. **Usage reminders** (`usage_reminders = true`, off by default) checks on connection and about once a minute while connected, less often after failures. The bar briefly shows a notice when usage reaches 50%, 80%, 95% or 100%, and keeps it in the log. Trials can have their own allowance. If a refresh fails, the bar says why and keeps the last reading with its age. Reminders leave the session running and do not set spending limits or authorize purchases.

**Skydive offer failed (HTTP 403 Forbidden)** means the session request was refused before WebRTC connected. Usage and session access are checked separately. Run `freefall --probe` with the same profile and check the `[Account]` section. If reporting a problem, share only the error code or sanitized reason and the `tbo/primary` availability value. Keep account identifiers, credentials, and full logs private.

- **Diagnostics (`--probe` / `--doctor`):** Verifies helper binaries, display session, `wlr-layer-shell`, XDG Desktop Portal `ScreenCast`/`RemoteDesktop` (`ConnectToEIS`), GNOME overlay extension, local tools, and account endpoints without capturing the screen or starting WebRTC:
  ```sh
  freefall --probe
  ```
- **Authentication (`--login` & in-bar Sign in):** Sign in natively with ChatGPT OAuth (browser PKCE with automatic device-code fallback) directly from `--bar` (**Sign in** / **Settings → Account**) or `freefall --login` without needing the `codex` CLI. Tokens are saved privately (`0600`) and refresh automatically. For the **Default** profile, signaling resolves credentials from `FREEFALL_ACCESS_TOKEN`, Freefall's stored sign-in, `$CODEX_HOME/auth.json` / `~/.codex/auth.json`, or a `codex app-server` fallback. Standard OpenAI API keys and third-party/OpenAI-compatible endpoints are not supported — Freefall connects exclusively to OpenAI Skydive. Neither `freefall-rtc` nor the Chrome UI ever receives the OAuth token.
- **Named accounts on Linux and Windows** — While disconnected, open **Settings → Account → + Add account**, enter a profile name, and choose **Create**. Sign in with the browser or a device code. The profile menu saves the account for future connections, wake starts and diagnostics. Each named profile uses only its own Freefall sign-in. Signing out keeps the profile. Removing it requires confirmation and switches back to **Default**.
  - With named profiles, **Settings → Account → Check all profiles** asks once for the Skydive usage of Default and every named profile, so you can compare them before switching. The selected profile and any open session stay as they are, but saved sign-ins may refresh. Readings show their age and remain after you switch profiles. They are a snapshot, not a spending limit.
  - Run `freefall --login --account Work` to create or renew a profile from the terminal. Use `--account Work` or `--account default` with `--bar`, `--probe` or a session to override the selection for one run. The override leaves the saved selection unchanged.
  - Profiles share Freefall’s private `auth.json` in `$XDG_STATE_HOME/freefall` (usually `~/.local/state/freefall`) or `%LOCALAPPDATA%\freefall`. Your existing native sign-in stays under **Default**. Adding the first named profile upgrades this file. Older versions only understand the single-account format, so avoid signing in with an older build while profiles are saved.
- **Session traces (`--trace`):** Appends timestamped events, command results, and audio stats to a mode-`0600` JSONL file. Planner traces include the parent's task brief, decisions (including waits), queue and review latency. Local Codex traces can also contain search queries, tool names and the prepared brief. Keep traces private. See [docs/protocol.md](docs/protocol.md) for wire protocol and transport details.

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
