//! Hands-free listening: an open input split into utterances by a local voice activity detector.
//!
//! Capture never waits for inference: a second thread transcribes utterances in order. The app
//! opens hearing with a non-zero epoch bound to one target and closes it with zero; every event
//! names the epoch its speech began in, so speech is never delivered to a later target. In hold
//! mode, speech is heard only while the app holds hearing, and each press is at most one
//! utterance, which the release ends.

use std::collections::VecDeque;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc};
use std::thread;
use std::time::Duration;

use crate::dictation::{Audio, Control, Error, Transcriber};

const TICK: Duration = Duration::from_millis(20);
const BUFFER: Duration = Duration::from_secs(5);
const VAD_RATE: u32 = 16_000;
const FRAME: usize = earshot::FRAME_SIZE;
const FRAME_MS: u32 = 16;
const SMOOTHING: f32 = 0.4;
const ATTACK: f32 = 0.6;
const DECAY: f32 = 0.5;
const START_FRAMES: u32 = 2;
const MIN_VOICED_FRAMES: u32 = 15;
const PREROLL_MS: u32 = 350;
const TAIL_MS: u32 = 300;
const BACKLOG: usize = 2;

/// An open input stream, created and dropped on the listener thread.
pub trait Input {
    /// Native sample rate of the mono samples returned by [`Input::read`].
    fn sample_rate(&self) -> u32;
    /// Append the buffered mono samples without blocking.
    ///
    /// # Errors
    /// Returns device, disconnect or overflow failures.
    fn read(&mut self, into: &mut Vec<i16>) -> Result<(), Error>;
}

/// Opens the input; tests supply recorded audio without a microphone.
pub trait Source: Send + 'static {
    /// Open the input with room for `buffer` of unread audio.
    ///
    /// # Errors
    /// Returns device opening or permission failures.
    fn open(&self, buffer: Duration) -> Result<Box<dyn Input>, Error>;
}

/// Utterance boundaries.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Silence that ends an utterance.
    pub pause: Duration,
    /// Longest utterance; longer speech is sent in parts.
    pub max_utterance: Duration,
    /// Hear only while [`Listener::hold`] is set. An utterance then runs from the press to a
    /// short tail after the release, and no pause ends it; one that reaches `max_utterance` or
    /// is dropped by a new epoch ends the press, so the next utterance needs a new press.
    pub hold: bool,
}

/// Listener progress. Utterance events carry the epoch their speech began in.
///
/// Within one epoch, each [`Event::Heard`] ends in exactly one of [`Event::Ignored`],
/// [`Event::Dropped`] or [`Event::Transcribing`], and each `Transcribing` in exactly one
/// [`Event::Transcribed`]. Changing the epoch discards speech in progress without an event.
#[derive(Debug)]
pub enum Event {
    /// The input is open; speech is heard while the app keeps an epoch open.
    Listening,
    /// Speech began.
    Heard(u64),
    /// The speech ended too short to be an utterance.
    Ignored(u64),
    /// The speech ended while transcription was behind, so it was not kept.
    Dropped(u64),
    /// The speech ended and is being transcribed locally.
    Transcribing(u64),
    /// The transcript, `None` when the utterance held no speech, or why transcription failed.
    Transcribed(u64, Result<Option<String>, Error>),
    /// Listening ended by itself: setup, device or worker failure. Never sent for a stop.
    Stopped(Error),
}

/// A running listener. Dropping it stops listening without blocking the UI thread.
pub struct Listener {
    control: Control,
    epoch: Arc<AtomicU64>,
    /// The press being held, numbered from one; zero when released.
    press: Arc<AtomicU64>,
    presses: AtomicU64,
    events: mpsc::Receiver<Event>,
    worker: Option<thread::JoinHandle<()>>,
}

impl Listener {
    /// Validate the transcriber, then open the input on a worker thread. Hearing starts closed.
    ///
    /// # Errors
    /// Returns thread-start or invalid option errors.
    pub fn start(
        source: impl Source,
        transcriber: impl Transcriber,
        options: Options,
        wakeup: impl Fn() + Send + 'static,
    ) -> Result<Self, Error> {
        if !(Duration::from_millis(200)..=Duration::from_secs(10)).contains(&options.pause)
            || !(Duration::from_secs(5)..=Duration::from_mins(2)).contains(&options.max_utterance)
        {
            return Err(Error::Invalid(
                "Listening pause must be 0.2..=10 s and the utterance limit 5..=120 s".into(),
            ));
        }
        let control = Control::default();
        let epoch = Arc::new(AtomicU64::new(0));
        let press = Arc::new(AtomicU64::new(0));
        let (sender, events) = mpsc::channel();
        let worker_control = control.clone();
        let worker_epoch = Arc::clone(&epoch);
        let worker_press = Arc::clone(&press);
        let worker = thread::Builder::new()
            .name("skelly-listen".into())
            .spawn(move || {
                let notify = |event| {
                    if sender.send(event).is_ok() {
                        wakeup();
                    }
                };
                let result = catch_unwind(AssertUnwindSafe(|| {
                    worker_control.check()?;
                    transcriber.validate()?;
                    let (audio, utterances) = mpsc::sync_channel::<(u64, Audio)>(BACKLOG);
                    let (results, transcripts) = mpsc::channel();
                    thread::scope(|scope| {
                        let control = &worker_control;
                        scope.spawn(move || {
                            transcribe(&transcriber, control, &utterances, &results);
                        });
                        let detector = earshot::Detector::default_boxed();
                        let ended = capture(
                            &source,
                            Utterances::new(detector, options),
                            control,
                            (&worker_epoch, &worker_press),
                            &audio,
                            &transcripts,
                            &notify,
                        );
                        // Closing the queue ends the transcriber; deliver what it finishes
                        // unless listening was stopped.
                        drop(audio);
                        for event in transcripts {
                            if control.check().is_ok() {
                                notify(event);
                            }
                        }
                        ended
                    })
                }))
                .unwrap_or(Err(Error::Worker));
                if let Err(error) = result {
                    if worker_control.check().is_ok() {
                        notify(Event::Stopped(error));
                    }
                }
            })?;
        Ok(Self {
            control,
            epoch,
            press,
            presses: AtomicU64::new(0),
            events,
            worker: Some(worker),
        })
    }

    /// Hear speech for a non-zero epoch, or discard all input with zero. Changing the epoch
    /// drops speech in progress.
    pub fn hear(&self, epoch: u64) {
        self.epoch.store(epoch, Ordering::Release);
    }

    /// In hold mode, hear only while `held`. A release ends the utterance in progress after a
    /// short tail, so the last word is kept; pressing again within the tail continues it.
    pub fn hold(&self, held: bool) {
        if held == (self.press.load(Ordering::Acquire) != 0) {
            return;
        }
        let press = if held {
            self.presses.fetch_add(1, Ordering::Relaxed) + 1
        } else {
            0
        };
        self.press.store(press, Ordering::Release);
    }

    /// Stop listening and discard any utterance not yet delivered.
    pub fn stop(&self) {
        self.control.cancel();
    }

    /// Stop and wait for cleanup during application shutdown only.
    pub fn shutdown(mut self) {
        self.stop();
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }

    /// Poll without blocking the event loop.
    #[must_use]
    pub fn poll(&self) -> Option<Event> {
        self.events.try_recv().ok()
    }
}

impl Drop for Listener {
    fn drop(&mut self) {
        self.stop();
    }
}

fn capture(
    source: &impl Source,
    mut utterances: Utterances<impl Vad>,
    control: &Control,
    (epoch, press): (&AtomicU64, &AtomicU64),
    audio: &mpsc::SyncSender<(u64, Audio)>,
    transcripts: &mpsc::Receiver<Event>,
    notify: &dyn Fn(Event),
) -> Result<(), Error> {
    let mut input = source.open(BUFFER)?;
    control.check()?;
    notify(Event::Listening);
    let rate = input.sample_rate();
    utterances.start(rate);
    let mut chunk = Vec::new();
    loop {
        control.check()?;
        while let Ok(event) = transcripts.try_recv() {
            notify(event);
        }
        chunk.clear();
        input.read(&mut chunk)?;
        for &sample in &chunk {
            let step = utterances.push(
                sample,
                epoch.load(Ordering::Acquire),
                press.load(Ordering::Acquire),
            );
            match step {
                None => {}
                Some(Step::Heard(epoch)) => notify(Event::Heard(epoch)),
                Some(Step::Ignored(epoch)) => notify(Event::Ignored(epoch)),
                Some(Step::Ended(epoch, samples)) => {
                    let utterance = Audio {
                        samples,
                        sample_rate: rate,
                    };
                    notify(match audio.try_send((epoch, utterance)) {
                        Ok(()) => Event::Transcribing(epoch),
                        Err(_) => Event::Dropped(epoch),
                    });
                }
            }
        }
        thread::sleep(TICK);
    }
}

/// Transcribe queued utterances in order until capture drops the queue.
fn transcribe(
    transcriber: &impl Transcriber,
    control: &Control,
    utterances: &mpsc::Receiver<(u64, Audio)>,
    results: &mpsc::Sender<Event>,
) {
    for (epoch, audio) in utterances {
        let result = catch_unwind(AssertUnwindSafe(|| transcriber.transcribe(audio, control)))
            .unwrap_or(Err(Error::Worker));
        if control.check().is_err() {
            break;
        }
        let event = Event::Transcribed(
            epoch,
            match result {
                Ok(text) if !non_speech(&text) => Ok(Some(text)),
                Ok(_) | Err(Error::Invalid(_)) => Ok(None),
                Err(error) => Err(error),
            },
        );
        if results.send(event).is_err() {
            break;
        }
    }
}

/// Per-frame speech probability on 16 kHz frames of [`earshot::FRAME_SIZE`] samples.
trait Vad {
    fn score(&mut self, frame: &[i16]) -> f32;
    fn reset(&mut self);
}

impl Vad for Box<earshot::Detector> {
    fn score(&mut self, frame: &[i16]) -> f32 {
        self.predict(frame).as_f32()
    }

    fn reset(&mut self) {
        earshot::Detector::reset(self);
    }
}

#[derive(Debug, PartialEq)]
enum Step {
    Heard(u64),
    Ignored(u64),
    Ended(u64, Vec<i16>),
}

enum State {
    Silence,
    Pending(u32),
    Voice {
        silence: u32,
        voiced: u32,
    },
    /// Hold mode: held, or within the tail after a release (`tail` samples left).
    Held {
        voiced: u32,
        tail: Option<usize>,
    },
}

/// Streaming segmentation of native-rate samples, scored on 16 ms frames at 16 kHz.
struct Utterances<V> {
    vad: V,
    options: Options,
    rate: u32,
    pause_frames: u32,
    max_samples: usize,
    tail_samples: usize,
    decimator: Decimator,
    frame: Vec<i16>,
    smoothed: f32,
    state: State,
    epoch: u64,
    preroll: VecDeque<i16>,
    preroll_samples: usize,
    samples: Vec<i16>,
    voiced_len: usize,
    /// The last press that began an utterance.
    press: u64,
}

impl<V: Vad> Utterances<V> {
    fn new(vad: V, options: Options) -> Self {
        let frames = options.pause.as_millis() / u128::from(FRAME_MS);
        Self {
            vad,
            options,
            rate: VAD_RATE,
            pause_frames: u32::try_from(frames).unwrap_or(u32::MAX).max(1),
            max_samples: 0,
            tail_samples: 0,
            decimator: Decimator::new(VAD_RATE),
            frame: Vec::with_capacity(FRAME),
            smoothed: 0.0,
            state: State::Silence,
            epoch: 0,
            preroll: VecDeque::new(),
            preroll_samples: 0,
            samples: Vec::new(),
            voiced_len: 0,
            press: 0,
        }
    }

    /// Size the buffers for the opened input's native rate.
    fn start(&mut self, rate: u32) {
        self.rate = rate;
        self.max_samples = samples_in(rate, self.options.max_utterance);
        self.preroll_samples = samples_in(rate, Duration::from_millis(PREROLL_MS.into()));
        self.tail_samples = samples_in(rate, Duration::from_millis(TAIL_MS.into()));
        self.reset(self.epoch);
    }

    /// Feed one native sample heard while `epoch` is open (zero discards it). In hold mode it
    /// is heard only while `press` (zero when released) is held.
    fn push(&mut self, sample: i16, epoch: u64, press: u64) -> Option<Step> {
        if epoch != self.epoch {
            self.reset(epoch);
        }
        if epoch == 0 {
            return None;
        }
        if self.options.hold {
            return self.push_held(sample, press);
        }
        if matches!(self.state, State::Voice { .. }) {
            self.samples.push(sample);
        } else {
            if self.preroll.len() == self.preroll_samples {
                self.preroll.pop_front();
            }
            self.preroll.push_back(sample);
        }
        let step = self.detect(sample).and_then(|score| self.score(score));
        if step.is_none() && self.samples.len() >= self.max_samples {
            return Some(self.end());
        }
        step
    }

    /// One utterance from a new press to a short tail after the release; voiced frames only
    /// decide whether it held speech.
    fn push_held(&mut self, sample: i16, press: u64) -> Option<Step> {
        let pressed = match &mut self.state {
            State::Held { tail, .. } => {
                if press == 0 {
                    *tail = tail.or(Some(self.tail_samples));
                } else {
                    *tail = None;
                    self.press = press;
                }
                false
            }
            _ if press != 0 && press != self.press => {
                self.press = press;
                self.restart_detector();
                self.samples.clear();
                self.voiced_len = 0;
                self.state = State::Held {
                    voiced: 0,
                    tail: None,
                };
                true
            }
            _ => return None,
        };
        self.samples.push(sample);
        if let Some(score) = self.detect(sample) {
            self.smoothed = SMOOTHING * self.smoothed + (1.0 - SMOOTHING) * score;
            if self.smoothed >= DECAY {
                if let State::Held { voiced, .. } = &mut self.state {
                    *voiced += 1;
                }
                self.voiced_len = self.samples.len();
            }
        }
        if pressed {
            return Some(Step::Heard(self.epoch));
        }
        if let State::Held {
            tail: Some(left), ..
        } = &mut self.state
        {
            *left = left.saturating_sub(1);
            if *left == 0 {
                return Some(self.end());
            }
        }
        (self.samples.len() >= self.max_samples).then(|| self.end())
    }

    /// Feed the detector; the speech probability when a 16 kHz frame completes.
    fn detect(&mut self, sample: i16) -> Option<f32> {
        let mut score = None;
        let (frame, vad) = (&mut self.frame, &mut self.vad);
        self.decimator.push(sample, |value| {
            frame.push(value);
            if frame.len() == FRAME {
                score = Some(vad.score(frame));
                frame.clear();
            }
        });
        score
    }

    fn score(&mut self, score: f32) -> Option<Step> {
        self.smoothed = SMOOTHING * self.smoothed + (1.0 - SMOOTHING) * score;
        match &mut self.state {
            State::Silence | State::Pending(_) if self.smoothed < ATTACK => {
                self.state = State::Silence;
                None
            }
            State::Silence => {
                self.state = State::Pending(1);
                None
            }
            State::Pending(frames) => {
                *frames += 1;
                if *frames < START_FRAMES {
                    return None;
                }
                self.state = State::Voice {
                    silence: 0,
                    voiced: *frames,
                };
                self.samples = self.preroll.drain(..).collect();
                self.voiced_len = self.samples.len();
                Some(Step::Heard(self.epoch))
            }
            State::Voice { silence, voiced } => {
                if self.smoothed >= DECAY {
                    *silence = 0;
                    *voiced += 1;
                    self.voiced_len = self.samples.len();
                    None
                } else {
                    *silence += 1;
                    (*silence >= self.pause_frames).then(|| self.end())
                }
            }
            State::Held { .. } => None,
        }
    }

    fn end(&mut self) -> Step {
        let voiced = match self.state {
            State::Voice { voiced, .. } | State::Held { voiced, .. } => voiced,
            _ => 0,
        };
        self.state = State::Silence;
        self.smoothed = 0.0;
        let mut samples = std::mem::take(&mut self.samples);
        if voiced < MIN_VOICED_FRAMES {
            return Step::Ignored(self.epoch);
        }
        samples.truncate(self.voiced_len.saturating_add(self.tail_samples));
        Step::Ended(self.epoch, samples)
    }

    fn reset(&mut self, epoch: u64) {
        self.epoch = epoch;
        self.restart_detector();
        self.state = State::Silence;
        self.preroll.clear();
        self.samples.clear();
        self.voiced_len = 0;
    }

    fn restart_detector(&mut self) {
        self.vad.reset();
        self.decimator = Decimator::new(self.rate);
        self.frame.clear();
        self.smoothed = 0.0;
    }
}

fn samples_in(rate: u32, duration: Duration) -> usize {
    usize::try_from(u128::from(rate) * duration.as_millis() / 1000).unwrap_or(usize::MAX)
}

/// Box-filter resampling to the detector's 16 kHz. Detection only; whisper gets native audio.
struct Decimator {
    step: f64,
    next: f64,
    position: f64,
    sum: i64,
    count: i64,
    last: i16,
}

impl Decimator {
    fn new(rate: u32) -> Self {
        let step = f64::from(rate) / f64::from(VAD_RATE);
        Self {
            step,
            next: step,
            position: 0.0,
            sum: 0,
            count: 0,
            last: 0,
        }
    }

    fn push(&mut self, sample: i16, mut out: impl FnMut(i16)) {
        self.sum += i64::from(sample);
        self.count += 1;
        self.position += 1.0;
        while self.position >= self.next {
            if self.count > 0 {
                self.last = i16::try_from(self.sum / self.count).unwrap_or(self.last);
            }
            out(self.last);
            self.sum = 0;
            self.count = 0;
            self.next += self.step;
        }
    }
}

/// Whether a transcript holds only non-speech annotations such as `[BLANK_AUDIO]`, `(music)`
/// or `*coughs*`. Whisper writes these for noise; they are never sent to the agent.
fn non_speech(text: &str) -> bool {
    let mut closing = Vec::new();
    for c in text.chars() {
        match c {
            '[' => closing.push(']'),
            '(' => closing.push(')'),
            '*' if closing.last() == Some(&'*') => {
                closing.pop();
            }
            '*' => closing.push('*'),
            c if closing.last() == Some(&c) => {
                closing.pop();
            }
            c if closing.is_empty() && c.is_alphanumeric() => return false,
            _ => {}
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const RATE: u32 = 48_000;

    /// Scores every frame with the current scripted probability.
    struct Scripted(f32);

    impl Vad for Scripted {
        fn score(&mut self, _: &[i16]) -> f32 {
            self.0
        }

        fn reset(&mut self) {}
    }

    fn utterances(pause_ms: u64) -> Utterances<Scripted> {
        scripted(pause_ms, false)
    }

    fn scripted(pause_ms: u64, hold: bool) -> Utterances<Scripted> {
        let mut utterances = Utterances::new(
            Scripted(0.0),
            Options {
                pause: Duration::from_millis(pause_ms),
                max_utterance: Duration::from_secs(5),
                hold,
            },
        );
        utterances.start(RATE);
        utterances
    }

    fn frames(u: &mut Utterances<Scripted>, scores: &[(f32, u32)], epoch: u64) -> Vec<Step> {
        held_frames(u, scores, epoch, 0)
    }

    fn held_frames(
        u: &mut Utterances<Scripted>,
        scores: &[(f32, u32)],
        epoch: u64,
        press: u64,
    ) -> Vec<Step> {
        let per_frame = samples_in(RATE, Duration::from_millis(FRAME_MS.into()));
        let mut steps = Vec::new();
        for &(score, count) in scores {
            u.vad.0 = score;
            for _ in 0..count * u32::try_from(per_frame).unwrap() {
                steps.extend(u.push(1, epoch, press));
            }
        }
        steps
    }

    fn ended(steps: &[Step]) -> Vec<usize> {
        steps
            .iter()
            .filter_map(|s| match s {
                Step::Ended(_, samples) => Some(samples.len()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn a_pause_shorter_than_the_setting_keeps_one_utterance() {
        let mut u = utterances(800);
        let steps = frames(
            &mut u,
            &[(0.0, 20), (0.9, 40), (0.0, 30), (0.9, 40), (0.0, 60)],
            1,
        );
        assert_eq!(steps.first(), Some(&Step::Heard(1)));
        assert_eq!(
            steps.iter().filter(|s| matches!(s, Step::Heard(_))).count(),
            1
        );
        assert_eq!(ended(&steps).len(), 1);
    }

    #[test]
    fn a_longer_pause_splits_and_keeps_preroll_and_a_short_tail() {
        let mut u = utterances(400);
        let steps = frames(
            &mut u,
            &[(0.0, 40), (0.9, 40), (0.0, 60), (0.9, 40), (0.0, 60)],
            7,
        );
        let lengths = ended(&steps);
        assert_eq!(lengths.len(), 2);
        assert!(steps
            .iter()
            .all(|s| !matches!(s, Step::Ended(e, _) if *e != 7)));
        let ms = |samples: usize| samples * 1000 / RATE as usize;
        // 640 ms of voice, up to 350 ms preroll before it, 300 ms tail after.
        assert!((900..=1400).contains(&ms(lengths[0])), "{}", ms(lengths[0]));
    }

    #[test]
    fn short_noise_is_ignored_not_transcribed() {
        let mut u = utterances(400);
        let steps = frames(&mut u, &[(0.0, 10), (0.95, 6), (0.0, 40)], 3);
        assert_eq!(steps, vec![Step::Heard(3), Step::Ignored(3)]);
    }

    #[test]
    fn a_closed_or_changed_epoch_drops_speech_in_progress() {
        let mut u = utterances(400);
        let heard = frames(&mut u, &[(0.0, 5), (0.9, 30)], 1);
        assert_eq!(heard, vec![Step::Heard(1)]);
        assert!(frames(&mut u, &[(0.9, 30), (0.0, 40)], 0).is_empty());
        let steps = frames(&mut u, &[(0.9, 30), (0.0, 40)], 2);
        assert_eq!(steps.first(), Some(&Step::Heard(2)));
        assert!(steps.iter().all(|s| !matches!(s, Step::Ended(1, _))));
    }

    #[test]
    fn speech_longer_than_the_limit_is_sent_in_parts() {
        let mut u = utterances(400);
        let steps = frames(&mut u, &[(0.9, 700), (0.0, 40)], 1);
        let lengths = ended(&steps);
        assert_eq!(lengths.len(), 3);
        assert_eq!(lengths[0], samples_in(RATE, Duration::from_secs(5)));
    }

    #[test]
    fn a_hold_is_one_utterance_from_press_to_release() {
        let mut u = scripted(400, true);
        assert!(
            held_frames(&mut u, &[(0.9, 30)], 1, 0).is_empty(),
            "speech is not heard before the press"
        );
        let held = held_frames(&mut u, &[(0.9, 40), (0.0, 40), (0.9, 40)], 1, 1);
        assert_eq!(
            held,
            vec![Step::Heard(1)],
            "a long pause does not end a hold"
        );
        let released = held_frames(&mut u, &[(0.0, 40)], 1, 0);
        let lengths = ended(&released);
        assert_eq!(lengths.len(), 1, "{released:?}");
        let ms = lengths[0] * 1000 / RATE as usize;
        // 1920 ms held, trimmed to the last voiced frame, then the 300 ms tail.
        assert!((2150..=2250).contains(&ms), "{ms}");
        assert!(held_frames(&mut u, &[(0.9, 30)], 1, 0).is_empty());
    }

    #[test]
    fn a_silent_hold_is_ignored() {
        let mut u = scripted(400, true);
        let mut steps = held_frames(&mut u, &[(0.0, 40)], 2, 1);
        steps.extend(held_frames(&mut u, &[(0.0, 30)], 2, 0));
        assert_eq!(steps, vec![Step::Heard(2), Step::Ignored(2)]);
    }

    #[test]
    fn pressing_again_within_the_tail_continues_the_utterance() {
        let mut u = scripted(400, true);
        let mut steps = held_frames(&mut u, &[(0.9, 30)], 1, 1);
        steps.extend(held_frames(&mut u, &[(0.9, 5)], 1, 0));
        steps.extend(held_frames(&mut u, &[(0.9, 30)], 1, 2));
        steps.extend(held_frames(&mut u, &[(0.0, 30)], 1, 0));
        assert_eq!(steps.len(), 2, "{steps:?}");
        assert_eq!(steps[0], Step::Heard(1));
        assert!(matches!(steps[1], Step::Ended(1, _)));
    }

    #[test]
    fn a_hold_ends_at_the_limit_and_the_next_needs_a_new_press() {
        let mut u = scripted(400, true);
        let steps = held_frames(&mut u, &[(0.9, 700)], 1, 1);
        assert_eq!(ended(&steps), [samples_in(RATE, Duration::from_secs(5))]);
        assert_eq!(steps.len(), 2, "a stuck key is not heard again: {steps:?}");
        assert!(held_frames(&mut u, &[(0.9, 30)], 1, 0).is_empty());
        assert_eq!(
            held_frames(&mut u, &[(0.9, 30)], 1, 2),
            vec![Step::Heard(1)]
        );
    }

    #[test]
    fn a_new_epoch_ends_the_press_in_progress() {
        let mut u = scripted(400, true);
        assert_eq!(
            held_frames(&mut u, &[(0.9, 30)], 1, 1),
            vec![Step::Heard(1)]
        );
        assert!(
            held_frames(&mut u, &[(0.9, 30)], 2, 1).is_empty(),
            "the old speech ends without an event, and the press with it"
        );
        let mut steps = held_frames(&mut u, &[(0.9, 30)], 2, 2);
        steps.extend(held_frames(&mut u, &[(0.0, 30)], 2, 0));
        assert!(
            matches!(steps.as_slice(), [Step::Heard(2), Step::Ended(2, samples)]
            if samples.len() < samples_in(RATE, Duration::from_millis(900)))
        );
    }

    #[test]
    fn a_press_held_while_hearing_is_closed_is_heard_when_it_opens() {
        let mut u = scripted(400, true);
        assert!(held_frames(&mut u, &[(0.9, 30)], 0, 1).is_empty());
        assert_eq!(
            held_frames(&mut u, &[(0.9, 30)], 3, 1),
            vec![Step::Heard(3)]
        );
    }

    #[test]
    fn decimation_tracks_the_16_khz_frame_clock() {
        for rate in [8_000, 44_100, 48_000, 96_000] {
            let mut decimator = Decimator::new(rate);
            let mut out = 0;
            for _ in 0..rate {
                decimator.push(100, |value| {
                    assert_eq!(value, 100);
                    out += 1;
                });
            }
            assert!((15_999..=16_000).contains(&out), "{rate}: {out}");
        }
    }

    #[test]
    fn silence_and_tones_are_not_speech_to_the_detector() {
        let mut u = Utterances::new(
            earshot::Detector::default_boxed(),
            Options {
                pause: Duration::from_millis(400),
                max_utterance: Duration::from_secs(5),
                hold: false,
            },
        );
        u.start(RATE);
        let rate = f64::from(RATE);
        let mut steps = Vec::new();
        for n in 0..RATE * 3 {
            let t = f64::from(n) / rate;
            #[allow(clippy::cast_possible_truncation)]
            let sample = if n < RATE {
                0
            } else {
                (8000.0 * (t * 440.0 * std::f64::consts::TAU).sin()) as i16
            };
            steps.extend(u.push(sample, 1, 0));
        }
        assert!(ended(&steps).is_empty());
    }

    /// Returns each queued transcript in turn.
    struct Replies(std::sync::Mutex<Vec<Result<String, Error>>>);

    impl Transcriber for Replies {
        fn validate(&self) -> Result<(), Error> {
            Ok(())
        }

        fn transcribe(&self, _: Audio, _: &Control) -> Result<String, Error> {
            self.0.lock().unwrap().remove(0)
        }
    }

    #[test]
    fn only_speech_and_real_failures_reach_the_app() {
        let replies = Replies(std::sync::Mutex::new(vec![
            Ok("run the tests".into()),
            Ok("[BLANK_AUDIO]".into()),
            Err(Error::Invalid("No clear microphone signal".into())),
            Err(Error::Timeout),
        ]));
        let (queue, utterances) = mpsc::sync_channel(4);
        for epoch in 1..=4 {
            let audio = Audio {
                samples: vec![0; 10],
                sample_rate: RATE,
            };
            queue.send((epoch, audio)).unwrap();
        }
        drop(queue);
        let (results, events) = mpsc::channel();
        transcribe(&replies, &Control::default(), &utterances, &results);
        let events: Vec<_> = events.try_iter().collect();
        assert!(
            matches!(&events[0], Event::Transcribed(1, Ok(Some(text))) if text == "run the tests")
        );
        assert!(matches!(events[1], Event::Transcribed(2, Ok(None))));
        assert!(matches!(events[2], Event::Transcribed(3, Ok(None))));
        assert!(matches!(
            events[3],
            Event::Transcribed(4, Err(Error::Timeout))
        ));
    }

    /// Scores a frame as speech when it is loud.
    struct Level;

    impl Vad for Level {
        fn score(&mut self, frame: &[i16]) -> f32 {
            if frame.iter().any(|&s| s > 1000) {
                0.9
            } else {
                0.0
            }
        }

        fn reset(&mut self) {}
    }

    /// Plays recorded audio a second at a time, then fails as a lost device.
    struct Script(Vec<i16>);

    struct Playing(std::vec::IntoIter<i16>);

    impl Source for Script {
        fn open(&self, _: Duration) -> Result<Box<dyn Input>, Error> {
            Ok(Box::new(Playing(self.0.clone().into_iter())))
        }
    }

    impl Input for Playing {
        fn sample_rate(&self) -> u32 {
            RATE
        }

        fn read(&mut self, into: &mut Vec<i16>) -> Result<(), Error> {
            let before = into.len();
            into.extend(self.0.by_ref().take(RATE as usize));
            if into.len() == before {
                return Err(Error::Audio("fixture ended".into()));
            }
            Ok(())
        }
    }

    #[test]
    fn speech_is_dropped_not_queued_while_transcription_is_behind() {
        let mut audio = vec![10_000; RATE as usize];
        audio.extend(vec![0; 2 * RATE as usize]);
        let (full, _utterances) = mpsc::sync_channel(0);
        let (_results, transcripts) = mpsc::channel();
        let events = std::cell::RefCell::new(Vec::new());
        let options = Options {
            pause: Duration::from_millis(400),
            max_utterance: Duration::from_secs(5),
            hold: false,
        };
        let ended = capture(
            &Script(audio),
            Utterances::new(Level, options),
            &Control::default(),
            (&AtomicU64::new(1), &AtomicU64::new(0)),
            &full,
            &transcripts,
            &|event| events.borrow_mut().push(event),
        );
        assert!(matches!(ended, Err(Error::Audio(_))));
        let events = events.into_inner();
        assert!(
            matches!(
                events.as_slice(),
                [Event::Listening, Event::Heard(1), Event::Dropped(1)]
            ),
            "{events:?}"
        );
    }

    #[test]
    fn a_stopped_listener_delivers_no_transcript() {
        let replies = Replies(std::sync::Mutex::new(vec![Ok("late".into())]));
        let (queue, utterances) = mpsc::sync_channel(1);
        queue
            .send((
                1,
                Audio {
                    samples: vec![0; 10],
                    sample_rate: RATE,
                },
            ))
            .unwrap();
        drop(queue);
        let control = Control::default();
        control.cancel();
        let (results, events) = mpsc::channel();
        transcribe(&replies, &control, &utterances, &results);
        assert!(events.try_recv().is_err());
    }

    #[test]
    fn annotations_are_not_speech_but_words_are() {
        for text in [
            "[BLANK_AUDIO]",
            " (music) ",
            "*coughs*",
            "[ Silence ] (wind)",
            "...",
        ] {
            assert!(non_speech(text), "{text}");
        }
        for text in ["Yes.", "(laughs) run the tests", "deploy [staging]", "42"] {
            assert!(!non_speech(text), "{text}");
        }
    }
}
