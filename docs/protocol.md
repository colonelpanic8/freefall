# Skydive protocol notes

These notes describe what freefall has exercised against the undocumented service. The initial reference was the macOS Skydive client build `26.1213.1002518`. Treat payloads and capabilities as version-dependent.

## Signaling

The Rust controller reads the signed-in Codex account, posts JSON to `https://chatgpt.com/realtime/sd` with bearer authentication and the ChatGPT account ID when available, and passes the answer SDP to the peer. It does not follow redirects. `--probe` checks account access separately without signaling a session.

Desktop and Android clients identify themselves as `Freefall/<version> (<os>) SkydiveEvents/1` and send no `oai-client-version`. In December 2026 the offer endpoint began returning 403 for `oai-client-version` values below a moving minimum (`26.1215.40050` was refused, `26.1215.40051` accepted), while omitting the header succeeded. The user agent did not affect the result.

The desktop bar checks `GET /backend-api/wham/usage?source=skydive` with the same credential resolver and headers as the offer. It prefers `skydive_rate_limit` and falls back to the shared `rate_limit`. The separate `--probe` checks general `wham/usage` and `tbo/primary` (`selection.available`). None of these checks submits an offer. An exhausted Plus trial has been observed with `allowed=true`, `limit_reached=false` and `used_percent=99` alongside a `rate_limit_upsell` whose `banner_type` is `plus_rate_limit_reached`. The bar reports the limit only when the banner's `reset_at` matches a trial window in the selected allowance. A usage percentage or an availability flag cannot guarantee session access, and a 403 alone does not identify a plan restriction.

Desktop clients show selected JSON error fields from a rejected offer, bounded and stripped of the current access token and account ID. A challenge marked by `cf-mitigated: challenge` is identified separately. Freefall discards unstructured bodies.

Both transports share the same Rust command loop. The native worker reads length-prefixed JSON and JPEG on stdin and emits JSON lines on stdout. The optional Chrome page uses a loopback WebSocket for frames and events. Its connection ID allows one same-origin offer while the socket is active. A disconnect cancels pending signaling, releases held input and clears the overlay.

An abbreviated offer for a voice-only question looks like this.

```json
{
  "session": {
    "type": "skydive",
    "computer": {
      "platform": "macos",
      "command_extensions": ["hangup"],
      "drawing": {"supported": ["ink", "annotations.clear"]},
      "reasoning_effort": "low",
      "timing": {
        "sleep_mode": "relative",
        "client_monotonic": true,
        "client_action_freshness": true
      }
    },
    "context": "You are controlling a Linux desktop. Answer questions with visible text1 ink."
  },
  "transport": {"type": "webrtc", "dcid": 0, "sdp": "<gathered offer>"}
}
```

Once the signaling endpoint accepts an offer, the service validates the session after the data channel opens. An unknown key or unsupported value ends the session with an `error` event (`code: "invalid_session"`, `message: "Unsupported field in session.computer."` or similar, with the path in `param`). `session.created` echoes the normalized `session.computer`, including `reasoning_effort`. In December 2026 the service accepted `none`, `xlow`, `low`, `medium`, `high` and `xhigh` and rejected `minimal`, as well as `computer.speed`, `computer.model_speed`, `session.speed` and `session.service_tier`. `session.model` is a recognized key, but `"skydive"` returned "The requested model is unavailable." The macOS client reads per-engine speed options from a remote engine list, which was empty for the tested account, so Freefall does not send `session.model`.

Skydive can also reject startup with `rate_limit_exceeded` after ICE connects. Like the Android client, the desktop client treats an `error` before `session.created` as a rejection and reports it immediately. Once the session is established, an `error` alone does not close it.

`computer.platform` accepts only `macos` and `windows`. In December 2026 `linux`, `ios` and `android` each ended the session with `invalid_value` ("Supported values are macos, windows."). The platform selects the key names and built-in app control instructions that Skydive receives:

| Platform | Modifiers | Named hotkeys |
| --- | --- | --- |
| `macos` | `cmd`, `ctrl`, `option`, `shift`, `fn` | `spotlight` |
| `windows` | `alt`, `ctrl`, `shift`, `win` | none |

Both include the arrow, navigation and editing keys. `computer.keyboard` with `keys` and `symbolic_hotkeys` can only add to these. The service accepted function keys on both platforms, and `show_desktop`, `space_left` and `space_right` on `macos`. It silently dropped `volume_up`, `alt` and `super` on `macos` and every named hotkey on `windows`. Sending shorter lists did not remove any defaults.

Freefall sends `windows` with F1 to F12 for Windows and `macos` for every other device. For those devices, the context says that the built-in instructions describe macOS and gives the device's own controls (`src/platform.rs`, or `SkydivePrompts.kt` in the Android app).

The context describes the actual display dimensions, desktop shortcuts, and available ink tools. A question spoken through the microphone needs no `session.input`. An initial text prompt adds a user message with an `input_text` content item. The successful response contains `transport.sdp`. Wait for `session.created` before submitting further instructions.

`--context` extends `session.context` independently of the initial user message. On Hyprland, the client automatically adds described Super shortcuts from the running Hyprland instance to that same field (disable with `--no-hyprland-bindings` or `"hyprland_bindings": false` in `session.json`). In a live test, a request to toggle a scratchpad elicited `hold cmd`, `hold option`, `press t`, `release` for the advertised Super+Alt+T binding.

The 16 KiB budget applies only to the shortcut list and is set by Freefall. In one live session, Skydive used randomly assigned shortcuts from the beginning, middle and end of 16,454 bytes of additional context. The service's maximum context size and the priority of these instructions are unknown.

## Media and command channel

| Stream | Client behavior |
| --- | --- |
| Video | Send-only H.264 at 90 kHz, packetization mode 1. The native worker encodes with OpenH264. Chrome uses a canvas stream. |
| Audio | Send/receive Opus negotiated as `opus/48000/2`. The Rust source sends 20 ms frames from mono PCM, an input WAV or silence. With both desktop inputs enabled (Linux or Windows) it also offers a send-only `system-audio` track. |
| Commands | A pre-negotiated ordered SCTP channel with ID 0 and an empty label, matching `transport.dcid`. Messages use UTF-8 JSON except for binary history pages when task memory is enabled. |

In a live test the server answered `sendrecv` for the primary audio section and `inactive` for the second. In that case Freefall sends system audio on the accepted track and, during speech, mixes the microphone over it with system audio at half level. It buffers 100 ms of microphone audio to preserve speech onset and keeps the microphone in the mix for 400 ms after the last positive detection. Detection runs locally on the microphone only.

A remote audio track and `sendrecv` SDP do not establish that speech was sent. The live voice tests received ink responses with zero incoming audio packets. A local loopback test independently verifies decoding and playback. `--speak-labels` is optional local synthesis.

The service can send `session.created` immediately after its side of the SCTP association is up, in the same burst as the end of the handshake. webrtc-rs 0.17 could deliver that message before the worker had opened its pre-negotiated channel, which required a private SCTP patch. webrtc-rs 0.21 opens negotiated channels when the association comes up and holds data received with the handshake until then. A regression test in `src/bin/freefall-rtc/main.rs` exchanges datagrams in memory between two sans-IO peers. In both SCTP roles, the simulated service sends `session.created` when its channel opens and the worker's channel must receive it.

Answers can list passive ICE-TCP candidates (RFC 6544) alongside UDP. The native worker binds UDP sockets and TCP listeners on every interface and dials passive TCP candidates from the non-trickle answer. It can therefore connect when only the service's TCP candidates are reachable, as Chromium does. A loopback test strips the worker's own candidates from the offer and answers with TCP candidates only.

## Task history on reconnect

With `task_memory = true` in `config.toml` or `--task-memory` (overridable with `--no-task-memory`), the Rust controller adds `history` and `state_snapshot` to the offer. The snapshot contains the committed revision, task and file records and the next task ID. Skydive requests the items separately. Freefall never turns a saved item into a local command.

In a Windows sandbox test with the native peer, the first process asked Skydive to remember a made-up label. A second process supplied the snapshot, answered a history request and got the label back without repeating it in the question. Two earlier attempts with the old history ID and `resume: true` got no reply. The successful run changed both the ID and the resume flag. It did not isolate which field mattered or whether the snapshot alone would have been enough.

Once all tasks finish, Freefall uses a new history ID and keeps the last revision. It tries the previous ID with `resume: true` only for active or queued work. That path and voice recall have no live verification yet. On reconnect, a new initial prompt goes out once via `input.text.append` after the first history page or 1.5 seconds after `session.created`, whichever comes first. A fresh archive uses the usual offer input.

- **Updates.** The controller checks `base_revision`, applies the task, file and item changes to a copy, then atomically replaces the archive before sending `memory.updated`. For the last 128 updates it can acknowledge an identical retry without applying it twice. Reusing an ID with different contents ends the session. A chunked update must arrive in order.
- **Pages.** A `memory.history.request` selects up to 200 items, newest first with ties ordered by ID. Page 0 pins the view for subsequent pages (and refreshes it if a new page 0 requests the current revision). On an empty archive, Freefall waits up to three seconds for the first update before answering. For `gzip-binary-v1`, each binary frame starts with the origin revision and page index (two big-endian u64s), then the chunk index and count (two big-endian u32s), then up to 32 KiB of the compressed JSON array. The JSON fallback uses base64 chunks.
- **Limits.** The archive holds up to 10,000 items and 32 MiB. Updates and snapshots are capped at 7 MiB and the session JSON at 8 MiB. The client cannot serve arbitrary past revisions. It answers attachment requests with `memory.attachment.unavailable` and never opens a file named by a remote ID.

The framing and write ordering follow [Ripcord's protocol notes](https://github.com/INotSleep/ripcord/blob/043cb701d5f51f2783c6d9d141ed0ddc6dbfe532/docs/PROTOCOL.md#5-client-side-memory) ([license](ripcord-LICENSE.txt)). See also [Skydive Android's update handling](https://github.com/Whom001x/Skydive-Android/blob/b185fe747b208b71162f83394586e7ce83457cb3/app/src/main/java/app/skydive/companion/SessionMemory.kt) ([license](skydive-android-LICENSE.txt)) and [the Python client's session fields](https://github.com/kevinjosethomas/skydive/blob/acd4b1be48eaf07b4cf936ea621e6864f4946ad3/docs/API.md#desktop-session-fields).

## Input and visual replies

Every outbound event carries a unique `event_id` and a `type`. A mid-session typed request uses `input.text.append` with `text`, `source: "typed"` and a `submission_id`. The `input.accepted` event references the original event ID in `client_event_id`. It acknowledges submission only.

When the client advertises drawing, `session.created` has returned `style_profile: "ink"`. The controller names the available tools in the session context. A response can arrive in several separate commands.

```json
[
  {"type":"computer.ink","tool":"text1","points":["450,190"],"color":"blue","size":32,"text":"Saturn"},
  {"type":"computer.ink","tool":"pen","points":["684,475","991,475","991,602","684,602","684,475"],"color":"cyan","size":6},
  {"type":"computer.ink","tool":"eraser","points":["680,450","806,450"],"size":50}
]
```

`computer.text` types into the focused app. `computer.ink` with `tool: "text1"` draws a reply at an image-pixel position. Consecutive lines can share a rounded card. Pen strokes can cover any part of a reply, and erasing a stroke through a card also clears the part of the card underneath. Labels attached to shapes are separate from erasable ink.

The X11 bar shows ordinary `text1` replies in a floating window. For a diagram, draw each box with one closed rectangular pen stroke, then send a short `text1` with a point inside it. Freefall centers up to two lines in the box on that display. The label stays in the drawing when a later reply arrives. For an explicit callout, prefix the text with `@label ` and supply a point. Text with a missing or off-screen point falls back to the floating window.

The renderer uses cosmic-text and tiny-skia. On X11 the renderer aligns a click-through window with the same monitor used for capture. The X11 input region is empty and the bounding mask follows the drawn pixels. The Wayland window is also click-through, except for the close button on an error status. Reply cards render immediately by default; enabling `typewriter = true` in `config.toml` or `--typewriter` (overridable with `--no-typewriter`) animates `text1` replies progressively in logical text order on Wayland `wlr-layer-shell` overlays, while X11, GNOME Shell extension, Windows, sandbox, shapes, status banners, and capture-only `@ff` outputs remain immediate. The sandbox composites the same ink onto the next frame. Eraser strokes clear pixels in that layer only.

On desktop overlays, `/overlay off` hides local ink without erasing it (skipping redraws until `/overlay on` restores accumulated drawings). `annotations.clear`, the terminal's `/clear` and the browser's **Clear Overlay** remove all ink. Disconnect also clears the status, restores overlay visibility, and releases held input.

On the native Rust transport, stdout emits `[SKYDIVE TEXT]` for replies, `[SKYDIVE CLEAR]` when replies are erased or cleared or when a session resets, and a single `[DISCONNECTED]` line when the data channel or remote session closes.

## Parent-directed sessions

With `--planner`, Freefall omits `session.input` and describes the operator role in Skydive's `session.context`. The initial goal, subsequent typed messages and transient session notes go to the parent. General `--context` applies to both models. Freefall places the saved `[planner].instructions` (also accepted as `meta_prompt`) in the parent instructions on every turn. It never copies the meta prompt into the Skydive offer. The parent can convey relevant constraints in its own messages.

After `session.created` and a typed goal, the controller samples a JPEG only after the transport accepts the frame. Each turn includes the goal, recent typed updates, current directive, queue and message with receipt flags, working memory, recent observations and a fresh image. Reviews run one at a time. The two backends share decision validation and dispatch.

- **Limited** sends a request to the unofficial `https://chatgpt.com/backend-api/codex/responses` endpoint with the signaling client's credentials and `store: false`. It sends `reasoning.effort` from `[planner].reasoning_effort` and, when set, `service_tier` (`fast` becomes `priority`, as in the Codex CLI). The endpoint rejected `flex`. Freefall carries the previous function call and matching `function_call_output` into the next request, including encrypted reasoning when supplied. Only a complete stream with one validated function call can change the task. The deadline is 25 seconds.
- **Full** starts `codex app-server --listen stdio://` under the local user's configuration and login. An ephemeral thread retains history across reviews. Freefall requests live search, `danger-full-access` and approval policy `never`. Each turn has a 90-second deadline and a structured output schema listing the currently available decisions. Only the final answer for a matching, completed turn can steer Skydive. A correction, pause or end of the task discards the agent. Commands and tool calls can have effects outside Freefall before the answer arrives. Freefall's input gate cannot revoke those effects.

`--planner-prepare` runs a separate local Codex turn with live search, a read-only sandbox by default and a 180-second deadline. It takes the goal, context, session notes and planner instructions, prints a brief and exits before opening the capture backend. No preparation thread or history is attached automatically.

`--planner-brief` overrides `[planner].brief` for the run. Freefall sends this reference text in the parent’s `planner_brief` input on each stateless review or the first turn of each local thread. It stays out of Skydive’s session offer. The parent translates relevant details into orders. This separation controls the initial inputs. It cannot prevent a model from repeating text in a message.

| Parent tool | Effect |
| --- | --- |
| `set_directive` | In step mode (default), send `[Planner] Directive: …` to replace the current objective. |
| `set_plan` | In continuous mode, establish the scenario, operator role and constraints with an initial queue of short-term orders in one `[Planner] Directive: … Queue: …` event. Replacing the plan interrupts current work. |
| `update_queue` | After receipt of a continuous directive, resend its unchanged standing orders with the replacement queue. |
| `message_skydive` | Send `[Planner] Message: …` to answer a question or request a report under the current directive. |
| `wait_for_update` | Leave the active directive in place without sending a message. |
| `ask_user` | Hold the operator and show the question locally. The next typed answer continues the same goal. |
| `finish_task` | Hold the operator, show the outcome and retire the goal. The session stays connected. |

The planner decisions cannot send desktop input or approve confirmations. Skydive receives ordinary `input.text.append` events with fresh IDs. The client opens the input gate only after `input.accepted.client_event_id` matches the active directive. The acknowledgment indicates receipt only. A batch keeps the directive ID it arrived under. Replacing a directive invalidates queued actions and commands that began streaming under the old directive, even if they become ready later. Release, stop, hangup, wait and confirmation cancellation remain available. This checks which directive is active. Skydive still interprets its contents and chooses the individual actions.

With `--planner-mode continuous`, the queue contains one to six orders of at most 240 characters each. The parent owns strategy and recovery decisions. Skydive receives the whole queue up front and advances using the screen without a round trip per item. It can work on other queued items while waiting, report a blocker, or request new orders when the queue is exhausted. The parent sees `input_idle_seconds` since the last successful interaction or initial receipt. Movement, waits and reports leave that clock running.

Skydive's turn ends when it runs out of work or meets an unfinished prerequisite, and only a message starts another. Two seconds without activity therefore bring the next parent review forward, no sooner than five seconds after the last one started. Clicks, keys, movement and reports count as activity. Sleeps and waits do not. `review_on_report = false` turns this off along with early reviews on reports. Reports carry the `queue_number` they were received under and their `age_seconds`, so the parent can tell a stale report from an answer to its latest orders.

Queue updates use the same self-contained directive format so Skydive can resume after a long wait. An update has its own receipt and leaves the original directive ID and held inputs intact. It cannot open the gate. A question or blocker reported during a review prevents that review from replacing the queue and triggers another one immediately. Progress and threats do not discard finished orders. Reports never trigger execution of a queued action. A hold discards the queue along with the directive.

Skydive can address the parent with `[To Planner]` in a status label or `text1` ink reply. In planner mode, Freefall routes `text1` ink replies (other than `@label ` callouts) directly to the parent without drawing them on the desktop overlay, including when `--no-overlay` is set. Freefall separates `[To Planner]` reports from ordinary labels and replies, associates them with the current directive and keeps the latest 16 of each history. It summarizes action types and outcomes without forwarding raw `computer.text` payloads, keys or coordinates. Reports are observations. They cannot change the goal, grant permissions or resolve a human confirmation.

The local Planner pane shows a preview of the goal and latest typed update, the current directive, latest queue and follow-up with receipt flags, and the four newest reports with their directive numbers. A receipt or new report refreshes the pane without triggering a separate model call. The view omits the meta prompt, working memory, tool history and transport IDs. Retiring the goal clears the exchange and leaves the outcome visible.

With `--trace`, records with `dir == "planner"` capture validated decisions, including silent `wait_for_update` turns. Each `planner.review` includes the mode, tool access, decision, arguments (including the factual task brief in `memory`), review time in milliseconds, the directive number reviewed and the outgoing event ID when a message was sent. `applied` is false for suppressed duplicates and stale decisions. The record excludes the image, model response stream and encrypted reasoning. Local Codex emits `planner.tool` for recognized completed tools, including web queries or tool names when available. These records omit shell commands, tool arguments and output. `planner.prepared` contains the complete brief. To follow decisions locally, use `tail -F trace.jsonl | jq --unbuffered -c 'select(.dir == "planner") | .event'`.

Freefall measures the interval from the start of the last review. Changing `interval_seconds` (5–3600) or `review_on_report` reschedules the next review without interrupting a running call or revoking the directive. A shorter interval that has already elapsed makes the next shared frame eligible. When `review_on_report` is enabled, unread reports can advance that deadline to five seconds after the last review started. Reports arriving during a turn stay unread for the next turn, and a late report prevents stale completion. The local commands `/planner interval <seconds>` and `/planner reports on|off` only affect the current connection.

A correction or note edit cancels the pending review, revokes any directive and requests an immediate review. Pausing, waiting for the user or encountering a planner error also revokes the directive. Freefall sends `[Planner] Hold` when retiring active work and releases held inputs locally. A safety block or failed confirmation ends the goal locally. A stale frame, changed display or disconnect invalidates pending output.

## Command delivery

`computer.commands` carries `batch_seq` and `updates`. Only execute updates whose `op` is `ready`. A `begin` or `delta` can arrive in a separate batch. The controller tracks command IDs per connection to avoid repeating actions. Return one result for each completed command, preserving the IDs and order. Timestamps are integer microseconds since the client's monotonic start.

In all modes, consecutive single-command `computer.sleep` batches can overlap during idle polling. Each sleep waits for its bounded duration from arrival or the beginning of the polling sequence, whichever came later. A burst of polls cannot build up a backlog of redundant waits. The client still returns one ordered result per command. Waits in mixed batches, `computer.wait`, and sleeps with held inputs keep their relative timing.

```json
{
  "event_id": "evt_example",
  "type": "computer.command.results",
  "results": [
    {"command_id":"cmd_a","status":"succeeded","timestamp":2060000},
    {"command_id":"cmd_b","status":"failed","code":"execution_failed","timestamp":2060320}
  ],
  "held_modifiers": []
}
```

freefall logs failure details locally. The service rejected unsupported result fields in testing, including `output` and `message` on a failed result. It accepts a custom `code` string, and Skydive repeats its meaning to the user. On Android, Freefall sends these codes for commands it refuses without touching the screen:

- `screen_control_paused`: Freefall itself is open.
- `screen_changed_look_again`: the command was chosen before the latest input, resize or app switch.
- `new_user_message_pending`: a typed message has not been accepted yet.
- `safety_check_pending`: a safety check has not finished.
- `earlier_command_failed`: a previous command in the batch failed.
- `unsupported_action`: Freefall has no equivalent input.

The video size can change during a session. Skydive then reports coordinates in pixels of the latest frame, not the size declared at the start.

`input_video_capture_ntp_ms` comes from the client's own RTP timestamps. Android WebRTC reads the wall clock once per process, at the first `setRemoteDescription`, and then follows a clock that stops during sleep. Compare capture times with that clock, never with the current wall clock.

The command loop waits for a fresh frame before allowing input and exits on repeated capture failure.

- `computer.move` uses absolute or relative image coordinates. `computer.drag` can start a held button followed by moves and a release. Negative vertical scroll moves down in the tested apps.
- On Android, a drag can span several command batches. freefall stores its starting point, tracks moves locally and submits a single ADB swipe on release. A scroll command also becomes a swipe. A stale frame or disconnect discards unfinished gestures.
- `computer.hold`, `computer.press`, `computer.text` and `computer.release` handle keyboard actions. The Linux backend maps the `spotlight` hotkey to a launcher and the `cmd` modifier to Super, and the context reserves Ctrl for app shortcuts.
- On Linux and Windows, `{"type":"computer.hold","character":"w"}` keeps the physical W key down across commands. Release it with `{"type":"computer.release","character":"w"}` or release all held inputs with `{"type":"computer.release"}`. Only modifiers appear in `held_modifiers`.
- `computer.safety.started`, `computer.safety.finished` and `computer.label.updated` supply status information. `computer.hangup` is acknowledged before disconnecting. `computer.stop` means the current request is done. Freefall acknowledges it, releases held inputs and keeps the session open when the user can give another request by microphone, `--bar`, `--interactive` or `--ui`. Planner sessions and `--prompt` runs without `--mic` or one of those interfaces end on either command, even when `config.toml` sets `mic = true`. Later commands in the batch that ended the session fail without running, except drawings, replies and releases.
- `computer.confirm` requests human confirmation before proceeding and `computer.confirm.cancel` clears an in-flight prompt. In interactive frontends (`--bar`, `--interactive`, and Chrome `--ui`), Freefall shows an Allow / Deny prompt (and overlay warning status when available), returning `status: "succeeded"` only when explicitly approved and `status: "failed"` (`code: "execution_failed"`) on denial, cancellation, or timeout while keeping incoming channel events and video frames flowing. Non-interactive and headless runs fail closed immediately.
- `--trace` records the start, negotiated directions, channel events, command results, audio statistics and shutdown. It can contain private text. Keep traces outside the checkout.

## Local actions

With a desktop overlay and [configured actions](../examples/hyprland.json), the client lists the available `@ff` phrases and descriptions in `session.context`. The wire protocol stays the same. For example, Skydive can send `{"type":"computer.text","text":"@ff roll"}`. Freefall looks up the exact name locally and runs the configured argument vector directly. Unknown names and extra arguments fail without typing into the focused app. The usual frame freshness, ready-state and command ID checks apply.

The acknowledgment carries the usual success or failure status. Freefall logs the action name locally and draws non-empty stdout or errors directly into outgoing video frames as screen data without modifying the desktop overlay. A silent action, a non-action command other than wait or sleep, a clear, or a reset removes it. In a live test the model read a freshly generated six-digit ticket from the label and wrote the correct number with `text1`. No additional user message or tool extension was needed.
