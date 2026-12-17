//! `skelly-config` - Skelly's single source of truth.
//!
//! `~/.config/skelly/config.toml` owns every setting; the UI is a *view* over it
//! (AGENTS.md Hard rule 1). This crate loads that file into a typed [`Config`],
//! validates it, and can serialize it back so the settings view round-trips
//! exactly one key per control. Every field carries a spec-accurate default, so
//! Skelly is usable with zero configuration and a partial file only overrides what
//! it names.
//!
//! This crate is a leaf: it has no dependency on rendering, the terminal, or the
//! window, so it stays pure and fast to test.

#![doc(test(attr(deny(warnings))))]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Anything that can go wrong loading or validating a [`Config`].
#[derive(Debug, Error)]
pub enum ConfigError {
    /// The file could not be read from disk.
    #[error("reading config at {path}")]
    Read {
        /// The path we tried to read.
        path: PathBuf,
        /// The underlying I/O error.
        #[source]
        source: std::io::Error,
    },
    /// The file was not valid TOML, or did not match the schema.
    #[error("parsing config")]
    Parse(#[from] toml::de::Error),
    /// A value parsed but fell outside its allowed range. Names the offending key.
    #[error("invalid config: {0}")]
    Invalid(String),
    /// The config could not be serialized back to TOML.
    #[error("serializing config")]
    Serialize(#[from] toml::ser::Error),
    /// The file could not be written to disk.
    #[error("writing config to {path}")]
    Write {
        /// The path we tried to write.
        path: PathBuf,
        /// The underlying I/O error.
        #[source]
        source: std::io::Error,
    },
}

/// The complete Skelly configuration - one field per `config.toml` key.
///
/// Sections mirror the design guide's schema exactly. Deserializing is lenient:
/// missing sections and missing keys fall back to their spec defaults.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Config {
    /// `[appearance]` - theme, fonts, cursor, window compositing.
    pub appearance: Appearance,
    /// `[sidebar]` - the vertical tab sidebar.
    pub sidebar: Sidebar,
    /// `[tabs]` - tab titling behavior.
    pub tabs: Tabs,
    /// `[panes]` - the tiling pane tree.
    pub panes: Panes,
    /// `[session]` - timeline, persistence, non-destructive rewind.
    pub session: Session,
    /// `[git]` - git diff presentation.
    pub git: Git,
    /// `[shell]` - the shell program launched in each pane (the guide's "Shell & env").
    pub shell: Shell,
    /// `[voice]` - opt-in local speech and Pi integration.
    pub voice: Voice,
    /// `[keys]` - user keybinding overrides, `chord -> action`. Merged over the
    /// built-in bindings; empty by default (built-ins live in the binding registry).
    pub keys: BTreeMap<String, String>,
}

/// `[voice]` - all speech processing is local; the bridge does not enable the microphone.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Voice {
    /// Enable the Pi bridge for new panes. Disabling revokes existing bridges immediately.
    pub enabled: bool,
    /// Local whisper.cpp executable (one path, not a shell command).
    pub whisper_program: String,
    /// Path to an explicitly installed whisper.cpp ggml model; empty means not configured.
    pub model_path: String,
    /// Whisper language code, or "auto".
    pub language: String,
    /// Toggle recording with this modified letter chord; empty disables the shortcut.
    pub dictation_shortcut: String,
    /// Maximum recording duration, in seconds (5..=120).
    pub max_recording_seconds: u16,
    /// Toggle recording/submitting a spoken turn; distinct from editable dictation.
    pub turn_shortcut: String,
    /// Speak new settled replies only inside an explicitly armed voice conversation.
    pub spoken_replies: bool,
    /// Installed local voice name; empty uses the system default.
    pub speech_voice: String,
    /// Speech rate in words per minute (80..=400).
    pub speech_rate: u16,
    /// Explicit delivery policy, captured before each spoken turn.
    pub busy_delivery: VoiceDelivery,
    /// Listen hands-free: speech becomes spoken turns for the viewed pane's Pi, also while
    /// Skelly is in the background, until listening is turned off.
    pub listen: bool,
    /// Silence that ends a hands-free utterance, in milliseconds (500..=5000).
    pub listen_pause_ms: u16,
    /// Hold to talk while listening: speech is heard only while this chord is held, and the
    /// release sends it. It is taken system-wide while Skelly listens, so it needs Ctrl or
    /// Cmd. Empty hears all speech.
    pub listen_hold: String,
}

/// Busy-agent policy for spoken turns. Ordinary dictation never submits.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum VoiceDelivery {
    /// Refuse a turn if Pi is busy (default).
    #[default]
    Idle,
    /// Steer at Pi\'s next supported boundary, without cancelling tools.
    Steer,
    /// Queue after the current run.
    FollowUp,
}

impl Default for Voice {
    fn default() -> Self {
        Self {
            enabled: false,
            whisper_program: "whisper-cli".into(),
            model_path: String::new(),
            language: "en".into(),
            dictation_shortcut: "ctrl+shift+d".into(),
            max_recording_seconds: 60,
            turn_shortcut: "ctrl+alt+shift+v".into(),
            spoken_replies: true,
            speech_voice: String::new(),
            speech_rate: 180,
            busy_delivery: VoiceDelivery::Idle,
            listen: false,
            listen_pause_ms: 1500,
            listen_hold: String::new(),
        }
    }
}

/// Whether a voice shortcut is empty (disabled) or a modified ASCII letter chord.
/// Control/Alt/Super is required; clipboard chords remain reserved on both platforms.
#[must_use]
pub fn valid_voice_shortcut(spec: &str) -> bool {
    spec.is_empty()
        || voice_chord(spec).is_some_and(|(mods, key)| {
            let clipboard = matches!(key, b'c' | b'v')
            && mods & 2 == 0 // Alt is not part of either clipboard spelling.
            && (mods & 8 != 0 || mods == 5); // Super, or Ctrl+Shift.
            !clipboard
        })
}

fn voice_chord(spec: &str) -> Option<(u8, u8)> {
    let parts: Vec<_> = spec.split('+').map(str::trim).collect();
    let (key, modifiers) = parts.split_last()?;
    if key.len() != 1 || !key.as_bytes()[0].is_ascii_alphabetic() {
        return None;
    }
    let bits = modifiers.iter().try_fold(0_u8, |bits, part| {
        let bit = match part.to_ascii_lowercase().as_str() {
            "ctrl" => 1,
            "alt" => 2,
            "shift" => 4,
            "cmd" | "super" => 8,
            _ => return None,
        };
        Some(bits | bit)
    })?;
    (bits & 0b1011 != 0).then_some((bits, key.as_bytes()[0].to_ascii_lowercase()))
}

/// `[appearance]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Appearance {
    /// Active UI + ANSI theme name (e.g. `ossein-dark`, `kanagawa`).
    pub theme: String,
    /// Terminal cell font. Any installed monospace; Nerd Fonts are first-class.
    pub font_family: String,
    /// Ordered fallback chain for glyphs the primary font lacks.
    pub font_fallback: Vec<String>,
    /// Cell font size in px. Valid range 8..=32.
    pub font_size: u16,
    /// Cell line height multiplier. Valid range 0.8..=3.0.
    pub line_height: f32,
    /// Enable programming ligatures in the cell grid.
    pub ligatures: bool,
    /// Cursor shape.
    pub cursor: CursorStyle,
    /// Render bold text using the bright ANSI colors.
    pub bold_is_bright: bool,
    /// Background blur radius (0 disables). Valid range 0..=100.
    pub bg_blur: u8,
    /// Window opacity. Valid range 0.0..=1.0.
    pub opacity: f32,
    /// Show the per-pane status line (design §08 #9 / §10.6 "Show pane status line").
    pub show_status_line: bool,
}

/// Cursor shape for the focused pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum CursorStyle {
    /// A full cell block (default).
    #[default]
    Block,
    /// A thin vertical bar.
    Bar,
    /// A thin underline.
    Underline,
}

/// `[sidebar]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Sidebar {
    /// Full-panel sidebar width in px (valid range 180..=360, the guide's dims). The slim icon
    /// rail is a fixed 56px selected by `mode = "autohide"`; dragging the panel narrower than
    /// 180 snaps to the rail rather than storing a narrow `width`.
    pub width: u16,
    /// Show the pinned-tab grid.
    pub show_pinned: bool,
    /// Sidebar display mode.
    pub mode: SidebarMode,
}

/// How the sidebar presents itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum SidebarMode {
    /// Always visible at full width (default).
    #[default]
    Fixed,
    /// Collapses to the icon rail until hovered.
    Autohide,
    /// Fully hidden until recalled.
    Hidden,
}

/// `[tabs]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Tabs {
    /// What a tab is titled by.
    pub title: TabTitle,
    /// Re-title as the working directory changes, unless manually renamed. Governs a title by
    /// directory name only: a branch title always follows the checked-out branch.
    pub follow_cwd: bool,
}

/// Source of a tab's title.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum TabTitle {
    /// The current working directory name (default).
    #[default]
    Cwd,
    /// The running command.
    Command,
    /// A user-set custom name.
    Custom,
    /// The git branch checked out where the focused pane is; the directory name outside a
    /// repository or on a detached HEAD.
    Branch,
}

/// `[panes]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Panes {
    /// New panes inherit the focused pane's working directory.
    pub split_inherits_cwd: bool,
}

/// `[session]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Session {
    /// Record the session timeline.
    pub timeline: bool,
    /// Restore tabs + pinned layout on launch (layout only).
    pub persist: bool,
    /// Allow the timeline to rewind the working tree, which it does through Skelly's own
    /// shadow object store - never the repository's `.git`, so HEAD and refs are untouched
    /// (Hard rule 3, ADR-0008) and the state a rewind replaces is always restorable. Off
    /// means the timeline is a log Skelly will not act on: selecting a moment shows it but
    /// changes no files.
    pub shadow_worktree: bool,
}

/// `[git]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Git {
    /// Diff layout.
    pub diff_view: DiffView,
    /// What the git dock reviews the working tree against.
    pub diff_against: DiffAgainst,
}

/// `[shell]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Shell {
    /// The shell program to launch as a login shell (e.g. `zsh`, `bash`, `fish`). Empty = the
    /// system login shell (`$SHELL`, else `/bin/bash`), which is what first-run "Skip" accepts.
    pub program: String,
}

/// Git diff layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DiffView {
    /// A single unified column (default).
    #[default]
    Unified,
    /// Side-by-side old/new.
    Split,
}

/// What the git dock reviews the working tree against.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum DiffAgainst {
    /// `HEAD`: the changes not committed yet (default).
    #[default]
    Head,
    /// Where the branch left its base branch: everything the branch changed, committed or not.
    Branch,
}

impl Default for Appearance {
    fn default() -> Self {
        Self {
            theme: "ossein-dark".to_owned(),
            font_family: "JetBrainsMono Nerd Font".to_owned(),
            font_fallback: vec![
                "Symbols Nerd Font".to_owned(),
                "Noto Color Emoji".to_owned(),
            ],
            font_size: 14,
            line_height: 1.2,
            ligatures: true,
            cursor: CursorStyle::Block,
            bold_is_bright: true,
            bg_blur: 18,
            opacity: 0.98,
            show_status_line: true,
        }
    }
}

impl Default for Sidebar {
    fn default() -> Self {
        Self {
            width: 240,
            show_pinned: true,
            mode: SidebarMode::Fixed,
        }
    }
}

impl Default for Tabs {
    fn default() -> Self {
        Self {
            title: TabTitle::Cwd,
            follow_cwd: true,
        }
    }
}

impl Default for Panes {
    fn default() -> Self {
        Self {
            split_inherits_cwd: true,
        }
    }
}

impl Default for Session {
    fn default() -> Self {
        Self {
            timeline: true,
            persist: true,
            shadow_worktree: true,
        }
    }
}

impl Default for Git {
    fn default() -> Self {
        Self {
            diff_view: DiffView::Unified,
            diff_against: DiffAgainst::Head,
        }
    }
}

impl Config {
    /// Parse a config from a TOML string and validate it.
    ///
    /// # Errors
    /// Returns [`ConfigError::Parse`] if the string is not valid TOML matching the
    /// schema, or [`ConfigError::Invalid`] if a value is out of range.
    pub fn from_toml_str(s: &str) -> Result<Self, ConfigError> {
        let config: Self = toml::from_str(s)?;
        config.validate()?;
        Ok(config)
    }

    /// Load and validate the config from a specific path.
    ///
    /// # Errors
    /// Returns [`ConfigError::Read`] if the file cannot be read, or the same errors
    /// as [`Config::from_toml_str`] for a malformed or invalid file.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        let text = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Self::from_toml_str(&text)
    }

    /// Load from the default path if it exists, otherwise return validated defaults.
    ///
    /// This is the launch path: a fresh install with no file gets spec defaults
    /// ("usable with zero configuration"), a partial file overrides only what it
    /// names.
    ///
    /// # Errors
    /// Returns an error only when a file *exists* at the default path but is
    /// unreadable, malformed, or invalid. A missing file is not an error.
    pub fn load_default() -> Result<Self, ConfigError> {
        match Self::default_path() {
            Some(path) if path.exists() => Self::load(&path),
            _ => Ok(Self::default()),
        }
    }

    /// Whether this is a first run: no config file exists yet at the default path. The
    /// binary shows the first-run onboarding (design §10.1) when true; writing the config
    /// (its Skip/Start both `save_default`) clears it for next launch. A path that cannot
    /// be resolved (no `HOME`/`XDG_CONFIG_HOME`) is treated as not-first-run (no place to
    /// persist a choice, so onboarding would recur every launch).
    #[must_use]
    pub fn is_first_run() -> bool {
        Self::default_path().is_some_and(|p| !p.exists())
    }

    /// The default config path: `$XDG_CONFIG_HOME/skelly/config.toml`, falling back
    /// to `$HOME/.config/skelly/config.toml`. `None` if neither var is set.
    #[must_use]
    pub fn default_path() -> Option<PathBuf> {
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME") {
            if !xdg.is_empty() {
                return Some(PathBuf::from(xdg).join("skelly").join("config.toml"));
            }
        }
        let home = std::env::var_os("HOME")?;
        Some(
            PathBuf::from(home)
                .join(".config")
                .join("skelly")
                .join("config.toml"),
        )
    }

    /// Serialize back to TOML - the write side of the settings-view round-trip.
    ///
    /// # Errors
    /// Returns [`toml::ser::Error`] only if a value cannot be represented as TOML,
    /// which the typed schema makes unreachable in practice.
    pub fn to_toml_string(&self) -> Result<String, toml::ser::Error> {
        toml::to_string_pretty(self)
    }

    /// Validate, serialize, and write the config to `path`, creating parent
    /// directories as needed. The write is atomic: it lands in a sibling temp file
    /// that is renamed over `path`, so a crash mid-write never truncates the real
    /// config. This is the settings view's persistence path - every control edit
    /// writes the whole file back (the file stays the single source of truth, Hard
    /// rule 1).
    ///
    /// # Errors
    /// Returns [`ConfigError::Invalid`] if the config is out of range,
    /// [`ConfigError::Serialize`] if it cannot be encoded, or [`ConfigError::Write`]
    /// on any I/O failure.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        self.validate()?;
        let text = self.to_toml_string()?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|source| ConfigError::Write {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let tmp = path.with_extension("toml.tmp");
        std::fs::write(&tmp, text.as_bytes()).map_err(|source| ConfigError::Write {
            path: tmp.clone(),
            source,
        })?;
        std::fs::rename(&tmp, path).map_err(|source| ConfigError::Write {
            path: path.to_path_buf(),
            source,
        })
    }

    /// Save to the default config path ([`Config::default_path`]), the launch path's
    /// mirror of [`Config::load_default`].
    ///
    /// # Errors
    /// Returns [`ConfigError::Invalid`] if no default path resolves (neither
    /// `XDG_CONFIG_HOME` nor `HOME` is set) or the same errors as [`Config::save`].
    pub fn save_default(&self) -> Result<(), ConfigError> {
        let path = Self::default_path().ok_or_else(|| {
            ConfigError::Invalid("no config path (neither XDG_CONFIG_HOME nor HOME is set)".into())
        })?;
        self.save(&path)
    }

    /// Check every value is within its allowed range.
    ///
    /// # Errors
    /// Returns [`ConfigError::Invalid`] naming the first offending key.
    pub fn validate(&self) -> Result<(), ConfigError> {
        let invalid = |msg: String| Err(ConfigError::Invalid(msg));

        if !(8..=32).contains(&self.appearance.font_size) {
            return invalid(format!(
                "appearance.font_size = {} (must be 8..=32)",
                self.appearance.font_size
            ));
        }
        if !(0.8..=3.0).contains(&self.appearance.line_height) {
            return invalid(format!(
                "appearance.line_height = {} (must be 0.8..=3.0)",
                self.appearance.line_height
            ));
        }
        if self.appearance.bg_blur > 100 {
            return invalid(format!(
                "appearance.bg_blur = {} (must be 0..=100)",
                self.appearance.bg_blur
            ));
        }
        if !(0.0..=1.0).contains(&self.appearance.opacity) {
            return invalid(format!(
                "appearance.opacity = {} (must be 0.0..=1.0)",
                self.appearance.opacity
            ));
        }
        if !(180..=360).contains(&self.sidebar.width) {
            return invalid(format!(
                "sidebar.width = {} (must be 180..=360)",
                self.sidebar.width
            ));
        }
        if self.voice.whisper_program.trim().is_empty()
            || [&self.voice.whisper_program, &self.voice.model_path]
                .iter()
                .any(|s| s.len() > 4096 || s.chars().any(char::is_control))
        {
            return invalid(
                "voice paths must be bounded paths, with a non-empty whisper_program".into(),
            );
        }
        if self.voice.language != "auto"
            && (!(2..=3).contains(&self.voice.language.len())
                || !self.voice.language.bytes().all(|b| b.is_ascii_lowercase()))
        {
            return invalid("voice.language must be a lowercase language code or auto".into());
        }
        if !valid_voice_shortcut(&self.voice.turn_shortcut) {
            return invalid(
                "voice.turn_shortcut must be a modified letter chord (not copy/paste), or empty"
                    .into(),
            );
        }
        if !self.voice.turn_shortcut.is_empty()
            && voice_chord(&self.voice.turn_shortcut) == voice_chord(&self.voice.dictation_shortcut)
        {
            return invalid("voice turn and dictation shortcuts must be distinct".into());
        }
        if self.voice.speech_voice.len() > 128
            || self.voice.speech_voice.chars().any(char::is_control)
            || !(80..=400).contains(&self.voice.speech_rate)
        {
            return invalid(
                "voice speech voice must be bounded text; speech_rate must be 80..=400".into(),
            );
        }
        if !valid_voice_shortcut(&self.voice.dictation_shortcut) {
            return invalid(
                "voice.dictation_shortcut must be a modified letter chord (not copy/paste), or empty".into(),
            );
        }
        if !(5..=120).contains(&self.voice.max_recording_seconds) {
            return invalid("voice.max_recording_seconds must be 5..=120".into());
        }
        if !(500..=5000).contains(&self.voice.listen_pause_ms) {
            return invalid("voice.listen_pause_ms must be 500..=5000".into());
        }
        let hold = &self.voice.listen_hold;
        if !hold.is_empty()
            && (!valid_voice_shortcut(hold)
                || voice_chord(hold).is_some_and(|(mods, _)| mods & 0b1001 == 0)
                || [&self.voice.dictation_shortcut, &self.voice.turn_shortcut]
                    .iter()
                    .any(|other| voice_chord(other) == voice_chord(hold)))
        {
            return invalid(
                "voice.listen_hold must be a letter chord with ctrl or cmd, distinct from the \
                 other voice shortcuts (not copy/paste), or empty"
                    .into(),
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_spec() {
        let c = Config::default();
        assert_eq!(c.appearance.theme, "ossein-dark");
        assert_eq!(c.appearance.font_family, "JetBrainsMono Nerd Font");
        assert_eq!(c.appearance.font_size, 14);
        assert_eq!(c.appearance.cursor, CursorStyle::Block);
        assert!(c.appearance.bold_is_bright);
        assert_eq!(c.appearance.bg_blur, 18);
        assert_eq!(c.sidebar.width, 240);
        assert_eq!(c.sidebar.mode, SidebarMode::Fixed);
        assert_eq!(c.tabs.title, TabTitle::Cwd);
        assert!(c.panes.split_inherits_cwd);
        assert!(c.session.shadow_worktree);
        assert_eq!(c.git.diff_view, DiffView::Unified);
        assert_eq!(c.git.diff_against, DiffAgainst::Head);
    }

    #[test]
    fn the_git_dock_scope_round_trips() {
        let config = Config::from_toml_str("[git]\ndiff_against = \"branch\"\n").unwrap();
        assert_eq!(config.git.diff_against, DiffAgainst::Branch);
        assert_eq!(
            config.git.diff_view,
            DiffView::Unified,
            "a missing key defaults"
        );
        assert_eq!(
            Config::from_toml_str(&config.to_toml_string().unwrap()).unwrap(),
            config
        );
    }

    #[test]
    fn every_tab_title_source_round_trips() {
        for (text, source) in [
            ("custom", TabTitle::Custom),
            ("branch", TabTitle::Branch),
            ("cwd", TabTitle::Cwd),
            ("command", TabTitle::Command),
        ] {
            let config = Config::from_toml_str(&format!("[tabs]\ntitle = \"{text}\"\n")).unwrap();
            assert_eq!(config.tabs.title, source);
            assert!(config.tabs.follow_cwd, "a missing key defaults");
            assert_eq!(
                Config::from_toml_str(&config.to_toml_string().unwrap()).unwrap(),
                config
            );
        }
    }

    #[test]
    fn retired_pane_keys_still_load_and_are_dropped_on_save() {
        let text = "[panes]\nmax = 12\nleader = \"ctrl+a\"\nsplit_inherits_cwd = false\n";
        let config = Config::from_toml_str(text).expect("an upgraded config still loads");
        assert!(!config.panes.split_inherits_cwd);
        let saved: toml::Value =
            toml::from_str(&config.to_toml_string().expect("serialize config")).unwrap();
        let panes = saved["panes"].as_table().expect("a [panes] table");
        assert_eq!(panes.keys().collect::<Vec<_>>(), ["split_inherits_cwd"]);
    }

    #[test]
    fn voice_setup_defaults_and_validation() {
        let mut c = Config::default();
        assert!(!c.voice.enabled);
        assert!(c.voice.model_path.is_empty());
        assert_eq!(c.voice.whisper_program, "whisper-cli");
        assert_eq!(c.voice.language, "en");
        for shortcut in ["", "ctrl+shift+d", "ALT+x", "cmd+d"] {
            assert!(valid_voice_shortcut(shortcut));
        }
        for shortcut in ["d", "shift+d", "ctrl+enter", "ctrl+x+d", "ctrl+", "nope+d"] {
            assert!(!valid_voice_shortcut(shortcut));
        }
        c.voice.max_recording_seconds = 121;
        assert!(c.validate().is_err());
        c.voice.max_recording_seconds = 60;
        c.voice.language = "--file".into();
        assert!(c.validate().is_err());
        c.voice.language = "auto".into();
        c.voice.model_path = "/tmp/with spaces/model.bin".into();
        assert!(c.validate().is_ok());
        assert_eq!(
            Config::from_toml_str(&c.to_toml_string().unwrap()).unwrap(),
            c
        );
    }

    #[test]
    fn speech_settings_round_trip_and_enforce_limits() {
        let mut config = Config::from_toml_str(
            "[voice]\nturn_shortcut = ''\nspoken_replies = false\nbusy_delivery = 'follow_up'\nspeech_voice = 'installed voice'\nspeech_rate = 200"
        ).unwrap();
        assert_eq!(config.voice.busy_delivery, VoiceDelivery::FollowUp);
        assert!(!config.voice.spoken_replies);
        assert_eq!(
            Config::from_toml_str(&config.to_toml_string().unwrap()).unwrap(),
            config
        );
        for rate in [79, 401] {
            config.voice.speech_rate = rate;
            assert!(config.validate().is_err());
        }
        config.voice.speech_rate = 180;
        config.voice.speech_voice = "invalid\nvoice".into();
        assert!(config.validate().is_err());
        assert_eq!(Voice::default().busy_delivery, VoiceDelivery::Idle);
        assert!(Voice::default().spoken_replies);
    }

    #[test]
    fn voice_defaults_and_custom_chords_leave_clipboard_reserved() {
        let mut config = Config::default();
        assert_ne!(config.voice.turn_shortcut, "ctrl+shift+v");
        for chord in ["ctrl+shift+c", "SHIFT+CTRL+V", "cmd+v", "super+shift+c"] {
            config.voice.turn_shortcut = chord.into();
            assert!(
                config.validate().is_err(),
                "clipboard chord {chord} cannot record/send"
            );
            config.voice.turn_shortcut = String::new();
            config.voice.dictation_shortcut = chord.into();
            assert!(
                config.validate().is_err(),
                "clipboard chord {chord} cannot record"
            );
        }
    }

    #[test]
    fn dictation_and_submission_cannot_share_a_chord() {
        let mut config = Config::default();
        config.voice.turn_shortcut = "SHIFT+CTRL+D".into();
        assert!(
            config.validate().is_err(),
            "a dictation chord must never ambiguously submit"
        );
        config.voice.turn_shortcut = "super+d".into();
        config.voice.dictation_shortcut = "cmd+d".into();
        assert!(
            config.validate().is_err(),
            "modifier aliases are the same chord"
        );
        config.voice.turn_shortcut = String::new();
        assert!(config.validate().is_ok());
    }

    #[test]
    fn defaults_are_valid() {
        Config::default()
            .validate()
            .expect("spec defaults must validate");
    }

    #[test]
    fn round_trips_through_toml() {
        let original = Config::default();
        let text = original.to_toml_string().expect("serialize");
        let parsed = Config::from_toml_str(&text).expect("reparse");
        assert_eq!(original, parsed);
    }

    #[test]
    fn shell_program_maps_to_a_config_key() {
        // The first-run onboarding / "Shell & env" settings map 1:1 to `[shell] program`.
        assert_eq!(
            Config::default().shell.program,
            "",
            "empty = the login shell"
        );
        let c = Config::from_toml_str("[shell]\nprogram = \"zsh\"\n").expect("parse");
        assert_eq!(c.shell.program, "zsh");
        // It round-trips (the settings write path, Hard rule 1).
        let text = c.to_toml_string().expect("serialize");
        assert_eq!(
            Config::from_toml_str(&text).expect("reparse").shell.program,
            "zsh"
        );
    }

    #[test]
    fn hold_to_talk_is_opt_in_and_needs_ctrl_or_cmd() {
        assert!(Voice::default().listen_hold.is_empty());
        let config = Config::from_toml_str("[voice]\nlisten_hold = \"ctrl+alt+v\"\n").unwrap();
        assert_eq!(config.voice.listen_hold, "ctrl+alt+v");
        for hold in ["cmd+shift+h", "CTRL+t"] {
            let mut config = Config::default();
            config.voice.listen_hold = hold.into();
            assert!(config.validate().is_ok(), "{hold}");
        }
        // Option-only chords cannot be taken system-wide on macOS 15 and later; the others
        // are copy/paste, a duplicate of a voice shortcut, or not a chord at all.
        for hold in [
            "alt+v",
            "alt+shift+v",
            "ctrl+shift+v",
            "ctrl+shift+d",
            "CTRL+ALT+SHIFT+V",
            "ctrl+space",
            "v",
        ] {
            let mut config = Config::default();
            config.voice.listen_hold = hold.into();
            assert!(config.validate().is_err(), "{hold}");
        }
    }

    #[test]
    fn listening_is_opt_in_with_a_bounded_pause() {
        let voice = Voice::default();
        assert!(!voice.listen);
        assert_eq!(voice.listen_pause_ms, 1500);
        let mut config =
            Config::from_toml_str("[voice]\nlisten = true\nlisten_pause_ms = 900\n").unwrap();
        assert!(config.voice.listen);
        assert_eq!(
            Config::from_toml_str(&config.to_toml_string().unwrap()).unwrap(),
            config
        );
        for pause in [499, 5001] {
            config.voice.listen_pause_ms = pause;
            assert!(config.validate().is_err());
        }
    }

    #[test]
    fn voice_is_opt_in_and_round_trips() {
        assert!(!Config::default().voice.enabled);
        assert!(!Config::from_toml_str("").unwrap().voice.enabled);
        let config = Config::from_toml_str("[voice]\nenabled = true\n").unwrap();
        assert!(config.voice.enabled);
        assert_eq!(
            Config::from_toml_str(&config.to_toml_string().unwrap()).unwrap(),
            config
        );
    }

    #[test]
    fn parses_the_design_guide_sample() {
        // The exact snippet from the design guide's handoff section.
        let text = r#"
            [appearance]
            theme = "ossein-dark"
            font_family = "JetBrainsMono Nerd Font"
            font_fallback = ["Symbols Nerd Font", "Noto Color Emoji"]
            font_size = 14
            line_height = 1.2
            ligatures = true
            cursor = "block"
            bold_is_bright = true
            bg_blur = 18
            opacity = 0.98

            [sidebar]
            width = 240
            show_pinned = true
            mode = "fixed"

            [panes]
            max = 8
            leader = "ctrl+a"
            split_inherits_cwd = true

            [keys]
            "cmd+k" = "palette.open"
            "alt+bar" = "pane.split_right"
            "alt+minus" = "pane.split_down"
        "#;
        let c = Config::from_toml_str(text).expect("design sample must parse");
        assert_eq!(c.appearance.cursor, CursorStyle::Block);
        assert!(c.panes.split_inherits_cwd);
        assert_eq!(
            c.keys.get("cmd+k").map(String::as_str),
            Some("palette.open")
        );
    }

    #[test]
    fn partial_config_only_overrides_named_keys() {
        // A file that sets a single key must leave every other field at its default.
        let c = Config::from_toml_str("[appearance]\nfont_size = 18\n").expect("parse");
        assert_eq!(c.appearance.font_size, 18);
        assert_eq!(c.appearance.theme, "ossein-dark"); // untouched default
        assert_eq!(c.sidebar.width, 240); // untouched default
    }

    #[test]
    fn rejects_font_size_out_of_range() {
        let err = Config::from_toml_str("[appearance]\nfont_size = 200\n").unwrap_err();
        assert!(matches!(err, ConfigError::Invalid(msg) if msg.contains("font_size")));
    }

    #[test]
    fn rejects_malformed_toml() {
        let err = Config::from_toml_str("this is not = = toml").unwrap_err();
        assert!(matches!(err, ConfigError::Parse(_)));
    }

    #[test]
    fn save_then_load_round_trips_through_a_file() {
        // Write a non-default config to a temp path and read it straight back.
        let mut original = Config::default();
        original.appearance.font_size = 18;
        original.appearance.theme = "ossein-light".to_owned();
        original.sidebar.mode = SidebarMode::Hidden;

        let dir = std::env::temp_dir().join(format!("skelly-cfg-{}", std::process::id()));
        let path = dir.join("nested").join("config.toml");
        original.save(&path).expect("save creates dirs and writes");

        let reloaded = Config::load(&path).expect("reload the saved file");
        assert_eq!(original, reloaded);

        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn save_leaves_no_temp_file_behind() {
        let dir = std::env::temp_dir().join(format!("skelly-cfg-tmp-{}", std::process::id()));
        let path = dir.join("config.toml");
        Config::default().save(&path).expect("save");
        assert!(path.exists(), "the real config exists");
        assert!(
            !path.with_extension("toml.tmp").exists(),
            "the atomic temp file is renamed away, never left behind"
        );
        std::fs::remove_dir_all(&dir).ok();
    }
}
