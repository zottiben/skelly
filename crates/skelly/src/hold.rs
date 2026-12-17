//! The hold-to-talk key (`voice.listen_hold`). While this process listens, the chord is taken
//! system-wide, so it works from any app; where that is not possible (Wayland), it works while
//! a Skelly window is focused. The chord is released whenever this process stops listening.

use std::time::{Duration, Instant};

use global_hotkey::hotkey::HotKey;
use global_hotkey::{GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState};
use winit::event::ElementState;
use winit::event_loop::EventLoopProxy;
use winit::keyboard::{ModifiersState, PhysicalKey};

use crate::Wakeup;

/// Try a chord that another app holds again after this.
const RETRY: Duration = Duration::from_secs(1);
/// The Skelly window that listened before frees the chord when it sees listening moved, within
/// its owner check; until then the chord is tried often and not reported taken.
const HANDOVER: Duration = Duration::from_millis(1500);
/// How often the chord is tried during a handover.
const HANDOVER_RETRY: Duration = Duration::from_millis(100);

/// How the hold key reaches this process while it listens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reach {
    /// Held anywhere: the chord is taken system-wide, or is being freed by the Skelly window
    /// that listened before.
    Global,
    /// Held while a Skelly window is focused.
    Window,
    /// Another app holds the chord; Skelly keeps trying to take it.
    Taken,
}

/// The chord this process holds, and whether it is held down now.
#[derive(Default)]
pub(crate) struct Key {
    window_only: bool,
    manager: Option<GlobalHotKeyManager>,
    registered: Option<HotKey>,
    /// When to try the chord again after another app held it.
    taken: Option<Instant>,
    /// Until when a chord that could not be taken may still be freed by another Skelly window.
    handover: Option<Instant>,
    /// Whether the chord is reported taken by another app, after the handover.
    lost: bool,
    /// The chord in use, system-wide or in the window.
    chord: Option<String>,
    held: bool,
}

impl Key {
    /// System-wide keys cannot work here; use the window's keys instead.
    #[cfg(any(target_os = "linux", test))]
    pub(crate) fn window_only(&mut self) {
        self.window_only = true;
    }

    pub(crate) fn held(&self) -> bool {
        self.held
    }

    /// How the chord reaches this process, while it is in use.
    pub(crate) fn reach(&self) -> Option<Reach> {
        self.chord.as_ref()?;
        Some(if self.window_only {
            Reach::Window
        } else if self.lost {
            Reach::Taken
        } else {
            Reach::Global
        })
    }

    /// When a taken chord is tried again.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.taken
    }

    /// Use `chord`, or stop using any with `None`. Returns whether this released the key.
    pub(crate) fn set_chord(&mut self, chord: Option<&str>) -> bool {
        if self.chord.as_deref() == chord {
            return false;
        }
        self.unregister();
        self.taken = None;
        self.handover = None;
        self.lost = false;
        self.chord = chord.map(Into::into);
        std::mem::take(&mut self.held)
    }

    /// Take the chord in use system-wide, unless it is taken or retried too soon.
    pub(crate) fn take(&mut self, proxy: &EventLoopProxy<Wakeup>, now: Instant) {
        if self.registered.is_some() || self.window_only || self.taken.is_some_and(|at| now < at) {
            return;
        }
        if let Some(chord) = self.chord.clone() {
            self.register(&chord, proxy, now);
        }
    }

    /// A system-wide key event. Returns whether the held state changed.
    pub(crate) fn global_event(&mut self, id: u32, pressed: bool) -> bool {
        let ours = self.registered.is_some_and(|key| key.id() == id);
        ours && std::mem::replace(&mut self.held, pressed) != pressed
    }

    /// A key in this window, used only where the chord is not taken system-wide. Returns
    /// whether the held state changed, or `None` when the key is not the chord's and so may
    /// reach the terminal.
    pub(crate) fn window_key(
        &mut self,
        key: PhysicalKey,
        state: ElementState,
        mods: ModifiersState,
    ) -> Option<bool> {
        if self.reach() != Some(Reach::Window) {
            return None;
        }
        let (chord_mods, code) = crate::parse_chord(self.chord.as_deref()?)?;
        if key != PhysicalKey::Code(code) {
            return None;
        }
        match state {
            ElementState::Pressed if mods == chord_mods || self.held => {
                Some(!std::mem::replace(&mut self.held, true))
            }
            ElementState::Released if self.held => {
                self.held = false;
                Some(true)
            }
            _ => None,
        }
    }

    /// This window lost focus; a key held in it can no longer be released. Returns whether the
    /// held state changed.
    pub(crate) fn window_blurred(&mut self) -> bool {
        self.reach() == Some(Reach::Window) && std::mem::take(&mut self.held)
    }

    fn register(&mut self, chord: &str, proxy: &EventLoopProxy<Wakeup>, now: Instant) {
        if self.manager.is_none() {
            match GlobalHotKeyManager::new() {
                Ok(manager) => {
                    let proxy = proxy.clone();
                    GlobalHotKeyEvent::set_event_handler(Some(move |event: GlobalHotKeyEvent| {
                        let _ = proxy.send_event(Wakeup::HoldKey {
                            id: event.id,
                            pressed: event.state == HotKeyState::Pressed,
                        });
                    }));
                    self.manager = Some(manager);
                }
                Err(err) => {
                    tracing::warn!(%err, "system-wide keys unavailable; hold to talk in the window");
                    self.window_only = true;
                    return;
                }
            }
        }
        let Some(manager) = &self.manager else {
            return;
        };
        let result = chord
            .parse::<HotKey>()
            .map_err(|err| err.to_string())
            .and_then(|hotkey| {
                manager
                    .register(hotkey)
                    .map(|()| hotkey)
                    .map_err(|err| err.to_string())
            });
        match result {
            Ok(hotkey) => {
                tracing::info!(chord, "hold-to-talk key taken system-wide");
                self.registered = Some(hotkey);
                self.taken = None;
                self.handover = None;
                self.lost = false;
            }
            Err(err) => {
                if self.not_taken(now) {
                    tracing::warn!(chord, %err, "hold-to-talk key is held by another app");
                }
            }
        }
    }

    /// The chord could not be taken: try it again soon while another Skelly window may still
    /// free it, then report it taken and back off. Returns whether it is now reported taken.
    fn not_taken(&mut self, now: Instant) -> bool {
        let handover = *self.handover.get_or_insert(now + HANDOVER);
        if now < handover {
            self.taken = Some(now + HANDOVER_RETRY);
            return false;
        }
        self.taken = Some(now + RETRY);
        !std::mem::replace(&mut self.lost, true)
    }

    fn unregister(&mut self) {
        if let (Some(manager), Some(hotkey)) = (&self.manager, self.registered.take()) {
            if let Err(err) = manager.unregister(hotkey) {
                tracing::warn!(chord = self.chord, %err, "could not release the hold-to-talk key");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use winit::keyboard::KeyCode;

    const V: PhysicalKey = PhysicalKey::Code(KeyCode::KeyV);
    const CTRL_ALT: ModifiersState = ModifiersState::CONTROL.union(ModifiersState::ALT);

    fn window_key(chord: &str) -> Key {
        let mut key = Key::default();
        key.window_only();
        assert!(!key.set_chord(Some(chord)));
        key
    }

    #[test]
    fn the_chord_holds_until_its_key_is_released() {
        let mut key = window_key("ctrl+alt+v");
        assert_eq!(key.reach(), Some(Reach::Window));
        let press = |key: &mut Key, mods| key.window_key(V, ElementState::Pressed, mods);
        assert_eq!(press(&mut key, ModifiersState::empty()), None);
        assert_eq!(press(&mut key, ModifiersState::CONTROL), None);
        assert_eq!(press(&mut key, CTRL_ALT), Some(true));
        assert!(key.held());
        assert_eq!(
            press(&mut key, CTRL_ALT),
            Some(false),
            "a repeat is one press"
        );
        assert_eq!(
            key.window_key(
                PhysicalKey::Code(KeyCode::KeyC),
                ElementState::Pressed,
                CTRL_ALT
            ),
            None
        );
        let release = key.window_key(V, ElementState::Released, ModifiersState::empty());
        assert_eq!(release, Some(true), "modifiers may be let go first");
        assert!(!key.held());
        assert_eq!(
            key.window_key(V, ElementState::Released, ModifiersState::empty()),
            None
        );
    }

    #[test]
    fn losing_focus_or_the_chord_releases_the_key() {
        let mut key = window_key("ctrl+alt+v");
        key.window_key(V, ElementState::Pressed, CTRL_ALT);
        assert!(key.window_blurred());
        assert!(!key.held());
        assert!(!key.window_blurred());
        key.window_key(V, ElementState::Pressed, CTRL_ALT);
        assert!(
            key.set_chord(Some("ctrl+alt+b")),
            "a new chord releases the old"
        );
        assert!(!key.held());
        assert_eq!(
            key.window_key(V, ElementState::Pressed, CTRL_ALT),
            None,
            "the old chord is no longer the key"
        );
        assert!(!key.set_chord(None));
        assert_eq!(key.reach(), None);
    }

    #[test]
    fn a_system_wide_chord_ignores_window_keys_and_other_hotkeys() {
        let mut key = Key::default();
        assert_eq!(key.reach(), None);
        key.set_chord(Some("ctrl+alt+v"));
        assert_eq!(key.window_key(V, ElementState::Pressed, CTRL_ALT), None);
        assert!(!key.global_event(7, true), "not yet taken system-wide");
        assert!(!key.held());
    }

    #[test]
    fn a_chord_held_elsewhere_is_reported_taken_only_after_the_handover() {
        let mut key = Key::default();
        key.set_chord(Some("ctrl+alt+v"));
        let start = Instant::now();
        assert!(!key.not_taken(start));
        assert_eq!(key.reach(), Some(Reach::Global));
        assert_eq!(key.deadline(), Some(start + HANDOVER_RETRY));
        assert!(!key.not_taken(start + HANDOVER_RETRY * 14));
        assert_eq!(key.reach(), Some(Reach::Global));
        let end = start + HANDOVER;
        assert!(key.not_taken(end), "reported once");
        assert_eq!(key.reach(), Some(Reach::Taken));
        assert_eq!(key.deadline(), Some(end + RETRY));
        assert!(!key.not_taken(end + RETRY));
        assert_eq!(key.reach(), Some(Reach::Taken));
        key.set_chord(Some("ctrl+alt+b"));
        assert_eq!(
            key.reach(),
            Some(Reach::Global),
            "a new chord gets a new handover"
        );
        assert_eq!(key.deadline(), None);
    }
}
