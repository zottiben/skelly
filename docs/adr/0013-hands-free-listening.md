# 0013. Hands-free listening keeps one local microphone open for the viewed Pi

- Status: Accepted
- Date: 2026-12-17
- Deciders: maintainer (always on until turned off, works in the background, speech goes
  only to the viewed pane, speaking becomes the normal way to talk to agents);
  implementation agent (voice activity detection, gating, process ownership)
- Related: ADR-0009 (local voice and the Pi bridge), amended in part; design/README.md
  decision 2026-12-17 (hands-free listening); ai-planner
  `hands-free-voice-listening-in-the-background`

## Context

ADR-0009 made voice push-to-talk: a button or shortcut opens the microphone for one
utterance, and losing window focus cancels it and ends the armed conversation. The
maintainer wants to talk to agents without pressing anything and without keeping Skelly
focused: voice stays on until they turn it off. Several tabs and Skelly windows can run
Pi with the bridge at once, so speech must reach exactly one Pi.

## Decision

**An opt-in `[voice] listen` setting keeps one local microphone open and sends each
utterance as a spoken turn to the Pi in the viewed pane (active workspace, active tab,
focused pane), also while Skelly is in the background.**

- **Turns, not a stream.** A pure-Rust voice activity detector (earshot) runs on 16 kHz
  decimated input and splits it into utterances; whisper.cpp transcribes each one from a
  native-rate WAV. A pause of `listen_pause_ms` (default 1500, 500..=5000) ends an
  utterance, `max_recording_seconds` caps it, and too-short speech and annotation-only
  transcripts (such as `[BLANK_AUDIO]`) are dropped. Each transcript is a literal Pi
  prompt with the configured `busy_delivery`. There is no wake word. Push-to-talk is
  unchanged.
- **Capture never waits.** Transcription runs on its own thread behind a queue of two;
  speech that arrives while the queue is full is dropped and reported, not queued.
- **Hearing is half-duplex and gated.** The input stays open, but samples are discarded
  while Settings is open, during a manual capture, while a reply plays and for 500 ms
  after it, while Pi shows a modal, while Pi is busy under the `idle` policy, and when
  the viewed pane has no connected foreground Pi. A reply waits while the user's own
  speech for that Pi is still being heard or transcribed.
- **Speech is bound to the Pi it began for.** Every new binding gets a new epoch. A
  transcript whose epoch is no longer current is never delivered to another Pi; it is
  kept for **Voice: copy last transcript** instead. Delivery is still never replayed.
- **Blur cancels only push-to-talk.** Listening and an armed conversation's spoken
  replies continue in the background. On macOS an `NSProcessInfo` user-initiated
  activity (idle system sleep still allowed) keeps App Nap from throttling capture.
- **One listening process.** The Skelly process started, focused or turned on most
  recently writes its PID to `listening.pid` in its state directory
  (`$XDG_STATE_HOME/skelly`, else `~/.local/state/skelly`), through a temporary file and
  a rename. A listening process checks it every second; one that lost it closes its
  microphone and offers **Listen here**.
- **Faults.** A lost or changed microphone reopens after 2, 4 and 6 seconds. A fourth
  fault in a row, a setup failure (missing executable or model) or a worker failure stops
  listening with **Retry listening**. A failed transcription is reported, and listening
  continues.

## Consequences

Anything said near the microphone while hearing is open becomes a Pi turn, including
speech not meant for Pi, and Pi's normal model, tool and charge rules apply. This was
seen in the first end-to-end run. The footer shows when hearing is open, and turning
listening off is one click or one palette command.

There is no echo cancellation. Gating covers Skelly's own replies only; other audio,
such as a video or a call on the speakers, can be heard as speech. The OS microphone
indicator stays on while listening, also when hearing is closed.

A listening process wakes once a second for the ownership check. A process that loses
ownership does not take it back by itself when the owner exits; focusing it does.

ADR-0009 otherwise stands: on-device speech with no cloud fallback, the opt-in bridge,
no modal approvals over voice, audio interruption separate from agent cancellation,
no replayed delivery and direct local Pi only.

## Alternatives considered

- **A wake word:** needs a second model or transcribing everything to find a prefix, and
  it makes every turn longer. Declined for now: talking should be the normal way to use
  Pi. The footer's Stop listening is the off switch.
- **whisper.cpp streaming (`whisper-stream`) for segmentation:** runs inference all the
  time and ties utterance boundaries to one engine.
- **WebRTC VAD or Silero VAD:** a C build dependency or an ONNX runtime, against a small
  pure-Rust crate (MIT OR Apache-2.0) tuned on recorded speech.
- **Full duplex with echo cancellation:** CPAL exposes no platform voice-processing
  input; half-duplex gating is simpler and testable.
- **A file lock for ownership:** a lock lets the first process win; the user expects the
  window they use now to listen, so the latest claim wins.
