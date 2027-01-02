# Changelog

All notable changes to Freefall are documented in this file.

## [Unreleased]

### Added
- The control bar can end idle sessions from **Settings → General → End when idle** or `idle_timeout` in `config.toml`. It was previously only available as `--idle-timeout`. The bar now counts down before it disconnects, with a **Keep going** button.

## [0.28.0]

### Added
- On Umbriel, the control bar can hide in the system tray. Showing it switches to the workspace where you hid it.

### Fixed
- On Umbriel, clicks land in the right place when the shared output is rotated or flipped. Reconnect after rotating an output during a session.
- On Umbriel, Skydive can open the DMS launcher. Typing and key presses are refused if the launcher loses focus, so they never reach another window.

## [0.27.1]

### Fixed
- Desktop sessions no longer run clicks, typing or other actions that follow a hangup or a session-ending stop in the same batch. They are reported as failed. A closing reply still appears.

## [0.27.0]

### Added
- A Wear OS app with an **Ask Freefall** complication. Tap it to talk to Skydive through the watch while your phone stays locked. Replies appear on the watch, with optional speech and a view of the phone's virtual display. The phone app now includes Google's proprietary Wear OS client library.

## [0.26.0]

### Added
- On Linux and Windows, the tray icon has a blue outline while Freefall is listening for the wake word, so standby is easy to tell from an active session (solid green) and from wake word being off (plain logo).

## [0.25.0]

### Added
- On Android, choose **Minimal** under **Floating controls** for a small translucent sharing indicator. Tap it for the latest reply and **End**, or hold it for settings.

### Changed
- Android shows **Turn ended** when you can follow up in the same session and **New conversation** after an interrupt. Freefall reports connection loss, timeouts and limits when known.

### Fixed
- Android keeps **End** accessible in landscape and accepts taps on the controls during rapid status updates.

## [0.24.2]

### Changed
- Android: the voice assistant card is smaller, sits in the bottom corner on unfolded phones and tablets, and no longer dims the screen. It matches the floating controls, and the orange dot in the logo shows whether Freefall is listening, busy or muted. When opened with the assistant gesture, you can keep using the app behind it. Tap **Hide** to dismiss it.

## [0.24.1]

### Fixed
- On Linux and Windows, a "Blocked" safety notice no longer stays up with no way to close it. Click **×** beside it in the bar, or on the notice itself on Wayland compositors with layer-shell. Your drawings are kept.

## [0.24.0]

### Added
- On Linux and Windows, the tray icon shows when a session is running: white on green while connected, on orange while connecting, and the plain logo otherwise.

## [0.23.0]

### Added
- On Linux and Windows, a minimize button hides the control bar in the system tray. Wake word and any running session continue, and the bar returns when an action needs your approval. The button appears only while a tray is available.

### Changed
- On Linux and Windows, closing the control bar always quits. The **Close to tray** setting is gone, and `close_to_tray` in `config.toml` is ignored.

### Fixed
- On Hyprland, hiding the control bar to the tray now removes it from the screen.
- On Linux, a tray service running without a panel no longer counts as a tray.

## [0.22.0]

### Added
- Android: **Settings → Log** shows connection steps, each action and any problems, with timings. You can filter, copy or share it, and error messages link to it. Typed text, replies and notifications are left out, and the log is kept only until Freefall closes.
- On Linux and Windows, turn on **Details** in the control bar's log to see each command, whether it worked and how long it took. Set `log_details = true` in `config.toml` to keep it on.

## [0.21.0]

### Fixed
- Android: a service error no longer ends the session unless it interrupts a message you just sent. A temporary sign-in server failure no longer asks you to sign in again, and connection failures show the service's reason.
- Android: scrolling starts where Skydive points, and Skydive is no longer told to expect TV notifications when they are off.
- On Linux and Windows, when an input fails, the rest of that batch is skipped, so text is not typed after a missed click.
- On Linux and Windows, Skydive no longer starts tasks described in your saved instructions until you ask for them.
- On Linux and Windows, a connection that drops for eight seconds ends the session with a reason. A slow network check at startup no longer stops a session that has a usable address, and a screen capture that hangs at startup is reported after 10 seconds.
- Controlling an Android phone from a computer: scrolling starts at the pointer and stays away from the screen edges.
- LG TVs: screenshots and pointer connections are accepted only from the paired TV, and discovery searches twice.

## [0.20.4]

### Fixed
- Android: rotating or unfolding the phone, or opening a landscape game, no longer ends the session. Freefall drops actions chosen for the old screen and continues once Skydive has seen the new one.
- Android: actions no longer all fail after the phone has slept or its clock has changed while Freefall stayed running.
- Android: when Freefall skips an action, the action list shows why and Skydive can explain it, instead of reporting an unknown failure.

## [0.20.3]

### Fixed
- On Linux and Windows, voice, `--bar`, `--interactive` and `--ui` sessions stay connected when Skydive finishes a request, instead of disconnecting and losing the conversation. Asking Skydive to hang up still ends the session, and `--prompt` runs still exit when done unless you add `--mic`. Headless `--wake-word` sessions stay live until the stop phrase, a hangup or `--timeout`.

## [0.20.2]

### Fixed
- Android: a session no longer ends when Freefall can't type into the current app. The floating controls show the reason, and Skydive can try another way.
- On Linux and Windows, the usage display warns when a Plus trial has reached its limit, even if the service still reports 99% used.

## [0.20.1]

### Security
- Android: another app could collect a saved Portal token by taking Portal's port while Portal was stopped. Freefall now confirms that Portal is listening before sending it. To replace a token, clear Portal's app data. Reported by Yiheng Sun (Xi'an Jiaotong University).

### Changed
- Android: Portal now needs an official Mobilerun Portal release and, on Android 11 and later, Shizuku running with Freefall allowed. It no longer works on Android 10.

## [0.20.0]

### Added
- On Linux and Windows, replies and labels now render inline and display LaTeX. Unsupported formulas stay visible as written.
- Desktop replies in Hebrew and Arabic align to the right even when they start with a Latin name.

### Fixed
- On Android, Freefall now reports when the Shizuku helper fails to start. Regular screen sharing can then try Portal if configured. Virtual display sessions never fall back to sharing the phone's screen.

## [0.19.0]

### Added
- On Linux and Windows, set `bar_corner_radius = 0` in `config.toml` for square corners on the floating bar. The default is 25.

### Changed
- Screen sharing on KDE and GNOME uses less CPU on large desktops and requests the frame rate set by `--fps`.
- The desktop client shows the reason for HTTP 403 errors when Skydive provides one. The usage display warns when the service reports `allowed=false`.

### Fixed
- Replies wrap on one monitor instead of stretching across screens or getting cut off on KDE, Hyprland and Umbriel. **Test overlay** previews each monitor.
- On KDE, Freefall can type characters missing from the active keyboard layout and follows layout changes during a session.
- Wayland input no longer stalls when a keyboard or pointer message arrives in parts during setup.
- On busy systems, Freefall gives Hyprland more time to report which monitors are awake.

### Security
- You can now [report vulnerabilities privately on GitHub](https://github.com/colonelpanic8/freefall/security/advisories/new).

## [0.18.1]

### Fixed
- Android: typed sessions with **Live microphone** off show what Freefall is doing instead of "Microphone unavailable".
- Android: a TV in standby is always reported as off. Sometimes the app said only that the TV closed the connection.
- Android: Skydive is told to leave the TV as you set it. It could reopen an app after you pressed Home.
- Android: the keyboard closes after you send a request, so it no longer covers the live preview and the reply.

## [0.18.0]

### Added
- Android: control an LG webOS TV from the phone. **LG TV…** on the start screen finds TVs on the network and pairs with one, and later sessions can target **This phone** or the TV. TV sessions keep running while the phone is locked and show a live preview with Back, Home and tap controls. **Settings → LG TV** turns off replies on the TV and forgets saved TVs. Shizuku is not needed.
- Planner: **Continuous** mode (`--planner-mode continuous`) gives Skydive a short queue of orders and updates it without interrupting work in progress. If Skydive runs out of work, the next review comes early.
- Planner: `--planner-prepare` researches a goal with the local Codex CLI and prints a brief to pass to `--planner-brief`. **Full access** (`--planner-tools full`) lets the parent use live search, the shell and configured tools during a session.
- `scripts/planner-trace.py` shows the exchange between the parent and Skydive from a `--trace` file and summarizes activity with `--stats`.

### Changed
- In planner sessions, Skydive's written replies go to the parent and are no longer drawn on the desktop. Diagram labels still appear.
- Windows sessions use Skydive's Windows keyboard profile, including the Windows key and F1 to F12, instead of the macOS one.
- Linux, iPhone, Android and LG TV sessions tell Skydive that its built-in macOS instructions do not apply and describe how to open apps, go back and type on that device.

### Fixed
- Bursts of short `computer.sleep` commands no longer add up to long delays before the next action.
- `--mode android` supports the Home key.
- `--mode webos` opens the Home screen for the `spotlight` hotkey instead of failing.

## [0.17.0]

### Added
- Control bar target selector dropdown in the expanded header so desktop sessions (`Linux` / `Windows`) can switch between desktop, `iPhone`, and paired LG webOS TVs (or discover and pair a new TV via `LG TV…`) while disconnected without relaunching from the terminal.
- LG webOS TV backend (`--mode webos`, `--webos-url`, `--webos-key`, `--webos-mjpeg-url`, `--no-webos-toasts`, plus **Settings → General → LG TV / TV address / TV toasts**): supports on-demand LAN SSDP discovery, cancellable SSAP pairing with status-line countdown and pinned TLS certificate fingerprints stored in `$XDG_STATE_HOME/freefall/webos-tvs.json` (`0600`), unrooted `ssap://tv/executeOneShot` 960×540 JPEG capture (with optional MJPEG override), calibrated Magic Remote pointer/drag/scroll, D-pad/media/HOME/BACK keys, IME text entry, and optional non-blocking LG TV toast notifications for `text1` replies.
- Automatic Linux USB WebDriverAgent startup and teardown for `--mode ios` (`--ios-usb`, `ios_usb`, `--ios-wda-bundle-id`, `ios_wda_bundle_id`, plus **Settings → General → Phone link / WDA bundle ID / WDA URL / MJPEG URL**): detects an installed `WebDriverAgentRunner` bundle, starts a userspace `go-ios` tunnel, launches `runwda`, forwards ports `8100`/`9100` to `127.0.0.1` via `iproxy`, wakes the phone on connect, and tears down all helpers on disconnect. Needs a running `usbmuxd` service, with `ios` (go-ios) and `iproxy` (libusbmuxd) on `PATH`.
- Offline **Live view** preview in the control bar for remote mirror targets (`--mode ios`, `--mode webos`), letting you inspect what Skydive sees and test/clear/hide ink before starting a metered session, with seamless zero-restart handoff into **Connect**.

### Changed
- Upgraded the remote live-view mirror window (`freefall-mirror`) into a frameless, always-on-top floating overlay supporting both portrait phone and 16:9 landscape TV feeds, with a live status/FPS HUD bar, **Pinned** toggle, **Compact / Large / Fit** size presets, resize grip, and automatic Hyprland floating, workspace pinning, and bottom-right corner placement.

## [0.16.0]

### Added
- Android: **Settings → Custom instructions** saves standing instructions, such as app workflows, preferences or a reply language, and sends them to Skydive with every screen-sharing, virtual display and voice assistant session.
- Android: Shizuku text input accepts Chinese, emoji and other Unicode text, and can replace existing text on the main screen and on virtual displays. It leaves the clipboard and keyboard settings alone.
- **Settings → Account → Refresh** shows the Skydive allowance for the current profile, and **Check all profiles** compares every saved profile. **Usage reminders** (`usage_reminders`, off by default) show a notice at 50%, 80%, 95% and 100%.
- **Context → Local history** searches and deletes local task memory records while disconnected.
- Windows: **Pause actions** in the expanded bar stops desktop actions without disconnecting.
- Windows: **Settings → General → Local input** (`windows_input_grace_ms`, off by default) pauses desktop actions while you use the mouse or keyboard. Freefall releases held inputs, skips waiting actions and shows the pause in the bar.
- Windows: optional global shortcuts show the bar or stop a session while another app has focus (`windows_show_hotkey`, `windows_stop_hotkey`).
- Windows: **Settings → General → Action speed** (`windows_action_speed`) slows pointer movement, repeated clicks and typing so they are easier to follow.
- Windows: rest the pointer on a drawing or reply card and click **×** to dismiss only that one.

### Changed
- The control bar uses the Inter font and play and stop icons. The expanded panel labels **Connect** and **Stop**, shows the session status beside the logo and adds icons to the Context, Planner, Log and Settings tabs.
- The collapsed control bar keeps its width while you type. It still widens for confirmations, planner questions and sign-in.
- On Hyprland, the control bar floats and stays pinned across workspaces without changes to your Hyprland config.

### Fixed
- On Wayland, the control bar no longer opens cropped or expands to a blank panel when the compositor drops a resize.
- The Windows control bar no longer shows black wedges outside its rounded corners when collapsed or expanded.
- Opening or closing the expanded bar keeps the text cursor, selection and undo history in the prompt.
- Sharing the full workspace on KDE Plasma with several monitors no longer sends every pointer move and click to one monitor. `libei` input now follows the monitor layout. When it cannot tell where the shared area is, such as a KDE rectangular region across several monitors, `--portal-input auto` uses RemoteDesktop D-Bus input instead.
- On Hyprland with `--monitors all`, a monitor that is asleep no longer stalls capture or ends the session. It appears black until it wakes.
- On Hyprland, typed text no longer arrives garbled in XWayland and Chromium apps, erasing at the edge of the screen no longer stops the overlay, and the offline overlay test uses the saved monitor selection.
- Reaching the Skydive usage limit is reported right away instead of as a startup timeout.

## [0.15.0]

### Added
- Experimental `--mode ios`, which views and controls an iPhone through WebDriverAgent from Linux, Windows or macOS. Set its address with `--ios-wda-url`, `FREEFALL_IOS_WDA_URL` or `ios_wda_url` in `config.toml`. Drawings and replies appear over a live view of the phone in a window on your computer; `--ios-view text` or `ios_view = "text"` shows written replies only.
- Opt-in experimental task memory across Skydive sessions on Linux, Windows and sandbox (`task_memory = true` in `config.toml`, `--task-memory` / `--no-task-memory`, or **Task memory (beta)** in `--bar` **Settings → General** and **Context**). Local archives live under the user state directory per account and mode and can be cleared with `--reset-task-memory`.
- GNOME Shell extension support for pinning the Wayland control bar (`freefall-bar`) above other windows and across workspaces.

### Changed
- Restyled the floating desktop control bar with a neutral monochrome light/dark capsule design while keeping the Freefall mark and wordmark in brand colors, icon-only session and send buttons, animated microphone level bars, switch toggles, underlined Settings tabs with segmented controls, and automatic compositor resize retries.

### Fixed
- Fixed a panic on Linux when exiting the control bar caused by constructing the system tray shutdown timeout outside the Tokio runtime.
- A short screen capture stall no longer ends a live session. Capture now retries for 10 seconds, with input blocked and no old frames sent, and `grim` gets 3 seconds per frame instead of 1.5. `--monitors all` on Hyprland skips monitors that are powered off when the session starts.

## [0.14.0]

### Added
- Planner speed settings: `[planner].reasoning_effort` and `service_tier`, also `--planner-reasoning-effort`, `--planner-service-tier` and **Settings → Planner → Effort / Fast**. `fast` requests Codex priority processing, which made planner turns about a quarter faster in testing and uses more quota.
- `xhigh` Skydive reasoning effort on desktop and Android, now accepted by the service.

## [0.13.3]

### Fixed
- The native desktop peer now connects when Skydive is reachable only through its passive TCP candidates, instead of staying in ICE checking until the session deadline. `freefall-rtc` moved to webrtc 0.21.4, which dials passive ICE-TCP candidates directly; the private webrtc-sctp patch is no longer needed. Android already used TCP candidates and is unchanged.

## [0.13.2]

### Added
- Opt-in ICE-TCP for the native peer through a local HTTP CONNECT proxy, configured with `--rtc-http-proxy`, `FREEFALL_RTC_HTTP_PROXY` or `rtc_http_proxy` in `config.toml` (preserved by bar Settings). A clean tunnel close now ends the session gracefully instead of failing.

### Fixed
- Stopped sending the stale pinned `oai-client-version` header on every platform (Linux, Windows, macOS and Android), which the Skydive offer endpoint now rejects with HTTP 403. Clients identify as `Freefall/<version> (<os>) SkydiveEvents/1`.
- Kept update checks working past the anonymous GitHub API rate limit: requests use `GH_TOKEN`/`GITHUB_TOKEN` when set, fall back to the `releases/latest` redirect and the release's `SHA256SUMS`, and rate-limit errors now say so with a wait time instead of a bare HTTP 403.

## [0.13.1]

### Improved
- Clarified missing-credential errors so they lead with Freefall's built-in ChatGPT sign-in (`freefall --login` / in-bar **Sign in**) and note that the `codex` CLI is not required.
- Added a pre-flight CLI auth check before spawning media workers that fails fast when non-interactive and offers an interactive `Sign in with ChatGPT now? [Y/n]` prompt on terminals.
- Marked `codex` as optional (`(not installed; optional — use \`freefall --login\`)`) in `--probe` / `--doctor` tool diagnostics.

## [0.13.0]

### Added
- Built-in auto-update support (`--check-update`, `--update`, `--no-auto-update`, and `auto_update` in `config.toml`) with automatic background checks on startup and every 6 hours, an in-bar update banner, system tray menu entry, and **Settings → General → Updates** controls.
- Verified (`SHA256SUMS`) one-click in-place silent upgrades and automatic relaunch for Freefall's Windows Inno Setup installer (`Freefall-*-x86_64-setup.exe`) and Linux AppImage builds.
- Enhanced the Windows Inno Setup installer with `/WAITPID` handoff, `/RESTARTFREEFALL=1` silent relaunch support, and an optional **Launch Freefall automatically when signing in to Windows** task.

### Fixed
- Enabled system clipboard paste and copy across all desktop control bar targets, including Windows.

## [0.12.9]

### Fixed
- Android Shizuku screen control now automatically reconnects `UiAutomation` and restarts Freefall's helper on pre-dispatch tap or capture failures (without duplicating input), distinguishes stopped Shizuku from helper crashes/timeouts, shows HUD stop notices over target apps, and offers one-tap **Restart helper** / **Open Shizuku** recovery actions.
- Hardened Windows native bar dragging, transparent corner rendering, output pipe handling, headless browser startup retries, and failure-only ICE diagnostics.

### Added
- Opt-in headless Chromium peer support for the desktop native bar.

## [0.12.8]

### Changed
- Removed Android voice barge-in and its VoIP echo-cancellation fallback. Android listening sessions now always use voice-recognition capture and pause the microphone while spoken replies play.

## [0.12.7]

### Fixed
- Android listening sessions use voice-recognition capture without hardware echo cancellation by default so other audio playback stays clean while Freefall is active. Speakerphone barge-in (`Always`) keeps echo cancellation when enabled.
- Spoken Android replies request transient ducking audio focus while speaking and release it afterward, and assistant chimes render at 48 kHz.

## [0.12.6]

### Fixed
- Hold the Bluetooth headset button and choose Freefall → Always. Android saves this separately from the Power gesture.
- Optional Nearby devices access on Android 17 and later helps Freefall select the headset mic.
- Virtual sessions start on a searchable Apps grid even when a locked Pixel only shows wallpaper. Home returns to Apps.
- Assistant controls stay clear of the taskbar on unfolded phones.

## [0.12.5]

### Fixed
- Windows DXGI capture supports HDR desktops. Sharing all monitors reuses buffers and includes the cursor.
- Windows keeps modifiers held across multi-step drags and reports ambiguous monitor names and failed overlay previews.
- Windows label speech uses SAPI directly on the selected speaker. Wake listening supports more microphone formats.

### Added
- On Windows, `computer.inspect` reports the foreground window class and executable name when available.

## [0.12.4]

### Added
- The Android voice assistant plays a rising chime when it starts listening and a falling chime when the session ends.

## [0.12.3]

### Changed
- Android locked use and automatic notification summaries are separate opt-ins in Settings → Voice assistant. Anyone who invokes Freefall while locked can use your apps and hear replies.
- Interrupt opens a fresh conversation on the same display, drops queued commands and preserves mute.

### Fixed
- Android voice startup has a 20-second deadline and checks microphone access. Freefall no longer powers off physical panels.
- Freefall waits for a usable WebRTC address when Android reports that network discovery finished too early.
- The assistant handles the keyguard launch callback, reports setup problems and keeps its controls accessible on narrow screens.
- Stale display requests, callbacks and cached frames can no longer take over a new session or satisfy a post-input frame check.
- Headphone interruptions use the selected audio route. Speech failures and missing playback callbacks release the microphone gate.
- Notification actions that require authentication are blocked while the phone is locked.

## [0.12.2]

### Added
- Enabled `--list-displays` on Windows to list active monitors for `--monitors`.

### Changed
- Single-monitor Windows native WebRTC capture now emits raw RGB frames directly without an unnecessary JPEG encode/decode round-trip, and reconciles monitor geometry on display changes so capture and pointer alignment stay in sync.

### Fixed
- Windows `computer.press`, `computer.hotkey`, and `computer.hold` now map US ASCII characters to explicit Windows virtual keys (with Shift for shifted symbols), fixing shifted chords like `Ctrl++`, shortcuts on non-Latin keyboard layouts, unmodified Space/ASCII key presses, and OEM punctuation key holds.
- Windows `computer.scroll` now moves to positional `(x, y)` coordinates without treating positional `y` as vertical scroll delta, `computer.drag` applies held modifiers, `computer.hold` honors button coordinates, and failed cleanup releases clear stale held mouse buttons with clearer UIPI error hints.
- Windows local readback (`--speak-labels`) now sets UTF-8 stdin encoding and uses `SAPI.SpVoice` COM so non-ASCII labels and PowerShell 7 (`pwsh`) both work.
- Windows WASAPI speaker playback and wake chimes now support all `cpal` sample formats (`F32`, `F64`, `I16`, `U16`, `I24`, `I32`, `I64`, `U8`).

## [0.12.1]

### Fixed
- Windows `computer.hold` and `computer.release` now accept the `character` field, track held keys so repeated holds and single-key releases work, keep `button` holds separate from arrow keys, and release held keys on errors and session reset.

## [0.12.0]

### Added
- Dedicated Android **Voice assistant** settings sub-page organizing Digital assistant setup, Notification access, Unrestricted battery (Doze) status, hands-free virtual display mode, normal-session TTS, and interruption controls.
- Soft **Interrupt** action (without closing the session) available via re-triggering Android's assistant gesture, the lock-screen assistant card, the in-app active bar, and the ongoing notification—immediately stopping TTS and aborting remaining queued inputs in the current batch.
- Configurable **Voice barge-in** (`Off` / `Headphones` [default] / `Always (beta)`) so talking over Freefall on Bluetooth, wired, or USB headphones cuts off TTS immediately while keeping the phone speaker echo-gated by default.

### Fixed
- Hardened Android session startup, teardown, and sleep reliability: added timeouts to foreground service promotion and session shutdown so cancelled or stalled sessions cannot stay stuck active, switched Skydive signaling to non-blocking OkHttp `enqueue`, failed fast on WebRTC `ICE FAILED`, recovered from dead Shizuku binders, and powered off all physical panels on foldable devices when running headless.

## [0.11.1]

### Fixed
- Kept the Android Digital Assistant overlay card visible when waking DisplayGroup 0 out of Doze for the offscreen virtual display, ignoring the transient `ACTION_CLOSE_SYSTEM_DIALOGS` broadcast from `DreamController` during startup while preserving normal Home/system-dialog dismissal.
- Hardened X11 diagram label box detection, erasure, and reply gating when floating replies are enabled.

## [0.11.0]

### Added
- Dedicated Android **Voice assistant mode** (triggered automatically as Android's Digital Assistant—locked or unlocked—or via the **Voice assistant** button in Freefall) that always runs on the offscreen virtual display with live microphone and TTS reply readback without changing your normal Screen Share settings.
- Virtual-display notification access via Android `NotificationListenerService` (**Settings → Voice & Assistant → Notification access**): passes active notification summaries into virtual-display sessions and launches a live `Notifications` panel onto the virtual display via `@ff notifications` or the preview **Notifs** button (with Open, quick actions, and Dismiss).

## [0.10.0]

### Added
- Live interactive virtual-display preview in the Android app (with tap/swipe pass-through, Back/Home buttons, and fullscreen expand) that automatically pauses preview copies when backgrounded or locked.
- Android Digital Assistant registration (`VoiceInteractionService`, `RecognitionService`, and `ACTION_ASSIST`/`ACTION_VOICE_ASSIST`), including keyguard/lock-screen activation and a **Settings → Voice & Assistant** shortcut.
- On-device text-to-speech readout for Skydive replies (**Off** / **When locked** / **Always**, defaulting to **When locked**) with automatic microphone gating while speaking to prevent echo loops.

## [0.9.1]

### Fixed
- Fixed Android launch crash (`StackOverflowError`) when Shizuku is already running: broke the circular lazy initialization between `shizukuHost` and `controller` in `FreefallApplication` and guarded `ShizukuControlHost` against synchronous sticky binder callbacks during construction.

## [0.9.0]

### Added
- Opt-in Android **Virtual display (experimental)** mode (**Settings → Screen Control**, API 33+ with Shizuku): runs Skydive on a private offscreen virtual display with access to your real apps and data, staying active even while the phone is locked with its physical screen off.

## [0.8.1]

### Fixed
- Fixed Hyprland pointer clicks on hyprlang and Lua configs: detect `hyprctl dispatch` success strictly on `"ok"` (falling back to `movecursor` on hyprlang while preserving Lua `hl.dsp.*` dispatchers and diagnostics) and sync output-scoped `zwlr_virtual_pointer_v1` motion with seat cursor warps across single- and multi-monitor setups.

## [0.8.0]

### Added
- Named desktop accounts on Linux and Windows using native ChatGPT OAuth (**Settings → Account** and `--account NAME`), preserving single-account `auth.json` compatibility.
- Opt-in inactivity auto-disconnect for native `--bar` sessions (`--idle-timeout SECONDS`) using local Earshot speech detection on existing RTC streams, bar input, messages, and Skydive actions.

## [0.7.4]

### Changed
- Sped up CI and Release pipelines: moved patched `webrtc-sctp` outside the workspace root with deterministic timestamps for Cargo cache reuse, unified CI onto shared release dependency caches, switched Android CI/Release to `gradle/actions/setup-gradle`, added path filtering for fast docs/metadata runs, and moved Linux releases into an `ubuntu:22.04` container on `ubuntu-24.04` with PipeWire caching.

## [0.7.3]

### Fixed
- Fixed Android **Allow Shizuku** flow: surfaced Shizuku status and failure messages instead of silently dropping them, replaced stale pending permission requests on retry, failed pending permission on binder death, added a timeout to helper binding, checked `pingBinder()` before hardcoded package detection (supporting Sui and Shizuku forks), added **Open Shizuku** actions, and wrapped screen-control buttons in `FlowRow` so **Allow Shizuku** stays usable on narrow screens.

## [0.7.2]

### Fixed
- Disabled external Maven version-check lint rules (`AndroidGradlePluginVersion`, `GradleDependency`, `NewerVersionAvailable`) in Android `build.gradle.kts` so new upstream library releases no longer break reproducible CI and release builds.

## [0.7.1]

### Fixed
- Regenerated Fastlane Android changelogs with `scripts/fdroid/changelogs.py` so Android CI passes.
- Split F-Droid GitHub Pages build and deploy into separate workflow jobs to avoid artifact propagation races in `actions/deploy-pages`.

## [0.7.0]

### Added
- X11 RandR multi-display selection (`--list-displays`, `--monitors` / `--display` for `primary`, connector name, index, or `all`), expanded-bar display selector, and unified RandR geometry across capture, ink, pointer mapping, and focus checks.
- X11 fail-closed input guards: rejects out-of-frame coordinates, inter-monitor gaps, and input directed at the Freefall bar (`WM_CLASS = freefall-bar`), and ends the session while releasing held inputs if the RandR display layout changes.
- X11 click-through floating reply captions and safety notices on a chosen display, with a draggable logo handle and **Replies** controls for display, placement, text size, and auto-hide.
- Opt-in X11 bar pinning (**Settings → General → Keep on top** on window managers advertising `_NET_WM_STATE_ABOVE`) and cross-platform **Save bar defaults** to persist current monitor selection, Mic, Wake, and Overlay into `config.toml`.

## [0.6.0]

### Added
- Native Umbriel Wayland compositor support: peercred-verified `UMBRIEL_SOCKET` detection, `umbriel outputs --json` monitor discovery with `--monitors` support (`focused`, `all`, or output selector), `freefall-wayland` virtual pointer/keyboard input, `grim` capture, `wlr-layer-shell` click-through ink overlay, `umbriel focused-window --json` inspection, and workspace/`show_desktop` hotkeys.
- Noctalia desktop shell launcher support (`noctalia msg panel-open launcher`) for `spotlight` hotkeys on Wayland, plus `UMBRIEL_SOCKET`, `umbriel`, and `noctalia` diagnostics in `--probe`.

## [0.5.0]

### Added
- Parent-directed planner: typed goals route through a tool-using planner that issues acknowledged directives to Skydive, collects progress reports, and holds the operator during corrections and human decisions.
- Dedicated planner session pane, text input by default in planner sessions, and live review-timing changes from the bar, Chrome, or the terminal.

### Fixed
- Wake-word microphone status and samples are now delivered in order on Linux, so recovery resets no longer race stale samples from a disconnected device.

## [0.4.2]

### Fixed
- Fixed Linux release packaging metadata validation on Ubuntu 22.04 (`desktop-file-validate` and `appstreamcli`).
- Fixed Windows single-instance named-pipe reacquisition race and Unix runtime-dir test gating.
- Pinned Linux CI to `ubuntu-24.04` and removed broken preinstalled Microsoft APT sources.

## [0.4.1]

### Added
- Automatic AUR `freefall-bin` publishing on release with namcap-aligned `PKGBUILD`.

### Fixed
- Fixed Windows clippy/compilation after multi-monitor and raw-RGB merges (`encode_rgba` cfg gate, `prefs.monitors` preview option, and WASAPI capture stream lints).
- Fixed Linux formatting and unit tests for bar width, wake-word device fallback cancellation, and `codex app-server` `ETXTBSY` spawn retries.

## [0.4.0]

### Added
- Native cross-platform OAuth sign-in and in-bar Account status/sign-in flow.
- Cross-platform single-instance guard, desktop system tray integration, and remembered floating bar window position.
- Audio device pickers for microphone and speaker, plus cross-platform audio hot-plug and stream recovery.
- Interactive `computer.confirm` approval prompts in `--bar`, `--interactive`, and `--ui`.
- Floating bar upgrades: transient session-scoped context drawer, live overlay visibility toggle, real-time mic level meter, and in-bar Diagnostics (Doctor) tab with copyable session log.
- Windows upgrades: WASAPI loopback for `--system-audio` with `MicPriority` VAD, multi-monitor selection (`--monitors all` and virtual-desktop input), DXGI/GDI cursor-composited capture, persistent layered overlay, and static CRT / Inno Setup installer / Scoop & WinGet manifests.
- Native RTC raw RGB frame transport fast-path with static-frame caching.
- Android `@ff` pinch-to-zoom gestures via Shizuku.

## [0.3.1]

### Added
- Standalone on-device Android app (`android/`, `io.github.colonelpanic8.freefall`) with native Android WebRTC H.264/Opus streaming, ChatGPT device-code login, Shizuku `UserService` and Portal screen control, and a two-window Skydive overlay (click-through ink, callout cards, tap/swipe feedback, and draggable floating HUD pill with long-press Controls page).
- Self-hosted F-Droid repository publishing (`https://colonelpanic8.github.io/freefall/fdroid/repo`) and signed `freefall.apk` GitHub release artifacts.

## [0.3.0]

### Added
- XDG `config.toml` support, auto-saving desktop bar Settings menu, Niri support, X11 click-through ink overlay, and opt-in Linux system audio capture.
