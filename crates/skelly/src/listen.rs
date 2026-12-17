//! Hands-free listening (`voice.listen`): one open microphone whose utterances become spoken
//! turns for the viewed pane's Pi, also while Skelly is in the background. Hearing is closed,
//! and the input discarded, whenever speech could not reach that Pi or could catch Skelly's own
//! voice. One Skelly process listens at a time: the one focused, or started, most recently.
//! With `voice.listen_hold` set, speech is heard only while that key is held, and the key is
//! taken system-wide only while this process listens.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use skelly_voice::bridge::{Action, Target};
use skelly_voice::conversation::Conversation;
use skelly_voice::dictation::Error;
use skelly_voice::listen::{Event, Listener, Options};

use crate::hold::Reach;
use crate::voicebar::Hearing;
use crate::{App, ToastKind, Wakeup};

/// Hearing stays closed this long after local playback, so its tail is not heard as speech.
const PLAYBACK_TAIL: Duration = Duration::from_millis(500);
/// How often a listening process checks that it is still the one listening.
const OWNER_CHECK: Duration = Duration::from_secs(1);
/// Reopen a faulted microphone after this, times the faults in a row.
const RETRY: Duration = Duration::from_secs(2);
/// More faults in a row than this stop listening.
const MAX_FAULTS: u32 = 3;
/// A listener that ran this long before a fault starts a new count.
const STABLE: Duration = Duration::from_secs(30);

/// Listening state the app keeps across start, stop and faults.
#[derive(Default)]
pub(crate) struct Listen {
    running: Option<Running>,
    halt: Option<Halt>,
    retry_at: Option<Instant>,
    faults: u32,
    quiet_until: Option<Instant>,
    check_owner_at: Option<Instant>,
    /// Why the previous binding ended, for speech that was heard for it.
    unbound: String,
    /// The hold-to-talk key.
    pub(crate) key: crate::hold::Key,
}

/// Why listening is off although `voice.listen` is on.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Halt {
    /// Another Skelly process claimed listening; focusing this window claims it back.
    Moved,
    /// The engine or microphone failed; Listen or a voice setting change retries.
    Failed,
}

struct Running {
    listener: Listener,
    started: Instant,
    ready: bool,
    /// Started with `voice.listen_hold`: heard only while the key is held.
    hold: bool,
    binding: Binding<Target>,
    _activity: activity::Activity,
}

impl Listen {
    /// Whether speech for the viewed Pi is held, heard or transcribed, so a reply must wait.
    pub(crate) fn in_flight(&self) -> bool {
        self.running
            .as_ref()
            .is_some_and(|r| self.key.held() || r.binding.in_flight())
    }

    pub(crate) fn is_running(&self) -> bool {
        self.running.is_some()
    }

    /// Local playback ended; keep hearing closed until its sound has died away, unless the
    /// hold key is down and the user talks over it.
    pub(crate) fn played(&mut self) {
        if self.running.is_some() && !self.key.held() {
            self.quiet_until = Some(Instant::now() + PLAYBACK_TAIL);
        }
    }

    /// The listening state the viewed pane shows.
    pub(crate) fn hearing(&self) -> Hearing {
        match (&self.running, self.halt) {
            (_, Some(Halt::Moved)) => Hearing::Moved,
            (_, Some(Halt::Failed)) => Hearing::Failed,
            (Some(r), None) if r.ready && r.binding.hearing => Hearing::Speech,
            (Some(r), None) if r.ready && r.binding.transcribing > 0 => Hearing::Transcribing,
            (Some(r), None) if r.ready && r.hold => {
                Hearing::Hold(self.key.reach().unwrap_or(Reach::Global))
            }
            (Some(r), None) if r.ready => Hearing::Open,
            _ => Hearing::Opening,
        }
    }

    /// The next instant a listening timer needs the event loop.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        [
            self.quiet_until,
            self.retry_at,
            self.running.as_ref().and(self.check_owner_at),
            self.key.deadline(),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Stop and wait for the microphone to close, during application shutdown only.
    pub(crate) fn shutdown(&mut self) {
        if let Some(running) = self.running.take() {
            running.listener.shutdown();
        }
    }

    fn reset(&mut self) {
        self.running = None;
        self.halt = None;
        self.retry_at = None;
        self.faults = 0;
    }
}

/// The Pi that speech is bound to, and the speech still in flight for it. Every binding gets a
/// new epoch, so speech that began for one Pi can never reach another.
struct Binding<T> {
    last: u64,
    bound: Option<(u64, T)>,
    hearing: bool,
    transcribing: usize,
}

/// What an utterance event asks of the app.
#[derive(Debug)]
enum Outcome<T> {
    None,
    /// Send the transcript to the Pi its speech began for.
    Send(T, String),
    /// The speech began for a Pi that is no longer bound; offer the transcript for recovery.
    Stale(String),
    /// The speech was not kept because transcription was behind.
    Dropped,
    /// Transcription failed.
    Failed(Error),
}

impl<T> Default for Binding<T> {
    fn default() -> Self {
        Self {
            last: 0,
            bound: None,
            hearing: false,
            transcribing: 0,
        }
    }
}

impl<T: Clone + PartialEq> Binding<T> {
    /// Bind hearing to `target`, or close it with `None`. Returns the epoch the listener must
    /// hear (zero closes it) when the binding changed.
    fn bind(&mut self, target: Option<T>) -> Option<u64> {
        if self.bound.as_ref().map(|(_, t)| t) == target.as_ref() {
            return None;
        }
        self.hearing = false;
        self.transcribing = 0;
        self.bound = target.map(|target| {
            self.last += 1;
            (self.last, target)
        });
        Some(self.bound.as_ref().map_or(0, |(epoch, _)| *epoch))
    }

    fn in_flight(&self) -> bool {
        self.hearing || self.transcribing > 0
    }

    fn current(&self, epoch: u64) -> Option<&T> {
        self.bound
            .as_ref()
            .filter(|(bound, _)| *bound == epoch)
            .map(|(_, target)| target)
    }

    fn event(&mut self, event: Event) -> Outcome<T> {
        let epoch = match &event {
            Event::Heard(e)
            | Event::Ignored(e)
            | Event::Dropped(e)
            | Event::Transcribing(e)
            | Event::Transcribed(e, _) => *e,
            Event::Listening | Event::Stopped(_) => return Outcome::None,
        };
        let Some(target) = self.current(epoch).cloned() else {
            return match event {
                Event::Transcribed(_, Ok(Some(text))) => Outcome::Stale(text),
                _ => Outcome::None,
            };
        };
        match event {
            Event::Heard(_) => self.hearing = true,
            Event::Ignored(_) => self.hearing = false,
            Event::Dropped(_) => {
                self.hearing = false;
                return Outcome::Dropped;
            }
            Event::Transcribing(_) => {
                self.hearing = false;
                self.transcribing += 1;
            }
            Event::Transcribed(_, result) => {
                self.transcribing = self.transcribing.saturating_sub(1);
                return match result {
                    Ok(Some(text)) => Outcome::Send(target, text),
                    Ok(None) => Outcome::None,
                    Err(error) => Outcome::Failed(error),
                };
            }
            Event::Listening | Event::Stopped(_) => {}
        }
        Outcome::None
    }
}

impl App {
    fn listen_wanted(&self) -> bool {
        self.config.voice.enabled && self.config.voice.listen
    }

    /// The footer state for the viewed pane while `voice.listen` is on.
    pub(crate) fn listen_hearing(&self) -> Option<Hearing> {
        self.listen_wanted().then(|| self.listen.hearing())
    }

    /// Start or stop listening to match the config, arm spoken replies for the viewed Pi, and
    /// bind hearing to it or close hearing.
    pub(crate) fn sync_listening(&mut self) {
        if !self.listen_wanted() {
            if self.listen.running.is_some() {
                self.end_conversation();
            }
            self.listen.reset();
            return;
        }
        if self.listen.running.is_none() {
            // Hearing is closed in Settings, so a changed setting takes effect when it closes.
            if self.listen.halt.is_some() || self.listen.retry_at.is_some() || self.settings.open {
                return;
            }
            self.start_listener();
            if self.listen.running.is_none() {
                return;
            }
        }
        let snapshot = self.voice_snapshot();
        if let Ok(snapshot) = &snapshot {
            if self.dictation.is_none()
                && snapshot.target.is_some()
                && self.conversation.as_ref().map(Conversation::target) != snapshot.target.as_ref()
            {
                self.conversation = Conversation::new(snapshot);
            }
        }
        let gate = self.listen_gate(snapshot);
        if let Some(running) = &mut self.listen.running {
            if let Some(epoch) = running.binding.bind(gate.as_ref().ok().cloned()) {
                running.listener.hear(epoch);
                tracing::debug!(epoch, closed = ?gate.as_ref().err(), "hands-free hearing rebound");
                self.listen.unbound = gate.err().unwrap_or_else(|| "the viewed Pi changed".into());
                self.request_redraw();
            }
        }
    }

    /// The Pi that speech heard now goes to, or why hearing is closed.
    fn listen_gate(
        &self,
        snapshot: std::io::Result<skelly_voice::bridge::Snapshot>,
    ) -> Result<Target, String> {
        if self.settings.open {
            return Err("settings are open".into());
        }
        if self.dictation.is_some() {
            return Err("a manual capture is running".into());
        }
        if self.playback.is_some() || self.listen.quiet_until.is_some() {
            return Err("a reply is being spoken".into());
        }
        let snapshot = snapshot.map_err(|e| e.to_string())?;
        if snapshot.blocked {
            return Err("Pi is waiting for a modal interaction".into());
        }
        if snapshot.busy && self.config.voice.busy_delivery == skelly_config::VoiceDelivery::Idle {
            return Err("Pi is busy".into());
        }
        snapshot.target.ok_or_else(|| "Pi disconnected".into())
    }

    fn start_listener(&mut self) {
        let voice = &self.config.voice;
        let hold = !voice.listen_hold.is_empty();
        let proxy = self.proxy.clone();
        let started = Listener::start(
            skelly_voice::audio::Microphone,
            skelly_voice::whisper::Whisper::new(
                &voice.whisper_program,
                &voice.model_path,
                &voice.language,
            ),
            Options {
                pause: Duration::from_millis(u64::from(voice.listen_pause_ms)),
                max_utterance: Duration::from_secs(u64::from(voice.max_recording_seconds)),
                hold,
            },
            move || {
                let _ = proxy.send_event(Wakeup::Voice);
            },
        );
        match started {
            Ok(listener) => {
                tracing::info!(hold, "hands-free listening started");
                listener.hold(self.listen.key.held());
                owner::claim();
                self.listen.check_owner_at = Some(Instant::now() + OWNER_CHECK);
                self.listen.running = Some(Running {
                    listener,
                    started: Instant::now(),
                    ready: false,
                    hold,
                    binding: Binding::default(),
                    _activity: activity::Activity::begin(),
                });
            }
            Err(error) => self.halt_listening(Halt::Failed, Some(&error)),
        }
        self.request_redraw();
    }

    /// Stop listening although `voice.listen` stays on; this window's replies stop too.
    fn halt_listening(&mut self, halt: Halt, error: Option<&Error>) {
        self.listen.running = None;
        self.listen.retry_at = None;
        self.listen.halt = Some(halt);
        self.end_conversation();
        match halt {
            Halt::Moved => {
                tracing::info!("hands-free listening moved to another Skelly process");
                self.show_toast(
                    "Listening moved to another Skelly window; focus this one to listen here",
                    ToastKind::Info,
                );
            }
            Halt::Failed => {
                let error = error.map_or_else(|| "unknown error".into(), ToString::to_string);
                tracing::warn!(%error, "hands-free listening stopped");
                self.show_toast(format!("Listening stopped: {error}"), ToastKind::Error);
            }
        }
        self.request_redraw();
    }

    /// Handle listener events; each utterance goes only to the Pi its speech began for.
    pub(crate) fn drain_listening(&mut self) {
        while let Some(event) = self.listen.running.as_ref().and_then(|r| r.listener.poll()) {
            let Some(running) = &mut self.listen.running else {
                break;
            };
            match event {
                Event::Listening => running.ready = true,
                Event::Stopped(error) => self.listener_stopped(&error),
                event => match running.binding.event(event) {
                    Outcome::None => {}
                    Outcome::Send(target, text) => self.send_heard(&target, text),
                    Outcome::Stale(text) => {
                        self.voice_transcript = Some(text);
                        self.show_toast(
                            format!(
                                "Speech not sent: {}; Voice: copy last transcript to recover",
                                self.listen.unbound
                            ),
                            ToastKind::Error,
                        );
                    }
                    Outcome::Dropped => self.show_toast(
                        "Speech dropped: local transcription is behind",
                        ToastKind::Error,
                    ),
                    Outcome::Failed(error) => self.show_toast(error.to_string(), ToastKind::Error),
                },
            }
            self.request_redraw();
        }
    }

    /// Send a transcript as a spoken turn, only if the gate still names the Pi it was heard for.
    fn send_heard(&mut self, target: &Target, text: String) {
        let text_len = text.chars().count();
        self.voice_transcript = Some(text.clone());
        if !self.owns_listening() {
            tracing::info!(chars = text_len, "heard speech not sent: listening moved");
            return;
        }
        let result = match self.listen_gate(self.voice_snapshot()) {
            Ok(current) if current == *target => self
                .send_voice_action(
                    target,
                    Action::Prompt {
                        text,
                        delivery: self.turn_delivery(),
                    },
                )
                .map(drop)
                .map_err(|e| e.to_string()),
            Ok(_) => Err("the viewed Pi changed".into()),
            Err(reason) => Err(reason),
        };
        match &result {
            Ok(()) => tracing::info!(chars = text_len, "heard speech sent to Pi"),
            Err(reason) => tracing::info!(chars = text_len, %reason, "heard speech not sent"),
        }
        if let Err(reason) = result {
            self.show_toast(
                format!("Speech not sent: {reason}; Voice: copy last transcript to recover"),
                ToastKind::Error,
            );
        }
    }

    /// A lost or changed microphone reopens a few times; anything else stops listening.
    fn listener_stopped(&mut self, error: &Error) {
        let Some(running) = self.listen.running.take() else {
            return;
        };
        if matches!(error, Error::Audio(_)) {
            if running.started.elapsed() >= STABLE {
                self.listen.faults = 0;
            }
            self.listen.faults += 1;
            tracing::warn!(%error, faults = self.listen.faults, "microphone fault while listening");
            if self.listen.faults <= MAX_FAULTS {
                self.listen.retry_at = Some(Instant::now() + RETRY * self.listen.faults);
                return;
            }
        }
        self.halt_listening(Halt::Failed, Some(error));
    }

    /// Run due listening timers: the end of a playback tail, a microphone retry, the owner check.
    pub(crate) fn tick_listening(&mut self, now: Instant) {
        let mut sync = false;
        if self.listen.quiet_until.is_some_and(|t| now >= t) {
            self.listen.quiet_until = None;
            sync = true;
        }
        if self.listen.retry_at.is_some_and(|t| now >= t) {
            self.listen.retry_at = None;
            sync = true;
        }
        if self.listen.running.is_some() && self.listen.check_owner_at.is_some_and(|t| now >= t) {
            self.owns_listening();
        }
        if sync {
            self.sync_listening();
            self.request_redraw();
        }
        self.sync_hold_key(now);
    }

    /// Whether this process still listens. Another Skelly window may have taken over since the
    /// last owner check; then this one stops before acting and frees the hold-to-talk key.
    fn owns_listening(&mut self) -> bool {
        if owner::owned() {
            self.listen.check_owner_at = Some(Instant::now() + OWNER_CHECK);
            return true;
        }
        self.halt_listening(Halt::Moved, None);
        self.sync_hold_key(Instant::now());
        false
    }

    /// Take the hold-to-talk key while this process listens with one, and release it otherwise.
    fn sync_hold_key(&mut self, now: Instant) {
        let reach = self.listen.key.reach();
        let chord = self
            .listen
            .running
            .as_ref()
            .filter(|r| r.hold)
            .map(|_| self.config.voice.listen_hold.as_str());
        if self.listen.key.set_chord(chord) {
            self.hold_changed();
        }
        self.listen.key.take(&self.proxy, now);
        if self.listen.key.reach() != reach {
            self.request_redraw();
        }
    }

    /// The hold-to-talk key went down or up anywhere. A press reaches a window that has lost
    /// listening but not yet seen it, so it checks first.
    pub(crate) fn hold_key_event(&mut self, id: u32, pressed: bool) {
        if pressed && self.listen.running.is_some() && !self.owns_listening() {
            return;
        }
        if self.listen.key.global_event(id, pressed) {
            self.hold_changed();
        }
    }

    /// A key in this window; returns whether it was the hold-to-talk key, which must not reach
    /// the terminal. Used only where the key cannot be taken system-wide.
    pub(crate) fn hold_key_input(&mut self, event: &winit::event::KeyEvent) -> bool {
        let key = &mut self.listen.key;
        let Some(changed) = key.window_key(event.physical_key, event.state, self.modifiers) else {
            return false;
        };
        if changed {
            self.hold_changed();
        }
        true
    }

    /// This window lost focus, so a hold-to-talk key held in it is released.
    pub(crate) fn hold_key_blurred(&mut self) {
        if self.listen.key.window_blurred() {
            self.hold_changed();
        }
    }

    /// Pressing talks over a spoken reply, which stops (Pi continues); releasing ends the
    /// utterance and lets a reply that waited for it play.
    fn hold_changed(&mut self) {
        let held = self.listen.key.held();
        tracing::debug!(held, "hold-to-talk key");
        if let Some(running) = &self.listen.running {
            running.listener.hold(held);
        }
        if held {
            if self.playback.is_some() {
                self.stop_playback();
            }
        } else {
            self.drain_speech();
        }
        self.request_redraw();
    }

    /// This window was focused: listen here if `voice.listen` is on, even if another window was.
    pub(crate) fn claim_listening(&mut self) {
        if !self.listen_wanted() {
            return;
        }
        if self.listen.halt == Some(Halt::Moved) {
            self.listen.halt = None;
        }
        if self.listen.running.is_some() {
            owner::claim();
        }
        self.sync_listening();
    }

    /// Turn listening on, or resume it here after it moved away or failed.
    pub(crate) fn start_listening(&mut self) {
        if !self.config.voice.enabled {
            self.show_toast("Enable Voice in Settings first", ToastKind::Error);
            return;
        }
        self.listen.reset();
        if self.config.voice.listen {
            self.sync_listening();
        } else {
            self.config.voice.listen = true;
            self.apply_setting_change("voice.listen");
        }
        if self.listen.running.is_some() {
            self.show_toast(
                "Listening hands-free: speech goes to the viewed Pi",
                ToastKind::Info,
            );
        }
    }

    /// Turn listening off; Pi and any turn already sent continue.
    pub(crate) fn stop_listening(&mut self) {
        if self.config.voice.listen {
            self.config.voice.listen = false;
            self.apply_setting_change("voice.listen");
        }
        self.show_toast("Hands-free listening off; Pi continues", ToastKind::Info);
    }

    pub(crate) fn toggle_listening(&mut self) {
        if self.config.voice.listen && self.listen.running.is_some() {
            self.stop_listening();
        } else {
            self.start_listening();
        }
    }

    /// `voice.listen` or a setting the listener was started with changed: stop, or start again
    /// with the new settings once Settings is closed.
    pub(crate) fn restart_listening(&mut self) {
        if self.listen_wanted() {
            self.listen.reset();
        }
        self.sync_listening();
    }
}

/// The per-user file naming the Skelly process that listens.
mod owner {
    use super::{Path, PathBuf};

    fn path() -> Option<PathBuf> {
        crate::session_state::state_dir().map(|dir| dir.join("listening.pid"))
    }

    /// Make this process the listening one.
    pub(super) fn claim() {
        if let Some(path) = path() {
            if let Err(err) = claim_at(&path, std::process::id()) {
                tracing::warn!(%err, "could not record the listening process");
            }
        }
    }

    /// Whether this process still listens. A missing or unreadable file is claimed again.
    pub(super) fn owned() -> bool {
        let Some(path) = path() else {
            return true;
        };
        if let Some(pid) = owner_at(&path) {
            pid == std::process::id()
        } else {
            claim();
            true
        }
    }

    pub(super) fn claim_at(path: &Path, pid: u32) -> std::io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension(format!("{pid}.tmp"));
        std::fs::write(&tmp, format!("{pid}\n"))?;
        std::fs::rename(&tmp, path)
    }

    pub(super) fn owner_at(path: &Path) -> Option<u32> {
        std::fs::read_to_string(path).ok()?.trim().parse().ok()
    }
}

/// Keeps App Nap from throttling capture while Skelly listens in the background.
#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod activity {
    use objc2::rc::Retained;
    use objc2_foundation::{NSActivityOptions, NSObject, NSProcessInfo, NSString};

    pub(super) struct Activity(Retained<NSObject>);

    impl Activity {
        pub(super) fn begin() -> Self {
            let reason = NSString::from_str("Hands-free listening");
            // SAFETY: a plain Foundation message send with a valid option set and a live
            // string; the returned token is retained and ended exactly once on drop.
            Self(unsafe {
                NSProcessInfo::processInfo().beginActivityWithOptions_reason(
                    NSActivityOptions::NSActivityUserInitiatedAllowingIdleSystemSleep,
                    &reason,
                )
            })
        }
    }

    impl Drop for Activity {
        fn drop(&mut self) {
            // SAFETY: the token came from `beginActivityWithOptions:reason:` and has not been
            // ended before.
            unsafe { NSProcessInfo::processInfo().endActivity(&self.0) };
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod activity {
    pub(super) struct Activity;

    impl Activity {
        pub(super) fn begin() -> Self {
            Self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_binding_gets_a_new_epoch_and_closing_hears_nothing() {
        let mut binding = Binding::default();
        assert_eq!(binding.bind(None), None);
        assert_eq!(binding.bind(Some("pane a")), Some(1));
        assert_eq!(binding.bind(Some("pane a")), None);
        assert_eq!(binding.bind(Some("pane b")), Some(2));
        assert_eq!(binding.bind(None), Some(0));
        assert_eq!(
            binding.bind(Some("pane b")),
            Some(3),
            "reopening is a new epoch"
        );
    }

    #[test]
    fn a_transcript_goes_only_to_the_pi_its_speech_began_for() {
        let mut binding = Binding::default();
        binding.bind(Some("pane a"));
        assert!(matches!(binding.event(Event::Heard(1)), Outcome::None));
        assert!(binding.in_flight());
        binding.event(Event::Transcribing(1));
        assert!(binding.in_flight());
        assert!(matches!(
            binding.event(Event::Transcribed(1, Ok(Some("run the tests".into())))),
            Outcome::Send("pane a", text) if text == "run the tests"
        ));
        assert!(!binding.in_flight());

        binding.event(Event::Heard(1));
        binding.event(Event::Transcribing(1));
        binding.bind(Some("pane b"));
        assert!(
            !binding.in_flight(),
            "speech for pane a no longer holds replies"
        );
        assert!(matches!(
            binding.event(Event::Transcribed(1, Ok(Some("deploy".into())))),
            Outcome::Stale(text) if text == "deploy"
        ));
        assert!(matches!(binding.event(Event::Heard(1)), Outcome::None));
        assert!(
            !binding.in_flight(),
            "late events for an old epoch change nothing"
        );
    }

    #[test]
    fn every_heard_utterance_ends_in_flight_exactly_once() {
        let mut binding = Binding::default();
        binding.bind(Some(()));
        binding.event(Event::Heard(1));
        binding.event(Event::Ignored(1));
        assert!(!binding.in_flight());
        binding.event(Event::Heard(1));
        assert!(matches!(binding.event(Event::Dropped(1)), Outcome::Dropped));
        assert!(!binding.in_flight());
        for _ in 0..2 {
            binding.event(Event::Heard(1));
            binding.event(Event::Transcribing(1));
        }
        assert!(matches!(
            binding.event(Event::Transcribed(1, Ok(None))),
            Outcome::None
        ));
        assert!(
            binding.in_flight(),
            "the second utterance is still transcribing"
        );
        assert!(matches!(
            binding.event(Event::Transcribed(1, Err(Error::Timeout))),
            Outcome::Failed(Error::Timeout)
        ));
        assert!(!binding.in_flight());
    }

    #[test]
    fn the_latest_claim_owns_listening() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state").join("listening.pid");
        assert_eq!(owner::owner_at(&path), None);
        owner::claim_at(&path, 41).unwrap();
        assert_eq!(owner::owner_at(&path), Some(41));
        owner::claim_at(&path, 42).unwrap();
        assert_eq!(owner::owner_at(&path), Some(42));
        assert_eq!(
            std::fs::read_dir(path.parent().unwrap()).unwrap().count(),
            1,
            "no temporary files are left behind"
        );
    }
}
