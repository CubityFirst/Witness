# Changelog

All notable changes to Witness are documented here. The project is pre-1.0;
database and backup formats remain versioned, but user-visible behavior can
still evolve quickly.

## Unreleased

## 0.3.4 — 2026-12-26

### Added

- Settings → About → Updates → "Include prereleases" also offers test
  builds before they become a full release, so they install from inside the
  app. Off by default. Prereleases are signed with the same key and checked
  the same way as full releases; with the switch on, the update check also
  reads the release list from GitHub's API.

### Changed

- Transcripts are ready about three times sooner on a computer with an
  NVIDIA GPU: telling speakers apart and matching voices now run on the
  GPU, and the audio is archived while the transcript is made instead of
  after it. Without a usable GPU both still run on the CPU.
- People, Stats, Review speakers and deleting a meeting stay quick in very
  large archives. The first launch after updating adds a database index,
  which takes a moment on a large archive.
- The window redraws far less while recording, transcribing and playing.
  The recording dot and spinners stand still while another window has the
  focus, and the level meter moves in steps.
- Your own card on People lists the newest 25 meetings, with "Show all".

### Fixed

- Recording for hours while the computer plays no sound no longer risks
  losing a few seconds of microphone audio when sound returns or at Stop.

## 0.3.3 — 2026-12-19

### Upgrade note

- The database moves to schema 7 on first launch (additive: one column on
  speakers and meetings, plus a table of rejected voice guesses). Witness
  0.3.2 and older cannot open the migrated database, and backups made by
  0.3.3 cannot be restored into them.

### Added

- Review speakers (People → Review, or Ctrl+K): each card plays a
  speaker's longest lines and asks "Who is this?". Unnamed speakers come
  first, then the ≈ voice guesses grouped per person with "Confirm all".
  "Don't know" sets a speaker aside; rejecting a guess means that voice is
  never guessed as that person again. Meetings gains a "Speakers to review"
  filter and per-row counts, the transcript lists its speakers to review,
  and People shows a "Who's who?" callout.
- "Skip this meeting" on a review card takes a whole meeting (a webinar, a
  recorded video, a call full of strangers) out of the review queue
  everywhere, with Undo. Skipped meetings are listed with "Ask again".
- A Stats page beside Meetings and People: who you meet most, how the
  talking splits between you and the others (share, pace, questions),
  filler words such as "like" and "um", a word cloud for each side, when
  your meetings start, and the longest meeting and monologue. Ctrl+K "Go to
  Stats" opens it too.
- The recording and bookmark hotkeys can be changed in Settings →
  Recording: click Change and press the new combination (it needs Ctrl or
  Alt). Reset goes back to the defaults.
- Settings → General → Tray icon previews each icon set in its idle,
  recording and transcribing states.

### Changed

- The window opens wide enough to show the meeting list and the transcript
  side by side.
- Settings rows say more precisely what each option does.
- Diarization uses parakeet-rs 0.4.4's fixed end-of-recording flush
  instead of Witness's workaround.

### Fixed

- Markdown exports no longer carry live images, links or HTML from a
  meeting title or AI notes, so opening one in a Markdown viewer cannot
  fetch remote content. Inline code in AI notes now exports as literal
  text.
- Startup recovery keeps the audio of an interrupted recording when it hits
  a database error instead of deleting it.
- Titles taken from Teams windows drop control and invisible formatting
  characters, as AI titles already did.
- `witness.log` no longer records meeting titles or the names of matched
  people.
- The uninstaller's checkbox now reads "Remove legacy app data and
  installer settings", which is what it does; recordings and transcripts
  were never removed by it.
- Updated `rusqlite` (bundled SQLite 3.54.0, RUSTSEC-2026-0459), `url`
  (RUSTSEC-2026-0592) and `serde_json` (RUSTSEC-2026-0649/0650/0659).

## 0.3.2 — 2026-10-28

### Added

- Calls are also detected from running capture audio sessions, not only
  the microphone consent store, which Windows can stop updating.
- Settings → Transcription → "Notify when transcribed" turns off the
  "transcript ready" notification. Failures are always shown.
- People has a search box in the same place as the Meetings one. It
  filters people by name as you type, and the ↑/↓ selection skips anyone it
  hides. Ctrl+F and / focus it while People is open; Esc or × clear it.
- The top bar's CC button shows when the caption overlay is open, and
  clicking it then hides the overlay. The command palette offers "Hide live
  captions" in that state.

### Fixed

- Model and GPU-library downloads now show progress for the whole download
  instead of the current file, which could read 100% partway through.
- Updated `rustls` to 0.23.46 (RUSTSEC-2026-0346 to -0349) and `zip` to 9.0
  (RUSTSEC-2026-0367 to -0369). Witness never used the affected zip
  extraction path for the GPU libraries; the build tool's NSIS unpacking did,
  on a hash-pinned download. Also updated `rustls-webpki`/`webpki-roots`
  (RUSTSEC-2026-0381 to -0383) and `tokio` (RUSTSEC-2026-0386).

### Changed

- Updated the speech detector (earshot 1.2) and re-tuned its threshold.
  Transcripts keep the same speech as before, but quiet background noise
  is sent to transcription about 40% less often, so stray noise lines are
  rarer.

## 0.3.1 — 2026-10-20

### Added

- New icon: the eye is replaced by the Sheltered Sound shield, drawn
  separately at each small size so it stays crisp in the taskbar, window
  and installer.
- The tray icon now has three states: idle, recording and transcribing. By
  default it is a monochrome glyph that matches the taskbar's light or dark
  theme and changes when Windows switches modes. Settings → General → Tray
  icon switches to the full-colour app icon, which shows the same states.

### Fixed

- After a transcription, automatic titling now always works from the
  generated notes instead of sometimes reading the whole transcript again
  in a separate request.
- Updated the `wasapi` audio dependency to 0.26 for RUSTSEC-2026-0332. Witness
  never called the affected function; recording and playback are unchanged.

### Documentation

- The README now describes the native app and has a new banner.

## 0.3.0 — 2026-10-12

### AI assistant (opt-in)

- New Settings → AI assistant section, off by default: connect any
  OpenAI-compatible service (default base URL `https://api.openai.com/v1`;
  local servers such as Ollama or LM Studio via `http://localhost…`), pick a
  model from the service's list or type its id, and test the connection.
  The settings say exactly what is sent: transcript text, speaker names and
  the meeting title — never audio. Plain `http://` is only allowed for
  localhost.
- The API key is stored in Windows Credential Manager
  (`Witness/ai-api-key`), never in the settings file, database, logs,
  backups or diagnostics. It is bound to the host it was entered for and is
  never sent to another server after the base URL changes.
- Turning the assistant off, removing the key, changing the service or
  model, turning an automatic feature off, or deleting the meeting stops a
  running request before its next step; nothing more is sent or written.
- Transcript → Summary: Generate / Regenerate notes (summary, key points,
  decisions, action items with owners when stated), "Copy to notes" (appends
  to your notes), progress and errors in place. The ✦ menu and the command
  palette (Ctrl+K) also offer "Generate title" and "Generate summary".
- Optional automation after each transcription: "Title new meetings
  automatically" (only titles Witness or Teams chose — a title you typed is
  never replaced, even one typed while the request runs) and "Write meeting
  notes automatically". Long meetings are summarised in parts. Failures are
  reported once, never retried in a loop.
- Markdown and plain-text exports include the summary when there is one
  (Markdown keeps only plain formatting: no images, HTML or live links).
- Database schema 6 (additive): meetings gain `title_source`, `ai_summary`,
  `ai_summary_at`, `ai_summary_stale` and `transcript_rev`. Existing
  timestamp titles are marked automatic; every other existing title is
  treated as yours. Retranscribing keeps a summary but marks it as written
  for the previous transcript.
- **Downgrades and old backups:** Witness 0.2.x cannot open a database this
  version has opened, and 0.3.x backups cannot be restored into 0.2.x.
  Keep a backup made with 0.2.x if you may need to go back; any official
  rollback build is patched to open the new schema.

### Settings, reorganised

- Settings is now seven categories, Windows 11–style: General (theme,
  accent, start with Windows, setup assistant), Recording (auto-record,
  watch patterns, devices, hotkeys), Transcription (engine, GPU and GPU
  libraries, auto-transcribe, live captions, noise phrases), AI assistant,
  Voices (match strictness, voice prints), Storage (data folder, backup,
  models) and About (updates, a privacy summary, diagnostics). Every
  setting, confirmation and save behaves as before.
- Wide windows show a navigation rail beside the selected page; narrow
  ones (the tray flyout) list the categories with a one-line summary of
  their current values and open each with a Back button. Settings reopens
  on the category you used last.
- Search: type in "Find a setting" (or press Ctrl+F or / on Settings) to
  filter every setting by name, description or related words ("shortcut",
  "cudnn", "openai key"…); ↑/↓ and Enter pick a result, which opens its
  category and briefly highlights the setting. Esc clears.
- Links go straight to the right place: "Set up the AI assistant…" opens
  AI assistant, the empty library's "Open Settings" opens Recording, and
  the command palette (Ctrl+K) finds "Settings: <category>".
- The saved API key's Remove button has its own row at the end of the AI
  connection group, like the other destructive actions.

### Native UI

- The user interface is rewritten natively in Rust with egui/eframe. Tauri,
  WebView2 (and its helper processes), Node.js, npm, Vite, Preact and
  TypeScript are gone; Witness is a single `witness.exe` with a far smaller
  dependency tree. The backend, database, archive format, settings file and
  data directory are unchanged, so existing data opens as before.
- A cleaner, modern look: flat meeting rows grouped by day with actions on
  hover, a one-row top bar that compacts instead of wrapping, transcript
  lines grouped by speaker turn with a speaker-share bar, a two-row player,
  People rows with avatars and a one-line summary, Settings as grouped rows
  with toggle switches. Nothing overflows or clips down to the new 380 pt
  minimum window width; long titles and paths are shortened with "…" and a
  tooltip.
- Light and dark themes (Settings → Appearance: follow Windows, light or
  dark) with Windows' accent colour and Segoe UI Variable.
- Wide windows split into the meeting list and the open transcript side
  by side; the divider can be dragged and is remembered.
- Ctrl+K command palette: jump to any meeting or person, or run an action
  (record, bookmark, settings, theme, search transcripts).
- Transcript: who-spoke-when timeline on the scrubber, Ctrl+F find with
  next/previous, and click a speaker in the legend to show only their
  lines.
- Keyboard navigation in lists (↑/↓, j/k, Enter, F2, Delete), loading
  placeholders, and helpful empty states.
- First-run setup assistant (devices with a live level check, models,
  preferences); Settings → Startup → Run setup again.
- Updates continue through the same feed and signing key: 0.2.x installs
  update into this release through their built-in updater, into the same
  per-user install location, keeping shortcuts, the autostart entry and all
  data. The installer now removes the leftover WebView2 profile
  (`%LOCALAPPDATA%\com.github.cubityfirst.witness\EBWebView`).
- The built-in updater is native: it verifies the minisign signature and the
  signed version against the pinned key, uses the Windows certificate store,
  and honours the system (WinINet) and environment proxy settings.
- The player volume, playback speed and the dismissed model banner are now
  stored in `ui-state.toml` in the data directory; they reset once when
  upgrading from 0.2.x.
- New "Copy to clipboard" item in the transcript Export menu.
- Native save and folder dialogs are now modal over the Witness window.
- Startup failures (for example an unreadable settings file) and internal
  errors now show a message instead of exiting silently; an internal error
  saves the recording in progress before closing.
- Known regressions, accepted for this release:
  - high-contrast themes are detected but the app keeps its own dark
    palette;
  - right-to-left scripts (Arabic, Hebrew, Persian) display in logical
    order rather than being reordered;
  - no spellcheck in meeting notes;
  - in long transcripts, a drag selection only spans the rows currently on
    screen — use Export → Copy to clipboard instead;
  - dates use a fixed day-month-year format.

### Added

- Durable, revisioned processing jobs with crash recovery and live-work
  prioritization.
- Verified immutable model provenance, resumable downloads, and repair status.
- Transactional voice enrollment and reversible speaker identity updates.
- Accessible notifications, error recovery, keyboard interactions, focus
  handling, high-contrast support, and reduced-motion behavior.
- Capture/device health and privacy-safe diagnostics.
- CUDA runtime preflight: missing cuDNN/CUDA DLLs are named in the log and in
  the Settings GPU status instead of silently degrading to CPU transcription,
  and known cuDNN install locations are added to the loader path
  automatically.
- One-click "Download GPU libraries" in Settings → Models: pinned,
  SHA-256-verified NVIDIA-published CUDA runtime, cuDNN, and nvJitLink wheels
  hosted by PyPI install into the data directory (resumable, repairable, no
  admin rights), enabling GPU transcription on machines without a CUDA
  developer setup.
- Atomic, checksummed backup snapshots plus documented recovery procedures.
- Windows CI/release guidance and expanded privacy/security documentation.

### Changed

- Bounded capture/live queues report dropped time instead of growing without
  limit.
- Audio devices persist stable endpoint IDs and report missing configured
  devices explicitly.
- Audio processing streams long recordings with bounded inference chunks.
- Settings and model installs use validated atomic persistence.

### Fixed

- Recording start/stop rollback, partial archive publication, deletion versus
  processing races, stale frontend requests, pagination/search races, and
  database-sourced archive path traversal.
