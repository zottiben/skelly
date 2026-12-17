# design/ - source of truth for skelly

This directory is the **binding design spec**. Build the app against it. When a
decision isn't covered by the guide, decide it, then record the decision here so
the next contributor (human or agent) inherits it.

## The guide

- **`Skelly Design Guide.dc.html`** - the full v0.1 spec: foundations, brand,
  color/token system, ANSI palette, type, scale/motion, icons, layout/window
  anatomy, the component library with states, every core screen mockup,
  keybindings, behavior/edge states, and the `config.toml` schema. Open it in a
  browser to view. `support.js`, `.thumbnail`, `screenshots/`, and `uploads/` are
  assets for that export.

**Generated file - do not hand-edit.** The `.dc.html` is a Claude Design export.
To change the design, edit it in the design tool and re-export; don't patch the
HTML by hand. (See AGENTS.md Hard rule 6.)

## Open decisions

The guide flags these as "Confirm first" - genuine product/architecture calls to
settle before or as the relevant code lands. Resolve each, then replace its line
with the decision + date.

- [~] **Local voice backends and setup** - _Engine path selected 2026-10-01: local
  `whisper.cpp` (`whisper-cli`) for transcription, CPAL for native capture, macOS `say`
  and a separately installed Linux `espeak-ng` executable for speech output. No cloud
  fallback, API credentials, or automatic large model downloads. The bridge opt-in key is
  `[voice] enabled = false`; the dictation settings/controls and explicit model setup are
  settled below, including turn-based playback controls and hands-free listening
  (2026-12-17). Real-device benchmarking remains separate verification, not implied by
  fixture tests.
  Track implementation in ai-planner
  `local-voice-mvp`, not this decision log._
- [~] **Timeline AI-actions contract** - _v1 resolved 2026-07-12: the timeline is
  an in-session event log Skelly records itself (see decision log); the model
  carries an `Agent` actor and a `record()` API, but the **transport** by which
  external AI actions reach the timeline stays open - a future additive hook (an
  explicit append-only event log the agent writes), never a shell heuristic._
- [x] **Windowing** - single OS window for v0.1 via `winit`; multi-window is a
  later additive decision. _Resolved 2026-07-11 (ADR-0004)._
- [x] **Rewind + edit** - _Revised 2026-08-06 (ADR-0008): restoring a moment now **restores
  the working tree** to it, from a content snapshot in Skelly's own object store
  (HEAD/refs/index untouched, Hard rule 3); the live state is parked in the store first, so
  return-to-now is exact. The 2026-07-12 resolution (read-only inspection in a shadow
  worktree) is superseded - it made scrubbing a no-op in any session without commits.
  Editing *while* rewound / fork-on-edit is still deferred: edits made in a past state are
  not carried forward._
- [x] **Persist scope** - _Resolved 2026-07-12: **layout only** (restore tabs +
  pinned on launch), never re-run processes, per the guide's own `[session]
  persist` comment. **Launch-time restore landed 2026-07-15** (see "Session
  persistence" below): it restores the full layout - all workspaces, their tabs +
  collapsible groups, each tab's pane tiling, and per-pane cwd - gated on
  `session.persist`. Shells are re-spawned in their saved cwd, never re-run._
- [x] **Scrollback search scope** - _Resolved 2026-07-13: **active pane only** (`⌘F` searches the
  focused pane's scrollback via `Terminal::find`). An all-panes / cross-pane search is a later
  additive option._
- [~] **Per-workspace cwd/theme isolation** (§08 #2 "Each isolates tabs, cwd & theme") -
  _Partially resolved 2026-07-13. **Tabs**: isolated (stashed per workspace, shells keep
  running). **cwd**: already isolated - each workspace's tabs are separate shell processes that
  each own their cwd (shells spawn in `current_dir`, `[panes] split_inherits_cwd`, tabs
  `follow_cwd`), so a workspace's directory context is its shells' cwds; there is no single
  "workspace cwd" in the schema. **Theme**: left OPEN. A per-workspace theme override has **no
  config key** - the schema is a single global `[appearance] theme` with no `[[workspace]]`
  section - so storing it would violate Hard rule 1 (no UI state without a config key) and mean
  inventing schema the guide never defines (Hard rule 5). Settling it needs a guide-level config
  extension (e.g. a `[[workspace]]` array with an optional `theme`), not a code guess. Until
  then Skelly keeps one global UI theme; switching workspaces does not repaint._

Deferred stack/foundation choices (from init; keep TBD until crates are picked):

- [x] **GPU cell renderer** - `wgpu` + `cosmic-text`/`glyphon`. _Resolved
  2026-07-11 (ADR-0003)._
- [x] **PTY / shell I/O** - `portable-pty`. _Resolved 2026-07-11 (ADR-0002)._
- [x] **Font shaping + Nerd Font fallback** - `cosmic-text` (shaping + fallback +
  atlas). _Resolved 2026-07-11 (ADR-0003)._
- [x] **Terminal core** - `alacritty_terminal` behind a Skelly-owned trait.
  _Resolved 2026-07-11 (ADR-0001)._

## Decision log

Record settled decisions here, newest first: `YYYY-MM-DD - <decision> (was: <the
open question>)`.

- 2026-12-17 - **The git dock never makes a tab switch wait.** User report: with the dock open,
  switching tabs took 1-1.5 s in a large repository, because the dock read the new repository
  on the window loop (principle 04: tab switches animate under 200ms, never block input). The
  dock still follows the active tab (§10.4), but a dock reader thread reads the repository; a
  newer move supersedes a read still waiting. Until the reading lands, the dock shows what it
  last read of that repository and review, kept from when it moved off, or, when it has none,
  a centered `fg.muted` "Reading changes…" like the other empty states, with no cursor, so
  no key acts on rows nobody can see. The `b` review switch reads the same way. Staging,
  committing and the other dock actions still read the result before the next key, so a key
  never acts on a stale row. The repository a tab is in comes from the polls (the cwd poll finds
  a new directory's repository before it reports the directory), so a switch runs no `git`
  (was: the guide has no loading state for the dock).
- 2026-12-17 - **Hold to talk while listening.** User request: background noise or other
  people's speech must not interrupt a session. New 1:1 `[voice]` key in Settings → Voice →
  Listening: `listen_hold = ""` (**Hold-to-talk key (optional)**), empty by default; a chord
  with ctrl or cmd, distinct from the Dictate and Voice shortcuts. When set, hands-free
  listening hears speech only while the chord is held, from the press until 300 ms after the
  release, and each press is at most one utterance (capped at `max_recording_seconds`). The
  listening Skelly takes the chord system-wide (macOS, X11) and gives it back when listening
  stops or moves; on Wayland it works while a Skelly window is focused. Pressing stops a
  playing reply (Pi continues), and a reply waits while the key is held. Footer states:
  "Listening · hold <chord> to talk to Pi" ("to steer Pi" / "to queue for Pi" while Pi is
  busy, "hold <chord> in Skelly" on Wayland) and "Listening paused · <chord> is in use by
  another app". See ADR-0013.

- 2026-12-17 - **Hands-free listening.** User request: voice stays on until turned off,
  works while Skelly is in the background, and speech goes only to the viewed pane, so
  speaking becomes the normal way to talk to agents. New 1:1 `[voice]` keys in Settings →
  Voice → Listening: `listen = false` (**Hands-free listening**) and `listen_pause_ms =
  1500` (**Pause that ends speech**, 500–5000 ms). The palette's **Voice: start/stop
  hands-free listening** and the footer write the same key. While on, one microphone stays
  open. A local voice activity detector ends an utterance after the pause (capped at
  `max_recording_seconds`), and each transcript is a spoken turn, with `busy_delivery`, to
  the Pi in the active workspace's active tab's focused pane. No wake word. Hearing is
  closed, and input discarded, while Settings is open, during push-to-talk, while a reply
  plays and for 500 ms after, while Pi shows a modal, while Pi is busy under Refuse, and
  without a connected foreground Pi. Speech that began for one Pi is never sent to another;
  it is kept for **Voice: copy last transcript**. A reply waits while the user's speech is
  still being heard or transcribed. Spoken replies follow the viewed Pi while listening,
  and Esc stops a playing reply but otherwise reaches Pi as usual. The footer shows **Stop listening** (accent) and **Mute
  replies** first, then Dictate and Voice, with the state: "Listening · speak to Pi",
  "Listening · hearing you", "Listening · transcribing locally", "Listening paused ·
  <reason>", or how a busy Pi takes speech. **Listen hands-free** joins the idle overflow.
  Supersedes 2026-10-01's "no always-on listening" for this mode; push-to-talk is unchanged.
  Losing window focus now cancels only push-to-talk capture: listening and an armed
  conversation's spoken replies go on in the background (on macOS, App Nap is held off while
  listening). One Skelly process listens at a time: the one started, focused or turned on
  last, recorded as a PID file in the state directory. Another shows **Listen here**. A lost
  microphone reopens up to three times; after that, or after a setup failure, the footer
  offers **Retry listening**. No echo cancellation: other audio on the speakers can be heard
  as speech. See ADR-0013.

- 2026-11-23 - **Settings > Agents connects coding agents to `skelly mcp`.** User request:
  people should not have to remember each agent's MCP setup command. A page after Workspaces
  (nav icon codicon `plug`), outside the config categories and the one-key contract like
  Workspaces: it shows state the agents own, and no Skelly setting. One row per agent - Pi,
  Claude Code, Codex - with a `status.*` dot (success connected, warning (`accent`) needs
  setup, danger not working, muted not installed or unknown) and a Connect (or Fix) button.
  Below, the focused agent's command in a mono well with Copy, and why it is not working.
  Skelly runs only each agent's own CLI (`pi mcp list --json`, `claude mcp get skelly`,
  `codex mcp get skelly --json`, then its `mcp add`) from the login shell's `PATH` in `$HOME`;
  it never edits an agent's config. Fix reruns `add` (Claude Code removes its entry first,
  as its `add` refuses a duplicate). The command names this Skelly by its resolved full path
  (a cargo build names the `skelly` on the `PATH`), so desktop apps without the shell's
  `PATH` start it. Pi registers with `--exposure direct`; any other exposure needs a fix.
  Codex does not health-check, so Skelly checks that its command exists and runs `mcp`.
  The check runs off the window loop at launch, on arriving at the page, after a connect and
  on `r`. While an installed agent needs setup, the sidebar's settings gear and the Agents
  nav entry carry an `accent` dot; an agent that is not installed never raises it. No
  ChatGPT web support: it takes only remote HTTPS MCP servers.
  _(was: each agent was connected by hand from the README)_
- 2026-11-17 - **A tab can be titled by its git branch.** User request: name tabs by the
  current branch or directory instead of a custom name, with four options. `[tabs] title`
  gains `"branch"` beside the guide's `cwd | command | custom`; the default stays `cwd`.
  Settings > Tabs shows "Title source" as four segments in the order the user gave: Custom,
  Branch, Directory (`cwd`), Command. A branch title is the branch checked out where the
  tab's focused pane is. Outside a repo, or on a detached HEAD, it is the directory name,
  then the running command, then `Tab N`, as the other sources fall back. A manual `F2` name
  still wins over every source. The branch comes from the background git poll, never from
  `git` in a repaint, so a tab holds its title until the poll has read the pane's new cwd and
  then changes once - never the directory name on the way to the branch. The poll remembers
  each cwd's repo, and a pane entering a cwd it has not read wakes it at once, so a new tab
  or a `cd` into another repo shows its branch within about a second; a checkout made
  outside Skelly shows at the next poll (4s, or 600ms with a dock open). `follow_cwd` governs
  the directory and command titles only: a branch title always follows the pane.
  _(was: `[tabs] title` was `cwd | command | custom`)_

- 2026-11-12 - **The right docks slide in and out, and settings fades in and out.** User
  request: add motion elsewhere where it helps, in the spirit of the sidebar's. Opening or
  closing the git diff dock or the session timeline slides it in or out at the window's right
  edge over `PANEL` (320ms, the guide's "Sidebar, timeline slide"), decelerating as it opens
  and accelerating as it closes (§03). The panes follow its edge on screen, but each shell is
  re-fitted once, to where the panes come to rest. A dock that closes slides out as it was
  last painted. A switch from one dock to the other while one is open is a cut, as their
  content differs, and so is widening a dock to the full window or narrowing it back. Opening
  settings fades it in over `BASE` (180ms): its page covers the terminal over the first 35% of
  the fade, then its content comes in over the page. Closing it fades back over `FAST`
  (120ms), as an exit is quicker (§03), from the view as last painted. The content fades as
  one layer: each color is mixed toward the page's, so no surface shows through the one over
  it. A fade or a slide turned back part way runs back from where it shows. The 2026-07-13
  concern was latency, so only paint moves: a dock or the settings view takes input, and
  gives it back, at once. Motion is not a setting, so it has no config key.
  _(was: the right docks and settings showed and hid at once; dock slides were deferred on
  2026-07-13)_

- 2026-11-12 - **The sidebar slides in and out, and its rows glide to where they go.** User
  request: animate the sidebar's modes in the spirit of the workspace swoosh - showing and
  hiding it, and its rows moving, coming and going. Showing or hiding it (`⌘B`) slides the
  panel, or the rail, in or out at the window's left edge over `PANEL` (320ms), decelerating
  as it opens and accelerating as it closes (§03). Switching between the full panel and the
  rail (`⇧⌘B`) moves the edge over `PANEL` too, and hovering the rail open, or a drag of the
  edge snapping it to another mode, over `BASE` (180ms), as they follow the pointer. These
  uncover or cover the panel in place: the rail's content fades out near the rail's width,
  then the full panel's fades in, never both at once, so each move starts and ends on the
  sidebar as it shows at rest. The panes, and a full-width dock, follow the edge on screen,
  but each shell is re-fitted once, to where the panes come to rest, so a terminal never
  reflows frame by frame. In the list, when a tab is added, closed, moved or pinned, or a
  group folded, the rows that stay glide to their new places over `BASE` on the standard
  curve, a new row fades in where it rests, and a row that went fades out where it was over
  `FAST` (120ms), quickest at first, so the rows moving into its place pass over little of
  it. The active tab's pill glides from the tab it marked to the one it marks. A change during
  a move continues it from where everything is shown. The 2026-07-13 concern was latency, so
  only paint moves: a toggle, a switch, a new tab or a close takes effect at once, and a click
  in the sidebar acts on a row at its resting place. Motion is not a setting, so it has no
  config key.
  _(was: the sidebar showed, hid, changed width and changed its rows at once; sidebar slides
  were deferred on 2026-07-13)_

- 2026-11-12 - **Settings is a page of named sections, and themes are picked from preview
  cards.** User request: a complete, modern redesign of the settings view that is easy to scan
  and navigate, with a small example card for each theme. The nav follows §10.9: a 184px
  column of pills, each with a codicon from the bundled Nerd font, the active one on
  `accent.subtle` with an `accent` icon, and a hairline before Workspaces, under a "Settings"
  title. Each page has its name over a one-line summary, then its controls in named sections
  (Appearance: Theme, Text, Terminal, Window; Voice: Bridge, Transcription, Recording; and so
  on), each section a `bg.base` card in a `border.subtle` ring on the `bg.sidebar` page, at
  most 720px wide. A row shows its label over the `config.toml` key it writes, which makes
  Hard rule 1 visible, and its §09 widget at the right; text values sit in a `bg.inset` input
  box. Focus and hover are inset pills, as in the nav. The theme row is the guide's 4-up grid
  of cards (two up in a narrow window, so each dark/light pair stays side by side), one per
  theme: a 40px miniature drawn in that theme's own UI tokens - its sidebar with tabs, a
  prompt line, a hunk header, an added and a removed line - over a strip naming it, with a
  check and an `accent` ring on the theme in use. The guide's card shows three ANSI swatches
  in that band; the miniature replaces them, since the UI tokens show more of the theme, need
  no new data, and keep the UI theme apart from the ANSI palette (Hard rule 2). A click on a
  card or `←/→` picks a theme. The footer's key hints are keycaps, and the Workspaces page
  lists its rows in a card of the same look. Sections are layout only, not settings, so they
  have no config key. _(was: every choice a segmented control, the theme a compact `‹ value ›`
  cycler, and the theme cards deferred for want of per-theme swatch data)_

- 2026-11-12 - **A review comment can be on a run of lines, picked by dragging or with `⇧V`.**
  User request: click and drag across diff rows to comment on several lines at once, as on
  GitHub. A press on a line's row or its `+` starts a pick; dragging stretches it to the line
  nearest the pointer, staying in the hunk it began in. Letting go opens the composer on the
  lines when the pick spans more than one, or began on the `+`; a click on a row without a
  drag only moves the cursor, as before. From the keyboard, `⇧V` starts a pick at the
  cursor's line (as vim's line-wise visual mode does), `↑/↓` stretch it in its hunk, `c` or
  `Enter` comment on it, and `Esc` drops it. A comment is on one side, as the review's anchor
  is: the new side when any picked line is on it (the removed lines among them are context,
  since the agent edits the file as it is), else the old side. The thread and the composer sit
  under the last line they are on. The lines picked, the composer's, and those of the thread
  under the cursor or the pointer show as one `accent.subtle` band. The composer and the
  thread name the run (`lines 19-21`), and the agent reads `path:19-21`, as it already did for
  a range written through `skelly review`. A pick is a passing state, not a setting, so it has
  no config key.
  _(was: a comment could only be on one line from the dock)_

- 2026-11-03 - **A workspace switch swooshes the sidebar's rows sideways.** User request:
  animate the sidebar when scrolling between workspaces, like a swoosh. On every workspace
  switch (a wheel, a chip click, the `+`, or removing the workspace on screen) the
  workspace's own rows slide like a carousel: the pinned grid, the group headers, the tabs
  and `+ New tab`. The rows left behind slide out as the new workspace's slide in from the
  side of its chip, so a later workspace comes in from the right. They travel one panel width
  apart over the `PANEL` duration (320ms) on the decelerate curve, clipped to the sidebar.
  The brand, the chip row, the command well, the utility bar and the edge divider stay still,
  and the active chip changes at once. A switch during a slide continues it from where the
  rows are, so a run of wheel notches reads as one sweep and turning back slides the same
  rows home. Only the sidebar moves: the panes switch at once, as before, and a click during
  the slide acts on the row at its resting place. The swoosh is motion, not a setting, so it
  has no config key.
  _(was: sidebar slides were deferred on 2026-07-13, and the rows changed at once)_

- 2026-11-03 - **A sideways wheel anywhere in the sidebar switches workspaces.** User
  request: side-scroll anywhere in the sidebar to move between workspaces. A wheel or a swipe
  whose dominant axis is horizontal switches workspaces over any part of the sidebar: the
  command well, the pinned grid, the tab list, the empty space and the utility bar, and the
  hover-expanded rail. It steps the same way as over the chip row: one workspace per wheel
  line, or per tile-width of trackpad travel, stopping at the first and the last. A vertical
  wheel switches only over the chip row, as before, and does nothing elsewhere in the
  sidebar; before, over the hover-expanded rail, it scrolled the terminal under the rail. It
  is ignored under the same modal surfaces as a chip click.
  _(was: only a wheel over the chip row switched workspaces)_

- 2026-11-03 - **The branch review's base is chosen per branch, from a drop-down.** User
  request: review stacked branches against their parent branch, not the remote's default.
  In the branch review, what the review is against is a field at the right of the scope row
  (a `bg.inset` field with a `border.subtle` ring, `border.strong` while hovered or open,
  the base in mono and a chevron), after a muted `against`. A click on it, or `⇧B` in the
  review, drops down a card like the right-click menu's, under the field and right-aligned
  with it: a filter row (§09's input, with fuzzy matching like the command palette's), a
  `Default branch` row whose mono hint names the default (or `HEAD`), then the local and
  `origin` branches, most recently committed first, without the checked-out branch or
  `origin/HEAD`. Matched characters are `accent`, the current choice has a check, and at most
  10 rows show before the list scrolls. `↑/↓` and `PageUp/PageDown` move the highlight, the
  wheel scrolls the list, and `↩` or a click picks; `Esc` or a click elsewhere closes it. The choice is kept in the repository's
  git config as `branch.<name>.gh-merge-base`, a bare branch name, the key `gh` already reads
  as the default base of `gh pr create` and sets with `gh issue develop --base`; `Default
  branch` unsets it. It is not a `config.toml` key, because it is a fact about one branch of
  one repository, shared with `gh`, and `git branch -m` carries it with the branch. A chosen
  name is reviewed against whichever of `origin/<name>` and `<name>` has its fork point
  nearer `HEAD` (the remote one on a tie). When the chosen branch is gone or has no history
  in common, the review falls back to the default rule, and a `diff.del` line under the scope
  row says `chosen base <name> not found` or `chosen base <name> shares no history`, on its
  own line so a long name is never cut. A detached `HEAD` has no branch to keep a choice for,
  so `⇧B` there shows a toast instead. The default rule itself is unchanged.
  _(was: "There is no per-repository override yet" in the 2026-11-02 branch-review entry)_

- 2026-11-03 - **`skelly mcp` serves the review to any agent over MCP.** User request: an
  MCP server built into Skelly, so an agent finds the user's review comments and acts on them
  without reading Skelly's source ("ground yourself in the review comments I made and address
  them"). The server runs on stdin/stdout and has three tools: `list_review_comments` (the
  open comments as instructions, or every one with `all`), `reply_to_review_comment` (answers
  and leaves the comment open) and `resolve_review_comment` (a note is required, since the
  user reads it under the comment). Each tool works on the repository that holds its optional
  `directory`, else where the server started. They write as the agent through the same code
  as `skelly review`, so the dock shows the answers as they land. The server's instructions
  tell the agent when to use which tool. Only the review is served, because it is the only
  agent-facing state on disk; the timeline and panes live in the window process. The Pi
  companion keeps its own tools. See ADR-0012.
  _(was: an agent other than Pi had to be told that `skelly review` exists)_

- 2026-11-03 - **The wheel over the workspace chip row switches workspaces.** User request:
  scroll left and right between workspaces with the mouse wheel. A wheel or a swipe over the
  row, its gutters and the `+` included, makes the previous or next workspace active: one per
  wheel line, or per tile-width of trackpad travel, along the gesture's dominant axis. It
  stops at the first and the last workspace and does not wrap. The row follows the active
  chip, so it still scrolls when the chips overflow. The wheel no longer scrolls the row
  without switching. Every other part of the 2026-11-02 chip-row decision stays. On macOS a
  slow wheel notch, which macOS reports as about a tenth of a line, now counts as one line
  over every surface the wheel scrolls; before, it rounded to nothing.
  _(was: the wheel only scrolled the row's view, so it did nothing when every chip fit)_

- 2026-11-02 - **The git dock also reviews the branch against its base branch.** User
  request: keep committed work reviewable after the human or an agent commits it. A row under
  the status bar holds an `Uncommitted` / `Branch` segmented control (a `bg.inset` container
  with a `border.subtle` ring, the chosen segment on `bg.elevated`) and, right-anchored, what
  the review is against. `b` or a click switches it, and the choice is `[git] diff_against =
  "head" | "branch"` (default `head`), also in Settings > Git as "Review". The branch review
  is the working tree against `git merge-base HEAD <base>`, so it holds the branch's commits
  and its uncommitted work together. The base is the branch `origin/HEAD` names, else the
  first of `origin/main`, `main`, `origin/master`, `master` that exists (remote-tracking
  first, since a local `main` is often stale). There is no per-repository override yet. With
  no base branch, or no history shared with it, the branch review falls back to `HEAD` and
  says so (`no base branch - against HEAD`); a clean branch review reads `No changes against
  <base>`. A comment on a removed line in the branch review keeps the fork commit in its
  anchor, so it is located in that commit wherever it is read; anchors without one count in
  `HEAD` as before. Viewed marks are kept per review, since a file's change differs between
  them. Staging stays in both reviews, but only for files with uncommitted work: a committed
  file has no checkbox (its column is kept, so paths line up), and hunk staging is only in
  the Uncommitted review, where a hunk is the change to the index.
  _(was: the dock reviewed only the working tree against `HEAD`, so committed work left it)_

- 2026-11-02 - **The ai-team palettes are Skelly themes.** User request: copy all the themes
  from the ai-team project. Its six families join Ossein, each with a dark and a light variant:
  Vice City (`vice-city`, `vice-city-light`), Gruvbox (`gruvbox`), Tokyo Night (`tokyonight`),
  Catppuccin (`catppuccin`), Everforest (`everforest`) and Kanagawa (`kanagawa`), so there are
  14 themes. The colors are copied from ai-team's `ui/src/synth/tokens.css`. The palette's
  screen is `bg.base`, its floor is `bg.sidebar` and its raised panel is `bg.surface`.
  `bg.elevated` is the hover step on a dark variant and the screen on a light one. `fg.muted`,
  `fg.faint` and the three borders are the text over the screen at Ossein's weights. The accent
  is the palette's cyan, as ai-team's `--synth-accent` is. The diff colors are `--git-added`,
  `--git-deleted` and the terminal blue. The terminal uses each palette's `--synth-term-*`
  colors; one theme name still selects both the UI tokens and the ANSI colors. Tokyo Night and
  Kanagawa keep their config names, so a config that names them still resolves, and the ai-team
  versions replace Skelly's dark-only ports. The settings picker cycles all 14, the palette has
  a `Theme: <name>` command for each, and the sidebar's theme toggle flips the current family
  between dark and light. Onboarding still offers the two Ossein cards.
  _(was: Ossein Dark and Light, plus dark-only Tokyo Night and Kanagawa ports)_

- 2026-11-02 - **The workspace chip row scrolls sideways.** User request: scroll
  sideways through the workspaces. Chips that do not fit the sidebar are hidden; before this
  they ran past the panel edge. The default 240px sidebar shows six tiles, the `+` included.
  The row scrolls by whole tiles, like Skelly's other lists, so no tile is cut in half. A
  sideways swipe or a mouse wheel over the row steps it: one tile per wheel line, or per
  tile-width of trackpad travel. A faint `‹` / `›` (`fg.faint`) sits in the gutter on a side
  with hidden tiles. The `+` stays the last tile, so it can scroll out of view. A workspace
  that becomes active, however that happens, scrolls into view. The scroll is view state
  only, like a list's scroll, so it has no config key.
  _(was: the row did not scroll, and with six or more workspaces the last tiles were cut off)_

- 2026-11-02 - **Settings has a close button.** User request: close settings with a click,
  not only with Esc. A 28px square button with the guide's `close` icon sits at the right end
  of the settings header, and the `esc to close` hint moves to its left. The icon is drawn as
  the bundled Nerd Font's codicon `close`, because the mono face's `✕` is too small for the
  button. The icon is `fg.muted`; on hover it is `fg.primary` over the row hover wash. The
  button also shows while a text edit is open; a click commits the draft first, as any click
  outside the draft does, and then closes.
  _(was: only Esc, or a click on the `esc to close` hint, closed settings)_

- 2026-11-02 - **Tabs and groups move to another workspace from their right-click menus.**
  User request: move items into a different workspace, not only into a different group. The
  tab menu and the group-header menu list a `Move to workspace <name>` row for each other
  workspace, after the group rows, in the same flat-row shape as "Move to group". A moved tab
  goes to the end of that workspace's list, ungrouped, and keeps its pinned state. A moved
  group takes all its tabs. They join a group of the same name in that workspace, or a new
  group, which keeps the collapsed state. The shells keep running, the view stays in the
  current workspace, and a toast names the target. Moving the only tab, or a group that holds
  every tab, leaves a fresh tab behind, as closing it would. The menu divider rules are now
  `border.strong` at 0.3 over the card. This matches the guide's `#44445E`; `border` was the
  same color as `bg.elevated`, so the rules did not show.
  _(was: tabs moved only between groups of their own workspace)_

- 2026-10-30 - **The git dock is one review scroll of every change, with comment threads
  under their lines.** User request: review an agent's changes the way AI Team does. The
  dock lists every change in the working tree against `HEAD` (staged and unstaged together;
  untracked files after the tracked ones, as all-added) in one scroll, each file under a
  header with its stage checkbox, fold chevron, status, path, comment count, `+/-` counts and
  a **Viewed** checkbox. A viewed mark is kept in the review file as the path and a
  fingerprint of its change, so the file folds until the change changes again. A file with a
  line over 1000 characters starts folded unless it has a comment. One gutter: the `+` on a
  hovered or cursor line comments on it; a removed line is on the file at `HEAD`, an added or
  unchanged line on the file on disk. Threads sit under their line; comments on the whole
  change lead the scroll; an outdated thread closes its file; an open thread on an unchanged
  file brings that file in after the changed ones. There is one inline composer: `↩` sends,
  `⇧↩` breaks the line, and `Esc` leaves a draft in place. A card offers Reply,
  Resolve or Reopen, and Delete, all as the human. Staging stays: a file (`Space` or its
  checkbox), a hunk (`⌘↩`, mapped from the `HEAD` diff onto the index by the lines it
  changes; an untracked file stages whole) or everything (`a`). The git poll reads the
  changes and the review together for the dock's repository, so an agent's replies show while
  it works, and a reload keeps the rows on screen and the cursor where they were. Mono text
  in the chrome draws without ligatures, like the terminal grid. _(was: the 2026-07-12
  layout: a changed-file list, then the selected file's diff, with no comments)_

- 2026-10-30 - **Review comments are a per-repository thread store that the agent reads
  through `skelly review`.** User request: rebuild the diff review the way AI Team does it.
  The agent changes the code, the human comments on specific lines of the diff and asks the
  agent to read the comments, and the agent addresses them. The review is of the working tree
  against `HEAD`, staged and unstaged together, which is the change an agent leaves behind.
  Comments live in `$XDG_STATE_HOME/skelly/reviews/` (else `~/.local/state/skelly/reviews/`),
  one JSON file per repository, never in the repository or its `.git` (Hard rule 3). The window
  and the CLI change that file under a file lock, with an atomic rename. A thread is anchored
  to a side (the file at `HEAD`, or the file on disk), a line range, and the text of its first
  line. When the agent's edits move that text, the comment follows it if the text now appears
  exactly once; otherwise the comment shows as outdated. `skelly review` prints the open
  threads as instructions: the number, `path:line`, the quoted line, the comment, then any
  replies. `reply` answers a thread, and `resolve <id> --note` closes it with what was done. A
  human reply to a resolved thread reopens it. The Pi companion wraps these as
  `skelly_review_comments` and `skelly_review_resolve`. They run the pane's own binary
  (`SKELLY_BIN`, now set in every pane), else `skelly` on PATH.
  _(was: the git dock had no comments; feedback to an agent was typed into its prompt)_

- 2026-10-30 - **Workspaces and groups are managed from a Settings > Workspaces page and
  from right-click menus.** User request: rename groups and remove them, and manage
  workspaces - add, remove, rename, and pick an icon. The page is the last settings nav entry.
  It lists each workspace (chip, name, tab count) with its groups indented beneath, then
  "New workspace". The focused or hovered row shows Rename and Remove. Under the list, an
  icon picker shows for the focused row's workspace. Keys: `↑/↓` move, `←/→` step the icon,
  Enter renames, Delete removes. A long list scrolls between `↑ N more` / `↓ N more` lines,
  as the sidebar does, and the wheel scrolls it. Right-clicking a workspace chip offers Rename,
  Change icon (both open the page), New workspace, and Remove. Right-clicking a group header
  offers an inline Rename (the header becomes the field, as `F2` does for a tab), Collapse or
  Expand, and Remove group. Removing a group keeps its tabs, which return to the ungrouped
  list. Removing a workspace closes every tab in it, so it always asks first. It names a running
  job if there is one, else the workspace and its tab count. The last workspace cannot be
  removed. Icons come from a fixed set of 24: the 8 earlier positional marks, then 16 Codicons
  drawn from the bundled Nerd font. A session saved before icons existed restores each
  workspace's mark by its position. New workspaces take the first free icon and the first free
  name, so a removal never leads to a repeated name. The page edits session layout, not
  `config.toml`, so it is outside the one-key-per-control contract (Hard rule 1) and has no
  config keys. Confirm modals and toasts now draw over the settings view, so a removal can
  ask from there.
  _(was: workspaces fixed at their positional mark, groups only created and pruned when
  empty)_

- 2026-10-30 - **The settings view takes the mouse.** User request: the settings page must
  be clickable, not only keyboard-driven. A click on a nav row switches category; a click on
  a control row focuses it; a toggle flips; a segment chooses its option; the left or right
  half of a `‹ value ›` cycler steps back or forward (wrapping); a slider sets the value at
  the pointer and follows a drag, snapped to its step; a text value opens its edit, and a
  click elsewhere commits it as a blur would (an invalid draft stays open with its error
  toast). `esc to close` closes. Rows and nav entries show a lighter `accent` hover wash; the
  wheel never scrolls the panes behind the view. Paint and hit-test share one list of rects
  that `build` records, so a click lands on what is drawn. Each slider readout sits in a
  fixed column (the widest min or max in the category), so the tracks line up and never
  move under a drag. Every click writes the one key its control owns (Hard rule 1). The
  per-edit file write stays undebounced: a drag writes once per step, as a held arrow does.
  _(was: keyboard only, mouse hit-testing a deferred follow-up)_

- 2026-10-29 - **Pane zoom is an animated camera over the spiral, from the keyboard, a pinch
  or a two-finger double-tap.** User request: zoom into any pane with animation, in the
  style of TrellisWM, and back out to the panes exactly as they were. The spiral never
  re-tiles for a zoom; the camera glides into the focused pane and back out over the
  guide's 260 ms pane token with the standard easing, and the dividers and focus ring fade
  with it (ADR-0011). Zoom follows focus, so `⌥H/J/K/L` and `⌥1..9` pan from pane to pane
  while zoomed. On macOS a trackpad pinch over a pane follows the fingers and, when they
  lift, settles in or springs back; a two-finger double-tap toggles zoom on the pane under
  the pointer. Pane text keeps its size while the rects move, and each terminal resizes
  once per zoom. No new setting. Extends the guide's §10.4 "`⌥Z` zooms the focused pane to
  full, again to restore", which gives no motion. _(was: an instant re-tile with no
  zoom motion)_

- 2026-10-29 - **Panes open only with `⌘K` and tile as a clockwise Fibonacci spiral with no
  cap; the command palette moves to `⌘P`.** User request: one chord opens a pane, panes
  size themselves along the Fibonacci sequence in a clockwise spiral, no pane limit, and no
  legacy pane behavior kept. Pane `i` of `n` takes `F(k)/F(k+1)` (`k = n - i`) of the space
  left, cutting left, top, right, bottom in turn (ADR-0010). Kept: `⌥h/j/k/l` and `⌥↑/↓`
  focus, `⌥1..9`, `⌥Z` zoom, `⌥W` close, click to focus. Removed: `⌥|` / `⌥-` splits,
  resize, swap, `⌥=` even-out, `⌥Space` layout presets, the pane leader, the palette's split
  and even-out commands and files-mode `⌘↵` new pane, the "Max panes" setting, and the
  `[panes] max` / `[panes] leader` keys (still parsed, ignored, dropped on save). The
  settings toggle for `[panes] split_inherits_cwd` is relabelled "New panes inherit cwd"; the
  key keeps its name so existing files stay valid. `⌘K` was the guide's §11 palette chord;
  the palette now opens and dismisses with `⌘P`, and `⇧⌘P` stays pin. The cheatsheet,
  empty-state chips (`⌘P commands`, `⌘K new pane`), onboarding hints, sidebar tooltip and
  CLI help use the new chords. A pane too small for its chrome hides its status line and
  exit message, and its cells are clipped to its rect. Supersedes the 8-pane cap (AGENTS.md
  Hard rule 4), the 2026-10-12 leader decision below, and the guide's §11 split, leader and
  palette chords until the guide is regenerated. _(was: the guide's binary split tree with a
  tmux-style leader, capped at 8 panes, and `⌘K` for the palette)_

- 2026-10-12 - **Pane leader defaults to Ctrl+Alt+A, leaving Ctrl+A to the terminal.**
  User reported LazyVim's start-of-line mapping no longer worked; Skelly consumed
  Ctrl+A before forwarding terminal input. Change `[panes] leader` from `ctrl+a`
  to `ctrl+alt+a` (Ctrl+Option+A on macOS), superseding the guide's §11 default
  and earlier decisions below. Pane suffixes and direct Alt shortcuts are unchanged.
  Preserve explicitly configured leaders, including the legacy prefix and empty
  (disabled) value: upgrades do not rewrite user preferences. Existing users can
  change the value or remove the old line, then restart Skelly. The cheatsheet names
  the **default** rather than claiming it is the user's configured chord.

- 2026-10-02 - **Discoverable, pane-local voice controls.** User requested buttons
  alongside the shortcuts. With `[voice] enabled`, each live pane reserves a 32px
  footer above its optional status line: **Dictate** records into Pi's editable draft;
  **Voice** records/sends a spoken turn. Active controls say **Stop & insert** versus
  **Stop & send**, with **Cancel** during capture/transcription; armed conversations
  offer **Talk / send** and **End voice**, and playback offers **Stop audio**. The
  overflow menu includes replies-only mode, mute/unmute, transcript recovery and Voice
  settings as applicable. Narrow panes collapse to **Voice…**, not overlapping buttons.
  Tooltips explain actions and show configured shortcuts. No new setting: controls
  follow `voice.enabled` and remain visible when `appearance.show_status_line` is off.
  A pane without a foreground registered Pi (or with a modal approval) shows an
  unavailable explanation; capture never falls back to its shell. Clicking focuses
  that pane, cancels prior-pane local work and uses the existing guarded handlers.
  Menus revalidate pane/session and action state before acting; stale Stop cannot start
  a new recording. Esc dismisses an open overflow menu first; otherwise it keeps the
  existing voice cancel/stop/end behavior. Overlays/docks block clicks into covered
  controls. Stop/end/mute never abort Pi; explicit agent abort stays a separate palette
  command. Buttons use semantic tokens in both themes. Automated UI captures are not
  device acceptance.

- 2026-10-02 - **Voice release hardening and distribution.** The final spoken-turn
  default is **Ctrl+Alt+Shift+V**, superseding the earlier Ctrl+Shift+V choice below:
  v0.1.12 reserves Ctrl+Shift+C/V for clipboard on both platforms. Voice config rejects
  both clipboard spellings (Ctrl+Shift and Cmd/Super) instead of shadowing paste.
  Worker panics terminate with a visible error/wakeup, not a permanently busy HUD.
  Engines run in their own process group; cancellation/deadlines kill the unreaped
  engine and its helpers and reap the leader. Normal engine completion must finish
  its helpers; this is not a sandbox for hostile/detached programs. Normal Quit joins
  worker cleanup; crashes/forced termination can leave private files or processes.
  Bundle the matching Pi companion without enabling it: macOS Resources/pi and Linux
  share/skelly/pi (installed user-scoped under ~/.local/share/skelly/pi). No engines,
  models or voices are bundled/downloaded. Linux requires the ALSA runtime; the
  optional espeak-ng executable remains separately installed. Both macOS signing
  paths carry microphone metadata; notarization still requires configured Developer
  ID credentials. Release tags run the full reusable quality gates before packaging.
  Voice remains experimental until packaged microphone/recognition/audible-playback
  checks pass on both OSes. Fixtures, container checks and file-only synthesis are
  not substitutes; track outstanding acceptance in ai-planner.

- 2026-10-01 - **Turn-based voice and local spoken replies.** Ctrl+Shift+V starts a
  **record/send** turn, distinct from Ctrl+Shift+D editable dictation. Stopping a spoken
  recording transcribes and dispatches a literal Pi prompt; the HUD explicitly says stop
  sends. Starting a spoken turn also arms a conversation pinned to that Pi connection.
  The palette can start/end a conversation without opening the microphone. While armed,
  **new** successful assistant-visible settled replies in that session are spoken, including
  replies to typed turns; this is session-wide observation, not per-request correlation.
  Cached replies are not replayed on arm/unmute/reconnect. A monotonic connection-local
  settlement revision distinguishes identical successive answers. Keep only the newest
  pending reply; drop replies received while muted, recording/transcribing, busy or modal,
  and stop current audio when Pi resumes work or opens a modal.
  Native Speech controls map 1:1 to `[voice]`: `turn_shortcut = "ctrl+shift+v"`,
  `spoken_replies = true` (effective only in an explicitly armed conversation),
  `busy_delivery = "idle"` (Refuse / Steer / Follow up), `speech_voice = ""` (system
  default), `speech_rate = 180` (80–400 wpm). A separate Speech category keeps all rows
  reachable in normal-height windows. Reject shortcut collisions, including reordered/cased
  modifiers and Cmd/Super aliases, so dictation cannot ambiguously submit. Busy policy is
  captured per utterance; the default rejects busy turns, never silently queues them.
  Esc cancels capture first, otherwise stops local playback, otherwise ends the conversation.
  Palette Stop playback, Mute/unmute, and End conversation never cancel agent work; only
  **Voice: abort Pi in this pane** sends the explicit abort operation. Dispatch acknowledgments
  distinguish inserted drafts, submitted prompts and cancellation requests. End/blur/settings/
  pane/session/foreground changes/disable/quit cancel local work; already dispatched Pi work
  continues. Starting capture during playback first stops it and asks the user to press again
  after cleanup: no simultaneous microphone/speaker and no claim of echo cancellation.
  TTS runs off-thread via macOS `/usr/bin/say` or separately installed Linux `espeak-ng`,
  using installed voices and the OS output device. Speak bounded Markdown prose (at most 2000
  characters plus an ellipsis), excluding code, HTML, images, tables, footnotes and URL
  destinations. Strip brackets/control characters to neutralize engine speech/phoneme markup.
  Text is passed in a private temporary file, never command-line text or a shell command;
  subprocesses have a five-minute deadline, are killed/reaped on interruption, and private
  files are removed on normal completion/error/cancel (crashes may leave them). The complete
  reply always remains in Pi. No speech credentials, cloud fallback or automatic voice download.

- 2026-10-01 - **Local dictation controls and setup.** Ctrl+Shift+D toggles one utterance
  per window; the palette exposes Start/stop dictation, Cancel dictation, and Copy last
  transcript. Esc cancels, key repeat does not toggle, and dictation only inserts into Pi's
  editable draft (never Enter). Opening/recording/transcribing/cancelling states reuse the
  semantic-token toast card persistently while work runs. The target is captured before
  capture; changing pane/session/foreground process, opening Settings, losing window focus,
  disabling Voice or quitting cancels the job. Ordinary Pi typing and approvals stay in Pi.
  New 1:1 Voice controls/config keys: `whisper_program = "whisper-cli"`,
  `model_path = ""`, `language = "en"`, `dictation_shortcut = "ctrl+shift+d"`,
  `max_recording_seconds = 60` (5–120). Text rows use Enter to edit/save, Esc to discard,
  Ctrl/Cmd+A to select all and Ctrl/Cmd+V to paste; invalid values never commit. Empty
  shortcut disables it; otherwise use Ctrl/Alt/Cmd/Super plus an ASCII letter, optionally
  Shift. A configured shortcut reports setup errors even when Voice is off, never falls
  through to the shell. Engine/language/limit changes apply to the next utterance.
  Setup is deliberately explicit: install whisper.cpp >=1.8.2 and separately obtain a
  compatible ggml model (base.en is an English starting point, tiny.en trades accuracy for
  speed); use a multilingual model for other languages. Prefer absolute executable paths
  for Finder launches. Missing executable/model fails **before** microphone access. Native
  CPAL uses the OS default input; whisper.cpp's built-in miniaudio decoder resamples the
  private mono WAV to 16 kHz. No cloud fallback, download, credentials, partial text streaming
  or always-on listening. A two-minute inference deadline, bounded audio/text and low-signal
  rejection limit runaway work. Raw audio/result files are private temporary files removed on
  normal completion/error/cancel; crashes may leave private temporary files (not secure erase).
  One completed transcript remains in memory until the next utterance, disabling Voice or
  exit, so a rejected/uncertain insertion can be copied explicitly; never replay or overwrite
  the clipboard automatically. Cancellation does not abort Pi or undo already inserted text.

- 2026-10-01 - **Pi bridge contract and local engine boundary.** A small Pi companion
  extension connects to a private, per-shell-incarnation Unix socket using a random
  capability inherited through the shell environment. Only an explicitly registered Pi
  session can receive voice input; the first integration targets directly launched local
  foreground Pi (SSH, tmux and process-wrapper routing are not inferred). LF-delimited
  JSON is bounded, session/connection identities guard stale work, and uncertain delivery
  is never automatically replayed. Modal approvals remain in Pi; draft insertion never
  submits. `[voice] enabled` defaults to `false`, enables endpoints for **new** panes, and
  disabling it revokes all endpoints including inactive workspaces. Until microphone capture
  lands, the palette command **Voice: insert clipboard into Pi draft** exercises the same
  insertion path with no PTY fallback; ordinary paste is unchanged. No shortcut is reserved
  for this bridge-only command. Native controls/settings use existing semantic tokens.
  Audio engines will run behind local adapters: `whisper-cli` for STT, CPAL for capture,
  macOS `say` / Linux `espeak-ng` for TTS. Linux TTS is a separately installed executable,
  not a GPL library linked into Skelly. See `integrations/pi/README.md` for the bridge setup
  and protocol, and [ADR-0009](../docs/adr/0009-local-voice-pi-bridge.md) for the boundary.
  Implementation slices and verification live in ai-planner `local-voice-mvp`.

- 2026-10-01 - **Dictation and voice MVP: local speech around the existing Pi session.**
  User-approved scope: use a chained **on-device speech-to-text -> Pi -> on-device
  text-to-speech** pipeline, not GPT-Live / Realtime or another hosted speech service.
  The reason is no new API keys or speech-service charges; ordinary Pi model usage is
  unchanged, and this does not make the coding agent itself offline. Local speech models
  may require a one-time download; engine selection is refined above and setup remains open.
  **Dictation** inserts editable text into the current Pi prompt without submitting or
  overwriting a draft. **Voice conversation** submits spoken turns to that same session
  and speaks its assistant-visible replies; it is turn-based for the MVP, not natural
  full-duplex conversation. Keep the approved native Skelly controls, configurable
  shortcuts, semantic tokens, and small companion Pi extension over a private local
  connection. Pi retains its conversation, selected model, tools, extensions and approvals;
  do not replace its TUI, scrape terminal output, or run a second agent session.
  Bind input to the intended pane/session and reject stale results rather than falling
  back to shell input. Keep stopping playback separate from cancelling agent work.
  Microphone capture is opt-in and raw audio is not retained by default. Settings belong
  in `config.toml`; audio/voice work stays outside the terminal core and off the UI thread.
  Full-duplex voice and hosted audio providers are deferred, not prerequisites for this MVP.

- 2026-09-07 - **Copy/paste is `Ctrl+Shift+C`/`Ctrl+Shift+V` on Linux (was: the whole
  command modifier mapped to `Super` on both platforms, "waits on the full `[keys]`
  registry", 2026-07-12).** Copy/paste was unreachable on Linux and actively harmful: every
  app chord was gated on `Super`, which a Linux window manager normally grabs before Skelly
  sees it, and the guide's `Ctrl+Shift+C` fell through to the terminal - where the legacy
  encoder folds shift away and sends `0x03`, so the standard copy shortcut **interrupted the
  foreground process**. Copy/paste now decodes through its own `clipboard_action`, accepting
  `⌘C`/`⌘V` *and* `Ctrl+Shift+C`/`Ctrl+Shift+V` on both platforms; bare `Ctrl+C`/`Ctrl+V`
  stay the shell's SIGINT and literal-next, which is exactly why the guide shifts the
  clipboard up onto `Ctrl+Shift` (design §11 "mac · linux"). **Still open - the rest of the
  guide's Linux column.** It maps most chords to bare `Ctrl` (`Ctrl K` palette, `Ctrl B`
  sidebar, `Ctrl F` find, `Ctrl Q` quit, `Ctrl 1…9` tabs), each of which shadows a key
  Skelly's target audience uses constantly - `Ctrl+K` kill-line, `Ctrl+B` page-up / the tmux
  prefix, `Ctrl+F` page-forward, `Ctrl+Q` XON, and `Ctrl+A` is already Skelly's own leader.
  Adopting that column wholesale would break vim/neovim in the pane, so it is not a call to
  make as a side effect of a clipboard fix: it needs the `[keys]` registry (Hard rule 1 -
  every binding a config key) so the defaults are overridable, and a decision on whether
  Linux gets bare `Ctrl` at all or stays on `Ctrl+Shift`. Only the unambiguous,
  conflict-free half - the clipboard, which no TUI can receive anyway since `Ctrl+Shift+letter`
  has no distinct legacy encoding - is implemented now.

- 2026-08-06 - **Scrubbing the timeline restores the working tree, and both git surfaces are
  live while open.** Two reported bugs, one root cause each. **(1) The diff dock was a
  snapshot, not a feed**: it only loaded on open and on a repo change, so edits made while it
  was up never showed. The background git poll now refreshes the open dock from the status it
  already reads, at a live cadence (600ms while a git surface is open, 4s idle), keeping the
  selection on its *path* and the diff at its scroll position so a refresh never moves the
  reader. A generation stamp drops a poll that started before a staging/commit, so an
  in-flight cycle cannot paint stale data over what the user just did. **(2) Selecting a
  timeline moment did nothing**: only commits were restorable, so in a session without one
  every event resolved to the same launch SHA and was "now" by construction - and edits after
  the first to a given file were not even recorded. Every moment now carries a working-tree
  **snapshot** (a tree in a Skelly-owned object store, never the user's `.git`), edit
  detection tracks each file's line counts rather than just which paths are dirty, and
  selecting a moment - by `⌥⌘←/→`, arrows, or **clicking a row** (design §10.7 "click any
  entry", previously unimplemented) - restores those files. `⌥⌘0`, Esc, a cross-repo `cd`,
  and quitting all return to now, restoring the live state the rewind parked. `[session]
  shadow_worktree` now gates rewind: `false` means the timeline is a log Skelly will not act
  on. See ADR-0008 for the mechanism and what it supersedes in ADR-0007._

- 2026-07-29 - **A pane's repo/cwd context follows its foreground job, falling back to its shell;
  every selected shell launches as a login shell.** Agents can enter a linked git worktree in their
  own process while the parent shell remains in the primary checkout. Skelly now polls the PTY's
  foreground process-group leader for cwd in that case, so diff, timeline recording/rewind, tab
  titles, persisted cwd, and split inheritance stay scoped to that exact worktree; an idle pane
  still follows the shell and ordinary `cd`. This refines the 2026-07-13 shell-cwd decision. The
  `[shell] program` key is a shell executable (the picker offers zsh/bash/fish), so configured
  shells now receive `-l` too; previously only the empty/default `$SHELL` path was a login shell,
  which made the picker's default `program = "zsh"` skip the login profile and lose PATH in every
  new pane. Diff wheel/trackpad input over the right dock also scrolls the selected file (keyboard
  PageUp/PageDown remains available when the dock is focused).

- 2026-07-25 - **`⇧↵` (and `⌥↵`) send the meta-prefixed carriage return `ESC CR` when the Kitty
  protocol is off.** The guide is silent on terminal key encoding, so decided here. Legacy xterm
  has no parameterized form for `Enter`, so Skelly was sending a bare `CR` for `⇧↵` - dropping the
  modifier and submitting the line in the TUIs that use `⇧↵` to insert a newline. Measured: those
  TUIs (Claude Code among them) never negotiate the Kitty protocol, so the `CSI 13;2u` path added
  with Kitty support never applies to them; what they read is `ESC CR`, the sequence they ask users
  to bind `⇧↵` to in terminals without Kitty support (the same binding Ghostty / iTerm2 / WezTerm
  ship natively). `ESC CR` is inert in shell line editors (zsh / readline leave the buffer untouched
  and execute nothing), so unmodified `Enter` still submits everywhere. `⌃↵` has no legacy encoding
  and `⌘` stays an application modifier, so both still submit.

- 2026-07-14 - **Standard terminal cursor shortcuts take precedence over horizontal pane-arrow
  navigation.** `⌥←/→` move by word (Meta-B/F) and `⌘←/→` move to start/end of line (Ctrl-A/E),
  matching native terminal conventions without shell-specific setup. This supersedes the
  generated guide's plain `⌥arrows` pane-focus binding for left/right; pane focus remains on
  `⌥H/J/K/L`, the configurable tmux-style leader, the command palette, and `⌥↑/↓`. The modified
  pane arrows (`⌃⌥arrows` resize and `⇧⌥arrows` swap) are unchanged.

- 2026-07-13 - **Session timeline + status branch/dirty are per-repo, following the active tab
  (resolves the deferred 10-12 follow-ups).** Event logs are keyed by **repo root**, not tab: an
  edit is a working-tree change, so tabs sharing a repo share one history and a tab that `cd`s
  across a repo boundary shows the other repo's timeline. The background git poll now watches
  **every open tab's repo** (all pane cwds, off the UI thread) and records edits into each repo's
  log (**decision: all tabs record always**, not just the active one). The dock renders the active
  repo's log; rewind scopes to the active repo and **returns to now on a tab switch / cross-repo
  `cd`** (**decision: one shadow worktree at a time**, HEAD/refs still untouched - Hard rule 3).
  Status-line branch + dirty are a single projection of the active repo's polled status
  (`sync_active_status`), ending the three-writer conflict, so they always match the shown cwd. The
  per-repo "session started" anchor is lazy (a repo first seen mid-session anchors at its then-HEAD,
  labelled at first-sight elapsed). `Terminal::shell_pid()` now returns `None` after the shell
  exits, so a reused pid never mis-scopes a pane's cwd. _Open follow-up: per-tab **persistent**
  rewind (leaving several tabs rewound at once) is intentionally out - switching returns to now._

- 2026-07-13 - **Per-pane cwd via OS process introspection (resolves the tab-title / status-line
  cwd blocker); GUI-launch shell fixes; empty-state fades on first keystroke.** Each pane's live
  working directory is now read from its shell process on a 600ms throttle (`/proc/<pid>/cwd` on
  Linux, `lsof` on macOS) rather than OSC-7 shell integration - so it needs no user shell config
  and tracks `cd` for any shell. This lights up `tabs.title = cwd` (an idle tab is titled by its
  focused pane's directory basename, not `Tab N`; a running command still wins) and the live
  status-line cwd. The shell is now spawned as a **login shell** (so it sources the user's profile
  and inherits the full `PATH` - a GUI-launched app otherwise only has launchd's minimal `PATH`)
  and opens in `$HOME` when the launch cwd is `/` (Finder/Spotlight/curl-install). **Empty state:**
  kept the guide's live prompt, but the mark + hint chips now **fade out over ~500ms the moment the
  user starts typing** (was: instant clear on first command / §10.2 "chips fade the first time the
  user runs a command") - the fade is the visible hand-off from pristine to live. The **git diff
  dock now follows the active tab** (§10.4 "Scoped to the active tab's repo"): it scopes to the
  focused pane's cwd and re-refreshes on a tab switch or `cd` into another repo (skipped while
  rewound, Hard rule 3). The cwd read runs **off the UI thread** (a poll thread posts results via
  `Wakeup::CwdPoll`) so a slow `lsof` never stalls a repaint, and `[tabs] title` / `follow_cwd` are
  now honored (Hard rule 1). Still a follow-up (deferred to the release after next): the
  **status-line branch/dirty** and the **session timeline** (its recorded edit history) key off the
  process cwd - per-repo git status + timeline history need their own design pass - and a dead
  `shell_pid` is not cleared, so a reused pid could momentarily mis-scope a pane's cwd.

- 2026-07-13 - **Motion polish scoped to the caret blink; panel slides deferred (§06).** Added the
  §06 caret blink: the focused caret blinks on a 530ms half-cycle **only when the running program
  requests a blinking cursor** (`DECSCUSR`; vim's steady normal-mode cursor never blinks), reusing
  the `WaitUntil` deadline path (edge-triggered, resets on keypress - no idle busy-loop). Decided
  NOT to add the tab-switch crossfade / pane split-close / dock-sidebar slide animations: they add
  latency and risk the input snappiness a vim workflow prioritizes (the perf work above cut a frame
  of latency), and a transient animation can't be verified headlessly. The `motion.rs` infra +
  `OverlayAnim` settle pattern remain (used by the palette + confirm modal) if a specific slide is
  requested later.

- 2026-07-13 - **Settings audit: which controls apply, and which await features.** Every control
  round-trips its config key (Hard rule 1). Applied live: `appearance.theme` / `font_size` /
  `line_height` / `show_status_line`, `sidebar.mode` / `width` / `show_pinned`, `appearance.cursor`
  (default cursor shape via alacritty's `default_cursor_style`), `appearance.bold_is_bright`,
  `panes.max`, `shell.program` (new panes), `panes.split_inherits_cwd` (a split's new pane opens
  in the source pane's cwd - see "Split cwd inheritance" below). Still inert - persisted but
  pending the underlying capability, NOT a regression: `appearance.opacity` / `bg_blur` (need a
  transparent window + macOS `NSVisualEffectView` compositing - deferred, can't be visually
  verified headless), `appearance.ligatures` (cosmic-text 0.19 has no clean per-run ligature
  toggle), `tabs.title` / `follow_cwd`,
  `session.persist` (now live - see "Session persistence"
  below) / `timeline` / `shadow_worktree`, `git.diff_view = "split"` (side-by-side diff renderer is a
  follow-up). These stay in the UI so the preference is saved for when the feature lands.

- 2026-07-13 - **Hover tooltips (§09 primitive).** The guide's tooltip primitive is built and
  applied to the icon-only chrome, where a label isn't otherwise visible: the utility-bar icons
  (⚙ Settings ⌘, / ◐ Toggle theme / ⟲ Session timeline ⇧⌘H / ⑂ Git diff ⇧⌘G), the command well
  (Search or run ⌘K), the workspace chips (their name / New workspace), the slim rail's numbered
  tabs, and pinned icon tiles (the tab title). A tooltip reveals after a 450ms hover rest (the
  loop sleeps to the reveal via `WaitUntil`) and hides the moment the pointer moves off; it reuses
  the overlay card at the lowest priority and never captures input. Full-panel list tabs already
  show their titles, so they get no tooltip. Decided: tooltips attach to the obviously-icon-only
  affordances (not a guess - completing the defined primitive where a name is otherwise hidden).
- 2026-07-13 - **Sidebar drag-resize + snap-to-rail (§12 "Sidebar collapsed").** The full sidebar
  panel's right edge is now draggable (a 5px grab zone + `EwResize` cursor, mirroring the dock
  resize), applying the guide's snap thresholds live: dragging to >=180 logical keeps the full
  panel at that width (<=360), 90-180 snaps to the slim rail (Autohide), and <90 hides it (`⌘B`
  restores). The width/mode persist once on release (Hard rule 1; per-frame writes avoided). A new
  drag only starts from the full panel (the rail widens via `⇧⌘B`), but a single continuous drag
  crosses all thresholds both ways. The `[sidebar] width` valid range is tightened to the guide's
  **180-360** (config validation + the settings slider), since below 180 is the rail mode, not a
  narrow panel.
- 2026-07-13 - **Transient toasts (§09 primitive / §12 flows).** The guide's toast primitive (a
  bottom-anchored `bg.elevated` card - status dot + message) is built and auto-dismisses after
  4s (the loop sleeps to the deadline via `ControlFlow::WaitUntil`, so it costs nothing idle).
  Two triggers wired: (1) **pane cap** - a split at the 8-pane limit was a *silent* no-op; it now
  shows "Pane limit reached (8 max)" (design §12 flow 1). (2) **commit success** - an accent/green
  `Success` toast "Committed <sha>" (design §12 flow 3), complementing the git dock's existing
  inline `⌘U` Undo affordance (soft reset), which stays the Undo entry point. Non-modal: the toast
  reuses the overlay card at the lowest priority and never captures input. An action-bearing toast
  (a clickable Undo on the card itself) is a later addition; today Undo lives on the dock.
- 2026-07-13 - **Right-click tab action menu (§08).** The guide's "Right-click any tab for the
  full action menu" is built: right-clicking a sidebar tab focuses it and opens an anchored menu
  (reusing the shared overlay card - `bg.elevated` + shadow + `border.strong` ring), with
  keyboard (↑/↓/↵/esc) + mouse (hover/click, click-away dismiss) drive. Items: Pin/Unpin (⇧⌘P),
  Rename… (F2), Duplicate (new tab inheriting the group + name), New group (⇧⌘N), Move to
  "<group>" per other group, Remove from group (when grouped), and Close (⌘W, danger color =
  `diff.del` #F38BA8, matching the mockup). Decided: the mockup's "Move to group ›" **submenu** is
  realized as flat rows (the overlay slot is a single card; a nested submenu card is a later
  refinement) - this keeps the full move-into-existing-group behavior without a second overlay.
- 2026-07-13 - **Collapsible tab groups (§08 #5) + `⇧⌘N` fix.** Real named, collapsible groups
  now exist (was: a single decorative "repo · branch" header, and `⇧⌘N` wrongly created a
  workspace). Model: each workspace owns `Vec<TabGroup>`; each tab carries `group: Option<usize>`.
  `⇧⌘N` creates a group from the active tab (named after its repo·branch context, e.g.
  `skelly · main`, or `Group N`) - the guide's `⇧⌘N New group`, not a workspace (the guide has
  no new-workspace key; the `+` chip still makes those). The sidebar renders ungrouped tabs first,
  then each group as a header (▾/▸ chevron + mono name + member count); clicking a header
  collapses/expands it (members hide but their shells keep running). `⌘1…9` now jumps to the nth
  tab **in the active group** (guide §11), and closing a tab prunes any emptied group. Decided:
  the grouped list is not overflow-windowed (organization implies modest counts); the flat
  no-groups path keeps the exact §12 windowing. Groups are per-workspace (stashed on switch).
  Still deferred (needs a context menu / cross-group drag, no guide keybinding): right-click
  "Move to group" and dragging a tab between groups; drag-reorder today reorders the flat list.
- 2026-07-13 - **Palette `⌘↵` run in new pane (§10.8/§11).** The palette footer now shows
  `⌘↵ run in new pane` in files mode, and `⌘↵` on a file entry splits a fresh pane (Dir::Right,
  respecting the 8-pane cap) before typing the path there, so the command runs in a new pane
  rather than the focused one; plain `↵` still types into the focused pane. This was the last
  deferred §11 binding (previously left because the palette runs app actions, not shell
  commands - the file-entry path gives it a clean, faithful mapping).
- 2026-07-13 - **Sidebar deferred interactions built: drag-reorder tabs + rail hover-to-expand
  (§08).** (a) A sidebar tab can be **dragged to reorder** it - press a tab, drag over another,
  and the list reorders live (the dragged tab stays active); release ends the drag. (b) The
  guide's §08 rail spec ("56px · hover to expand") is now real: hovering the slim icon rail
  **expands it to the full panel as an overlay** and the pointer leaving collapses it. Decided
  overlay, not push: the pane viewport keeps the rail *footprint* (56px) while expanded, so the
  terminal never reflows on hover - only the paint/hit width grows to the full panel (opaque
  `bg.sidebar` fill occludes the panes beneath). The transient expand is pointer state, not a
  config key (Hard rule 1 unaffected); the persisted mode is still just Fixed/Autohide/Hidden.
- 2026-07-13 - **§11 keybindings implemented end-to-end** (feature-completeness pass). Every §11
  chord now works: pane nav on `⌥arrows` (focus) / `⌃⌥arrows` (resize) / `⌥⇧arrows` (swap - new
  `PaneTree::swap`), `⌥Space` cycle-layout (new `PaneTree::cycle_layout` - even cols/rows/main-
  vertical), the tmux **leader** (`[panes] leader`, default `ctrl+a`, previously inert), timeline
  `⌥⌘←/→/0` now global (open the dock so the rewind is visible), terminal `⌘=/-/0` **live font
  size** (new `Renderer::set_font_size`) + `⌘L` clear scrollback, tab `⇧⌘N` new group / `F2` rename
  (inline, `Tab.custom_title`) / `⇧⌘T` reopen (closed-title stack), `⌘/` **cheatsheet** overlay, and
  `⌘F` **find in scrollback** (alacritty `RegexSearch` + `scroll_to_point`, accent-highlighted, a
  bottom find bar). **`⌘↵` run-in-new-pane DEFERRED:** Skelly's palette runs app actions, not shell
  commands, so "run in new pane" has no clean mapping - it needs a shell-command palette mode
  (separate feature), and inventing a bogus behavior would violate Hard rule 5.
- 2026-07-13 - **§10.4 status line COMPLETE - editor MODE + FILETYPE, both from real signals.**
  The guide's §10.4 status line is `cwd · ⑂ branch · MODE · filetype · ●+A −R · shell … Ln, Col`;
  Skelly now shows every segment, each from a real signal (never fabricated):
  - **MODE** (NORMAL/INSERT/REPLACE): modal editors set the terminal cursor shape per mode via
    `DECSCUSR` (block/bar/underline), which alacritty parses - `Terminal::cursor_shape()` +
    `editor_mode(job, shape)`, gated on a known modal-editor foreground process (so a shell's block
    cursor never reads as "NORMAL").
  - **FILETYPE** (rust, python, …): editors name the open file in the OS window title (`OSC 0/2`,
    e.g. `main.rs (…) - NVIM`), which Skelly captured by replacing `VoidListener` with a
    `TitleListener` (`Terminal::title()`); `editor_filetype(job, title)` parses the title for a
    `name.ext` with a known code extension - the editor's ACTUAL file, gated on a modal editor, so
    an unrelated title never shows a bogus filetype. (Config-dependent: the editor must set a title
    with the filename; absent otherwise - honest, not faked.)
  This settles the earlier "filetype needs editor RPC" note: the title is a real, sufficient signal
  for the common case, so no fabrication and no RPC dependency.
- 2026-07-13 - **First-run onboarding (§10.1) BUILT** (was: deferred as a schema+flow slice).
  Shown once on a fresh install (no config file). New `[shell] program` config key (empty = login
  shell) backs the shell picker 1:1 (Hard rule 1); `skelly-term::spawn_shell` honors it;
  `Config::is_first_run()` detects the fresh install. New `ChromeQuad::diamond` + `logo_chrome_quads`
  let the overlay path draw the vertebra mark. The theme picker shows only the two real Ossein
  themes - the guide's third `kana / + 8 presets` card is omitted, not fabricated (Hard rule 5).
  Skip = defaults, Start = apply picks; both write config + respawn the first pane under the chosen
  shell; theme selection previews live via `apply_theme`. Modal bg uses `bg.elevated` (the shared
  overlay-card surface) rather than the mockup's one-off `#232338`.
- 2026-07-13 - **Accent tints composite in sRGB space (§03 `accent.subtle`).** The guide's CSS
  `rgba()` tints (selected-row / active-chip / active-tab / diff washes) composite in **sRGB
  (gamma)** space, but the GPU alpha-blends chrome quads in **linear** space, which over a dark
  surface read noticeably brighter/more saturated than the guide. Decision: chrome tints on a
  known solid background pre-composite on the CPU (`Srgb::over` / `Theme::accent_subtle_on`,
  §03 alpha 0.14 dark / 0.12 light) and fill **opaque**, exactly matching the guide. Applied to
  the workspace chips, active-tab pill, palette selected-row, settings nav/control rows, timeline
  selected row, and the git-dock selection + diff-line washes (all over their `bg.base`/`bg.sidebar`/
  `bg.elevated` backing). `Rgba::to_srgb` recovers `bg.base`'s hex as a composite base. Terminal
  selection keeps GPU alpha (dynamic per-cell background).
- 2026-07-13 - **Pinned-tab grid (§08 #4) + `⇧⌘P`.** Tabs split into the unpinned list + a pinned
  3-up capsule grid (glyph = title's first letter); pin/unpin via the palette "Pin / unpin tab"
  command and `⇧⌘P` (the guide's binding). Grid inset corrected to the sidebar's 13px content
  inset, `gap:6px`, `radius:8px` per the guide markup.
- 2026-07-13 - **Palette footer + empty-state chips.** Palette footer uses key glyphs
  (`↕ navigate  ⏎ run`) with `esc close` right-anchored (§10.8); the "run in new pane" hint is
  omitted (unimplemented, not fabricated). Empty-state hint chips match §10.2 verbatim -
  `⌘K commands · ⌥| split right · ⇧⌘G git diff · ⌘, settings` as capsule pills that flex-wrap
  (was: palette / new tab / split as rounded rects).
- 2026-07-13 - **Tab prompt glyph + running dot (§09/§10.3).** Each sidebar tab now shows a `❯`
  shell-prompt glyph before its label, or a green `●` running dot when the tab has a live
  foreground job (real - from `Terminal::foreground_job_pid`, one flag per tab via the new
  `View.tab_running`). **Token decision:** the guide colors the inactive `❯` with a bright
  non-`§03` color that even varies (teal `#94E2D5` in §09, pink `#F5C2E7` in §10.3); rather than
  cross into a raw/ANSI colour (Hard rule 2), the `❯` is normalized to `accent` for all tabs -
  which matches the active state + the shell prompt in the pane. The dot uses `diff.add` (the
  guide's `#A6E3A1` green). A fixed prompt slot keeps labels aligned whether a tab shows the
  glyph or the dot. The per-tab colour variety (each tab its own hue) is a decorative flourish
  left out (needs a per-tab colour feature).

- 2026-07-13 - **Sidebar group header (§08 #5): the "repo · branch" context.** The guide's
  "SKELLY · MAIN" header above the tab list is real data, not a fabricated group: it renders the
  active repo's `name · branch` (from the cached status context - the cwd basename + the git
  branch), uppercase in `fg.faint` micro, and only inside a git repo (else no header). It sits as
  a `RowKind::Group` row between the command well and the tabs, shifting the tab flow down. This
  is the section-header half of §08 #5; the collapsible-groups *interaction* (collapse/expand,
  multiple named groups, drag-between) is the deferred real feature. With this + the workspace
  chips, the sidebar now reads top-to-bottom exactly like the guide: control strip -> chips ->
  command input -> group header -> tabs -> new tab -> utility bar. Only the pinned grid (#4)
  remains, and it is empty by default (nothing pinned) so it adds no default chrome.

- 2026-07-13 - **Workspace switcher (§08 #2), built as a real feature.** The sidebar now shows
  the `P W +` chips - not fabricated UI, a genuine workspaces feature (Hard rule 5). A `Workspace`
  is a named, isolated tab set; the active one's tabs live in `App.tabs`/`active`, the others are
  stashed (their shells keep running) and swapped in on switch, so the whole existing tab code is
  unchanged (low-churn). Clicking a chip switches; the `+` adds one (first two named
  Personal/Work -> chips P/W, then "Space N"). The chip is the name's first letter (accent-filled +
  bordered when active, else `bg.surface`). `sidebar::View` now bundles the sidebar inputs
  (tab list + chips + rail + control-strip inset) so `build`/`hit` share one shape as the sidebar
  grows (pinned grid + groups next). **Deferred (real follow-ups, not fabrication):** per-workspace
  cwd + theme isolation (today a workspace isolates its *tabs* only); Mod+1…9 switching (chip
  clicks work now); renaming; persistence across restarts.

- 2026-07-13 - **Command palette: mode prefixes + surfaced tabs (§10.8).** The palette's query
  now takes a leading mode prefix: `>` = commands only, `?` = the keybinding help (the command
  list as a reference), `/` = file search (deferred - shows a "coming soon" hint), and **no
  prefix = the universal mode** that lists commands *and* surfaces the open tabs under a "Tabs"
  group (each runs `Action::GotoTab`). Themes were already commands, so "surface themes" needed
  no new entries. The input renders the mode's prompt glyph + the term (query minus the prefix).
  **Interpretation decisions:** (a) the guide's "plain text searches scrollback" is read as the
  *universal* command/tab/theme browse (scrollback search is a separate feature - it needs
  scrollback access + result navigation - deferred); (b) `/` file search is deferred (needs a
  filesystem lister + a defined action, e.g. insert-path); (c) tabs are surfaced by their current
  titles ("Tab N" today; per-tab cwd titling is the blocked feature). The palette result model
  moved from a static `COMMANDS`-index list to a dynamic `Row`/`Entry` list so tabs (and later
  files) compose in.

- 2026-07-13 - **Settings view: real §09 widgets (§10.9).** The settings controls now render the
  guide's actual widgets instead of the placeholder `‹ value ›` text: `Kind::Toggle` -> a 38x22
  toggle switch (accent on / border off, sprung knob), `Kind::Choice` -> a segmented control
  (`bg.inset` container, selected segment `bg.elevated`), `Kind::Range` -> a slider (6px
  `border.subtle` track, `accent` fill, `fg.primary` knob, mono `accent` value readout). CTRL_ROW_H
  30 -> 40 to seat them. **Kept keyboard-driven:** `←/→` still drive edits and the focused row's
  `accent.subtle` fill is the focus cue - mouse hit-testing on the widgets is a deliberate
  follow-up (the widgets are the visual layer; the control model is unchanged, so the round-trip
  contract + Hard rule 1 hold). **Substitutions (not fabrication):** every `Choice` renders as a
  segmented control (all our choices are <=3 options), not the guide's `Select` dropdown or 4-up
  theme *cards* - cards need per-theme swatch colors, a data addition, deferred. The toggle
  knob-on reads `bg.base`; `bg.inset` stands in as the `Srgb` near-black (bg.base is stored linear
  `Rgba`). settings_capture mirrors all three widgets for verification.

- 2026-07-13 - **Command palette: per-command icons + category grouping (§10.8).** The palette
  now renders the guide's grouped list: each command carries a §07 reference-glyph `icon` (drawn
  left of the label, `accent` when selected else `fg.muted`) and a `category`; a small uppercase
  `fg.faint` header (FontRole::Micro) precedes each group. **Ordering decision:** the result list
  is now returned in `COMMANDS` (category) order rather than fuzzy-**score** order, because the
  §10.8 layout is a grouped browse - score-sorting would let a command jump out of its category
  and scatter the headers. Fuzzy matching still *filters* which commands show and *highlights*
  matched chars in accent; only the global relevance ranking is dropped in favour of stable
  grouping. Icons are the same unicode glyphs the guide's mockups use (no bespoke vector icon
  subsystem yet); all verified to render via cosmic-text font fallback (▯▭⤢⊞▤←↓↑→‹›±✕⟲◐⚙⏻).
  Still deferred: the palette mode prefixes (`>`/`/`/`?`) and surfacing tabs/themes/files, which
  need real input-parsing + data sources.

- 2026-07-13 - **Design-fidelity: pixel audit of the sidebar tab item against §09.** A close
  read of the guide (browser + HTML source) against the built sidebar found the active-tab
  styling had drifted from the authoritative §09 "Sidebar tab item" component. Corrected to
  match it exactly: tab **height 30** (was 28); the active **indicator bar is a 3x14 rounded
  `accent` bar seated inside the pill's left padding** (was a full-height 2px rule at the sidebar
  edge); the active pill gains a **1px `accent`@0.28 border** around its `accent`@0.14 fill (drawn
  as a 0.28 rounded rect with the interior reset to `bg.sidebar` before the 0.14 fill, so the edge
  reads stronger than the fill - translucent-over-translucent would only add up); tab labels inset
  past the bar + gap so active and inactive align. **Deferred** (not fabricated): the per-tab `❯`
  prompt glyph the component shows uses a teal `#94E2D5` that is **not** a §03 semantic UI token
  (the table has only accent + status.success/warning/danger/info), so adding it would violate
  Hard rule 2; it also pairs with the blocked content-titling. Left until a teal token is defined
  or titling lands.

- 2026-07-13 - **Sidebar apparatus + per-pane status line (design-fidelity slices 12-14, §08
  anatomy #3, #7, #9).** Several of the guide's window-anatomy pieces were still missing;
  decided how each maps to real Skelly capabilities rather than fabricated UI (Hard rule 5):
  (0) the **command input** (§08 #3, the "Search or run…" well at the sidebar top) is an
  *affordance that opens the existing centered palette overlay* on click (matching the guide's
  "opens the command palette. Focus with Mod+K") - NOT a separate inline text input; it replaces
  the earlier non-guide "SKELLY" text header, and resolves the canonical `bg.surface` token
  (which equals the mockup's `#313244` exactly) with a `border.subtle` ring. In the 56px rail it
  collapses to a centered `⌕` button. (a) the **utility bar** (§08 #7 - the ⚙ ◐ ⟲ ⑂ footer) is a
  *second entry point* to existing commands,
  not new behavior - ⚙ opens settings, ◐ toggles Ossein Dark<->Light, ⟲ toggles the timeline
  dock, ⑂ toggles the git dock. Rendered as the same unicode glyphs the mockup itself uses (no
  bespoke icon subsystem yet), left-clustered per the guide (`padding:0 15px; gap:16px`), full
  panel only - the 56px rail has no room, so it omits the bar (actions stay reachable via keys /
  palette). (b) the **per-pane status line** (§08 #9) shows the data Skelly actually has -
  `cwd · ⑂ branch · shell … Ln, Col`; the guide's editor `mode` (NORMAL/INSERT) + `filetype`
  segments are omitted, not faked, until shell/editor integration exists, and `shell` fills the
  slot they'd occupy. It resolves the canonical `bg.inset`/`Mono` tokens, not the mockup's
  one-off inline `#1A1826`/10.5px (Hard rule 2). Still deferred as genuinely blocked on absent
  features (would be fabrication): the workspace switcher (#2), pinned grid (#4), collapsible
  groups (#5), per-tab cwd titling, and editor mode/filetype - each needs a real feature first.
  (c) the **macOS control strip** (§08 #1, slice 15) is now built: the window uses a
  transparent, full-size-content-view title bar with the title hidden and the traffic-light
  buttons kept visible + functional (the standard native-terminal look, same as Alacritty/
  WezTerm), and app content reserves a 38px `TITLE_STRIP` band at the top (`content_top`, macOS
  only). **CORRECTED 2026-07-13:** the strip is a SIDEBAR concern, not full-width. The guide's
  content zone (panes) is a *sibling* of the sidebar that fills to the window top with just its
  own padding; only the sidebar holds the control strip (top-left, where the lights sit). The
  first cut wrongly reserved `content_top` on the pane viewport + docks too, which created a
  tall empty band across the top (user-reported). Fixed: `viewport_rect` + both docks fill to
  the top; only the sidebar reserves the strip - and it does so as a `top_inset` on its *content*
  while its bg fills the whole column (so the lights sit on the sidebar bg, per the guide).
  Settings keeps its own 38px title strip. The OS-drawn lights still can't appear in captures,
  but the reservation (panes to the top, sidebar strip) is now capture-verified. Linux keeps
  native decorations for v1 (`content_top` = 0); the guide's Linux top-right CSD is a follow-up.

- 2026-07-12 - **Design-fidelity: rounded corners + drop shadows (campaign slice 2).**
  The guide renders every chrome surface as a rounded, shadowed card, but the two
  surface *kinds* are treated differently (mockup §07 hero vs the palette/modal
  frames), so decided here how each maps to the renderer: (a) **floating overlays** -
  the command palette and the process-close confirm modal - are centered *cards*: they
  get rounded `lg` (10px) corners, a soft `e4` drop shadow, a 1px rounded `border.strong`
  ring, and rounded `md` (8px) `accent.subtle` selected-row pills (guide's rounded list
  rows). (b) **Right docks** (git diff, timeline) are **flush slide-overs**, not floating
  cards: they stay pinned to the right/top/bottom window edges with **square** corners
  (matching the §07 hero, where the dock is `right:0; top:0; bottom:0` with a thin left
  divider + a `transparent->surface` handle gradient), and get a soft shadow cast
  **leftward onto the terminal** from their left edge - the "slides over the terminal"
  depth - implemented as a short quadratic-falloff gradient strip, not the box `e*`
  shadow (which would need an opaque full-dock fill; the dock is a composite of
  sub-surfaces, not one flat `bg.surface`). Renderer mechanism: the shared instanced quad
  gained a `[radius, blur]` param driving an SDF rounded-box + soft-shadow in the shader,
  with a zero-param flat fast-path so every existing sharp fill (cells, dividers, cursor,
  sidebar, settings, dock rows) is byte-identical. The full-window **settings** view is
  *not* a floating card (it fills the content area, Hard rule 4) - its inner control
  cards/rows are a later slice. On dark themes a black shadow over the near-black terminal
  is honestly faint; the 1px divider carries dock separation there and the shadow reads on
  light. Deferred: proportional chrome (slice 3), the vertebra logo (slice 4), motion
  (slice 5), tooltip/chip `e2`/`e1` elevation, and routing `bg.surface`/`bg.inset` per
  dock sub-region.
- 2026-07-12 - **Empty state + never-quit close cascade (M5 edge states "Close last
  pane" + guide §10.2).** Two settled behaviors. **(1) Close cascade:** closing the only
  pane in a tab (`⌥w`) closes the whole tab; closing the only tab does **not** quit the app
  - it resets that tab to a fresh, pristine one (the old tab drops, so its shells are
  killed) and shows the empty state. So the window always holds >=1 tab. **(2) Empty
  state:** a fresh tab (no command run yet, single pane) paints a faint `skelly` wordmark +
  three hint chips (`⌘K palette`, `⌘T new tab`, `⌥| split`, each a subtle `bg.elevated`
  pill) centered over its blank terminal, in UI tokens (Hard rule 2). It shows on launch
  and on every new/reset tab, and clears the first time the user runs a command (submits
  with Enter) or splits - a per-tab `activated` flag. Decided here (the guide's §10.2 is a
  static mockup): the mark is a **wordmark** (the bespoke big-logo waits on the fixed-metric
  cell renderer, like the other Nerd-glyph placeholders); the content is **baked into the
  pane grid** rather than a separate render layer (a fresh grid is blank, so it rides the
  existing pane text + background passes with no new render path); and the clear is an
  **instant hide, not an animated fade** (no animation loop yet - a follow-up). The chips'
  keys use this app's real chords (`⌥|` split, not the guide's leader). _(was: the guide
  specifies the empty state + close-last-pane/tab edge cases but not the mechanism, the
  freshness trigger, or how they map onto this app's tab/pane model.)_
- 2026-07-12 - **Shell-exit overlay (M5 edge state "Shell exits / crashes").** When a
  pane's shell ends (`exit`, Ctrl-D, a kill, or a crash), the pane does **not** silently
  die: `skelly-term` reports the exit (its reader thread reaps the child and records an
  `ExitStatus`; the `Terminal` also holds a `clone_killer()` so drop kills the shell and
  the thread reaps it - fixing a latent leak). The renderer draws a translucent `bg.base`
  scrim (72% alpha) over the pane's **preserved** grid - the scrollback stays faintly
  visible - plus a centered message: `shell exited` / the exit code (green) or signal
  (red) / a `↵ restart   ⌥w close` hint (accent chords, `fg.muted` words), drawn as a
  layer above the terminal text but beneath every dock/overlay (Hard rule 4). Decided here
  (the guide's §12 line leaves the keys/mechanism implied): **`↵` restarts** the shell in
  place (drop the exited terminal, `sync_layout` respawns a fresh one for the same
  still-in-tree pane; scrollback makes way for a new prompt), and while a focused pane is
  dead it swallows all other input; **close is `⌥w`** (this app's pane-close chord - the
  design's `⌘W` is tab-close here, per the 2026-07-11 pane-keybindings decision). A lone
  exited shell shows the overlay rather than quitting the app (the "close last pane ->
  empty state" behavior is its own M5 slice). Fork-on-edit / editable rewind stays out of
  scope. _(was: the guide specifies the edge state but not the restart/close keys or the
  read-only mechanism for this app's tab/pane model.)_
- 2026-07-12 - **Session timeline + non-destructive rewind (v1 scope).** The three
  "Confirm first" timeline questions are settled for v1: **(1) what the timeline
  records** - an in-session **event log** Skelly records itself: a System event at
  session start, and the Human git events it witnesses through the diff dock
  (commits, and stage / unstage / stage-all). Each event may carry a **restore
  target** (a commit SHA); only commit events are restorable, because the
  non-destructive mechanism can only check out a real git object. The model has an
  `Agent` actor and a `Timeline::record` API so agent events slot in later, but the
  transport (how external AI actions arrive) is the still-open AI-actions contract -
  a future additive hook, not a shell heuristic. **(2) rewind + edit** - v1 rewind
  is **read-only inspection**: selecting a restorable event runs `git worktree add
  --detach <sha>` into a Skelly-owned shadow worktree (a temp dir), so HEAD, the
  branch, and every ref are untouched (Hard rule 3, adversarially tested); the dock
  shows "viewing state at <event>" and the past state's files; Skelly never
  auto-forks or repoints panes. `⌥⌘0` / "Return to now" runs `git worktree remove
  --force` and snaps back to HEAD. Fork-on-edit is deferred. **(3) persist scope** -
  **layout only** (restore tabs + pinned on launch), never re-run processes, per the
  guide's `[session] persist` comment; the launch-restore implementation is a
  separate follow-up. The timeline opens as a right dock with `⇧⌘H` (Hard rule 4 -
  mutually exclusive with the git dock, only one right-dock surface at a time);
  `↑/↓` select an event, `⌥⌘←`/`⌥⌘→` step, `⌥⌘0` return to now, `Esc` closes. _(was:
  the timeline AI-actions contract, rewind+edit, and persist-scope open questions.)_
- 2026-07-12 - **Git diff dock (read-only) layout.** The dock opens on the right edge
  (`⇧⌘G`, `Esc` to close) as base chrome over the live terminal (Hard rule 4; the pane
  viewport insets to its left, like the sidebar insets from the left). Fixed at the
  guide's **420px** default; the resizable 360-560 range is a follow-up. At 420px the
  guide's wide side-by-side file-list + diff mockup (§10.6) does not fit, so the dock
  uses a **vertical stack**: a status bar (branch / ahead-behind / totals), the
  changed-file list, then the selected file's unified diff. `↑/↓` move between files,
  `PageUp/PageDown` scroll the diff. The wide side-by-side "full view" is deferred to a
  later slice. Diff colors use the new `diff.add` / `diff.del` / `diff.hunk` tokens
  (separate from the ANSI palette, Hard rule 2); add/del/hunk line backgrounds are drawn
  as translucent quads. Scoped to the repo of the **process cwd** for now (real per-pane
  cwd tracking is a follow-up, the same blocker as cwd-based tab titles). _(was: the
  guide leaves the narrow-dock layout unspecified.)_
- 2026-07-12 - **Settings view.** A full in-window view over `config.toml` (Hard rule
  4), opened with `⌘,` and dismissed with `Esc`, drawn over the still-running terminal
  (never a route; focus returns to the exact pane on close). Left category nav
  (Appearance, Sidebar, Tabs, Panes, Session, Git), right control list; keyboard-driven
  (`↑/↓` move control, `←/→` or Enter change value, `Tab` switch category). Every
  control maps to **exactly one** `config.toml` key (Hard rule 1); a test diffs the
  serialized config and asserts a single leaf - the control's declared key - changes.
  Edits persist immediately (`Config::save_default`, atomic temp-file rename) since the
  file is the source of truth, and apply live where cheap (theme repaints everything,
  including the open settings view itself; sidebar mode/width re-fit the shells);
  font / cursor / opacity persist and take effect on next launch (live font re-shaping
  is a follow-up). Rendered via a dedicated renderer pass (`Renderer::set_settings`):
  a `bg.elevated` content panel over a `bg.base` nav strip, a `border` divider, the
  active category's `accent` bar + `accent.subtle` fill, and the focused control's
  translucent `accent` highlight - all UI tokens (Hard rule 2), verified in both
  themes. Decided here (the guide is silent on these): the in-settings nav keys above;
  the nav categories are the config sections we actually have (the mockup's General /
  Keybindings / Shell & env / Advanced wait on config keys or the `[keys]` registry we
  do not have yet); the rich widgets (theme cards, sliders, toggles) are represented
  textually; category markers are alignment-safe ASCII glyphs until the fixed-metric
  cell renderer (M2c) can place Nerd-Font icons. Deferred: mouse hit-testing in
  settings, and a debounce on the per-edit file write.
- 2026-07-15 - **Split cwd inheritance (`[panes] split_inherits_cwd`).** Splitting a
  pane now opens the new pane in the source (focused) pane's current working directory
  instead of the default start dir, so `⌥|` / `⌥-` from a pane sitting in
  `~/Developer/foo` gives a second pane already there. Gated on the config key (default
  on); off falls back to the default start dir. Mechanism: the source pane's absolute cwd
  is read from the live cwd-poll cache just before the split (which moves focus to the new
  pane) and handed to `sync_layout`, which spawns exactly that pane's shell in it via
  `Terminal::spawn_shell_in`. Because it reuses the existing per-pane cwd poll, a split in
  the brief window before the first poll (or from a pane whose cwd is unknown) simply falls
  back to the default dir. Only splits inherit - a fresh tab / workspace still opens in the
  default start dir.
- 2026-07-15 - **Session persistence (launch-time layout restore).** Skelly now saves
  the full window layout on quit and restores it on the next launch, gated on
  `config.session.persist` (default on). Persisted (design/README.md persist scope:
  **layout only**, never re-run processes): every workspace (name + which was active),
  each workspace's tabs + collapsible groups, and per tab its pane tiling (splits,
  ratios, focus, zoom), pinned state, custom name, group membership, empty/activated
  flag, and each pane's last-known cwd. On launch each restored pane re-spawns a shell
  in its saved cwd (a vanished cwd falls back to the default start dir); the prior
  process is never resurrected. State lives in `$XDG_STATE_HOME/skelly/session.json`
  (fallback `~/.local/state/skelly/session.json`) - it is *state*, not config, so it
  stays out of `config.toml` (Hard rule 1). Writes are atomic (temp + rename); a
  corrupt or absent file is ignored (fresh launch). Mechanism: `skelly-pane` gained a
  serializable `PaneLayout` (`PaneTree::to_layout` / `from_layout`, ids reallocated on
  rebuild), `skelly-term` a `spawn_shell_in` cwd variant, and the binary a
  `session_state` module + `App::session_snapshot` / `restore_session` wired into
  winit's `exiting` (save) and `resumed` (restore). Deferred: saving on a crash (only
  a clean quit persists), scrollback contents, and any live/periodic autosave.
- 2026-07-12 - **Sidebar chrome (second half of "sidebar + tabs").** The persistent
  left dock now renders: a fixed-width panel (config `[sidebar] width`, default 240
  logical px) with a quiet brand header, the open-tab list, and a "+ New tab" action.
  The active tab is marked per the guide's "Sidebar tab item" component - an `accent`
  bar on its left edge plus an `accent.subtle` (accent at ~0.16 alpha) row fill - and a
  `border` divider runs down the right edge. The sidebar shares the app `bg.base` (no
  separate sidebar-surface token was invented; Hard rule 2), so it reads as quiet
  chrome. `⌘B` shows/hides it (the pane viewport insets by its width and the shells
  re-fit); clicking a tab switches to it, clicking "+ New tab" opens one. It draws as
  base chrome - a dedicated quad+text load-pass pair beneath the command-palette
  overlay (`Renderer::set_sidebar` / `SidebarView`), shared with the headless capture.
  Tabs are labeled by position (`Tab 1..`); cwd / command titling (`[tabs] title` /
  `follow_cwd`) needs shell-cwd tracking and is a later slice. Deferred: the `⇧⌘B` slim
  56px rail (config `mode` / `width < 180`), the pinned grid + `⇧⌘P`, collapsible
  groups, drag-reorder, and the footer action icons (`⚙ ◐ ⟲ ⑂`) - those wait on the
  settings / theme / timeline / git surfaces they trigger.
- 2026-07-12 - **Tab model (first half of "sidebar + tabs").** The window now holds
  multiple tabs, each an independent tiling workspace (its own pane tree + a live
  shell per pane + selection); switching a tab swaps the whole terminal workspace and
  background tabs keep their shells running. Keybindings follow the guide's Tab
  management table: `⌘T` new tab, `⌘W` close tab, `⌘1..9` jump to the nth tab, and the
  guide's `⌥⇧[` / `⌥⇧]` bracket chords to cycle prev/next. As with the other `⌘`
  bindings (`⌘K` / `⌘C` / `⌘V`), the command modifier is mapped to `Super` on both
  platforms for now; the guide's Linux `Ctrl+Shift+*` mapping waits on the full
  `[keys]` registry. `⌘W` is tab-close and `⌥w` stays pane-close (per the 2026-07-11
  pane-keybindings decision), so the guide's overloading of `⌘W` onto panes is not
  adopted. Deferred to the sidebar-chrome slice (no visual tab affordance yet): closing
  the last tab shows the guide's empty state instead of a no-op, and closing a tab with
  a running foreground process should confirm first. Also deferred: the sidebar that
  lists tabs, `⌘B`/`⇧⌘B` sidebar modes, groups, and pinning.
- 2026-07-12 - **Palette fuzzy matching.** The command palette now fuzzy-matches
  (query characters must appear in order in the label, ASCII case-insensitive) and
  ranks results by an earliest-first-match, fewest-gaps score (ties keep the
  registry order); the matched characters render in `accent`, per the guide. Still
  deferred: the `/` `?` mode prefixes, surfacing tabs/themes/files, and `⌘↵`
  run-in-new-pane.
- 2026-07-12 - **Live theming.** Switching the UI theme repaints every surface live
  (Hard rule 2). `Renderer::set_theme(name)` re-resolves the semantic tokens (the
  clear color + all quads read the theme each frame; text-layer fallback color
  updated), and the binary re-resolves the ANSI palette + rewrites
  `config.appearance.theme` (the source of truth, Hard rule 1). Surfaced as the
  palette commands "Theme: Ossein Dark / Light". Open follow-up: the UI theme and the
  ANSI color scheme are meant to be independently selectable (Hard rule 2), but the
  config has a single `appearance.theme` today, so one name drives both; a separate
  ANSI-scheme key (and live config-file watch) is a later slice.
- 2026-07-12 - **Command palette (first slice).** `⌘K` opens a centered overlay over
  the live terminal (Hard rule 4), `Esc` closes; typing filters a built-in command
  set (case-insensitive substring for now), up/down navigates, Enter runs. The panel
  uses `bg.elevated`, a `border.strong` outline, a translucent `accent` selected-row
  highlight, and an `accent` caret; hints are `fg.muted`. The panel sizes to its
  widest line. Deferred (guide describes these, but they're a later slice): fuzzy
  matching with accent-highlighted matched characters, the mode prefixes (`>`
  commands / `/` files / `?` help / plain = scrollback search), surfacing tabs /
  themes / files, `⌘↵` run-in-new-pane, and merging user `[keys]` + the configurable
  `panes.leader`. Also corrected the focused-pane ring from `accent` to
  `border.strong` (the guide's token table: `border.strong` #6C6F93 dark / #ACB0BE
  light) - the `accent` focus ring belongs to interactive UI elements, not panes.
- 2026-07-11 - **Pane keybindings (M3 wiring).** Pane control uses `Alt` (`⌥`) as a
  direct, leader-less modifier, matched on the *physical* key (so macOS Option-key
  glyph remapping doesn't interfere). The guide shows `⌥|` split-right, `⌥-`
  split-down, `⌥Z` zoom, and `⌥1..⌥8` focus-by-number; these are honored exactly.
  The guide is silent on the rest, so decided here: `⌥h/j/k/l` directional focus,
  `⌥⇧h/j/k/l` resize the enclosing divider, `⌥w` close (the guide's `⌘W` is
  close-*tab*), and `⌥=` even-out. The configurable tmux-style leader
  (`panes.leader`, default `ctrl+a`) and the full remappable `[keys]` registry +
  command-palette surfacing are deferred to the command-palette slice; the built-in
  `⌥` chords ship first.
- 2026-07-11 - **Pane dividers + focus ring.** With more than one pane, each pane
  gets a subtle 1px `border` divider and the focused pane a 2px `accent` ring
  (`border.strong` in the guide == accent `#BD93F9`). A lone pane stays borderless.
  Added a `border` UI token: Ossein Dark `#313244` (a surface color present in the
  guide), Ossein Light `#BCC0CC` (the matching Catppuccin-Latte surface the Ossein
  Light palette derives from - the guide's light tokens are sparse). Geometry: a
  12px logical window margin around the pane area, a 6px logical inset inside each
  pane between its border and cells.
- 2026-07-11 - Architecture decisions are recorded as ADRs in `docs/adr/`
  (ADR-0000). Foundation-stack choices are proposed in ADR-0001..0004, pending
  maintainer ratification before the M1 walking skeleton lands them.
