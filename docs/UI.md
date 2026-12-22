# Witness UI design language

The native UI (egui, `crates/witness/src/ui/`) follows one calm, modern,
Windows 11–native look in a light and a dark theme. These rules keep it
consistent as views change; the tokens live in `ui/theme.rs` and the
building blocks in the "Rework kit" section of `ui/widgets.rs`.

## Principles

1. **Fewer boxes.** Lists are flat rows on the background with a hover
   fill (`widgets::list_row`); grouping comes from whitespace and small
   headers (`section_header`, `day_header`), not borders. Raised surfaces
   (`bg_raised`, hairline `border`, radius 12) are for genuinely grouped
   controls: Settings groups (`widgets::group` + `group_divider`), the
   player bar, popups, the confirm modal, the command palette and toasts.
2. **Typography carries hierarchy.** Segoe UI Variable (Windows 11; classic
   Segoe UI elsewhere and as the non-Latin fallback). Page title 20
   semibold · section header 12.5 semibold muted (sentence case) · body 14
   · meta 12 muted · tertiary 12 `text_faint`. Time labels reserve their
   width with "0" digits so they never jitter.
3. **Progressive disclosure.** Row actions appear on hover / keyboard
   focus; status icons only for non-default states (a transcribed meeting
   shows nothing).
4. **Responsive by construction — no overflow at any width ≥ 380 pt**
   (the minimum window width). Single-line texts elide with `…` and a
   tooltip (`widgets::elide`); control groups wrap or stack below
   `theme::COMPACT_BELOW` (460) via `widgets::is_compact`; nothing gets a
   fixed width wider than its space. The top bar never wraps: it degrades
   (nav icon-only → compact pill → dot) instead. `theme::narrow` measures
   the split column being drawn, not the window.
5. **Rhythm.** Spacing 4/8/12/16/24 (`theme::S1..S5`); content column max
   760 pt (`CONTENT_MAX`), side padding 16 up to 640 pt wide, 24 beyond
   (`widgets::pad_x`); radius 6/8/12 (`R_SM/R_MD/R_LG`), pills fully round.
6. **One accent** — Windows' accent colour by default (Appearance →
   Accent can pick Witness blue): a light shade in dark mode, a dark one in
   light mode, text on it in `on_accent` (contrast-picked). It marks
   primary actions, selection, focus, progress and search hits
   (`mark_bg`). Red only for record/destructive, green/amber only for
   status. Speaker colours (`chip_color`) appear as text, legend dots,
   timeline spans and avatar tints (`speaker_text` / `ink`), never as a
   pill behind every line.
7. **Motion is quiet.** Page changes fade in over 150 ms with a 6 pt rise;
   a new transcript in the split cross-fades (120 ms); skeletons shimmer
   while a view first loads. Nothing animates with Windows animations off
   or while the window is hidden or minimized. Every frame redraws the
   whole window, so what can animate for hours — the recording dot and the
   spinners — runs at 10 frames a second (`icons::pulse_alpha`,
   `icons::paint_spinner`), and only while Witness is the foreground
   window; in the background the dot is solid and the spinner still. The
   level meter jumps to each 500 ms reading. Periodic repaints go through
   `bridge::repaint_after`, because egui shortens every requested delay by
   one 60 Hz frame.

## Themes

`theme::Palette` holds every colour; read it with `pal()` at paint time,
never cache colours in consts or statics. The shell resolves it each frame
from the Appearance prefs (`ui_state.rs`: System / Light / Dark, accent
source) and Windows' app mode and accent ramp (polled every 2 s), and
`theme::apply` restyles on a change. Both palettes are neutral greys, so
nothing takes a cast from the accent. There is no Mica: on this
undecorated, self-drawn window DWM drew its own caption buttons over ours
and left the client area see-through. The live-caption overlay stays dark in both themes. Check every change in
**both** themes (`WITNESS_DEBUG_THEME=light|dark`).

## Layout

- Every view draws its own full-width scroller with
  `widgets::scroll_column` (or `padded_column` inside a custom scroller,
  as the virtualised transcript does). Scroll bars are **floating**: they
  overlay the page padding and take no width, so a view's column lines up
  exactly with the shell's search box and banners.
- **Split layout** (`ui::PaneLayout`): from 900 pt of content width,
  Meetings / Search and a transcript opened from them show side by side
  (the window opens at 1040×700 pt of content — scaled by the Windows
  text size, clamped and centred on the primary work area — so the split
  is the default; `main.rs` `default_window_rect`) —
  the list column 360 pt (drag the hairline divider between 300 and 520,
  double-click to reset; remembered in `ui-state.toml`), the transcript
  beside it or a "Select a meeting" placeholder. Views read `cx.pane`
  (`PaneRole::List { selected }` / `Detail` / `Full`): the list highlights
  the open meeting, the transcript drops its Back button. The shell keeps
  the list instance alive behind a transcript, so list `on_leave` must be
  non-destructive.
- **Settings** (`views/settings/`) is seven categories (General, Recording,
  Transcription, AI assistant, Voices, Storage, About). From 720 pt of
  content width (`nav::WIDE_MIN`) a 212 pt navigation rail (search field,
  then icon + name rows; the selected one a neutral `bg_active` fill, never
  an accent tint) sits left of the selected page, whose title stays fixed
  above its own scroller and whose sections sit in a left-aligned column of
  at most `CONTENT_MAX`. Narrower (the tray flyout too) an index lists the
  categories — icon tile, name, a one-line summary of the current values,
  chevron — and a page opens over it with a Back button. A page is
  sections of `kit::row`s; destructive actions (delete the model cache,
  remove the API key, forget a voice) come last in their group. The
  category last shown is remembered for the session; other views link in
  with `UiCtx::open_settings(SettingsPage)`.
- **Settings search** matches a static index (`settings/search.rs`: title,
  description, category, keywords) — add an entry with every new setting,
  anchored to its row salt or section title. Opening a result scrolls the
  row into view and tints it with `mark_bg` (a section gets an accent ring),
  fading after ~1 s.
- `centered_column` / `padded_column` restore the normal horizontal item
  spacing for their content.
- `list_row` senses through its scope (registered before the content), so
  buttons inside a row keep their clicks.
- Loading states use `widgets::skeleton` shaped like the real layout;
  empty states have an icon, a title, one sentence and an action.

## Keyboard

- **Ctrl+K** — command palette (actions, meetings, people; fuzzy-ranked).
- **Ctrl+F** — find in the open transcript (Enter / Shift+Enter, F3); in
  lists it focuses the search box, as does **/**; on People both focus
  "Search people" (filters by name as you type, Esc clears); on Settings
  both focus "Find a setting" (↑/↓ + Enter pick a result, Esc clears).
- Lists (Meetings, the bin, Search hits, People): **↑/↓** or **j/k**,
  **Home/End**, **Enter** opens / expands; Meetings also **F2** renames and
  **Delete** bins (Shift skips the confirmation). Only while no text field
  has focus; in a split the pane last clicked gets these keys.
- Transcript: Space play/pause, ←/→ skip (focus permitting).

## Checking a change visually

Debug builds can render any view off screen at any size:

```powershell
$env:WITNESS_SETTINGS = '<scratch data>\witness-settings.toml'  # auto_record = false
$env:WITNESS_DEBUG_START_VIEW = 'transcript:10'
$env:WITNESS_DEBUG_SIZE = '380x760'
$env:WITNESS_DEBUG_THEME = 'light'
$env:WITNESS_DEBUG_SNAPSHOT = 'C:\shots\transcript-380.bmp'
.\target\debug\witness.exe   # cloaked, never activated; writes the BMP and exits
```

The run is DWM-cloaked and never activated, takes no tray icon or hotkeys,
and uses per-process single-instance names, so it runs beside a real
instance. Check every change at **380, 460, 640, 1000 and 1400** wide (the
last shows the split) in both themes. Debug-only hooks reach states without
input:

- Shell: `WITNESS_DEBUG_FAKE_RECORDING=1|warn|busy` (drawn only; `live`:
  see Measuring repaints),
  `WITNESS_DEBUG_MODEL_BANNER=1`, `WITNESS_DEBUG_CONFIRM=1`,
  `WITNESS_DEBUG_TOASTS=1`, `WITNESS_DEBUG_PALETTE=<query>|-` (+
  `WITNESS_DEBUG_PALETTE_SELECT=<row>`), `WITNESS_DEBUG_ONBOARDING=<1-5>`
  (+ `WITNESS_DEBUG_ONBOARDING_FAKE=1`).
- Lists: `WITNESS_DEBUG_BIN=1`, `WITNESS_DEBUG_FILTERS=1`,
  `WITNESS_DEBUG_LOADING=1`, `WITNESS_DEBUG_EMPTY=1|bin`,
  `WITNESS_DEBUG_SELECT=<n>|bin:<n>`, `WITNESS_DEBUG_PANE=<index>`,
  `WITNESS_DEBUG_EXPAND_PERSON=<i>`, `WITNESS_DEBUG_PEOPLE_SEARCH=<text>`
  (People's name filter), `WITNESS_DEBUG_REVIEW_FILTER=1` (Meetings shows
  only meetings with speakers to review); `WITNESS_DEBUG_START_VIEW=review`
  opens Review speakers, with `WITNESS_DEBUG_REVIEW=set-aside` (the
  set-aside speakers shown), `skipped` (the skipped meetings shown) or
  `correct` (the first guess's "No, someone else" open).
- Settings: `WITNESS_DEBUG_SETTINGS_PAGE=<category>|index` (`general`,
  `recording`, `transcription`, `ai`, `voices`, `storage`, `about`; `index`
  = the narrow category list), `WITNESS_DEBUG_SETTINGS_SEARCH=<query>` (the
  results, field focused; narrow shows them on the index) +
  `WITNESS_DEBUG_SETTINGS_RESULT=<n>` (opens result n with its highlight
  held), `WITNESS_DEBUG_SCROLL=<pt>` (the page scroller),
  `WITNESS_DEBUG_AI_SETTINGS=on|error|other`
  (the AI assistant section configured, with a model list and a test
  result — or an http:// base URL error and a 401, or a base URL on
  another host than the saved key; shown, never saved),
  `WITNESS_DEBUG_UPDATE=prerelease|release` (About → Updates offering a
  prerelease or a full release; shown only).
- Transcript: `WITNESS_DEBUG_SYNTHETIC=1`,
  `WITNESS_DEBUG_TRANSCRIPT_{NOTES,SEGMENT,HIGHLIGHT,MENU,VOLUME,RENAME}`,
  `WITNESS_DEBUG_TRANSCRIPT_FIND=<query>[,<hit>]`,
  `WITNESS_DEBUG_TRANSCRIPT_FILTER=<label>[,<label>]`,
  `WITNESS_DEBUG_TRANSCRIPT_LOADING=1`, `WITNESS_DEBUG_TRANSCRIPT_PANE=detail`,
  `WITNESS_DEBUG_TRANSCRIPT_PLAYING=1` (with synthetic data: drawn as if
  playing, without a player),
  `WITNESS_DEBUG_TRANSCRIPT_MENU=ai` (the ✦ AI menu),
  `WITNESS_DEBUG_AI_SUMMARY=sample|<markdown>` (a summary to render, never
  written) and `WITNESS_DEBUG_AI_STATE=busy|failed|stale|off` (the Summary
  panel generating, failed, from an earlier transcript, or the not-set-up
  hint; any AI hook but `off` counts as configured).

### Measuring repaints

`WITNESS_DEBUG_PERF=<seconds>` launches the same kind of off-screen window
(no `WITNESS_DEBUG_SNAPSHOT` needed) and logs, after a 3 s warm-up, frames
and `ui()` passes per second, the mean frame time and the process's CPU to
`witness.log` in the scratch data dir (last line `perf total:`), then exits.
Add `--minimized` to measure a window hidden in the tray.
`WITNESS_DEBUG_FAKE_RECORDING=live` sends the UI a recording's events (a
level every 500 ms, `WITNESS_DEBUG_LIVE_LINES=<n>` caption lines) without
capturing or storing anything; with `WITNESS_DEBUG_SYNTHETIC=1` and
`WITNESS_DEBUG_START_VIEW=transcript:1` its live transcript is on screen.
For release timings of these debug-only hooks, build with
`cargo build --release -p witness --config
'profile.release.package.witness.debug-assertions=true'`.

Anything needing real input (hover, drag, typing) can't be snapshotted —
check those by hand. Hover marks are a neutral pill at a row's left edge,
not a fill (fills mean selected); the cursor stays the normal arrow.
