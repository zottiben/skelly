# Skelly's Pi bridge

Connects the **existing interactive Pi session** to Skelly's local voice controls, and
gives Pi the tools to read and resolve your [review comments](#review-comments).
It does not create an agent, read provider credentials, call a speech API or capture audio.
Tested against Pi 0.99.2 (`@earendil-works/pi-coding-agent`); the review tools against Pi 1.4.0.

## Try the bridge

This diagnostic checks registration and safe text delivery without a microphone.
For local dictation and turn-based spoken replies, complete the speech setup below.

1. Launch Skelly (installed release or this checkout). In Settings → Voice enable **Pi voice bridge
   (new panes)**, or set:

   ```toml
   [voice]
   enabled = true
   ```

2. Open a **new pane**. Its shell receives a private endpoint; existing shells do
   not acquire new environment variables. Run Pi directly in that pane:

   ```sh
   pi -e /absolute/path/to/skelly/integrations/pi/index.ts
   ```

   No persistent Pi installation is needed for this test. Pi's status area shows
   `Skelly connected` while registered.

3. Type a partial draft in Pi. Copy some additional text, open Skelly's command
   palette, and select **Voice: insert clipboard into Pi draft**. The text should
   be inserted into Pi's editor, **not submitted**, and the draft preserved.
   Ordinary terminal paste is unchanged.

4. Try the same command in another pane without Pi: it reports no connection
   rather than sending bytes to the shell. While Pi is asking for a modal
   approval, insertion is rejected, never treated as “yes”.

5. Disable Voice: endpoints are revoked in every workspace. Re-enabling applies
   to new panes. Closing/restarting a pane also revokes its old endpoint.

### Installed releases (no checkout required)

The matching extension ships with Skelly. Replace the checkout path above with:

```sh
# macOS (adjust if installed in ~/Applications):
pi -e /Applications/Skelly.app/Contents/Resources/pi/index.ts

# Linux, installed by install.sh / skelly update:
pi -e "$HOME/.local/share/skelly/pi/index.ts"
```

A manually extracted Linux archive contains `share/skelly/pi`; keep that folder
alongside your install and use its absolute path. No engine or model is bundled.
If Pi reports an incompatible API, use the tested Pi version above; this is not
a promise that every historical/future Pi extension API works.

For ongoing use, Pi supports installing the local package explicitly (substitute
the release's directory, not `index.ts`, when using a binary install):

```sh
pi install /absolute/path/to/skelly/integrations/pi
```

The bridge is inert outside Skelly or in non-interactive Pi modes. Nothing is
installed into your Pi configuration automatically.

## Review comments

Comment on lines of the agent's changes in Skelly, then ask Pi to read your comments.
The extension registers two tools:

- `skelly_review_comments` returns the open comments (or every comment, with `all`) as
  numbered instructions. Each one gives the place first, then the quoted line, the comment,
  and any replies.
- `skelly_review_resolve` resolves one by its number, with a note saying what changed.
  The note shows under your comment.

Both run `skelly review` in Pi's working directory, using the pane's own Skelly
(`SKELLY_BIN`, set in every new pane) or else `skelly` on PATH. The comments belong to
the repository, not to the pane, so unlike the voice bridge these tools work in every Pi
mode and outside Skelly. The same commands work from any shell:

```sh
skelly review                                   # the open comments
skelly review add src/lib.rs:42 rename this     # comment on a line (--old: a removed line)
skelly review reply 3 "it is used by the parser"
skelly review resolve 3 --note "renamed it to total"
skelly review --all --json                      # every comment, with where each one is now
```

The comments are kept in `$XDG_STATE_HOME/skelly/reviews/` (else
`~/.local/state/skelly/reviews/`), one file per repository, and never in the repository.

## Contract

- Skelly owns one Unix socket per shell incarnation, in a random `0700`
  directory, with socket mode `0600`. `SKELLY_VOICE_SOCKET` identifies it;
  `SKELLY_VOICE_TOKEN` is a random 256-bit capability. **Never log the token.**
- Pi connects on `session_start`, authenticates, and reports its session ID and
  PID. The app verifies that the connected Pi is the pane's foreground process
  before delivering input. MVP scope is **direct local Pi**: no inferred SSH,
  tmux, process-wrapper or nested-agent routing.
- The wire protocol is UTF-8 JSON, one record terminated by LF. Unicode line
  separators inside strings do not split records. Max frame: 65,536 bytes;
  max input/answer: 8,192 bytes. Control sequences in input are rejected.
- Skelly captures a target before asynchronous work. Connection/session changes
  invalidate it, even when the same Pi session reconnects. Only one request may
  be unacknowledged; acknowledgments time out after five seconds.
- Delivery is never replayed. On a lost acknowledgment the outcome is unknown:
  inspect Pi rather than automatically submitting again.
- `insert` uses Pi's editor paste API. `prompt` uses literal
  `sendUserMessage` with explicit `idle`, `steer` or `follow_up` delivery.
  Neither interprets dictated slash commands. Acknowledgment means dispatched,
  not that the model accepted or completed the task.
- `abort` requests agent cancellation separately from audio playback. It cannot
  undo completed actions. Modal UI input is never approved over this bridge.
- Pi publishes busy/modal state and successful assistant-visible text at
  `agent_settled`, not `agent_end`. Thinking, tool calls/results, failed and
  aborted assistant messages are excluded. Long answers are bounded.
- Session replacement, tree navigation, reload and shutdown revoke the old
  connection. Sockets/timers start only with a session and are cleaned up
  idempotently. The bridge stores no audio or extra transcript on disk. Submitted
  text and assistant replies follow Pi\'s ordinary session-history persistence.

Permissions/capabilities prevent accidental cross-pane access and access by other
OS users. They are **not a sandbox against hostile processes with your UID**.
Explicitly loading the extension grants it Pi's normal process permissions.

## Verification

With Rust and Node.js 22.19+ (Node 24 in CI):

```sh
cargo test -p skelly-voice
npm --prefix integrations/pi test
```

The Rust tests include a real socket conversation with this exact extension in a
deterministic Pi API test host. No provider/model is started and no microphone
permission is requested. This proves protocol interoperability, not a manual GUI
or audio-device test.

## Pane buttons

Once **Settings → Voice → Pi voice bridge** is enabled, each live pane has a voice
footer—even with the normal status line hidden. No shortcuts to memorise:

- **Dictate** → **Stop & insert** adds speech to Pi's editable draft, without sending.
- **Voice** → **Stop & send** sends a spoken turn to Pi and arms local spoken replies.
- **Cancel** discards capture/transcription; **Stop audio** interrupts playback;
  **End voice** ends local voice mode. None of these aborts Pi's work.
- **···** offers replies-only mode, [hands-free listening](#hands-free-listening),
  mute/unmute, copy last transcript and Voice settings.
  Narrow splits show a **Voice…** button opening the same actions.
- While listening hands-free, the footer starts with **Stop listening** and **Mute replies**.

Hover a button for its explanation and configured shortcut. Buttons operate on their
own pane, focusing it first. Capture is unavailable without a connected foreground Pi
or while Pi needs a modal interaction; the footer explains why. Enabling Voice still
requires a **new pane** and the companion extension below—no shell input fallback.

## Local speech path

1. Explicitly install [whisper.cpp](https://github.com/ggml-org/whisper.cpp)
   **1.8.2 or newer**, and separately obtain a compatible ggml model using its
   [model setup instructions](https://github.com/ggml-org/whisper.cpp/tree/master/models).
   Skelly does not install either. Start with **base.en** for English; **tiny.en**
   is smaller/faster but less accurate. Other languages need a multilingual model.
2. In Settings → Voice, enter your executable and model paths. Enter edits/saves
   a text row; Esc discards it. Ctrl/Cmd+A selects all; Ctrl/Cmd+V pastes.
   An absolute executable path is recommended: Finder's PATH often differs from
   your terminal shell's PATH. Equivalent configuration:

   ```toml
   [voice]
   enabled = true
   whisper_program = "/absolute/path/to/whisper-cli"
   model_path = "~/Models/whisper/ggml-base.en.bin"
   language = "en"                     # language code or "auto"
   dictation_shortcut = "ctrl+shift+d"  # empty disables shortcut; buttons/palette still work
   max_recording_seconds = 60          # 5–120
   ```

   Changes made in Settings apply to the next utterance and are saved to
   config.toml. Restart Skelly after editing the file externally.
3. In a **new pane**, run Pi with the companion extension as above. Click **Dictate**
   in that pane, press **Ctrl+Shift+D**, or choose **Voice: start/stop dictation**.
   Missing setup fails before microphone access. On macOS, grant permission to
   Skelly (or the launching terminal for a development binary); permission prompts
   can cancel the first attempt when focus changes, so start again after granting it.
4. Speak, then click **Stop & insert** (or press the shortcut again). The card changes from
   **Recording** to **Transcribing locally**. The OS default input is used, and
   stops before inference. The duration limit also stops capture automatically.
   Finished text is inserted into the **same Pi draft**, without sending it.
5. **Cancel**, **Esc** or **Voice: cancel dictation** discards in-flight work. Switching
   pane/session/foreground process, opening Settings, window blur, disabling Voice
   or exiting also cancels. These controls do not abort Pi or undo text already
   inserted. While cancelling, wait for cleanup before starting another recording.

Audio never goes to a speech service. The capture worker converts native input to
mono PCM; whisper.cpp resamples it locally. Audio and result files use a private
temporary directory and are removed on success, failure or cancellation. A crash
or forced termination can leave private temporary files or an engine process;
deletion is not secure erase. Use normal Quit for cleanup. Silence/very low
signal and oversized output are rejected; inference times out after two minutes.
Audio-device errors suggest checking the OS input/privacy settings.

If insertion is rejected or its acknowledgment is lost, **inspect the Pi draft**.
Do not blindly retry. **Voice: copy last transcript** explicitly copies the last
completed result for manual recovery. It is kept only in memory until another
utterance starts, Voice is disabled, or Skelly exits. Clipboard contents are never
changed automatically. Cancellation discards unfinished transcription.

## Spoken turns and replies

After completing the dictation setup:

1. On macOS, playback uses the built-in `/usr/bin/say` and an installed voice.
   On Linux, explicitly install `espeak-ng` using your distribution's package
   manager. Skelly does not install voices or use a cloud speech fallback.
2. Click **Voice** in the connected Pi pane, press **Ctrl+Alt+Shift+V**, or choose
   **Voice: record/send spoken turn**. This is **not dictation**: **Stop & send**
   (or the shortcut again) stops capture, transcribes and **sends** the turn to Pi. Normal model/tool usage and
   charges apply; existing approval dialogs still require interaction in Pi.
3. The original Pi session remains armed for speech. New settled assistant replies,
   including replies to **typed turns**, are read locally. For replies-only mode,
   use **Voice: start/end conversation**; this opens no microphone.
4. Continue with **Talk / send** or the same record/send shortcut. During playback,
   **Stop audio** stops speech; **wait for cleanup** before recording again. The
   shortcut likewise stops playback first, then records on a second press. This is turn-based:
   there is no simultaneous capture/playback or echo cancellation. To talk without pressing
   anything, see [Hands-free listening](#hands-free-listening).
5. **Esc** cancels capture, otherwise stops playback, otherwise ends the armed
   conversation. The palette also has **stop playback**, **mute/unmute spoken
   replies**, and **start/end conversation**. These never abort Pi.
   **Voice: abort Pi in this pane** is the separate, explicit agent-cancellation
   command; it cannot undo actions already completed.

Settings → **Speech** owns these additional keys under the same `[voice]` section:

```toml
turn_shortcut = "ctrl+alt+shift+v" # empty disables; cannot duplicate dictation/copy/paste
spoken_replies = true         # only within explicitly armed conversation
busy_delivery = "idle"        # idle (refuse), steer, follow_up
speech_voice = ""             # installed voice; empty = system default
speech_rate = 180             # words/minute, 80–400
```

Ctrl+Shift+C/V and Cmd/Super+C/V remain clipboard shortcuts on both platforms;
voice settings reject those bindings. The spoken-turn shortcut includes **Alt**
to preserve Linux paste.

Use `say -v '?'` on macOS or `espeak-ng --voices` on Linux to list installed
voices; the names differ between engines. Busy delivery defaults to **Refuse**.
Opt into **Steer** (next supported boundary, not tool cancellation) or **Follow up**
(queue after current work) explicitly in Speech settings. The chosen policy is
captured when the recording starts; it is checked again by Pi on dispatch.

Speech follows the **session**, not a particular voice request. Only the newest
pending settled answer is kept; busy/modal/capture-time and muted answers are
discarded. Old answers never replay on start, unmute or reconnection. Thinking,
tool logs, code, HTML, images, tables, footnotes and URL destinations are not
narrated. Speech is capped at 2000 characters plus an ellipsis and five minutes;
the full reply remains visible in Pi. Temporary speech text is private and
removed on normal completion/failure/cancel (crashes can leave it); it is never
passed as shell syntax or command-line text.

Changing pane/session/foreground process, opening Settings, disabling Voice, or
quitting ends local voice. Losing window focus cancels a recording in progress, but
spoken replies go on in the background. **Already dispatched Pi work continues.** Starting editable dictation also ends the conversation. After an
uncertain dispatch, inspect Pi instead of retrying; the last transcript remains
available through the explicit copy command.

Implementation tracking: ai-planner `local-voice-mvp`.

### Hands-free listening

Talk to Pi without pressing anything, also while Skelly is in the background. Each pause
ends a spoken turn to the Pi in the **viewed pane**: the focused pane of the active tab in
the active workspace.

1. Complete the dictation setup above, and run Pi with the extension in a new pane.
2. Turn listening on with **···** → **Listen hands-free** in that pane's footer, with
   **Voice: start/stop hands-free listening** in the palette, or in Settings → Voice →
   Listening. It stays on, also after a restart, until you turn it off:

   ```toml
   [voice]
   listen = true
   listen_pause_ms = 1500        # the pause that ends speech, 500–5000
   ```

3. Speak, then pause. The footer shows **Listening · hearing you**, then **Listening ·
   transcribing locally**, and Pi receives the turn. Replies are spoken as after
   **Voice**. **Stop listening** turns listening off; Pi continues.

There is no wake word. Anything said near the microphone while the footer says
**Listening** becomes a Pi turn, with Pi's normal tool use and charges. Turn listening
off before a call or a conversation in the room.

Hearing is closed, and the input discarded, while:

- Settings is open, or Dictate or Voice is recording;
- a reply is playing, and for 500 ms after it;
- Pi shows a modal approval;
- Pi is busy and the busy delivery is **Refuse** (with **Steer** or **Follow up**, speech
  is delivered that way);
- the viewed pane has no connected foreground Pi.

The footer says why listening is paused. Speech is bound to the Pi it began for: if the
viewed pane changes before its transcript is ready, the text is sent nowhere, and
**Voice: copy last transcript** recovers it. A reply waits until your speech has been
sent. Esc stops a reply that is playing and otherwise reaches Pi as usual.

One Skelly window listens at a time: the one started, focused or turned on most recently.
Another window's footer shows **Listen here**, and a window that has just lost listening
sends nothing it hears. The microphone stays in use while Skelly
is in the background, so the OS microphone indicator stays on; on macOS, App Nap is held
off while listening. A lost microphone reopens up to three times; after that, the footer
offers **Retry listening**. There is no echo cancellation: other audio on your speakers
can be heard as speech, so headphones work best.

#### Hold to talk

Set a hold-to-talk key when background noise or other people's speech should not reach
Pi. Speech is then heard only while you hold the key, from the press until 300 ms after
you let go, and a pause does not end it. Set it in Settings → Voice → Listening →
**Hold-to-talk key (optional)**, or:

```toml
[voice]
listen = true
listen_hold = "ctrl+alt+v"    # empty (the default) listens without a key
```

The footer shows **Listening · hold ctrl+alt+v to talk to Pi**. Replies wait while you
hold the key, and pressing it stops a reply that is playing; Pi continues.

- The key must include ctrl or cmd and differ from the Dictate and Voice shortcuts.
  macOS 15 and later refuse system-wide keys with only Option or Option+Shift.
- While a Skelly window listens, it takes the key system-wide: it works from any app,
  and no other app or terminal receives it. Skelly gives the key back when listening
  stops or moves to another Skelly window.
- If another app holds the key, the footer shows **Listening paused · ctrl+alt+v is in
  use by another app**, and Skelly takes the key when it is free.
- No app can take a system-wide key on Wayland, so hold the key while a Skelly window is
  focused; the footer says **hold ctrl+alt+v in Skelly**. On X11 and macOS it works from
  any app.
- Each press is at most one utterance, up to `max_recording_seconds`; press again to say
  more. If the release is missed, the utterance still ends at that limit.

### Verification boundary

The automated tests use deterministic audio/CLI fixtures, validate cancellation,
cleanup and settings, and exercise the real companion extension against a Pi API
test host. Speech tests exercise both CLI argument dialects with silent fixtures,
including interruption/reaping, no agent abort on playback stop, and no cached-reply
replay. They do **not** prove recognition quality, microphone permissions or audible
playback on actual devices.
Before treating the slice as complete, exercise actual dictation on macOS and
Linux: existing drafts, denied permission/missing device, stop/cancel, target
changes, disable/quit during inference and playback, repeated identical replies,
muting, busy-agent delivery, and no network access to a speech service.
A real installed model and interactive Skelly/Pi are required for that check.

### Packaged-device release gate

Keep live results in ai-planner, not an assertion that automated fixtures passed.
On **each** OS, using the packaged app rather than only `cargo run`:

- With Voice off, verify no capture starts. Enable it, open a new pane and load
  the bundled extension; preserve an existing Unicode draft with the clipboard
  diagnostic, then with Ctrl+Shift+D. Confirm no submission.
- Grant then deny microphone permission; retry after granting it. Remove/switch
  the default input during capture. Errors must release capture and never send
  partial text. Measure actual recording-stop → draft/submission latency.
- Use Ctrl+Alt+Shift+V for a spoken turn. Verify intelligible recognition,
  audible output on the selected device, identical repeated replies, typed
  replies, Refuse/Steer/Follow up, and Pi's modal approvals.
- Stop/mute/end voice while Pi is working: Pi continues. Explicit Abort is
  separate. Focus away, change/close panes, change Pi sessions, reload/reconnect,
  disable Voice across workspaces, and quit during capture/inference/playback.
  Verify no delayed dispatch, replay, shell input or surviving engine on normal Quit.
- Turn on hands-free listening. Speak to the viewed Pi with Skelly focused and in the
  background. Check that replies are not heard back; that Settings, Dictate/Voice, modals
  and a busy Pi under Refuse pause hearing; that changing panes mid-utterance sends
  nothing; that a second Skelly takes listening and focusing the first takes it back;
  and that removing the input device reopens it or stops listening cleanly.
- Set a hold-to-talk key. Check that speech is heard only while the key is held, from
  Skelly and from another app; that switching Skelly windows moves the key; and that
  other apps receive the key again once listening stops.
- Check overlay/Esc behavior, both themes and that copy/paste still works.

macOS bundles contain the microphone usage string and audio-input entitlement.
Default releases are **ad-hoc signed**, not Developer ID notarized; the release
workflow upgrades to Developer ID/notarization only when its documented signing
secrets are configured. Neither plist/signature checks nor synthesis to an audio
file prove TCC permission or real-device playback. Ad-hoc updates may prompt for
permission again. No signing credentials are installed by Skelly.

Linux requires the ALSA runtime (`libasound.so.2`) even with Voice disabled.
Builds additionally need ALSA headers/pkg-config. Confirm the default ALSA route
reaches the intended input/output under the machine's PipeWire/PulseAudio setup;
the container missing-device test cannot establish desktop audio routing.
