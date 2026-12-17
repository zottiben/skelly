//! Listener worker tests never open a microphone or start a speech engine.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use skelly_voice::dictation::{Audio, Control, Error, Transcriber};
use skelly_voice::listen::{Event, Input, Listener, Options, Source};

const OPTIONS: Options = Options {
    pause: Duration::from_millis(800),
    max_utterance: Duration::from_secs(30),
    hold: false,
};

/// Silence until `fail_after` reads, then a device fault.
struct FixtureSource {
    opened: Arc<AtomicBool>,
    fail_after: Option<usize>,
    panic: bool,
}

struct FixtureInput {
    reads: usize,
    fail_after: Option<usize>,
    panic: bool,
}

impl Source for FixtureSource {
    fn open(&self, _: Duration) -> Result<Box<dyn Input>, Error> {
        self.opened.store(true, Ordering::Release);
        Ok(Box::new(FixtureInput {
            reads: 0,
            fail_after: self.fail_after,
            panic: self.panic,
        }))
    }
}

impl Input for FixtureInput {
    fn sample_rate(&self) -> u32 {
        48_000
    }

    fn read(&mut self, into: &mut Vec<i16>) -> Result<(), Error> {
        assert!(!self.panic, "fixture input panicked");
        self.reads += 1;
        if self.fail_after.is_some_and(|n| self.reads > n) {
            return Err(Error::Audio("Input device changed".into()));
        }
        into.extend(std::iter::repeat_n(0, 960));
        Ok(())
    }
}

struct FixtureEngine {
    configured: bool,
    invoked: Arc<AtomicUsize>,
}

impl Transcriber for FixtureEngine {
    fn validate(&self) -> Result<(), Error> {
        if self.configured {
            Ok(())
        } else {
            Err(Error::Setup("install a local model".into()))
        }
    }

    fn transcribe(&self, _: Audio, _: &Control) -> Result<String, Error> {
        self.invoked.fetch_add(1, Ordering::AcqRel);
        Ok("never reached by silence".into())
    }
}

fn source(fail_after: Option<usize>, panic: bool) -> (FixtureSource, Arc<AtomicBool>) {
    let opened = Arc::new(AtomicBool::new(false));
    (
        FixtureSource {
            opened: Arc::clone(&opened),
            fail_after,
            panic,
        },
        opened,
    )
}

fn engine(configured: bool) -> (FixtureEngine, Arc<AtomicUsize>) {
    let invoked = Arc::new(AtomicUsize::new(0));
    (
        FixtureEngine {
            configured,
            invoked: Arc::clone(&invoked),
        },
        invoked,
    )
}

fn event(listener: &Listener) -> Event {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        if let Some(event) = listener.poll() {
            return event;
        }
        assert!(
            Instant::now() < deadline,
            "listener failed to publish an event"
        );
        std::thread::sleep(Duration::from_millis(2));
    }
}

#[test]
fn setup_is_checked_before_the_input_opens() {
    let (source, opened) = source(None, false);
    let (engine, invoked) = engine(false);
    let listener = Listener::start(source, engine, OPTIONS, || {}).unwrap();
    assert!(matches!(event(&listener), Event::Stopped(Error::Setup(_))));
    assert!(!opened.load(Ordering::Acquire));
    assert_eq!(invoked.load(Ordering::Acquire), 0);
}

#[test]
fn silence_is_heard_but_never_transcribed() {
    let (source, opened) = source(None, false);
    let (engine, invoked) = engine(true);
    let listener = Listener::start(source, engine, OPTIONS, || {}).unwrap();
    listener.hear(1);
    assert!(matches!(event(&listener), Event::Listening));
    assert!(opened.load(Ordering::Acquire));
    std::thread::sleep(Duration::from_millis(300));
    assert!(listener.poll().is_none());
    listener.shutdown();
    assert_eq!(invoked.load(Ordering::Acquire), 0);
}

#[test]
fn hold_mode_hears_only_while_held() {
    let (source, _) = source(None, false);
    let (engine, invoked) = engine(true);
    let options = Options {
        hold: true,
        ..OPTIONS
    };
    let listener = Listener::start(source, engine, options, || {}).unwrap();
    listener.hear(4);
    assert!(matches!(event(&listener), Event::Listening));
    std::thread::sleep(Duration::from_millis(100));
    assert!(
        listener.poll().is_none(),
        "nothing is heard before the press"
    );
    listener.hold(true);
    listener.hold(true);
    assert!(matches!(event(&listener), Event::Heard(4)));
    listener.hold(false);
    assert!(matches!(event(&listener), Event::Ignored(4)));
    std::thread::sleep(Duration::from_millis(100));
    assert!(listener.poll().is_none(), "a repeated press is one press");
    listener.shutdown();
    assert_eq!(invoked.load(Ordering::Acquire), 0);
}

#[test]
fn device_loss_stops_listening_with_an_audio_error() {
    let (source, _) = source(Some(3), false);
    let (engine, _) = engine(true);
    let woke = Arc::new(AtomicUsize::new(0));
    let wakes = Arc::clone(&woke);
    let listener = Listener::start(source, engine, OPTIONS, move || {
        wakes.fetch_add(1, Ordering::AcqRel);
    })
    .unwrap();
    assert!(matches!(event(&listener), Event::Listening));
    assert!(matches!(event(&listener), Event::Stopped(Error::Audio(_))));
    assert_eq!(woke.load(Ordering::Acquire), 2);
}

#[test]
fn a_backend_panic_stops_listening_instead_of_hanging() {
    let (source, _) = source(None, true);
    let (engine, _) = engine(true);
    let listener = Listener::start(source, engine, OPTIONS, || {}).unwrap();
    assert!(matches!(event(&listener), Event::Listening));
    assert!(matches!(event(&listener), Event::Stopped(Error::Worker)));
}

#[test]
fn stopping_releases_the_input_without_a_stopped_event() {
    let (source, _) = source(None, false);
    let (engine, _) = engine(true);
    let listener = Listener::start(source, engine, OPTIONS, || {}).unwrap();
    assert!(matches!(event(&listener), Event::Listening));
    listener.stop();
    std::thread::sleep(Duration::from_millis(100));
    assert!(listener.poll().is_none());
}

#[test]
fn invalid_boundaries_are_refused() {
    for options in [
        Options {
            pause: Duration::from_millis(50),
            ..OPTIONS
        },
        Options {
            max_utterance: Duration::from_mins(10),
            ..OPTIONS
        },
    ] {
        let (source, _) = source(None, false);
        let (engine, _) = engine(true);
        assert!(matches!(
            Listener::start(source, engine, options, || {}),
            Err(Error::Invalid(_))
        ));
    }
}
