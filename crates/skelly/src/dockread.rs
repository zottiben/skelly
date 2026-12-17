//! The git dock's reader: the one thread that reads a repository for the dock when the dock
//! moves to it (a tab switch, a `cd` into another repo, opening the dock) or to another review.
//! In a large repository that read takes git a second or more, which must never hold up a frame
//! (design principle 04: never block input).

use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use skelly_session::review::Scope;

use crate::gitdock::Reading;

/// A read the dock asked for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Request {
    /// The repository's root.
    pub(crate) root: PathBuf,
    /// The review to read.
    pub(crate) scope: Scope,
    /// The UI's git generation when it asked: a reading from before a change the UI made to the
    /// repository describes a state that no longer exists.
    pub(crate) generation: u64,
}

/// A finished read.
#[derive(Debug)]
pub(crate) struct Done {
    /// The read it answers.
    pub(crate) request: Request,
    /// The reading, or why git could not read the repository.
    pub(crate) reading: Result<Reading, String>,
    /// How long the read took.
    pub(crate) took: Duration,
}

/// The reader. [`request`](Self::request) returns at once; the worker reads only the newest
/// request (switching through several tabs reads where the user stopped, not every tab on the
/// way) and hands each finished read to `report`.
pub(crate) struct DockReader {
    requests: Sender<Request>,
}

impl DockReader {
    /// Start the worker, reading with `read` and reporting to `report`.
    pub(crate) fn spawn(
        read: impl Fn(&Path, Scope) -> Result<Reading, String> + Send + 'static,
        report: impl Fn(Done) + Send + 'static,
    ) -> Self {
        let (requests, inbox) = mpsc::channel();
        std::thread::spawn(move || run(&inbox, &read, &report));
        Self { requests }
    }

    /// Ask for `request` to be read. Never waits.
    pub(crate) fn request(&self, request: Request) {
        let _ = self.requests.send(request);
    }
}

/// The worker loop: read the newest request until the UI hangs up.
fn run(
    inbox: &Receiver<Request>,
    read: &dyn Fn(&Path, Scope) -> Result<Reading, String>,
    report: &dyn Fn(Done),
) {
    while let Ok(first) = inbox.recv() {
        let request = inbox.try_iter().last().unwrap_or(first);
        let start = Instant::now();
        let reading = read(&request.root, request.scope);
        report(Done {
            request,
            reading,
            took: start.elapsed(),
        });
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};

    use super::*;

    fn request(root: &str) -> Request {
        Request {
            root: PathBuf::from(root),
            scope: Scope::Branch,
            generation: 3,
        }
    }

    #[test]
    fn reads_only_the_newest_request_and_reports_it() {
        let (gate_tx, gate) = mpsc::channel::<()>();
        let gate = Mutex::new(gate);
        let read_roots = Arc::new(Mutex::new(Vec::new()));
        let (done_tx, done) = mpsc::channel();
        let reads = Arc::clone(&read_roots);
        let reader = DockReader::spawn(
            move |root, scope| {
                reads.lock().unwrap().push(root.to_path_buf());
                gate.lock().unwrap().recv().unwrap();
                Ok(Reading {
                    root: root.to_path_buf(),
                    base: crate::gitdock::Base {
                        scope,
                        ..Default::default()
                    },
                    ..Default::default()
                })
            },
            move |finished| done_tx.send(finished).unwrap(),
        );
        reader.request(request("/a"));
        while read_roots.lock().unwrap().is_empty() {
            std::thread::yield_now();
        }
        // While /a is being read, the user switches on through /b to /c.
        reader.request(request("/b"));
        reader.request(request("/c"));
        gate_tx.send(()).unwrap();
        gate_tx.send(()).unwrap();
        let first = done.recv().unwrap();
        let second = done.recv().unwrap();
        assert_eq!(first.request, request("/a"));
        assert_eq!(second.request, request("/c"), "/b was passed over");
        let reading = second.reading.unwrap();
        assert_eq!(reading.root, PathBuf::from("/c"));
        assert_eq!(reading.base.scope, Scope::Branch);
        assert_eq!(
            *read_roots.lock().unwrap(),
            [PathBuf::from("/a"), PathBuf::from("/c")]
        );
    }

    #[test]
    fn a_failed_read_is_reported_with_why() {
        let (done_tx, done) = mpsc::channel();
        let reader = DockReader::spawn(
            |_, _| Err("git: not a repository".to_owned()),
            move |finished| done_tx.send(finished).unwrap(),
        );
        reader.request(request("/gone"));
        let finished = done.recv().unwrap();
        assert_eq!(finished.request, request("/gone"));
        assert_eq!(finished.reading.unwrap_err(), "git: not a repository");
    }
}
