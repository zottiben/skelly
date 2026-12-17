//! `skelly` - the binary: window, event loop, and the wiring that binds the library
//! crates together.
//!
//! M1c completed the walking skeleton (one shell, one pane). M3 wires the pane tree
//! (`skelly-pane`) into the window: a live terminal (`skelly-term`) per pane, the
//! renderer (`skelly-render`) drawing each pane at its computed rectangle with a
//! divider and a focused-pane ring, input routed to the focused pane, and the
//! open (`⌘K`) / focus / zoom / close keybindings. The reader thread of each
//! shell wakes the event loop via an `EventLoopProxy` so we repaint only on new
//! output. Errors are contextualized here with `anyhow`; `wgpu`/`alacritty` types
//! never leak up.

mod agents;
mod basepicker;
#[cfg(test)]
mod capture;
mod cheatsheet;
mod cli;
mod confirm;
mod contextmenu;
mod deadpane;
mod dockread;
mod dockslide;
mod drawer;
mod emptystate;
mod fade;
mod gitdock;
mod glide;
mod hold;
mod listen;
mod mcp;
#[cfg(target_os = "macos")]
mod menu;
mod motion;
mod onboarding;
mod palette;
mod review;
mod session_state;
mod settings;
mod sidebar;
mod snapshots;
mod statusline;
mod swoosh;
mod timeline;
mod toast;
mod tooltip;
mod voice;
mod voicebar;
mod workspace;
mod zoom;

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::Context as _;
use skelly_config::{Config, DiffAgainst, SidebarMode, TabTitle};
use skelly_pane::{Dir, PaneId, PaneTree, Rect};
use skelly_render::{
    AnsiPalette, CursorShape, GitDockView, GridCell, OverlayView, PaneLayer, PaneOverlayView,
    PaneView, ProseLabel, PxRect, Renderer, SettingsView, SidebarView, Srgb, TextMeasure, Theme,
    TimelineView,
};
use skelly_session::review::{Author, Review, ReviewError, Scope, Status as ThreadStatus};
use skelly_session::{Actor, Repo, SessionEvent, Status, Timeline};
use skelly_term::{CellAttrs, CellColor, ExitStatus, KeyboardMode, TermCell, Terminal};

use agents::probe::{Prober, Report};
use agents::Agents;
use basepicker::{BasePicker, Pick};
use confirm::{CloseTarget, Confirm};
use contextmenu::{ContextMenu, MenuAction, MenuContext};
use dockread::DockReader;
use gitdock::{Compose, GitDock, Grab, Spot};
use palette::Palette;
use settings::Settings;
use sidebar::Sidebar;
use snapshots::{Rewinder, Snapshots, Target};
use timeline::TimelineDock;
use toast::{Toast, ToastKind};
use winit::application::ApplicationHandler;
use winit::dpi::LogicalSize;
use winit::event::{
    ElementState, KeyEvent, MouseButton, MouseScrollDelta, TouchPhase, WindowEvent,
};
use winit::event_loop::{ActiveEventLoop, ControlFlow, EventLoop, EventLoopProxy};
use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey, PhysicalKey};
use winit::window::{CursorIcon, Window, WindowId};

/// Logical padding (px) around the whole pane area - the window content margin.
const WINDOW_PAD: f32 = 12.0;
/// Logical inset (px) inside each pane, between its border and its cells.
const PANE_INSET: f32 = 6.0;
/// Logical height (px) of the top control strip that clears the macOS traffic lights
/// (design §08 anatomy #1). The window uses a transparent, full-size-content-view title bar
/// (the standard native-terminal look), so app content reserves this band at the top; it is
/// zero where the platform keeps native decorations.
#[cfg(target_os = "macos")]
const TITLE_STRIP: f32 = 38.0;
/// Logical width (px) spanned by the macOS traffic lights at the top-left. When the sidebar is
/// at least this wide it covers them; when it is narrower (hidden, or the slim rail) the pane
/// viewport must reserve the title strip so the top-left pane never sits under the lights.
const TRAFFIC_LIGHT_WIDTH: f32 = 80.0;
/// The dock's expand/collapse toggle: a square handle (logical px) that straddles the dock's
/// left edge - half over the dock, half over the terminal - vertically centered, so it reads
/// unmistakably as a "expand this panel" control and sits clear of the header content.
const DOCK_BUTTON_SIZE: f32 = 22.0;
/// Logical width (px) of the slim icon rail (`⇧⌘B`), per design §08 ("Icon rail 56px").
const RAIL_WIDTH: f32 = 56.0;
/// How long a transient toast stays up before it auto-dismisses (design §12).
const TOAST_DURATION: Duration = Duration::from_secs(4);
/// How often the background thread polls the repo's working tree to record edits into the session
/// timeline (design §10.5). Off the UI thread, so the interval is a battery/freshness trade-off.
const GIT_POLL_INTERVAL: Duration = Duration::from_secs(4);
/// The poll interval used while a git surface is open. The diff dock and the timeline are meant to
/// read as a live feed of the working tree (design §10.4/§10.5), so while one is on screen the
/// trade-off flips towards freshness; it returns to [`GIT_POLL_INTERVAL`] when both are closed.
const GIT_POLL_INTERVAL_ACTIVE: Duration = Duration::from_millis(600);
/// The longest the git-poll thread sleeps in one go. It waits in slices of this length so a cadence
/// change (a dock opening) takes effect within a slice instead of after a full idle interval.
const GIT_POLL_SLICE: Duration = Duration::from_millis(200);
/// How often the background thread re-reads each pane's context working directory (for the live
/// status-line cwd, cwd-based tab title, and git features). The context is the foreground job when
/// present, otherwise the shell, so an agent can move into a linked worktree independently of its
/// parent shell. The read is a cheap symlink (Linux) or a short `lsof` (macOS), and runs **off the
/// UI thread** ([`start_cwd_poll`](App::start_cwd_poll)) so a slow read never stalls a repaint.
const CWD_POLL_INTERVAL: Duration = Duration::from_millis(700);
/// How long the empty-state mark + hint chips take to fade out once a pristine tab goes live
/// (the design §10.2 "chips fade the first time the user runs a command", here the moment the
/// user starts typing). A gentle fade, so the hand-off from empty state to live terminal reads.
const EMPTY_FADE: Duration = Duration::from_millis(500);
/// The caret blink half-period (design §06 "caret block blinks", steps(1) ~1.1s = 530ms on/off).
/// Only applies when the running program requests a blinking cursor (`DECSCUSR`); a steady cursor
/// (vim normal mode, most shells) never blinks. The phase resets on each keypress.
const CURSOR_BLINK_INTERVAL: Duration = Duration::from_millis(530);
/// How long the pointer must rest on an icon-only element before its tooltip shows (design §09).
const HOVER_DELAY: Duration = Duration::from_millis(450);
/// Logical width (px) of the git diff dock - the guide's default (resizable 360-560 is a
/// later slice, so it is fixed for now).
const GIT_DOCK_WIDTH: f32 = 420.0;
/// The right dock's resizable width bounds (logical px), per the guide's dims (420 default).
const DOCK_WIDTH_MIN: f32 = 360.0;
const DOCK_WIDTH_MAX: f32 = 560.0;
/// The grab zone (logical px, each side) around the dock's left edge for a resize drag.
const DOCK_GRAB: f32 = 5.0;
/// The command palette's width as a fraction of the window (design: ~half-width, centered),
/// floored at the palette's comfortable minimum and capped clear of the window edges.
const PALETTE_WIDTH_FRAC: f32 = 0.5;
/// The command palette's maximum height as a fraction of the window. The fixed input/count/footer
/// chrome is always shown; the results region caps to what is left, so a long list scrolls
/// instead of running off the card (design §10.8).
const PALETTE_MAX_HEIGHT_FRAC: f32 = 0.72;
/// Terminal font-size bounds + reset default (the `⌘=/-/0` bindings, §11), matching the
/// `[appearance] font_size` valid range (8..=32) and its spec default (14).
const MIN_FONT_SIZE: u16 = 8;
const MAX_FONT_SIZE: u16 = 32;
const DEFAULT_FONT_SIZE: u16 = 14;

/// A user event that wakes the UI loop: a shell produced output (needs a repaint), the git
/// poll thread posted a fresh working-tree status (drained, repaints only if it changed), the
/// rewind worker finished a request worth telling the user about, the dock reader read the git
/// dock's repository, or the system-wide hold-to-talk key went down or up.
#[derive(Debug, Clone, Copy)]
enum Wakeup {
    Shell,
    GitPoll,
    CwdPoll,
    Voice,
    Rewind,
    DockRead,
    Agents,
    HoldKey { id: u32, pressed: bool },
}

fn main() -> anyhow::Result<()> {
    // The non-windowing subcommands answer and exit before any of the GUI machinery (log
    // file, event loop, GPU surface) is set up, so `skelly update` behaves like the plain
    // CLI tool it looks like.
    match cli::parse(std::env::args().skip(1)) {
        Ok(cli::Cli::Run) => {}
        Ok(cli::Cli::Version) => {
            println!("skelly {}", env!("CARGO_PKG_VERSION"));
            return Ok(());
        }
        Ok(cli::Cli::Help) => {
            println!("{}", cli::help());
            return Ok(());
        }
        Ok(cli::Cli::Update(args)) => {
            std::process::exit(cli::update(&args)?);
        }
        Ok(cli::Cli::Review(args)) => {
            std::process::exit(review::cli(&args)?);
        }
        Ok(cli::Cli::Mcp) => return mcp::serve(),
        Err(arg) => {
            eprintln!("skelly: unrecognized argument '{arg}'\n\n{}", cli::help());
            std::process::exit(2);
        }
    }

    // Hold the log-file guard for the whole run so buffered logs flush on exit; install the
    // panic hook right after so any panic during startup is logged too.
    let _log_guard = init_tracing();
    install_panic_hook();

    let config = Config::load_default().context("loading configuration")?;
    tracing::info!(
        version = env!("CARGO_PKG_VERSION"),
        theme = %config.appearance.theme,
        "starting skelly"
    );

    let event_loop = EventLoop::<Wakeup>::with_user_event()
        .build()
        .context("creating the event loop")?;
    event_loop.set_control_flow(ControlFlow::Wait);
    let proxy = event_loop.create_proxy();
    let mut app = App::new(config, proxy);
    event_loop
        .run_app(&mut app)
        .context("running the event loop")?;
    Ok(())
}

/// A text selection, in a pane's visible-grid cell coordinates `(column, row)`.
#[derive(Clone, Copy)]
struct Selection {
    anchor: (usize, usize),
    head: (usize, usize),
}

/// A pane operation bound to a keyboard chord (`⌘K` opens a pane; `⌥` chords do the rest).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum PaneAction {
    /// Open a new pane at the end of the Fibonacci spiral.
    Open,
    /// Move focus to the neighbor in this direction.
    Focus(Dir),
    /// Focus the pane at this 0-based index in layout order.
    FocusIndex(usize),
    /// Close the focused pane.
    Close,
    /// Toggle zoom on the focused pane.
    Zoom,
}

/// A clipboard operation bound to a keyboard chord (see [`clipboard_action`]).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ClipboardAction {
    /// Copy the current selection to the system clipboard.
    Copy,
    /// Paste the system clipboard into the focused pane's shell.
    Paste,
}

/// A tab operation bound to a keyboard chord.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum TabAction {
    /// Open a new tab and switch to it.
    New,
    /// Close the active tab.
    Close,
    /// Jump to the tab at this 0-based index.
    Goto(usize),
    /// Cycle to the next tab.
    Next,
    /// Cycle to the previous tab.
    Prev,
}

/// One tab: an independent tiling workspace - its own pane tree, a live shell per
/// pane, the per-pane grid-size cache, and its own text selection. Tabs are fully
/// isolated; switching tabs swaps the whole terminal workspace and its shells keep
/// running in the background. (The sidebar that lists tabs is a later slice; today
/// tabs are created, closed, and switched from the keyboard and command palette.)
struct Tab {
    /// A key no other tab or group of this run has, so the sidebar can follow the tab's row as
    /// tabs come, go and move.
    key: u64,
    /// The tiling model; every leaf maps to a live terminal in `panes`.
    tree: PaneTree,
    /// One live shell per pane.
    panes: HashMap<PaneId, Terminal>,
    /// Opt-in bridges share the lifetime of their shell, including in inactive workspaces.
    voice_bridges: HashMap<PaneId, skelly_voice::bridge::Bridge>,
    /// Each pane's last-applied grid size, so we only resize on a real change.
    dims: HashMap<PaneId, (u16, u16)>,
    /// The active selection and the pane it belongs to.
    selection: Option<(PaneId, Selection)>,
    /// Whether the user has started using this tab yet. A fresh tab is pristine
    /// (`false`) and shows the empty-state overlay (a faint mark + hint chips); the first
    /// command run (or a new pane) activates it and the overlay clears (guide §10.2).
    activated: bool,
    /// The focused pane's foreground-job command name (design §10.3: tabs titled by their
    /// running command, e.g. `nvim`), cached with the pid it was read for so `ps` only runs
    /// when the job changes. `None` when the shell is idle at its prompt.
    job_name: Option<String>,
    /// The pid `job_name` was resolved for, so the cache is invalidated on a job change.
    job_pid: Option<u32>,
    /// The empty-state fade-out (design §10.2): started when this pristine tab first goes live
    /// (the user starts typing), it tweens the mark + hint chips from full to gone. `None` when
    /// the tab is still pristine (mark shown solid) or long past its hand-off (nothing drawn).
    empty_fade: Option<motion::Anim>,
    /// The camera's motion toward this tab's resting view (ADR-0011): a zoom gliding in or out,
    /// or a trackpad pinch in progress. `None` at rest.
    zoom: Option<zoom::Motion>,
    /// Each pane's live working directory (home-collapsed for display), refreshed on a throttle
    /// from the pane's shell process. Backs the status-line cwd (§10.3) and the cwd-based tab
    /// title (§10.3), so both track `cd` instead of showing a stale process-cwd snapshot.
    pane_cwd: HashMap<PaneId, String>,
    /// The cwd-basename tab title captured once, for `[tabs] follow_cwd = false` (title does not
    /// re-title as the pane `cd`s). `None` until first captured; ignored when `follow_cwd` is on.
    frozen_cwd_title: Option<String>,
    /// Where the focused pane is, as the git poll last read it, for `[tabs] title = "branch"`.
    /// Kept until the poll reads the pane's new cwd, so the title changes once and never shows the
    /// directory name on its way to the branch. `None` until the poll first reads it.
    place: Option<Place>,
    /// Whether this tab is pinned to the sidebar's 3-up pinned grid (design §08 #4). Pinned
    /// tabs show as icon tiles above the tab list instead of in it.
    pinned: bool,
    /// A user-set custom name (design §11 `F2` rename); overrides the auto job-name title and
    /// stops it following the running command. `None` = the automatic title.
    custom_title: Option<String>,
    /// The collapsible group this tab belongs to (index into the workspace's `groups`, design
    /// §08 #5), or `None` for an ungrouped top-level tab.
    group: Option<usize>,
}

/// A pane cwd as the git poll read it: its directory name and the branch checked out there.
#[derive(Debug, PartialEq, Eq)]
struct Place {
    /// The cwd's basename, as the directory tab title shows it.
    dir: String,
    /// The checked-out branch, or `None` outside a repo or on a detached HEAD.
    branch: Option<String>,
}

/// What an inline sidebar rename edits.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum RenameTarget {
    /// The active tab's custom title.
    Tab,
    /// The group at this index (its header).
    Group(usize),
}

/// A collapsible tab group (design §08 #5): a named header with a member count that clusters
/// tabs ("Groups map to a working directory or project"). Collapsing hides its children in the
/// sidebar but keeps their shells running. Groups belong to a workspace.
struct TabGroup {
    /// A key no other tab or group of this run has (see [`Tab::key`]).
    key: u64,
    /// The header name (e.g. `skelly · main`), shown uppercased-ish in a mono label.
    name: String,
    /// Whether the group is collapsed - its member tabs are hidden from the list (their shells
    /// stay alive), leaving just the header + count.
    collapsed: bool,
}

impl TabGroup {
    /// A group named `name`, with a fresh key.
    fn new(name: String, collapsed: bool) -> Self {
        Self {
            key: next_key(),
            name,
            collapsed,
        }
    }
}

/// A key no earlier call returned, for a tab or a group.
fn next_key() -> u64 {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    NEXT.fetch_add(1, Ordering::Relaxed)
}

/// The sidebar's ordered tab layout (design §08 #4/#5): the pinned tabs, the unpinned tabs in
/// display order (ungrouped first, then each group's members clustered), and the group spans
/// over that ordered list. All values are real `App.tabs` indices; each span's `[start, len)`
/// ranges over positions in `ordered`.
struct TabLayout {
    pinned: Vec<usize>,
    ordered: Vec<usize>,
    spans: Vec<GroupSpanData>,
}

/// One group's span over the ordered unpinned list: the header name + collapsed flag and the
/// `[start, start + len)` range of member positions within `TabLayout::ordered`.
struct GroupSpanData {
    key: u64,
    name: String,
    collapsed: bool,
    start: usize,
    len: usize,
}

impl Tab {
    /// A fresh tab: a single-pane tree with no shells yet (`sync_layout` spawns them),
    /// pristine so it shows the empty state until the first command runs.
    fn new() -> Self {
        Self {
            key: next_key(),
            tree: PaneTree::new(),
            panes: HashMap::new(),
            voice_bridges: HashMap::new(),
            dims: HashMap::new(),
            selection: None,
            activated: false,
            job_name: None,
            job_pid: None,
            empty_fade: None,
            zoom: None,
            pane_cwd: HashMap::new(),
            frozen_cwd_title: None,
            place: None,
            pinned: false,
            custom_title: None,
            group: None,
        }
    }

    /// Whether this tab should show the empty-state overlay: pristine (no command run yet)
    /// and still a single pane (a new pane means the user is working, so it clears).
    fn is_empty_state(&self) -> bool {
        !self.activated && self.tree.count() == 1
    }
}

/// A workspace: a named, isolated tab set (design §08 #2 - "Each isolates tabs, cwd & theme").
/// The *active* workspace's tabs + groups live in `App.tabs`/`active`/`groups`; the others are
/// stashed here (their shells keep running in the background), swapped in on switch. cwd
/// isolation falls out of the tab isolation - each workspace's tabs are separate shell processes
/// that own their own cwd. Per-workspace *theme* is an open decision (no config key for it yet;
/// see design/README.md "Per-workspace cwd/theme isolation"), so the UI theme stays global.
struct Workspace {
    /// The display name (the chip's tooltip and the Workspaces page).
    name: String,
    /// The sidebar chip glyph, picked from [`workspace::ICONS`] (design §08 #2).
    icon: char,
    /// The stashed `(tabs, active, groups)` for an *inactive* workspace; `None` while it is
    /// active (its tabs/groups are live in `App.tabs`/`active`/`groups`). Each workspace
    /// isolates its own collapsible groups (design §08 #2).
    stash: Option<(Vec<Tab>, usize, Vec<TabGroup>)>,
}

/// One repo's session-timeline state, keyed by repo root in [`App::timelines`]. Edits are
/// working-tree changes, which belong to a repo (not a tab), so tabs sharing a repo share this;
/// a tab that `cd`s across a repo boundary switches which one the dock renders (design §10.5).
#[derive(Default)]
struct RepoTimeline {
    /// The append-only event log for this repo.
    timeline: Timeline,
    /// Last-known `(added, removed)` per dirty repo-relative path. Both the baseline that tells a
    /// *session* edit from pre-session dirt and the source of an edit event's title.
    file_stats: HashMap<String, (u32, u32)>,
    /// Whether the per-repo "session started" anchor has been recorded (lazy on first sight).
    started: bool,
    /// Last-known working-tree `(added, removed)` totals - the status-line dirty projection source.
    dirty: Option<(u32, u32)>,
    /// Last-known branch - the status-line branch projection source, and the branch tab title.
    branch: Option<String>,
    /// The newest working-tree snapshot observed for this repo (a tree id in Skelly's own object
    /// store). A change in it is what makes a poll cycle a timeline moment; it is also the restore
    /// target attached to UI-driven events, whose content is unchanged by staging or committing.
    snapshot: Option<String>,
}

/// One repo's freshly-polled status, posted from the git-poll thread. The working-tree `snapshot`
/// is computed on the thread so the UI never shells out for it; so is the git dock's whole
/// `reading` of the repo it reviews (every change and the review comments), which only that repo
/// carries.
struct RepoStatus {
    status: Status,
    snapshot: Option<String>,
    reading: Option<gitdock::Reading>,
}

/// One cycle's worth of polled statuses, stamped with the git generation they were read at.
///
/// The UI bumps that generation whenever it changes the repository itself (staging, committing,
/// undoing), so a cycle that started before the change is recognizable as stale and dropped rather
/// than painted over the dock's already-correct view of what just happened.
#[derive(Default)]
struct PolledStatuses {
    /// The [`App::git_generation`] value the cycle read the repos at.
    generation: u64,
    /// The statuses, keyed by repo root.
    repos: HashMap<std::path::PathBuf, RepoStatus>,
    /// Each cwd the cycle read, mapped to its repo root, or `None` outside a repo.
    roots: HashMap<std::path::PathBuf, Option<std::path::PathBuf>>,
}

/// The active repo's event log from the per-repo map, or the empty fallback outside a repo. A free
/// function (not a method) so a caller borrows only these three fields and can still `&mut` the
/// dock / measurer in the same statement (field-disjoint borrows the borrow checker accepts).
fn active_log<'a>(
    active_root: Option<&std::path::Path>,
    timelines: &'a HashMap<std::path::PathBuf, RepoTimeline>,
    empty: &'a Timeline,
) -> &'a Timeline {
    active_root
        .and_then(|r| timelines.get(r))
        .map_or(empty, |rt| &rt.timeline)
}

/// The `(added, removed)` line counts per dirty working-tree path (repo-relative) in `status` -
/// the timeline's edit baseline. Counts, not just paths, so a second edit to an already-dirty file
/// is still a moment worth recording.
fn dirty_stats(status: &Status) -> HashMap<String, (u32, u32)> {
    status
        .files
        .iter()
        .map(|f| (f.path.to_string_lossy().into_owned(), (f.added, f.removed)))
        .collect()
}

/// The files whose working-tree change differs from `baseline` - newly dirty, or dirty with
/// different line counts. In git's report order, so the title names files the way the dock lists
/// them. A file that went clean is not an edit to name, only a change of state.
fn changed_since(
    status: &Status,
    baseline: &HashMap<String, (u32, u32)>,
) -> Vec<(String, u32, u32)> {
    status
        .files
        .iter()
        .filter_map(|f| {
            let path = f.path.to_string_lossy().into_owned();
            (baseline.get(&path) != Some(&(f.added, f.removed)))
                .then_some((path, f.added, f.removed))
        })
        .collect()
}

/// A [`Duration`] as the whole milliseconds the git-poll thread's shared interval is stored in.
fn interval_ms(interval: Duration) -> u64 {
    u64::try_from(interval.as_millis()).unwrap_or(u64::MAX)
}

/// Sleep out the git poll's current interval in [`GIT_POLL_SLICE`] slices, re-reading it each
/// slice. Waiting in slices is what lets opening a dock speed the poll up right away instead of
/// after the idle interval already in flight has elapsed, and lets `wake` end the wait at once.
fn poll_wait(interval_ms: &AtomicU64, wake: &AtomicBool) {
    let start = Instant::now();
    loop {
        if wake.swap(false, Ordering::Relaxed) {
            return;
        }
        let target = Duration::from_millis(interval_ms.load(Ordering::Relaxed));
        let Some(left) = target.checked_sub(start.elapsed()) else {
            return;
        };
        std::thread::sleep(left.min(GIT_POLL_SLICE));
    }
}

/// The `(added, removed)` line totals across `status`, or `None` when the tree is clean.
fn dirty_totals(status: &Status) -> Option<(u32, u32)> {
    let (a, r) = status
        .files
        .iter()
        .fold((0u32, 0u32), |(a, r), f| (a + f.added, r + f.removed));
    (a > 0 || r > 0).then_some((a, r))
}

/// The timeline edit event's `(title, detail)` for the files `(path, added, removed)` that changed
/// since the last poll, or `None` when nothing did. A single file names itself; several collapse
/// to a count + combined totals (design §10.5).
fn edit_text(newly: &[(String, u32, u32)]) -> Option<(String, String)> {
    match newly {
        [] => None,
        [(path, added, removed)] => {
            // git reports a wholly-untracked directory as `sub/`, so take the basename of the
            // path without its trailing slash - otherwise the moment is titled "Edited ".
            let name = path
                .trim_end_matches('/')
                .rsplit('/')
                .next()
                .unwrap_or(path);
            Some((
                format!("Edited {name}"),
                format!("+{added} \u{2212}{removed} \u{b7} {path}"),
            ))
        }
        many => {
            let (a, r) = many
                .iter()
                .fold((0u32, 0u32), |(a, r), (_, add, rem)| (a + add, r + rem));
            Some((
                format!("Edited {} files", many.len()),
                format!("+{a} \u{2212}{r}"),
            ))
        }
    }
}

/// Application state driven by the winit event loop. The window and renderer are
/// `None` until the platform signals `resumed`; the tab list exists from the start.
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent UI-mode flags (selecting, cheatsheet, dock-focused)"
)]
struct App {
    config: Config,
    proxy: EventLoopProxy<Wakeup>,
    ansi_palette: AnsiPalette,
    /// The resolved UI theme tokens (for the command palette and other chrome).
    theme: Theme,
    /// The command-palette overlay state.
    palette: Palette,
    /// The full-window settings view state.
    settings: Settings,
    /// The settings view's clickable rects from its last paint, so a click hits what is drawn.
    settings_targets: Vec<(PxRect, settings::Target)>,
    /// The persistent left sidebar (the tab list) state.
    sidebar: Sidebar,
    /// The proportional-text measurer for laying out chrome (the sidebar, and the other
    /// surfaces as they migrate) in the guide's fonts - GPU-free, so hit-testing and
    /// rendering agree on glyph widths. Kept in step with the DPI scale.
    measure: TextMeasure,
    /// The active pane's live working directory (home-collapsed), mirrored from its tab's
    /// `pane_cwd` on each status poll - the sidebar group label + the fallback for a pane with
    /// no tracked cwd read it. A foreground job's cwd wins over its parent shell's, so agents
    /// operating in linked worktrees scope the pane to that checkout. Per-pane cwds live on each
    /// [`Tab`].
    status_cwd: String,
    status_branch: Option<String>,
    /// The active pane repo's working-tree diff `(added, removed)` lines for the status-line dirty
    /// indicator (§10.3); refreshed by the per-worktree git poll.
    status_dirty: Option<(u32, u32)>,
    status_shell: String,
    /// The pids the background cwd-poll thread should read next cycle (each pane's foreground job,
    /// falling back to its shell), written cheaply by the UI thread
    /// ([`refresh_poll_pids`](App::refresh_poll_pids)). The `lsof`/`/proc` reads happen on the
    /// thread, never in a repaint.
    poll_pids: Arc<Mutex<Vec<u32>>>,
    /// The latest `pid -> absolute cwd` map the poll thread produced; drained on the UI thread
    /// ([`drain_cwd_poll`](App::drain_cwd_poll)) into each pane's cwd. A pid absent from the map
    /// (a dead shell / failed read) keeps that pane's last known cwd rather than clearing it.
    pending_cwds: Arc<Mutex<HashMap<u32, std::path::PathBuf>>>,
    /// The active tab's focused-pane cwd the git dock last scoped to (absolute), so a tab switch
    /// or `cd` that changes the active repo re-points the open dock at it. `None` until first poll.
    active_cwd: Option<std::path::PathBuf>,
    /// The cwd a new pane should start in (design §11, `[panes] split_inherits_cwd`): set to the
    /// focused pane's absolute cwd just before `sync_layout` spawns the new pane, and
    /// consumed (taken) there so only that one spawn inherits it. `None` = spawn in the default
    /// start dir (a fresh tab / workspace / restored pane).
    inherit_cwd: Option<std::path::PathBuf>,
    /// The per-repo git diff dock (right dock) state.
    git_dock: GitDock,
    /// The session-timeline dock (right dock; mutually exclusive with the git dock) - view state
    /// only; it renders the active repo's log from [`timelines`](Self::timelines).
    timeline: TimelineDock,
    /// Per-repo session event logs, keyed by repo root. Every open tab's repo gets one (the git
    /// poll records edits into all of them); the dock + rewind scope to [`active_root`](Self::active_root).
    timelines: HashMap<std::path::PathBuf, RepoTimeline>,
    /// Each pane cwd whose repository is known, mapped to its repo root (`None` outside a repo)
    /// and kept current by the git poll, so a tab finds its branch in
    /// [`timelines`](Self::timelines) without running `git` in a repaint.
    repo_roots: HashMap<std::path::PathBuf, Option<std::path::PathBuf>>,
    /// The repository root of each directory the cwd poll has reported (`None` outside a repo),
    /// found by that thread before it reports the directory, so a tab whose cwd the git poll has
    /// not read yet still finds its repository without running `git` here.
    /// [`repo_roots`](Self::repo_roots), which the git poll keeps current, comes first.
    polled_roots: Arc<Mutex<HashMap<std::path::PathBuf, Option<std::path::PathBuf>>>>,
    /// The active tab's focused-pane repo root (`Repo::discover(active_cwd).root()`), or `None`
    /// outside a repo. The dock renders `timelines[active_root]`; rewind + status project from it.
    active_root: Option<std::path::PathBuf>,
    /// An always-empty log the dock renders when the active tab is in no repo (so the view methods
    /// can take a `&Timeline` without a special case).
    empty_timeline: Timeline,
    /// A pending "close with a running job" confirm modal (design §12), if any. While set,
    /// it captures input; `Enter` / a second close-press confirms, `Esc` cancels.
    confirm: Option<Confirm>,
    /// The first-run onboarding modal (design §10.1), shown once on a fresh install (no config
    /// file yet). While set, it captures input; Skip/Start write the config and dismiss it.
    onboarding: Option<onboarding::Onboarding>,
    /// The in-progress inline rename: what it renames (the active tab, design §11 `F2`, or a
    /// group header) and the draft. `Some` = that sidebar row is an editable field. Typing
    /// edits it, `Enter` commits, `Esc` cancels.
    renaming: Option<(RenameTarget, String)>,
    /// A stack of recently-closed tabs' titles, for `⇧⌘T` reopen (design §11) - a fresh tab is
    /// opened carrying the title back (the shell itself can't be resurrected).
    closed_titles: Vec<String>,
    /// Whether the keybinding cheatsheet overlay (`⌘/`, §11) is open. While up it captures input
    /// (`Esc` / `⌘/` closes).
    cheatsheet_open: bool,
    /// The scrollback find state (`⌘F`, §11), `Some` while the find bar is open. Captures typing
    /// into the query; `Enter`/`↑↓` navigate matches, `Esc` closes.
    find: Option<FindState>,
    /// The worker that rewinds the active repo's working tree and returns it to now, so the UI
    /// never waits on snapshot `git` work (it owns the live rewind - see [`snapshots`]).
    rewinder: snapshots::Rewinder,
    /// What the rewind worker made of each request, drained on [`Wakeup::Rewind`].
    rewind_outcomes: Receiver<snapshots::Outcome>,
    /// The worker that reads the git dock's repository when the dock moves to it, so a tab
    /// switch never waits on `git` (see [`dockread`]).
    dock_reader: DockReader,
    /// What the dock reader read, drained on [`Wakeup::DockRead`].
    dock_reads: Receiver<dockread::Done>,
    /// Each coding agent's MCP state for Settings > Agents and the settings gear's dot.
    agents: Agents,
    /// The worker that runs the agents' CLIs (see [`agents::probe`]).
    agent_prober: Prober,
    /// What the agent worker found, drained on [`Wakeup::Agents`].
    agent_reports: Receiver<Report>,
    /// Whether the "rewind is off" notice has been shown for the open timeline, so scrubbing with
    /// `session.shadow_worktree` disabled explains itself once instead of once per step.
    rewind_off_notified: bool,
    /// When the session began, for the timeline's session-relative event times.
    session_start: Instant,
    /// The repository backing the dock (from the active pane context cwd), cached while it is
    /// open so its actions run without re-discovering.
    git_repo: Option<Repo>,
    /// The root of [`Self::git_repo`] and the review the dock shows, shared with the git-poll
    /// thread, which reads that repo in full for the dock each cycle (its changes and review
    /// comments, which an agent changes from outside Skelly). `None` while the dock is closed,
    /// so the poll does no more than a status then.
    review_target: Arc<Mutex<Option<(std::path::PathBuf, Scope)>>>,
    /// The system clipboard, or `None` when none could be reached (see [`open_clipboard`]).
    clipboard: Option<arboard::Clipboard>,
    window: Option<Arc<Window>>,
    renderer: Option<Renderer>,
    /// The open tabs of the *active workspace*; `active` indexes the visible one. Always at
    /// least one.
    tabs: Vec<Tab>,
    /// Index of the visible tab in `tabs`.
    active: usize,
    /// The active workspace's collapsible tab groups (design §08 #5); each `Tab.group` indexes
    /// this. Inactive workspaces stash their own. Empty when no groups have been created.
    groups: Vec<TabGroup>,
    /// The workspaces (design §08 #2). The active one's tabs live in `tabs`/`active` above; the
    /// others are stashed in their `Workspace`. Always at least one.
    workspaces: Vec<Workspace>,
    /// Index of the active workspace in `workspaces`.
    active_workspace: usize,
    /// The workspace-chip row's scroll: its first tile shown, as the last sidebar build settled
    /// it.
    chip_first: usize,
    /// The active workspace the chip row last scrolled into view; a different one is revealed
    /// on the next build, however it became active.
    chip_seen: Option<usize>,
    /// Trackpad travel over the sidebar not yet a whole tile, physical px.
    chip_swipe: f64,
    /// The sidebar's rows sliding from the workspace left to the active one, while they move.
    swoosh: Option<swoosh::Swoosh>,
    /// The sidebar's edge moving to where it rests (shown or hidden, the rail or the full
    /// panel), while it moves.
    drawer: Option<drawer::Drawer>,
    /// The sidebar's list rows gliding to where they rest after a change, while they move.
    glide: Option<glide::Glide>,
    /// The sidebar's list rows as last painted at rest, with what they were painted for (the
    /// workspace, whether the rail, the scale and the panel's height, as bits): a paint for the
    /// same that puts them anywhere else glides them.
    sidebar_rest: Option<((usize, bool, u32, u32), glide::Rest)>,
    /// The right dock sliding and the settings view fading, with their last paint.
    layers: LayerMotion,
    /// Current surface size in physical px.
    size: (u32, u32),
    scale: f64,
    modifiers: ModifiersState,
    pointer: (f64, f64),
    /// Whether a mouse-drag selection is in progress (in the active tab).
    selecting: bool,
    /// The right dock's width in **logical** px (resizable 360-560, the guide's dims); dragging
    /// its left edge changes it.
    dock_width: f32,
    /// Whether the right dock's left edge is being dragged to resize it.
    dock_resizing: bool,
    /// Whether the sidebar's right edge is being dragged to resize it (design §12: narrowing
    /// past 180 snaps to the rail, past 90 hides it).
    sidebar_resizing: bool,
    /// Whether the open right dock (git diff / timeline) holds keyboard focus. Docks are layers
    /// over a live terminal (Hard rule 4): opening one keeps focus on the panes (so the user can
    /// keep typing); clicking the dock focuses it for its own keyboard controls, clicking a pane
    /// returns focus to the terminal.
    dock_focused: bool,
    /// Whether the open right dock is expanded to full width, overlaying the panes (toggled by
    /// its header button or `⇧⌘F`). The panes keep their normal layout underneath.
    dock_full_width: bool,
    /// The tab index currently being drag-reordered in the sidebar (updated as it moves), or
    /// `None` when no tab drag is in progress.
    dragging_tab: Option<usize>,
    /// Whether the slim icon rail is transiently hover-expanded to the full panel (design §08,
    /// "56px · hover to expand"). Transient pointer state, not a config key: the rail overlays
    /// the panes while expanded, so the terminal never reflows on hover.
    rail_expanded: bool,
    /// The open right-click tab action menu (design §08), or `None` when closed. Reuses the
    /// shared overlay card, anchored at the click; captures keys + clicks while up.
    context_menu: Option<ContextMenu>,
    /// The git dock's base-branch drop-down, or `None` when closed. Reuses the shared overlay
    /// card, hung from the dock's base field; captures keys, clicks and the wheel while up.
    base_picker: Option<BasePicker>,
    /// The current transient toast (design §12), or `None`. Non-modal: it auto-dismisses at
    /// `toast_expires` (the loop wakes at that deadline) and never captures input.
    toast: Option<Toast>,
    dictation: Option<voice::Dictation>,
    conversation: Option<skelly_voice::conversation::Conversation>,
    playback: Option<voice::Speaking>,
    listen: listen::Listen,
    voice_transcript: Option<String>,
    /// When the current toast disappears (only meaningful while `toast` is `Some`).
    toast_expires: Instant,
    /// The icon-only element the pointer is resting on and when the hover began (design §09
    /// tooltip): once the rest exceeds `HOVER_DELAY` a tooltip with this label shows. `None` when
    /// the pointer is not over a tooltip-able element.
    hover_tip: Option<(String, Instant)>,
    /// Whether the hover tooltip has crossed its delay and is currently drawn (a one-shot latch so
    /// the reveal repaints exactly once, not every idle wake).
    tooltip_visible: bool,
    /// When the caret-blink cycle last reset (each keypress). The blink phase is measured from
    /// here so the cursor is solid right after typing, then blinks while idle (design §06).
    blink_epoch: Instant,
    /// The last-applied blink "off" state, so the loop repaints only when the phase actually
    /// flips (edge-triggered), never in a redraw loop.
    blink_phase: bool,
    /// The latest per-repo working-tree status produced by the background git-poll thread (keyed
    /// by repo root), drained on the UI thread to record timeline edit events for every watched
    /// repo. Empty until the first poll lands.
    pending_status: Arc<Mutex<PolledStatuses>>,
    /// Bumped whenever the UI changes the repository itself, so an in-flight poll's results can be
    /// recognized as predating the change and dropped (see [`PolledStatuses`]).
    git_generation: Arc<AtomicU64>,
    /// The per-repo snapshot stores backing timeline rewind, shared by the git-poll thread (which
    /// captures into them) and the rewind worker.
    snapshots: Arc<Snapshots>,
    /// The git-poll thread's current interval in milliseconds. The UI writes it whenever a git
    /// surface opens or closes so the dock reads as a live feed while it is up.
    git_poll_ms: Arc<AtomicU64>,
    /// Set when a pane enters a cwd the git poll has not read, so the poll reads it now instead
    /// of after its idle interval.
    git_poll_wake: Arc<AtomicBool>,
    /// The command palette's open / close animation (design §03 motion), live only while it
    /// plays. While any animation is set the event loop polls + redraws each frame; it clears
    /// itself when done (finalizing the close), returning the loop to its idle `Wait`.
    palette_anim: Option<OverlayAnim>,
    /// The "running job" confirm modal's open / close animation - the same overlay tween as
    /// the palette (rise in, fall out); live only while it plays, cleared when it settles.
    confirm_anim: Option<OverlayAnim>,
    /// Whether a trackpad pinch is in progress. A pinch left on a tab once the fingers lift
    /// (the user switched tabs mid-gesture) springs back when that tab is next shown.
    pinching: bool,
}

/// A floating overlay's in-flight open or close animation - shared by the command palette and
/// the "running job" confirm modal (both centered cards drawn through the overlay pass). The
/// panel tweens its vertical offset (logical px below its resting spot) from `from` to `to`
/// along `curve` - the open *decelerates* up into place (rise -> 0), the close *accelerates*
/// back down (0 -> fall). `from` is captured from the panel's *current* offset when the
/// animation starts, so an open interrupted by a dismiss (or vice-versa) continues smoothly
/// instead of jumping. `closing` marks the dismiss so [`animating`](App::animating) finalizes
/// the close when it settles; the panel keeps rendering (but a key/click settles it shut at
/// once) meanwhile.
#[derive(Clone, Copy)]
struct OverlayAnim {
    anim: motion::Anim,
    from: f32,
    to: f32,
    curve: motion::Bezier,
    closing: bool,
}

impl App {
    #[allow(
        clippy::too_many_lines,
        reason = "one straight-line initializer of every App field"
    )]
    fn new(config: Config, proxy: EventLoopProxy<Wakeup>) -> Self {
        let ansi_palette = AnsiPalette::resolve(&config.appearance.theme);
        let theme = Theme::resolve(&config.appearance.theme);
        let sidebar = Sidebar::new(config.sidebar.mode);
        let snapshots = Arc::new(Snapshots::new(skelly_session::session_root()));
        let (outcomes, rewind_outcomes) = std::sync::mpsc::channel();
        let wake = proxy.clone();
        let rewinder = Rewinder::spawn(Arc::clone(&snapshots), move |outcome| {
            if outcomes.send(outcome).is_ok() {
                let _ = wake.send_event(Wakeup::Rewind);
            }
        });
        let (reads, dock_reads) = std::sync::mpsc::channel();
        let wake = proxy.clone();
        let dock_reader = DockReader::spawn(
            |root, scope| {
                let repo = Repo::at(root.to_path_buf());
                repo.status()
                    .and_then(|status| review::read(&repo, status, scope))
                    .map_err(|err| err.to_string())
            },
            move |done| {
                if reads.send(done).is_ok() {
                    let _ = wake.send_event(Wakeup::DockRead);
                }
            },
        );
        let (agents, agent_prober, agent_reports) =
            agents::wiring::start(&config.shell.program, &proxy);
        Self {
            config,
            proxy,
            ansi_palette,
            theme,
            palette: Palette::new(),
            settings: Settings::new(),
            settings_targets: Vec::new(),
            sidebar,
            measure: TextMeasure::new(1.0),
            status_cwd: String::new(),
            status_branch: None,
            status_dirty: None,
            status_shell: String::new(),
            poll_pids: Arc::new(Mutex::new(Vec::new())),
            pending_cwds: Arc::new(Mutex::new(HashMap::new())),
            active_cwd: None,
            inherit_cwd: None,
            git_dock: GitDock::new(),
            timeline: TimelineDock::new(),
            timelines: HashMap::new(),
            repo_roots: HashMap::new(),
            polled_roots: Arc::new(Mutex::new(HashMap::new())),
            active_root: None,
            empty_timeline: Timeline::new(),
            confirm: None,
            // Fresh install (no config file yet) -> show the first-run onboarding (design §10.1).
            onboarding: Config::is_first_run().then(onboarding::Onboarding::new),
            renaming: None,
            closed_titles: Vec::new(),
            cheatsheet_open: false,
            find: None,
            rewinder,
            rewind_outcomes,
            dock_reader,
            dock_reads,
            agents,
            agent_prober,
            agent_reports,
            rewind_off_notified: false,
            session_start: Instant::now(),
            git_repo: None,
            review_target: Arc::new(Mutex::new(None)),
            clipboard: open_clipboard(),
            window: None,
            renderer: None,
            tabs: vec![Tab::new()],
            active: 0,
            groups: Vec::new(),
            workspaces: vec![Workspace {
                name: "Personal".to_owned(),
                icon: workspace::ICONS[0],
                stash: None,
            }],
            active_workspace: 0,
            chip_first: 0,
            chip_seen: None,
            chip_swipe: 0.0,
            swoosh: None,
            drawer: None,
            glide: None,
            sidebar_rest: None,
            layers: LayerMotion::default(),
            size: (0, 0),
            scale: 1.0,
            modifiers: ModifiersState::empty(),
            pointer: (0.0, 0.0),
            selecting: false,
            dock_width: GIT_DOCK_WIDTH,
            dock_resizing: false,
            sidebar_resizing: false,
            dock_focused: false,
            dock_full_width: false,
            dragging_tab: None,
            rail_expanded: false,
            context_menu: None,
            base_picker: None,
            toast: None,
            dictation: None,
            conversation: None,
            playback: None,
            listen: listen::Listen::default(),
            voice_transcript: None,
            toast_expires: Instant::now(),
            hover_tip: None,
            tooltip_visible: false,
            blink_epoch: Instant::now(),
            blink_phase: false,
            pending_status: Arc::new(Mutex::new(PolledStatuses::default())),
            git_generation: Arc::new(AtomicU64::new(0)),
            snapshots,
            git_poll_ms: Arc::new(AtomicU64::new(interval_ms(GIT_POLL_INTERVAL))),
            git_poll_wake: Arc::new(AtomicBool::new(false)),
            palette_anim: None,
            confirm_anim: None,
            pinching: false,
        }
    }

    /// The currently visible tab.
    fn active_tab(&self) -> &Tab {
        &self.tabs[self.active]
    }

    /// The currently visible tab, mutably.
    fn active_tab_mut(&mut self) -> &mut Tab {
        &mut self.tabs[self.active]
    }

    /// The height (physical px) of the top control strip reserved for the macOS traffic
    /// lights (design §08 anatomy #1). Zero on platforms that keep native window decorations,
    /// so their layout is unchanged.
    #[cfg_attr(
        not(target_os = "macos"),
        allow(clippy::unused_self, reason = "the strip is macOS-only; 0 elsewhere")
    )]
    fn content_top(&self) -> f32 {
        #[cfg(target_os = "macos")]
        {
            TITLE_STRIP * scale32(self.scale)
        }
        #[cfg(not(target_os = "macos"))]
        {
            0.0
        }
    }

    /// The pane area within the window: the surface inset by the window margin, by the
    /// sidebar's width on the left when it is shown, and by the git dock's width on the right
    /// when it is open. When a wide sidebar covers the macOS traffic lights the panes fill to
    /// the window top; when the sidebar is hidden or the slim rail (narrower than the lights),
    /// the panes reserve the title strip so the top-left pane never sits under the lights.
    fn viewport_rect(&self) -> Rect {
        self.viewport_beside(self.sidebar_spot(), self.right_dock_width_px())
    }

    /// The pane area as shown at `now`: at rest, or beside a sidebar or a right dock on the
    /// move.
    fn shown_viewport(&self, now: Instant) -> Rect {
        self.viewport_beside(self.shown_spot(now), self.shown_dock_edge(now).reserve)
    }

    /// The pane area beside a sidebar shown at `spot` and a right dock keeping `dock` px from
    /// the panes: where the panes rest beside both at rest, and where they are shown while
    /// either moves.
    fn viewport_beside(&self, spot: drawer::Spot, dock: f32) -> Rect {
        let pad = WINDOW_PAD * scale32(self.scale);
        let w = dim_f32(self.size.0);
        let h = dim_f32(self.size.1);
        Rect::new(
            spot.footprint + pad,
            spot.top,
            (w - spot.footprint - dock - 2.0 * pad).max(1.0),
            (h - spot.top - pad).max(1.0),
        )
    }

    /// Where the sidebar rests: its painted width, the strip it keeps from the panes, and the
    /// pane viewport's top, which reserves the traffic-light strip only when the sidebar does
    /// not cover it.
    fn sidebar_spot(&self) -> drawer::Spot {
        let scale = scale32(self.scale);
        let pad = WINDOW_PAD * scale;
        let footprint = self.sidebar_footprint_px();
        let top = if footprint < TRAFFIC_LIGHT_WIDTH * scale {
            pad.max(self.content_top())
        } else {
            pad
        };
        drawer::Spot {
            edge: self.sidebar_width_px(),
            footprint,
            top,
        }
    }

    /// Where the sidebar is shown at `now`: at rest, or on its way there.
    fn shown_spot(&self, now: Instant) -> drawer::Spot {
        let rest = self.sidebar_spot();
        self.drawer
            .as_ref()
            .map_or(rest, |drawer| drawer.spot(now, rest))
    }

    /// What the sidebar shows at rest.
    fn sidebar_mode_now(&self) -> drawer::Mode {
        if !self.sidebar.visible() {
            drawer::Mode::Hidden
        } else if self.sidebar_rail_now() {
            drawer::Mode::Rail
        } else {
            drawer::Mode::Full
        }
    }

    /// Move the sidebar's edge over `duration` from `from`, the spot it was shown at while it
    /// showed `was`, to where it now rests. The shells were re-fitted to the rest already; only
    /// the paint moves.
    fn start_drawer(&mut self, from: drawer::Spot, was: drawer::Mode, duration: Duration) {
        let to = self.sidebar_spot();
        let prev = self.drawer.as_ref().map(drawer::Drawer::look);
        let look = drawer::Look::between(prev, was, self.sidebar_mode_now());
        self.drawer =
            (from != to).then(|| drawer::Drawer::start(Instant::now(), duration, from, to, look));
    }

    /// The sidebar's **painted / hit** width in physical px, or `0.0` when hidden. The panel
    /// occupies the strip `[0, width)`. The slim rail is a fixed 56px regardless of
    /// `sidebar.width` - unless it is hover-expanded, when it paints at the full panel width
    /// (overlaying the panes, design §08 "56px · hover to expand").
    fn sidebar_width_px(&self) -> f32 {
        if !self.sidebar.visible() {
            return 0.0;
        }
        let logical = if self.sidebar_rail_now() {
            RAIL_WIDTH
        } else {
            f32::from(self.config.sidebar.width)
        };
        logical * scale32(self.scale)
    }

    /// The sidebar's **layout footprint** in physical px - the strip reserved from the pane
    /// viewport. A hover-expanded rail overlays the panes, so its footprint stays the slim
    /// rail width and the terminal never reflows on hover; otherwise this equals the painted
    /// width.
    fn sidebar_footprint_px(&self) -> f32 {
        if self.sidebar.is_rail() && self.rail_expanded {
            RAIL_WIDTH * scale32(self.scale)
        } else {
            self.sidebar_width_px()
        }
    }

    /// Whether the sidebar is drawn as the slim icon rail right now: the rail mode, but not
    /// while it is hover-expanded (when it paints as the full panel).
    fn sidebar_rail_now(&self) -> bool {
        self.sidebar.is_rail() && !self.rail_expanded
    }

    /// The right dock's width in physical px, or `0.0` when neither right dock is open. The
    /// git diff dock and the session timeline are mutually exclusive (Hard rule 4) and both
    /// occupy the right strip `[surface_w - width, surface_w)`; the pane viewport ends
    /// before it. Both use the guide's 420px default.
    fn right_dock_width_px(&self) -> f32 {
        if self.git_dock.open || self.timeline.open {
            self.dock_width * scale32(self.scale)
        } else {
            0.0
        }
    }

    /// The open right dock's panel rect (physical px). Normally right-anchored at `dock_width`;
    /// when [`dock_full_width`](Self::dock_full_width) it spans from the sidebar as shown to the
    /// right edge, overlaying the panes. `w = 0` when no dock is open.
    fn dock_panel_rect(&self) -> PxRect {
        let (surface_w, surface_h) = (dim_f32(self.size.0), dim_f32(self.size.1));
        if !(self.git_dock.open || self.timeline.open) {
            return PxRect {
                x: surface_w,
                y: 0.0,
                w: 0.0,
                h: surface_h,
            };
        }
        if self.dock_full_width {
            let x = self.shown_spot(Instant::now()).footprint;
            PxRect {
                x,
                y: 0.0,
                w: (surface_w - x).max(1.0),
                h: surface_h,
            }
        } else {
            let dock_w = self.right_dock_width_px();
            PxRect {
                x: (surface_w - dock_w).max(0.0),
                y: 0.0,
                w: dock_w,
                h: surface_h,
            }
        }
    }

    /// The open dock's *content* rect (physical px): the full panel, but with its top aligned to
    /// the pane viewport (so the header sits level with the terminal content, not pushed down by
    /// the full title strip - the dock is on the right, clear of the traffic lights). The panel's
    /// opaque fill still spans the full height ([`dock_panel_rect`](Self::dock_panel_rect)), so a
    /// full-width dock covers the panes with no sliver; only the content is inset.
    fn dock_content_rect(&self) -> PxRect {
        let panel = self.dock_panel_rect();
        let top = self.shown_spot(Instant::now()).top;
        PxRect {
            x: panel.x,
            y: top,
            w: panel.w,
            h: (panel.y + panel.h - top).max(1.0),
        }
    }

    /// Where the right dock's edge rests: in by the open dock's panel, keeping its width from the
    /// panes.
    fn dock_rest_edge(&self) -> dockslide::Edge {
        dockslide::Edge {
            inset: dim_f32(self.size.0) - self.dock_panel_rect().x,
            reserve: self.right_dock_width_px(),
        }
    }

    /// Where the right dock's edge is shown at `now`: at rest, or on its way there.
    fn shown_dock_edge(&self, now: Instant) -> dockslide::Edge {
        let rest = self.dock_rest_edge();
        self.layers
            .dock_slide
            .as_ref()
            .map_or(rest, |slide| slide.edge(now, rest))
    }

    /// Slide the right dock's edge from `from`, where it was shown, to where it now rests, as a
    /// dock opens or closes (one that closed slides out as last painted). A swap between the two
    /// docks at rest is a cut, as their content differs. The shells were re-fitted to the rest
    /// already; only the paint moves.
    fn start_dock_slide(&mut self, from: dockslide::Edge) {
        let to = self.dock_rest_edge();
        let swap = self.layers.dock_slide.is_none() && from.inset > 0.0 && to.inset > 0.0;
        self.layers.dock_slide = (from != to && !swap).then(|| {
            let leaving = (to.inset <= 0.0)
                .then(|| self.layers.dock_painted.take())
                .flatten();
            dockslide::Slide::start(Instant::now(), motion::PANEL, from, to, leaving)
        });
    }

    /// The expand/collapse toggle's rect (physical px), or `None` when no dock is open. It always
    /// **straddles the dock's left edge** (half over the dock, half over whatever is left of it) as
    /// a drawer-handle sitting on the border line, vertically centered on the dock body. When
    /// full-width that edge coincides with the sidebar's right-resize grab, so a drag started in
    /// the toggle's 22px band toggles the dock instead of resizing the sidebar (resize still works
    /// everywhere else on the edge) - the on-the-border look is worth that small overlap.
    fn dock_button_rect(&self) -> Option<PxRect> {
        if !(self.git_dock.open || self.timeline.open) {
            return None;
        }
        let panel = self.dock_panel_rect();
        let content = self.dock_content_rect();
        let size = DOCK_BUTTON_SIZE * scale32(self.scale);
        Some(PxRect {
            x: panel.x - size * 0.5,
            y: content.y + (content.h - size) * 0.5,
            w: size,
            h: size,
        })
    }

    /// The dock layer's label clip (physical px): the panel, widened leftward by the toggle's
    /// overhang so the handle's glyph - which straddles the left edge - isn't clipped away. All
    /// other dock labels start well inside the panel, so the wider clip never lets them bleed.
    fn dock_clip_rect(&self) -> PxRect {
        let panel = self.dock_panel_rect();
        let overhang = DOCK_BUTTON_SIZE * 0.5 * scale32(self.scale);
        PxRect {
            x: panel.x - overhang,
            y: panel.y,
            w: panel.w + overhang,
            h: panel.h,
        }
    }

    /// Whether the pointer is over the sidebar, the hover-expanded rail included. `false` when
    /// the sidebar is hidden.
    fn pointer_in_sidebar(&self) -> bool {
        self.sidebar.visible() && point_f32(self.pointer).0 < self.sidebar_width_px()
    }

    /// Whether the pointer is over the open right dock's body (used to give the dock keyboard
    /// focus on click). `false` when no dock is open.
    fn pointer_in_right_dock(&self) -> bool {
        if !(self.git_dock.open || self.timeline.open) {
            return false;
        }
        let panel = self.dock_panel_rect();
        let (px, _) = point_f32(self.pointer);
        px >= panel.x
    }

    /// The timeline event row under the pointer, or `None` when the timeline dock is closed or the
    /// pointer is not over a row.
    fn timeline_row_at_pointer(&self) -> Option<usize> {
        if !self.timeline.open {
            return None;
        }
        let log = active_log(
            self.active_root.as_deref(),
            &self.timelines,
            &self.empty_timeline,
        );
        let (_, py) = point_f32(self.pointer);
        self.timeline
            .row_at(log, self.dock_content_rect(), scale32(self.scale), py)
    }

    /// Whether the pointer sits on the open right dock's left edge (its resize grab zone). Only
    /// the normal (non-full-width) dock is resizable.
    fn on_dock_edge(&self) -> bool {
        if !(self.git_dock.open || self.timeline.open) || self.dock_full_width {
            return false;
        }
        let (px, _) = point_f32(self.pointer);
        let edge = dim_f32(self.size.0) - self.right_dock_width_px();
        (px - edge).abs() <= DOCK_GRAB * scale32(self.scale)
    }

    /// Resize the right dock from the current pointer x (dragging its left edge), clamped to the
    /// guide's 360-560 range, and re-fit the panes to the new viewport.
    fn resize_dock_to_pointer(&mut self) {
        let scale = scale32(self.scale);
        let (px, _) = point_f32(self.pointer);
        let width = (dim_f32(self.size.0) - px) / scale;
        self.dock_width = width.clamp(DOCK_WIDTH_MIN, DOCK_WIDTH_MAX);
        self.sync_layout();
        self.request_redraw();
    }

    /// Whether the pointer sits on the full sidebar's right edge (its resize grab zone). Only the
    /// full panel (Fixed) is drag-resizable; the rail is widened via `⇧⌘B`.
    fn on_sidebar_edge(&self) -> bool {
        if self.sidebar.mode() != SidebarMode::Fixed {
            return false;
        }
        let (px, _) = point_f32(self.pointer);
        (px - self.sidebar_width_px()).abs() <= DOCK_GRAB * scale32(self.scale)
    }

    /// Resize the sidebar from the current pointer x (dragging its right edge), applying the
    /// guide's §12 snap thresholds: >=180 logical stays the full panel at that width (<=360);
    /// 90..180 snaps to the slim rail (Autohide); <90 hides it (`⌘B` restores). Updates the
    /// in-memory config; [`end_sidebar_resize`](Self::end_sidebar_resize) persists once on release.
    fn resize_sidebar_to_pointer(&mut self) {
        let (px, _) = point_f32(self.pointer);
        let target = px / scale32(self.scale);
        let mode = if target < 90.0 {
            SidebarMode::Hidden
        } else if target < 180.0 {
            SidebarMode::Autohide
        } else {
            #[allow(
                clippy::cast_possible_truncation,
                clippy::cast_sign_loss,
                reason = "target is a guarded, in-range positive width"
            )]
            let width = (target.round() as u16).min(360);
            self.config.sidebar.width = width;
            SidebarMode::Fixed
        };
        let (from, was) = (self.shown_spot(Instant::now()), self.sidebar_mode_now());
        self.sidebar.set_mode(mode);
        self.config.sidebar.mode = mode;
        self.rail_expanded = false;
        self.sync_layout();
        // Within a mode the edge follows the pointer; crossing into another snaps it there.
        if self.sidebar_mode_now() != was {
            self.start_drawer(from, was, motion::BASE);
        }
        self.request_redraw();
    }

    /// Finish a sidebar resize drag: persist the settled width + mode once (the file is the
    /// source of truth, Hard rule 1; per-frame writes during the drag are avoided).
    fn end_sidebar_resize(&mut self) {
        self.sidebar_resizing = false;
        self.persist_config();
    }

    /// The physical-pixel inset inside each pane (border-to-cells gap).
    fn pane_inset(&self) -> f32 {
        PANE_INSET * scale32(self.scale)
    }

    /// The focused pane's live terminal in the active tab, if any.
    fn focused_term(&mut self) -> Option<&mut Terminal> {
        let ws = self.active_tab_mut();
        let id = ws.tree.focused();
        ws.panes.get_mut(&id)
    }

    /// The focused pane's terminal, borrowed immutably.
    fn focused_term_ref(&self) -> Option<&Terminal> {
        let ws = self.active_tab();
        ws.panes.get(&ws.tree.focused())
    }

    /// Whether the focused pane's shell has exited (so it shows the "shell exited" overlay
    /// and swallows input, waiting for a restart).
    fn focused_pane_dead(&self) -> bool {
        let ws = self.active_tab();
        ws.panes
            .get(&ws.tree.focused())
            .is_some_and(|term| term.exit_status().is_some())
    }

    /// Restart the focused pane's shell in place: drop the exited terminal and let
    /// `sync_layout` respawn a fresh shell for the same pane (which is still in the tree).
    /// The pane and its scrollback grid make way for a new prompt.
    fn restart_focused_pane(&mut self) {
        let ws = self.active_tab_mut();
        let id = ws.tree.focused();
        ws.panes.remove(&id);
        ws.voice_bridges.remove(&id);
        ws.dims.remove(&id);
        self.sync_layout();
        self.request_redraw();
    }

    /// Where the active tab's camera is at `now` while it moves (ADR-0011), or `None` at rest.
    fn moving_shot(&self, now: Instant) -> Option<zoom::Shot> {
        let ws = self.active_tab();
        ws.zoom.map(|_| zoom::shown(&ws.tree, ws.zoom, now))
    }

    /// Each pane the active tab shows through `shot` (its resting layout when `None`), with its
    /// rectangle - which, mid-motion, may reach past the viewport.
    fn shown_layout(&self, shot: Option<zoom::Shot>, now: Instant) -> Vec<(PaneId, Rect)> {
        let viewport = self.shown_viewport(now);
        let tree = &self.active_tab().tree;
        shot.map_or_else(
            || tree.layout(viewport),
            |shot| tree.view(viewport, shot.camera),
        )
    }

    /// The rectangle of pane `id` as the active tab shows it now, if it is visible.
    fn pane_rect(&self, id: PaneId) -> Option<Rect> {
        let now = Instant::now();
        self.shown_layout(self.moving_shot(now), now)
            .into_iter()
            .find(|(pid, _)| *pid == id)
            .map(|(_, rect)| rect)
    }

    /// The active tab's pane whose rectangle contains the pointer, with that rectangle.
    fn pane_at_pointer(&self) -> Option<(PaneId, Rect)> {
        let (px, py) = point_f32(self.pointer);
        let now = Instant::now();
        let viewport = self.shown_viewport(now);
        let inside = |r: &Rect| px >= r.x && px < r.x + r.w && py >= r.y && py < r.y + r.h;
        if !inside(&viewport) {
            return None;
        }
        self.shown_layout(self.moving_shot(now), now)
            .into_iter()
            .find(|(_, r)| inside(r))
    }

    /// The pane under the pointer when nothing covers it there: no modal, menu or settings view
    /// is up, and the pointer is not on the sidebar, the right dock, their edges or the find bar.
    fn uncovered_pane_at_pointer(&self) -> Option<(PaneId, Rect)> {
        if self.settings.open
            || self.palette.open
            || self.confirm.is_some()
            || self.onboarding.is_some()
            || self.cheatsheet_open
            || self.context_menu.is_some()
            || self.base_picker.is_some()
            || self.pointer_in_find_bar()
            || self.pointer_in_right_dock()
            || self.on_dock_edge()
            || self.on_sidebar_edge()
            || self
                .dock_button_rect()
                .is_some_and(|r| voicebar::contains(r, point_f32(self.pointer)))
            || self.pointer_in_sidebar()
        {
            return None;
        }
        self.pane_at_pointer()
    }

    /// Reconcile the live terminals with the pane tree: spawn a shell for any new
    /// pane, resize panes whose grid size changed, and drop shells for closed panes.
    /// Idempotent - safe to call after any layout change.
    fn sync_layout(&mut self) {
        let Some((cell_w, cell_h, _)) = self.renderer.as_ref().map(Renderer::cell_metrics) else {
            return;
        };
        let inset = self.pane_inset();
        // Voice controls remain reachable even with the ordinary status line hidden.
        let status_h = voicebar::reserved_height(
            self.config.voice.enabled,
            self.config.appearance.show_status_line,
            scale32(self.scale),
        );
        let viewport = self.viewport_rect();
        let proxy = self.proxy.clone();
        let shell = self.config.shell.program.clone();
        let cursor = config_cursor_shape(self.config.appearance.cursor);
        // The cwd a newly-spawned pane inherits this cycle (opened from a pane in that dir);
        // taken so it applies once, then reverts to the default start dir.
        let inherit = std::mem::take(&mut self.inherit_cwd);
        let voice_enabled = self.config.voice.enabled;
        let layout = self.active_tab().tree.resting_layout(viewport);

        let ws = self.active_tab_mut();
        // Drop shells for panes no longer in the tree (closed panes). Hidden-by-zoom
        // panes stay, since `tree.panes()` still lists them.
        let live: HashSet<PaneId> = ws.tree.panes().into_iter().collect();
        ws.panes.retain(|id, _| live.contains(id));
        ws.voice_bridges.retain(|id, _| live.contains(id));
        ws.dims.retain(|id, _| live.contains(id));

        for (id, rect) in layout {
            let target = pane_dims(rect, cell_w, cell_h, inset, status_h);
            if let Some(term) = ws.panes.get_mut(&id) {
                // Existing pane: resize only when its grid size actually changed.
                if ws.dims.get(&id) != Some(&target) {
                    term.resize(target.0, target.1);
                    ws.dims.insert(id, target);
                }
            } else {
                let proxy = proxy.clone();
                match voice::spawn_shell(
                    target.0,
                    target.1,
                    shell.as_str(),
                    inherit.as_deref(),
                    voice_enabled,
                    proxy,
                ) {
                    Ok((term, bridge)) => {
                        if let Some(bridge) = bridge {
                            ws.voice_bridges.insert(id, bridge);
                        }
                        // Apply the configured default cursor shape (appearance.cursor) to the
                        // fresh shell; a program's DECSCUSR still overrides it live.
                        term.set_default_cursor_shape(cursor);
                        ws.panes.insert(id, term);
                        ws.dims.insert(id, target);
                    }
                    Err(err) => {
                        tracing::error!(%err, "failed to spawn shell for a new pane");
                        // Roll the new pane back so every live pane still has a shell.
                        ws.tree.set_focus(id);
                        ws.tree.close();
                        ws.zoom = None;
                    }
                }
            }
        }
        // The pane set may have changed (spawned/closed shells); republish pids to the poll thread.
        self.refresh_poll_pids();
    }

    /// Build the owned per-pane frame data for the active tab's shown `layout`: each visible
    /// pane's resolved cell grid, cursor, selection, rectangle, and focus flag.
    fn pane_frames(&self, layout: &[(PaneId, Rect)]) -> Vec<PaneFrame> {
        let inset = self.pane_inset();
        let scale = scale32(self.scale);
        let blink_off = self.cursor_blink_off(Instant::now());
        let ws = self.active_tab();
        let focused = ws.tree.focused();
        // A pristine single-pane tab paints the empty-state mark + hint chips over its
        // (blank) grid, until the first command runs.
        let empty_state = ws.is_empty_state();
        layout
            .iter()
            .filter_map(|&(id, rect)| {
                let term = ws.panes.get(&id)?;
                let rows: Vec<Vec<GridCell>> = term
                    .cells()
                    .iter()
                    .map(|row| {
                        row.iter()
                            .map(|c| {
                                resolve_cell(
                                    c,
                                    &self.ansi_palette,
                                    self.config.appearance.bold_is_bright,
                                )
                            })
                            .collect()
                    })
                    .collect();
                let origin = (rect.x + inset, rect.y + inset);
                let rect = PxRect {
                    x: rect.x,
                    y: rect.y,
                    w: rect.w,
                    h: rect.h,
                };
                let cols = rows.first().map_or(0, Vec::len);
                // A pristine tab paints the vertebra mark (here) + hint chips (built as a
                // proportional pane-overlay in `redraw`) over its blank grid.
                let logo = if empty_state && term.exit_status().is_none() {
                    emptystate::logo_bounds(rect, scale)
                } else {
                    None
                };
                let selection = match ws.selection {
                    Some((sid, sel)) if sid == id => selection_cells(sel, rows.len(), cols),
                    _ => Vec::new(),
                };
                // Blink the caret only in the focused pane, only when the program requested a
                // blinking cursor, and only in the "off" half of the cycle (design §06).
                let is_focused = id == focused;
                let cursor_shape = if is_focused && blink_off && term.cursor_blinking() {
                    CursorShape::Hidden
                } else {
                    render_cursor_shape(term.cursor_shape())
                };
                Some(PaneFrame {
                    rect,
                    origin,
                    rows,
                    cursor: term.cursor(),
                    cursor_shape,
                    selection,
                    focused: is_focused,
                    logo,
                })
            })
            .collect()
    }

    /// The opacity to paint the active tab's empty-state mark + hint chips at, or `None` when it
    /// shows no empty state: `1.0` while the tab is still pristine, then an eased fade to `0` over
    /// [`EMPTY_FADE`] once it goes live (the user starts typing). Shared by the paint and the
    /// animation loop so the two agree on when the hand-off is over.
    fn empty_alpha(&self, now: Instant) -> Option<f32> {
        let ws = self.active_tab();
        if ws.is_empty_state() {
            return Some(1.0);
        }
        let fade = ws.empty_fade?;
        (!fade.done(now)).then(|| 1.0 - motion::ACCELERATE.ease(fade.progress(now)))
    }

    /// Paint the empty-state mark + hint chips into the pane-overlay display list at `alpha`
    /// opacity, seated in pane `rect`. While `pristine` the mark is the watermark drawn *behind*
    /// the glyphs (via `PaneView::logo`), so only the chips are added here; during the fade the
    /// tab is no longer pristine, so the fading mark is drawn here too. `alpha < 1.0` dissolves
    /// the lockup: each pill's alpha scales and each label blends toward the pane background.
    fn push_empty_state(
        &mut self,
        quads: &mut Vec<skelly_render::ChromeQuad>,
        labels: &mut Vec<ProseLabel>,
        rect: PxRect,
        alpha: f32,
        pristine: bool,
        scale: f32,
    ) {
        let Some(logo) = emptystate::logo_bounds(rect, scale) else {
            return;
        };
        if !pristine {
            quads.extend(skelly_render::logo_chrome_quads(
                logo.x,
                logo.y,
                logo.w,
                &self.theme,
                skelly_render::LOGO_WATERMARK_OPACITY * alpha,
            ));
        }
        let (mut q, mut l) =
            emptystate::chips_paint(logo, rect, scale, &self.theme, &mut self.measure);
        if alpha < 1.0 {
            let bg = self.theme.bg_base.to_srgb();
            for quad in &mut q {
                quad.alpha *= alpha;
            }
            for label in &mut l {
                label.color = label.color.over(bg, alpha);
            }
        }
        quads.extend(q);
        labels.extend(l);
    }

    /// Build the pane-level overlay display list for the shown `layout`, drawn above the
    /// terminal text: a `bg.base` scrim + centered "shell exited" message for each pane whose
    /// shell ended, each live pane's status line and voice bar, and - on a pristine
    /// single-pane tab - the empty-state hint chips beneath the vertebra mark. The find bar
    /// rides along as window chrome.
    #[allow(
        clippy::type_complexity,
        reason = "a local per-pane (rect, exit, cursor, editor-mode) collection"
    )]
    fn pane_overlay_paint(&mut self, layout: &[(PaneId, Rect)]) -> PaneOverlayPaint {
        let scale = scale32(self.scale);
        let ws = &self.tabs[self.active];
        let empty_state = ws.is_empty_state();
        let focused_id = ws.tree.focused();
        // The editor mode for the focused pane (design §10.4), when its foreground process is a
        // modal editor. `job_name` is the cached focused-pane process (refreshed each redraw);
        // the shape is the real DECSCUSR signal the editor sets, so this is not a guess.
        let job = ws.job_name.as_deref();
        // The focused pane's rect, captured for the `⌘F` find-match highlight.
        let mut focused_rect = None;
        // Collect the pane rects + exit statuses + cursor position/shape + focus first, so the
        // tab borrow ends before the measurer's mutable borrow.
        let panes: Vec<(
            PxRect,
            Option<ExitStatus>,
            (usize, usize),
            Option<&'static str>,
            Option<&'static str>,
            Option<String>,
        )> = layout
            .iter()
            .filter_map(|&(id, rect)| {
                let term = ws.panes.get(&id)?;
                let px = PxRect {
                    x: rect.x,
                    y: rect.y,
                    w: rect.w,
                    h: rect.h,
                };
                if id == focused_id {
                    focused_rect = Some(px);
                }
                // Only the focused pane surfaces an editor mode + filetype (its job is tracked).
                let (mode, filetype) = if id == focused_id {
                    (
                        editor_mode(job, term.cursor_shape()),
                        editor_filetype(job, term.title().as_deref()),
                    )
                } else {
                    (None, None)
                };
                // This pane's live working directory (from the throttled status poll), owned so
                // the tab borrow can end before the measurer's mutable borrow below.
                let cwd = ws.pane_cwd.get(&id).cloned();
                Some((px, term.exit_status(), term.cursor(), mode, filetype, cwd))
            })
            .collect();

        let mut scrims = Vec::new();
        let mut quads = Vec::new();
        let mut labels = Vec::new();
        for (rect, status, cursor, mode, filetype, cwd) in &panes {
            if let Some(status) = status {
                scrims.push(*rect);
                labels.extend(deadpane::message_labels(
                    status,
                    *rect,
                    scale,
                    &self.theme,
                    &mut self.measure,
                ));
            } else if !empty_state && self.config.appearance.show_status_line {
                // A live, in-use pane: seat its status line along the bottom (guide §08 anatomy
                // #9), unless the user hid it (§10.6). The pristine empty state (§10.2) shows
                // only the mark + chips, no strip.
                let (q, l) = statusline::paint(
                    &statusline::Info {
                        // A pane with no polled cwd yet (just opened) shows a neutral `~` rather
                        // than borrowing the active pane's path (which would be wrong for it).
                        cwd: cwd.as_deref().unwrap_or("~"),
                        branch: self.status_branch.as_deref(),
                        dirty: self.status_dirty,
                        mode: *mode,
                        filetype: *filetype,
                        shell: &self.status_shell,
                        cursor: *cursor,
                    },
                    *rect,
                    scale,
                    &self.theme,
                    &mut self.measure,
                );
                quads.extend(q);
                labels.extend(l);
            }
        }
        self.push_voice_bars(&mut quads, &mut labels, layout);
        // The empty state (design §10.2): a pristine single-pane tab shows the mark + hint chips,
        // which fade out together once the tab goes live (`empty_alpha` drives the fade).
        if let Some(alpha) = self.empty_alpha(Instant::now()) {
            if scrims.is_empty() {
                if let Some((rect, None, _, _, _, _)) = panes.first() {
                    self.push_empty_state(
                        &mut quads,
                        &mut labels,
                        *rect,
                        alpha,
                        empty_state,
                        scale,
                    );
                }
            }
        }
        let mut paint = PaneOverlayPaint {
            scrims,
            quads,
            labels,
            ..PaneOverlayPaint::default()
        };
        // The scrollback find bar + match highlight (design §11 `⌘F`).
        if let Some((query, hit, searched)) = self
            .find
            .as_ref()
            .map(|f| (f.query.clone(), f.hit, f.searched))
        {
            self.push_find_overlay(&mut paint, focused_rect, &query, hit, searched);
        }
        paint
    }

    fn pointer_in_find_bar(&self) -> bool {
        self.find.is_some()
            && point_f32(self.pointer).1
                >= dim_f32(self.size.1) - statusline::HEIGHT * scale32(self.scale)
    }

    /// Draw the find-match highlight over the focused pane and the find bar along the window
    /// bottom (design §11 `⌘F`): `Find: <query>` with a match / no-match status.
    fn push_find_overlay(
        &mut self,
        paint: &mut PaneOverlayPaint,
        focused_rect: Option<PxRect>,
        query: &str,
        hit: Option<skelly_term::FindHit>,
        searched: bool,
    ) {
        use skelly_render::{ChromeQuad, FontRole};
        let scale = scale32(self.scale);
        // The match highlight: an accent tint over the matched cells in the focused pane.
        if let (Some(rect), Some(hit)) = (focused_rect, hit) {
            let (cell_w, cell_h) = self.cell_size();
            let inset = self.pane_inset();
            #[allow(
                clippy::cast_precision_loss,
                reason = "cell col/row are small grid coordinates"
            )]
            let (col, row, len) = (hit.col as f32, hit.row as f32, hit.len.max(1) as f32);
            paint.quads.push(ChromeQuad::tint(
                PxRect {
                    x: rect.x + inset + col * cell_w,
                    y: rect.y + inset + row * cell_h,
                    w: len * cell_w,
                    h: cell_h,
                },
                self.theme.accent,
                0.4,
                0.0,
            ));
        }
        // The find bar: a bg.inset strip along the window bottom with a border.subtle top
        // hairline, `⌕ Find: <query>` on the left, and a match status on the right.
        let (surface_w, surface_h) = (dim_f32(self.size.0), dim_f32(self.size.1));
        let bar_h = statusline::HEIGHT * scale;
        let top = surface_h - bar_h;
        paint.window_quads.push(ChromeQuad::fill(
            PxRect {
                x: 0.0,
                y: top,
                w: surface_w,
                h: bar_h,
            },
            self.theme.bg_inset,
        ));
        paint.window_quads.push(ChromeQuad::fill(
            PxRect {
                x: 0.0,
                y: top,
                w: surface_w,
                h: scale.max(1.0),
            },
            self.theme.accent,
        ));
        let pad = 14.0 * scale;
        let line = self.measure.line_height(FontRole::Mono);
        let cy = top + (bar_h - line) * 0.5;
        paint.window_labels.push(ProseLabel {
            text: format!("\u{2315} find: {query}"),
            x: pad,
            y: cy,
            role: FontRole::Mono,
            color: self.theme.fg_primary,
            weight: None,
            max_w: f32::MAX,
            shrink: 0.0,
        });
        let status = if hit.is_some() {
            "match".to_owned()
        } else if searched {
            "no match".to_owned()
        } else {
            "\u{2191}\u{2193} next / prev  \u{21a9} search  esc close".to_owned()
        };
        let sw = self.measure.width(&status, FontRole::Mono, None);
        paint.window_labels.push(ProseLabel {
            text: status,
            x: surface_w - pad - sw,
            y: cy,
            role: FontRole::Mono,
            color: if hit.is_none() && searched {
                self.theme.diff_del
            } else {
                self.theme.fg_muted
            },
            weight: None,
            max_w: f32::MAX,
            shrink: 0.0,
        });
    }

    /// Publish the current panes' context pids for the background cwd-poll thread to read next
    /// cycle. A foreground job wins over its shell: an agent can enter a linked worktree in its
    /// own process while the shell stays in the main checkout. Cheap (no subprocess) - just
    /// collects pids under a short lock, so it can run whenever the pane set or foreground jobs
    /// may have changed.
    fn refresh_poll_pids(&self) {
        let pids: Vec<u32> = self
            .tabs
            .iter()
            .flat_map(|tab| tab.panes.values())
            .filter_map(Terminal::cwd_pid)
            .collect();
        if let Ok(mut guard) = self.poll_pids.lock() {
            *guard = pids;
        }
    }

    /// Start the background thread that reads each pane's context working directory (for the live
    /// status-line cwd, cwd-based tab titles, and git features). It reads the pids the UI
    /// published in [`poll_pids`](Self::poll_pids), does the `lsof`/`/proc` reads **off the UI
    /// thread**, stores the results in [`pending_cwds`](Self::pending_cwds), and wakes the loop via
    /// `Wakeup::CwdPoll` - so a slow read (e.g. a hung mount) can never stall a repaint.
    fn start_cwd_poll(&mut self) {
        let pids_slot = Arc::clone(&self.poll_pids);
        let cwds_slot = Arc::clone(&self.pending_cwds);
        let roots_slot = Arc::clone(&self.polled_roots);
        let proxy = self.proxy.clone();
        std::thread::spawn(move || loop {
            std::thread::sleep(CWD_POLL_INTERVAL);
            let pids: Vec<u32> = pids_slot.lock().map(|g| g.clone()).unwrap_or_default();
            if pids.is_empty() {
                continue;
            }
            let results: HashMap<u32, std::path::PathBuf> = pids
                .into_iter()
                .filter_map(|pid| process_cwd(pid).map(|dir| (pid, dir)))
                .collect();
            // Find a new directory's repository before the UI can see the directory.
            for dir in results.values() {
                let known = roots_slot.lock().map_or(true, |g| g.contains_key(dir));
                if known {
                    continue;
                }
                if let Ok(found) = Repo::discover(dir) {
                    if let Ok(mut guard) = roots_slot.lock() {
                        guard.insert(dir.clone(), found.map(|repo| repo.root().to_path_buf()));
                    }
                }
            }
            if let Ok(mut guard) = cwds_slot.lock() {
                *guard = results;
            }
            if proxy.send_event(Wakeup::CwdPoll).is_err() {
                break; // the event loop is gone; stop polling.
            }
        });
    }

    /// Apply the latest `pid -> cwd` map from the poll thread to each pane's tracked cwd, and
    /// follow the active tab's repo. A pid missing from the map (dead shell / failed read) keeps
    /// that pane's last known cwd - so a transient miss never blanks the status line or re-scopes
    /// the git dock to the launch dir (Hard rule 3: rewind stays put, so we also skip while
    /// rewound). Repaints only when a cwd actually changed, so idle polls stay free.
    fn drain_cwd_poll(&mut self) {
        let cwds = match self.pending_cwds.lock() {
            Ok(guard) => guard.clone(),
            Err(_) => return,
        };
        let active_focused = (self.active, self.active_tab().tree.focused());
        let mut active_abs: Option<std::path::PathBuf> = None;
        let mut changed = false;
        for (ti, tab) in self.tabs.iter_mut().enumerate() {
            let live: HashSet<PaneId> = tab.tree.panes().into_iter().collect();
            tab.pane_cwd.retain(|id, _| live.contains(id));
            for (&id, term) in &tab.panes {
                if let Some(dir) = term.cwd_pid().and_then(|pid| cwds.get(&pid)) {
                    if (ti, id) == active_focused {
                        active_abs = Some(dir.clone());
                    }
                    let display = home_relative(dir);
                    if tab.pane_cwd.get(&id) != Some(&display) {
                        changed = true;
                        tab.pane_cwd.insert(id, display);
                    }
                }
            }
        }
        // Mirror the active pane's cwd to the app-level field (sidebar group label + fallback), and
        // follow the active repo when the focused pane's cwd changes (a `cd`). Only a successful
        // (Some) read updates these - a None keeps the last known repo.
        if let Some(dir) = active_abs {
            self.status_cwd = home_relative(&dir);
            if self.active_cwd.as_ref() != Some(&dir) {
                self.active_cwd = Some(dir);
                self.rescope_active();
            }
        }
        if cwds.values().any(|dir| !self.repo_roots.contains_key(dir)) {
            self.git_poll_wake.store(true, Ordering::Relaxed);
        }
        // Foreground process groups can change without the pane set changing (for example when a
        // shell starts an agent). Refresh after every cwd cycle so the next one follows that job's
        // cwd; once it exits, the next cycle naturally falls back to the shell pid.
        self.refresh_poll_pids();
        if changed {
            self.request_redraw();
        }
    }

    /// Follow the active tab's focused-pane repo: recompute `active_root` from `active_cwd`; if it
    /// changed, discard any rewind (decision 2: a tab switch / cross-repo `cd` returns to now -
    /// Hard rule 3 keeps HEAD/refs untouched), reset the timeline cursor to the new repo's now,
    /// re-project the status line, and re-scope the git dock. Idempotent - a no-op when the active
    /// repo is unchanged (a within-repo `cd` keeps any rewind), so it is safe to over-call from
    /// every tab/focus/workspace switch.
    fn rescope_active(&mut self) {
        // Adopt the active focused pane's cwd from the already-polled cache, so a tab / focus switch
        // follows immediately (the cwd poll's own drain also calls this after updating active_cwd).
        let pid = {
            let ws = self.active_tab();
            ws.panes.get(&ws.tree.focused()).and_then(Terminal::cwd_pid)
        };
        if let Some(dir) = pid.and_then(|pid| {
            self.pending_cwds
                .lock()
                .ok()
                .and_then(|g| g.get(&pid).cloned())
        }) {
            self.active_cwd = Some(dir);
        }
        self.rescope_active_root();
    }

    /// Recompute the repo projection from [`active_cwd`](Self::active_cwd), returning any rewind
    /// to now when the worktree changed and refreshing an already-open diff dock. Kept separate
    /// from [`rescope_active`](Self::rescope_active) so opening a git feature can first perform one
    /// immediate live cwd read instead of waiting for the background poll.
    fn rescope_active_root(&mut self) {
        let root = self
            .active_cwd
            .clone()
            .and_then(|cwd| self.repo_root_of(&cwd).ok().flatten());
        if root == self.active_root {
            return;
        }
        self.active_root = root;
        self.return_to_now();
        let branch = self
            .active_root
            .as_ref()
            .and_then(|r| self.timelines.get(r))
            .and_then(|rt| rt.branch.clone());
        self.timeline_reset_to_now(branch);
        self.sync_active_status();
        if self.git_dock.open {
            self.refresh_git();
        }
    }

    /// Read the active pane's context cwd now and adopt its exact checkout. This is used when a
    /// git feature opens, so an agent that just entered a linked worktree never briefly shows the
    /// parent shell's main checkout while waiting for the next background cwd cycle.
    fn refresh_active_context_now(&mut self) {
        let cwd = self.active_pane_cwd();
        self.status_cwd = home_relative(&cwd);
        self.active_cwd = Some(cwd);
        self.rescope_active_root();
    }

    /// Build the active tab's pane layer for the frame at `now`: each shown pane's frame data,
    /// how the layer is framed, and its overlay display list. One instant frames them all, so a
    /// moving camera (ADR-0011) places each pane's grid and its status line together.
    fn build_pane_layer(&mut self, now: Instant) -> (Vec<PaneFrame>, PaneLayer, PaneOverlayPaint) {
        let shot = self.moving_shot(now);
        let layout = self.shown_layout(shot, now);
        let viewport = self.shown_viewport(now);
        let layer = PaneLayer {
            zone: Some(PxRect {
                x: viewport.x,
                y: viewport.y,
                w: viewport.w,
                h: viewport.h,
            }),
            dividers: shot.map_or(1.0, |shot| shot.dividers),
        };
        (
            self.pane_frames(&layout),
            layer,
            self.pane_overlay_paint(&layout),
        )
    }

    /// Repaint every visible pane from its terminal grid, resolving cell colors and
    /// overlaying the selection and the focused-pane ring.
    fn redraw(&mut self) {
        let redraw_start = Instant::now();
        self.drain_dictation();
        // Build the panes, their overlays (exited-pane scrims/messages, status lines, empty-state
        // chips) and the chrome frames, all before the mutable renderer borrow.
        let (frames, pane_layer, pane_overlay) = self.build_pane_layer(redraw_start);
        let views: Vec<PaneView> = frames.iter().map(PaneFrame::view).collect();
        let sidebar = self.sidebar_frame(redraw_start);
        let dock = self.dock_frame(redraw_start);
        // The first-run onboarding modal (design §10.1) reuses the overlay pass and takes
        // precedence over everything else while it is up.
        let onboarding = self
            .onboarding
            .is_some()
            .then(|| self.build_onboarding_frame())
            .flatten();
        // The keybinding cheatsheet (design §11) reuses the overlay pass, below onboarding.
        let cheatsheet = (onboarding.is_none() && self.cheatsheet_open)
            .then(|| self.build_cheatsheet_frame())
            .flatten();
        // The right-click tab menu (design §08) reuses the overlay pass as an anchored card.
        let context_menu = self
            .context_menu
            .is_some()
            .then(|| self.build_context_menu_frame())
            .flatten();
        // The git dock's base drop-down reuses it too, hung from the dock's base field. The dock
        // was built above, so the field is where this frame draws it (or closes it).
        let base_picker = self
            .base_picker
            .is_some()
            .then(|| self.build_base_picker_frame())
            .flatten();
        // A transient toast (design §12) reuses the overlay card at the lowest priority.
        let toast = self.build_toast_frame();
        // Hover help temporarily takes precedence over toasts, including the voice HUD. The
        // settings view covers the sidebar, so nothing under it can show help.
        let tooltip = (self.tooltip_visible && !self.settings.open)
            .then(|| self.build_tooltip_frame())
            .flatten();
        let show_overlay = onboarding.is_none() && cheatsheet.is_none();
        let overlay = (show_overlay && self.palette.open).then(|| self.build_palette_frame());
        // The confirm modal reuses the overlay pass; it never coexists with the palette.
        let confirm = (show_overlay && !self.palette.open)
            .then(|| self.build_confirm_frame())
            .flatten();
        let settings = self.settings_frame(redraw_start);

        if let Some(renderer) = self.renderer.as_mut() {
            renderer.set_panes(&views, pane_layer);
            renderer.set_pane_overlays(&pane_overlay.view(pane_layer.zone));
            match &sidebar {
                Some(paint) => renderer.set_sidebar(Some(&SidebarView {
                    panel: paint.panel,
                    quads: &paint.quads,
                    labels: &paint.labels,
                })),
                None => renderer.set_sidebar(None),
            }
            set_dock_layers(renderer, dock.as_ref());
            // Overlay precedence: onboarding (first run) > cheatsheet > context menu > base
            // drop-down > palette > confirm (mutually exclusive in practice; the order guards
            // accidental overlaps).
            let overlay_frame = onboarding
                .as_ref()
                .map(|f| (f.panel, &f.quads, &f.labels))
                .or_else(|| cheatsheet.as_ref().map(|f| (f.panel, &f.quads, &f.labels)))
                .or_else(|| {
                    context_menu
                        .as_ref()
                        .map(|f| (f.panel, &f.quads, &f.labels))
                })
                .or_else(|| base_picker.as_ref().map(|f| (f.panel, &f.quads, &f.labels)))
                .or_else(|| overlay.as_ref().map(|f| (f.panel, &f.quads, &f.labels)))
                .or_else(|| confirm.as_ref().map(|f| (f.panel, &f.quads, &f.labels)))
                .or_else(|| tooltip.as_ref().map(|f| (f.panel, &f.quads, &f.labels)))
                .or_else(|| toast.as_ref().map(|f| (f.panel, &f.quads, &f.labels)));
            match overlay_frame {
                Some((panel, quads, labels)) => renderer.set_overlay(Some(&OverlayView {
                    panel,
                    quads,
                    labels,
                })),
                None => renderer.set_overlay(None),
            }
            match &settings {
                Some((frame, (fill_alpha, content_alpha))) => {
                    renderer.set_settings(Some(&SettingsView {
                        panel: frame.panel,
                        nav_divider_x: frame.nav_divider_x,
                        quads: &frame.quads,
                        labels: &frame.labels,
                        fill_alpha: *fill_alpha,
                        content_alpha: *content_alpha,
                    }));
                }
                None => renderer.set_settings(None),
            }
            if let Err(err) = renderer.render() {
                tracing::error!(%err, "frame render failed");
            }
        }
        self.keep_painted(dock, settings.map(|(frame, _)| frame), redraw_start);
        tracing::debug!(micros = redraw_start.elapsed().as_micros(), "redraw");
    }

    /// Lay out the command palette as a centered floating card, sized to its proportional
    /// content, animated by the open/close rise offset.
    fn build_palette_frame(&mut self) -> PaletteFrame {
        let scale = scale32(self.scale);
        let (surface_w, surface_h) = (dim_f32(self.size.0), dim_f32(self.size.1));

        // Width: half the window, floored at the palette's comfortable minimum and capped clear
        // of the window edges (so a narrow window still leaves a margin).
        let edge_cap = surface_w * 0.9;
        let panel_w = (surface_w * PALETTE_WIDTH_FRAC)
            .max((palette::MIN_WIDTH * scale).min(edge_cap))
            .min(edge_cap);

        // Height: the input + count chrome and the footer are fixed; the results region between
        // them caps to a fraction of the window so a long list scrolls. The panel shrinks to its
        // content when the list is short.
        let (top_chrome, bottom_chrome) = palette::Palette::chrome_heights(scale);
        let max_results_h =
            (surface_h * PALETTE_MAX_HEIGHT_FRAC - top_chrome - bottom_chrome).max(0.0);
        let results_h = self.palette.results_height(scale).min(max_results_h);
        let panel_h = top_chrome + results_h + bottom_chrome;
        // Keep the selected row within the (now capped) results region before painting it.
        self.palette.ensure_selected_visible(results_h, scale);

        let x = ((surface_w - panel_w) / 2.0).max(0.0);
        let max_y = (surface_h - panel_h).max(0.0);
        let rest_y = ((surface_h - panel_h) / 2.0).max(0.0); // vertically centered
        let offset = overlay_rise_offset(self.palette_anim, Instant::now(), scale);
        let y = overlay_panel_top(rest_y, offset, max_y);
        let panel = PxRect {
            x,
            y,
            w: panel_w,
            h: panel_h,
        };
        let paint = self
            .palette
            .build(panel, results_h, scale, &self.theme, &mut self.measure);
        PaletteFrame {
            panel,
            quads: paint.quads,
            labels: paint.labels,
        }
    }

    /// Lay out the "running job" confirm modal as a centered floating card (like the
    /// palette, but with no input, just a centered message), animated by the rise offset.
    /// Returns `None` when no confirm is pending.
    fn build_confirm_frame(&mut self) -> Option<ConfirmFrame> {
        let confirm = self.confirm.as_ref()?;
        let scale = scale32(self.scale);
        let (surface_w, surface_h) = (dim_f32(self.size.0), dim_f32(self.size.1));
        let (mut panel_w, panel_h) = confirm.natural_size(scale, &mut self.measure);
        panel_w = panel_w.min(surface_w * 0.9);
        let x = ((surface_w - panel_w) / 2.0).max(0.0);
        let max_y = (surface_h - panel_h).max(0.0);
        let rest_y = (surface_h * 0.16).min(max_y);
        let offset = overlay_rise_offset(self.confirm_anim, Instant::now(), scale);
        let y = overlay_panel_top(rest_y, offset, max_y);
        let panel = PxRect {
            x,
            y,
            w: panel_w,
            h: panel_h,
        };
        let labels = confirm.build(panel, scale, &self.theme, &mut self.measure);
        Some(ConfirmFrame {
            panel,
            quads: Vec::new(),
            labels,
        })
    }

    /// Lay out the first-run onboarding modal (design §10.1) as a centered card and build its
    /// content display list (the vertebra mark, shell/theme pickers, hints, Skip/Start).
    fn build_onboarding_frame(&mut self) -> Option<OnboardingFrame> {
        self.onboarding.as_ref()?;
        let panel = self.onboarding_panel();
        let scale = scale32(self.scale);
        let onb = self.onboarding.as_ref()?;
        let (quads, labels) = onboarding::build(onb, panel, scale, &self.theme, &mut self.measure);
        Some(OnboardingFrame {
            panel,
            quads,
            labels,
        })
    }

    /// Lay out the keybinding cheatsheet (design §11 `⌘/`) as a centered card, clamped to the
    /// window, and build its two-column content.
    fn build_cheatsheet_frame(&mut self) -> Option<OnboardingFrame> {
        if !self.cheatsheet_open {
            return None;
        }
        let scale = scale32(self.scale);
        let (surface_w, surface_h) = (dim_f32(self.size.0), dim_f32(self.size.1));
        let (mut w, mut h) = cheatsheet::card_size(scale, &mut self.measure);
        w = w.min(surface_w * 0.94);
        h = h.min(surface_h * 0.9);
        let panel = PxRect {
            x: ((surface_w - w) / 2.0).max(0.0),
            y: ((surface_h - h) / 2.0).max(0.0),
            w,
            h,
        };
        let (quads, labels) = cheatsheet::build(panel, scale, &self.theme, &mut self.measure);
        Some(OnboardingFrame {
            panel,
            quads,
            labels,
        })
    }

    /// The placed panel (physical px) of the open context menu: its natural size clamped inside
    /// the window. `None` when no menu is open.
    fn context_menu_panel(&mut self) -> Option<PxRect> {
        let scale = scale32(self.scale);
        let surface = (dim_f32(self.size.0), dim_f32(self.size.1));
        let menu = self.context_menu.as_ref()?;
        let size = menu.natural_size(scale, &mut self.measure);
        Some(menu.place(size, surface))
    }

    /// Lay out the right-click tab menu (design §08) as an anchored overlay card.
    fn build_context_menu_frame(&mut self) -> Option<OnboardingFrame> {
        let panel = self.context_menu_panel()?;
        let scale = scale32(self.scale);
        let menu = self.context_menu.as_ref()?;
        let (quads, labels) = menu.build(panel, scale, &self.theme, &mut self.measure);
        Some(OnboardingFrame {
            panel,
            quads,
            labels,
        })
    }

    /// The placed panel (physical px) of the open base drop-down: its natural size, under the
    /// git dock's base field as the last build put it, inside the window. `None` when it is
    /// closed, or before the dock has drawn the field.
    fn base_picker_panel(&mut self) -> Option<PxRect> {
        let scale = scale32(self.scale);
        let surface = (dim_f32(self.size.0), dim_f32(self.size.1));
        let field = self.git_dock.base_field()?;
        let size = self
            .base_picker
            .as_ref()?
            .natural_size(scale, &mut self.measure);
        Some(BasePicker::place(field, size, surface, scale))
    }

    /// Lay out the base drop-down as an overlay card under the git dock's base field. It hangs
    /// from that field, so it closes when the dock stops drawing one (a git error, the other
    /// review, a closed dock).
    fn build_base_picker_frame(&mut self) -> Option<OnboardingFrame> {
        if !self.git_dock.open || self.git_dock.base_field().is_none() {
            self.close_base_picker();
            return None;
        }
        let panel = self.base_picker_panel()?;
        let scale = scale32(self.scale);
        let picker = self.base_picker.as_ref()?;
        let (quads, labels) = picker.build(panel, scale, &self.theme, &mut self.measure);
        Some(OnboardingFrame {
            panel,
            quads,
            labels,
        })
    }

    /// Lay out the left sidebar (design §08): a full-height panel of `sidebar.width` (or
    /// the 56px rail), its tab list built as a proportional display list in the guide's
    /// fonts + UI tokens and clipped to the panel.
    /// The sidebar group header (design §08 #5): the active repo's `name · branch` context, or
    /// `None` outside a git repo. Derived from the cached status context.
    fn group_label(&self) -> Option<String> {
        let branch = self.status_branch.as_deref()?;
        let repo = self
            .status_cwd
            .rsplit('/')
            .find(|s| !s.is_empty())
            .unwrap_or(self.status_cwd.as_str());
        Some(format!("{repo} \u{b7} {branch}"))
    }

    /// Whether each tab has a live foreground job (its focused pane is running something other
    /// than an idle shell) - for the tab's `●` running dot (design §10.3).
    fn tab_running(&self) -> Vec<bool> {
        self.tabs
            .iter()
            .map(|tab| {
                let id = tab.tree.focused();
                tab.panes
                    .get(&id)
                    .is_some_and(|t| t.foreground_job_pid().is_some())
            })
            .collect()
    }

    /// The tab titles per config (design §10.3, `[tabs] title` + `follow_cwd`). Refreshes the
    /// per-tab job-name and [`Place`] caches and captures the frozen-cwd title (for
    /// `follow_cwd = false`) first, then resolves each title via
    /// [`resolved_tab_title`](Self::resolved_tab_title) so the sidebar list and the rail tooltip
    /// agree.
    fn tab_titles(&mut self) -> Vec<String> {
        let follow_cwd = self.config.tabs.follow_cwd;
        let cwds = self.pending_cwds.lock().ok();
        for tab in &mut self.tabs {
            let id = tab.tree.focused();
            let pid = tab.panes.get(&id).and_then(Terminal::foreground_job_pid);
            if pid != tab.job_pid {
                tab.job_pid = pid;
                tab.job_name = pid.and_then(process_name);
            }
            let place = tab
                .panes
                .get(&id)
                .and_then(Terminal::cwd_pid)
                .and_then(|pid| cwds.as_ref()?.get(&pid))
                .and_then(|dir| polled_place(dir, &self.repo_roots, &self.timelines));
            if place.is_some() {
                tab.place = place;
            }
            // With `follow_cwd = false`, the cwd title is captured once and never re-titles on a
            // later `cd`; with it on, the live `pane_cwd` is used and this stays cleared.
            if follow_cwd {
                tab.frozen_cwd_title = None;
            } else if tab.frozen_cwd_title.is_none() {
                tab.frozen_cwd_title = tab.pane_cwd.get(&id).map(|cwd| dir_basename(cwd));
            }
        }
        drop(cwds);
        (0..self.tabs.len())
            .map(|i| self.resolved_tab_title(i))
            .collect()
    }

    /// Resolve tab `i`'s title honoring `[tabs] title` (Hard rule 1). A manual `F2` rename always
    /// wins; otherwise the configured source is used (see [`auto_title`]), falling back to `Tab N`
    /// when no source has a name. A branch title reads its directory name from the git poll's
    /// [`Place`], so the two change together; the other sources read the live cwd, frozen when
    /// `follow_cwd = false`. Shared by the sidebar tab list and the rail/pinned tooltip so the two
    /// never diverge.
    fn resolved_tab_title(&self, i: usize) -> String {
        let Some(tab) = self.tabs.get(i) else {
            return format!("Tab {}", i + 1);
        };
        if let Some(custom) = &tab.custom_title {
            return custom.clone();
        }
        let place = tab.place.as_ref();
        let dir = if self.config.tabs.title == TabTitle::Branch {
            place.map(|p| p.dir.clone())
        } else if self.config.tabs.follow_cwd {
            tab.pane_cwd
                .get(&tab.tree.focused())
                .map(|c| dir_basename(c))
        } else {
            tab.frozen_cwd_title.clone()
        };
        auto_title(
            self.config.tabs.title,
            place.and_then(|p| p.branch.as_deref()),
            dir,
            tab.job_name.as_deref(),
        )
        .unwrap_or_else(|| format!("Tab {}", i + 1))
    }

    /// The workspace chip glyphs: each workspace's picked icon (the guide's `P`/`W` initials
    /// were only illustrative).
    fn workspace_chips(&self) -> Vec<char> {
        self.workspaces.iter().map(|w| w.icon).collect()
    }

    /// The tab indices split into `(unpinned, pinned)` - the unpinned show in the tab list, the
    /// pinned in the 3-up grid (design §08 #4). When `sidebar.show_pinned` is off, the grid is
    /// hidden and pinned tabs fall back into the list (their pinned state is preserved).
    fn split_pinned(&self) -> (Vec<usize>, Vec<usize>) {
        let show_pinned = self.config.sidebar.show_pinned;
        let mut unpinned = Vec::new();
        let mut pinned = Vec::new();
        for (i, tab) in self.tabs.iter().enumerate() {
            if tab.pinned && show_pinned {
                pinned.push(i);
            } else {
                unpinned.push(i);
            }
        }
        (unpinned, pinned)
    }

    /// The sidebar as shown at `now`: at rest, with its rows mid-glide or mid-swoosh, or with its
    /// edge on the move; `None` while hidden.
    fn sidebar_frame(&mut self, now: Instant) -> Option<sidebar::Paint> {
        if let Some(drawer) = &self.drawer {
            let (look, edge) = (drawer.look(), drawer.spot(now, self.sidebar_spot()).edge);
            // Rows glide only at rest; the next paint at rest starts them afresh.
            self.glide = None;
            self.sidebar_rest = None;
            if edge <= 0.0 {
                return None;
            }
            let scale = scale32(self.scale);
            let (narrow, wide) = (
                RAIL_WIDTH * scale,
                f32::from(self.config.sidebar.width) * scale,
            );
            let mut paint =
                self.build_sidebar_paint(look.rail, if look.rail { narrow } else { wide });
            let mut rail = look.fades.then(|| self.build_sidebar_paint(true, narrow));
            if let Some(swoosh) = &self.swoosh {
                for paint in std::iter::once(&mut paint).chain(rail.as_mut()) {
                    swoosh.apply(paint, now);
                }
            }
            if let Some(drawer) = &self.drawer {
                drawer.fit(&mut paint, edge);
                if let Some(rail) = rail {
                    drawer.blend(
                        &mut paint,
                        rail,
                        edge,
                        (narrow, wide),
                        self.theme.bg_sidebar,
                    );
                }
            }
            return Some(paint);
        }
        if !self.sidebar.visible() {
            self.glide = None;
            self.sidebar_rest = None;
            return None;
        }
        let mut paint = self.build_sidebar_frame();
        self.glide_rows(&paint, now);
        if let Some(glide) = &self.glide {
            glide.apply(&mut paint, now, self.theme.bg_sidebar);
        }
        if let Some(swoosh) = &self.swoosh {
            swoosh.apply(&mut paint, now);
        }
        Some(paint)
    }

    /// Glide the sidebar's list rows when `paint` puts them anywhere but where they last rested:
    /// a tab added, closed, moved or pinned, a group folded, the active tab changed. A paint for
    /// another workspace (which swooshes instead), look, scale or height starts afresh.
    fn glide_rows(&mut self, paint: &sidebar::Paint, now: Instant) {
        let painted_for = (
            self.active_workspace,
            self.sidebar_rail_now(),
            scale32(self.scale).to_bits(),
            paint.panel.h.to_bits(),
        );
        match &self.sidebar_rest {
            Some((was, rest)) if *was == painted_for && self.swoosh.is_none() => {
                if !rest.holds(paint) {
                    self.glide = glide::Glide::start(self.glide.as_ref(), rest, paint, now);
                }
            }
            _ => self.glide = None,
        }
        self.sidebar_rest = Some((painted_for, glide::Rest::of(paint)));
    }

    /// The sidebar at rest.
    fn build_sidebar_frame(&mut self) -> sidebar::Paint {
        self.build_sidebar_paint(self.sidebar_rail_now(), self.sidebar_width_px())
    }

    /// The sidebar showing the rail, or the full panel, `width` physical px wide.
    fn build_sidebar_paint(&mut self, rail: bool, width: f32) -> sidebar::Paint {
        let scale = scale32(self.scale);
        // The sidebar bg fills the whole column (traffic lights sit on it); its content clears
        // the control strip via `top_inset` (logical px, macOS only).
        let titles = self.tab_titles();
        let running = self.tab_running();
        let chips = self.workspace_chips();
        let mut layout = self.tab_layout();
        // The tab list shows the unpinned tabs in display order (ungrouped, then each group's
        // members); the grid shows the pinned ones (glyph = the tab title's first letter).
        // `active_tab` is the active tab's position in the ordered list, or `usize::MAX` when the
        // active tab is pinned (then `active_pinned` marks its tile).
        let mut list_titles: Vec<String> =
            layout.ordered.iter().map(|&i| titles[i].clone()).collect();
        // While renaming (F2, or a group from its menu), that row is an editable field: show the
        // buffer + a caret in place of its title or group name.
        match &self.renaming {
            Some((RenameTarget::Tab, buf)) => {
                if let Some(pos) = layout.ordered.iter().position(|&i| i == self.active) {
                    list_titles[pos] = format!("{buf}\u{2502}");
                }
            }
            Some((RenameTarget::Group(gi), buf)) => {
                if let Some(span) = layout.spans.get_mut(*gi) {
                    span.name = format!("{buf}\u{2502}");
                }
            }
            None => {}
        }
        let list_running: Vec<bool> = layout.ordered.iter().map(|&i| running[i]).collect();
        let tab_keys: Vec<u64> = layout.ordered.iter().map(|&i| self.tabs[i].key).collect();
        let pinned_glyphs: Vec<char> = layout
            .pinned
            .iter()
            .map(|&i| {
                titles[i]
                    .chars()
                    .next()
                    .unwrap_or('\u{2022}')
                    .to_ascii_uppercase()
            })
            .collect();
        let groups: Vec<sidebar::GroupSpan> = layout
            .spans
            .iter()
            .map(|s| sidebar::GroupSpan {
                key: s.key,
                name: &s.name,
                collapsed: s.collapsed,
                start: s.start,
                len: s.len,
            })
            .collect();
        let view = sidebar::View {
            tab_count: layout.ordered.len(),
            active_tab: layout
                .ordered
                .iter()
                .position(|&i| i == self.active)
                .unwrap_or(usize::MAX),
            chips: &chips,
            active_chip: self.active_workspace,
            chip_first: self.chip_first,
            reveal_chip: self.chip_seen != Some(self.active_workspace),
            pinned: &pinned_glyphs,
            active_pinned: layout.pinned.iter().position(|&i| i == self.active),
            groups: &groups,
            tab_running: &list_running,
            tab_titles: &list_titles,
            tab_keys: &tab_keys,
            rail,
            top_inset: self.content_top() / scale,
            settings_attention: self.agents.attention(),
        };
        let panel = PxRect {
            x: 0.0,
            y: 0.0,
            w: width,
            h: dim_f32(self.size.1),
        };
        let paint = sidebar::build(&view, panel, scale, &self.theme, &mut self.measure);
        if let Some(first) = paint.chip_first {
            self.chip_first = first;
            self.chip_seen = Some(self.active_workspace);
        }
        paint
    }

    /// Keep what was painted at `now`, the open right `dock` and the `settings` view, so one that
    /// closes leaves as it was.
    fn keep_painted(
        &mut self,
        dock: Option<(dockslide::Dock, dockslide::Frame)>,
        settings: Option<SettingsFrame>,
        now: Instant,
    ) {
        let inset = self.shown_dock_edge(now).inset;
        self.layers.dock_painted = dock
            .filter(|_| self.git_dock.open || self.timeline.open)
            .map(|(dock, frame)| dockslide::Painted { dock, frame, inset });
        self.layers.settings_painted = settings;
    }

    /// The settings view as shown at `now`, with how much of its page and of its content show:
    /// laid out afresh while open, or as last painted while it fades out; `None` once it has
    /// gone.
    fn settings_frame(&mut self, now: Instant) -> Option<(SettingsFrame, (f32, f32))> {
        let frame = if self.settings.open {
            self.build_settings_frame()
        } else if self.layers.settings_fade.is_some() {
            self.layers.settings_painted.take()?
        } else {
            return None;
        };
        let alphas = self
            .layers
            .settings_fade
            .as_ref()
            .map_or((1.0, 1.0), |fade| fade::alphas(fade.shown(now)));
        Some((frame, alphas))
    }

    /// Lay out the settings view: a full-window panel, its nav + control grid rendered
    /// in UI tokens and clipped to the window.
    fn build_settings_frame(&mut self) -> SettingsFrame {
        let scale = scale32(self.scale);
        let top = self.content_top();
        let (w, h) = (dim_f32(self.size.0), dim_f32(self.size.1));
        // The background fills the whole window (so it reads full-height), but the content is
        // laid out below the title strip so the heading + nav clear the macOS traffic lights.
        let bg_panel = PxRect {
            x: 0.0,
            y: 0.0,
            w,
            h,
        };
        let content_panel = PxRect {
            x: 0.0,
            y: top,
            w,
            h: (h - top).max(1.0),
        };
        let entries = self.workspace_entries();
        let paint = self.settings.build(
            content_panel,
            scale,
            &self.config,
            &entries,
            &self.agents,
            &self.theme,
            &mut self.measure,
        );
        self.settings_targets = paint.targets;
        self.settings.settle_rows(paint.rows_first);
        SettingsFrame {
            panel: bg_panel,
            nav_divider_x: paint.nav_divider_x,
            quads: paint.quads,
            labels: paint.labels,
        }
    }

    /// The right dock as shown at `now`: the open one, laid out at rest and shifted to where its
    /// edge is shown, or the one that closed, sliding out; `None` when neither shows.
    fn dock_frame(&mut self, now: Instant) -> Option<(dockslide::Dock, dockslide::Frame)> {
        let shown = self.shown_dock_edge(now).inset;
        let (dock, mut frame) = if self.git_dock.open {
            (dockslide::Dock::Git, self.build_git_dock_frame())
        } else if self.timeline.open {
            (dockslide::Dock::Timeline, self.build_timeline_frame())
        } else {
            return self.layers.dock_slide.as_ref()?.leaving(shown);
        };
        frame.shift(self.dock_rest_edge().inset - shown);
        Some((dock, frame))
    }

    /// Lay out the git dock (design §10.6): a fixed-width panel on the right edge, its
    /// status bar + file list + selected-file diff + commit box as a proportional display
    /// list clipped to the panel.
    fn build_git_dock_frame(&mut self) -> dockslide::Frame {
        let scale = scale32(self.scale);
        // The opaque fill/divider span the full panel; the content is inset below the title strip.
        let panel = self.dock_panel_rect();
        let content = self.dock_content_rect();
        let mut paint = self
            .git_dock
            .build(content, scale, &self.theme, &mut self.measure);
        self.push_dock_button(&mut paint.quads, &mut paint.labels, scale);
        // A scroll or a reload moves the review under a still pointer: hover what is there now.
        if self.git_dock.open && self.pointer_in_right_dock() {
            let (px, py) = point_f32(self.pointer);
            if self.git_dock.hover_at(px, py) {
                self.request_redraw();
            }
        }
        dockslide::Frame {
            panel,
            clip: self.dock_clip_rect(),
            quads: paint.quads,
            labels: paint.labels,
        }
    }

    /// Lay out the session-timeline dock on the right edge (design §10.5): the status
    /// banner + event list + foot as a proportional display list clipped to the panel.
    fn build_timeline_frame(&mut self) -> dockslide::Frame {
        let scale = scale32(self.scale);
        // The opaque fill/divider span the full panel; the content is inset below the title strip.
        let panel = self.dock_panel_rect();
        let content = self.dock_content_rect();
        let log = active_log(
            self.active_root.as_deref(),
            &self.timelines,
            &self.empty_timeline,
        );
        let mut paint = self
            .timeline
            .build(log, content, scale, &self.theme, &mut self.measure);
        self.push_dock_button(&mut paint.quads, &mut paint.labels, scale);
        dockslide::Frame {
            panel,
            clip: self.dock_clip_rect(),
            quads: paint.quads,
            labels: paint.labels,
        }
    }

    /// Draw the dock's full-width toggle button (a `bg.surface` tile with an expand / collapse
    /// glyph) into the dock's display list, seated in the header via [`Self::dock_button_rect`].
    fn push_dock_button(
        &mut self,
        quads: &mut Vec<skelly_render::ChromeQuad>,
        labels: &mut Vec<ProseLabel>,
        scale: f32,
    ) {
        let Some(rect) = self.dock_button_rect() else {
            return;
        };
        quads.push(skelly_render::ChromeQuad::rounded(
            rect,
            self.theme.bg_surface,
            4.0 * scale,
        ));
        // `⤢` expands to full width; `⤡` collapses back to the side dock.
        let glyph = if self.dock_full_width {
            "\u{2921}"
        } else {
            "\u{2922}"
        };
        let gw = self
            .measure
            .width(glyph, skelly_render::FontRole::Caption, None);
        let line = self.measure.line_height(skelly_render::FontRole::Caption);
        labels.push(ProseLabel {
            text: glyph.to_owned(),
            x: rect.x + (rect.w - gw) * 0.5,
            y: rect.y + (rect.h - line) * 0.5,
            role: skelly_render::FontRole::Caption,
            color: self.theme.fg_secondary,
            weight: None,
            max_w: f32::MAX,
            shrink: 0.0,
        });
    }

    /// Open the settings view (`⌘,` or the palette command), fading it in; it takes input at
    /// once.
    fn open_settings(&mut self) {
        self.cancel_dictation("Capture cancelled: settings opened");
        self.end_conversation();
        if !self.settings.open {
            self.fade_settings(1.0, motion::BASE);
        }
        self.settings.open();
        self.request_redraw();
    }

    /// Close the settings view, fading it out; the terminal takes input at once.
    fn close_settings(&mut self) {
        if self.settings.open {
            self.settings.close();
            self.fade_settings(0.0, motion::FAST);
        }
        self.request_redraw();
    }

    /// Fade the settings view toward showing `to` (`0` gone, `1` shown) at the pace of `whole`
    /// for the whole way, from where a fade in flight shows it.
    fn fade_settings(&mut self, to: f32, whole: Duration) {
        let now = Instant::now();
        let from = self
            .layers
            .settings_fade
            .as_ref()
            .map_or(1.0 - to, |fade| fade.shown(now));
        self.layers.settings_fade = Some(fade::Fade::start(now, from, to, whole));
    }

    /// Persist the config to disk after a settings edit - the file is the source of
    /// truth (Hard rule 1). A write failure is logged, not fatal (the in-memory config
    /// still reflects the change for this session).
    fn persist_config(&self) {
        if let Err(err) = self.config.save_default() {
            tracing::warn!(%err, "failed to persist config");
        }
    }

    /// Apply a settings change: the live effects Skelly can do cheaply now (theme and
    /// sidebar re-layout), then persist the file and repaint. Font / cursor / opacity
    /// changes are persisted and take effect on the next launch (live font re-shaping is
    /// a later slice).
    fn apply_setting_change(&mut self, key: &str) {
        match key {
            "appearance.theme" => self.set_theme_live(),
            // A live font change: rebuild the renderer's cell metrics + re-fit the grids.
            "appearance.font_size" | "appearance.line_height" => {
                let (size, line) = (
                    self.config.appearance.font_size,
                    self.config.appearance.line_height,
                );
                if let Some(renderer) = self.renderer.as_mut() {
                    renderer.set_font_size(size, line);
                }
                self.sync_layout();
            }
            "sidebar.mode" => {
                self.sidebar.set_mode(self.config.sidebar.mode);
                self.rail_expanded = false;
                self.sync_layout();
            }
            // The default cursor shape (what the shell shows when no program overrides it) - apply
            // live to every open pane.
            "appearance.cursor" => {
                let cursor = config_cursor_shape(self.config.appearance.cursor);
                for tab in &self.tabs {
                    for term in tab.panes.values() {
                        term.set_default_cursor_shape(cursor);
                    }
                }
            }
            // Layout-affecting toggles: re-fit the grids. Hiding the status line reclaims its
            // rows; the sidebar width shifts the pane viewport.
            "appearance.show_status_line" | "sidebar.width" => self.sync_layout(),
            "git.diff_against" => {
                self.share_review_target();
                if self.git_dock.open {
                    self.read_git_dock();
                }
            }
            "voice.enabled" => {
                if self.config.voice.enabled {
                    self.show_toast("Pi voice bridge enabled for new panes", ToastKind::Info);
                } else {
                    self.clear_voice_bridges();
                }
                self.sync_listening();
                self.sync_layout();
            }
            "voice.listen"
            | "voice.listen_pause_ms"
            | "voice.whisper_program"
            | "voice.model_path"
            | "voice.language"
            | "voice.max_recording_seconds"
            | "voice.listen_hold" => self.restart_listening(),
            _ => {}
        }
        self.persist_config();
        self.request_redraw();
    }

    /// `⇧⌘F` while a dock is open toggles its full-width; returns whether it handled the key.
    fn on_dock_fullwidth_chord(&mut self, key_event: &KeyEvent) -> bool {
        let is_f = matches!(key_event.logical_key.as_ref(), Key::Character(c) if c.eq_ignore_ascii_case("f"));
        if (self.git_dock.open || self.timeline.open)
            && self.modifiers.super_key()
            && self.modifiers.shift_key()
            && is_f
        {
            self.toggle_dock_full_width();
            return true;
        }
        false
    }

    /// Toggle the open right dock between its normal right-side width and full-width (overlaying
    /// the panes). A no-op when no dock is open. The panes keep their layout underneath, so no
    /// re-fit is needed - just a repaint.
    fn toggle_dock_full_width(&mut self) {
        if self.git_dock.open || self.timeline.open {
            self.dock_full_width = !self.dock_full_width;
            self.request_redraw();
        }
    }

    /// Show or hide the sidebar (`⌘B`). The pane viewport changes width, so re-fit the
    /// shells; the chosen mode persists (design §08, Hard rule 1).
    fn toggle_sidebar(&mut self) {
        let (from, was) = (self.shown_spot(Instant::now()), self.sidebar_mode_now());
        self.sidebar.toggle();
        self.rail_expanded = false;
        self.persist_sidebar_mode();
        self.sync_layout();
        self.start_drawer(from, was, motion::PANEL);
        self.request_redraw();
    }

    /// Cycle the sidebar between the full panel and the slim icon rail (`⇧⌘B`, design
    /// §08). The viewport changes width, so re-fit the shells; the mode persists.
    fn cycle_sidebar_mode(&mut self) {
        let (from, was) = (self.shown_spot(Instant::now()), self.sidebar_mode_now());
        self.sidebar.cycle_rail();
        self.rail_expanded = false;
        self.persist_sidebar_mode();
        self.sync_layout();
        self.start_drawer(from, was, motion::PANEL);
        self.request_redraw();
    }

    /// Hover the rail open over the panes, or let it close (design §08, "56px · hover to
    /// expand"), its edge moving at the guide's base pace: quicker than a panel slide, as it
    /// follows the pointer.
    fn set_rail_expanded(&mut self, expanded: bool) {
        let (from, was) = (self.shown_spot(Instant::now()), self.sidebar_mode_now());
        self.rail_expanded = expanded;
        self.start_drawer(from, was, motion::BASE);
        self.request_redraw();
    }

    /// Write the sidebar's current display mode back to the config (the file is the
    /// source of truth, Hard rule 1; the chosen mode persists per workspace) and save it.
    fn persist_sidebar_mode(&mut self) {
        self.config.sidebar.mode = self.sidebar.mode();
        self.persist_config();
    }

    /// Start the background thread that watches **every open tab's repo** working tree, so the
    /// session timeline records the user's edits (design §10.5) - which happen inside the panes
    /// (vim), invisible to Skelly otherwise. It reads the panes' cwds (`pending_cwds`, filled by the
    /// cwd thread), discovers + `status()`es each distinct repo off the UI thread, and posts a
    /// per-repo map via `Wakeup::GitPoll`. A non-repo cwd contributes nothing.
    fn start_git_poll(&mut self) {
        let cwds_slot = Arc::clone(&self.pending_cwds);
        let status_slot = Arc::clone(&self.pending_status);
        let snapshots = Arc::clone(&self.snapshots);
        let interval_ms = Arc::clone(&self.git_poll_ms);
        let wake = Arc::clone(&self.git_poll_wake);
        let generation_slot = Arc::clone(&self.git_generation);
        let review_slot = Arc::clone(&self.review_target);
        let record = self.config.session.timeline;
        let proxy = self.proxy.clone();
        std::thread::spawn(move || loop {
            poll_wait(&interval_ms, &wake);
            let generation = generation_slot.load(Ordering::Relaxed);
            // The working set: every pane's cwd (covers background tabs). Before the first cwd poll
            // fills the map, fall back to the process cwd so the launch repo is watched from cycle 1.
            let mut cwds: Vec<std::path::PathBuf> = cwds_slot
                .lock()
                .map(|g| g.values().cloned().collect())
                .unwrap_or_default();
            if cwds.is_empty() {
                cwds.extend(std::env::current_dir());
            }
            // The dock's repo is read in full, and polled even when no pane is in it.
            let review_target = review_slot.lock().ok().and_then(|g| g.clone());
            cwds.extend(review_target.as_ref().map(|(root, _)| root.clone()));
            // Discover + status each distinct repo once (dedup cwds that share a repo root).
            let mut result: HashMap<std::path::PathBuf, RepoStatus> = HashMap::new();
            let mut roots = HashMap::new();
            for cwd in cwds {
                let Ok(found) = Repo::discover(&cwd) else {
                    continue;
                };
                roots.insert(cwd, found.as_ref().map(|repo| repo.root().to_path_buf()));
                let Some(repo) = found else {
                    continue;
                };
                let root = repo.root().to_path_buf();
                if result.contains_key(&root) {
                    continue; // another cwd already statused this repo this cycle
                }
                if let Ok(status) = repo.status() {
                    let snapshot = record.then(|| snapshots.capture(&root)).flatten();
                    let reading = review_target
                        .as_ref()
                        .filter(|(target, _)| *target == root)
                        .and_then(|&(_, scope)| review::read(&repo, status.clone(), scope).ok());
                    result.insert(
                        root,
                        RepoStatus {
                            status,
                            snapshot,
                            reading,
                        },
                    );
                }
            }
            if let Ok(mut guard) = status_slot.lock() {
                *guard = PolledStatuses {
                    generation,
                    repos: result,
                    roots,
                };
            }
            if proxy.send_event(Wakeup::GitPoll).is_err() {
                break; // the event loop is gone; stop polling.
            }
        });
    }

    /// Point the git-poll thread at the cadence the current UI calls for: a live one while the diff
    /// dock or the timeline is up, the battery-friendly one when both are closed.
    fn sync_poll_cadence(&self) {
        let live = self.git_dock.open || self.timeline.open;
        let interval = if live {
            GIT_POLL_INTERVAL_ACTIVE
        } else {
            GIT_POLL_INTERVAL
        };
        self.git_poll_ms
            .store(interval_ms(interval), Ordering::Relaxed);
    }

    /// Drain the latest per-repo statuses from the poll thread: for each repo, seed its "session
    /// started" anchor on first sight, else record the moment as an edit event into *its* timeline
    /// when its working-tree snapshot moved, and refresh its cached dirty/branch/snapshot. Then
    /// project the active repo's status to the status line and refresh an open diff dock (design
    /// §10.4: the dock is a live view of the working tree, not a snapshot taken when it opened).
    /// Repaints only when something changed.
    fn drain_git_poll(&mut self) {
        let polled = match self.pending_status.lock() {
            Ok(mut g) => std::mem::take(&mut *g),
            Err(_) => return,
        };
        // Read before the UI last changed the repository itself, so it describes a state that no
        // longer exists. Drop it; the next cycle is along in well under a second.
        if polled.generation != self.git_generation.load(Ordering::Relaxed) {
            return;
        }
        let statuses = polled.repos;
        let mut changed = false;
        for (dir, root) in polled.roots {
            changed |= self.repo_roots.get(&dir) != Some(&root);
            self.repo_roots.insert(dir, root);
        }
        let mut dock_reading = None;
        for (
            root,
            RepoStatus {
                status,
                snapshot,
                reading,
            },
        ) in statuses
        {
            if reading.is_some() && self.git_repo.as_ref().map(Repo::root) == Some(root.as_path()) {
                dock_reading = reading;
            }
            let current = dirty_stats(&status);
            let totals = dirty_totals(&status);
            let branch = status.branch.clone();
            if self.timelines.get(&root).is_some_and(|rt| rt.started) {
                // A moved snapshot is the definition of "the codebase changed since the last
                // poll", and the snapshot itself is the restore target that makes the moment
                // rewindable - so every move records one, even if `git status` has nothing new to
                // name it after. A frozen (rewound) repo reports no snapshot, so a rewind records
                // nothing and its baseline stays put for when it returns to now.
                let moved = snapshot.as_ref().is_some_and(|s| {
                    self.timelines
                        .get(&root)
                        .is_none_or(|rt| rt.snapshot.as_ref() != Some(s))
                });
                // Except the repo's first snapshot, when it was seeded without one (the UI seeds
                // without capturing): that is the state its anchor restores to, not an edit.
                let first = moved
                    && self
                        .timelines
                        .get(&root)
                        .is_some_and(|rt| rt.snapshot.is_none());
                if first {
                    if let (Some(rt), Some(tree)) = (self.timelines.get_mut(&root), &snapshot) {
                        tracing::debug!(%tree, "timeline: anchored to the first snapshot");
                        rt.timeline.anchor_restore(tree.clone());
                    }
                    changed = true;
                } else if moved {
                    let baseline = self.timelines.get(&root).map(|rt| &rt.file_stats);
                    let edited = baseline.map_or_else(Vec::new, |b| changed_since(&status, b));
                    let (title, detail) = edit_text(&edited)
                        .unwrap_or_else(|| ("Working tree changed".to_owned(), String::new()));
                    tracing::debug!(files = edited.len(), %title, "timeline: recorded edit");
                    let mut event =
                        SessionEvent::new(Actor::Human, self.elapsed_label(), title, detail);
                    if let Some(tree) = snapshot.clone() {
                        event = event.restoring(tree);
                    }
                    self.record_edit(&root, event);
                    changed = true;
                }
                if let Some(rt) = self.timelines.get_mut(&root) {
                    changed |= rt.dirty != totals || rt.branch != branch;
                    rt.dirty = totals;
                    rt.branch = branch;
                    // The edit baseline and the snapshot are one fact - what the codebase looked
                    // like at the last recorded moment - so they advance together or not at all.
                    // Advancing the baseline on a cycle that saw no snapshot (the poll skipped a
                    // busy store) would leave the *next* moment with nothing left to describe.
                    if let Some(tree) = snapshot {
                        changed |= rt.file_stats != current;
                        rt.file_stats = current;
                        rt.snapshot = Some(tree);
                    }
                }
            } else {
                // First sight: anchor + baseline (pre-session dirt is not counted as an edit).
                self.seed_repo(&root, branch, current, totals, snapshot);
                changed = true;
            }
        }
        // The active directory's repository can change under it (`git init`, a removed
        // worktree); follow the poll's reading of it.
        self.rescope_active_root();
        // The active repo's dirty/branch may have moved; keep the status line coherent (F3).
        self.sync_active_status();
        if let Some(reading) = dock_reading {
            changed |= self.refresh_git_dock_live(reading);
        }
        if changed {
            self.request_redraw();
        }
    }

    /// Reload the open diff dock from a freshly polled `reading` of its repo, so it tracks the
    /// working tree - and the agent's answers to the review - while it is on screen instead of
    /// showing what it read when it opened. Returns whether anything actually changed (an idle
    /// poll must not force a repaint).
    ///
    /// The poll thread did the reading, so the UI thread only compares and swaps it in.
    fn refresh_git_dock_live(&mut self, reading: gitdock::Reading) -> bool {
        // A cycle that began before the dock moved read the review it was on.
        let current = self.git_repo.as_ref().map(Repo::root) == Some(reading.root.as_path())
            && reading.base.scope == self.review_scope();
        if !self.git_dock.open || !current || self.git_dock.matches(&reading) {
            return false;
        }
        self.git_dock.load(reading);
        true
    }

    /// Toggle the git diff dock (`⇧⌘G`). Opening refreshes the repo status and the
    /// selected file's diff; either way the pane viewport changes width, so re-fit the
    /// shells and repaint.
    fn toggle_git_dock(&mut self) {
        let from = self.shown_dock_edge(Instant::now());
        if self.git_dock.open {
            self.git_dock.close();
            self.set_git_repo(None);
        } else {
            // Only one right dock at a time (Hard rule 4): opening the diff closes the timeline and
            // returns to now. Re-read the pane context first so a foreground agent's linked
            // worktree is used even if the background cwd poll has not observed it yet.
            self.close_timeline();
            self.refresh_active_context_now();
            self.git_dock.open();
            self.refresh_git();
        }
        // Opening keeps keyboard focus on the terminal; closing clears the dock focus.
        self.dock_focused = false;
        self.dock_full_width = false;
        self.sync_poll_cadence();
        self.sync_layout();
        self.start_dock_slide(from);
        self.request_redraw();
    }

    /// Toggle the session-timeline dock (`⇧⌘H`). Opening it closes the git dock (Hard rule
    /// 4), records the session-start event if it has not been yet, and snaps to now; either
    /// way the pane viewport changes width, so re-fit the shells and repaint.
    fn toggle_timeline(&mut self) {
        let from = self.shown_dock_edge(Instant::now());
        if self.timeline.open {
            self.close_timeline();
        } else {
            self.git_dock.close();
            self.set_git_repo(None);
            // A foreground agent may have entered a linked worktree since the last poll; scope the
            // timeline synchronously on open so it never flashes/falls back to the primary branch.
            self.refresh_active_context_now();
            self.ensure_active_seeded();
            let branch = self
                .active_root
                .as_ref()
                .and_then(|r| self.timelines.get(r))
                .and_then(|rt| rt.branch.clone());
            self.timeline_open(branch);
            self.reconcile_rewind();
        }
        // Opening keeps keyboard focus on the terminal; closing clears the dock focus.
        self.dock_focused = false;
        self.dock_full_width = false;
        self.sync_poll_cadence();
        self.sync_layout();
        self.start_dock_slide(from);
        self.request_redraw();
    }

    /// Close the timeline dock and return to now (restoring the working tree if it was rewound).
    fn close_timeline(&mut self) {
        if self.timeline.open {
            self.timeline.close();
        }
        self.dock_focused = false;
        self.rewind_off_notified = false;
        self.return_to_now();
        self.sync_poll_cadence();
    }

    /// Append `event` to `root`'s repo timeline (creating it if new). When `root` is the active
    /// repo and the dock cursor was already at now, re-pin it to the new newest, so recording keeps
    /// you at HEAD unless you have scrubbed to a past state. Field-disjoint borrows keep this legal.
    fn record_edit(&mut self, root: &std::path::Path, event: SessionEvent) {
        let active = self.active_root.as_deref() == Some(root);
        // Decide the pin from immutable borrows of disjoint fields, before mutating the map.
        let was_at_now = active && {
            let cursor = self.timeline.selected();
            self.timelines
                .get(root)
                .is_none_or(|rt| rt.timeline.newest().is_none_or(|n| cursor == n))
        };
        let rt = self.timelines.entry(root.to_path_buf()).or_default();
        rt.timeline.record(event);
        let len = rt.timeline.len();
        if active {
            self.timeline.set_duration(self.session_start.elapsed());
            if was_at_now {
                self.timeline.snap_to_newest(len);
            }
        }
    }

    /// Record a git-action event (commit / stage / …) into the *active* repo's timeline, stamped
    /// with the session-relative elapsed time. A no-op outside a repo.
    fn record_event(&mut self, actor: Actor, title: impl Into<String>, detail: impl Into<String>) {
        let Some(root) = self.active_root.clone() else {
            return;
        };
        let mut event = SessionEvent::new(actor, self.elapsed_label(), title, detail);
        // Staging and committing move the index and refs, not the files - so the moment these
        // events restore to is the repo's last observed content snapshot. Never the commit itself:
        // every restore reads Skelly's own store, which holds no commits.
        if let Some(tree) = self.timelines.get(&root).and_then(|rt| rt.snapshot.clone()) {
            event = event.restoring(tree);
        }
        self.record_edit(&root, event);
    }

    /// Record `root`'s one-time "session started" anchor (restorable to the codebase as it was at
    /// launch) and seed its dirty baseline, so pre-session changes aren't mistaken for edits
    /// (design §10.5).
    fn seed_repo(
        &mut self,
        root: &std::path::Path,
        branch: Option<String>,
        tracked: HashMap<String, (u32, u32)>,
        dirty: Option<(u32, u32)>,
        snapshot: Option<String>,
    ) {
        let detail = branch.clone().unwrap_or_else(|| "no repository".to_owned());
        let mut event = SessionEvent::new(
            Actor::System,
            self.elapsed_label(),
            "Session started",
            detail,
        );
        // The anchor restores to the working tree as Skelly first saw it - including whatever was
        // uncommitted then. Without a snapshot yet it waits for the first one: every restore reads
        // Skelly's own store, which holds no commits, so HEAD is never a target it could restore.
        if let Some(target) = snapshot.clone() {
            event = event.restoring(target);
        }
        self.record_edit(root, event);
        let rt = self.timelines.entry(root.to_path_buf()).or_default();
        rt.started = true;
        rt.file_stats = tracked;
        rt.dirty = dirty;
        rt.branch = branch;
        rt.snapshot = snapshot;
    }

    /// Synchronously seed the active repo if it has not been, so opening the timeline shows its
    /// anchor before the first background poll for that repo lands. Reads the repo's status but
    /// takes no snapshot: a first capture hashes every file, which takes tens of seconds in a large
    /// repository, so the anchor becomes restorable when the poll's first snapshot arrives.
    fn ensure_active_seeded(&mut self) {
        let Some(root) = self.active_root.clone() else {
            return;
        };
        if self.timelines.get(&root).is_some_and(|rt| rt.started) {
            return;
        }
        let (branch, tracked, dirty) = match Repo::discover(&root) {
            Ok(Some(repo)) => {
                let status = repo.status().ok();
                let branch = status.as_ref().and_then(|s| s.branch.clone());
                let (tracked, dirty) = status.map_or_else(
                    || (HashMap::new(), None),
                    |s| (dirty_stats(&s), dirty_totals(&s)),
                );
                (branch, tracked, dirty)
            }
            _ => (None, HashMap::new(), None),
        };
        self.seed_repo(&root, branch, tracked, dirty, None);
    }

    /// A short session-relative time label (`M:SS` into the session) for a recorded event.
    fn elapsed_label(&self) -> String {
        let secs = self.session_start.elapsed().as_secs();
        format!("{}:{:02}", secs / 60, secs % 60)
    }

    /// Open the dock over the active repo's log (borrow contained to disjoint fields).
    fn timeline_open(&mut self, branch: Option<String>) {
        let log = active_log(
            self.active_root.as_deref(),
            &self.timelines,
            &self.empty_timeline,
        );
        self.timeline.open(log, branch);
    }

    /// Reset the dock cursor to the active repo's now, adopting its branch for the summary.
    fn timeline_reset_to_now(&mut self, branch: Option<String>) {
        let log = active_log(
            self.active_root.as_deref(),
            &self.timelines,
            &self.empty_timeline,
        );
        self.timeline.reset_to_now(log, branch);
    }

    /// Move the timeline selection by `delta` over the active repo's log. Returns whether it moved.
    fn timeline_move_selection(&mut self, delta: i32) -> bool {
        let log = active_log(
            self.active_root.as_deref(),
            &self.timelines,
            &self.empty_timeline,
        );
        self.timeline.move_selection(log, delta)
    }

    /// Select event `index` in the active repo's log. Returns whether the selection moved.
    fn timeline_select_index(&mut self, index: usize) -> bool {
        let log = active_log(
            self.active_root.as_deref(),
            &self.timelines,
            &self.empty_timeline,
        );
        self.timeline.select(log, index)
    }

    /// The selected event's time label, for the "restored to …" toast.
    fn timeline_selected_label(&self) -> String {
        let log = active_log(
            self.active_root.as_deref(),
            &self.timelines,
            &self.empty_timeline,
        );
        log.events()
            .get(self.timeline.selected())
            .map_or_else(|| "that moment".to_owned(), |e| e.time.clone())
    }

    /// Snap the timeline selection to now over the active repo's log. Returns whether it moved.
    fn timeline_select_now(&mut self) -> bool {
        let log = active_log(
            self.active_root.as_deref(),
            &self.timelines,
            &self.empty_timeline,
        );
        self.timeline.select_now(log)
    }

    /// Whether the timeline selection is at now (HEAD) over the active repo's log.
    fn timeline_at_now(&self) -> bool {
        let log = active_log(
            self.active_root.as_deref(),
            &self.timelines,
            &self.empty_timeline,
        );
        self.timeline.selection_is_now(log)
    }

    /// The restorable commit for the current timeline selection over the active repo's log.
    fn timeline_restore(&self) -> Option<String> {
        let log = active_log(
            self.active_root.as_deref(),
            &self.timelines,
            &self.empty_timeline,
        );
        self.timeline.selected_restore(log)
    }

    /// Project the status-line branch + dirty from the active repo's last-known status - the single
    /// source (F3), so the status line always describes the same repo as the shown cwd.
    fn sync_active_status(&mut self) {
        let rt = self
            .active_root
            .as_ref()
            .and_then(|r| self.timelines.get(r));
        self.status_dirty = rt.and_then(|t| t.dirty);
        self.status_branch = rt.and_then(|t| t.branch.clone());
    }

    /// Reconcile the working tree to the timeline's current selection **in the active repo**
    /// (ADR-0008): at now, return to now; on a past moment, restore that moment's snapshot so the
    /// files on disk really are what they were then - which is the whole point of scrubbing.
    ///
    /// Non-destructive in the way that matters (Hard rule 3): the restore runs entirely inside
    /// Skelly's own object store, so HEAD, every ref, and the repository's index are untouched,
    /// and the live state it replaces is captured first and parked, so
    /// [`return_to_now`](Self::return_to_now) puts it back byte for byte. The rewind worker does
    /// the `git` work and reports back on [`Wakeup::Rewind`]; a failure leaves the working tree
    /// where it was rather than half-applied.
    fn reconcile_rewind(&mut self) {
        if self.timeline_at_now() {
            self.return_to_now();
            return;
        }
        let Some(tree) = self.timeline_restore() else {
            self.return_to_now();
            return;
        };
        let Some(root) = self.active_root.clone() else {
            tracing::warn!("cannot rewind: no active repository");
            return;
        };
        // A rewind the user could not undo is not one Skelly offers (`session.shadow_worktree`).
        // The dock still scrubs so the log is browsable; say once why the files are not following.
        if !self.config.session.shadow_worktree {
            if !self.rewind_off_notified {
                self.rewind_off_notified = true;
                self.show_toast(
                    "Rewind is off - enable session.shadow_worktree".to_owned(),
                    ToastKind::Info,
                );
            }
            return;
        }
        let label = self.timeline_selected_label();
        self.rewinder.request(Target::Past { root, tree, label });
    }

    /// Put the working tree back to the live state a rewind replaced, and let the poll thread
    /// resume snapshotting the repo. Never waits, and costs the worker nothing when not rewound,
    /// so it is safe to over-call from every close / repo-change path.
    fn return_to_now(&self) {
        self.rewinder.request(Target::Now);
    }

    /// Tell the user what the rewind worker made of their scrubbing: where the first step away
    /// from now landed (and how to get back), or why the files did not follow.
    fn drain_rewind(&mut self) {
        while let Ok(outcome) = self.rewind_outcomes.try_recv() {
            let (message, kind) = match outcome {
                snapshots::Outcome::Rewound(moment) => (
                    format!("Restored to {moment} - \u{2325}\u{2318}0 to return to now"),
                    ToastKind::Info,
                ),
                snapshots::Outcome::Failed(err) => {
                    (format!("Rewind failed: {err}"), ToastKind::Error)
                }
                snapshots::Outcome::NotReturned(err) => {
                    (format!("Return to now failed: {err}"), ToastKind::Error)
                }
            };
            self.show_toast(message, kind);
        }
    }

    /// The active tab's focused-pane working directory (absolute) - the repo the git diff dock
    /// scopes to (design §10.4 "Scoped to the active tab's repo"). Read from the pane's foreground
    /// job when one is running, else its shell; this keeps agent-created linked worktrees distinct
    /// from the parent shell's main checkout. Used for startup and an immediate re-scope whenever a
    /// git feature opens; a transient read failure retains cached [`active_cwd`](Self::active_cwd)
    /// before finally falling back to the process cwd.
    fn active_pane_cwd(&self) -> std::path::PathBuf {
        let ws = self.active_tab();
        ws.panes
            .get(&ws.tree.focused())
            .and_then(Terminal::cwd_pid)
            .and_then(process_cwd)
            // A transient process lookup failure keeps the last valid pane context rather than
            // falling back from a linked worktree to Skelly's own launch checkout.
            .or_else(|| self.active_cwd.clone())
            .unwrap_or_else(|| {
                std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
            })
    }

    /// Refresh the git diff dock from the active tab's focused-pane repo (design §10.4), so it
    /// follows the selected tab / its cwd. Scopes to the cached [`active_cwd`](Self::active_cwd)
    /// (the last *successfully* polled cwd, so a transient read failure never re-points the dock at
    /// the launch dir), seeding it from a fresh read only before the first poll lands. Caches the
    /// repo, then moves the dock to it and has its changes and review read off the UI thread.
    fn refresh_git(&mut self) {
        let start = self
            .active_cwd
            .clone()
            .unwrap_or_else(|| self.active_pane_cwd());
        match self.repo_root_of(&start) {
            Ok(Some(root)) => {
                // The status-line dirty/branch are projected from the git-poll thread's per-repo
                // cache (`sync_active_status`), not written here - the dock owns only the dock.
                self.set_git_repo(Some(Repo::at(root)));
                self.read_git_dock();
            }
            Ok(None) => {
                self.git_dock.set_no_repo();
                self.set_git_repo(None);
            }
            Err(err) => {
                self.git_dock.set_error(err.to_string());
                self.set_git_repo(None);
            }
        }
    }

    /// The root of the repository `cwd` is in, `None` outside one, found without running `git`
    /// for any cwd a poll has reported: the git poll's last reading of `cwd`, else what the cwd
    /// poll found when it first reported it. Only a cwd read outside the polls (opening a git
    /// feature reads the pane's cwd afresh) is discovered here. The git poll corrects a root
    /// that moves under a directory (`git init`, a removed worktree).
    fn repo_root_of(
        &mut self,
        cwd: &std::path::Path,
    ) -> Result<Option<std::path::PathBuf>, skelly_session::GitError> {
        if let Some(root) = self.repo_roots.get(cwd) {
            return Ok(root.clone());
        }
        let polled = self
            .polled_roots
            .lock()
            .ok()
            .and_then(|g| g.get(cwd).cloned());
        let root = match polled {
            Some(root) => root,
            None => Repo::discover(cwd)?.map(|repo| repo.root().to_path_buf()),
        };
        self.repo_roots.insert(cwd.to_path_buf(), root.clone());
        Ok(root)
    }

    /// Move the dock to its repository's review and have the dock reader read it. Until the
    /// reading lands the dock shows what it last read of that review, or that it is reading it.
    fn read_git_dock(&mut self) {
        let Some(root) = self.git_repo.as_ref().map(|repo| repo.root().to_path_buf()) else {
            return;
        };
        let scope = self.review_scope();
        self.git_dock.move_to(root.clone(), scope);
        self.dock_reader.request(dockread::Request {
            root,
            scope,
            generation: self.git_generation.load(Ordering::Relaxed),
        });
    }

    /// Show what the dock reader read, if the dock still wants it: its repository, in the review
    /// the config asks for, with no change made by the UI since (after one, the UI read it
    /// again itself).
    fn drain_dock_reads(&mut self) {
        while let Ok(done) = self.dock_reads.try_recv() {
            let request = done.request;
            tracing::debug!(
                root = %request.root.display(),
                millis = done.took.as_millis(),
                "git dock read"
            );
            let wanted = self.git_dock.open
                && self.git_repo.as_ref().map(Repo::root) == Some(request.root.as_path())
                && request.scope == self.review_scope()
                && request.generation == self.git_generation.load(Ordering::Relaxed);
            if !wanted {
                continue;
            }
            match done.reading {
                Ok(reading) if self.git_dock.matches(&reading) => continue,
                Ok(reading) => self.git_dock.load(reading),
                Err(err) => self.git_dock.set_error(err),
            }
            self.request_redraw();
        }
    }

    /// Cache the dock's repository, and point the git-poll thread's full reading at it. The
    /// base drop-down lists another repository's branches, so it closes when this one goes.
    fn set_git_repo(&mut self, repo: Option<Repo>) {
        let same = matches!((&self.git_repo, &repo), (Some(a), Some(b)) if a.root() == b.root());
        if !same {
            self.close_base_picker();
        }
        self.git_repo = repo;
        self.share_review_target();
    }

    /// Point the git-poll thread's full reading at the dock's repository, in the review the
    /// config asks for.
    fn share_review_target(&self) {
        if let Ok(mut target) = self.review_target.lock() {
            *target = self
                .git_repo
                .as_ref()
                .map(|r| (r.root().to_path_buf(), self.review_scope()));
        }
    }

    /// The review the git dock shows, as the config sets it (`git.diff_against`).
    fn review_scope(&self) -> Scope {
        match self.config.git.diff_against {
            DiffAgainst::Head => Scope::Uncommitted,
            DiffAgainst::Branch => Scope::Branch,
        }
    }

    /// Show `scope`'s review in the git dock: set `git.diff_against`, the setting the dock's
    /// control and `b` are a view of (Hard rule 1), and save it, as a settings edit does.
    fn set_review_scope(&mut self, scope: Scope) {
        if scope == self.review_scope() {
            return;
        }
        self.config.git.diff_against = match scope {
            Scope::Uncommitted => DiffAgainst::Head,
            Scope::Branch => DiffAgainst::Branch,
        };
        self.apply_setting_change("git.diff_against");
    }

    /// Drop down the branches the branch review can be against, under the dock's base field
    /// (`⇧B`, or a click on the field), switching to the branch review first. A detached `HEAD`
    /// has no branch to keep a choice for, which a toast says instead.
    fn open_base_picker(&mut self) {
        let Some(repo) = self.git_repo.clone() else {
            return;
        };
        let Some(branch) = self.git_dock.branch().map(str::to_owned) else {
            self.show_toast(
                "Check out a branch to choose what it is reviewed against",
                ToastKind::Info,
            );
            return;
        };
        let names = match repo.branch_names() {
            Ok(names) => names,
            Err(err) => {
                self.show_toast(format!("Cannot list the branches: {err}"), ToastKind::Error);
                return;
            }
        };
        let current = repo
            .chosen_base(&branch)
            .map_or(Pick::Default, Pick::Branch);
        self.set_review_scope(Scope::Branch);
        self.base_picker = Some(BasePicker::new(branch, repo.base_branch(), names, current));
        self.git_dock.set_picking_base(true);
        self.request_redraw();
    }

    /// Close the base drop-down without choosing.
    fn close_base_picker(&mut self) {
        if self.base_picker.take().is_some() {
            self.git_dock.set_picking_base(false);
            self.request_redraw();
        }
    }

    /// Review the branch against `pick`: keep the choice in git (`branch.<name>.gh-merge-base`,
    /// which `gh pr create` reads too), close the drop-down and reload the dock. A failure is a
    /// toast.
    fn choose_base(&mut self, pick: &Pick) {
        let Some(picker) = self.base_picker.take() else {
            return;
        };
        self.git_dock.set_picking_base(false);
        self.request_redraw();
        if pick == picker.current() {
            return;
        }
        let Some(repo) = self.git_repo.clone() else {
            return;
        };
        let base = match pick {
            Pick::Default => None,
            Pick::Branch(name) => Some(name.as_str()),
        };
        if let Err(err) = repo.choose_base(picker.branch(), base) {
            self.show_toast(
                format!("Cannot choose the base branch: {err}"),
                ToastKind::Error,
            );
        }
        self.reload_git_dock();
    }

    /// Keys while the base drop-down is open: typing filters the branches (`⌘V` pastes), `⌫`
    /// deletes, `↑/↓` and `PageUp/PageDown` move the highlight, `↩` picks it, and `Esc` closes
    /// the drop-down. Captured while open.
    fn on_base_picker_key(&mut self, key_event: &KeyEvent) {
        let command = self.modifiers.super_key() || self.modifiers.control_key();
        let key = key_event.logical_key.as_ref();
        match key {
            Key::Named(NamedKey::Escape) => return self.close_base_picker(),
            Key::Named(NamedKey::Enter) => {
                if let Some(pick) = self
                    .base_picker
                    .as_ref()
                    .and_then(BasePicker::selected_pick)
                {
                    self.choose_base(&pick);
                }
                return;
            }
            _ => {}
        }
        let paste = match key {
            Key::Character(ch) if command && ch.eq_ignore_ascii_case("v") => {
                self.clipboard.as_mut().and_then(|c| c.get_text().ok())
            }
            _ => None,
        };
        let Some(picker) = self.base_picker.as_mut() else {
            return;
        };
        match key {
            Key::Named(NamedKey::ArrowUp) => picker.move_selection(-1),
            Key::Named(NamedKey::ArrowDown) => picker.move_selection(1),
            Key::Named(NamedKey::PageUp) => picker.page(-1),
            Key::Named(NamedKey::PageDown) => picker.page(1),
            Key::Named(NamedKey::Backspace) => picker.backspace(),
            _ if command => {
                if let Some(text) = paste {
                    picker.type_text(&text);
                }
            }
            _ => {
                if let Some(text) = &key_event.text {
                    picker.type_text(text);
                }
            }
        }
        self.request_redraw();
    }

    /// The pointer moved while the base drop-down is open: highlight the row under it.
    fn on_base_picker_pointer(&mut self) {
        let Some(panel) = self.base_picker_panel() else {
            return;
        };
        let (px, py) = point_f32(self.pointer);
        let scale = scale32(self.scale);
        if self
            .base_picker
            .as_mut()
            .is_some_and(|p| p.hover(panel, scale, px, py))
        {
            self.request_redraw();
        }
    }

    /// A press while the base drop-down is open: a row picks its branch, and anywhere else
    /// closes the drop-down (the field too, so a second click on it closes what the first
    /// opened). A release does nothing.
    fn on_base_picker_click(&mut self, state: ElementState) {
        if state != ElementState::Pressed {
            return;
        }
        let (px, py) = point_f32(self.pointer);
        let scale = scale32(self.scale);
        let Some(panel) = self.base_picker_panel() else {
            return self.close_base_picker();
        };
        if !voicebar::contains(panel, (px, py)) {
            return self.close_base_picker();
        }
        let pick = self.base_picker.as_mut().and_then(|picker| {
            let row = picker.hit(panel, scale, px, py)?;
            picker.pick_at(row)
        });
        if let Some(pick) = pick {
            self.choose_base(&pick);
        }
    }

    /// Initialize a git repository in the active tab's focused-pane cwd (the git dock's "Init
    /// repo" empty-state action, design §12 "Not a git repo") and refresh the dock to show the
    /// new, empty repo. A failure surfaces in the dock's error line.
    fn init_repo(&mut self) {
        let start = self.active_pane_cwd();
        match Repo::init(&start) {
            Ok(repo) => {
                self.repo_roots
                    .insert(start, Some(repo.root().to_path_buf()));
                self.refresh_git();
            }
            Err(err) => self.git_dock.set_error(err.to_string()),
        }
        self.request_redraw();
    }

    /// Map the pointer to a sidebar row action, or `None` if it isn't over the sidebar.
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "the row index is computed from a guarded non-negative offset"
    )]
    fn sidebar_hit(&self) -> Option<sidebar::Hit> {
        if !self.sidebar.visible() {
            return None;
        }
        let (px, py) = point_f32(self.pointer);
        if px >= self.sidebar_width_px() {
            return None;
        }
        let scale = scale32(self.scale);
        let chips = self.workspace_chips();
        let layout = self.tab_layout();
        // Layout only depends on the counts + group spans, so glyph placeholders and empty
        // title/running slices are fine here (the real strings feed rendering, not hit-testing).
        let pinned_glyphs = vec!['\u{2022}'; layout.pinned.len()];
        let groups: Vec<sidebar::GroupSpan> = layout
            .spans
            .iter()
            .map(|s| sidebar::GroupSpan {
                key: s.key,
                name: &s.name,
                collapsed: s.collapsed,
                start: s.start,
                len: s.len,
            })
            .collect();
        let view = sidebar::View {
            tab_count: layout.ordered.len(),
            active_tab: layout
                .ordered
                .iter()
                .position(|&i| i == self.active)
                .unwrap_or(usize::MAX),
            chips: &chips,
            active_chip: self.active_workspace,
            chip_first: self.chip_first,
            reveal_chip: false,
            pinned: &pinned_glyphs,
            active_pinned: layout.pinned.iter().position(|&i| i == self.active),
            groups: &groups,
            tab_running: &[],
            tab_titles: &[],
            tab_keys: &[],
            rail: self.sidebar_rail_now(),
            top_inset: self.content_top() / scale,
            settings_attention: self.agents.attention(),
        };
        let panel = PxRect {
            x: 0.0,
            y: 0.0,
            w: self.sidebar_width_px(),
            h: dim_f32(self.size.1),
        };
        // The sidebar reports positions within the ordered list; map them back to real tab
        // indices (a pinned-tile click just activates that tab). Group-header hits pass through.
        match sidebar::hit(&view, panel, scale, px, py) {
            Some(sidebar::Hit::Tab(pos)) => layout.ordered.get(pos).copied().map(sidebar::Hit::Tab),
            Some(sidebar::Hit::Pinned(gi)) => layout.pinned.get(gi).copied().map(sidebar::Hit::Tab),
            other => other,
        }
    }

    /// Run a sidebar utility-bar toggle (design §08 #7). Each is a second entry point to an
    /// existing command; the theme icon flips the theme family between its dark and light
    /// variants.
    fn on_util_action(&mut self, action: sidebar::UtilAction) {
        match action {
            sidebar::UtilAction::Settings => self.open_settings(),
            sidebar::UtilAction::Theme => {
                self.choose_theme(skelly_render::toggled(&self.config.appearance.theme));
            }
            sidebar::UtilAction::Timeline => self.toggle_timeline(),
            sidebar::UtilAction::Git => self.toggle_git_dock(),
        }
    }

    /// Copy the current selection to the clipboard.
    fn copy_selection(&mut self) {
        let Some((id, sel)) = self.active_tab().selection else {
            return;
        };
        let Some(term) = self.active_tab().panes.get(&id) else {
            return;
        };
        let text = selection_text(sel, &term.cells());
        if text.is_empty() {
            return;
        }
        if let Some(clipboard) = self.clipboard.as_mut() {
            if let Err(err) = clipboard.set_text(text) {
                tracing::warn!(%err, "clipboard copy failed");
            }
        }
    }

    /// Disable every bridge, including those in inactive workspaces.
    fn clear_voice_bridges(&mut self) {
        self.cancel_dictation("Voice disabled");
        self.end_conversation();
        self.voice_transcript = None;
        for tab in &mut self.tabs {
            tab.voice_bridges.clear();
        }
        for workspace in &mut self.workspaces {
            if let Some((tabs, _, _)) = &mut workspace.stash {
                for tab in tabs {
                    tab.voice_bridges.clear();
                }
            }
        }
    }

    /// Exercise the same safe insertion used by dictation, without recording audio.
    /// A missing or changed Pi session is an error, never a fallback to PTY input.
    fn voice_insert_clipboard(&mut self) {
        let Some(text) = self.clipboard.as_mut().and_then(|c| c.get_text().ok()) else {
            self.show_toast("Clipboard text is unavailable", ToastKind::Error);
            return;
        };
        let result = (|| {
            let tab = self.active_tab();
            let bridge = tab
                .voice_bridges
                .get(&tab.tree.focused())
                .ok_or_else(|| std::io::Error::other("Enable Voice and open a new pane first"))?;
            let target = bridge
                .snapshot()?
                .target
                .ok_or_else(|| std::io::Error::other("No Pi bridge connected in this pane"))?;
            if !target.is_foreground(
                tab.panes
                    .get(&tab.tree.focused())
                    .and_then(Terminal::cwd_pid),
            ) {
                return Err(std::io::Error::other(
                    "The connected Pi is not this pane\'s foreground process",
                ));
            }
            bridge.send(&target, skelly_voice::bridge::Action::Insert { text })
        })();
        if let Err(err) = result {
            self.show_toast(err.to_string(), ToastKind::Error);
        }
    }

    /// Drain bounded acknowledgments for all panes; only the active pane owns UI feedback.
    fn drain_voice(&mut self) {
        self.drain_dictation();
        let active_pane = self.active_tab().tree.focused();
        let mut feedback = None;
        for (index, tab) in self.tabs.iter_mut().enumerate() {
            // A dead shell cannot retain a usable endpoint for orphaned descendants.
            tab.voice_bridges.retain(|id, _| {
                tab.panes
                    .get(id)
                    .is_some_and(|term| term.exit_status().is_none())
            });
            for (id, bridge) in &tab.voice_bridges {
                while let Ok(Some(reply)) = bridge.take_reply() {
                    if index == self.active && *id == active_pane {
                        feedback = Some(if reply.accepted {
                            (
                                match reply.operation {
                                    skelly_voice::bridge::Operation::Insert => {
                                        "Inserted into Pi draft (not sent)"
                                    }
                                    skelly_voice::bridge::Operation::Prompt => {
                                        "Spoken turn dispatched to Pi"
                                    }
                                    skelly_voice::bridge::Operation::Abort => {
                                        "Pi cancellation requested; completed actions remain"
                                    }
                                }
                                .to_owned(),
                                ToastKind::Success,
                            )
                        } else {
                            (
                                reply
                                    .error
                                    .unwrap_or_else(|| "Pi rejected the input".into()),
                                ToastKind::Error,
                            )
                        });
                    }
                }
            }
        }
        for workspace in &mut self.workspaces {
            if let Some((tabs, _, _)) = &mut workspace.stash {
                for tab in tabs {
                    tab.voice_bridges.retain(|id, _| {
                        tab.panes
                            .get(id)
                            .is_some_and(|term| term.exit_status().is_none())
                    });
                    for bridge in tab.voice_bridges.values() {
                        while matches!(bridge.take_reply(), Ok(Some(_))) {}
                    }
                }
            }
        }
        if let Some((message, kind)) = feedback {
            self.show_toast(message, kind);
        }
        // Connection/modal/busy changes also update the per-pane controls without PTY output.
        self.request_redraw();
    }

    /// Paste the clipboard contents into the focused pane's shell.
    fn paste(&mut self) {
        let Some(text) = self.clipboard.as_mut().and_then(|c| c.get_text().ok()) else {
            return;
        };
        if let Some(term) = self.focused_term() {
            term.scroll_to_bottom();
            term.write(text.as_bytes());
        }
    }

    /// Insert a file dropped onto the window at the focused pane's prompt (design intent:
    /// dragging a screenshot into a pane running Claude Code / Pi, which then attaches it as
    /// `[Image #N]`). The shell-escaped path is written as terminal input followed by a space -
    /// the same wire behavior as other terminals, so a TUI recognizes it as a dropped file and
    /// the space separates it from the next drop or typed text. winit delivers one event per
    /// file with no drop position, so it targets the focused pane.
    fn on_file_dropped(&mut self, path: &std::path::Path) {
        let mut input = shell_escape_path(path);
        input.push(' ');
        if let Some(term) = self.focused_term() {
            term.scroll_to_bottom();
            term.write(input.as_bytes());
        }
        self.request_redraw();
    }

    /// Type `text` into the focused pane's shell (the palette's `/` file-entry insert, §10.8):
    /// the user picks a file and its path lands at the prompt to complete a command.
    fn type_into_focused(&mut self, text: &str) {
        if let Some(term) = self.focused_term() {
            term.scroll_to_bottom();
            term.write(text.as_bytes());
        }
        self.request_redraw();
    }

    /// The focused pane's absolute cwd from the latest cwd poll, falling back to the app-level
    /// active cwd, or `None` before the first poll. Seeds a new pane's inherited working directory.
    fn focused_pane_abs_cwd(&self) -> Option<std::path::PathBuf> {
        let ws = self.active_tab();
        let pid = ws.panes.get(&ws.tree.focused()).and_then(Terminal::cwd_pid);
        pid.and_then(|pid| {
            self.pending_cwds
                .lock()
                .ok()
                .and_then(|g| g.get(&pid).cloned())
        })
        .or_else(|| self.active_cwd.clone())
    }

    /// Apply a pane-tree operation, then reconcile terminals and request a repaint.
    fn apply_pane_action(&mut self, action: PaneAction) {
        // Closing the only pane closes the whole tab (design edge state "Close last pane":
        // the only pane closing closes the tab; the only tab closing shows the empty state).
        if matches!(action, PaneAction::Close) && self.active_tab().tree.count() == 1 {
            self.close_tab();
            return;
        }
        // A new pane inherits the focused pane's cwd, so it opens in the same directory (design
        // §11, `[panes] split_inherits_cwd`). Captured before opening moves focus to the new pane;
        // armed only once the action applies, so it can never leak onto an unrelated later spawn.
        // `sync_layout` consumes it when it spawns that pane's shell.
        let inherit = (action == PaneAction::Open && self.config.panes.split_inherits_cwd)
            .then(|| self.focused_pane_abs_cwd())
            .flatten();
        let changed = self.change_tree(|tree| match action {
            PaneAction::Open => {
                tree.open();
                true
            }
            PaneAction::Focus(dir) => tree.focus(dir),
            PaneAction::FocusIndex(index) => tree
                .panes()
                .get(index)
                .is_some_and(|&id| tree.set_focus(id)),
            PaneAction::Close => tree.close(),
            PaneAction::Zoom => {
                tree.zoom_toggle();
                true
            }
        });
        if changed {
            self.inherit_cwd = inherit;
            self.after_pane_change();
        }
    }

    /// Change the active tab's pane tree with `change`, which reports whether it changed
    /// anything, and move the camera from what the tab showed to its new resting view
    /// (ADR-0011). Returns whether the tree changed.
    fn change_tree(&mut self, change: impl FnOnce(&mut PaneTree) -> bool) -> bool {
        let now = Instant::now();
        let ws = self.active_tab_mut();
        let before = zoom::Before::capture(&ws.tree, zoom::shown(&ws.tree, ws.zoom, now));
        if !change(&mut ws.tree) {
            return false;
        }
        ws.zoom = zoom::after_change(&ws.tree, before, ws.zoom, now);
        true
    }

    /// Follow a change to the active tab's pane tree: drop the selection, reconcile the
    /// terminals, and repaint.
    fn after_pane_change(&mut self) {
        let ws = self.active_tab_mut();
        ws.selection = None;
        ws.activated = true; // operating on panes means the tab is in use; clear its empty state
        self.sync_layout();
        // A focus/close/zoom may have changed which pane is focused; follow its repo at once
        // (a differently-`cd`'d pane) instead of lagging the next poll.
        self.rescope_active();
        self.request_redraw();
    }

    /// Follow a trackpad pinch (ADR-0011): spreading two fingers over a pane zooms the view
    /// into it and pinching them zooms back out to the spiral. The view tracks the fingers and,
    /// once they lift, settles on whichever of the two fits best.
    fn on_pinch(&mut self, delta: f64, phase: TouchPhase) {
        let now = Instant::now();
        match phase {
            TouchPhase::Started => {
                let Some((under, _)) = self.uncovered_pane_at_pointer() else {
                    return;
                };
                let ws = self.active_tab_mut();
                let shown = zoom::shown(&ws.tree, ws.zoom, now);
                let Some(mut pinch) = zoom::Pinch::begin(&ws.tree, Some(under), shown) else {
                    return;
                };
                pinch.update(delta);
                ws.zoom = Some(zoom::Motion::Pinch(pinch));
                self.pinching = true;
            }
            TouchPhase::Moved => {
                if !self.pinching {
                    return;
                }
                if let Some(zoom::Motion::Pinch(pinch)) = &mut self.active_tab_mut().zoom {
                    pinch.update(delta);
                }
            }
            TouchPhase::Ended | TouchPhase::Cancelled => {
                self.pinching = false;
                if self.release_pinch(phase == TouchPhase::Ended, now) {
                    self.after_pane_change();
                }
            }
        }
        self.request_redraw();
    }

    /// Let go of the active tab's pinch, if it has one: `ended` settles on the view that fits
    /// best, otherwise it springs back. Returns whether the pane tree changed.
    fn release_pinch(&mut self, ended: bool, now: Instant) -> bool {
        let ws = self.active_tab_mut();
        let Some(zoom::Motion::Pinch(pinch)) = ws.zoom else {
            return false;
        };
        let (glide, changed) = pinch.release(&mut ws.tree, ended, now);
        ws.zoom = Some(glide);
        changed
    }

    /// A two-finger double-tap on the trackpad (macOS smart zoom) zooms into the pane under
    /// the pointer, or back out of the zoomed pane (ADR-0011).
    fn on_double_tap(&mut self) {
        let Some((id, _)) = self.uncovered_pane_at_pointer() else {
            return;
        };
        let changed = self.change_tree(|tree| {
            if !tree.is_zoomed() {
                if tree.count() < 2 {
                    return false;
                }
                tree.set_focus(id);
            }
            tree.zoom_toggle();
            true
        });
        if changed {
            self.after_pane_change();
        }
    }

    /// Ask the window to repaint, if it exists.
    fn request_redraw(&self) {
        if let Some(window) = self.window.as_ref() {
            window.request_redraw();
        }
    }

    /// Re-resolve every theme-derived surface from the current `config.appearance.theme`
    /// and repaint (Hard rule 2: switching theme repaints everything live). The ANSI
    /// palette stays a separate concept from the UI tokens; both currently key off the
    /// one theme name. Assumes the config already holds the desired theme.
    fn set_theme_live(&mut self) {
        let name = self.config.appearance.theme.clone();
        self.theme = Theme::resolve(&name);
        self.ansi_palette = AnsiPalette::resolve(&name);
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.set_theme(&name);
        }
        self.request_redraw();
    }

    /// Switch the active UI theme by name: set it in the in-memory config, then repaint live.
    /// It does not save the file, so onboarding can preview a theme before the user starts.
    fn apply_theme(&mut self, name: &str) {
        if self.config.appearance.theme == name {
            return;
        }
        name.clone_into(&mut self.config.appearance.theme);
        self.set_theme_live();
    }

    /// Switch the theme from a command (a palette theme command or the sidebar toggle) and save
    /// the config, as a settings edit does (the file is the source of truth, Hard rule 1).
    fn choose_theme(&mut self, name: &str) {
        self.apply_theme(name);
        self.persist_config();
    }

    /// Open a new tab (its own pane tree + fresh shell) and switch to it.
    fn new_tab(&mut self) {
        self.tabs.push(Tab::new());
        self.active = self.tabs.len() - 1;
        self.selecting = false;
        self.sync_layout(); // spawns the new tab's initial shell, sized to the viewport
        self.request_redraw();
    }

    /// Close the active tab, dropping its shells (each dropped `Terminal` kills its shell).
    /// Closing the **last** tab does not quit (design edge state): it resets to a fresh
    /// empty tab that shows the empty state, so the window always holds at least one tab.
    fn close_tab(&mut self) {
        // Remember the closed tab's title for `⇧⌘T` reopen, but only if it was meaningfully
        // named (a custom name or a running command) - a bare "Tab N" is not worth reopening.
        let title = self.tab_titles().get(self.active).cloned();
        if let Some(title) = title {
            let tab = &self.tabs[self.active];
            if tab.custom_title.is_some() || tab.job_name.is_some() {
                self.closed_titles.push(title);
            }
        }
        let count = self.tabs.len();
        if count <= 1 {
            // Never quit: replace the only tab with a pristine one (the old tab drops, so
            // its shells are killed) and show the empty state.
            self.tabs[self.active] = Tab::new();
        } else {
            self.tabs.remove(self.active);
            self.active = index_after_close(self.active, count);
        }
        // Closing a tab may empty its group; keep the group list dense (design §08 #5).
        self.prune_empty_groups();
        self.selecting = false;
        // Re-fit the now-visible tab (it may have been sized for an earlier window) and
        // spawn the fresh tab's shell.
        self.sync_layout();
        self.request_redraw();
    }

    /// Request closing the focused pane (`⌥w`). If a foreground job is running in it, arm
    /// the confirm modal instead of closing (design §12 "Process running on close"); the
    /// user confirms with `Enter` or a second `⌥w`.
    fn request_close_pane(&mut self) {
        self.request_close(CloseTarget::Pane);
    }

    /// Request closing the active tab (`⌘W`). If any of its panes has a foreground job,
    /// arm the confirm modal instead of closing.
    fn request_close_tab(&mut self) {
        self.request_close(CloseTarget::Tab);
    }

    /// Shared close gate: close immediately when nothing is running, else arm the confirm
    /// modal (with the same rise-in entrance as the palette). Removing a workspace always
    /// asks - it closes every tab in it.
    fn request_close(&mut self, target: CloseTarget) {
        let confirm = match (self.foreground_job_name(target), target) {
            (Some(process), _) => Some(Confirm::new(target, process)),
            (None, CloseTarget::Workspace(w)) => self.workspaces.get(w).map(|ws| {
                Confirm::remove_workspace(w, ws.name.clone(), self.workspace_tabs(w).len())
            }),
            (None, _) => None,
        };
        let Some(confirm) = confirm else {
            self.perform_close(target);
            return;
        };
        self.confirm = Some(confirm);
        let from = overlay_offset_logical(self.confirm_anim).unwrap_or(OVERLAY_RISE);
        self.confirm_anim = Some(OverlayAnim {
            anim: motion::Anim::start(Instant::now(), motion::BASE),
            from,
            to: 0.0,
            curve: motion::DECELERATE,
            closing: false,
        });
        self.request_redraw();
    }

    /// Perform the actual close for `target` (after a confirm, or when nothing is running),
    /// clearing any pending confirm instantly - the close's result takes over at once (like
    /// running a palette command), so there is nothing to animate out.
    fn perform_close(&mut self, target: CloseTarget) {
        self.confirm = None;
        self.confirm_anim = None;
        match target {
            CloseTarget::Pane => self.apply_pane_action(PaneAction::Close),
            CloseTarget::Tab => self.close_tab(),
            CloseTarget::Workspace(w) => self.remove_workspace(w),
        }
    }

    /// Dismiss the confirm modal without closing: ease it out (accelerate fall), keeping it
    /// rendered until [`animating`](Self::animating) finalizes the dismissal (or a key/click
    /// settles it shut first). A no-op if it is closed or already animating out.
    fn cancel_confirm(&mut self) {
        if self.confirm.is_some() && !self.confirm_anim.is_some_and(|a| a.closing) {
            let from = overlay_offset_logical(self.confirm_anim).unwrap_or(0.0);
            self.confirm_anim = Some(OverlayAnim {
                anim: motion::Anim::start(Instant::now(), motion::BASE),
                from,
                to: OVERLAY_RISE,
                curve: motion::ACCELERATE,
                closing: true,
            });
            self.request_redraw();
        }
    }

    /// If the confirm modal is mid-dismissal, settle it shut immediately and report `true` (so
    /// the caller can consume the interrupting event) - mirrors
    /// [`settle_palette_close`](Self::settle_palette_close). A key/click during the fade is then
    /// handled as if the modal were already gone; nothing leaks into the still-visible modal.
    fn settle_confirm_close(&mut self) -> bool {
        if self.confirm_anim.is_some_and(|a| a.closing) {
            self.confirm = None;
            self.confirm_anim = None;
            self.request_redraw();
            true
        } else {
            false
        }
    }

    /// A key interrupting either overlay's fade-out (palette or confirm modal): settle whichever
    /// is fading and report whether the key should be *swallowed* rather than routed on to the
    /// pane - `true` for a repeat dismiss gesture (Esc / ⌘P) that only spent the fade. The two
    /// never fade at once, so `||` settles whichever is live.
    fn key_settles_fading_overlay(&mut self, key_event: &KeyEvent) -> bool {
        (self.settle_confirm_close() || self.settle_palette_close())
            && is_palette_dismiss(key_event, self.modifiers)
    }

    /// The name of a foreground job that closing `target` would kill, if any: the focused
    /// pane's shell for a pane close, any pane in the active tab for a tab close, any pane in
    /// any of its tabs for a workspace. Falls back to a generic label when the process name
    /// can't be read.
    fn foreground_job_name(&self, target: CloseTarget) -> Option<String> {
        let ws = self.active_tab();
        let pid = match target {
            CloseTarget::Pane => ws
                .panes
                .get(&ws.tree.focused())
                .and_then(Terminal::foreground_job_pid),
            CloseTarget::Tab => ws.panes.values().find_map(Terminal::foreground_job_pid),
            CloseTarget::Workspace(w) => self
                .workspace_tabs(w)
                .iter()
                .flat_map(|tab| tab.panes.values())
                .find_map(Terminal::foreground_job_pid),
        }?;
        Some(process_name(pid).unwrap_or_else(|| "a process".to_owned()))
    }

    /// Switch to the tab at `index` (0-based), if it exists and isn't already active.
    fn goto_tab(&mut self, index: usize) {
        if index < self.tabs.len() && index != self.active {
            self.active = index;
            self.selecting = false;
            // Immediately follow the switched-to tab's repo from the cached cwds (no wait for the
            // next poll); the status-line cwd catches up on the next drain.
            self.rescope_active();
            // The now-visible tab may have been sized for an earlier window; re-fit it.
            self.sync_layout();
            self.request_redraw();
        }
    }

    /// Pin or unpin the active tab (design §08 #4, ⇧⌘P): pinned tabs move into the sidebar's
    /// 3-up icon grid and out of the tab list, keeping their shell alive. The active tab stays
    /// active in either list.
    fn toggle_pin(&mut self) {
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.pinned = !tab.pinned;
            self.request_redraw();
        }
    }

    /// `⇧⌘N` - create a new collapsible group (design §08 #5) from the active tab. It takes the
    /// active tab's repo·branch context as its name (e.g. `skelly · main`), or a numbered
    /// fallback, and the active tab becomes its first member ("Groups map to a working directory
    /// or project"). A tab already in a group just moves to the new one.
    fn new_group(&mut self) {
        let name = self
            .group_label()
            .unwrap_or_else(|| format!("Group {}", self.groups.len() + 1));
        self.groups.push(TabGroup::new(name, false));
        let gi = self.groups.len() - 1;
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.group = Some(gi);
        }
        // The active tab may have vacated a group, leaving it empty; keep the list dense.
        self.prune_empty_groups();
        self.request_redraw();
    }

    /// Collapse or expand the group at `gi` (design §08 #5): a collapsed group hides its member
    /// tabs from the sidebar list while their shells keep running. The active tab stays active
    /// even when its own group collapses (its pane still shows in the terminal area).
    fn toggle_group(&mut self, gi: usize) {
        if let Some(group) = self.groups.get_mut(gi) {
            group.collapsed = !group.collapsed;
            self.request_redraw();
        }
    }

    /// Drop any group left with no member tabs and re-index the survivors so `Tab.group`
    /// indices stay dense and valid (called after a tab closes or changes group).
    fn prune_empty_groups(&mut self) {
        let mut used = vec![false; self.groups.len()];
        for tab in &self.tabs {
            if let Some(g) = tab.group {
                if let Some(slot) = used.get_mut(g) {
                    *slot = true;
                }
            }
        }
        if used.iter().all(|&u| u) {
            return; // every group still has members - nothing to prune
        }
        // Build an old -> new index remap, keeping only groups that still have members.
        let mut remap = vec![None; self.groups.len()];
        let mut kept = Vec::new();
        for (old, group) in std::mem::take(&mut self.groups).into_iter().enumerate() {
            if used[old] {
                remap[old] = Some(kept.len());
                kept.push(group);
            }
        }
        self.groups = kept;
        for tab in &mut self.tabs {
            if let Some(g) = tab.group {
                tab.group = remap.get(g).copied().flatten();
            }
        }
        // A group being renamed follows its new index, or the rename ends with the group.
        if let Some((RenameTarget::Group(g), draft)) = self.renaming.take() {
            self.renaming = remap
                .get(g)
                .copied()
                .flatten()
                .map(|g| (RenameTarget::Group(g), draft));
        }
    }

    /// `⌘1…9` - jump to the nth tab (0-based) within the active tab's group (design §11: "Number
    /// jumps to nth tab in the active group"); when the active tab is ungrouped, the nth
    /// ungrouped tab. A no-op when there is no nth member.
    fn goto_tab_in_active_group(&mut self, n: usize) {
        let active_group = self.tabs.get(self.active).and_then(|t| t.group);
        let target = self
            .tabs
            .iter()
            .enumerate()
            .filter(|(_, t)| t.group == active_group)
            .nth(n)
            .map(|(i, _)| i);
        if let Some(i) = target {
            self.goto_tab(i);
        }
    }

    /// The sidebar's ordered tab layout (design §08 #4/#5): pinned tabs, the unpinned tabs in
    /// display order (ungrouped first, then each group's members), and the group spans over
    /// that ordered list. See [`TabLayout`].
    fn tab_layout(&self) -> TabLayout {
        let (unpinned, pinned) = self.split_pinned();
        let mut ordered: Vec<usize> = unpinned
            .iter()
            .copied()
            .filter(|&i| self.tabs[i].group.is_none())
            .collect();
        let mut spans = Vec::new();
        for (gi, group) in self.groups.iter().enumerate() {
            let start = ordered.len();
            let before = ordered.len();
            ordered.extend(
                unpinned
                    .iter()
                    .copied()
                    .filter(|&i| self.tabs[i].group == Some(gi)),
            );
            spans.push(GroupSpanData {
                key: group.key,
                name: group.name.clone(),
                collapsed: group.collapsed,
                start,
                len: ordered.len() - before,
            });
        }
        TabLayout {
            pinned,
            ordered,
            spans,
        }
    }

    /// Right-click (design §08 "Right-click any tab for the full action menu"): open the tab
    /// action menu when the click lands on a sidebar tab. The tab is focused first (right-click
    /// selects), then the menu opens anchored at the pointer. A workspace chip or a group
    /// header opens its own menu (rename, icon / collapse, remove) without switching.
    fn on_right_click(&mut self) {
        if self.context_menu.is_some() {
            self.close_context_menu();
        }
        self.close_base_picker();
        let anchor = point_f32(self.pointer);
        match self.sidebar_hit() {
            Some(sidebar::Hit::Tab(index)) => {
                self.goto_tab(index);
                self.open_context_menu();
            }
            Some(sidebar::Hit::Workspace(w)) => {
                let removable = self.workspaces.len() > 1;
                self.context_menu = Some(ContextMenu::for_workspace(anchor, w, removable));
                self.request_redraw();
            }
            Some(sidebar::Hit::GroupHeader(gi)) => {
                if let Some(group) = self.groups.get(gi) {
                    let menu = ContextMenu::for_group(
                        anchor,
                        gi,
                        group.collapsed,
                        &self.other_workspaces(),
                    );
                    self.context_menu = Some(menu);
                    self.request_redraw();
                }
            }
            _ => {}
        }
    }

    /// Open the right-click menu for the active (just-clicked) tab, anchored at the pointer.
    fn open_context_menu(&mut self) {
        let Some(tab) = self.tabs.get(self.active) else {
            return;
        };
        let group = tab.group;
        let ctx = MenuContext {
            pinned: tab.pinned,
            group,
            other_groups: self
                .groups
                .iter()
                .enumerate()
                .filter(|(gi, _)| Some(*gi) != group)
                .map(|(gi, g)| (gi, g.name.clone()))
                .collect(),
            other_workspaces: self.other_workspaces(),
        };
        self.context_menu = Some(ContextMenu::new(point_f32(self.pointer), &ctx));
        self.request_redraw();
    }

    /// The `(index, name)` of every workspace but the active one: where a tab or group can move.
    fn other_workspaces(&self) -> Vec<(usize, String)> {
        self.workspaces
            .iter()
            .enumerate()
            .filter(|(w, _)| *w != self.active_workspace)
            .map(|(w, ws)| (w, ws.name.clone()))
            .collect()
    }

    /// Dismiss the right-click menu.
    fn close_context_menu(&mut self) {
        if self.context_menu.take().is_some() {
            self.request_redraw();
        }
    }

    /// Show a transient toast (design §12) for `TOAST_DURATION`; the event loop wakes at the
    /// deadline to dismiss it. A new toast replaces any current one.
    fn show_toast(&mut self, message: impl Into<String>, kind: ToastKind) {
        self.toast = Some(Toast::new(message, kind));
        self.toast_expires = Instant::now() + TOAST_DURATION;
        self.request_redraw();
    }

    /// The tooltip label for the icon-only element under the pointer (design §09), or `None` when
    /// the pointer is not over one (or over a tab whose title is already visible in the panel).
    fn tooltip_label_at_pointer(&mut self) -> Option<String> {
        if let Some((_, bar)) = self.voice_bar_at_pointer() {
            return bar.hit(point_f32(self.pointer)).map(|b| b.hint.clone());
        }
        let label = match self.sidebar_hit()? {
            sidebar::Hit::Util(action) => match action {
                sidebar::UtilAction::Settings if self.agents.attention() => {
                    "Settings  \u{2318},  \u{b7}  an agent needs setting up"
                }
                sidebar::UtilAction::Settings => "Settings  \u{2318},",
                sidebar::UtilAction::Theme => "Toggle theme",
                sidebar::UtilAction::Timeline => "Session timeline  \u{21e7}\u{2318}H",
                sidebar::UtilAction::Git => "Git diff  \u{21e7}\u{2318}G",
            }
            .to_owned(),
            sidebar::Hit::CommandInput => "Search or run  \u{2318}P".to_owned(),
            sidebar::Hit::AddWorkspace => "New workspace".to_owned(),
            sidebar::Hit::Workspace(i) => self.workspaces.get(i).map(|w| w.name.clone())?,
            // Tabs only need a tooltip when their title isn't already shown: the slim rail (just a
            // number) or a pinned icon tile.
            sidebar::Hit::Tab(i)
                if self.sidebar_rail_now() || self.tabs.get(i).is_some_and(|t| t.pinned) =>
            {
                // Same resolver the sidebar list uses, so the tooltip never diverges from the title.
                self.resolved_tab_title(i)
            }
            _ => return None,
        };
        Some(label)
    }

    /// Lay out the hover tooltip (design §09) near the pointer once it has crossed its delay, or
    /// `None` while still within the delay / not hovering an element.
    fn build_tooltip_frame(&mut self) -> Option<OnboardingFrame> {
        if !self.tooltip_visible {
            return None;
        }
        let label = self.tooltip_label_at_pointer()?;
        let scale = scale32(self.scale);
        let surface = (dim_f32(self.size.0), dim_f32(self.size.1));
        let size = tooltip::natural_size(&label, scale, &mut self.measure);
        let panel = tooltip::place(point_f32(self.pointer), size, surface, scale);
        let (quads, labels) = tooltip::build(&label, panel, scale, &self.theme, &mut self.measure);
        Some(OnboardingFrame {
            panel,
            quads,
            labels,
        })
    }

    /// Lay out the current toast (design §12) as a bottom-anchored overlay card, or `None`.
    fn build_toast_frame(&mut self) -> Option<OnboardingFrame> {
        let scale = scale32(self.scale);
        let surface = (dim_f32(self.size.0), dim_f32(self.size.1));
        let progress = self
            .voice_activity_label()
            .map(|label| Toast::new(label, ToastKind::Info));
        // The pane footer shows hands-free listening; no persistent card covers the terminal.
        let ready = self
            .conversation
            .as_ref()
            .filter(|_| !self.listen.is_running())
            .map(|_| {
                Toast::new(
                    format!(
                        "Voice {} · {} records/sends · Esc ends",
                        if self.config.voice.spoken_replies {
                            "on"
                        } else {
                            "muted"
                        },
                        if self.config.voice.turn_shortcut.is_empty() {
                            "Talk / send"
                        } else {
                            &self.config.voice.turn_shortcut
                        }
                    ),
                    ToastKind::Info,
                )
            });
        let toast = progress
            .as_ref()
            .or(self.toast.as_ref())
            .or(ready.as_ref())?;
        let size = toast.natural_size(scale, &mut self.measure);
        let reserved = if self.config.voice.enabled {
            voicebar::reserved_height(true, self.config.appearance.show_status_line, scale)
        } else {
            0.0
        };
        let panel = toast::place(size, (surface.0, (surface.1 - reserved).max(0.0)), scale);
        let (quads, labels) = toast.build(panel, scale, &self.theme, &mut self.measure);
        Some(OnboardingFrame {
            panel,
            quads,
            labels,
        })
    }

    /// The entry index under the pointer in the open menu, if any (shared placed panel).
    fn context_menu_hit(&mut self) -> Option<usize> {
        let panel = self.context_menu_panel()?;
        let (px, py) = point_f32(self.pointer);
        let scale = scale32(self.scale);
        self.context_menu.as_ref()?.hit(panel, scale, px, py)
    }

    fn on_context_menu_click(&mut self, state: ElementState) {
        if state == ElementState::Pressed {
            match self.context_menu_hit() {
                Some(i) => {
                    if let Some(action) = self.context_menu.as_mut().and_then(|m| m.action_at(i)) {
                        self.run_menu_action(action);
                    }
                }
                None => self.close_context_menu(),
            }
        }
    }

    /// Run a chosen menu action against the active (right-clicked) tab, then close the menu.
    fn run_menu_action(&mut self, action: MenuAction) {
        let menu = self.context_menu.take();
        match action {
            MenuAction::TogglePin => self.toggle_pin(),
            MenuAction::Rename => self.start_rename(),
            MenuAction::Duplicate => self.duplicate_active_tab(),
            MenuAction::NewGroup => self.new_group(),
            MenuAction::MoveToGroup(gi) => self.move_active_tab_to_group(Some(gi)),
            MenuAction::RemoveFromGroup => self.move_active_tab_to_group(None),
            MenuAction::MoveToWorkspace(w) => self.move_active_tab_to_workspace(w),
            MenuAction::Close => self.request_close_tab(),
            MenuAction::Voice(action) => {
                if let Some(menu) = menu {
                    self.run_voice_menu_action(&menu, action);
                }
            }
            MenuAction::RenameWorkspace(w) => self.open_workspace_page(w, true),
            MenuAction::WorkspaceIcon(w) => self.open_workspace_page(w, false),
            MenuAction::NewWorkspace => self.add_workspace(),
            MenuAction::RemoveWorkspace(w) => self.request_remove_workspace(w),
            MenuAction::RenameGroup(gi) => self.start_group_rename(gi),
            MenuAction::ToggleGroup(gi) => self.toggle_group(gi),
            MenuAction::RemoveGroup(gi) => self.remove_group(self.active_workspace, gi),
            MenuAction::MoveGroupToWorkspace { group, workspace } => {
                self.move_group_to_workspace(group, workspace);
            }
        }
        self.request_redraw();
    }

    /// Move the active tab into `target` (an existing group, or `None` to ungroup) and prune any
    /// group the move leaves empty.
    fn move_active_tab_to_group(&mut self, target: Option<usize>) {
        if let Some(tab) = self.tabs.get_mut(self.active) {
            tab.group = target;
        }
        self.prune_empty_groups();
        self.request_redraw();
    }

    /// Move the active tab to workspace `w` (context menu), ungrouped at the end of its tab list.
    /// The tab keeps its shells running and the view stays here.
    fn move_active_tab_to_workspace(&mut self, w: usize) {
        if w == self.active_workspace || w >= self.workspaces.len() {
            return;
        }
        self.renaming = None;
        let mut tab = take_tab(&mut self.tabs, &mut self.active);
        tab.group = None;
        self.prune_empty_groups();
        self.adopt_tabs(w, vec![tab], None);
    }

    /// Move group `gi` and every tab in it to workspace `w` (group-header menu); the view stays
    /// here.
    fn move_group_to_workspace(&mut self, gi: usize, w: usize) {
        if w == self.active_workspace || w >= self.workspaces.len() || gi >= self.groups.len() {
            return;
        }
        self.renaming = None;
        let (group, tabs) = take_group(&mut self.tabs, &mut self.active, &mut self.groups, gi);
        self.adopt_tabs(w, tabs, Some(group));
    }

    /// Hand `tabs` to the stashed workspace `w` (see [`adopt`]), then re-fit the tabs left on
    /// screen and say where they went.
    fn adopt_tabs(&mut self, w: usize, tabs: Vec<Tab>, group: Option<TabGroup>) {
        let Some(workspace) = self.workspaces.get_mut(w) else {
            return;
        };
        let (stash, _, groups) = workspace
            .stash
            .get_or_insert_with(|| (Vec::new(), 0, Vec::new()));
        adopt(stash, groups, tabs, group);
        let message = format!("Moved to \u{201c}{}\u{201d}", workspace.name);
        self.selecting = false;
        self.sync_layout();
        self.show_toast(message, ToastKind::Info);
    }

    /// Duplicate the active tab (context menu): insert a fresh tab right after it, inheriting its
    /// group + custom name, and focus the copy (its shell is a new process, spawned by
    /// `sync_layout`).
    fn duplicate_active_tab(&mut self) {
        let (group, custom_title) = self
            .tabs
            .get(self.active)
            .map_or((None, None), |t| (t.group, t.custom_title.clone()));
        let mut tab = Tab::new();
        tab.group = group;
        tab.custom_title = custom_title;
        let at = (self.active + 1).min(self.tabs.len());
        self.tabs.insert(at, tab);
        self.active = at;
        self.selecting = false;
        self.sync_layout();
        self.request_redraw();
    }

    /// Keys while the right-click menu is up (design §08): `↑/↓` move the highlight (skipping
    /// dividers), `Enter` runs the highlighted action, `Esc` dismisses. Captured while open.
    fn on_context_menu_key(&mut self, key_event: &KeyEvent) {
        match key_event.logical_key.as_ref() {
            Key::Named(NamedKey::Escape) => self.close_context_menu(),
            Key::Named(NamedKey::ArrowDown) => {
                if let Some(menu) = self.context_menu.as_mut() {
                    menu.move_selection(1);
                }
                self.request_redraw();
            }
            Key::Named(NamedKey::ArrowUp) => {
                if let Some(menu) = self.context_menu.as_mut() {
                    menu.move_selection(-1);
                }
                self.request_redraw();
            }
            Key::Named(NamedKey::Enter) => {
                let action = self
                    .context_menu
                    .as_ref()
                    .and_then(ContextMenu::selected_action);
                if let Some(action) = action {
                    self.run_menu_action(action);
                }
            }
            _ => {}
        }
    }

    /// Begin renaming the active tab (design §11 `F2`): its sidebar row becomes an editable
    /// field seeded with the current title. `Enter` commits, `Esc` cancels.
    fn start_rename(&mut self) {
        let title = self
            .tab_titles()
            .get(self.active)
            .cloned()
            .unwrap_or_default();
        self.renaming = Some((RenameTarget::Tab, title));
        self.request_redraw();
    }

    /// Begin renaming group `gi` inline: its sidebar header becomes an editable field seeded
    /// with its name. `Enter` commits, `Esc` cancels.
    fn start_group_rename(&mut self, gi: usize) {
        let Some(group) = self.groups.get(gi) else {
            return;
        };
        self.renaming = Some((RenameTarget::Group(gi), group.name.clone()));
        self.request_redraw();
    }

    /// Feed a key to the in-progress rename (a typed char, `Backspace`, `Enter` = commit,
    /// `Esc` = cancel). Returns whether the rename consumed the key.
    fn on_rename_key(&mut self, key_event: &KeyEvent) -> bool {
        let Some((_, buf)) = self.renaming.as_mut() else {
            return false;
        };
        match key_event.logical_key.as_ref() {
            Key::Named(NamedKey::Enter) => {
                let Some((target, name)) = self.renaming.take() else {
                    return true;
                };
                let trimmed = name.trim();
                match target {
                    // An empty name clears the custom title back to the automatic one.
                    RenameTarget::Tab => {
                        self.active_tab_mut().custom_title =
                            (!trimmed.is_empty()).then(|| trimmed.to_owned());
                    }
                    // A group always has a name; an empty draft keeps the old one.
                    RenameTarget::Group(gi) => {
                        if let Some(group) = self.groups.get_mut(gi) {
                            if !trimmed.is_empty() {
                                trimmed.clone_into(&mut group.name);
                            }
                        }
                    }
                }
            }
            Key::Named(NamedKey::Escape) => self.renaming = None,
            Key::Named(NamedKey::Backspace) => {
                buf.pop();
            }
            Key::Character(ch) => buf.push_str(ch),
            Key::Named(NamedKey::Space) => buf.push(' '),
            _ => {}
        }
        self.request_redraw();
        true
    }

    /// Open (or refocus) the scrollback find bar (design §11 `⌘F`) for the focused pane.
    fn open_find(&mut self) {
        if self.find.is_none() {
            self.find = Some(FindState {
                query: String::new(),
                hit: None,
                searched: false,
            });
        }
        self.request_redraw();
    }

    /// Close the find bar, clear its highlight, and snap the focused pane back to the bottom.
    fn close_find(&mut self) {
        if self.find.take().is_some() {
            if let Some(term) = self.focused_term() {
                term.scroll_to_bottom();
            }
            self.request_redraw();
        }
    }

    /// Run the current find query over the focused pane's scrollback (design §11): `from` = the
    /// current match line to continue from (`None` = a fresh search), `forward` toward newer
    /// output. Stores the hit (which scrolls it into view) or marks "no match".
    fn run_find(&mut self, from: Option<i32>, forward: bool) {
        let Some(query) = self.find.as_ref().map(|f| f.query.clone()) else {
            return;
        };
        let hit = if query.is_empty() {
            None
        } else {
            self.focused_term()
                .and_then(|t| t.find(&query, from, forward))
        };
        if let Some(find) = self.find.as_mut() {
            find.hit = hit;
            find.searched = !query.is_empty();
        }
        self.request_redraw();
    }

    /// Feed a key to the open find bar: typing edits the query (re-searching from the top),
    /// `Enter`/`↓` next match, `⇧Enter`/`↑` previous, `Esc` closes. Returns whether it consumed
    /// the key.
    fn on_find_key(&mut self, key_event: &KeyEvent) -> bool {
        if self.find.is_none() {
            return false;
        }
        match key_event.logical_key.as_ref() {
            Key::Named(NamedKey::Escape) => self.close_find(),
            Key::Named(NamedKey::Enter | NamedKey::ArrowDown) => {
                let from = self.find.as_ref().and_then(|f| f.hit.map(|h| h.line));
                self.run_find(from, self.modifiers.shift_key());
            }
            Key::Named(NamedKey::ArrowUp) => {
                let from = self.find.as_ref().and_then(|f| f.hit.map(|h| h.line));
                self.run_find(from, true);
            }
            Key::Named(NamedKey::Backspace) => {
                if let Some(find) = self.find.as_mut() {
                    find.query.pop();
                }
                self.run_find(None, false);
            }
            Key::Character(ch) => {
                if let Some(find) = self.find.as_mut() {
                    find.query.push_str(ch);
                }
                self.run_find(None, false);
            }
            Key::Named(NamedKey::Space) => {
                if let Some(find) = self.find.as_mut() {
                    find.query.push(' ');
                }
                self.run_find(None, false);
            }
            _ => {}
        }
        true
    }

    /// Reopen the most recently closed tab (design §11 `⇧⌘T`): a fresh tab carrying its title
    /// back (the killed shell can't be resurrected). A no-op when nothing was closed.
    fn reopen_closed_tab(&mut self) {
        let Some(title) = self.closed_titles.pop() else {
            return;
        };
        self.new_tab();
        self.active_tab_mut().custom_title = Some(title);
        self.request_redraw();
    }

    /// Move the tab at `from` to index `to` (a sidebar drag-reorder), keeping the moved tab
    /// active. No-op when the indices are equal or out of range.
    fn move_tab(&mut self, from: usize, to: usize) {
        if from == to || from >= self.tabs.len() || to >= self.tabs.len() {
            return;
        }
        let tab = self.tabs.remove(from);
        self.tabs.insert(to, tab);
        self.active = to;
        self.request_redraw();
    }

    /// Cycle to the next (`forward`) or previous tab, wrapping around.
    fn cycle_tab(&mut self, forward: bool) {
        let next = cycle_index(self.active, self.tabs.len(), forward);
        if next != self.active {
            self.active = next;
            self.selecting = false;
            self.sync_layout();
            self.request_redraw();
        }
    }

    /// Stash the active workspace's tab set + groups (its shells keep running) so another can
    /// swap in.
    fn stash_active_workspace(&mut self) {
        let tabs = std::mem::take(&mut self.tabs);
        let groups = std::mem::take(&mut self.groups);
        self.workspaces[self.active_workspace].stash = Some((tabs, self.active, groups));
    }

    /// Switch to workspace `index` (design §08 #2): stash the active workspace's tabs, swap in
    /// the target's, and re-fit its shells to the current viewport. A no-op for the active one.
    fn switch_workspace(&mut self, index: usize) {
        if index == self.active_workspace || index >= self.workspaces.len() {
            return;
        }
        // A half-typed rename names a tab or group of the workspace being left; drop it.
        self.renaming = None;
        let (leaving, rows) = self.leaving_rows();
        self.stash_active_workspace();
        let (tabs, active, groups) = self.workspaces[index]
            .stash
            .take()
            .unwrap_or_else(|| (vec![Tab::new()], 0, Vec::new()));
        self.tabs = tabs;
        self.active = active;
        self.groups = groups;
        self.active_workspace = index;
        self.selecting = false;
        self.sync_layout(); // re-fit the swapped-in shells to the viewport
        self.start_swoosh(leaving, rows);
        self.request_redraw();
    }

    /// The workspace on screen and its sidebar rows at rest, to slide out of a switch; no rows
    /// while the sidebar is hidden.
    fn leaving_rows(&mut self) -> (usize, Option<swoosh::Rows>) {
        let rows = self
            .sidebar
            .visible()
            .then(|| swoosh::Rows::of(&self.build_sidebar_frame()));
        (self.active_workspace, rows)
    }

    /// Slide the sidebar's rows from workspace `leaving`, whose rows are `rows`, to the active one.
    fn start_swoosh(&mut self, leaving: usize, rows: Option<swoosh::Rows>) {
        let (prev, to, width) = (
            self.swoosh.take(),
            self.active_workspace,
            self.sidebar_width_px(),
        );
        self.swoosh =
            rows.map(|rows| swoosh::Swoosh::start(prev, Instant::now(), leaving, rows, to, width));
    }

    /// Add a new workspace (the `+` chip) with a fresh single tab, and switch to it.
    fn add_workspace(&mut self) {
        self.renaming = None;
        let (leaving, rows) = self.leaving_rows();
        self.stash_active_workspace();
        let taken: Vec<&str> = self.workspaces.iter().map(|w| w.name.as_str()).collect();
        let name = workspace::free_name(&taken);
        let icon = workspace::free_icon(&self.workspace_chips());
        self.workspaces.push(Workspace {
            name,
            icon,
            stash: None,
        });
        self.tabs = vec![Tab::new()];
        self.active = 0;
        self.groups = Vec::new();
        self.active_workspace = self.workspaces.len() - 1;
        self.selecting = false;
        self.sync_layout();
        self.start_swoosh(leaving, rows);
        self.request_redraw();
    }

    /// The tabs of workspace `w`: live for the active one, else its stash (empty if none).
    fn workspace_tabs(&self, w: usize) -> &[Tab] {
        if w == self.active_workspace {
            return &self.tabs;
        }
        self.workspaces
            .get(w)
            .and_then(|ws| ws.stash.as_ref())
            .map_or(&[][..], |(tabs, _, _)| tabs.as_slice())
    }

    /// The tabs + groups of workspace `w` to edit: live for the active one, else its stash.
    fn workspace_layout_mut(&mut self, w: usize) -> Option<(&mut Vec<Tab>, &mut Vec<TabGroup>)> {
        if w == self.active_workspace {
            return Some((&mut self.tabs, &mut self.groups));
        }
        let (tabs, _, groups) = self.workspaces.get_mut(w)?.stash.as_mut()?;
        Some((tabs, groups))
    }

    /// Every workspace with its groups and tab counts, for the Settings > Workspaces page.
    fn workspace_entries(&self) -> Vec<workspace::Entry> {
        self.workspaces
            .iter()
            .enumerate()
            .map(|(w, ws)| {
                let tabs = self.workspace_tabs(w);
                let groups = if w == self.active_workspace {
                    self.groups.as_slice()
                } else {
                    ws.stash.as_ref().map_or(&[][..], |(_, _, g)| g.as_slice())
                };
                workspace::Entry {
                    name: ws.name.clone(),
                    icon: ws.icon,
                    tabs: tabs.len(),
                    active: w == self.active_workspace,
                    groups: groups
                        .iter()
                        .enumerate()
                        .map(|(gi, g)| workspace::GroupEntry {
                            name: g.name.clone(),
                            tabs: tabs.iter().filter(|t| t.group == Some(gi)).count(),
                        })
                        .collect(),
                }
            })
            .collect()
    }

    /// The Workspaces page row in focus, clamped to the rows that exist now.
    fn focused_workspace_row(&self) -> workspace::Row {
        let rows = workspace::rows(&self.workspace_entries());
        rows[self.settings.selected_row().min(rows.len() - 1)]
    }

    /// Open the Settings > Workspaces page on workspace `w`, optionally renaming it.
    fn open_workspace_page(&mut self, w: usize, rename: bool) {
        let rows = workspace::rows(&self.workspace_entries());
        let row = rows
            .iter()
            .position(|&r| r == workspace::Row::Workspace(w))
            .unwrap_or(0);
        let name = rename.then(|| self.workspaces.get(w).map(|ws| ws.name.clone()));
        self.settings.open_workspaces(row, name.flatten());
        self.request_redraw();
    }

    /// Rename workspace `w`; an empty name keeps the old one.
    fn rename_workspace(&mut self, w: usize, name: &str) {
        let name = name.trim();
        if let Some(ws) = self.workspaces.get_mut(w) {
            if !name.is_empty() {
                name.clone_into(&mut ws.name);
            }
        }
        self.request_redraw();
    }

    /// Give workspace `w` the chip icon `icon`.
    fn set_workspace_icon(&mut self, w: usize, icon: char) {
        if let Some(ws) = self.workspaces.get_mut(w) {
            ws.icon = icon;
        }
        self.request_redraw();
    }

    /// Rename group `gi` of workspace `w`; an empty name keeps the old one.
    fn rename_group(&mut self, w: usize, gi: usize, name: &str) {
        let name = name.trim();
        if let Some(group) = self
            .workspace_layout_mut(w)
            .and_then(|(_, groups)| groups.get_mut(gi))
        {
            if !name.is_empty() {
                name.clone_into(&mut group.name);
            }
        }
        self.request_redraw();
    }

    /// Remove group `gi` of workspace `w`, keeping its tabs (they rejoin the ungrouped list).
    fn remove_group(&mut self, w: usize, gi: usize) {
        if matches!(self.renaming, Some((RenameTarget::Group(_), _))) && w == self.active_workspace
        {
            self.renaming = None;
        }
        if let Some((tabs, groups)) = self.workspace_layout_mut(w) {
            ungroup(tabs, groups, gi);
        }
        self.request_redraw();
    }

    /// Ask to remove workspace `w` (it closes every tab in it): always confirmed, naming a job
    /// still running in it if there is one. The last workspace cannot be removed.
    fn request_remove_workspace(&mut self, w: usize) {
        if self.workspaces.len() > 1 && w < self.workspaces.len() {
            self.request_close(CloseTarget::Workspace(w));
        }
    }

    /// Remove workspace `w`, dropping its tabs (which ends their shells). Removing the one on
    /// screen shows its neighbour first. The last workspace stays.
    fn remove_workspace(&mut self, w: usize) {
        if self.workspaces.len() <= 1 || w >= self.workspaces.len() {
            return;
        }
        if w == self.active_workspace {
            self.switch_workspace(if w + 1 < self.workspaces.len() {
                w + 1
            } else {
                w - 1
            });
        }
        self.workspaces.remove(w);
        if self.active_workspace > w {
            self.active_workspace -= 1;
        }
        if let Some(swoosh) = self.swoosh.as_mut() {
            swoosh.forget(w);
        }
        self.request_redraw();
    }

    /// Capture the whole window state (all workspaces, their tabs + groups, each pane's tiling
    /// and cwd) as a [`SessionState`](session_state::SessionState) for launch-time restore
    /// (design/README.md persist scope: **layout only**). The active workspace's tabs live in
    /// `self.tabs`/`self.groups`; the others read from their stash.
    fn session_snapshot(&self) -> session_state::SessionState {
        let workspaces = self
            .workspaces
            .iter()
            .enumerate()
            .map(|(i, ws)| {
                if i == self.active_workspace {
                    Self::workspace_snapshot(ws, &self.tabs, self.active, &self.groups)
                } else if let Some((tabs, active, groups)) = &ws.stash {
                    Self::workspace_snapshot(ws, tabs, *active, groups)
                } else {
                    Self::workspace_snapshot(ws, &[], 0, &[])
                }
            })
            .collect();
        session_state::SessionState {
            active_workspace: self.active_workspace,
            workspaces,
        }
    }

    fn workspace_snapshot(
        ws: &Workspace,
        tabs: &[Tab],
        active: usize,
        groups: &[TabGroup],
    ) -> session_state::WorkspaceState {
        session_state::WorkspaceState {
            name: ws.name.clone(),
            icon: Some(ws.icon),
            active,
            groups: groups
                .iter()
                .map(|g| session_state::GroupState {
                    name: g.name.clone(),
                    collapsed: g.collapsed,
                })
                .collect(),
            tabs: tabs.iter().map(Self::tab_snapshot).collect(),
        }
    }

    fn tab_snapshot(tab: &Tab) -> session_state::TabState {
        // Leaves serialize in `panes()` order; record each pane's cwd in that same order so
        // `restore_tab` pairs them back by index.
        let cwds = tab
            .tree
            .panes()
            .iter()
            .map(|id| tab.pane_cwd.get(id).cloned())
            .collect();
        session_state::TabState {
            layout: tab.tree.to_layout(),
            cwds,
            pinned: tab.pinned,
            custom_title: tab.custom_title.clone(),
            group: tab.group,
            activated: tab.activated,
        }
    }

    /// Rebuild all workspaces/tabs/groups from a saved [`SessionState`](session_state::SessionState), spawning a shell per
    /// restored pane in its saved cwd (layout only - the prior process is never re-run). Called
    /// once from [`resumed`](Self::resumed) before the initial `sync_layout`, so the renderer
    /// (hence cell metrics) already exists. A session with no workspaces is ignored.
    fn restore_session(&mut self, state: session_state::SessionState) {
        let Some((cell_w, cell_h, _)) = self.renderer.as_ref().map(Renderer::cell_metrics) else {
            return;
        };
        if state.workspaces.is_empty() {
            return;
        }
        let inset = self.pane_inset();
        let status_h = voicebar::reserved_height(
            self.config.voice.enabled,
            self.config.appearance.show_status_line,
            scale32(self.scale),
        );
        let viewport = self.viewport_rect();
        let active_ws = state.active_workspace.min(state.workspaces.len() - 1);
        let mut workspaces = Vec::with_capacity(state.workspaces.len());
        let mut live: Option<(Vec<Tab>, usize, Vec<TabGroup>)> = None;
        for (i, wss) in state.workspaces.into_iter().enumerate() {
            let groups = wss
                .groups
                .into_iter()
                .map(|g| TabGroup::new(g.name, g.collapsed))
                .collect();
            let mut tabs: Vec<Tab> = wss
                .tabs
                .iter()
                .map(|ts| self.restore_tab(ts, viewport, cell_w, cell_h, inset, status_h))
                .collect();
            if tabs.is_empty() {
                tabs.push(Tab::new());
            }
            let active = wss.active.min(tabs.len() - 1);
            // A session saved before icons were pickable showed each chip by position.
            let icon = wss.icon.unwrap_or_else(|| workspace::positional_icon(i));
            if i == active_ws {
                live = Some((tabs, active, groups));
                workspaces.push(Workspace {
                    name: wss.name,
                    icon,
                    stash: None,
                });
            } else {
                workspaces.push(Workspace {
                    name: wss.name,
                    icon,
                    stash: Some((tabs, active, groups)),
                });
            }
        }
        let (tabs, active, groups) = live.expect("the active workspace is always rebuilt");
        self.tabs = tabs;
        self.active = active;
        self.groups = groups;
        self.workspaces = workspaces;
        self.active_workspace = active_ws;
    }

    /// Rebuild one tab from its saved state: reconstruct the pane tiling and spawn a shell per
    /// leaf in its saved cwd (or the default when the cwd is missing / gone). A pane whose shell
    /// fails to spawn is left empty; `sync_layout` re-spawns it when the tab next becomes active.
    fn restore_tab(
        &self,
        ts: &session_state::TabState,
        viewport: Rect,
        cell_w: f32,
        cell_h: f32,
        inset: f32,
        status_h: f32,
    ) -> Tab {
        let shell = self.config.shell.program.clone();
        let cursor = config_cursor_shape(self.config.appearance.cursor);
        let mut tab = Tab::new();
        tab.tree = PaneTree::from_layout(ts.cwds.len(), &ts.layout);
        tab.pinned = ts.pinned;
        tab.custom_title.clone_from(&ts.custom_title);
        tab.group = ts.group;
        tab.activated = ts.activated;
        let rects: HashMap<PaneId, Rect> = tab.tree.resting_layout(viewport).into_iter().collect();
        for (i, id) in tab.tree.panes().into_iter().enumerate() {
            let saved_cwd = ts.cwds.get(i).and_then(Clone::clone);
            let start = saved_cwd.as_deref().map(expand_home);
            let rect = rects.get(&id).copied().unwrap_or(viewport);
            let target = pane_dims(rect, cell_w, cell_h, inset, status_h);
            let proxy = self.proxy.clone();
            match voice::spawn_shell(
                target.0,
                target.1,
                shell.as_str(),
                start.as_deref(),
                self.config.voice.enabled,
                proxy,
            ) {
                Ok((term, bridge)) => {
                    if let Some(bridge) = bridge {
                        tab.voice_bridges.insert(id, bridge);
                    }
                    term.set_default_cursor_shape(cursor);
                    tab.panes.insert(id, term);
                    tab.dims.insert(id, target);
                    if let Some(cwd) = saved_cwd {
                        tab.pane_cwd.insert(id, cwd);
                    }
                }
                Err(err) => {
                    tracing::error!(%err, "failed to spawn a restored pane's shell");
                }
            }
        }
        tab
    }

    /// Dispatch a decoded tab chord to its handler.
    fn run_tab_action(&mut self, action: TabAction) {
        match action {
            TabAction::New => self.new_tab(),
            TabAction::Close => self.request_close_tab(),
            TabAction::Goto(index) => self.goto_tab_in_active_group(index),
            TabAction::Next => self.cycle_tab(true),
            TabAction::Prev => self.cycle_tab(false),
        }
    }

    /// Keys while the "running job" confirm modal is up (design §12): `Enter` or a second
    /// press of a close chord (`⌥w` / `⌘W`, the design's "twice" fast path) confirms the
    /// close; `Esc` cancels; anything else is swallowed (the modal is captured).
    fn on_confirm_key(&mut self, key_event: &KeyEvent) {
        let Some(target) = self.confirm.as_ref().map(|c| c.target) else {
            return;
        };
        let close_chord = matches!(key_event.physical_key, PhysicalKey::Code(code)
            if pane_action(code, self.modifiers) == Some(PaneAction::Close)
                || tab_action(code, self.modifiers) == Some(TabAction::Close));
        match key_event.logical_key.as_ref() {
            Key::Named(NamedKey::Escape) => self.cancel_confirm(),
            Key::Named(NamedKey::Enter) => self.perform_close(target),
            _ if close_chord => self.perform_close(target),
            _ => {}
        }
    }

    /// Keys while the first-run onboarding modal is up (design §10.1): Tab / ↑↓ move focus,
    /// ←→ change the shell/theme (theme previews live), Enter runs Start (Skip when focused on
    /// it), Esc skips. Everything else is swallowed (the modal is captured).
    fn on_onboarding_key(&mut self, key_event: &KeyEvent) {
        let Some(onb) = self.onboarding.as_mut() else {
            return;
        };
        match key_event.logical_key.as_ref() {
            Key::Named(NamedKey::Escape) => {
                self.finish_onboarding(false);
                return;
            }
            Key::Named(NamedKey::Enter) => {
                let start = onb.enter_is_start();
                self.finish_onboarding(start);
                return;
            }
            Key::Named(NamedKey::Tab) => onb.cycle_focus(!self.modifiers.shift_key()),
            Key::Named(NamedKey::ArrowDown) => onb.cycle_focus(true),
            Key::Named(NamedKey::ArrowUp) => onb.cycle_focus(false),
            Key::Named(dir @ (NamedKey::ArrowRight | NamedKey::ArrowLeft)) => {
                // `horizontal` always changes the shell/theme selection; a theme change also
                // asks for a live preview (applied after the `onb` borrow ends).
                let theme_changed = onb.horizontal(dir == NamedKey::ArrowRight);
                if theme_changed {
                    let theme = onb.theme_name();
                    self.apply_theme(theme);
                }
            }
            _ => {}
        }
        self.request_redraw();
    }

    /// Dismiss the onboarding modal: on `start`, apply the picked shell + theme; on Skip, revert
    /// to the defaults (login shell + Ossein Dark). Either way the config is written (so next
    /// launch skips onboarding, Hard rule 1) and the active tab's shells respawn under the
    /// chosen shell.
    fn finish_onboarding(&mut self, start: bool) {
        let Some(onb) = self.onboarding.take() else {
            return;
        };
        if start {
            onb.shell_program()
                .clone_into(&mut self.config.shell.program);
            self.apply_theme(onb.theme_name()); // already previewed; idempotent
        } else {
            self.config.shell.program.clear();
            self.apply_theme("ossein-dark");
        }
        if let Err(err) = self.config.save_default() {
            tracing::warn!(%err, "failed to write config after onboarding");
        }
        // Respawn the active tab's shells so the chosen shell takes effect on the first pane
        // (it was spawned with the login shell before onboarding was dismissed).
        let ws = self.active_tab_mut();
        ws.panes.clear();
        ws.voice_bridges.clear();
        ws.dims.clear();
        self.sync_layout();
        self.request_redraw();
    }

    /// The onboarding card's centered rectangle (physical px), shared by its frame builder and
    /// hit-test so a click lands on exactly what is drawn.
    fn onboarding_panel(&self) -> PxRect {
        let scale = scale32(self.scale);
        let (surface_w, surface_h) = (dim_f32(self.size.0), dim_f32(self.size.1));
        let (panel_w, panel_h) = onboarding::Onboarding::card_size(scale);
        let panel_w = panel_w.min(surface_w * 0.9);
        PxRect {
            x: ((surface_w - panel_w) / 2.0).max(0.0),
            y: ((surface_h - panel_h) / 2.0).max(0.0),
            w: panel_w,
            h: panel_h,
        }
    }

    /// Handle a click while the onboarding modal is up: select a shell/theme (theme previews
    /// live) or activate Skip / Start.
    fn on_onboarding_click(&mut self) {
        let panel = self.onboarding_panel();
        let (px, py) = point_f32(self.pointer);
        let Some(hit) = onboarding::hit(panel, scale32(self.scale), px, py) else {
            return;
        };
        match hit {
            onboarding::Hit::Skip => self.finish_onboarding(false),
            onboarding::Hit::Start => self.finish_onboarding(true),
            other => {
                if let Some(onb) = self.onboarding.as_mut() {
                    onb.click(other);
                    if matches!(other, onboarding::Hit::Theme(_)) {
                        let theme = onb.theme_name();
                        self.apply_theme(theme);
                    }
                }
                self.request_redraw();
            }
        }
    }

    /// Handle a key while the command palette is open: it captures all input (typing
    /// filters, arrows navigate, Enter runs, Esc closes). `⌘P` toggles it shut and
    /// `⌘Q` still quits.
    fn on_palette_key(&mut self, event_loop: &ActiveEventLoop, key_event: &KeyEvent) {
        if self.modifiers.super_key() {
            if let Key::Character(ch) = key_event.logical_key.as_ref() {
                if ch.eq_ignore_ascii_case("p") {
                    self.close_palette();
                    return;
                }
                if ch.eq_ignore_ascii_case("q") {
                    event_loop.exit();
                    return;
                }
            }
        }
        match key_event.logical_key.as_ref() {
            // Dismiss (Esc / ⌘P) eases the palette out; running a command closes it instantly
            // so the command's result (which may itself be an overlay) takes over at once.
            Key::Named(NamedKey::Escape) => self.close_palette(),
            Key::Named(NamedKey::Enter) => {
                // A file entry (files mode) types its path into the focused pane; otherwise run
                // the selected command / tab action.
                let file = self.palette.selected_file();
                let action = self.palette.selected_action();
                self.palette.close();
                self.palette_anim = None;
                if let Some(path) = file {
                    self.type_into_focused(&format!("{path} "));
                } else if let Some(action) = action {
                    self.run_palette_action(event_loop, action);
                }
            }
            Key::Named(NamedKey::ArrowDown) => self.palette.move_selection(1),
            Key::Named(NamedKey::ArrowUp) => self.palette.move_selection(-1),
            Key::Named(NamedKey::Backspace) => self.palette.backspace(),
            // winit reports `⌘K` etc. with text `"k"`; a command chord never types into the query.
            _ if self.modifiers.super_key() || self.modifiers.control_key() => {}
            _ => {
                if let Some(text) = key_event.text.as_ref() {
                    for c in text.chars() {
                        if !c.is_control() {
                            self.palette.push_char(c);
                        }
                    }
                }
            }
        }
        self.request_redraw();
    }

    /// Dispatch a chosen palette command to the matching handler.
    fn run_palette_action(&mut self, event_loop: &ActiveEventLoop, action: palette::Action) {
        use palette::Action;
        match action {
            Action::Zoom => self.apply_pane_action(PaneAction::Zoom),
            Action::ClosePane => self.request_close_pane(),
            Action::FocusLeft => self.apply_pane_action(PaneAction::Focus(Dir::Left)),
            Action::FocusDown => self.apply_pane_action(PaneAction::Focus(Dir::Down)),
            Action::FocusUp => self.apply_pane_action(PaneAction::Focus(Dir::Up)),
            Action::FocusRight => self.apply_pane_action(PaneAction::Focus(Dir::Right)),
            Action::NewTab => self.new_tab(),
            Action::CloseTab => self.request_close_tab(),
            Action::NextTab => self.cycle_tab(true),
            Action::PrevTab => self.cycle_tab(false),
            Action::GotoTab(index) => self.goto_tab_in_active_group(index),
            Action::TogglePin => self.toggle_pin(),
            Action::ToggleSidebar => self.toggle_sidebar(),
            Action::CycleSidebarMode => self.cycle_sidebar_mode(),
            Action::ShowGitDiff => self.toggle_git_dock(),
            Action::ShowTimeline => self.toggle_timeline(),
            Action::OpenSettings => self.open_settings(),
            Action::OpenAgents => {
                self.open_settings();
                self.settings.open_agents();
                self.check_agents();
            }
            Action::Theme(name) => self.choose_theme(name),
            Action::VoiceInsertClipboard => self.voice_insert_clipboard(),
            Action::VoiceDictation => self.toggle_dictation(),
            Action::VoiceCancel => self.cancel_dictation("Dictation cancelled"),
            Action::VoiceCopyTranscript => self.copy_voice_transcript(),
            Action::VoiceTurn => self.toggle_spoken_turn(),
            Action::VoiceConversation => self.toggle_conversation(),
            Action::VoiceStopPlayback => self.stop_playback(),
            Action::VoiceMute => self.toggle_voice_mute(),
            Action::VoiceListen => self.toggle_listening(),
            Action::VoiceAbort => self.abort_voice_agent(),
            Action::Quit => event_loop.exit(),
        }
    }

    /// Handle a key while the settings view is open: it captures all input. `↑/↓` move
    /// between controls, `←/→` change the focused value, `Tab` / `Shift+Tab` switch
    /// category, `Enter` activates (flip / cycle), `Esc` (or `⌘,`) closes, `⌘Q` quits.
    fn on_settings_key(&mut self, event_loop: &ActiveEventLoop, key_event: &KeyEvent) {
        if self.modifiers.super_key() {
            if let Key::Character(ch) = key_event.logical_key.as_ref() {
                if ch == "," {
                    self.close_settings();
                    return;
                }
                if ch.eq_ignore_ascii_case("q") {
                    event_loop.exit();
                    return;
                }
            }
        }
        if self.settings.editing.is_some() {
            let command = self.modifiers.super_key() || self.modifiers.control_key();
            match key_event.logical_key.as_ref() {
                Key::Named(NamedKey::Escape) => self.settings.editing = None,
                Key::Named(NamedKey::Enter) => {
                    self.commit_settings_edit();
                }
                Key::Named(NamedKey::Backspace) => self.settings.backspace_text(),
                Key::Character(ch) if command && ch.eq_ignore_ascii_case("a") => {
                    self.settings.select_text();
                }
                Key::Character(ch) if command && ch.eq_ignore_ascii_case("v") => {
                    if let Some(text) = self.clipboard.as_mut().and_then(|c| c.get_text().ok()) {
                        self.settings.append_text(&text);
                    }
                }
                _ if !command => {
                    if let Some(text) = &key_event.text {
                        self.settings.append_text(text);
                    }
                }
                _ => {}
            }
            self.request_redraw();
            return;
        }
        if self.settings.on_workspaces_page()
            && !matches!(
                key_event.logical_key.as_ref(),
                Key::Named(NamedKey::Escape | NamedKey::Tab)
            )
        {
            self.on_workspaces_key(key_event);
            return;
        }
        if self.settings.on_agents_page()
            && !matches!(
                key_event.logical_key.as_ref(),
                Key::Named(NamedKey::Escape | NamedKey::Tab)
            )
        {
            self.on_agents_key(key_event);
            return;
        }
        match key_event.logical_key.as_ref() {
            Key::Named(NamedKey::Escape) => self.close_settings(),
            Key::Named(NamedKey::ArrowUp) => {
                self.settings.move_selection(-1);
                self.request_redraw();
            }
            Key::Named(NamedKey::ArrowDown) => {
                self.settings.move_selection(1);
                self.request_redraw();
            }
            Key::Named(NamedKey::ArrowLeft) => {
                if let Some(key) = self.settings.adjust(&mut self.config, -1) {
                    self.apply_setting_change(key);
                }
            }
            Key::Named(NamedKey::ArrowRight) => {
                if let Some(key) = self.settings.adjust(&mut self.config, 1) {
                    self.apply_setting_change(key);
                }
            }
            Key::Named(NamedKey::Tab) => {
                let was_on_agents = self.settings.on_agents_page();
                self.settings.cycle_category(!self.modifiers.shift_key());
                self.check_agents_on_arrival(was_on_agents);
                self.request_redraw();
            }
            Key::Named(NamedKey::Enter) => {
                if self.settings.start_text_edit(&self.config) {
                    self.request_redraw();
                } else if let Some(key) = self.settings.activate(&mut self.config) {
                    self.apply_setting_change(key);
                }
            }
            _ => {}
        }
    }

    /// Handle a key while the git dock is open. `⇧⌘G` closes and `⌘Q` quits in any focus;
    /// otherwise input routes to the review, the comment composer, or the commit box, whichever
    /// has focus. The terminal stays live underneath but receives no keys until close.
    fn on_gitdock_key(&mut self, event_loop: &ActiveEventLoop, key_event: &KeyEvent) {
        if self.modifiers.super_key() {
            if let Key::Character(ch) = key_event.logical_key.as_ref() {
                if ch.eq_ignore_ascii_case("g") && self.modifiers.shift_key() {
                    self.toggle_git_dock();
                    return;
                }
                if ch.eq_ignore_ascii_case("h") && self.modifiers.shift_key() {
                    // Switch to the timeline dock (the two right docks are exclusive).
                    self.toggle_timeline();
                    return;
                }
                if ch.eq_ignore_ascii_case("q") {
                    event_loop.exit();
                    return;
                }
            }
        }
        if self.git_dock.composer_focused() {
            self.on_composer_key(key_event);
        } else if self.git_dock.commit_focused() {
            self.on_commit_key(key_event);
        } else {
            self.on_review_key(key_event);
        }
        self.request_redraw();
    }

    /// Keys while the review has focus: `↑/↓` move the cursor a row, `⇧↑/⇧↓` a file, `[`/`]` a
    /// hunk, and `PageUp/PageDown` page; `Enter` folds the cursor's file, or opens the composer
    /// on its line (a reply on its thread) as `c` does; `⇧V` starts picking lines from the
    /// cursor's, `↑/↓` then stretch the pick in its hunk, `c` / `Enter` comment on it, and `Esc`
    /// drops it; `v` marks the file viewed, `r` resolves
    /// or reopens a thread and `⌫` deletes it; `Space` stages the file, `⌘↵` the hunk, and `a`
    /// everything; `u` undoes the last commit; `b` switches between the uncommitted and the
    /// branch review, and `⇧B` drops down the branches it can be against; `Tab` moves to the
    /// commit box, and `Esc` closes the dock.
    fn on_review_key(&mut self, key_event: &KeyEvent) {
        let shift = self.modifiers.shift_key();
        let command = self.modifiers.super_key() || self.modifiers.control_key();
        match key_event.logical_key.as_ref() {
            Key::Named(NamedKey::Enter) if self.modifiers.super_key() => {
                if let Some((path, index)) = self.git_dock.cursor_hunk() {
                    self.toggle_hunk(&path, index);
                }
            }
            Key::Named(NamedKey::Escape) if self.git_dock.drop_pick() => {}
            Key::Named(NamedKey::Escape) => self.toggle_git_dock(),
            // In the no-repo empty state, `Enter` runs the "Init repo" action.
            Key::Named(NamedKey::Enter) if self.git_dock.no_repo() => self.init_repo(),
            Key::Named(NamedKey::Enter) => self.open_review_cursor(),
            Key::Named(NamedKey::Tab) => self.git_dock.focus_commit(),
            Key::Named(NamedKey::ArrowUp) if shift => self.git_dock.move_file(-1),
            Key::Named(NamedKey::ArrowDown) if shift => self.git_dock.move_file(1),
            Key::Named(NamedKey::ArrowUp) => self.git_dock.move_cursor(-1),
            Key::Named(NamedKey::ArrowDown) => self.git_dock.move_cursor(1),
            Key::Named(NamedKey::PageUp) => self.git_dock.page(-1),
            Key::Named(NamedKey::PageDown) => self.git_dock.page(1),
            Key::Named(NamedKey::Space) => {
                if let Some(path) = self.git_dock.cursor_file() {
                    self.toggle_stage(&path);
                }
            }
            Key::Named(NamedKey::Backspace | NamedKey::Delete) => {
                if let Some(&Spot::Thread(id)) = self.git_dock.cursor() {
                    self.change_review(|review| review.delete(id));
                }
            }
            Key::Character(ch) if !command => self.on_review_letter(ch),
            _ => {}
        }
    }

    /// The review's one-character keys (see [`Self::on_review_key`]).
    fn on_review_letter(&mut self, ch: &str) {
        if ch.eq_ignore_ascii_case("b") && self.modifiers.shift_key() {
            self.open_base_picker();
            return;
        }
        if ch.eq_ignore_ascii_case("v") && self.modifiers.shift_key() {
            self.git_dock.toggle_pick();
            return;
        }
        let cursor = self.git_dock.cursor().cloned();
        match ch.to_ascii_lowercase().as_str() {
            "[" => self.git_dock.move_hunk(-1),
            "]" => self.git_dock.move_hunk(1),
            "c" => {
                if let Some(spot) = cursor {
                    self.comment_on(&spot);
                }
            }
            "v" => {
                if let Some(path) = self.git_dock.cursor_file() {
                    self.toggle_viewed(&path);
                }
            }
            "r" => {
                if let Some(Spot::Thread(id)) = cursor {
                    let open = self
                        .git_dock
                        .thread(id)
                        .is_some_and(|t| t.status == ThreadStatus::Open);
                    if open {
                        self.change_review(|review| {
                            review.resolve(id, Author::Human, None, review::now())
                        });
                    } else {
                        self.change_review(|review| review.reopen(id));
                    }
                }
            }
            "a" => self.stage_all(),
            "u" => self.undo_last_commit(),
            "b" => self.set_review_scope(match self.review_scope() {
                Scope::Uncommitted => Scope::Branch,
                Scope::Branch => Scope::Uncommitted,
            }),
            _ => {}
        }
    }

    /// `Enter` on the review's cursor: fold or unfold its file, or open the composer on its
    /// line, or a reply on its thread.
    fn open_review_cursor(&mut self) {
        match self.git_dock.cursor().cloned() {
            Some(Spot::File(path)) => self.git_dock.toggle_fold(&path),
            Some(spot) => self.comment_on(&spot),
            None => {}
        }
    }

    /// Keys while the comment composer has focus: typing writes, `⇧↵` breaks the line, `↵`
    /// sends, `⌘V` pastes, and `Esc` leaves it (an empty composer closes; a draft stays under
    /// its line, unfocused, until it is sent or cancelled).
    fn on_composer_key(&mut self, key_event: &KeyEvent) {
        let command = self.modifiers.super_key() || self.modifiers.control_key();
        match key_event.logical_key.as_ref() {
            Key::Named(NamedKey::Escape) => self.git_dock.leave_composer(),
            Key::Named(NamedKey::Enter) if self.modifiers.shift_key() => {
                self.git_dock.compose_text("\n");
            }
            Key::Named(NamedKey::Enter) => self.send_comment(),
            Key::Named(NamedKey::Backspace) => self.git_dock.compose_backspace(),
            Key::Character(ch) if command && ch.eq_ignore_ascii_case("v") => {
                if let Some(text) = self.clipboard.as_mut().and_then(|c| c.get_text().ok()) {
                    self.git_dock.compose_text(&text);
                }
            }
            _ if !command => {
                if let Some(text) = &key_event.text {
                    self.git_dock.compose_text(text);
                }
            }
            _ => {}
        }
    }

    /// Keys while the commit box has focus: printable characters edit the message,
    /// `Backspace` deletes, `Enter` commits (when allowed), `Esc` / `Tab` return to the
    /// review.
    fn on_commit_key(&mut self, key_event: &KeyEvent) {
        match key_event.logical_key.as_ref() {
            Key::Named(NamedKey::Escape | NamedKey::Tab) => self.git_dock.focus_list(),
            Key::Named(NamedKey::Enter) => self.commit(),
            Key::Named(NamedKey::Backspace) => self.git_dock.backspace(),
            _ => {
                if let Some(text) = key_event.text.as_ref() {
                    for c in text.chars() {
                        if !c.is_control() {
                            self.git_dock.push_char(c);
                        }
                    }
                }
            }
        }
    }

    /// Open the composer on the diff line at `spot`, or a reply on the thread there; when the
    /// review cannot be written, say why instead.
    fn comment_on(&mut self, spot: &Spot) {
        if !self.git_dock.can_comment() {
            let problem = self.git_dock.review_problem().unwrap_or_default();
            self.show_toast(
                format!("Comments are unavailable: {problem}"),
                ToastKind::Error,
            );
            return;
        }
        match spot {
            Spot::Thread(id) => self.git_dock.start_reply(*id),
            Spot::Line { .. } => {
                self.git_dock.start_comment(spot);
            }
            Spot::File(_) => {}
        }
    }

    /// Send the composer's comment or reply to the review, as the human; then close the
    /// composer, put the cursor on the thread, and reload. A failure is shown in the composer,
    /// which keeps its text.
    fn send_comment(&mut self) {
        let Some((target, text)) = self.git_dock.composed() else {
            return;
        };
        let at = review::now();
        let result = self.update_review(|review| match target {
            Compose::Comment(anchor) => review.comment(Some(anchor), Author::Human, &text, at),
            Compose::Reply(id) => review.reply(id, Author::Human, &text, at).map(|()| id),
        });
        match result {
            Ok(id) => {
                self.git_dock.close_composer();
                self.git_dock.set_cursor(Spot::Thread(id));
                self.reload_git_dock();
            }
            Err(err) => self.git_dock.set_composer_problem(err),
        }
    }

    /// Apply `change` to the review of the dock's repository and reload the dock; a failure is
    /// a toast.
    fn change_review(&mut self, change: impl FnOnce(&mut Review) -> Result<(), ReviewError>) {
        match self.update_review(change) {
            Ok(()) => self.reload_git_dock(),
            Err(err) => self.show_toast(err, ToastKind::Error),
        }
    }

    /// Apply `change` to the review of the dock's repository, under the review store's lock
    /// (an agent may be writing it too). The error is what to tell the user.
    fn update_review<T>(
        &self,
        change: impl FnOnce(&mut Review) -> Result<T, ReviewError>,
    ) -> Result<T, String> {
        let repo = self.git_repo.as_ref().ok_or("No repository here")?;
        let store = review::store_for(repo).ok_or(review::NO_STATE_DIR)?;
        store.update(change).map_err(|err| err.to_string())
    }

    /// Mark `path` viewed as its change is now (folding it), or clear the mark.
    fn toggle_viewed(&mut self, path: &str) {
        let Some(fingerprint) = self.git_dock.fingerprint(path).map(str::to_owned) else {
            return;
        };
        let mark = (!self.git_dock.is_viewed(path)).then_some(fingerprint);
        let changed = self.git_dock.changed_paths();
        let scope = self.git_dock.scope();
        self.change_review(|review| {
            let changed: Vec<&str> = changed.iter().map(String::as_str).collect();
            review.set_viewed(scope, path, mark.as_deref(), &changed);
            Ok(())
        });
        self.git_dock.unfold_by_hand(path);
    }

    /// Commit the staged changes with the box's message (when allowed), then keep the
    /// short SHA for the Undo hint and reload the status + diff.
    fn commit(&mut self) {
        if !self.git_dock.can_commit() {
            return;
        }
        let Some(repo) = self.git_repo.clone() else {
            return;
        };
        let message = self.git_dock.message().to_owned();
        match repo.commit(&message) {
            Ok(()) => {
                let sha = repo.head_short().unwrap_or_default();
                // Record a restorable timeline event for the commit (first line as title).
                let subject = message.lines().next().unwrap_or("").to_owned();
                let branch = repo
                    .status()
                    .ok()
                    .and_then(|s| s.branch)
                    .unwrap_or_default();
                self.record_event(
                    Actor::Human,
                    format!("git commit - {subject}"),
                    format!("{sha} - {branch}"),
                );
                // A transient success toast confirms the commit (design §12 flow 3: "a toast
                // shows the short SHA"); the git dock's inline hint keeps the ⌘U Undo affordance.
                if !sha.is_empty() {
                    self.show_toast(format!("Committed {sha}"), ToastKind::Success);
                }
                self.git_dock.set_committed(sha);
                self.reload_git_dock();
            }
            Err(err) => self.git_dock.set_error(err.to_string()),
        }
        self.request_redraw();
    }

    /// Undo the just-made commit (soft reset), if the Undo hint is still showing.
    fn undo_last_commit(&mut self) {
        if self.git_dock.last_commit().is_none() {
            return;
        }
        let Some(repo) = self.git_repo.clone() else {
            return;
        };
        match repo.undo_commit() {
            Ok(()) => {
                self.git_dock.clear_last_commit();
                self.reload_git_dock();
            }
            Err(err) => self.git_dock.set_error(err.to_string()),
        }
        self.request_redraw();
    }

    /// Stage `path`, or unstage it when everything in it is staged; then reload the dock. A file
    /// the branch review shows only for what it committed has nothing to stage.
    fn toggle_stage(&mut self, path: &str) {
        let Some(repo) = self.git_repo.clone() else {
            return;
        };
        let Some(file) = self.git_dock.status_of(path) else {
            return;
        };
        let fully_staged = file.staged && !file.unstaged;
        let path = std::path::Path::new(path);
        let result = if fully_staged {
            repo.unstage(path)
        } else {
            repo.stage(path)
        };
        match result {
            Ok(()) => {
                let name = path.file_name().map_or_else(
                    || path.to_string_lossy().into_owned(),
                    |n| n.to_string_lossy().into_owned(),
                );
                let verb = if fully_staged { "Unstaged" } else { "Staged" };
                self.record_event(Actor::Human, format!("{verb} {name}"), String::new());
                self.reload_git_dock();
            }
            Err(err) => self.show_toast(err.to_string(), ToastKind::Error),
        }
    }

    /// Stage hunk `index` of `path` when it is unstaged, or unstage it when it is staged (an
    /// untracked file, which has no index entry to patch, stages whole); then reload the dock.
    /// Only in the uncommitted review: a branch hunk can mix committed and uncommitted lines.
    fn toggle_hunk(&mut self, path: &str, index: usize) {
        let Some(repo) = self.git_repo.clone() else {
            return;
        };
        if self.git_dock.scope() == Scope::Branch {
            self.show_toast(
                "Stage hunks in the Uncommitted review (press b)",
                ToastKind::Info,
            );
            return;
        }
        let file = std::path::Path::new(path);
        let result = if self.git_dock.is_untracked(path) {
            repo.stage(file)
        } else {
            let Some(hunk) = self.git_dock.hunk(path, index).cloned() else {
                return;
            };
            repo.toggle_hunk(file, &hunk).map(|_| ())
        };
        if let Err(err) = result {
            self.show_toast(err.to_string(), ToastKind::Error);
        }
        self.reload_git_dock();
    }

    /// Stage every change in the working tree (`git add -A`), then reload and repaint.
    fn stage_all(&mut self) {
        let Some(repo) = self.git_repo.clone() else {
            return;
        };
        match repo.stage_all() {
            Ok(()) => {
                self.record_event(Actor::Human, "Staged all changes", String::new());
                self.reload_git_dock();
            }
            Err(err) => self.git_dock.set_error(err.to_string()),
        }
    }

    /// Re-read the dock's repository - status, changes, review - after the UI changed it
    /// (staging, committing, commenting), keeping the reader's place. Cheaper than
    /// [`Self::refresh_git`] (no re-discovery).
    fn reload_git_dock(&mut self) {
        // This is the UI changing the repository, so any poll already in flight is now describing
        // the past; retire its generation before reading the new truth.
        self.git_generation.fetch_add(1, Ordering::Relaxed);
        let Some(repo) = self.git_repo.clone() else {
            return;
        };
        let scope = self.review_scope();
        match repo
            .status()
            .and_then(|status| review::read(&repo, status, scope))
        {
            Ok(reading) => self.git_dock.load(reading),
            Err(err) => self.git_dock.set_error(err.to_string()),
        }
    }

    /// Handle a key while the session-timeline dock is open. `⇧⌘G` switches to the git dock,
    /// `⇧⌘H`/`Esc` close, `⌘Q` quits; `↑/↓` (or `⌥⌘←/→`) scrub events, `⌥⌘0` returns to now.
    /// The terminal stays live underneath but receives no keys until close.
    fn on_timeline_key(&mut self, event_loop: &ActiveEventLoop, key_event: &KeyEvent) {
        if self.modifiers.super_key() {
            if let Key::Character(ch) = key_event.logical_key.as_ref() {
                if ch.eq_ignore_ascii_case("g") && self.modifiers.shift_key() {
                    self.toggle_git_dock();
                    return;
                }
                if ch.eq_ignore_ascii_case("h") && self.modifiers.shift_key() {
                    self.toggle_timeline();
                    return;
                }
                if ch.eq_ignore_ascii_case("q") {
                    event_loop.exit();
                    return;
                }
            }
        }
        // Session bindings: `⌥⌘←/→` step, `⌥⌘0` return to now (the guide's Session & Git
        // shortcuts).
        if self.modifiers.alt_key() && self.modifiers.super_key() {
            match key_event.logical_key.as_ref() {
                Key::Named(NamedKey::ArrowLeft) => {
                    self.timeline_step(-1);
                    return;
                }
                Key::Named(NamedKey::ArrowRight) => {
                    self.timeline_step(1);
                    return;
                }
                Key::Character("0") => {
                    self.timeline_return_to_now();
                    return;
                }
                _ => {}
            }
        }
        match key_event.logical_key.as_ref() {
            Key::Named(NamedKey::Escape) => self.toggle_timeline(),
            Key::Named(NamedKey::ArrowUp) => self.timeline_step(-1),
            Key::Named(NamedKey::ArrowDown) => self.timeline_step(1),
            Key::Named(NamedKey::Home) => self.timeline_return_to_now(),
            _ => {}
        }
    }

    /// The global Session shortcuts (design §11): `⌥⌘←` rewind one step, `⌥⌘→` fast-forward,
    /// `⌥⌘0` return to now. These work whether or not the timeline dock is open; a rewind /
    /// fast-forward opens it so the rewound state is visible. Returns whether a chord fired.
    fn on_session_chord(&mut self, key_event: &KeyEvent) -> bool {
        if !(self.modifiers.alt_key() && self.modifiers.super_key()) {
            return false;
        }
        match key_event.logical_key.as_ref() {
            Key::Named(NamedKey::ArrowLeft) => {
                if !self.timeline.open {
                    self.toggle_timeline();
                }
                self.timeline_step(-1);
            }
            Key::Named(NamedKey::ArrowRight) => {
                if !self.timeline.open {
                    self.toggle_timeline();
                }
                self.timeline_step(1);
            }
            Key::Character("0") => self.timeline_return_to_now(),
            _ => return false,
        }
        true
    }

    /// Move the timeline selection by `delta` and restore the working tree to it.
    fn timeline_step(&mut self, delta: i32) {
        if self.timeline_move_selection(delta) {
            self.reconcile_rewind();
        }
        self.request_redraw();
    }

    /// Select the timeline event at `index` (a click on a row, design §10.7 "click any entry") and
    /// restore the working tree to it.
    fn timeline_select(&mut self, index: usize) {
        if self.timeline_select_index(index) {
            self.reconcile_rewind();
        }
        self.request_redraw();
    }

    /// Snap the timeline selection back to now, restoring the live working tree.
    fn timeline_return_to_now(&mut self) {
        if self.timeline_select_now() {
            self.reconcile_rewind();
        }
        self.request_redraw();
    }

    /// Run the Cmd/Super chord [`super_chord`] decodes from the logical character. Returns
    /// `true` when a chord fired (the caller then stops routing the key). Copy/paste is not
    /// here - its modifier differs per platform, so it routes through [`clipboard_action`].
    fn on_super_chord(&mut self, event_loop: &ActiveEventLoop, key_event: &KeyEvent) -> bool {
        if !self.modifiers.super_key() {
            return false;
        }
        let Key::Character(ch) = key_event.logical_key.as_ref() else {
            return false;
        };
        let Some(chord) = super_chord(ch, self.modifiers.shift_key()) else {
            return false;
        };
        match chord {
            SuperChord::OpenPane => self.apply_pane_action(PaneAction::Open),
            SuperChord::Palette => self.open_palette(),
            SuperChord::Quit => event_loop.exit(),
            SuperChord::ToggleSidebar => self.toggle_sidebar(),
            SuperChord::CycleSidebar => self.cycle_sidebar_mode(),
            SuperChord::GitDock => self.toggle_git_dock(),
            SuperChord::Timeline => self.toggle_timeline(),
            SuperChord::Pin => self.toggle_pin(),
            SuperChord::NewGroup => self.new_group(),
            SuperChord::ReopenTab => self.reopen_closed_tab(),
            SuperChord::Settings => self.open_settings(),
            SuperChord::Cheatsheet => {
                self.cheatsheet_open = !self.cheatsheet_open;
                self.request_redraw();
            }
            SuperChord::Find => self.open_find(),
            SuperChord::ClearScrollback => self.clear_focused_scrollback(),
            SuperChord::FontLarger => {
                self.adjust_font_size(self.config.appearance.font_size.saturating_add(1));
            }
            SuperChord::FontSmaller => {
                self.adjust_font_size(self.config.appearance.font_size.saturating_sub(1));
            }
            SuperChord::FontReset => self.adjust_font_size(DEFAULT_FONT_SIZE),
        }
        true
    }

    /// Whether the caret is in the "off" half of its blink cycle right now, measured from
    /// `blink_epoch` (the last keypress). The renderer hides the focused caret when this is true
    /// and the program requested a blinking cursor (design §06).
    fn cursor_blink_off(&self, now: Instant) -> bool {
        let elapsed = now.saturating_duration_since(self.blink_epoch);
        (elapsed.as_millis() / CURSOR_BLINK_INTERVAL.as_millis()) % 2 == 1
    }

    /// Whether the focused pane's cursor is currently requesting a blink (so the loop knows to
    /// wake at the next toggle to repaint it).
    fn focused_cursor_blinking(&self) -> bool {
        self.focused_term_ref()
            .is_some_and(skelly_term::Terminal::cursor_blinking)
    }

    /// Clear the focused pane's scrollback history (design §11 `⌘L`).
    fn clear_focused_scrollback(&mut self) {
        if let Some(term) = self.focused_term() {
            term.clear_scrollback();
            self.request_redraw();
        }
    }

    /// Set the terminal font size to `size` (clamped to the config's valid 8..=32 range), the
    /// live `⌘=/-/0` bindings (design §11): update the config (source of truth, Hard rule 1),
    /// rebuild the renderer's cell metrics, and re-fit the PTY grids to the new cell size.
    fn adjust_font_size(&mut self, size: u16) {
        let clamped = size.clamp(MIN_FONT_SIZE, MAX_FONT_SIZE);
        if clamped == self.config.appearance.font_size {
            return;
        }
        self.config.appearance.font_size = clamped;
        let line_height = self.config.appearance.line_height;
        if let Some(renderer) = self.renderer.as_mut() {
            renderer.set_font_size(clamped, line_height);
        }
        self.sync_layout();
        self.request_redraw();
    }

    fn on_clipboard_chord(&mut self, key: &Key) -> bool {
        let Some(action) = clipboard_action(key, self.modifiers) else {
            return false;
        };
        match action {
            ClipboardAction::Copy => self.copy_selection(),
            ClipboardAction::Paste => self.paste(),
        }
        true
    }

    /// Handle a key press: the palette (when open), platform combos (quit/copy/paste/
    /// palette), pane chords, scrollback keys, then terminal input to the focused pane.
    fn on_key(&mut self, event_loop: &ActiveEventLoop, key_event: &KeyEvent) {
        if self.hold_key_input(key_event) || key_event.state != ElementState::Pressed {
            return;
        }
        // A key during either overlay's fade-out settles it shut, then routes as if it were
        // already closed (a repeat dismiss is swallowed, anything else reaches the pane).
        if self.key_settles_fading_overlay(key_event) {
            return;
        }
        // The first-run onboarding modal (design §10.1) captures all input while up.
        if self.onboarding.is_some() {
            self.on_onboarding_key(key_event);
            return;
        }
        // The right-click tab menu (design §08) captures input while open.
        if self.context_menu.is_some() {
            self.on_context_menu_key(key_event);
            return;
        }
        // So does the git dock's base drop-down.
        if self.base_picker.is_some() {
            self.on_base_picker_key(key_event);
            return;
        }
        // The keybinding cheatsheet (§11) captures input: Esc or ⌘/ closes, everything else is
        // swallowed while it is up.
        if self.cheatsheet_open {
            let toggle = self.modifiers.super_key()
                && matches!(key_event.logical_key.as_ref(), Key::Character(c) if c == "/");
            if toggle || matches!(key_event.logical_key.as_ref(), Key::Named(NamedKey::Escape)) {
                self.cheatsheet_open = false;
                self.request_redraw();
            }
            return;
        }
        if self.on_voice_escape(&key_event.logical_key) {
            return;
        }
        // The scrollback find bar (§11) captures input while open (typing / navigate / Esc). `⌘F`
        // and `⌘K` etc. still route (super chords), so let those fall through first - as does
        // Linux's `Ctrl+Shift` copy/paste, which would otherwise type its letter into the query.
        if self.find.is_some()
            && !self.modifiers.super_key()
            && clipboard_action(&key_event.logical_key, self.modifiers).is_none()
            && self.on_find_key(key_event)
        {
            return;
        }
        // The "running job" confirm modal captures input while fully up (design §12).
        if self.confirm.is_some() {
            self.on_confirm_key(key_event);
            return;
        }
        // The settings view, command palette, and git dock each capture input while open.
        if self.settings.open {
            self.on_settings_key(event_loop, key_event);
            return;
        }
        if self.palette.open {
            self.on_palette_key(event_loop, key_event);
            return;
        }
        // `⇧⌘F` toggles the open dock's full-width, whether or not the dock is focused (so it
        // works alongside typing in the panes). Checked before the focus-gated dock capture.
        if self.on_dock_fullwidth_chord(key_event) {
            return;
        }
        // The right docks (git diff / timeline) capture keys only while *focused* (clicked into);
        // otherwise they are passive layers over a live terminal (Hard rule 4) and keys reach the
        // focused pane. The toggle chords (⇧⌘G / ⇧⌘H) and session chords stay global below, so a
        // dock can always be closed / scrubbed without focusing it.
        if self.git_dock.open && self.dock_focused {
            self.on_gitdock_key(event_loop, key_event);
            return;
        }
        if self.timeline.open && self.dock_focused {
            self.on_timeline_key(event_loop, key_event);
            return;
        }
        // Renaming a tab (F2) captures every typed key into its name buffer until Enter/Esc.
        if self.renaming.is_some() {
            self.on_rename_key(key_event);
            return;
        }
        if matches!(key_event.logical_key.as_ref(), Key::Named(NamedKey::F2)) {
            self.start_rename();
            return;
        }
        if self.on_dictation_shortcut(key_event) {
            return;
        }
        // Tab management (⌘T new, ⌘W close, ⌘1..9 go-to, ⌥⇧[ ] cycle). Matched on the
        // physical key so macOS Option-glyph remapping doesn't interfere.
        if let PhysicalKey::Code(code) = key_event.physical_key {
            if let Some(action) = tab_action(code, self.modifiers) {
                self.run_tab_action(action);
                return;
            }
        }
        // Session shortcuts (`⌥⌘←/→` step the rewind, `⌥⌘0` return to now, §11) work globally -
        // opening the timeline dock so the rewound state is visible. Checked before the plain
        // super chords so `⌥⌘0` isn't swallowed by `⌘0` (reset font size).
        if self.on_session_chord(key_event) {
            return;
        }
        // Copy / paste (`⌘C`/`⌘V` on macOS, `Ctrl+Shift+C`/`Ctrl+Shift+V` on Linux). Its own
        // chord because it is the one binding whose modifier differs per platform.
        if self.on_clipboard_chord(&key_event.logical_key) {
            return;
        }
        // Platform combos (Cmd/Super + K/P/Q/B/L, font size, and the ⇧-modified dock/pin
        // chords). The terminal owns every other key - Ctrl+C etc. still reach the shell.
        if self.on_super_chord(event_loop, key_event) {
            return;
        }
        // Pane control (the `⌥` chords). Matched on the physical key so macOS Option-key glyph
        // remapping does not get in the way.
        if let PhysicalKey::Code(code) = key_event.physical_key {
            if let Some(action) = pane_action(code, self.modifiers) {
                // A pane close routes through the confirm gate (design §12); other pane
                // actions apply directly.
                if action == PaneAction::Close {
                    self.request_close_pane();
                } else {
                    self.apply_pane_action(action);
                }
                return;
            }
        }
        // Shift + PageUp/PageDown scrolls the focused pane's scrollback.
        if self.on_scrollback_key(key_event) {
            return;
        }
        self.forward_key_to_focused(key_event);
    }

    /// Shift + PageUp/PageDown scrolls the focused pane's scrollback. Returns whether it consumed
    /// the key.
    fn on_scrollback_key(&mut self, key_event: &KeyEvent) -> bool {
        if !self.modifiers.shift_key() {
            return false;
        }
        let up = match key_event.logical_key.as_ref() {
            Key::Named(NamedKey::PageUp) => true,
            Key::Named(NamedKey::PageDown) => false,
            _ => return false,
        };
        if let Some(term) = self.focused_term() {
            term.scroll_page(up);
        }
        self.request_redraw();
        true
    }

    /// Route a plain key to the focused pane's shell (the fall-through after every chord).
    /// A dead pane instead restarts on Enter and swallows the rest; a live pane forwards
    /// the bytes, and submitting a command (Enter) retires the tab's empty state.
    fn forward_key_to_focused(&mut self, key_event: &KeyEvent) {
        // Typing resets the caret-blink cycle so the cursor is solid while the user works.
        self.blink_epoch = Instant::now();
        let is_enter = matches!(key_event.logical_key.as_ref(), Key::Named(NamedKey::Enter));
        // A focused pane whose shell has exited shows the "shell exited" overlay: Enter
        // restarts the shell, and every other key is swallowed (there is no shell to send
        // it to). Pane/tab/app chords were already handled above, so they still work.
        if self.focused_pane_dead() {
            if is_enter {
                self.restart_focused_pane();
            }
            return;
        }
        let application_cursor = self
            .focused_term_ref()
            .is_some_and(Terminal::application_cursor_mode);
        let keyboard_mode = self
            .focused_term_ref()
            .map(Terminal::keyboard_mode)
            .unwrap_or_default();
        if let Some(bytes) =
            key_to_bytes(key_event, self.modifiers, application_cursor, keyboard_mode)
        {
            if let Some(term) = self.focused_term() {
                // Typing jumps back to the live prompt.
                term.scroll_to_bottom();
                term.write(&bytes);
            }
            let now = Instant::now();
            let ws = self.active_tab_mut();
            ws.selection = None; // typing clears the selection
                                 // The empty state retires the moment the user starts typing:
                                 // kick off the mark + chips fade-out (§10.2) and mark the tab
                                 // in use. Any real keystroke counts, Enter included.
            if ws.is_empty_state() {
                ws.empty_fade = Some(motion::Anim::start(now, EMPTY_FADE));
                ws.activated = true;
            }
        }
    }

    /// Extend the active drag selection to the pointer (a no-op unless a drag is live).
    fn on_cursor_moved(&mut self) {
        // The right-click menu takes the pointer while open: hovering highlights its items.
        if self.context_menu.is_some() {
            if let Some(panel) = self.context_menu_panel() {
                let (px, py) = point_f32(self.pointer);
                let scale = scale32(self.scale);
                if let Some(menu) = self.context_menu.as_mut() {
                    menu.hover(panel, scale, px, py);
                }
                self.request_redraw();
            }
            return;
        }
        // So does the base drop-down: hovering highlights its rows.
        if self.base_picker.is_some() {
            self.on_base_picker_pointer();
            return;
        }
        // The settings view covers the window: its widgets take the pointer.
        if self.settings.open {
            self.on_settings_pointer();
            return;
        }
        if self.drag_git_dock_pick() {
            return;
        }
        // Dragging the dock's left edge resizes it.
        if self.dock_resizing {
            self.resize_dock_to_pointer();
            return;
        }
        // Dragging the sidebar's right edge resizes it (snapping to rail / hidden, design §12).
        if self.sidebar_resizing {
            self.resize_sidebar_to_pointer();
            return;
        }
        // Dragging a sidebar tab over another reorders the tab list.
        if let Some(from) = self.dragging_tab {
            if let Some(sidebar::Hit::Tab(target)) = self.sidebar_hit() {
                if target != from {
                    self.move_tab(from, target);
                    self.dragging_tab = Some(target);
                    self.request_redraw();
                }
            }
            return;
        }
        let voice_button = self
            .voice_bar_at_pointer()
            .and_then(|(_, bar)| bar.hit(point_f32(self.pointer)).map(|b| b.action.is_some()));
        if voice_button.is_some() || self.hover_tip.is_some() {
            self.request_redraw();
        }
        let dock_target = self.hover_git_dock();
        // Show a horizontal-resize cursor when hovering either draggable edge (dock or sidebar).
        if let Some(window) = self.window.as_ref() {
            window.set_cursor(if self.on_dock_edge() || self.on_sidebar_edge() {
                CursorIcon::EwResize
            } else if let Some(enabled) = voice_button {
                if enabled {
                    CursorIcon::Pointer
                } else {
                    CursorIcon::NotAllowed
                }
            } else if let Some(target) = dock_target {
                match target {
                    gitdock::Target::Compose | gitdock::Target::Message => CursorIcon::Text,
                    target if target.clickable() => CursorIcon::Pointer,
                    _ => CursorIcon::Default,
                }
            } else {
                CursorIcon::Default
            });
        }
        // Auto-hide rail: hovering the slim rail expands it to the full panel (design §08,
        // "56px · hover to expand"); the pointer leaving the panel collapses it. Overlay - the
        // pane viewport keeps the rail footprint, so the terminal doesn't reflow on hover.
        if self.sidebar.is_rail() {
            let (px, _) = point_f32(self.pointer);
            let within = px < self.sidebar_width_px();
            if within != self.rail_expanded {
                self.set_rail_expanded(within);
            }
        }
        // Hover tooltips (design §09): track the icon-only element under the pointer + when the
        // hover began; the tooltip reveals after `HOVER_DELAY` (in `about_to_wait`). Moving to a
        // different element (or off) restarts the timer and hides any shown tip.
        let label = self.tooltip_label_at_pointer();
        let changed = match (&self.hover_tip, &label) {
            (Some((cur, _)), Some(new)) => cur != new,
            (None, None) => false,
            _ => true,
        };
        if changed {
            if self.tooltip_visible {
                self.request_redraw(); // repaint to remove the old tooltip
            }
            self.tooltip_visible = false;
            self.hover_tip = label.map(|l| (l, Instant::now()));
        }
        if !self.selecting {
            return;
        }
        if let Some((id, _)) = self.active_tab().selection {
            if let Some(rect) = self.pane_rect(id) {
                let (cell_w, cell_h) = self.cell_size();
                let cell = pointer_cell_in(rect, cell_w, cell_h, self.pane_inset(), self.pointer);
                if let Some((_, sel)) = self.active_tab_mut().selection.as_mut() {
                    sel.head = cell;
                }
            }
        }
        self.request_redraw();
    }

    /// Handle a left mouse button press/release: a press either switches tabs (in the
    /// sidebar) or focuses a pane and starts a selection; a release ends the drag and
    /// clears a zero-width (click-only) selection.
    fn on_left_click(&mut self, state: ElementState) {
        // The first-run onboarding modal captures clicks: hit a control (select / focus) or a
        // button (Skip / Start), and swallow clicks elsewhere so nothing behind it reacts.
        if self.onboarding.is_some() {
            if state == ElementState::Pressed {
                self.on_onboarding_click();
            }
            return;
        }
        // The right-click tab menu captures clicks: an item runs its action, a click elsewhere
        // dismisses it (design §08). Either way nothing behind the menu reacts.
        if self.context_menu.is_some() {
            self.on_context_menu_click(state);
            return;
        }
        // The base drop-down does too: a row picks it, a click elsewhere closes it.
        if self.base_picker.is_some() {
            self.on_base_picker_click(state);
            return;
        }
        // A click during an overlay's fade-out dismisses it (and is consumed) instead of
        // falling through to the panes behind the still-visible palette / confirm modal.
        if self.settle_confirm_close() || self.settle_palette_close() {
            return;
        }
        if self.settings.open && self.confirm.is_none() {
            self.on_settings_click(state);
            return;
        }
        if self.palette.open
            || self.confirm.is_some()
            || self.cheatsheet_open
            || self.pointer_in_find_bar()
        {
            return;
        }
        match state {
            ElementState::Pressed => {
                if self.on_voice_bar_click() {
                    return;
                }
                // The expand toggle straddles the dock's left edge, so check it *before* the
                // resize-edge grab - a click on the handle flips the dock width, not a resize.
                if let Some(btn) = self.dock_button_rect() {
                    let (px, py) = point_f32(self.pointer);
                    if px >= btn.x && px < btn.x + btn.w && py >= btn.y && py < btn.y + btn.h {
                        self.toggle_dock_full_width();
                        return;
                    }
                }
                // Grabbing the open dock's left edge starts a resize drag (consumes the press).
                if self.on_dock_edge() {
                    self.dock_resizing = true;
                    return;
                }
                // Grabbing the full sidebar's right edge starts a resize drag (design §12).
                if self.on_sidebar_edge() {
                    self.sidebar_resizing = true;
                    return;
                }
                // Clicking the open right dock focuses it (its keyboard controls take over);
                // clicking anywhere else returns keyboard focus to the terminal panes.
                if self.pointer_in_right_dock() {
                    self.on_right_dock_press();
                    return;
                }
                self.dock_focused = false;
                if let Some(hit) = self.sidebar_hit() {
                    match hit {
                        sidebar::Hit::Workspace(index) => self.switch_workspace(index),
                        sidebar::Hit::AddWorkspace => self.add_workspace(),
                        sidebar::Hit::Chips => {}
                        sidebar::Hit::CommandInput => self.open_palette(),
                        // `sidebar_hit` maps a pinned-tile hit to `Tab`, so `Pinned` is
                        // unreachable here; both just activate the tab defensively. A press also
                        // arms a drag so moving the pointer reorders the tab.
                        sidebar::Hit::Tab(index) | sidebar::Hit::Pinned(index) => {
                            self.goto_tab(index);
                            self.dragging_tab = Some(index);
                        }
                        // Clicking a group header collapses / expands it (design §08 #5).
                        sidebar::Hit::GroupHeader(gi) => self.toggle_group(gi),
                        sidebar::Hit::NewTab => self.new_tab(),
                        sidebar::Hit::Util(action) => self.on_util_action(action),
                    }
                } else if let Some((id, rect)) = self.pane_at_pointer() {
                    self.change_tree(|tree| tree.set_focus(id));
                    let (cell_w, cell_h) = self.cell_size();
                    let cell =
                        pointer_cell_in(rect, cell_w, cell_h, self.pane_inset(), self.pointer);
                    self.active_tab_mut().selection = Some((
                        id,
                        Selection {
                            anchor: cell,
                            head: cell,
                        },
                    ));
                    self.selecting = true;
                }
            }
            ElementState::Released => {
                self.selecting = false;
                self.dock_resizing = false;
                self.dragging_tab = None;
                self.release_git_dock_pick();
                // Persist the settled sidebar width/mode once when a resize drag ends.
                if self.sidebar_resizing {
                    self.end_sidebar_resize();
                }
                // A click with no drag clears the (single-cell) selection.
                if self
                    .active_tab()
                    .selection
                    .is_some_and(|(_, sel)| sel.anchor == sel.head)
                {
                    self.active_tab_mut().selection = None;
                }
            }
        }
        self.request_redraw();
    }

    /// A press on the open right dock: focus it, then act on what is under the pointer - on the
    /// timeline, pick the moment and restore the codebase to it (design §10.7 "scrub the track,
    /// or click any entry"); on the git dock, run its target.
    fn on_right_dock_press(&mut self) {
        self.dock_focused = true;
        if let Some(index) = self.timeline_row_at_pointer() {
            self.timeline_select(index);
        }
        if self.git_dock.open {
            self.on_git_dock_click();
        }
        self.request_redraw();
    }

    /// A press on the open git dock: run the target under the pointer. A press anywhere but on
    /// the composer leaves it (an empty composer closes; a draft stays), and anywhere but on the
    /// commit box leaves that.
    fn on_git_dock_click(&mut self) {
        use gitdock::Target;
        let (px, py) = point_f32(self.pointer);
        let target = self.git_dock.target_at(px, py);
        if self.git_dock.composer_focused()
            && !matches!(
                target,
                Some(Target::Compose | Target::Send | Target::Cancel)
            )
        {
            self.git_dock.leave_composer();
        }
        if self.git_dock.commit_focused() && target != Some(Target::Message) {
            self.git_dock.focus_list();
        }
        let Some(target) = target else {
            return;
        };
        match target {
            Target::Init => self.init_repo(),
            Target::Scope(scope) => self.set_review_scope(scope),
            Target::Base => self.open_base_picker(),
            Target::Stage(path) => self.toggle_stage(&path),
            Target::Fold(path) => self.git_dock.toggle_fold(&path),
            Target::Viewed(path) => self.toggle_viewed(&path),
            Target::Row(spot @ Spot::Line { .. }) => self.git_dock.grab_line(&spot, Grab::Row),
            Target::Row(spot) => self.git_dock.set_cursor(spot),
            Target::Comment(spot) => self.git_dock.grab_line(&spot, Grab::Plus),
            Target::Hunk { path, hunk } => self.toggle_hunk(&path, hunk),
            Target::Reply(id) => self.comment_on(&Spot::Thread(id)),
            Target::Resolve(id) => {
                self.change_review(|review| review.resolve(id, Author::Human, None, review::now()));
            }
            Target::Reopen(id) => self.change_review(|review| review.reopen(id)),
            Target::Delete(id) => self.change_review(|review| review.delete(id)),
            Target::Compose => self.git_dock.focus_composer(),
            Target::Send => self.send_comment(),
            Target::Cancel => self.git_dock.close_composer(),
            Target::Message => self.git_dock.focus_commit(),
        }
    }

    /// Dragging across the git dock's diff lines picks them for one comment; `true` while a
    /// pick is live (it takes the pointer).
    fn drag_git_dock_pick(&mut self) -> bool {
        if !self.git_dock.grabbing() {
            return false;
        }
        let (_, py) = point_f32(self.pointer);
        if self.git_dock.drag_to(py) {
            self.request_redraw();
        }
        true
    }

    /// Letting go of a pick of diff lines opens the composer on them.
    fn release_git_dock_pick(&mut self) {
        if self.git_dock.release_pick() {
            if let Some(spot) = self.git_dock.cursor().cloned() {
                self.comment_on(&spot);
            }
        }
    }

    /// Track the git dock target under the pointer, repainting when it changes (the dock's
    /// hover states: the `+` on a line, the buttons); the target, for the pointer's shape.
    fn hover_git_dock(&mut self) -> Option<gitdock::Target> {
        let over = self.git_dock.open && self.pointer_in_right_dock() && !self.on_dock_edge();
        let changed = if over {
            let (px, py) = point_f32(self.pointer);
            self.git_dock.hover_at(px, py)
        } else {
            self.git_dock.clear_hover()
        };
        if changed {
            self.request_redraw();
        }
        self.git_dock.hovered().cloned()
    }

    /// A left press or release over the settings view (design §10.9): run the widget under the
    /// pointer - switch category, focus a row, flip a toggle, choose a segment or a theme card,
    /// set (and start dragging) a slider, or open a text edit. An open text edit commits first,
    /// as a blur would; an invalid draft stays open with its error toast and swallows the click.
    fn on_settings_click(&mut self, state: ElementState) {
        use settings::Target;
        if state == ElementState::Released {
            self.settings.drag = None;
            return;
        }
        let (px, py) = point_f32(self.pointer);
        let target = settings::target_at(&self.settings_targets, px, py);
        if let Some(editing) = self.settings.editing_index() {
            let on_the_draft = matches!(target,
                Some(Target::Text(i) | Target::Workspaces(workspace::Target::Row(i))) if i == editing);
            if on_the_draft || !self.commit_settings_edit() {
                return;
            }
        }
        let Some(target) = target else {
            self.request_redraw();
            return;
        };
        let written = match target {
            Target::Close => {
                self.close_settings();
                None
            }
            Target::Category(index) => {
                let was_on_agents = self.settings.on_agents_page();
                self.settings.select_category(index);
                self.check_agents_on_arrival(was_on_agents);
                None
            }
            Target::Row(index) => {
                self.settings.select(index);
                None
            }
            Target::Toggle(index) => {
                self.settings.select(index);
                self.settings.activate(&mut self.config)
            }
            Target::Choose { index, option } => {
                self.settings.choose(&mut self.config, index, option)
            }
            Target::Slider { index, x, w } => {
                self.settings.drag = Some(target);
                self.settings
                    .slide(&mut self.config, index, (px - x) / w.max(1.0))
            }
            Target::Text(index) => {
                self.settings.select(index);
                self.settings.start_text_edit(&self.config);
                None
            }
            Target::Workspaces(target) => {
                self.on_workspaces_click(target);
                None
            }
            Target::Agents(target) => {
                self.on_agents_click(target);
                None
            }
        };
        if let Some(key) = written {
            self.apply_setting_change(key);
        }
        self.request_redraw();
    }

    /// Commit the open settings text edit, as Enter or a click elsewhere does: a config value
    /// is validated first (an invalid draft stays open behind its error toast, returning
    /// `false`); a Workspaces-page rename applies to its row.
    fn commit_settings_edit(&mut self) -> bool {
        if self.settings.on_workspaces_page() {
            let row = self.focused_workspace_row();
            if let Some(name) = self.settings.editing.take() {
                match row {
                    workspace::Row::Workspace(w) => self.rename_workspace(w, &name),
                    workspace::Row::Group { workspace, group } => {
                        self.rename_group(workspace, group, &name);
                    }
                    workspace::Row::Add => {}
                }
            }
            return true;
        }
        match self.settings.commit_text(&mut self.config) {
            Ok(Some(key)) => self.apply_setting_change(key),
            Ok(None) => {}
            Err(error) => {
                self.show_toast(error.to_string(), ToastKind::Error);
                return false;
            }
        }
        true
    }

    /// Keys on the Settings > Workspaces page: `↑/↓` move between rows, `←/→` step the focused
    /// row's workspace icon, Enter renames the row (or adds a workspace on "New workspace"),
    /// and Delete / Backspace removes it - a workspace after a confirm, a group keeping its tabs.
    fn on_workspaces_key(&mut self, key_event: &KeyEvent) {
        let entries = self.workspace_entries();
        let count = workspace::rows(&entries).len();
        self.settings.move_row(0, count);
        let row = self.focused_workspace_row();
        match key_event.logical_key.as_ref() {
            Key::Named(NamedKey::ArrowUp) => self.settings.move_row(-1, count),
            Key::Named(NamedKey::ArrowDown) => self.settings.move_row(1, count),
            Key::Named(dir @ (NamedKey::ArrowLeft | NamedKey::ArrowRight)) => {
                if let Some(w) = row.workspace() {
                    let delta = if dir == NamedKey::ArrowRight { 1 } else { -1 };
                    self.set_workspace_icon(w, workspace::step_icon(entries[w].icon, delta));
                }
            }
            Key::Named(NamedKey::Enter) => self.activate_workspace_row(row),
            Key::Named(NamedKey::Delete | NamedKey::Backspace) => self.remove_workspace_row(row),
            _ => {}
        }
        self.request_redraw();
    }

    /// A click on the Workspaces page: focus a row, rename or remove it from its buttons, give
    /// the focused row's workspace an icon, or add a workspace.
    fn on_workspaces_click(&mut self, target: workspace::Target) {
        let rows = workspace::rows(&self.workspace_entries());
        match target {
            workspace::Target::Row(i) => self.settings.select_row(i),
            workspace::Target::Rename(i) => {
                self.settings.select_row(i);
                if let Some(&row) = rows.get(i) {
                    self.activate_workspace_row(row);
                }
            }
            workspace::Target::Remove(i) => {
                self.settings.select_row(i);
                if let Some(&row) = rows.get(i) {
                    self.remove_workspace_row(row);
                }
            }
            workspace::Target::Icon(icon) => {
                if let Some(w) = self.focused_workspace_row().workspace() {
                    self.set_workspace_icon(w, icon);
                }
            }
            workspace::Target::Add => self.activate_workspace_row(workspace::Row::Add),
        }
    }

    /// Enter on a Workspaces-page row: rename a workspace or group from its current name, or
    /// add a workspace (switching to it, its row focused) from "New workspace".
    fn activate_workspace_row(&mut self, row: workspace::Row) {
        let entries = self.workspace_entries();
        match row {
            workspace::Row::Workspace(w) => self.settings.start_rename(entries[w].name.clone()),
            workspace::Row::Group { workspace, group } => {
                let name = entries[workspace].groups[group].name.clone();
                self.settings.start_rename(name);
            }
            workspace::Row::Add => {
                self.add_workspace();
                let added = workspace::Row::Workspace(self.workspaces.len() - 1);
                let rows = workspace::rows(&self.workspace_entries());
                if let Some(i) = rows.iter().position(|&r| r == added) {
                    self.settings.select_row(i);
                }
            }
        }
        self.request_redraw();
    }

    /// Remove a Workspaces-page row: a workspace through the confirm modal, a group at once
    /// (its tabs stay, ungrouped).
    fn remove_workspace_row(&mut self, row: workspace::Row) {
        match row {
            workspace::Row::Workspace(w) => self.request_remove_workspace(w),
            workspace::Row::Group { workspace, group } => self.remove_group(workspace, group),
            workspace::Row::Add => {}
        }
    }

    /// Pointer motion over the settings view: drag a grabbed slider, else track the hovered
    /// widget (its row's hover wash) and show the matching cursor.
    fn on_settings_pointer(&mut self) {
        use settings::Target;
        let (px, py) = point_f32(self.pointer);
        if let Some(Target::Slider { index, x, w }) = self.settings.drag {
            if let Some(key) = self
                .settings
                .slide(&mut self.config, index, (px - x) / w.max(1.0))
            {
                self.apply_setting_change(key);
            }
            return;
        }
        let hover = settings::target_at(&self.settings_targets, px, py);
        if hover != self.settings.hover {
            self.settings.hover = hover;
            self.request_redraw();
        }
        if let Some(window) = self.window.as_ref() {
            window.set_cursor(match hover {
                Some(Target::Text(_)) => CursorIcon::Text,
                Some(
                    Target::Row(_)
                    | Target::Workspaces(workspace::Target::Row(_))
                    | Target::Agents(agents::Target::Row(_)),
                )
                | None => CursorIcon::Default,
                Some(_) => CursorIcon::Pointer,
            });
        }
    }

    /// Switch to an earlier or later workspace by a wheel or trackpad `delta` over the sidebar
    /// (see [`wheel_switches_workspace`] and [`chip_steps`]), stopping at the first and the last.
    /// The row scrolls to keep the new active chip in view.
    fn scroll_workspaces(&mut self, delta: MouseScrollDelta) {
        let tile = f64::from(sidebar::CHIP_STEP) * self.scale;
        let steps = chip_steps(delta, &mut self.chip_swipe, tile);
        if steps != 0 {
            self.switch_workspace(step_index(
                self.active_workspace,
                self.workspaces.len(),
                steps,
            ));
        }
    }

    /// Scroll the scrollback of the pane under the pointer by a wheel `delta`.
    fn on_mouse_wheel(&mut self, delta: MouseScrollDelta) {
        // A scroll during an overlay's fade-out dismisses it rather than scrolling the pane
        // behind the still-visible palette / confirm modal.
        if self.settle_confirm_close() || self.settle_palette_close() {
            return;
        }
        let lines = match delta {
            MouseScrollDelta::LineDelta(_, y) => notch_lines(f64::from(y)),
            MouseScrollDelta::PixelDelta(pos) => wheel_lines(pos.y / 20.0),
        };
        // The base drop-down takes the wheel while open: over it, its rows scroll (winit's
        // positive delta is up); nothing behind it moves.
        if self.base_picker.is_some() {
            let over = self
                .base_picker_panel()
                .is_some_and(|panel| voicebar::contains(panel, point_f32(self.pointer)));
            if over && lines != 0 {
                if let Some(picker) = self.base_picker.as_mut() {
                    picker.scroll_rows(-lines);
                }
                self.request_redraw();
            }
            return;
        }
        // The settings view covers the panes; a wheel over it must not scroll a hidden terminal.
        // It scrolls the active page's rows, which overflow in a short window.
        if self.settings.open {
            if lines != 0 {
                self.settings.scroll_rows(lines);
                self.request_redraw();
            }
            return;
        }
        let in_sidebar = self.pointer_in_sidebar();
        if wheel_switches_workspace(delta, self.sidebar_hit(), in_sidebar) {
            // A wheel switches workspaces only when a click on a chip would: never under a
            // modal surface, which would then act on the workspace left behind.
            let modal = self.onboarding.is_some()
                || self.context_menu.is_some()
                || self.palette.open
                || self.confirm.is_some()
                || self.cheatsheet_open;
            if !modal {
                self.scroll_workspaces(delta);
            }
            return;
        }
        // Nothing else in the sidebar takes the wheel, and the hover-expanded rail covers panes
        // it must not scroll.
        if in_sidebar || lines == 0 {
            return;
        }
        // The git dock is outside `pane_at_pointer`, so route a wheel/trackpad gesture over it to
        // the review. Winit's positive delta means scrolling up; the review's positive delta
        // advances downward, hence the sign inversion.
        if self.git_dock.open && self.pointer_in_right_dock() {
            self.git_dock.scroll_rows(-lines);
            self.request_redraw();
            return;
        }
        if let Some((id, _)) = self.pane_at_pointer() {
            if let Some(term) = self.active_tab_mut().panes.get_mut(&id) {
                term.scroll_lines(lines);
            }
            // Scrolling the view produces no shell output, so nothing else wakes the loop to
            // repaint - request it here so the scrolled scrollback shows immediately.
            self.request_redraw();
        }
    }
}

/// Owned per-pane frame data the borrowed [`PaneView`]s point at during a repaint.
struct PaneFrame {
    rect: PxRect,
    origin: (f32, f32),
    rows: Vec<Vec<GridCell>>,
    cursor: (usize, usize),
    cursor_shape: CursorShape,
    selection: Vec<(usize, usize)>,
    focused: bool,
    /// The empty-state brand watermark's bounding box, for a pristine tab (design §10.2).
    logo: Option<PxRect>,
}

impl PaneFrame {
    /// Borrow this owned frame as a [`PaneView`] for the renderer / headless capture.
    fn view(&self) -> PaneView<'_> {
        PaneView {
            rect: self.rect,
            origin: self.origin,
            rows: &self.rows,
            cursor: self.cursor,
            cursor_shape: self.cursor_shape,
            selection: &self.selection,
            focused: self.focused,
            logo: self.logo,
        }
    }
}

/// Owned pane-overlay display list the borrowed [`PaneOverlayView`] points at: the per-pane
/// scrims, quads and labels, then the window chrome sharing the pass (the find bar).
#[derive(Default)]
struct PaneOverlayPaint {
    scrims: Vec<PxRect>,
    quads: Vec<skelly_render::ChromeQuad>,
    labels: Vec<ProseLabel>,
    window_quads: Vec<skelly_render::ChromeQuad>,
    window_labels: Vec<ProseLabel>,
}

impl PaneOverlayPaint {
    /// Borrow this display list as a [`PaneOverlayView`], the panes' part clipped to `zone`.
    fn view(&self, zone: Option<PxRect>) -> PaneOverlayView<'_> {
        PaneOverlayView {
            zone,
            scrims: &self.scrims,
            quads: &self.quads,
            labels: &self.labels,
            window_quads: &self.window_quads,
            window_labels: &self.window_labels,
        }
    }
}

/// Owned command-palette frame data the borrowed [`OverlayView`] points at.
struct PaletteFrame {
    panel: PxRect,
    quads: Vec<skelly_render::ChromeQuad>,
    labels: Vec<skelly_render::ProseLabel>,
}

/// Owned "running job" confirm-modal frame data the borrowed [`OverlayView`] points at
/// (like [`PaletteFrame`], but with no content quads - just the centered message).
struct ConfirmFrame {
    panel: PxRect,
    quads: Vec<skelly_render::ChromeQuad>,
    labels: Vec<skelly_render::ProseLabel>,
}

/// The scrollback find bar state (design §11 `⌘F`): the query and the current match hit.
struct FindState {
    query: String,
    hit: Option<skelly_term::FindHit>,
    /// Whether a non-empty query has been searched (so the bar can show "no match").
    searched: bool,
}

/// Owned first-run onboarding frame data the borrowed [`OverlayView`] points at.
struct OnboardingFrame {
    panel: PxRect,
    quads: Vec<skelly_render::ChromeQuad>,
    labels: Vec<skelly_render::ProseLabel>,
}

/// Hand the right `dock` as shown, if any, to its layer, and clear the other dock's.
fn set_dock_layers(renderer: &mut Renderer, dock: Option<&(dockslide::Dock, dockslide::Frame)>) {
    match dock {
        Some((dockslide::Dock::Git, frame)) => renderer.set_git_dock(Some(&GitDockView {
            panel: frame.panel,
            clip: frame.clip,
            quads: &frame.quads,
            labels: &frame.labels,
        })),
        _ => renderer.set_git_dock(None),
    }
    match dock {
        Some((dockslide::Dock::Timeline, frame)) => renderer.set_timeline(Some(&TimelineView {
            panel: frame.panel,
            clip: frame.clip,
            quads: &frame.quads,
            labels: &frame.labels,
        })),
        _ => renderer.set_timeline(None),
    }
}

/// The right dock's and the settings view's motion: each layer's move in flight, and its last
/// paint, which a layer that closes leaves as.
#[derive(Default)]
struct LayerMotion {
    /// The right dock's edge moving to where it rests (a dock opening or closing), while it
    /// moves.
    dock_slide: Option<dockslide::Slide>,
    /// The open right dock as last painted, so a dock that closes slides out as it was.
    dock_painted: Option<dockslide::Painted>,
    /// The settings view fading in or out, while it fades.
    settings_fade: Option<fade::Fade>,
    /// The settings view as last painted, so a view that closes fades out as it was.
    settings_painted: Option<SettingsFrame>,
}

/// Owned settings-view frame data the borrowed [`SettingsView`] points at.
struct SettingsFrame {
    panel: PxRect,
    nav_divider_x: f32,
    quads: Vec<skelly_render::ChromeQuad>,
    labels: Vec<skelly_render::ProseLabel>,
}

/// `path` with the home directory collapsed to `~` (for the status line), else the path
/// as-is. Best-effort; falls back to the lossy string form.
/// Expand a home-collapsed cwd (`~` / `~/rel`, as [`home_relative`] produces) back to an
/// absolute path, for re-opening a restored pane in its saved directory. A path that is
/// already absolute (was outside `$HOME`) is returned unchanged.
fn expand_home(s: &str) -> std::path::PathBuf {
    if let Some(rest) = s.strip_prefix('~') {
        if let Some(home) = std::env::var_os("HOME") {
            let mut path = std::path::PathBuf::from(home);
            let rest = rest.strip_prefix('/').unwrap_or(rest);
            if !rest.is_empty() {
                path.push(rest);
            }
            return path;
        }
    }
    std::path::PathBuf::from(s)
}

fn home_relative(path: &std::path::Path) -> String {
    let full = path.to_string_lossy().into_owned();
    if let Some(home) = std::env::var_os("HOME") {
        let home = std::path::Path::new(&home);
        if let Ok(rel) = path.strip_prefix(home) {
            return if rel.as_os_str().is_empty() {
                "~".to_owned()
            } else {
                format!("~/{}", rel.to_string_lossy())
            };
        }
    }
    full
}

/// Backslash-escape a dropped file path so it pastes as a single shell argument (spaces and
/// shell metacharacters escaped). Alphanumerics, path separators, and safe punctuation pass
/// through; non-ASCII (UTF-8) bytes are left intact so the path stays valid.
fn shell_escape_path(path: &std::path::Path) -> String {
    let s = path.to_string_lossy();
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        if c.is_ascii_alphanumeric()
            || matches!(
                c,
                '/' | '.' | '_' | '-' | '~' | '+' | ',' | '=' | ':' | '@' | '%'
            )
            || !c.is_ascii()
        {
            out.push(c);
        } else {
            out.push('\\');
            out.push(c);
        }
    }
    out
}

/// The login shell's command name (the `SHELL` env's basename), for the status line;
/// defaults to `sh`.
fn shell_name() -> String {
    std::env::var_os("SHELL")
        .map(std::path::PathBuf::from)
        .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned()))
        .unwrap_or_else(|| "sh".to_owned())
}

/// Modal editors whose terminal cursor shape signals their edit mode (block = normal, bar =
/// insert, underline = replace). Gating the status-line mode on a known modal editor (design
/// §10.4) avoids showing a bogus "mode" at an ordinary shell prompt.
const MODAL_EDITORS: &[&str] = &[
    "nvim", "vim", "vi", "nvi", "hx", "helix", "kak", "vis", "amp",
];

/// The editor mode to show in the focused pane's status line (design §10.4): `None` unless the
/// foreground process `job` is a known modal editor, else its mode derived from the real cursor
/// `shape` the editor set. This reports the editor's actual mode (from `DECSCUSR`), not a guess -
/// the filetype segment the guide also shows stays out (it needs editor RPC Skelly lacks).
fn editor_mode(job: Option<&str>, shape: skelly_term::CursorShape) -> Option<&'static str> {
    let name = job?;
    if !MODAL_EDITORS.iter().any(|e| name.eq_ignore_ascii_case(e)) {
        return None;
    }
    Some(match shape {
        skelly_term::CursorShape::Bar => "INSERT",
        skelly_term::CursorShape::Underline => "REPLACE",
        skelly_term::CursorShape::Block | skelly_term::CursorShape::Hidden => "NORMAL",
    })
}

/// Map the configured default cursor style (`appearance.cursor`) to the terminal's cursor shape,
/// applied as each pane's resting cursor (a program's `DECSCUSR` still overrides it).
fn config_cursor_shape(cursor: skelly_config::CursorStyle) -> skelly_term::CursorShape {
    match cursor {
        skelly_config::CursorStyle::Block => skelly_term::CursorShape::Block,
        skelly_config::CursorStyle::Bar => skelly_term::CursorShape::Bar,
        skelly_config::CursorStyle::Underline => skelly_term::CursorShape::Underline,
    }
}

/// Map the terminal's requested cursor shape to the renderer's, so the drawn cursor honors what
/// the running program set via `DECSCUSR` (e.g. vim's block/bar/underline per mode).
fn render_cursor_shape(shape: skelly_term::CursorShape) -> CursorShape {
    match shape {
        skelly_term::CursorShape::Block => CursorShape::Block,
        skelly_term::CursorShape::Bar => CursorShape::Bar,
        skelly_term::CursorShape::Underline => CursorShape::Underline,
        skelly_term::CursorShape::Hidden => CursorShape::Hidden,
    }
}

/// The editor filetype to show in the focused pane's status line (design §10.4): `None` unless
/// the foreground process `job` is a modal editor that named an open file in the window `title`
/// (e.g. `main.rs (…) - NVIM`). The filetype is derived from that real filename's extension - not
/// a guess - and only for a known code extension, so an unrelated title never shows a bogus one.
fn editor_filetype(job: Option<&str>, title: Option<&str>) -> Option<&'static str> {
    let name = job?;
    if !MODAL_EDITORS.iter().any(|e| name.eq_ignore_ascii_case(e)) {
        return None;
    }
    // Scan the title's tokens for the first `name.ext` with a recognized code extension.
    title?
        .split(|c: char| c.is_whitespace() || matches!(c, '/' | '\\' | '(' | ')' | '[' | ']'))
        .filter_map(|tok| tok.rsplit_once('.'))
        .find_map(|(_, ext)| filetype_for_ext(ext))
}

/// The editor filetype name for a file extension (nvim's names for the common code types), or
/// `None` for an unrecognized extension (so a stray dotted token never reads as a filetype).
fn filetype_for_ext(ext: &str) -> Option<&'static str> {
    Some(match ext.to_ascii_lowercase().as_str() {
        "rs" => "rust",
        "py" => "python",
        "js" | "cjs" | "mjs" => "javascript",
        "ts" => "typescript",
        "jsx" => "javascriptreact",
        "tsx" => "typescriptreact",
        "go" => "go",
        "c" | "h" => "c",
        "cc" | "cpp" | "cxx" | "hpp" | "hxx" => "cpp",
        "rb" => "ruby",
        "java" => "java",
        "kt" | "kts" => "kotlin",
        "swift" => "swift",
        "lua" => "lua",
        "vim" => "vim",
        "sh" | "bash" | "zsh" => "sh",
        "toml" => "toml",
        "json" => "json",
        "yaml" | "yml" => "yaml",
        "md" | "markdown" => "markdown",
        "html" | "htm" => "html",
        "css" => "css",
        "scss" | "sass" => "scss",
        "sql" => "sql",
        "zig" => "zig",
        _ => return None,
    })
}

/// The cap on files the palette's `/` mode gathers (keeps the walk fast on a huge tree).
const MAX_WALK_FILES: usize = 4000;
/// The deepest directory level the file walk descends.
const MAX_WALK_DEPTH: usize = 8;

/// The working-directory files for the palette's `/` files mode (design §10.8): a bounded walk
/// of the process cwd returning paths relative to it, skipping hidden entries and heavy vendor /
/// vcs directories. Best-effort - unreadable directories are silently skipped.
fn gather_files() -> Vec<String> {
    let root = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    let mut out = Vec::new();
    walk_files(&root, &root, &mut out, 0);
    out
}

fn walk_files(root: &std::path::Path, dir: &std::path::Path, out: &mut Vec<String>, depth: usize) {
    if out.len() >= MAX_WALK_FILES || depth > MAX_WALK_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= MAX_WALK_FILES {
            return;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        // Skip hidden entries + notoriously large vendor / build / vcs trees.
        if name.starts_with('.') || matches!(name.as_ref(), "node_modules" | "target" | "vendor") {
            continue;
        }
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        let path = entry.path();
        if file_type.is_dir() {
            walk_files(root, &path, out, depth + 1);
        } else if file_type.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_string_lossy().into_owned());
            }
        }
    }
}

/// The command name of process `pid`, for the "process running on close" confirm. Shells
/// `ps -o comm= -p <pid>` (portable across macOS and Linux) and returns just the basename;
/// `None` if the lookup fails. Best-effort - the caller falls back to a generic label.
fn process_name(pid: u32) -> Option<String> {
    let output = std::process::Command::new("ps")
        .args(["-o", "comm=", "-p", &pid.to_string()])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let name = String::from_utf8_lossy(&output.stdout);
    let name = name.trim();
    // `comm` can be a full path on macOS; show just the executable name.
    let base = name.rsplit('/').next().unwrap_or(name).trim();
    (!base.is_empty()).then(|| base.to_owned())
}

/// The working directory of process `pid`, best-effort (for the live status-line cwd + the
/// cwd-based tab title). On Linux this reads the `/proc/<pid>/cwd` symlink; macOS has no
/// `/proc`, so it shells `lsof` for the process's `cwd` descriptor. `None` on any failure - the
/// caller keeps the pane's last known cwd.
#[cfg(target_os = "linux")]
fn process_cwd(pid: u32) -> Option<std::path::PathBuf> {
    std::fs::read_link(format!("/proc/{pid}/cwd")).ok()
}

/// See [`process_cwd`]. macOS build: `lsof -a -p <pid> -d cwd -Fn` prints field-prefixed lines;
/// the working directory is the one prefixed with `n`.
#[cfg(target_os = "macos")]
fn process_cwd(pid: u32) -> Option<std::path::PathBuf> {
    // Use macOS's fixed system path: a GUI-launched app may have launchd's minimal PATH, and cwd
    // tracking is exactly what prevents git features from falling back to the launch checkout.
    let output = std::process::Command::new("/usr/sbin/lsof")
        .args(["-a", "-p", &pid.to_string(), "-d", "cwd", "-Fn"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&output.stdout);
    text.lines()
        .find_map(|line| line.strip_prefix('n'))
        .filter(|path| !path.is_empty())
        .map(std::path::PathBuf::from)
}

/// See [`process_cwd`]. Fallback for platforms without a known cwd source (Skelly targets macOS
/// and Linux; this keeps the build honest elsewhere).
#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn process_cwd(_pid: u32) -> Option<std::path::PathBuf> {
    None
}

/// The final path component of a (possibly home-collapsed) directory string, for the cwd-based
/// tab title (design §10.3): `~/Developer/skelly` -> `skelly`, `~` -> `~`, `/` -> `/`.
fn dir_basename(cwd: &str) -> String {
    cwd.rsplit('/')
        .find(|part| !part.is_empty())
        .unwrap_or(cwd)
        .to_owned()
}

/// A tab's automatic title from `[tabs] title` (design §10.3): `branch` the focused pane's
/// checked-out branch, `cwd` its directory basename, `command` its running command. An absent
/// source falls back to the directory, then the command; `custom` has no automatic title, so the
/// tab stays `Tab N` until it is renamed.
fn auto_title(
    source: TabTitle,
    branch: Option<&str>,
    dir: Option<String>,
    job: Option<&str>,
) -> Option<String> {
    let job = job.map(str::to_owned);
    match source {
        TabTitle::Custom => None,
        TabTitle::Branch => branch.map(str::to_owned).or(dir).or(job),
        TabTitle::Cwd => dir.or(job),
        TabTitle::Command => job.or(dir),
    }
}

/// `dir` as the git poll read it, or `None` while the poll has not read `dir` or its repo yet.
fn polled_place(
    dir: &std::path::Path,
    roots: &HashMap<std::path::PathBuf, Option<std::path::PathBuf>>,
    timelines: &HashMap<std::path::PathBuf, RepoTimeline>,
) -> Option<Place> {
    let branch = match roots.get(dir)? {
        Some(root) => timelines.get(root)?.branch.clone(),
        None => None,
    };
    Some(Place {
        dir: dir_basename(&home_relative(dir)),
        branch,
    })
}

/// Resolve a terminal cell into a render cell against the active ANSI palette,
/// folding in the palette-dependent SGR effects: *dim* reduces the foreground
/// intensity and *reverse video* swaps foreground and background (using the
/// palette's default background when the cell has none). Bold/italic/underline pass
/// through for the renderer to apply.
fn resolve_cell(cell: &TermCell, palette: &AnsiPalette, bold_bright: bool) -> GridCell {
    let bold = cell.attrs.contains(CellAttrs::BOLD);
    // With `bold_is_bright`, bold text in a normal ANSI color (0-7) renders in that color's
    // bright variant (8-15) - the common terminal convention.
    let fg_color = match cell.fg {
        CellColor::Indexed(i) if bold && bold_bright && i < 8 => CellColor::Indexed(i + 8),
        other => other,
    };
    let mut fg = resolve_fg(fg_color, palette);
    let mut bg = resolve_bg(cell.bg, palette);
    if cell.attrs.contains(CellAttrs::DIM) {
        fg = dim(fg);
    }
    if cell.attrs.contains(CellAttrs::INVERSE) {
        let fill = fg;
        fg = bg.unwrap_or_else(|| palette.default_bg());
        bg = Some(fill);
    }
    GridCell {
        c: cell.c,
        fg,
        bg,
        bold,
        italic: cell.attrs.contains(CellAttrs::ITALIC),
        underline: cell.attrs.contains(CellAttrs::UNDERLINE),
    }
}

/// Resolve a cell's foreground color against the active ANSI palette.
fn resolve_fg(color: CellColor, palette: &AnsiPalette) -> Srgb {
    match color {
        CellColor::Default => palette.default_fg(),
        CellColor::Indexed(index) => palette.indexed(index),
        CellColor::Rgb(r, g, b) => Srgb { r, g, b },
    }
}

/// Resolve a cell's background; the default background gets no fill (`None`).
fn resolve_bg(color: CellColor, palette: &AnsiPalette) -> Option<Srgb> {
    match color {
        CellColor::Default => None,
        CellColor::Indexed(index) => Some(palette.indexed(index)),
        CellColor::Rgb(r, g, b) => Some(Srgb { r, g, b }),
    }
}

/// Reduce a foreground color's intensity to ~60% for the SGR *dim* attribute.
fn dim(c: Srgb) -> Srgb {
    let faint = |v: u8| u8::try_from(u16::from(v) * 3 / 5).unwrap_or(v);
    Srgb {
        r: faint(c.r),
        g: faint(c.g),
        b: faint(c.b),
    }
}

impl ApplicationHandler<Wakeup> for App {
    fn resumed(&mut self, event_loop: &ActiveEventLoop) {
        if self.window.is_some() {
            return;
        }
        let attributes = Window::default_attributes()
            .with_title("skelly")
            .with_inner_size(LogicalSize::new(960.0, 600.0));
        // macOS: a transparent, full-size-content-view title bar so app chrome extends to the
        // top edge with the traffic lights floating inset top-left (design §08 anatomy #1, the
        // standard native-terminal look). The title text is hidden; the buttons stay visible +
        // functional, and the title-bar height stays draggable. `content_top` reserves the
        // strip below them so nothing sits under the lights.
        #[cfg(target_os = "macos")]
        let attributes = {
            use winit::platform::macos::WindowAttributesExtMacOS;
            attributes
                .with_titlebar_transparent(true)
                .with_title_hidden(true)
                .with_fullsize_content_view(true)
        };
        let window = match event_loop.create_window(attributes) {
            Ok(window) => Arc::new(window),
            Err(err) => {
                tracing::error!(%err, "failed to create window");
                event_loop.exit();
                return;
            }
        };
        // Install the native macOS application menu so the standard system shortcuts (⌘H hide,
        // ⌘M minimize, ⌘Q quit, …) work - winit provides none. `resumed` runs on the main thread.
        #[cfg(target_os = "macos")]
        if let Some(mtm) = objc2_foundation::MainThreadMarker::new() {
            menu::install(mtm);
        }

        let size = window.inner_size();
        self.scale = window.scale_factor();
        self.measure.set_scale(scale32(self.scale));
        self.size = (size.width, size.height);
        // Seed the status-line context (cwd · shell) for the first paint; branch/dirty come from
        // the active repo's timeline projection once seeded (below).
        self.status_cwd = home_relative(&std::env::current_dir().unwrap_or_default());
        self.status_shell = shell_name();
        let renderer = Renderer::new(
            window.clone(),
            size.width,
            size.height,
            self.scale,
            &self.config.appearance,
        );

        self.window = Some(window);
        self.renderer = Some(renderer);
        // Restore the saved workspace / tab / pane layout before the first `sync_layout`, so
        // its shells are spawned in their saved cwds (design/README.md persist scope: layout
        // only). `sync_layout` then just re-fits them and heals any that failed to spawn.
        if self.config.session.persist {
            if let Some(state) = session_state::SessionState::load_default() {
                self.restore_session(state);
            }
        }
        // Spawn the shell for the initial pane (and size it to the viewport).
        self.sync_layout();
        if self.active_tab().panes.is_empty() {
            tracing::error!("failed to spawn the initial shell");
            event_loop.exit();
            return;
        }
        // Seed the active pane's repo with its "session started" anchor (so it exists even if the
        // user commits before the first cwd poll). This must use the pane context, not Skelly's own
        // launch cwd: a restored pane or foreground agent may be in a linked worktree while the app
        // process remains in the main checkout.
        let active_cwd = self.active_pane_cwd();
        self.status_cwd = home_relative(&active_cwd);
        self.active_root = Repo::discover(&active_cwd)
            .ok()
            .flatten()
            .map(|r| r.root().to_path_buf());
        self.active_cwd = Some(active_cwd);
        self.ensure_active_seeded();
        self.sync_active_status();
        // Start recording working-tree edits into every tab's repo timeline (design §10.5).
        self.start_git_poll();
        // Publish the initial panes' pids and start the off-thread cwd poll (status line + titles).
        self.refresh_poll_pids();
        self.start_cwd_poll();
        // Wayland gives no app a system-wide key, so the hold-to-talk key works in the window.
        #[cfg(target_os = "linux")]
        if winit::platform::wayland::ActiveEventLoopExtWayland::is_wayland(event_loop) {
            self.listen.key.window_only();
        }
        // Hands-free listening resumes at launch and makes this the listening window.
        self.sync_listening();
        tracing::info!(
            panes = self.active_tab().panes.len(),
            "window, GPU, and shell ready"
        );
    }

    fn user_event(&mut self, _event_loop: &ActiveEventLoop, event: Wakeup) {
        match event {
            // New shell output arrived; ask the window to repaint.
            Wakeup::Shell => {
                self.drain_voice();
                self.request_redraw();
            }
            Wakeup::Voice => self.drain_voice(),
            // A fresh working-tree status; record any new edits (repaints only if it changed).
            Wakeup::GitPoll => self.drain_git_poll(),
            // Fresh per-pane cwds from the poll thread; apply them (status line, titles, git dock).
            Wakeup::CwdPoll => self.drain_cwd_poll(),
            Wakeup::Rewind => self.drain_rewind(),
            Wakeup::DockRead => self.drain_dock_reads(),
            Wakeup::Agents => self.drain_agents(),
            Wakeup::HoldKey { id, pressed } => self.hold_key_event(id, pressed),
        }
    }

    fn exiting(&mut self, _event_loop: &ActiveEventLoop) {
        if let Some(dictation) = self.dictation.take() {
            dictation.job.shutdown();
        }
        self.listen.shutdown();
        if let Some(playback) = self.playback.take() {
            playback.job.shutdown();
        }
        // Never leave the user's working tree rewound: quitting mid-scrub puts the live state back
        // before anything else, so closing Skelly can never be how work goes missing.
        self.rewinder.finish();
        // Persist the current layout so the next launch restores it (design/README.md persist
        // scope: layout only). Best-effort - a write failure just means a fresh next launch.
        if self.config.session.persist {
            if let Err(err) = self.session_snapshot().save_default() {
                tracing::warn!(%err, "failed to save session state");
            }
        }
        // This session's snapshots are session state; drop the whole per-process store.
        let _ = std::fs::remove_dir_all(skelly_session::session_root());
    }

    fn window_event(&mut self, event_loop: &ActiveEventLoop, _id: WindowId, event: WindowEvent) {
        match event {
            WindowEvent::CloseRequested => event_loop.exit(),
            // Push-to-talk ends with focus; spoken replies and hands-free listening go on.
            WindowEvent::Focused(false) => {
                self.cancel_dictation("Capture cancelled: window lost focus");
                self.hold_key_blurred();
            }
            WindowEvent::Focused(true) => self.claim_listening(),
            WindowEvent::ModifiersChanged(modifiers) => self.modifiers = modifiers.state(),
            WindowEvent::KeyboardInput {
                event: key_event, ..
            } => {
                self.on_key(event_loop, &key_event);
            }
            WindowEvent::CursorMoved { position, .. } => {
                self.pointer = (position.x, position.y);
                self.on_cursor_moved();
            }
            WindowEvent::CursorLeft { .. } => {
                // The pointer left the window - collapse a hover-expanded rail (design §08).
                if self.rail_expanded {
                    self.set_rail_expanded(false);
                }
            }
            WindowEvent::MouseInput {
                state,
                button: MouseButton::Left,
                ..
            } => self.on_left_click(state),
            WindowEvent::MouseInput {
                state: ElementState::Pressed,
                button: MouseButton::Right,
                ..
            } => self.on_right_click(),
            WindowEvent::MouseWheel { delta, .. } => self.on_mouse_wheel(delta),
            WindowEvent::PinchGesture { delta, phase, .. } => self.on_pinch(delta, phase),
            WindowEvent::DoubleTapGesture { .. } => self.on_double_tap(),
            WindowEvent::DroppedFile(path) => self.on_file_dropped(&path),
            WindowEvent::ScaleFactorChanged { scale_factor, .. } => {
                // The window moved to a display with a different backing scale factor (e.g. a
                // retina laptop to an external 1x monitor). Re-scale the whole UI so it keeps its
                // intended size at the new pixel density - without this, the surface is physical px
                // while layout/fonts stay at the old scale, so the UI renders tiny on retina. A
                // `Resized` with the new physical size follows and reconfigures the surface.
                self.scale = scale_factor;
                self.measure.set_scale(scale32(self.scale));
                if let Some(renderer) = self.renderer.as_mut() {
                    renderer.set_scale(
                        self.scale,
                        self.config.appearance.font_size,
                        self.config.appearance.line_height,
                    );
                }
                self.sync_layout();
            }
            WindowEvent::Resized(size) => {
                self.size = (size.width, size.height);
                if let Some(renderer) = self.renderer.as_mut() {
                    renderer.resize(size.width, size.height);
                }
                self.sync_layout();
            }
            WindowEvent::RedrawRequested => self.redraw(),
            _ => {}
        }
        // A rapid focus-away/back must cancel even when redraw requests coalesce.
        self.drain_dictation();
    }

    fn about_to_wait(&mut self, event_loop: &ActiveEventLoop) {
        let now = Instant::now();
        self.tick_listening(now);
        // Dismiss an expired toast (design §12) and repaint without it.
        if self.toast.is_some() && now >= self.toast_expires {
            self.toast = None;
            self.request_redraw();
        }
        // Reveal a hover tooltip once its delay elapses (design §09) - a one-shot repaint.
        if let Some((_, since)) = &self.hover_tip {
            if !self.tooltip_visible && now >= *since + HOVER_DELAY {
                self.tooltip_visible = true;
                self.request_redraw();
            }
        }
        // Toggle a blinking caret (design §06) - edge-triggered so it repaints once per flip, only
        // while the focused program requested a blink.
        let blinking = self.focused_cursor_blinking();
        if blinking {
            let off = self.cursor_blink_off(now);
            if off != self.blink_phase {
                self.blink_phase = off;
                self.request_redraw();
            }
        }
        // While any animation is live, poll and repaint each frame so it advances; otherwise idle
        // in `Wait` until the next real event (shell output, input, resize) - or sleep only until
        // the earliest pending deadline (a toast's expiry, or a tooltip's reveal) so the loop
        // wakes exactly then.
        if self.animating(now) {
            event_loop.set_control_flow(ControlFlow::Poll);
            self.request_redraw();
            return;
        }
        let mut deadline: Option<Instant> = self.toast.is_some().then_some(self.toast_expires);
        if let Some(at) = self.listen.deadline() {
            deadline = Some(deadline.map_or(at, |d| d.min(at)));
        }
        if let Some((_, since)) = &self.hover_tip {
            if !self.tooltip_visible {
                let reveal = *since + HOVER_DELAY;
                deadline = Some(deadline.map_or(reveal, |d| d.min(reveal)));
            }
        }
        // Wake at the next caret-blink toggle so the blink keeps ticking while idle.
        if blinking {
            let elapsed = now.saturating_duration_since(self.blink_epoch);
            let ticks = elapsed.as_millis() / CURSOR_BLINK_INTERVAL.as_millis();
            let next = self.blink_epoch
                + CURSOR_BLINK_INTERVAL * u32::try_from(ticks + 1).unwrap_or(u32::MAX);
            deadline = Some(deadline.map_or(next, |d| d.min(next)));
        }
        match deadline {
            Some(d) => event_loop.set_control_flow(ControlFlow::WaitUntil(d)),
            None => event_loop.set_control_flow(ControlFlow::Wait),
        }
    }
}

impl App {
    /// The current cell size `(width, height)` in physical px, or a `1 x 1` fallback
    /// before the renderer exists.
    fn cell_size(&self) -> (f32, f32) {
        self.renderer.as_ref().map_or((1.0, 1.0), |r| {
            let (w, h, _) = r.cell_metrics();
            (w, h)
        })
    }

    /// Open the command palette with the "enter" rise (design §03 motion) - decelerating up
    /// from `OVERLAY_RISE` below rest (or wherever the panel currently sits) to `0`. The loop
    /// polls until it settles.
    fn open_palette(&mut self) {
        let from = overlay_offset_logical(self.palette_anim).unwrap_or(OVERLAY_RISE);
        // Surface the open tabs (by their real titles) + the working-directory files (§10.8).
        let tabs = self.tab_titles();
        let files = gather_files();
        self.palette.open(tabs, files);
        self.palette_anim = Some(OverlayAnim {
            anim: motion::Anim::start(Instant::now(), motion::BASE),
            from,
            to: 0.0,
            curve: motion::DECELERATE,
            closing: false,
        });
        self.request_redraw();
    }

    /// Begin dismissing the palette: the "exit" fall accelerates the panel from its current
    /// offset down to `OVERLAY_RISE`, keeping it rendered until [`animating`](Self::animating)
    /// finalizes the actual close when it settles (or a keypress settles it shut first). A
    /// no-op if the palette is closed or already animating out.
    fn close_palette(&mut self) {
        if self.palette.open && !self.palette_anim.is_some_and(|pa| pa.closing) {
            let from = overlay_offset_logical(self.palette_anim).unwrap_or(0.0);
            self.palette_anim = Some(OverlayAnim {
                anim: motion::Anim::start(Instant::now(), motion::BASE),
                from,
                to: OVERLAY_RISE,
                curve: motion::ACCELERATE,
                closing: true,
            });
            self.request_redraw();
        }
    }

    /// If the palette is mid-dismissal, settle it shut immediately and report `true` (so the
    /// caller can consume the interrupting event). A key/click during the fade-out is then
    /// handled as if the palette were already closed - nothing leaks into the still-visible
    /// palette and no second surface layers over it. Requests a repaint so the dismissed
    /// palette leaves the screen even when the interrupting event itself paints nothing.
    fn settle_palette_close(&mut self) -> bool {
        if self.palette_anim.is_some_and(|pa| pa.closing) {
            self.palette.close();
            self.palette_anim = None;
            self.request_redraw();
            true
        } else {
            false
        }
    }

    /// Advance the animation clocks: when an animation finishes, drop it (finalizing a close
    /// dismissal), then report whether any is still live - the signal the event loop uses to
    /// keep polling + repainting versus falling back to idle `Wait`.
    fn animating(&mut self, now: Instant) -> bool {
        if let Some(pa) = self.palette_anim {
            if pa.anim.done(now) {
                self.palette_anim = None;
                if pa.closing {
                    // The exit finished: actually dismiss the palette now.
                    self.palette.close();
                }
                // Paint one final frame at the settled position, in case this last tick
                // landed a hair before the resting frame was drawn. The queued redraw is
                // delivered even under `Wait`, so no extra poll is needed.
                self.request_redraw();
            }
        }
        if let Some(ca) = self.confirm_anim {
            if ca.anim.done(now) {
                self.confirm_anim = None;
                if ca.closing {
                    // The cancel fall finished: drop the modal now.
                    self.confirm = None;
                }
                self.request_redraw();
            }
        }
        // The active tab's empty-state fade-out (going live): keep ticking until it settles,
        // then drop it so the mark + chips stop being drawn.
        let fade_done = self
            .tabs
            .get(self.active)
            .and_then(|tab| tab.empty_fade)
            .is_some_and(|fade| fade.done(now));
        if fade_done {
            self.tabs[self.active].empty_fade = None;
            self.request_redraw();
        }
        let fading = self
            .tabs
            .get(self.active)
            .is_some_and(|tab| tab.empty_fade.is_some());
        // The active tab's camera (ADR-0011): a pinch the fingers already let go of (left on a
        // tab the user switched away from mid-gesture) springs back, and a settled glide clears.
        if !self.pinching {
            self.release_pinch(false, now);
        }
        let zoom = self.tabs.get(self.active).and_then(|tab| tab.zoom);
        if zoom.is_some_and(|motion| motion.settled(now)) {
            self.tabs[self.active].zoom = None;
            self.request_redraw();
        }
        let zooming = zoom.is_some_and(|motion| motion.gliding(now));
        // The sidebar's workspace swoosh, its edge and its rows: drop each at rest, painting the
        // settled sidebar once.
        if self.swoosh.as_ref().is_some_and(|swoosh| swoosh.done(now)) {
            self.swoosh = None;
            self.request_redraw();
        }
        if self.drawer.as_ref().is_some_and(|drawer| drawer.done(now)) {
            self.drawer = None;
            self.request_redraw();
        }
        if self.glide.as_ref().is_some_and(|glide| glide.done(now)) {
            self.glide = None;
            self.request_redraw();
        }
        // The right dock's slide and the settings view's fade: drop each at rest, with what it
        // slid or faded out, painting the settled frame once.
        if self
            .layers
            .dock_slide
            .as_ref()
            .is_some_and(|slide| slide.done(now))
        {
            self.layers.dock_slide = None;
            self.request_redraw();
        }
        if self
            .layers
            .settings_fade
            .as_ref()
            .is_some_and(|fade| fade.done(now))
        {
            self.layers.settings_fade = None;
            self.request_redraw();
        }
        self.palette_anim.is_some()
            || self.confirm_anim.is_some()
            || fading
            || zooming
            || self.swoosh.is_some()
            || self.drawer.is_some()
            || self.glide.is_some()
            || self.layers.dock_slide.is_some()
            || self.layers.settings_fade.is_some()
    }
}

/// Parse a chord spec like `ctrl+shift+d` into `(modifiers, key)`, or `None` when it names no
/// key. Modifiers: `ctrl`/`control`, `alt`/`opt`/`option`, `shift`, `cmd`/`super`/`meta`.
fn parse_chord(spec: &str) -> Option<(ModifiersState, KeyCode)> {
    let mut mods = ModifiersState::empty();
    let mut key = None;
    for part in spec.split('+') {
        match part.trim().to_ascii_lowercase().as_str() {
            "" => {}
            "ctrl" | "control" => mods |= ModifiersState::CONTROL,
            "alt" | "opt" | "option" => mods |= ModifiersState::ALT,
            "shift" => mods |= ModifiersState::SHIFT,
            "cmd" | "super" | "meta" | "win" => mods |= ModifiersState::SUPER,
            other => key = letter_key_code(other),
        }
    }
    key.map(|k| (mods, k))
}

/// The `KeyCode` for a single lowercase ASCII letter (`a`..=`z`), else `None`.
fn letter_key_code(s: &str) -> Option<KeyCode> {
    if s.len() != 1 {
        return None;
    }
    Some(match s.as_bytes()[0] {
        b'a' => KeyCode::KeyA,
        b'b' => KeyCode::KeyB,
        b'c' => KeyCode::KeyC,
        b'd' => KeyCode::KeyD,
        b'e' => KeyCode::KeyE,
        b'f' => KeyCode::KeyF,
        b'g' => KeyCode::KeyG,
        b'h' => KeyCode::KeyH,
        b'i' => KeyCode::KeyI,
        b'j' => KeyCode::KeyJ,
        b'k' => KeyCode::KeyK,
        b'l' => KeyCode::KeyL,
        b'm' => KeyCode::KeyM,
        b'n' => KeyCode::KeyN,
        b'o' => KeyCode::KeyO,
        b'p' => KeyCode::KeyP,
        b'q' => KeyCode::KeyQ,
        b'r' => KeyCode::KeyR,
        b's' => KeyCode::KeyS,
        b't' => KeyCode::KeyT,
        b'u' => KeyCode::KeyU,
        b'v' => KeyCode::KeyV,
        b'w' => KeyCode::KeyW,
        b'x' => KeyCode::KeyX,
        b'y' => KeyCode::KeyY,
        b'z' => KeyCode::KeyZ,
        _ => return None,
    })
}

/// What a Cmd/Super chord does (design §11).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum SuperChord {
    OpenPane,
    Palette,
    Quit,
    ToggleSidebar,
    CycleSidebar,
    GitDock,
    Timeline,
    Pin,
    NewGroup,
    ReopenTab,
    Settings,
    Cheatsheet,
    Find,
    ClearScrollback,
    FontLarger,
    FontSmaller,
    FontReset,
}

/// Decode a `⌘` chord from its logical character and whether `⇧` is held: `⌘K` new pane,
/// `⌘P` palette, `⌘Q` quit, `⌘B`/`⇧⌘B` sidebar toggle/mode, `⇧⌘G` git dock, `⇧⌘H` timeline,
/// `⇧⌘P` pin, `⇧⌘N` new group, `⇧⌘T` reopen tab, `⌘,` settings, `⌘/` cheatsheet, `⌘F` find,
/// `⌘L` clear scrollback, and `⌘=`/`⌘-`/`⌘0` font size. `None` for anything else.
fn super_chord(ch: &str, shift: bool) -> Option<SuperChord> {
    let is = |key: &str| ch.eq_ignore_ascii_case(key);
    Some(match ch {
        _ if !shift && is("k") => SuperChord::OpenPane,
        _ if !shift && is("p") => SuperChord::Palette,
        _ if is("q") => SuperChord::Quit,
        _ if is("b") && shift => SuperChord::CycleSidebar,
        _ if is("b") => SuperChord::ToggleSidebar,
        _ if shift && is("g") => SuperChord::GitDock,
        _ if shift && is("h") => SuperChord::Timeline,
        _ if shift && is("p") => SuperChord::Pin,
        _ if shift && is("n") => SuperChord::NewGroup,
        _ if shift && is("t") => SuperChord::ReopenTab,
        "," => SuperChord::Settings,
        "/" => SuperChord::Cheatsheet,
        _ if is("f") => SuperChord::Find,
        _ if is("l") => SuperChord::ClearScrollback,
        "=" | "+" => SuperChord::FontLarger,
        "-" | "_" => SuperChord::FontSmaller,
        "0" => SuperChord::FontReset,
        _ => return None,
    })
}

/// Decode a physical key + modifiers into a pane action: plain `⌥` (no `⇧`/`⌃`/`⌘`) with
/// `h/j/k/l` (or `↑/↓`) directional focus, `1..9` focus by number, `Z` zoom, and `W` close.
/// Opening a pane is `⌘K` alone (see `on_super_chord`). Returns `None` for anything else
/// (which then reaches the shell).
fn pane_action(code: KeyCode, mods: ModifiersState) -> Option<PaneAction> {
    // `⌥⌘arrows` are the global session (timeline) shortcuts, handled first. Plain ⌥←/→ are
    // intentionally left to the terminal for word-wise cursor movement.
    if mods != ModifiersState::ALT {
        return None;
    }
    Some(match code {
        KeyCode::KeyZ => PaneAction::Zoom,
        KeyCode::KeyW => PaneAction::Close,
        KeyCode::KeyH => PaneAction::Focus(Dir::Left),
        KeyCode::ArrowDown | KeyCode::KeyJ => PaneAction::Focus(Dir::Down),
        KeyCode::ArrowUp | KeyCode::KeyK => PaneAction::Focus(Dir::Up),
        KeyCode::KeyL => PaneAction::Focus(Dir::Right),
        KeyCode::Digit1 => PaneAction::FocusIndex(0),
        KeyCode::Digit2 => PaneAction::FocusIndex(1),
        KeyCode::Digit3 => PaneAction::FocusIndex(2),
        KeyCode::Digit4 => PaneAction::FocusIndex(3),
        KeyCode::Digit5 => PaneAction::FocusIndex(4),
        KeyCode::Digit6 => PaneAction::FocusIndex(5),
        KeyCode::Digit7 => PaneAction::FocusIndex(6),
        KeyCode::Digit8 => PaneAction::FocusIndex(7),
        KeyCode::Digit9 => PaneAction::FocusIndex(8),
        _ => return None,
    })
}

/// Connect to the system clipboard, degrading to `None` rather than failing the launch when the
/// platform has none we can reach (a headless run, or a Wayland session without `XWayland` - the
/// Linux backend talks X11). The failure is logged because copy/paste quietly doing nothing is
/// otherwise indistinguishable from a keybinding that never fired.
fn open_clipboard() -> Option<arboard::Clipboard> {
    match arboard::Clipboard::new() {
        Ok(clipboard) => Some(clipboard),
        Err(err) => {
            tracing::warn!(%err, "no system clipboard available; copy/paste will do nothing");
            None
        }
    }
}

/// Decode a logical key + modifiers into a clipboard action.
///
/// Copy/paste is the one chord whose modifier genuinely differs per platform (design §11's
/// "mac · linux" column): macOS uses `⌘C`/`⌘V`, Linux uses `Ctrl+Shift+C`/`Ctrl+Shift+V` -
/// bare `Ctrl+C`/`Ctrl+V` belong to the shell as SIGINT and literal-next, which is why every
/// Linux terminal shifts the clipboard up onto `Ctrl+Shift`. Both spellings are accepted on
/// both platforms: a Linux window manager usually grabs `Super` for itself before Skelly ever
/// sees the key, so `Ctrl+Shift` is what actually arrives there.
///
/// `Ctrl+Shift` has to be matched *and consumed* here rather than simply left unbound. The
/// legacy encoder folds shift away when Ctrl is held ([`key_to_bytes`]), so an unhandled
/// `Ctrl+Shift+C` reaches the shell as `0x03` - the standard Linux copy shortcut would
/// interrupt the foreground process.
fn clipboard_action(key: &Key, mods: ModifiersState) -> Option<ClipboardAction> {
    let Key::Character(ch) = key else {
        return None;
    };
    // `⌥` is never part of either spelling, and `Ctrl+Shift` only counts on its own (a stray
    // `⌃⇧⌘` is not a clipboard chord).
    let command = mods.super_key();
    let ctrl_shift = mods.control_key() && mods.shift_key() && !mods.super_key();
    if mods.alt_key() || !(command || ctrl_shift) {
        return None;
    }
    // Shift is part of the Linux chord, so the character arrives uppercased.
    if ch.eq_ignore_ascii_case("c") {
        Some(ClipboardAction::Copy)
    } else if ch.eq_ignore_ascii_case("v") {
        Some(ClipboardAction::Paste)
    } else {
        None
    }
}

/// Decode a physical key + modifiers into a tab action. Tab management uses the
/// platform command modifier (`⌘` on macOS, mapped to `Super` here to match the
/// other `⌘` bindings): `⌘T` new tab, `⌘W` close tab, `⌘1..⌘9` jump to the nth tab;
/// plus `⌥⇧[` / `⌥⇧]` to cycle prev / next (the guide's bracket chords). Matched on
/// the physical key. Returns `None` for anything else (which then reaches the shell).
fn tab_action(code: KeyCode, mods: ModifiersState) -> Option<TabAction> {
    // Plain `⌘` chords (no shift) - so the `⇧⌘` chords (`⇧⌘N` new group, `⇧⌘T` reopen, `⇧⌘P`
    // pin) fall through to `on_super_chord`.
    if mods.super_key() && !mods.alt_key() && !mods.shift_key() {
        return Some(match code {
            KeyCode::KeyT => TabAction::New,
            KeyCode::KeyW => TabAction::Close,
            KeyCode::Digit1 => TabAction::Goto(0),
            KeyCode::Digit2 => TabAction::Goto(1),
            KeyCode::Digit3 => TabAction::Goto(2),
            KeyCode::Digit4 => TabAction::Goto(3),
            KeyCode::Digit5 => TabAction::Goto(4),
            KeyCode::Digit6 => TabAction::Goto(5),
            KeyCode::Digit7 => TabAction::Goto(6),
            KeyCode::Digit8 => TabAction::Goto(7),
            KeyCode::Digit9 => TabAction::Goto(8),
            _ => return None,
        });
    }
    if mods.alt_key() && mods.shift_key() && !mods.super_key() {
        return Some(match code {
            KeyCode::BracketRight => TabAction::Next,
            KeyCode::BracketLeft => TabAction::Prev,
            _ => return None,
        });
    }
    None
}

/// The active-tab index after cycling from `active` among `count` tabs (`forward`
/// advances, otherwise steps back), wrapping around. A lone tab stays put.
fn cycle_index(active: usize, count: usize, forward: bool) -> usize {
    if count <= 1 {
        return active;
    }
    if forward {
        (active + 1) % count
    } else {
        (active + count - 1) % count
    }
}

/// The index `steps` on from `active` among `count` items (negative steps back), stopping at the
/// first and the last: a wheel runs into the ends of a row instead of wrapping around it.
fn step_index(active: usize, count: usize, steps: i32) -> usize {
    let steps = isize::try_from(steps).unwrap_or(0);
    active
        .saturating_add_signed(steps)
        .min(count.saturating_sub(1))
}

/// Remove group `gi` from `groups`, moving its tabs back to the ungrouped list and shifting
/// later groups' members down one index so every `Tab.group` stays valid.
fn ungroup(tabs: &mut [Tab], groups: &mut Vec<TabGroup>, gi: usize) {
    if gi >= groups.len() {
        return;
    }
    groups.remove(gi);
    for tab in tabs {
        tab.group = match tab.group {
            Some(g) if g == gi => None,
            Some(g) if g > gi => Some(g - 1),
            other => other,
        };
    }
}

/// Take the tab at `active` out of a workspace's `tabs`, moving `active` to its neighbour. The
/// only tab leaves a fresh one behind, as closing it would.
fn take_tab(tabs: &mut Vec<Tab>, active: &mut usize) -> Tab {
    let count = tabs.len();
    if count > 1 {
        let tab = tabs.remove(*active);
        *active = index_after_close(*active, count);
        tab
    } else {
        *active = 0;
        std::mem::replace(&mut tabs[0], Tab::new())
    }
}

/// Take group `gi` and every tab in it out of a workspace's `tabs` + `groups`, keeping `active`
/// on its tab - or on the nearest one left when that tab went too. A workspace left without a
/// tab gets a fresh one.
fn take_group(
    tabs: &mut Vec<Tab>,
    active: &mut usize,
    groups: &mut Vec<TabGroup>,
    gi: usize,
) -> (TabGroup, Vec<Tab>) {
    let active_moves = tabs.get(*active).and_then(|t| t.group) == Some(gi);
    let before = tabs[..(*active).min(tabs.len())]
        .iter()
        .filter(|t| t.group != Some(gi))
        .count();
    let (moved, kept): (Vec<Tab>, Vec<Tab>) = std::mem::take(tabs)
        .into_iter()
        .partition(|t| t.group == Some(gi));
    *tabs = kept;
    let group = TabGroup {
        key: groups[gi].key,
        name: groups[gi].name.clone(),
        collapsed: groups[gi].collapsed,
    };
    ungroup(tabs, groups, gi);
    if tabs.is_empty() {
        tabs.push(Tab::new());
    }
    *active = if active_moves {
        before.min(tabs.len() - 1)
    } else {
        before
    };
    (group, moved)
}

/// Append `moved` to a workspace's `tabs`: into its group named like `group` (added when it has
/// none), or ungrouped when `group` is `None`.
fn adopt(
    tabs: &mut Vec<Tab>,
    groups: &mut Vec<TabGroup>,
    mut moved: Vec<Tab>,
    group: Option<TabGroup>,
) {
    let gi = group.map(|group| {
        groups
            .iter()
            .position(|g| g.name == group.name)
            .unwrap_or_else(|| {
                groups.push(group);
                groups.len() - 1
            })
    });
    for tab in &mut moved {
        tab.group = gi;
    }
    tabs.append(&mut moved);
}

/// The new active-tab index after closing the tab at `active`, where `count` is the
/// tab count *before* removal (always >= 2 when a tab is actually closed). Clamps into
/// the surviving range so focus lands on a real tab.
fn index_after_close(active: usize, count: usize) -> usize {
    active.min(count.saturating_sub(2))
}

/// Convert a wheel delta (in lines, or approximated from pixels) to a line count.
/// Positive scrolls up into history, matching winit's convention.
#[allow(
    clippy::cast_possible_truncation,
    reason = "a wheel step is a small number of lines"
)]
fn wheel_lines(delta: f64) -> i32 {
    delta.round() as i32
}

/// The whole lines a mouse wheel's line `delta` scrolls (see [`wheel_lines`]). macOS accelerates
/// the wheel itself and reports a slow notch as a fraction of a line (about 0.1), which would
/// round to nothing, so there any movement scrolls at least one line its way; a faster spin still
/// scrolls its own, larger delta. Elsewhere a fraction is a high-resolution wheel's real part of a
/// notch, so it rounds as it is.
fn notch_lines(delta: f64) -> i32 {
    if cfg!(target_os = "macos") && delta != 0.0 {
        wheel_lines(delta.abs().max(1.0).copysign(delta))
    } else {
        wheel_lines(delta)
    }
}

/// The chips a wheel or trackpad `delta` steps along the workspace-chip row, along the gesture's
/// dominant axis: one per wheel line, or one per `tile` px of trackpad travel, carrying the rest
/// in `swipe` (dropped when the direction turns). Winit's positive deltas reveal what lies left
/// (or above), so they step back (negative); the result steps forward through later chips.
#[allow(
    clippy::cast_possible_truncation,
    reason = "a whole number of tiles from a small gesture"
)]
fn chip_steps(delta: MouseScrollDelta, swipe: &mut f64, tile: f64) -> i32 {
    let dominant = |x: f64, y: f64| if x.abs() > y.abs() { x } else { y };
    let back = match delta {
        MouseScrollDelta::LineDelta(x, y) => notch_lines(dominant(f64::from(x), f64::from(y))),
        MouseScrollDelta::PixelDelta(pos) => {
            let travel = dominant(pos.x, pos.y);
            if travel.signum() != swipe.signum() {
                *swipe = 0.0;
            }
            *swipe += travel;
            let whole = (*swipe / tile).trunc();
            *swipe -= whole * tile;
            whole as i32
        }
    };
    -back
}

/// Whether a wheel or trackpad `delta` at sidebar target `hit` switches workspaces: a gesture on
/// either axis over the chip row, and a sideways one anywhere else in the sidebar (`in_sidebar`).
/// The axis is the gesture's dominant one, as in [`chip_steps`].
fn wheel_switches_workspace(
    delta: MouseScrollDelta,
    hit: Option<sidebar::Hit>,
    in_sidebar: bool,
) -> bool {
    let sideways = match delta {
        MouseScrollDelta::LineDelta(x, y) => x.abs() > y.abs(),
        MouseScrollDelta::PixelDelta(pos) => pos.x.abs() > pos.y.abs(),
    };
    matches!(
        hit,
        Some(sidebar::Hit::Workspace(_) | sidebar::Hit::AddWorkspace | sidebar::Hit::Chips)
    ) || (in_sidebar && sideways)
}

/// Cast a DPI scale factor to `f32`. Sub-pixel precision loss is irrelevant here.
#[allow(
    clippy::cast_possible_truncation,
    reason = "DPI scale precision loss is irrelevant for layout"
)]
fn scale32(scale: f64) -> f32 {
    scale as f32
}

/// Cast a pixel dimension to `f32` for layout math.
#[allow(
    clippy::cast_precision_loss,
    reason = "window pixel dimensions are far within f32's exact-integer range"
)]
fn dim_f32(value: u32) -> f32 {
    value as f32
}

/// Logical px a floating overlay (palette / confirm modal) travels through as it opens or
/// closes (design §03 motion).
const OVERLAY_RISE: f32 = 10.0;

/// A floating overlay's current vertical offset (physical px) for its open / close animation:
/// the panel's `from`->`to` tween eased along its curve, in logical px, scaled. Returns `0.0`
/// when no animation is playing (the resting panel). Pure, so the eased curves are
/// unit-testable without an `App`.
fn overlay_rise_offset(anim: Option<OverlayAnim>, now: Instant, scale: f32) -> f32 {
    anim.map_or(0.0, |pa| {
        let eased = pa.curve.ease(pa.anim.progress(now));
        (pa.from + (pa.to - pa.from) * eased) * scale
    })
}

/// An overlay panel's current vertical offset in *logical* px (below its resting spot), or
/// `None` when it is not animating - used to start a new tween from where the panel currently
/// sits so open<->close interruptions are continuous.
fn overlay_offset_logical(anim: Option<OverlayAnim>) -> Option<f32> {
    anim.map(|_| overlay_rise_offset(anim, Instant::now(), 1.0))
}

/// The animated top (physical px) of a centered overlay panel: its resting top plus the
/// current rise / fall `offset`, clamped to the on-screen max so the travel never pushes the
/// panel's bottom off a short window (it just shrinks the travel there).
fn overlay_panel_top(rest_y: f32, offset: f32, max_y: f32) -> f32 {
    (rest_y + offset).min(max_y)
}

/// Whether `key_event` (with `mods`) is a palette-dismiss gesture - `Esc` or `⌘P`. A repeat
/// of one that only settled the fading palette is swallowed rather than routed to the shell.
fn is_palette_dismiss(key_event: &KeyEvent, mods: ModifiersState) -> bool {
    match key_event.logical_key.as_ref() {
        Key::Named(NamedKey::Escape) => true,
        Key::Character(c) => mods.super_key() && c.eq_ignore_ascii_case("p"),
        _ => false,
    }
}

/// Cast a pointer position to `f32`.
#[allow(
    clippy::cast_possible_truncation,
    reason = "pointer coordinates are small pixel values"
)]
fn point_f32(pointer: (f64, f64)) -> (f32, f32) {
    (pointer.0 as f32, pointer.1 as f32)
}

/// The `(cols, rows)` that fit a pane rect, given cell metrics and the inner content
/// inset (all physical px). Clamped to a small positive range; `skelly-term` applies
/// its own 2-column floor.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "cols/rows are clamped to a small positive range before the cast"
)]
fn pane_dims(rect: Rect, cell_w: f32, cell_h: f32, inset: f32, reserved_bottom: f32) -> (u16, u16) {
    let cols = ((rect.w - 2.0 * inset) / cell_w).floor().clamp(1.0, 1000.0) as u16;
    let rows = ((rect.h - 2.0 * inset - reserved_bottom) / cell_h)
        .floor()
        .clamp(1.0, 1000.0) as u16;
    (cols, rows)
}

/// Map a pointer position (physical px) to a `(column, row)` cell within `rect`'s
/// content area.
#[allow(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "pointer and cell metrics are small, non-negative pixel values"
)]
fn pointer_cell_in(
    rect: Rect,
    cell_w: f32,
    cell_h: f32,
    inset: f32,
    pointer: (f64, f64),
) -> (usize, usize) {
    let (px, py) = point_f32(pointer);
    let col = ((px - rect.x - inset) / cell_w).floor().max(0.0) as usize;
    let row = ((py - rect.y - inset) / cell_h).floor().max(0.0) as usize;
    (col, row)
}

/// Order a selection's endpoints in reading order (row-major).
fn order(sel: Selection) -> ((usize, usize), (usize, usize)) {
    let (a, h) = (sel.anchor, sel.head);
    if (a.1, a.0) <= (h.1, h.0) {
        (a, h)
    } else {
        (h, a)
    }
}

/// The cells covered by a linear selection, clamped to a `rows` x `cols` grid.
fn selection_cells(sel: Selection, rows: usize, cols: usize) -> Vec<(usize, usize)> {
    if rows == 0 || cols == 0 {
        return Vec::new();
    }
    let ((start_col, start_row), (end_col, end_row)) = order(sel);
    if start_row >= rows {
        return Vec::new();
    }
    let end_row = end_row.min(rows - 1);
    let mut cells = Vec::new();
    for row in start_row..=end_row {
        let first = if row == start_row { start_col } else { 0 };
        let last = if row == end_row { end_col } else { cols - 1 };
        for col in first..=last.min(cols - 1) {
            cells.push((col, row));
        }
    }
    cells
}

/// The text of a linear selection, row by row (trailing spaces trimmed).
fn selection_text(sel: Selection, cells: &[Vec<TermCell>]) -> String {
    if cells.is_empty() {
        return String::new();
    }
    let ((start_col, start_row), (end_col, end_row)) = order(sel);
    if start_row >= cells.len() {
        return String::new();
    }
    let end_row = end_row.min(cells.len() - 1);
    let mut lines = Vec::new();
    for (row, cols) in cells.iter().enumerate().take(end_row + 1).skip(start_row) {
        let last_col = cols.len().saturating_sub(1);
        let first = if row == start_row { start_col } else { 0 };
        let last = if row == end_row {
            end_col.min(last_col)
        } else {
            last_col
        };
        let text: String = (first..=last)
            .filter_map(|c| cols.get(c).map(|cell| cell.c))
            .collect();
        lines.push(text.trim_end().to_owned());
    }
    lines.join("\n")
}

/// Translate a key press into the bytes a terminal expects, or `None` if it has no
/// terminal representation. Cursor/edit keys carry an xterm modifier parameter so a program
/// (vim, readline) can distinguish e.g. Shift+Arrow from a bare arrow. Unmodified cursor keys
/// honor the program's application-cursor mode, which shell line editors use for history.
fn key_to_bytes(
    event: &KeyEvent,
    modifiers: ModifiersState,
    application_cursor: bool,
    keyboard_mode: KeyboardMode,
) -> Option<Vec<u8>> {
    // When a program has negotiated the Kitty keyboard protocol (Neovim and friends probe for
    // it at startup; see the PTY-reply wiring in `skelly-term`), it expects the Kitty CSI-u
    // encoding so it can tell modified keys apart - `Shift+Enter` from `Enter`, `Ctrl+I` from
    // `Tab`, `Alt+F` from an `ESC f` word-jump. Legacy xterm encoding cannot express those, so
    // the shift key on `Shift+Enter` would otherwise be silently dropped.
    if keyboard_mode.is_active() {
        if let Some(bytes) = kitty_key_to_bytes(event, modifiers, keyboard_mode) {
            return Some(bytes);
        }
    }
    if let Key::Named(key) = event.logical_key {
        if let Some(bytes) = cursor_navigation_shortcut(key, modifiers) {
            return Some(bytes);
        }
    }
    let m = xterm_modifier_code(modifiers);
    let cursor = |final_byte: u8| Some(cursor_key(final_byte, m, application_cursor));
    let csi_tilde = |num: u8| Some(csi_edit(num, m));
    match &event.logical_key {
        Key::Named(NamedKey::Enter) => Some(enter_bytes(modifiers)),
        Key::Named(NamedKey::Backspace) => Some(vec![0x7f]),
        Key::Named(NamedKey::Tab) => Some(vec![b'\t']),
        Key::Named(NamedKey::Escape) => Some(vec![0x1b]),
        Key::Named(NamedKey::ArrowUp) => cursor(b'A'),
        Key::Named(NamedKey::ArrowDown) => cursor(b'B'),
        Key::Named(NamedKey::ArrowRight) => cursor(b'C'),
        Key::Named(NamedKey::ArrowLeft) => cursor(b'D'),
        Key::Named(NamedKey::Home) => cursor(b'H'),
        Key::Named(NamedKey::End) => cursor(b'F'),
        Key::Named(NamedKey::PageUp) => csi_tilde(5),
        Key::Named(NamedKey::PageDown) => csi_tilde(6),
        Key::Named(NamedKey::Insert) => csi_tilde(2),
        Key::Named(NamedKey::Delete) => csi_tilde(3),
        // Ctrl + letter -> the corresponding control byte (Ctrl+A = 0x01, etc.).
        Key::Character(ch) if modifiers.control_key() => {
            let upper = ch.chars().next()?.to_ascii_uppercase();
            if upper.is_ascii_alphabetic() {
                u8::try_from(upper).ok().map(|byte| vec![byte - b'@'])
            } else {
                event.text.as_ref().map(|text| text.as_bytes().to_vec())
            }
        }
        _ => event.text.as_ref().map(|text| text.as_bytes().to_vec()),
    }
}

/// Encode a key press per the Kitty keyboard protocol, for when the focused pane's program has
/// enabled it. Returns `None` for anything this level of the protocol leaves as legacy - an
/// unmodified special key, or a plain/shift-only text key - which then falls back to the legacy
/// encoding below (so ordinary typing, `Enter`, and application-cursor history are untouched).
///
/// A key keeps its legacy final byte where it has one (arrows end in `A`..=`D`, `Home`/`End` in
/// `H`/`F`, edit keys in `~`, `F1`..=`F4` in `P`..=`S`) and uses `u` otherwise. The modifier
/// parameter is `1 + shift + 2*alt + 4*ctrl + 8*super`; it is emitted whenever a key carries
/// modifiers, which is exactly what makes `Shift+Enter` (`CSI 13;2u`) distinguishable from
/// `Enter`. `Esc` is always disambiguated so it is never mistaken for an escape-sequence prefix.
fn kitty_key_to_bytes(
    event: &KeyEvent,
    modifiers: ModifiersState,
    mode: KeyboardMode,
) -> Option<Vec<u8>> {
    let m = kitty_modifier_code(modifiers);
    let modified = m > 1;
    let all = mode.report_all_as_esc;
    // A special key is Kitty-encoded once it carries a modifier (or when every key is being
    // reported as an escape sequence); unmodified it falls through to the legacy path.
    let named = |num: u32, final_byte: u8| (modified || all).then(|| kitty_csi(num, m, final_byte));
    match &event.logical_key {
        Key::Named(NamedKey::Escape) => Some(kitty_csi(27, m, b'u')),
        Key::Named(NamedKey::Enter) => named(13, b'u'),
        Key::Named(NamedKey::Tab) => named(9, b'u'),
        Key::Named(NamedKey::Backspace) => named(127, b'u'),
        Key::Named(NamedKey::ArrowUp) => named(1, b'A'),
        Key::Named(NamedKey::ArrowDown) => named(1, b'B'),
        Key::Named(NamedKey::ArrowRight) => named(1, b'C'),
        Key::Named(NamedKey::ArrowLeft) => named(1, b'D'),
        Key::Named(NamedKey::Home) => named(1, b'H'),
        Key::Named(NamedKey::End) => named(1, b'F'),
        Key::Named(NamedKey::PageUp) => named(5, b'~'),
        Key::Named(NamedKey::PageDown) => named(6, b'~'),
        Key::Named(NamedKey::Insert) => named(2, b'~'),
        Key::Named(NamedKey::Delete) => named(3, b'~'),
        Key::Named(NamedKey::F1) => named(1, b'P'),
        Key::Named(NamedKey::F2) => named(1, b'Q'),
        Key::Named(NamedKey::F3) => named(1, b'R'),
        Key::Named(NamedKey::F4) => named(1, b'S'),
        Key::Named(NamedKey::F5) => named(15, b'~'),
        Key::Named(NamedKey::F6) => named(17, b'~'),
        Key::Named(NamedKey::F7) => named(18, b'~'),
        Key::Named(NamedKey::F8) => named(19, b'~'),
        Key::Named(NamedKey::F9) => named(20, b'~'),
        Key::Named(NamedKey::F10) => named(21, b'~'),
        Key::Named(NamedKey::F11) => named(23, b'~'),
        Key::Named(NamedKey::F12) => named(24, b'~'),
        // Text keys: Ctrl/Alt/Super (or report-all) force the escape-sequence form, keyed by the
        // base-layout codepoint - so `Ctrl+A` is `CSI 97;5u`, not the `0x01` control byte. Plain
        // and shift-only presses return `None` to send their produced text via the legacy path.
        Key::Character(text) => {
            let force =
                modifiers.control_key() || modifiers.alt_key() || modifiers.super_key() || all;
            if !force {
                return None;
            }
            let base = text.chars().next()?.to_ascii_lowercase();
            Some(kitty_csi(u32::from(base), m, b'u'))
        }
        _ => None,
    }
}

/// The Kitty modifier parameter: `1 + shift + 2*alt + 4*ctrl + 8*super`. Unlike the legacy
/// xterm code, `super`/`⌘` is encoded - a Kitty-aware program handles it itself.
fn kitty_modifier_code(modifiers: ModifiersState) -> u32 {
    1 + u32::from(modifiers.shift_key())
        + (u32::from(modifiers.alt_key()) << 1)
        + (u32::from(modifiers.control_key()) << 2)
        + (u32::from(modifiers.super_key()) << 3)
}

/// Build a Kitty key sequence `CSI <number> ; <m> <final>`. Arrow / `Home` / `End` / `F1`-`F4`
/// keys carry the default number `1`, which is dropped when there is no modifier (`CSI A`); edit
/// (`~`) and text (`u`) keys always keep their number since it identifies the key. The modifier
/// parameter is dropped when it is the default (`1`, no modifiers).
fn kitty_csi(number: u32, m: u32, final_byte: u8) -> Vec<u8> {
    let letter_key = final_byte != b'u' && final_byte != b'~';
    if m == 1 {
        if letter_key && number == 1 {
            format!("\x1b[{}", char::from(final_byte)).into_bytes()
        } else {
            format!("\x1b[{number}{}", char::from(final_byte)).into_bytes()
        }
    } else {
        format!("\x1b[{number};{m}{}", char::from(final_byte)).into_bytes()
    }
}

/// Platform-standard command-line editing shortcuts. Shell line editors universally bind
/// Meta-B/F to previous/next word, Ctrl-A/E to start/end of line, Meta-Backspace to delete the
/// previous word, and Ctrl-U to delete to the line start - so translating the macOS
/// Option/Command gestures here works without shell-specific integration.
fn cursor_navigation_shortcut(key: NamedKey, modifiers: ModifiersState) -> Option<Vec<u8>> {
    match (key, modifiers) {
        (NamedKey::ArrowLeft, ModifiersState::ALT) => Some(b"\x1bb".to_vec()),
        (NamedKey::ArrowRight, ModifiersState::ALT) => Some(b"\x1bf".to_vec()),
        (NamedKey::ArrowLeft, ModifiersState::SUPER) => Some(vec![0x01]),
        (NamedKey::ArrowRight, ModifiersState::SUPER) => Some(vec![0x05]),
        // Option+Backspace deletes the previous word (readline `backward-kill-word`, bound to
        // Meta-Backspace = ESC + DEL); Command+Backspace deletes to the line start (Ctrl-U).
        (NamedKey::Backspace, ModifiersState::ALT) => Some(b"\x1b\x7f".to_vec()),
        (NamedKey::Backspace, ModifiersState::SUPER) => Some(vec![0x15]),
        _ => None,
    }
}

/// The bytes `Enter` sends under the legacy (non-Kitty) encoding.
///
/// Legacy xterm has no parameterized form for `Enter`, so a bare `CR` is all an unmodified press
/// can be - but sending that for `Shift+Enter` too drops the modifier and submits the line in the
/// very TUIs whose "insert a newline" gesture this is. Most of those never negotiate the Kitty
/// protocol (so [`kitty_key_to_bytes`] never sees the key) and instead read the meta-prefixed
/// carriage return `ESC CR` - the sequence they ask users to bind `Shift+Enter` to in terminals
/// without Kitty support. It is inert in shell line editors (zsh / readline leave the buffer
/// untouched and execute nothing), so an unmodified `Enter` still submits everywhere.
fn enter_bytes(modifiers: ModifiersState) -> Vec<u8> {
    if modifiers.shift_key() || modifiers.alt_key() {
        vec![0x1b, b'\r']
    } else {
        vec![b'\r']
    }
}

/// The xterm modifier parameter: `1 + Shift + (Alt<<1) + (Ctrl<<2)`. `Super`/`⌘` is an
/// application modifier (the menu + Skelly's own chords), never encoded into a terminal sequence.
fn xterm_modifier_code(modifiers: ModifiersState) -> u8 {
    1 + u8::from(modifiers.shift_key())
        + (u8::from(modifiers.alt_key()) << 1)
        + (u8::from(modifiers.control_key()) << 2)
}

/// Encode an arrow/Home/End key. In application-cursor mode an unmodified key uses SS3
/// (`ESC O <final>`), matching xterm/terminfo; modified keys always use xterm's parameterized CSI
/// form so applications can distinguish their modifiers.
fn cursor_key(final_byte: u8, m: u8, application_cursor: bool) -> Vec<u8> {
    if m > 1 {
        format!("\x1b[1;{m}{}", char::from(final_byte)).into_bytes()
    } else if application_cursor {
        vec![0x1b, b'O', final_byte]
    } else {
        vec![0x1b, b'[', final_byte]
    }
}

/// An edit key CSI sequence (`ESC[<num>~`, e.g. `PageUp` = 5). Unmodified uses the short form; a
/// modifier `m > 1` inserts the `<num>;<m>` parameters.
fn csi_edit(num: u8, m: u8) -> Vec<u8> {
    if m == 1 {
        format!("\x1b[{num}~").into_bytes()
    } else {
        format!("\x1b[{num};{m}~").into_bytes()
    }
}

/// Initialize `tracing` with an env filter (`SKELLY_LOG`, default `info`). Logs go to
/// stderr and, when a state directory is resolvable, are also appended (non-blocking) to a
/// daily-rotating log file for bug reports. Returns the `tracing-appender` worker guard,
/// which the caller must keep alive so buffered logs - including a panic backtrace - are
/// flushed even on an abrupt exit; `None` when only stderr logging is active.
#[must_use]
fn init_tracing() -> Option<tracing_appender::non_blocking::WorkerGuard> {
    use tracing_subscriber::{fmt, prelude::*, EnvFilter};

    let filter = EnvFilter::try_from_env("SKELLY_LOG").unwrap_or_else(|_| EnvFilter::new("info"));
    let stderr_layer = fmt::layer().with_target(false).with_writer(std::io::stderr);

    // A file layer, only when we can resolve + create the state directory. The file gets no
    // ANSI colors (it is not a terminal); any failure degrades to stderr-only logging.
    let (file_layer, guard) = match log_writer() {
        Some((writer, guard)) => {
            let layer = fmt::layer()
                .with_target(false)
                .with_ansi(false)
                .with_writer(writer);
            (Some(layer), Some(guard))
        }
        None => (None, None),
    };

    tracing_subscriber::registry()
        .with(filter)
        .with(stderr_layer)
        .with(file_layer)
        .init();

    if guard.is_none() {
        tracing::warn!("no writable state directory; logging to stderr only");
    }
    guard
}

/// Open a non-blocking, daily-rotating log appender in Skelly's state directory. `None` if
/// no state directory is resolvable or it cannot be created (so logging falls back to
/// stderr only).
fn log_writer() -> Option<(
    tracing_appender::non_blocking::NonBlocking,
    tracing_appender::non_blocking::WorkerGuard,
)> {
    let dir = log_dir()?;
    std::fs::create_dir_all(&dir).ok()?;
    let appender = tracing_appender::rolling::daily(&dir, "skelly.log");
    Some(tracing_appender::non_blocking(appender))
}

/// Skelly's log directory: `$XDG_STATE_HOME/skelly`, falling back to
/// `$HOME/.local/state/skelly` (the XDG base-dir spec's place for logs / state). `None` if
/// neither var is set - mirroring how `skelly-config` resolves its directory.
fn log_dir() -> Option<std::path::PathBuf> {
    use std::path::PathBuf;
    if let Some(xdg) = std::env::var_os("XDG_STATE_HOME") {
        if !xdg.is_empty() {
            return Some(PathBuf::from(xdg).join("skelly"));
        }
    }
    let home = std::env::var_os("HOME")?;
    Some(
        PathBuf::from(home)
            .join(".local")
            .join("state")
            .join("skelly"),
    )
}

/// Install a panic hook that logs the panic (message, location, thread, and a captured
/// backtrace) at `ERROR` before chaining to the default hook, so a crash is persisted to
/// the log file for a bug report instead of vanishing (playbook §7). Recovering a single
/// panicking pane in-window without tearing down the window is a tracked follow-up.
fn install_panic_hook() {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let backtrace = std::backtrace::Backtrace::force_capture();
        let location = info
            .location()
            .map_or_else(|| "unknown".to_owned(), ToString::to_string);
        let thread = std::thread::current();
        let thread = thread.name().unwrap_or("unnamed");
        tracing::error!(
            location = %location,
            thread = %thread,
            "panic: {}\n{backtrace}",
            panic_message(info.payload()),
        );
        // Chain to the default hook so the familiar stderr message + process handling stay.
        default_hook(info);
    }));
}

/// Extract a human-readable message from a panic payload, which is a `&str` (a literal
/// `panic!`), a `String` (a formatted one), or - rarely - some other boxed value.
fn panic_message(payload: &(dyn std::any::Any + Send)) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_owned()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        adopt, auto_title, changed_since, chip_steps, clipboard_action, csi_edit, cursor_key,
        cursor_navigation_shortcut, cycle_index, dim, dirty_stats, edit_text, editor_filetype,
        editor_mode, enter_bytes, index_after_close, interval_ms, kitty_csi, kitty_modifier_code,
        notch_lines, order, overlay_panel_top, overlay_rise_offset, pane_action, pane_dims,
        panic_message, parse_chord, pointer_cell_in, poll_wait, polled_place, process_name,
        resolve_cell, selection_cells, selection_text, shell_escape_path, step_index, super_chord,
        tab_action, take_group, take_tab, ungroup, wheel_switches_workspace, xterm_modifier_code,
        ClipboardAction, Duration, Instant, PaneAction, Place, RepoTimeline, Selection, SuperChord,
        Tab, TabAction, TabGroup, TabTitle,
    };
    use skelly_pane::{Dir, Rect};
    use skelly_render::{AnsiPalette, Srgb};
    use skelly_session::{ChangedFile, FileStatus, Status};
    use skelly_term::{CellAttrs, CellColor, CursorShape, TermCell};
    use std::collections::HashMap;
    use std::path::{Path, PathBuf};
    use winit::keyboard::{Key, KeyCode, ModifiersState, NamedKey};

    /// A working status with the given `(path, added, removed)` files.
    fn status_of(files: &[(&str, u32, u32)]) -> Status {
        Status {
            branch: Some("main".to_owned()),
            files: files
                .iter()
                .map(|(path, added, removed)| ChangedFile {
                    path: (*path).into(),
                    orig_path: None,
                    status: FileStatus::Modified,
                    staged: false,
                    unstaged: true,
                    added: *added,
                    removed: *removed,
                })
                .collect(),
            ..Status::default()
        }
    }

    #[test]
    fn shortening_the_poll_interval_cuts_a_wait_already_in_flight() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        use std::sync::Arc;

        // Opening the diff dock switches the poll to its live cadence. Waiting in slices is what
        // makes that take effect now rather than after the idle interval already sleeping.
        let interval = Arc::new(AtomicU64::new(interval_ms(Duration::from_secs(30))));
        let slot = Arc::clone(&interval);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            slot.store(interval_ms(Duration::from_millis(100)), Ordering::Relaxed);
        });
        let start = Instant::now();
        poll_wait(&interval, &AtomicBool::new(false));
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "the wait followed the new cadence, not the 30s one it started on"
        );
    }

    #[test]
    fn a_wake_ends_the_poll_wait_at_once() {
        use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
        use std::sync::Arc;

        let interval = AtomicU64::new(interval_ms(Duration::from_secs(30)));
        let wake = Arc::new(AtomicBool::new(false));
        let slot = Arc::clone(&wake);
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(50));
            slot.store(true, Ordering::Relaxed);
        });
        let start = Instant::now();
        poll_wait(&interval, &wake);
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "the wake cut the wait"
        );
        assert!(
            !wake.load(Ordering::Relaxed),
            "the wake is taken by the cycle it starts"
        );
    }

    #[test]
    fn editing_an_already_dirty_file_again_is_still_a_timeline_moment() {
        // The timeline used to key off which *paths* were dirty, so the second and every later
        // edit to a file recorded nothing - leaving hours of work with one entry to rewind to.
        // Tracking each file's line counts makes every edit its own moment.
        let first = status_of(&[("src/main.rs", 4, 1)]);
        let baseline = dirty_stats(&first);

        let unchanged = changed_since(&first, &baseline);
        assert!(unchanged.is_empty(), "an idle poll records nothing");
        assert_eq!(edit_text(&unchanged), None);

        let again = status_of(&[("src/main.rs", 9, 1)]);
        let edited = changed_since(&again, &baseline);
        assert_eq!(edited, vec![("src/main.rs".to_owned(), 9, 1)]);
        let (title, detail) = edit_text(&edited).expect("a recorded moment");
        assert_eq!(title, "Edited main.rs");
        assert_eq!(detail, "+9 \u{2212}1 \u{b7} src/main.rs");
    }

    #[test]
    fn changed_since_names_newly_dirty_files_and_ignores_ones_gone_clean() {
        let baseline = dirty_stats(&status_of(&[("a.rs", 1, 0), ("b.rs", 2, 0)]));
        let edited = changed_since(&status_of(&[("a.rs", 1, 0), ("c.rs", 5, 2)]), &baseline);
        assert_eq!(
            edited,
            vec![("c.rs".to_owned(), 5, 2)],
            "only the new file - `a.rs` is untouched and `b.rs` going clean is not an edit"
        );
        let (title, _) = edit_text(&edited).expect("a recorded moment");
        assert_eq!(title, "Edited c.rs");

        // Several at once collapse to a count plus combined totals (design §10.5).
        let many = changed_since(&status_of(&[("a.rs", 3, 1), ("c.rs", 5, 2)]), &baseline);
        let (title, detail) = edit_text(&many).expect("a recorded moment");
        assert_eq!(title, "Edited 2 files");
        assert_eq!(detail, "+8 \u{2212}3");
    }

    #[test]
    fn a_wholly_untracked_directory_is_named_by_its_directory() {
        // git reports a new directory with nothing tracked in it as `sub/`, whose basename after
        // the last slash is the empty string - which titled the moment "Edited ".
        let edited = changed_since(&status_of(&[("sub/", 0, 0)]), &HashMap::new());
        let (title, detail) = edit_text(&edited).expect("a recorded moment");
        assert_eq!(title, "Edited sub");
        assert_eq!(detail, "+0 \u{2212}0 \u{b7} sub/");
    }

    #[test]
    fn dropped_path_escapes_shell_metacharacters_but_keeps_utf8() {
        assert_eq!(
            shell_escape_path(std::path::Path::new(
                "/Users/me/Desktop/Screenshot 2026.png"
            )),
            "/Users/me/Desktop/Screenshot\\ 2026.png"
        );
        // Shell-special punctuation is escaped; safe path punctuation and UTF-8 pass through.
        assert_eq!(
            shell_escape_path(std::path::Path::new("/tmp/a(b)&c'd.png")),
            "/tmp/a\\(b\\)\\&c\\'d.png"
        );
        assert_eq!(
            shell_escape_path(std::path::Path::new("/tmp/café/naïve.png")),
            "/tmp/café/naïve.png"
        );
    }

    #[test]
    fn default_cursor_navigation_shortcuts_use_shell_line_editor_bindings() {
        assert_eq!(
            cursor_navigation_shortcut(NamedKey::ArrowLeft, ModifiersState::ALT),
            Some(b"\x1bb".to_vec())
        );
        assert_eq!(
            cursor_navigation_shortcut(NamedKey::ArrowRight, ModifiersState::ALT),
            Some(b"\x1bf".to_vec())
        );
        assert_eq!(
            cursor_navigation_shortcut(NamedKey::ArrowLeft, ModifiersState::SUPER),
            Some(vec![0x01])
        );
        assert_eq!(
            cursor_navigation_shortcut(NamedKey::ArrowRight, ModifiersState::SUPER),
            Some(vec![0x05])
        );
        // Option+Backspace kills the previous word (ESC + DEL); Command+Backspace kills to the
        // line start (Ctrl-U).
        assert_eq!(
            cursor_navigation_shortcut(NamedKey::Backspace, ModifiersState::ALT),
            Some(b"\x1b\x7f".to_vec())
        );
        assert_eq!(
            cursor_navigation_shortcut(NamedKey::Backspace, ModifiersState::SUPER),
            Some(vec![0x15])
        );
        assert_eq!(
            cursor_navigation_shortcut(
                NamedKey::ArrowLeft,
                ModifiersState::ALT | ModifiersState::SHIFT
            ),
            None,
            "modified variants remain available to applications and pane bindings"
        );
    }

    #[test]
    fn modified_keys_encode_xterm_modifier_sequences() {
        // Bare arrow: the short form; Super is ignored (an app modifier).
        assert_eq!(xterm_modifier_code(ModifiersState::empty()), 1);
        assert_eq!(xterm_modifier_code(ModifiersState::SUPER), 1);
        assert_eq!(cursor_key(b'A', 1, false), b"\x1b[A");
        // Application cursor mode uses the terminfo-compatible SS3 sequence. This is what shell
        // line editors expect when cycling through command history with bare Up/Down.
        assert_eq!(cursor_key(b'A', 1, true), b"\x1bOA");
        assert_eq!(cursor_key(b'B', 1, true), b"\x1bOB");
        // Shift+Up -> ESC[1;2A even in application mode, preserving the modifier.
        assert_eq!(xterm_modifier_code(ModifiersState::SHIFT), 2);
        assert_eq!(cursor_key(b'A', 2, true), b"\x1b[1;2A");
        // Ctrl (code 5) and Ctrl+Shift (6) on a cursor key.
        assert_eq!(xterm_modifier_code(ModifiersState::CONTROL), 5);
        assert_eq!(cursor_key(b'D', 5, false), b"\x1b[1;5D");
        assert_eq!(
            xterm_modifier_code(ModifiersState::CONTROL | ModifiersState::SHIFT),
            6
        );
        // Edit keys (PageDown = 6) use the `~` form, modified inserts `;<mod>`.
        assert_eq!(csi_edit(6, 1), b"\x1b[6~");
        assert_eq!(csi_edit(6, 2), b"\x1b[6;2~");
    }

    #[test]
    fn shift_enter_stays_distinguishable_without_the_kitty_protocol() {
        // The reported bug: `Shift+Enter` was encoded as a bare `CR`, identical to `Enter`, so a
        // TUI that uses it to insert a newline (Claude Code and friends) submitted the prompt
        // instead. Most TUIs never negotiate the Kitty protocol, so the legacy path has to carry
        // the modifier itself - as the meta `ESC` prefix those programs are configured to expect.
        assert_eq!(enter_bytes(ModifiersState::empty()), b"\r");
        assert_eq!(enter_bytes(ModifiersState::SHIFT), b"\x1b\r");
        // `Alt`/`⌥` is the modifier the `ESC` prefix classically encodes, so it sends the same.
        assert_eq!(enter_bytes(ModifiersState::ALT), b"\x1b\r");
        assert_eq!(
            enter_bytes(ModifiersState::ALT | ModifiersState::SHIFT),
            b"\x1b\r"
        );
        // Ctrl+Enter has no legacy encoding, and `Super`/`⌘` is an application modifier that is
        // never encoded into a terminal sequence: both still submit.
        assert_eq!(enter_bytes(ModifiersState::CONTROL), b"\r");
        assert_eq!(enter_bytes(ModifiersState::SUPER), b"\r");
    }

    #[test]
    fn kitty_modifier_code_encodes_all_four_modifiers() {
        // `1 + shift + 2*alt + 4*ctrl + 8*super` - and, unlike xterm, Super is encoded.
        assert_eq!(kitty_modifier_code(ModifiersState::empty()), 1);
        assert_eq!(kitty_modifier_code(ModifiersState::SHIFT), 2);
        assert_eq!(kitty_modifier_code(ModifiersState::ALT), 3);
        assert_eq!(kitty_modifier_code(ModifiersState::CONTROL), 5);
        assert_eq!(kitty_modifier_code(ModifiersState::SUPER), 9);
        assert_eq!(
            kitty_modifier_code(ModifiersState::CONTROL | ModifiersState::SHIFT),
            6
        );
    }

    #[test]
    fn kitty_csi_keeps_final_bytes_and_drops_default_params() {
        // The user's bug: Shift+Enter must be distinguishable. Enter is key code 13, Shift is
        // modifier 2, so it encodes as `CSI 13 ; 2 u` - which programs map to `<S-CR>`.
        assert_eq!(kitty_csi(13, 2, b'u'), b"\x1b[13;2u");
        // Ctrl+A (code 97, modifier 5) is a CSI-u sequence, not the 0x01 control byte.
        assert_eq!(kitty_csi(97, 5, b'u'), b"\x1b[97;5u");
        // Esc is always disambiguated, even unmodified: `CSI 27 u`.
        assert_eq!(kitty_csi(27, 1, b'u'), b"\x1b[27u");
        // Arrow / Home / F1-F4 keys carry the default number 1, dropped when unmodified.
        assert_eq!(kitty_csi(1, 1, b'A'), b"\x1b[A");
        assert_eq!(kitty_csi(1, 2, b'A'), b"\x1b[1;2A");
        assert_eq!(kitty_csi(1, 5, b'P'), b"\x1b[1;5P");
        // Edit keys keep their number even unmodified, since it identifies the key.
        assert_eq!(kitty_csi(5, 1, b'~'), b"\x1b[5~");
        assert_eq!(kitty_csi(3, 3, b'~'), b"\x1b[3;3~");
    }

    fn plain(c: char) -> TermCell {
        TermCell {
            c,
            fg: CellColor::Default,
            bg: CellColor::Default,
            attrs: CellAttrs::empty(),
        }
    }

    fn grid(lines: &[&str]) -> Vec<Vec<TermCell>> {
        lines
            .iter()
            .map(|line| line.chars().map(plain).collect())
            .collect()
    }

    #[test]
    fn overlay_rise_offset_tweens_from_to_along_the_curve() {
        // The shared overlay tween that both the command palette and the confirm modal use to
        // rise in / fall out (design §03 motion).
        use crate::{motion, OverlayAnim};
        use std::time::{Duration, Instant};
        let t0 = Instant::now();
        let tween = |from: f32, to: f32, curve, dt| {
            overlay_rise_offset(
                Some(OverlayAnim {
                    anim: motion::Anim::start(t0, motion::BASE),
                    from,
                    to,
                    curve,
                    closing: false,
                }),
                t0 + dt,
                2.0,
            )
        };
        let full = super::OVERLAY_RISE * 2.0; // the rise at scale 2 (20px).
                                              // No animation playing: the panel rests, no offset.
        assert!(overlay_rise_offset(None, Instant::now(), 2.0).abs() < 1e-3);
        // Open: decelerate from a full rise down to rest.
        let open = |dt| tween(super::OVERLAY_RISE, 0.0, motion::DECELERATE, dt);
        assert!(
            (open(Duration::ZERO) - full).abs() < 1e-3,
            "open starts lifted"
        );
        assert!(
            open(motion::BASE / 2) < open(Duration::ZERO),
            "open eases down"
        );
        assert!(open(motion::BASE).abs() < 1e-3, "open reaches rest");
        // Close (dismiss / cancel): accelerate from rest down to the full fall offset.
        let close = |dt| tween(0.0, super::OVERLAY_RISE, motion::ACCELERATE, dt);
        assert!(close(Duration::ZERO).abs() < 1e-3, "close starts at rest");
        assert!(
            (close(motion::BASE) - full).abs() < 1e-3,
            "close falls away"
        );
        // An interrupt tween starts from the panel's current offset (no jump): from 5 logical
        // px (10px at scale 2) it begins exactly there.
        assert!((tween(5.0, 0.0, motion::DECELERATE, Duration::ZERO) - 10.0).abs() < 1e-3);
    }

    #[test]
    fn overlay_panel_top_shifts_down_and_clamps_to_a_short_window() {
        // At rest (no offset) the panel sits at its resting top.
        assert!((overlay_panel_top(100.0, 0.0, 500.0) - 100.0).abs() < 1e-3);
        // A rise / fall offset shifts the panel down by exactly that many px.
        assert!((overlay_panel_top(100.0, 20.0, 500.0) - 120.0).abs() < 1e-3);
        // On a short window the offset is clamped so the panel's bottom never runs off-screen.
        assert!((overlay_panel_top(100.0, 20.0, 110.0) - 110.0).abs() < 1e-3);
    }

    #[test]
    fn process_name_reads_a_running_pids_command() {
        // Our own pid resolves to a non-empty command name (the test binary) with no path
        // separators - proving the `ps` invocation + basename trimming work.
        let name = process_name(std::process::id()).expect("own process has a name");
        assert!(!name.is_empty());
        assert!(!name.contains('/'), "name is the basename, not a full path");
    }

    #[test]
    fn editor_filetype_reads_the_open_file_from_an_editor_title() {
        // An editor's window title names the open file; its extension gives the filetype.
        assert_eq!(
            editor_filetype(Some("nvim"), Some("main.rs (~/proj/src) - NVIM")),
            Some("rust")
        );
        assert_eq!(
            editor_filetype(Some("vim"), Some("~/app/server.py + (app) - VIM")),
            Some("python")
        );
        // Not an editor -> no filetype even if the title looks like a file.
        assert_eq!(editor_filetype(Some("zsh"), Some("build.rs")), None);
        // Editor but no recognizable file in the title -> nothing (never a bogus filetype).
        assert_eq!(
            editor_filetype(Some("nvim"), Some("v1.2.3 - release notes")),
            None
        );
        assert_eq!(editor_filetype(Some("nvim"), None), None);
    }

    #[test]
    fn editor_mode_maps_cursor_shape_only_for_modal_editors() {
        // A modal editor's cursor shape becomes its mode (a real DECSCUSR signal, not a guess).
        assert_eq!(
            editor_mode(Some("nvim"), CursorShape::Block),
            Some("NORMAL")
        );
        assert_eq!(editor_mode(Some("nvim"), CursorShape::Bar), Some("INSERT"));
        assert_eq!(
            editor_mode(Some("vim"), CursorShape::Underline),
            Some("REPLACE")
        );
        // A non-editor foreground process (or none) shows no mode - a shell prompt's block
        // cursor must not read as "NORMAL".
        assert_eq!(editor_mode(Some("zsh"), CursorShape::Block), None);
        assert_eq!(editor_mode(Some("cargo"), CursorShape::Bar), None);
        assert_eq!(editor_mode(None, CursorShape::Bar), None);
    }

    #[test]
    fn panic_message_reads_str_and_string_payloads() {
        // `panic!("literal")` yields a `&str` payload; `panic!("{x}")` yields a `String`.
        let literal: &str = "boom";
        assert_eq!(panic_message(&literal), "boom");
        let formatted: String = "formatted boom".to_owned();
        assert_eq!(panic_message(&formatted), "formatted boom");
        // Anything else is summarized, not lost.
        assert_eq!(panic_message(&42_i32), "non-string panic payload");
    }

    #[test]
    fn panic_hook_logs_the_panic_through_tracing() {
        use std::io::Write;
        use std::sync::{Arc, Mutex};

        // A `MakeWriter` that appends into a shared buffer, so we can read back what the
        // hook emitted through `tracing` (mirroring what reaches the log file at runtime).
        #[derive(Clone)]
        struct BufWriter(Arc<Mutex<Vec<u8>>>);
        impl Write for BufWriter {
            fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
                self.0.lock().unwrap().extend_from_slice(buf);
                Ok(buf.len())
            }
            fn flush(&mut self) -> std::io::Result<()> {
                Ok(())
            }
        }
        impl tracing_subscriber::fmt::MakeWriter<'_> for BufWriter {
            type Writer = BufWriter;
            fn make_writer(&self) -> Self::Writer {
                self.clone()
            }
        }

        let buf = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::fmt()
            .with_writer(BufWriter(buf.clone()))
            .with_ansi(false)
            .finish();

        super::install_panic_hook();
        // The global hook fires during the unwind, on this thread, where the scoped
        // subscriber is active - so its `tracing::error!` lands in our buffer.
        let outcome = tracing::subscriber::with_default(subscriber, || {
            std::panic::catch_unwind(|| panic!("boom from the hook test"))
        });
        assert!(outcome.is_err(), "the closure panicked and was caught");

        let logged = String::from_utf8(buf.lock().unwrap().clone()).unwrap();
        assert!(
            logged.contains("ERROR"),
            "logged at error level: {logged:?}"
        );
        assert!(
            logged.contains("boom from the hook test"),
            "panic message reached the log: {logged:?}"
        );
    }

    #[test]
    fn single_row_selection_text() {
        let g = grid(&["hello world"]);
        let sel = Selection {
            anchor: (0, 0),
            head: (4, 0),
        };
        assert_eq!(selection_text(sel, &g), "hello");
    }

    #[test]
    fn multi_row_selection_reads_in_order() {
        let g = grid(&["abcde", "fghij", "klmno"]);
        let sel = Selection {
            anchor: (2, 0),
            head: (2, 2),
        };
        assert_eq!(selection_text(sel, &g), "cde\nfghij\nklm");
    }

    #[test]
    fn reversed_endpoints_are_ordered() {
        let g = grid(&["abcde"]);
        let sel = Selection {
            anchor: (4, 0),
            head: (1, 0),
        };
        let (start, end) = order(sel);
        assert_eq!((start, end), ((1, 0), (4, 0)));
        assert_eq!(selection_text(sel, &g), "bcde");
    }

    #[test]
    fn selection_cells_clamp_to_the_grid() {
        let cells = selection_cells(
            Selection {
                anchor: (0, 0),
                head: (100, 100),
            },
            3,
            5,
        );
        assert_eq!(cells.len(), 15); // 3 rows x 5 cols
        assert!(cells.contains(&(4, 2)));
        assert!(!cells.iter().any(|&(c, r)| c >= 5 || r >= 3));
    }

    #[test]
    fn reverse_video_swaps_fg_and_bg() {
        let palette = AnsiPalette::resolve("ossein-dark");
        let mut cell = plain('x');
        cell.fg = CellColor::Indexed(1); // red
        cell.attrs.insert(CellAttrs::INVERSE);
        let resolved = resolve_cell(&cell, &palette, false);
        // The red foreground becomes the fill; the (defaulted) background becomes the
        // glyph color, drawn as the palette's default background.
        assert_eq!(resolved.bg, Some(palette.indexed(1)));
        assert_eq!(resolved.fg, palette.default_bg());
    }

    #[test]
    fn reverse_video_with_an_explicit_background() {
        let palette = AnsiPalette::resolve("ossein-dark");
        let mut cell = plain('x');
        cell.fg = CellColor::Indexed(2); // green
        cell.bg = CellColor::Indexed(4); // blue
        cell.attrs.insert(CellAttrs::INVERSE);
        let resolved = resolve_cell(&cell, &palette, false);
        assert_eq!(resolved.fg, palette.indexed(4));
        assert_eq!(resolved.bg, Some(palette.indexed(2)));
    }

    #[test]
    fn dim_darkens_the_foreground() {
        let bright = Srgb {
            r: 200,
            g: 100,
            b: 50,
        };
        let faint = dim(bright);
        assert_eq!(
            faint,
            Srgb {
                r: 120,
                g: 60,
                b: 30
            }
        );
        assert_eq!(dim(Srgb { r: 0, g: 0, b: 0 }), Srgb { r: 0, g: 0, b: 0 });
    }

    #[test]
    fn attributes_pass_through_to_the_render_cell() {
        let palette = AnsiPalette::resolve("ossein-dark");
        let mut cell = plain('b');
        cell.attrs
            .insert(CellAttrs::BOLD | CellAttrs::ITALIC | CellAttrs::UNDERLINE);
        let resolved = resolve_cell(&cell, &palette, false);
        assert!(resolved.bold && resolved.italic && resolved.underline);
    }

    // ----- pane wiring geometry + keybindings ---------------------------------

    #[test]
    fn pane_dims_fit_cells_inside_the_inset() {
        // 800 wide, 12px inset each side, 10px cells -> floor(776 / 10) = 77 cols.
        let rect = Rect::new(0.0, 0.0, 800.0, 600.0);
        let (cols, rows) = pane_dims(rect, 10.0, 20.0, 12.0, 0.0);
        assert_eq!(cols, 77);
        assert_eq!(rows, 28); // floor((600 - 24) / 20)
    }

    #[test]
    fn pane_dims_reserve_room_for_the_status_line() {
        // Same rect, but reserving 40px at the bottom drops two rows: floor((600-24-40)/20) = 26.
        let rect = Rect::new(0.0, 0.0, 800.0, 600.0);
        let (cols, rows) = pane_dims(rect, 10.0, 20.0, 12.0, 40.0);
        assert_eq!(cols, 77); // columns are unaffected
        assert_eq!(rows, 26);
    }

    #[test]
    fn pointer_maps_to_a_cell_relative_to_the_pane_origin() {
        // Pane at (100, 200), 6px inset, 10x20 cells. A pointer 3.5 cells in.
        let rect = Rect::new(100.0, 200.0, 400.0, 300.0);
        let cell = pointer_cell_in(
            rect,
            10.0,
            20.0,
            6.0,
            (100.0 + 6.0 + 35.0, 200.0 + 6.0 + 50.0),
        );
        assert_eq!(cell, (3, 2));
    }

    #[test]
    fn pointer_above_the_content_clamps_to_the_first_cell() {
        let rect = Rect::new(100.0, 200.0, 400.0, 300.0);
        // Pointer in the inset gutter maps to cell (0, 0), never negative.
        let cell = pointer_cell_in(rect, 10.0, 20.0, 6.0, (100.0, 200.0));
        assert_eq!(cell, (0, 0));
    }

    #[test]
    fn cmd_k_opens_a_pane_and_cmd_p_opens_the_palette() {
        assert_eq!(super_chord("k", false), Some(SuperChord::OpenPane));
        assert_eq!(super_chord("K", false), Some(SuperChord::OpenPane));
        assert_eq!(super_chord("p", false), Some(SuperChord::Palette));
        assert_eq!(super_chord("P", true), Some(SuperChord::Pin));
        assert_eq!(super_chord("K", true), None);
        assert_eq!(super_chord("B", true), Some(SuperChord::CycleSidebar));
        assert_eq!(super_chord("b", false), Some(SuperChord::ToggleSidebar));
        assert_eq!(super_chord("x", false), None);
    }

    #[test]
    fn alt_chords_decode_to_pane_actions() {
        let alt = ModifiersState::ALT;
        assert_eq!(pane_action(KeyCode::KeyZ, alt), Some(PaneAction::Zoom));
        assert_eq!(pane_action(KeyCode::KeyW, alt), Some(PaneAction::Close));
        assert_eq!(
            pane_action(KeyCode::KeyL, alt),
            Some(PaneAction::Focus(Dir::Right))
        );
        assert_eq!(
            pane_action(KeyCode::Digit3, alt),
            Some(PaneAction::FocusIndex(2))
        );
        assert_eq!(
            pane_action(KeyCode::Digit9, alt),
            Some(PaneAction::FocusIndex(8))
        );
    }

    #[test]
    fn retired_split_resize_and_swap_chords_reach_the_shell() {
        let alt = ModifiersState::ALT;
        let alt_shift = alt | ModifiersState::SHIFT;
        let ctrl_alt = alt | ModifiersState::CONTROL;
        for (code, mods) in [
            (KeyCode::Backslash, alt),
            (KeyCode::Minus, alt),
            (KeyCode::Equal, alt),
            (KeyCode::Space, alt),
            (KeyCode::KeyL, alt_shift),
            (KeyCode::ArrowRight, ctrl_alt),
            (KeyCode::ArrowUp, alt_shift),
        ] {
            assert_eq!(pane_action(code, mods), None, "{code:?} {mods:?}");
        }
    }

    #[test]
    fn chord_specs_parse_modifiers_and_a_letter() {
        assert_eq!(
            parse_chord("ctrl+a"),
            Some((ModifiersState::CONTROL, KeyCode::KeyA))
        );
        assert_eq!(
            parse_chord("Ctrl + Shift + D"),
            Some((
                ModifiersState::CONTROL | ModifiersState::SHIFT,
                KeyCode::KeyD
            ))
        );
        assert_eq!(parse_chord("ctrl+"), None, "no key named");
    }

    #[test]
    fn option_cursor_shortcuts_do_not_conflict_with_pane_nav() {
        // Plain horizontal Option-arrows belong to terminal word navigation; vertical arrows
        // remain convenient focus aliases.
        let alt = ModifiersState::ALT;
        assert_eq!(pane_action(KeyCode::ArrowLeft, alt), None);
        assert_eq!(pane_action(KeyCode::ArrowRight, alt), None);
        assert_eq!(
            pane_action(KeyCode::ArrowDown, alt),
            Some(PaneAction::Focus(Dir::Down))
        );
        // Arrows without Alt are the shell's own (escape sequences), not a pane action.
        assert_eq!(
            pane_action(KeyCode::ArrowLeft, ModifiersState::empty()),
            None
        );
    }

    #[test]
    fn keys_without_alt_are_not_pane_actions() {
        // Without Alt the key belongs to the shell - Ctrl+A/Ctrl+D reach readline and LazyVim.
        assert_eq!(pane_action(KeyCode::KeyL, ModifiersState::empty()), None);
        assert_eq!(pane_action(KeyCode::KeyA, ModifiersState::ALT), None);
        for key in [KeyCode::KeyA, KeyCode::KeyD] {
            assert_eq!(pane_action(key, ModifiersState::CONTROL), None);
        }
    }

    // ----- clipboard ----------------------------------------------------------

    #[test]
    fn linux_ctrl_shift_chords_are_copy_and_paste() {
        // The Linux binding (design §11 "mac · linux"). Shift is held, so the character the
        // platform reports is uppercase.
        let ctrl_shift = ModifiersState::CONTROL | ModifiersState::SHIFT;
        assert_eq!(
            clipboard_action(&Key::Character("C".into()), ctrl_shift),
            Some(ClipboardAction::Copy)
        );
        assert_eq!(
            clipboard_action(&Key::Character("V".into()), ctrl_shift),
            Some(ClipboardAction::Paste)
        );
    }

    #[test]
    fn macos_command_chords_are_copy_and_paste() {
        let sup = ModifiersState::SUPER;
        assert_eq!(
            clipboard_action(&Key::Character("c".into()), sup),
            Some(ClipboardAction::Copy)
        );
        assert_eq!(
            clipboard_action(&Key::Character("v".into()), sup),
            Some(ClipboardAction::Paste)
        );
    }

    #[test]
    fn bare_ctrl_c_and_v_stay_with_the_shell() {
        // The whole reason the Linux binding carries Shift: `Ctrl+C` is SIGINT and `Ctrl+V` is
        // literal-next. Neither may ever be swallowed as a clipboard chord.
        let ctrl = ModifiersState::CONTROL;
        assert_eq!(clipboard_action(&Key::Character("c".into()), ctrl), None);
        assert_eq!(clipboard_action(&Key::Character("v".into()), ctrl), None);
        // Nor may a plain (or shift-only) keystroke - that is just typing.
        assert_eq!(
            clipboard_action(&Key::Character("c".into()), ModifiersState::empty()),
            None
        );
        assert_eq!(
            clipboard_action(&Key::Character("C".into()), ModifiersState::SHIFT),
            None
        );
    }

    #[test]
    fn clipboard_chords_reject_other_keys_and_modifiers() {
        let ctrl_shift = ModifiersState::CONTROL | ModifiersState::SHIFT;
        // `Ctrl+Shift+G` is the git dock, not a clipboard chord.
        assert_eq!(
            clipboard_action(&Key::Character("g".into()), ctrl_shift),
            None
        );
        // Alt is part of neither spelling, so `⌥⌘C` / `⌃⌥⇧C` fall through.
        assert_eq!(
            clipboard_action(
                &Key::Character("c".into()),
                ModifiersState::SUPER | ModifiersState::ALT
            ),
            None
        );
        assert_eq!(
            clipboard_action(
                &Key::Character("c".into()),
                ctrl_shift | ModifiersState::ALT
            ),
            None
        );
        // A named key is never a clipboard chord.
        assert_eq!(
            clipboard_action(&Key::Named(NamedKey::Enter), ctrl_shift),
            None
        );
    }

    // ----- tab management -----------------------------------------------------

    #[test]
    fn super_chords_decode_to_tab_actions() {
        let sup = ModifiersState::SUPER;
        assert_eq!(tab_action(KeyCode::KeyT, sup), Some(TabAction::New));
        assert_eq!(tab_action(KeyCode::KeyW, sup), Some(TabAction::Close));
        assert_eq!(tab_action(KeyCode::Digit1, sup), Some(TabAction::Goto(0)));
        assert_eq!(tab_action(KeyCode::Digit9, sup), Some(TabAction::Goto(8)));
    }

    #[test]
    fn alt_shift_brackets_cycle_tabs() {
        let alt_shift = ModifiersState::ALT | ModifiersState::SHIFT;
        assert_eq!(
            tab_action(KeyCode::BracketRight, alt_shift),
            Some(TabAction::Next)
        );
        assert_eq!(
            tab_action(KeyCode::BracketLeft, alt_shift),
            Some(TabAction::Prev)
        );
        // Brackets without Shift are not tab actions (they reach the shell).
        assert_eq!(tab_action(KeyCode::BracketRight, ModifiersState::ALT), None);
    }

    #[test]
    fn tab_chords_need_the_right_modifiers() {
        // ⌘T needs Super alone; Super+Alt is a different (unbound) chord.
        assert_eq!(tab_action(KeyCode::KeyT, ModifiersState::empty()), None);
        assert_eq!(
            tab_action(KeyCode::KeyT, ModifiersState::SUPER | ModifiersState::ALT),
            None
        );
        // Digit0 has no tab; Super+Digit0 is unbound.
        assert_eq!(tab_action(KeyCode::Digit0, ModifiersState::SUPER), None);
    }

    #[test]
    fn cycle_index_wraps_both_ways() {
        // Three tabs, forward from the last wraps to the first; back from the first
        // wraps to the last.
        assert_eq!(cycle_index(2, 3, true), 0);
        assert_eq!(cycle_index(0, 3, false), 2);
        assert_eq!(cycle_index(0, 3, true), 1);
        assert_eq!(cycle_index(1, 3, false), 0);
        // A lone tab stays put in either direction.
        assert_eq!(cycle_index(0, 1, true), 0);
        assert_eq!(cycle_index(0, 1, false), 0);
    }

    #[test]
    fn step_index_stops_at_both_ends() {
        // Two workspaces: a wheel notch either way moves between them.
        assert_eq!(step_index(0, 2, 1), 1);
        assert_eq!(step_index(1, 2, -1), 0);
        // Past either end it stops rather than wrapping.
        assert_eq!(step_index(1, 2, 1), 1);
        assert_eq!(step_index(0, 2, -1), 0);
        assert_eq!(step_index(1, 5, 9), 4);
        assert_eq!(step_index(3, 5, -9), 0);
        assert_eq!(step_index(0, 1, 1), 0);
    }

    #[test]
    fn index_after_close_lands_on_a_surviving_tab() {
        // Closing the last of three tabs focuses the new last (index 1).
        assert_eq!(index_after_close(2, 3), 1);
        // Closing a middle or first tab keeps the same index (the next tab slides in).
        assert_eq!(index_after_close(1, 3), 1);
        assert_eq!(index_after_close(0, 3), 0);
        // Closing one of two tabs always lands on the sole survivor (index 0).
        assert_eq!(index_after_close(1, 2), 0);
        assert_eq!(index_after_close(0, 2), 0);
    }

    #[test]
    fn removing_a_group_keeps_its_tabs_and_reindexes_the_later_groups() {
        let group = |name: &str| TabGroup::new(name.to_owned(), false);
        let mut groups = vec![group("a"), group("b"), group("c")];
        let mut tabs: Vec<Tab> = [Some(0), Some(1), None, Some(2), Some(1)]
            .into_iter()
            .map(|g| {
                let mut tab = Tab::new();
                tab.group = g;
                tab
            })
            .collect();
        ungroup(&mut tabs, &mut groups, 1);
        let names: Vec<&str> = groups.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, ["a", "c"]);
        let members: Vec<Option<usize>> = tabs.iter().map(|t| t.group).collect();
        assert_eq!(members, [Some(0), None, None, Some(1), None]);
        // An index past the end is a no-op.
        ungroup(&mut tabs, &mut groups, 5);
        assert_eq!(groups.len(), 2);
    }

    #[test]
    fn each_title_source_names_the_tab_and_falls_back_when_it_is_absent() {
        let dir = || Some("skelly".to_owned());
        let title = |source, branch, dir: Option<String>, job| auto_title(source, branch, dir, job);
        assert_eq!(
            title(TabTitle::Branch, Some("main"), dir(), Some("nvim")).as_deref(),
            Some("main")
        );
        assert_eq!(
            title(TabTitle::Cwd, Some("main"), dir(), Some("nvim")).as_deref(),
            Some("skelly")
        );
        assert_eq!(
            title(TabTitle::Command, Some("main"), dir(), Some("nvim")).as_deref(),
            Some("nvim")
        );
        assert_eq!(
            title(TabTitle::Custom, Some("main"), dir(), Some("nvim")),
            None
        );
        assert_eq!(
            title(TabTitle::Branch, None, dir(), Some("nvim")).as_deref(),
            Some("skelly"),
            "outside a repository, or on a detached HEAD, there is no branch to show"
        );
        assert_eq!(
            title(TabTitle::Branch, None, None, Some("nvim")).as_deref(),
            Some("nvim")
        );
        assert_eq!(title(TabTitle::Branch, None, None, None), None);
    }

    #[test]
    fn a_cwd_reads_the_branch_of_the_repository_the_git_poll_found_it_in() {
        let repo = PathBuf::from("/src/skelly");
        let roots = HashMap::from([
            (repo.clone(), Some(repo.clone())),
            (repo.join("crates"), Some(repo.clone())),
            (PathBuf::from("/tmp"), None),
            (
                PathBuf::from("/src/unread"),
                Some(PathBuf::from("/src/unread")),
            ),
        ]);
        let timelines = HashMap::from([(
            repo.clone(),
            RepoTimeline {
                branch: Some("main".to_owned()),
                ..RepoTimeline::default()
            },
        )]);
        let place = |dir: &str| polled_place(Path::new(dir), &roots, &timelines);
        let place_of = |dir: &str, branch: Option<&str>| {
            Some(Place {
                dir: dir.to_owned(),
                branch: branch.map(str::to_owned),
            })
        };
        assert_eq!(
            place("/src/skelly/crates"),
            place_of("crates", Some("main"))
        );
        assert_eq!(place("/tmp"), place_of("tmp", None), "outside a repository");
        assert_eq!(
            place("/src/elsewhere"),
            None,
            "a cwd the poll has not read yet leaves the tab's title as it was"
        );
        assert_eq!(
            place("/src/unread"),
            None,
            "a repository whose status was not read yet leaves the tab's title as it was"
        );
    }

    /// Tabs in the given groups, each titled by its position so a test can follow it.
    fn titled_tabs(groups: &[Option<usize>]) -> Vec<Tab> {
        groups
            .iter()
            .enumerate()
            .map(|(i, &g)| {
                let mut tab = Tab::new();
                tab.group = g;
                tab.custom_title = Some(format!("t{i}"));
                tab
            })
            .collect()
    }

    fn titles(tabs: &[Tab]) -> Vec<String> {
        tabs.iter()
            .map(|t| t.custom_title.clone().unwrap_or_default())
            .collect()
    }

    fn named(name: &str) -> TabGroup {
        TabGroup::new(name.to_owned(), false)
    }

    #[test]
    fn taking_a_tab_focuses_its_neighbour_and_never_empties_the_workspace() {
        let mut tabs = titled_tabs(&[None, None, None]);
        let mut active = 2;
        let tab = take_tab(&mut tabs, &mut active);
        assert_eq!(tab.custom_title.as_deref(), Some("t2"));
        assert_eq!((titles(&tabs), active), (vec!["t0".into(), "t1".into()], 1));

        let mut only = titled_tabs(&[None]);
        let mut active = 0;
        let tab = take_tab(&mut only, &mut active);
        assert_eq!(tab.custom_title.as_deref(), Some("t0"));
        assert_eq!(only.len(), 1, "a fresh tab stays behind");
        assert!(only[0].custom_title.is_none() && only[0].is_empty_state());
    }

    #[test]
    fn taking_a_group_takes_its_tabs_and_keeps_focus_on_the_tab_left() {
        let mut groups = vec![named("a"), named("b"), named("c")];
        let mut tabs = titled_tabs(&[Some(1), None, Some(2), Some(1), Some(0)]);
        // Focus on t2 (group c), which stays: it ends up at index 1.
        let mut active = 2;
        let (group, moved) = take_group(&mut tabs, &mut active, &mut groups, 1);
        assert_eq!(group.name, "b");
        assert_eq!(titles(&moved), ["t0", "t3"]);
        assert_eq!(titles(&tabs), ["t1", "t2", "t4"]);
        assert_eq!(active, 1);
        // The groups after it shift down, and the tabs follow them.
        let names: Vec<&str> = groups.iter().map(|g| g.name.as_str()).collect();
        assert_eq!(names, ["a", "c"]);
        let members: Vec<Option<usize>> = tabs.iter().map(|t| t.group).collect();
        assert_eq!(members, [None, Some(1), Some(0)]);

        // Focus inside the moved group lands on the nearest tab left.
        let mut groups = vec![named("a")];
        let mut tabs = titled_tabs(&[None, Some(0), Some(0)]);
        let mut active = 2;
        take_group(&mut tabs, &mut active, &mut groups, 0);
        assert_eq!((titles(&tabs), active), (vec!["t0".into()], 0));

        // A workspace that was only this group keeps a fresh tab.
        let mut groups = vec![named("a")];
        let mut tabs = titled_tabs(&[Some(0), Some(0)]);
        let mut active = 1;
        let (_, moved) = take_group(&mut tabs, &mut active, &mut groups, 0);
        assert_eq!(moved.len(), 2);
        assert!(groups.is_empty());
        assert_eq!((tabs.len(), active), (1, 0));
        assert!(tabs[0].group.is_none());
    }

    #[test]
    fn adopted_tabs_join_a_group_of_the_same_name_or_a_new_one() {
        let mut groups = vec![named("a"), named("b")];
        let mut tabs = titled_tabs(&[Some(0), Some(1)]);
        adopt(
            &mut tabs,
            &mut groups,
            titled_tabs(&[Some(7)]),
            Some(named("b")),
        );
        assert_eq!(groups.len(), 2, "joined the existing group");
        assert_eq!(tabs[2].group, Some(1));

        let mut collapsed = named("c");
        collapsed.collapsed = true;
        adopt(
            &mut tabs,
            &mut groups,
            titled_tabs(&[Some(0), Some(0)]),
            Some(collapsed),
        );
        assert_eq!(groups.len(), 3);
        assert!(groups[2].collapsed);
        assert_eq!(tabs[3].group, Some(2));
        assert_eq!(tabs[4].group, Some(2));

        adopt(&mut tabs, &mut groups, titled_tabs(&[Some(1)]), None);
        assert_eq!(tabs.len(), 6);
        assert_eq!(tabs[5].group, None);
    }

    #[test]
    fn chip_steps_follow_the_dominant_axis_and_carry_partial_swipes() {
        use winit::dpi::PhysicalPosition;
        use winit::event::MouseScrollDelta::{LineDelta, PixelDelta};
        let mut swipe = 0.0;
        // A wheel notch down (or a sideways one revealing the right) steps forward one tile.
        assert_eq!(chip_steps(LineDelta(0.0, -1.0), &mut swipe, 66.0), 1);
        assert_eq!(chip_steps(LineDelta(-2.0, 0.4), &mut swipe, 66.0), 2);
        assert_eq!(chip_steps(LineDelta(0.0, 1.0), &mut swipe, 66.0), -1);
        // Trackpad travel steps once per tile width, carrying the rest.
        let px = |x, y| PixelDelta(PhysicalPosition::new(x, y));
        assert_eq!(chip_steps(px(-40.0, 3.0), &mut swipe, 66.0), 0);
        assert_eq!(chip_steps(px(-40.0, 0.0), &mut swipe, 66.0), 1);
        assert!((swipe + 14.0).abs() < 1e-9);
        // Turning back drops the carried travel instead of cancelling against it.
        assert_eq!(chip_steps(px(70.0, 0.0), &mut swipe, 66.0), -1);
        assert!((swipe - 4.0).abs() < 1e-9);
    }

    #[test]
    fn a_sideways_wheel_anywhere_in_the_sidebar_switches_workspaces() {
        use super::sidebar::Hit;
        use winit::dpi::PhysicalPosition;
        use winit::event::MouseScrollDelta::{LineDelta, PixelDelta};
        let up = LineDelta(0.0, 1.0);
        let left = LineDelta(1.0, 0.2);
        let swipe = PixelDelta(PhysicalPosition::new(-30.0, 4.0));
        let scroll = PixelDelta(PhysicalPosition::new(3.0, -30.0));
        // Over the chip row a gesture on either axis switches.
        for hit in [Hit::Workspace(1), Hit::AddWorkspace, Hit::Chips] {
            assert!(wheel_switches_workspace(up, Some(hit), true));
            assert!(wheel_switches_workspace(left, Some(hit), true));
        }
        // Elsewhere in the sidebar, a tab or the gap between rows, only a sideways one does.
        for hit in [Some(Hit::Tab(0)), Some(Hit::CommandInput), None] {
            assert!(wheel_switches_workspace(left, hit, true));
            assert!(wheel_switches_workspace(swipe, hit, true));
            assert!(!wheel_switches_workspace(up, hit, true));
            assert!(!wheel_switches_workspace(scroll, hit, true));
        }
        // Outside the sidebar nothing switches.
        assert!(!wheel_switches_workspace(left, None, false));
        assert!(!wheel_switches_workspace(swipe, None, false));
    }

    #[test]
    fn a_slow_wheel_notch_moves_one_line_on_macos() {
        use winit::event::MouseScrollDelta::LineDelta;
        // macOS reports a slow notch of a mouse wheel as about a tenth of a line.
        let notch = i32::from(cfg!(target_os = "macos"));
        assert_eq!(notch_lines(0.1), notch);
        assert_eq!(notch_lines(-0.1), -notch);
        assert_eq!(chip_steps(LineDelta(0.0, -0.1), &mut 0.0, 66.0), notch);
        // No movement is no line, and a faster spin keeps its own size.
        assert_eq!(notch_lines(0.0), 0);
        assert_eq!(notch_lines(2.6), 3);
        assert_eq!(notch_lines(-1.4), -1);
    }
}
