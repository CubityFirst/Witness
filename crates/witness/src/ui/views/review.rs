//! Review speakers: the speakers Witness still needs the user for, across
//! every meeting (`AppCore::speaker_review`).
//!
//! Unnamed speakers ("Speaker 2") come first, under "Who is this?": listen
//! to their longest lines, then type a name (people suggestions and the
//! closest enrolled voice are offered), or "Don't know" sets them aside
//! (stored: `speakers.review_dismissed`). The voice-matching guesses (≈)
//! follow under "Is this right?", grouped by the person they point at:
//! "Yes" confirms one, "Confirm all" every guess for that person (after a
//! confirmation: each confirmed print joins the person's), "No, someone
//! else" opens a name field — or "Don't know", which rejects the guess for
//! good (`speaker_rejections`) and sets the speaker aside. The set-aside
//! speakers wait at the bottom behind "Show set aside", with "Ask again".
//! A card's "Skip this meeting" takes a whole meeting out of the queue — a
//! webinar, a video, a call full of strangers — so none of its speakers are
//! asked about anywhere (stored: `meetings.review_skipped`); the skipped
//! meetings wait behind "Show skipped meetings", with "Ask again".
//! Every answer goes through `Tasks::spawn_op` and its card hides at once;
//! the list reloads on every `refresh_tick`, which the op and the
//! retroactive re-match bump.
//!
//! Clips play through the shared player (People-like full view, so no
//! transcript is using it) and stop at the line's end, capped at
//! [`CLIP_MAX_MS`].

use crate::bridge::{OpDone, Task};
use crate::ui::format::{fmt_date, fmt_duration, fmt_ts};
use crate::ui::icons::ph;
use crate::ui::theme::{self, pal, S1, S2, S3, S4};
use crate::ui::toasts::{Notice, ToastAction};
use crate::ui::views::meetings::{empty_hero, skeleton_due};
use crate::ui::widgets::{self, KeyScroll};
use crate::ui::{UiCtx, View};
use eframe::egui::{self, Align, Color32, Key, Layout, Sense, Stroke, WidgetInfo, WidgetType};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use witness_core::db::{Meeting, SpeakerClip};
use witness_core::service::{PersonInfo, ReviewItem};
use witness_core::CoreResult;

/// The longest a clip plays: enough to recognise a voice.
pub(crate) const CLIP_MAX_MS: i64 = 12_000;
/// Unnamed speakers shown at first, and added by "Show more".
const UNNAMED_PAGE: usize = 8;
/// Guess groups (people) shown at first, and added by "Show more".
const GROUP_PAGE: usize = 6;
/// Cards per guess group until it is opened.
const GROUP_PREVIEW: usize = 2;
/// People suggested under a name field.
const MAX_SUGGESTIONS: usize = 4;
/// Name fields are never wider than this.
const FIELD_MAX: f32 = 240.0;
/// The avatar beside each card's title.
const AVATAR: f32 = 32.0;
/// The play disc of a clip row.
const DISC: f32 = 22.0;
/// A clip row's height.
const CLIP_ROW: f32 = 30.0;
/// The one confirmation this view can have open.
const CONFIRM_ID: &str = "review-confirm";

// ----------------------------------------------------------------------
// Clips (shared with the transcript's review strip)

/// A line playing on its own: playback stops at its end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ClipPlay {
    pub segment_id: i64,
    pub start_ms: u64,
    pub end_ms: u64,
}

/// What the player's state means for a playing clip.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ClipStep {
    Playing,
    /// It reached its end: pause.
    Stop,
    /// Playback stopped, failed or moved elsewhere: forget the clip.
    Over,
}

impl ClipPlay {
    pub(crate) fn new(segment_id: i64, start_ms: i64, end_ms: i64) -> ClipPlay {
        let start = start_ms.max(0);
        let end = end_ms.min(start + CLIP_MAX_MS).max(start);
        ClipPlay {
            segment_id,
            start_ms: start as u64,
            end_ms: end as u64,
        }
    }

    pub(crate) fn step(&self, playing: bool, position_ms: u64) -> ClipStep {
        // A seek elsewhere (the player bar, another line) ends the clip
        // without pausing what the user started.
        let elsewhere =
            position_ms + 250 < self.start_ms || position_ms > self.end_ms.saturating_add(1_500);
        if !playing || elsewhere {
            ClipStep::Over
        } else if position_ms >= self.end_ms {
            ClipStep::Stop
        } else {
            ClipStep::Playing
        }
    }
}

/// Follow a playing clip: pause it at its end, forget it once over, and
/// keep the frames coming while it plays (only while the window shows).
pub(crate) fn track_clip(ctx: &egui::Context, cx: &UiCtx, clip: &mut Option<ClipPlay>) {
    let Some(playing) = clip.as_ref() else {
        return;
    };
    let snap = cx.player.snapshot();
    match playing.step(snap.playing, snap.position_ms) {
        ClipStep::Playing => {
            if cx.window.is_shown() && !cx.window.is_minimized() {
                ctx.request_repaint_after(Duration::from_millis(50));
            }
        }
        ClipStep::Stop => {
            cx.player.pause();
            *clip = None;
        }
        ClipStep::Over => *clip = None,
    }
}

/// A clip's play / stop disc: an accent tint with a solid triangle, or a
/// square while it plays (Phosphor's regular set has outline glyphs only).
pub(crate) fn paint_clip_disc(
    painter: &egui::Painter,
    center: egui::Pos2,
    playing: bool,
    hot: bool,
) {
    let radius = DISC / 2.0;
    let fill = if playing || hot {
        pal().accent
    } else {
        theme::alpha(pal().accent, 0.16)
    };
    let ink = if playing || hot {
        pal().on_accent
    } else {
        theme::ink(pal().accent)
    };
    painter.circle_filled(center, radius, fill);
    if playing {
        let square = egui::Rect::from_center_size(center, egui::vec2(7.0, 7.0));
        painter.rect_filled(square, egui::CornerRadius::same(1), ink);
    } else {
        let points = vec![
            center + egui::vec2(-2.5, -4.5),
            center + egui::vec2(5.0, 0.0),
            center + egui::vec2(-2.5, 4.5),
        ];
        painter.add(egui::Shape::convex_polygon(points, ink, Stroke::NONE));
    }
}

/// A standalone play / stop button for a clip ([`paint_clip_disc`]).
pub(crate) fn clip_button(ui: &mut egui::Ui, playing: bool, label: &str) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(DISC, DISC), Sense::click());
    response.widget_info(|| WidgetInfo::labeled(WidgetType::Button, true, label));
    if ui.is_rect_visible(rect) {
        let ring = response.has_focus() && widgets::focus_visible(ui.ctx());
        paint_clip_disc(ui.painter(), rect.center(), playing, response.hovered());
        if ring {
            ui.painter().circle_stroke(
                rect.center(),
                DISC / 2.0 + 3.0,
                Stroke::new(2.0, pal().focus),
            );
        }
    }
    response.on_hover_text(label)
}

// ----------------------------------------------------------------------
// Pure helpers

/// People names offered for `text`: case-insensitive substring matches,
/// the exact text excluded; none for an empty field.
fn suggestions<'a>(people: &'a [PersonInfo], text: &str) -> Vec<&'a str> {
    let needle = text.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    people
        .iter()
        .map(|p| p.name.as_str())
        .filter(|name| {
            name.to_lowercase().contains(&needle) && !name.eq_ignore_ascii_case(text.trim())
        })
        .take(MAX_SUGGESTIONS)
        .collect()
}

/// The guesses grouped by the person they point at: most guesses first,
/// then by name.
fn guess_groups<'a>(items: &[&'a ReviewItem]) -> Vec<(i64, &'a str, Vec<&'a ReviewItem>)> {
    let mut groups: Vec<(i64, &str, Vec<&ReviewItem>)> = Vec::new();
    for item in items.iter().filter(|i| i.speaker.auto_labeled) {
        let person = item.speaker.person_id.unwrap_or(-1);
        match groups.iter_mut().find(|g| g.0 == person) {
            Some(group) => group.2.push(item),
            None => groups.push((person, item.speaker.display_name.as_str(), vec![item])),
        }
    }
    groups.sort_by(|a, b| b.2.len().cmp(&a.2.len()).then_with(|| a.1.cmp(b.1)));
    groups
}

/// `"{n} {one}"`, or `"{n} {many}"` past one.
fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// The card's meta line: meeting, date, speaking time.
fn card_meta(item: &ReviewItem) -> String {
    format!(
        "{} · {} · {} speaking",
        item.speaker.meeting_title,
        fmt_date(&item.speaker.started_at),
        fmt_duration(Some(item.speaker.talk_ms))
    )
}

// ----------------------------------------------------------------------
// The view

#[derive(Debug, Clone, PartialEq)]
enum Action {
    Back,
    TryAgain,
    Play {
        audio: PathBuf,
        clip: SpeakerClip,
    },
    Stop,
    Open {
        meeting_id: i64,
        segment_id: Option<i64>,
    },
    Name {
        speaker_id: i64,
        name: String,
    },
    Confirm(i64),
    ConfirmAll {
        name: String,
        ids: Vec<i64>,
        skip: bool,
    },
    Correct(i64),
    CancelCorrect(i64),
    /// An unnamed speaker: set aside.
    DontKnow(i64),
    /// A guess being corrected: not them, and no idea who.
    Reject(i64),
    /// A set-aside speaker: back into "Who is this?".
    AskAgain(i64),
    ToggleSetAside,
    /// Every speaker in this meeting: not asked about.
    SkipMeeting(i64),
    /// A skipped meeting: back into the queue.
    UnskipMeeting(i64),
    ToggleSkipped,
    MoreUnnamed,
    MoreGroups,
    ToggleGroup(i64),
}

struct ReviewLoad {
    items: Task<CoreResult<Vec<ReviewItem>>>,
    people: Task<CoreResult<Vec<PersonInfo>>>,
    skipped: Task<CoreResult<Vec<Meeting>>>,
    got_items: Option<CoreResult<Vec<ReviewItem>>>,
    got_people: Option<CoreResult<Vec<PersonInfo>>>,
    got_skipped: Option<CoreResult<Vec<Meeting>>>,
    started: Instant,
}

pub struct ReviewView {
    items: Vec<ReviewItem>,
    people: Vec<PersonInfo>,
    /// Meetings skipped as a whole, newest first.
    skipped: Vec<Meeting>,
    load: Option<ReviewLoad>,
    load_error: Option<String>,
    /// Loaded at least once (the skeleton shows only before that).
    loaded: bool,
    seen_tick: Option<u64>,
    /// Answered this visit: hidden at once, before the reload drops them.
    /// Speaker id → when it was answered.
    answered: HashMap<i64, Instant>,
    /// Meetings skipped or brought back this visit, hidden at once the
    /// same way. Meeting id → when.
    meetings_answered: HashMap<i64, Instant>,
    /// Name fields by speaker id.
    names: HashMap<i64, String>,
    /// Guesses switched to "No, someone else" (they show a name field).
    correcting: HashSet<i64>,
    unnamed_shown: usize,
    groups_shown: usize,
    /// Guess groups (person ids) showing every card.
    open_groups: HashSet<i64>,
    /// The line playing, and from which file.
    clip: Option<ClipPlay>,
    /// This view loaded audio into the shared player (unloaded on leave).
    used_player: bool,
    /// What "Confirm all" is asking about: (name, speaker ids).
    confirm_for: Option<(String, Vec<i64>)>,
    /// The set-aside speakers are shown.
    show_set_aside: bool,
    /// The skipped meetings are shown.
    show_skipped: bool,
}

impl Default for ReviewView {
    fn default() -> Self {
        Self::new()
    }
}

impl ReviewView {
    pub fn new() -> Self {
        ReviewView {
            items: Vec::new(),
            people: Vec::new(),
            skipped: Vec::new(),
            load: None,
            load_error: None,
            loaded: false,
            seen_tick: None,
            answered: HashMap::new(),
            meetings_answered: HashMap::new(),
            names: HashMap::new(),
            correcting: HashSet::new(),
            unnamed_shown: UNNAMED_PAGE,
            groups_shown: GROUP_PAGE,
            open_groups: HashSet::new(),
            clip: None,
            used_player: false,
            confirm_for: None,
            show_set_aside: false,
            show_skipped: false,
        }
    }

    pub fn show(&mut self, ui: &mut egui::Ui, cx: &mut UiCtx) {
        if self.seen_tick != Some(cx.shell.refresh_tick) {
            self.seen_tick = Some(cx.shell.refresh_tick);
            self.start(cx);
        }
        self.poll(ui, cx);
        self.take_confirm_answer(cx);
        track_clip(ui.ctx(), cx, &mut self.clip);
        if let Some(error) = cx.player.take_play_error() {
            self.clip = None;
            cx.toasts.error("Could not play the recording", error);
        }

        let mut actions = Vec::new();
        widgets::scroll_column(ui, "review-scroll", KeyScroll { space: true }, |ui| {
            self.draw(ui, &mut actions)
        });
        for action in actions {
            self.apply(action, cx);
        }
    }

    /// Nothing to persist (names are saved by Enter / Save only: naming
    /// enrolls a voice print).
    pub fn flush(&mut self, _cx: &mut UiCtx) {}

    pub fn on_leave(&mut self, cx: &mut UiCtx) {
        if self.used_player {
            cx.player.unload();
            self.used_player = false;
        }
        self.clip = None;
    }

    fn start(&mut self, cx: &UiCtx) {
        self.load = Some(ReviewLoad {
            items: cx.tasks.spawn("speaker-review", |c| c.speaker_review()),
            people: cx.tasks.spawn("list-people", |c| c.list_people()),
            skipped: cx
                .tasks
                .spawn("review-skipped", |c| c.review_skipped_meetings()),
            got_items: None,
            got_people: None,
            got_skipped: None,
            started: Instant::now(),
        });
    }

    fn poll(&mut self, ui: &egui::Ui, cx: &mut UiCtx) {
        let Some(load) = self.load.as_mut() else {
            return;
        };
        if load.got_items.is_none() {
            load.got_items = load.items.poll_flat();
        }
        if load.got_people.is_none() {
            load.got_people = load.people.poll_flat();
        }
        if load.got_skipped.is_none() {
            load.got_skipped = load.skipped.poll_flat();
        }
        if load.got_items.is_none() || load.got_people.is_none() || load.got_skipped.is_none() {
            return;
        }
        let load = self.load.take().expect("load in flight");
        match (
            load.got_items.expect("items"),
            load.got_people.expect("people"),
            load.got_skipped.expect("skipped"),
        ) {
            (Ok(items), Ok(people), Ok(skipped)) => {
                cx.fonts.note_texts(
                    ui.ctx(),
                    items.iter().flat_map(|i| {
                        [
                            i.speaker.meeting_title.as_str(),
                            i.speaker.display_name.as_str(),
                        ]
                        .into_iter()
                        .chain(i.speaker.clips.iter().map(|c| c.text.as_str()))
                    }),
                );
                cx.fonts
                    .note_texts(ui.ctx(), people.iter().map(|p| p.name.as_str()));
                cx.fonts
                    .note_texts(ui.ctx(), skipped.iter().map(|m| m.title.as_str()));
                // The load answers for everything saved before it started:
                // a saved card is gone from it, a failed one shows again.
                // Answers given since may still be in flight: kept hidden.
                self.answered.retain(|_, at| *at > load.started);
                self.meetings_answered.retain(|_, at| *at > load.started);
                let listed: HashSet<i64> = items.iter().map(|i| i.speaker.speaker_id).collect();
                self.names.retain(|id, _| listed.contains(id));
                self.correcting.retain(|id| listed.contains(id));
                self.items = items;
                self.people = people;
                self.skipped = skipped;
                self.load_error = None;
                if !self.loaded {
                    self.debug_state();
                }
                self.loaded = true;
            }
            (Err(error), _, _) | (_, Err(error), _) | (_, _, Err(error)) => {
                cx.toasts
                    .error("Could not load the speakers to review", &error);
                self.load_error = Some(error);
            }
        }
    }

    /// Debug builds only: `WITNESS_DEBUG_REVIEW=set-aside` opens the
    /// set-aside speakers, `skipped` the skipped meetings, `correct` the
    /// first guess's "No, someone else".
    fn debug_state(&mut self) {
        match crate::ui::views::meetings::debug_value("WITNESS_DEBUG_REVIEW").as_deref() {
            Some("set-aside") => self.show_set_aside = true,
            Some("skipped") => self.show_skipped = true,
            Some("correct") => {
                if let Some(guess) = self.items.iter().find(|i| i.speaker.auto_labeled) {
                    self.correcting.insert(guess.speaker.speaker_id);
                }
            }
            _ => {}
        }
    }

    fn take_confirm_answer(&mut self, cx: &mut UiCtx) {
        let Some(answer) = cx.confirm.answer(egui::Id::new(CONFIRM_ID)) else {
            return;
        };
        if let Some((name, ids)) = self.confirm_for.take() {
            if answer {
                self.confirm(cx, name, ids);
            }
        }
    }

    fn apply(&mut self, action: Action, cx: &mut UiCtx) {
        match action {
            Action::Back => cx.nav.go(View::People),
            Action::TryAgain => self.start(cx),
            Action::Play { audio, clip } => {
                cx.player.load(audio);
                cx.player.seek_ms(clip.start_ms.max(0) as u64);
                cx.player.play();
                self.used_player = true;
                self.clip = Some(ClipPlay::new(clip.segment_id, clip.start_ms, clip.end_ms));
            }
            Action::Stop => {
                cx.player.pause();
                self.clip = None;
            }
            Action::Open {
                meeting_id,
                segment_id,
            } => cx.nav.go(View::Transcript {
                meeting_id,
                segment_id,
                highlight: None,
                from: Some(Box::new(View::Review)),
            }),
            Action::Name { speaker_id, name } => {
                let name = name.trim().to_owned();
                if name.is_empty() {
                    return;
                }
                self.answered.insert(speaker_id, Instant::now());
                self.stop_if_from(cx, speaker_id);
                cx.tasks.spawn_op("rename-speaker", move |c| {
                    let notice = c
                        .rename_speaker(speaker_id, &name)
                        .err()
                        .map(|error| Notice::error("Could not name the speaker", error));
                    OpDone::Notice {
                        notice,
                        refresh: true,
                    }
                });
            }
            Action::Confirm(speaker_id) => {
                let name = self
                    .item(speaker_id)
                    .map(|i| i.speaker.display_name.clone())
                    .unwrap_or_default();
                self.confirm(cx, name, vec![speaker_id]);
            }
            Action::ConfirmAll { name, ids, skip } => {
                if skip {
                    self.confirm(cx, name, ids);
                } else {
                    cx.confirm.ask(
                        egui::Id::new(CONFIRM_ID),
                        format!(
                            "Confirm {} as {name}?\nEach one's voice joins {name}'s voice print, so a wrong one makes later matches worse. Listen to a few first.",
                            count(ids.len(), "guess", "guesses")
                        ),
                        "Confirm all",
                    );
                    self.confirm_for = Some((name, ids));
                }
            }
            Action::Correct(id) => {
                self.correcting.insert(id);
            }
            Action::CancelCorrect(id) => {
                self.correcting.remove(&id);
                self.names.remove(&id);
            }
            Action::DontKnow(id) => self.set_aside(cx, id, true),
            Action::AskAgain(id) => self.set_aside(cx, id, false),
            Action::Reject(id) => {
                self.answered.insert(id, Instant::now());
                self.stop_if_from(cx, id);
                cx.tasks.spawn_op("reject-guess", move |c| {
                    let notice = c
                        .reject_speaker_guess(id)
                        .err()
                        .map(|error| Notice::error("Could not set the speaker aside", error));
                    OpDone::Notice {
                        notice,
                        refresh: true,
                    }
                });
            }
            Action::ToggleSetAside => self.show_set_aside = !self.show_set_aside,
            Action::SkipMeeting(meeting_id) => self.skip_meeting(cx, meeting_id, true),
            Action::UnskipMeeting(meeting_id) => self.skip_meeting(cx, meeting_id, false),
            Action::ToggleSkipped => self.show_skipped = !self.show_skipped,
            Action::MoreUnnamed => self.unnamed_shown += UNNAMED_PAGE,
            Action::MoreGroups => self.groups_shown += GROUP_PAGE,
            Action::ToggleGroup(person) => {
                if !self.open_groups.remove(&person) {
                    self.open_groups.insert(person);
                }
            }
        }
    }

    fn item(&self, speaker_id: i64) -> Option<&ReviewItem> {
        self.items
            .iter()
            .find(|i| i.speaker.speaker_id == speaker_id)
    }

    /// A card going away stops its clip.
    fn stop_if_from(&mut self, cx: &mut UiCtx, speaker_id: i64) {
        let playing_here = self.clip.as_ref().is_some_and(|clip| {
            self.item(speaker_id).is_some_and(|i| {
                i.speaker
                    .clips
                    .iter()
                    .any(|c| c.segment_id == clip.segment_id)
            })
        });
        if playing_here {
            cx.player.pause();
            self.clip = None;
        }
    }

    /// "Don't know" (`dismissed`) or "Ask again".
    fn set_aside(&mut self, cx: &mut UiCtx, id: i64, dismissed: bool) {
        self.answered.insert(id, Instant::now());
        self.stop_if_from(cx, id);
        self.names.remove(&id);
        cx.tasks.spawn_op("set-aside-speaker", move |c| {
            let notice = c
                .set_speakers_dismissed(&[id], dismissed)
                .err()
                .map(|error| Notice::error("Could not update the speaker", error));
            OpDone::Notice {
                notice,
                refresh: true,
            }
        });
    }

    /// "Skip this meeting" (`skipped`) or a skipped meeting's "Ask again".
    /// Skipping says so with an Undo, since it hides several cards at once.
    fn skip_meeting(&mut self, cx: &mut UiCtx, meeting_id: i64, skipped: bool) {
        let speakers: Vec<i64> = self
            .items
            .iter()
            .filter(|i| i.speaker.meeting_id == meeting_id)
            .map(|i| i.speaker.speaker_id)
            .collect();
        for id in speakers {
            self.stop_if_from(cx, id);
        }
        self.meetings_answered.insert(meeting_id, Instant::now());
        cx.tasks.spawn_op("skip-meeting-review", move |c| {
            let notice = match c.set_meeting_review_skipped(meeting_id, skipped) {
                Ok(()) if skipped => Some(
                    Notice::success("Meeting skipped: its speakers won't be asked about")
                        .with_action("Undo", ToastAction::UnskipMeeting(meeting_id)),
                ),
                Ok(()) => None,
                Err(error) => Some(Notice::error("Could not update the meeting", error)),
            };
            OpDone::Notice {
                notice,
                refresh: true,
            }
        });
    }

    fn confirm(&mut self, cx: &mut UiCtx, name: String, ids: Vec<i64>) {
        if ids.is_empty() {
            return;
        }
        for id in &ids {
            self.stop_if_from(cx, *id);
        }
        let now = Instant::now();
        self.answered.extend(ids.iter().map(|id| (*id, now)));
        cx.tasks.spawn_op("confirm-speakers", move |c| {
            let notice = c
                .confirm_speakers(&ids)
                .err()
                .map(|error| Notice::error(&format!("Could not confirm {name}"), error));
            OpDone::Notice {
                notice,
                refresh: true,
            }
        });
    }

    // ------------------------------------------------------------------
    // Drawing

    fn draw(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        ui.ctx()
            .accesskit_node_builder(ui.id().with("review-heading"), |node| {
                node.set_role(egui::accesskit::Role::Heading);
                node.set_label("Review speakers");
            });
        ui.add_space(S3);
        header(ui, actions);

        if !self.loaded {
            if let Some(error) = &self.load_error {
                let message = format!("Could not load the speakers to review: {error}");
                if widgets::view_error(ui, &message, &["Try again"]).is_some() {
                    actions.push(Action::TryAgain);
                }
            } else if self
                .load
                .as_ref()
                .is_none_or(|l| skeleton_due(ui, l.started))
            {
                ui.add_space(S4);
                widgets::skeleton_rows(ui, 4);
            }
            return;
        }
        // Out of `self` while the cards borrow it mutably (their fields).
        let items = std::mem::take(&mut self.items);
        self.draw_items(ui, &items, actions);
        self.items = items;
    }

    fn draw_items(&mut self, ui: &mut egui::Ui, items: &[ReviewItem], actions: &mut Vec<Action>) {
        let open: Vec<&ReviewItem> = items
            .iter()
            .filter(|i| {
                !self.answered.contains_key(&i.speaker.speaker_id)
                    && !self.meetings_answered.contains_key(&i.speaker.meeting_id)
            })
            .collect();
        let set_aside: Vec<&ReviewItem> = open
            .iter()
            .copied()
            .filter(|i| i.speaker.dismissed)
            .collect();
        let shown: Vec<&ReviewItem> = open
            .iter()
            .copied()
            .filter(|i| !i.speaker.dismissed)
            .collect();
        let unnamed: Vec<&ReviewItem> = shown
            .iter()
            .copied()
            .filter(|i| !i.speaker.auto_labeled)
            .collect();
        let groups = guess_groups(&shown);
        let guesses: usize = groups.iter().map(|g| g.2.len()).sum();

        if shown.is_empty() {
            let (title, body) = if set_aside.is_empty() && self.skipped.is_empty() {
                (
                    "Every speaker has a name",
                    "No unnamed speakers or unconfirmed voice guesses left. New ones show up here after each transcription.".to_owned(),
                )
            } else if set_aside.is_empty() {
                (
                    "Nothing left to review",
                    "Speakers in meetings you skipped aren't asked about.".to_owned(),
                )
            } else {
                (
                    "Nothing left to review",
                    format!(
                        "{} set aside as unknown.",
                        count(set_aside.len(), "speaker is", "speakers are")
                    ),
                )
            };
            let show_label = format!("Show {} set aside", set_aside.len());
            let buttons: Vec<&str> = if set_aside.is_empty() || self.show_set_aside {
                vec!["Back to People"]
            } else {
                vec![show_label.as_str(), "Back to People"]
            };
            match empty_hero(ui, ph::CHECK_CIRCLE, title, &body, &buttons, false) {
                Some(0) if buttons.len() > 1 => actions.push(Action::ToggleSetAside),
                Some(_) => actions.push(Action::Back),
                None => {}
            }
            if self.show_set_aside {
                self.set_aside_section(ui, &set_aside, actions);
            }
            self.skipped_footer(ui, actions);
            return;
        }

        let mut summary = Vec::new();
        if !unnamed.is_empty() {
            summary.push(count(unnamed.len(), "unnamed speaker", "unnamed speakers"));
        }
        if guesses > 0 {
            summary.push(count(guesses, "voice guess", "voice guesses"));
        }
        ui.add(
            egui::Label::new(
                egui::RichText::new(summary.join(" · "))
                    .font(theme::regular(12.5))
                    .color(pal().text_muted),
            )
            .truncate(),
        );

        if !unnamed.is_empty() {
            widgets::section_header(ui, "Who is this?");
            ui.spacing_mut().item_spacing.y = S2;
            for item in unnamed.iter().take(self.unnamed_shown) {
                self.card(ui, item, actions);
            }
            let rest = unnamed.len().saturating_sub(self.unnamed_shown);
            if rest > 0 {
                let label = format!("Show {} more", rest.min(UNNAMED_PAGE));
                if widgets::btn_ghost(ui, label).clicked() {
                    actions.push(Action::MoreUnnamed);
                }
            }
        }

        if !groups.is_empty() {
            widgets::section_header(ui, "Is this right?");
            ui.add(
                egui::Label::new(
                    egui::RichText::new(
                        "Witness matched these voices to people you named before. Confirm the right ones; correct the rest.",
                    )
                    .font(theme::regular(12.0))
                    .color(pal().text_faint),
                )
                .wrap(),
            );
            ui.spacing_mut().item_spacing.y = S2;
            for (person, name, items) in groups.iter().take(self.groups_shown) {
                self.group(ui, *person, name, items, actions);
            }
            let rest = groups.len().saturating_sub(self.groups_shown);
            if rest > 0 {
                let label = format!(
                    "Show {} more",
                    count(rest.min(GROUP_PAGE), "person", "people")
                );
                if widgets::btn_ghost(ui, label).clicked() {
                    actions.push(Action::MoreGroups);
                }
            }
        }

        if !set_aside.is_empty() {
            ui.add_space(S3);
            if self.show_set_aside {
                self.set_aside_section(ui, &set_aside, actions);
            } else {
                let label = format!("Show {} set aside", set_aside.len());
                if widgets::btn_ghost(ui, label)
                    .on_hover_text("Speakers you didn't know")
                    .clicked()
                {
                    actions.push(Action::ToggleSetAside);
                }
            }
        }
        self.skipped_footer(ui, actions);
        ui.add_space(S4);
    }

    /// "Show N skipped meetings", or the skipped meetings with "Ask again".
    fn skipped_footer(&mut self, ui: &mut egui::Ui, actions: &mut Vec<Action>) {
        let skipped: Vec<&Meeting> = self
            .skipped
            .iter()
            .filter(|m| !self.meetings_answered.contains_key(&m.id))
            .collect();
        if skipped.is_empty() {
            return;
        }
        if !self.show_skipped {
            ui.add_space(S2);
            let label = count(skipped.len(), "skipped meeting", "skipped meetings");
            if widgets::btn_ghost(ui, format!("Show {label}"))
                .on_hover_text("Meetings whose speakers you chose not to be asked about")
                .clicked()
            {
                actions.push(Action::ToggleSkipped);
            }
            return;
        }
        widgets::section_header(ui, "Skipped meetings");
        ui.add(
            egui::Label::new(
                egui::RichText::new(
                    "Nobody in these meetings is asked about, here or in the transcript. Their speakers keep their names, and you can still name them in the transcript.",
                )
                .font(theme::regular(12.0))
                .color(pal().text_faint),
            )
            .wrap(),
        );
        ui.spacing_mut().item_spacing.y = S2;
        widgets::group(ui, |ui| {
            ui.spacing_mut().item_spacing.y = S2;
            for meeting in skipped {
                ui.push_id(("review-skipped", meeting.id), |ui| {
                    ui.horizontal(|ui| {
                        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                            if widgets::btn_ghost(ui, "Ask again")
                                .on_hover_text("Ask about this meeting's speakers again")
                                .clicked()
                            {
                                actions.push(Action::UnskipMeeting(meeting.id));
                            }
                            let open = widgets::icon_btn(
                                ui,
                                ph::ARROW_SQUARE_OUT,
                                16.0,
                                "Open transcript",
                            );
                            if open.clicked() {
                                actions.push(Action::Open {
                                    meeting_id: meeting.id,
                                    segment_id: None,
                                });
                            }
                            ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                                ui.vertical(|ui| {
                                    ui.spacing_mut().item_spacing.y = 1.0;
                                    widgets::elide(
                                        ui,
                                        &meeting.title,
                                        theme::semibold(13.5),
                                        pal().text,
                                    );
                                    widgets::elide(
                                        ui,
                                        &fmt_date(&meeting.started_at),
                                        theme::regular(12.0),
                                        pal().text_muted,
                                    );
                                });
                            });
                        });
                    });
                });
            }
        });
        if widgets::btn_ghost(ui, "Hide skipped meetings").clicked() {
            actions.push(Action::ToggleSkipped);
        }
    }

    /// The speakers the user didn't know: name them now, or "Ask again".
    fn set_aside_section(
        &mut self,
        ui: &mut egui::Ui,
        items: &[&ReviewItem],
        actions: &mut Vec<Action>,
    ) {
        if items.is_empty() {
            return;
        }
        widgets::section_header(ui, "Set aside");
        ui.add(
            egui::Label::new(
                egui::RichText::new(
                    "Speakers you didn't know. They're not counted as needing review; Witness can still recognise them once you name the voice somewhere else.",
                )
                .font(theme::regular(12.0))
                .color(pal().text_faint),
            )
            .wrap(),
        );
        ui.spacing_mut().item_spacing.y = S2;
        for item in items {
            self.card(ui, item, actions);
        }
        if widgets::btn_ghost(ui, "Hide set aside").clicked() {
            actions.push(Action::ToggleSetAside);
        }
    }

    /// One person's guesses: a header with "Confirm all", then the first
    /// cards (all of them once opened).
    fn group(
        &mut self,
        ui: &mut egui::Ui,
        person: i64,
        name: &str,
        items: &[&ReviewItem],
        actions: &mut Vec<Action>,
    ) {
        ui.add_space(S2);
        let n = items.len();
        ui.horizontal(|ui| {
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if n > 1 {
                    let label = format!("Confirm all {n}");
                    let button =
                        widgets::btn(ui, label).on_hover_text("Shift-click skips the confirmation");
                    if button.clicked() {
                        actions.push(Action::ConfirmAll {
                            name: name.to_owned(),
                            ids: items.iter().map(|i| i.speaker.speaker_id).collect(),
                            skip: ui.input(|i| i.modifiers.shift),
                        });
                    }
                }
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    let mut job = egui::text::LayoutJob::default();
                    job.append(
                        name,
                        0.0,
                        egui::TextFormat::simple(theme::semibold(14.0), pal().text),
                    );
                    job.append(
                        &format!("  ·  {}", count(n, "guess", "guesses")),
                        0.0,
                        egui::TextFormat::simple(theme::regular(12.5), pal().text_muted),
                    );
                    job.wrap =
                        egui::text::TextWrapping::truncate_at_width(ui.available_width().max(10.0));
                    ui.add(egui::Label::new(job).selectable(false));
                });
            });
        });
        let open = self.open_groups.contains(&person);
        let limit = if open { n } else { GROUP_PREVIEW };
        for item in items.iter().take(limit) {
            self.card(ui, item, actions);
        }
        if n > GROUP_PREVIEW {
            let label = if open {
                "Show fewer".to_owned()
            } else {
                format!("Show all {n}")
            };
            if widgets::btn_ghost(ui, label).clicked() {
                actions.push(Action::ToggleGroup(person));
            }
        }
    }

    /// One speaker: who and where, their lines to listen to, and the
    /// answers.
    fn card(&mut self, ui: &mut egui::Ui, item: &ReviewItem, actions: &mut Vec<Action>) {
        let speaker = &item.speaker;
        let id = speaker.speaker_id;
        ui.push_id(("review-card", id), |ui| {
            widgets::group(ui, |ui| {
                ui.spacing_mut().item_spacing.y = S2;
                // Who and where, with "Open transcript" on the right.
                ui.horizontal(|ui| {
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        let open =
                            widgets::icon_btn(ui, ph::ARROW_SQUARE_OUT, 16.0, "Open transcript");
                        if open.clicked() {
                            actions.push(Action::Open {
                                meeting_id: speaker.meeting_id,
                                segment_id: speaker.clips.first().map(|c| c.segment_id),
                            });
                        }
                        let skip = widgets::icon_btn(
                            ui,
                            ph::EYE_SLASH,
                            16.0,
                            "Skip this meeting: don't ask about any of its speakers",
                        );
                        if skip.clicked() {
                            actions.push(Action::SkipMeeting(speaker.meeting_id));
                        }
                        ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                            let name = if speaker.auto_labeled {
                                format!("≈ {}", speaker.display_name)
                            } else {
                                speaker.display_name.clone()
                            };
                            // A guess wears its person's colour (as on People);
                            // an unnamed speaker its label's (as in the transcript).
                            let color = match speaker.person_id {
                                Some(id) => {
                                    theme::chip_color(&format!("S{}", id.rem_euclid(8) + 1))
                                }
                                None => theme::chip_color(&speaker.label),
                            };
                            widgets::avatar(ui, &speaker.display_name, color, AVATAR);
                            ui.vertical(|ui| {
                                ui.spacing_mut().item_spacing.y = 1.0;
                                widgets::elide(ui, &name, theme::semibold(14.0), pal().text);
                                widgets::elide(
                                    ui,
                                    &card_meta(item),
                                    theme::regular(12.0),
                                    pal().text_muted,
                                );
                            });
                        });
                    });
                });

                // Their lines.
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for clip in &speaker.clips {
                        let playing = self
                            .clip
                            .as_ref()
                            .is_some_and(|c| c.segment_id == clip.segment_id);
                        if let Some(action) = clip_row(ui, item.audio.as_ref(), clip, playing) {
                            actions.push(action);
                        }
                    }
                    if item.audio.is_none() {
                        ui.add(
                            egui::Label::new(
                                egui::RichText::new("No recording to play for this meeting.")
                                    .font(theme::regular(12.0))
                                    .color(pal().text_faint),
                            )
                            .wrap(),
                        );
                    }
                });

                // The answers.
                let naming = !speaker.auto_labeled || self.correcting.contains(&id);
                if naming {
                    self.name_row(ui, item, actions);
                } else {
                    ui.horizontal_wrapped(|ui| {
                        ui.spacing_mut().item_spacing = egui::vec2(S2, S2);
                        let yes = format!("Yes, it's {}", speaker.display_name);
                        if widgets::btn_primary(ui, yes).clicked() {
                            actions.push(Action::Confirm(id));
                        }
                        if widgets::btn(ui, "No, someone else").clicked() {
                            actions.push(Action::Correct(id));
                        }
                    });
                }
            });
        });
    }

    /// The name field with Save, the closest voice, Don't know (Ask again
    /// when set aside; Don't know and Cancel while
    /// correcting a guess), and people suggestions for what was typed.
    fn name_row(&mut self, ui: &mut egui::Ui, item: &ReviewItem, actions: &mut Vec<Action>) {
        let speaker = &item.speaker;
        let id = speaker.speaker_id;
        let correcting = speaker.auto_labeled;
        let text = self.names.entry(id).or_default();
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = egui::vec2(S2, S2);
            let field_id = egui::Id::new(("review-name", id));
            // Room for Save and a short button beside it down to the narrowest window.
            let width = (ui.available_width() - 150.0).clamp(110.0, FIELD_MAX);
            let hint = if correcting {
                "Who is it then?"
            } else {
                "Who is this?"
            };
            let edit = egui::TextEdit::singleline(text)
                .hint_text(hint)
                .desired_width(width);
            let field = ui.add(widgets::text_input(ui, field_id, edit));
            let label = format!("Name {}", speaker.display_name);
            field.widget_info(|| WidgetInfo::labeled(WidgetType::TextEdit, true, &label));
            if correcting && self.correcting.contains(&id) && !field.has_focus() && text.is_empty()
            {
                // Just switched to correcting: straight into the field.
                if ui.memory(|m| m.focused().is_none()) {
                    field.request_focus();
                }
            }
            let entered = field.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
            let ready = !text.trim().is_empty();
            let save = ui
                .add_enabled_ui(ready, |ui| widgets::btn_primary(ui, "Save"))
                .inner;
            if (entered || save.clicked()) && ready {
                actions.push(Action::Name {
                    speaker_id: id,
                    name: text.clone(),
                });
            }
            if let Some(closest) = item.closest.as_deref().filter(|_| !ready) {
                let button = widgets::btn(ui, format!("{closest}?"))
                    .on_hover_text(format!("Sounds a bit like {closest}"));
                if button.clicked() {
                    actions.push(Action::Name {
                        speaker_id: id,
                        name: closest.to_owned(),
                    });
                }
            }
            if correcting {
                let unknown = widgets::btn_ghost(ui, "Don't know").on_hover_text(format!(
                    "Not {}, and you don't know who: set aside, and never guessed as {} again",
                    speaker.display_name, speaker.display_name
                ));
                if unknown.clicked() {
                    actions.push(Action::Reject(id));
                }
                if widgets::btn_ghost(ui, "Cancel").clicked() {
                    actions.push(Action::CancelCorrect(id));
                }
            } else if speaker.dismissed {
                if widgets::btn_ghost(ui, "Ask again").clicked() {
                    actions.push(Action::AskAgain(id));
                }
            } else {
                let unknown = widgets::btn_ghost(ui, "Don't know")
                    .on_hover_text("Set aside: no longer counted as needing review");
                if unknown.clicked() {
                    actions.push(Action::DontKnow(id));
                }
            }
        });
        let names = suggestions(&self.people, text);
        if !names.is_empty() {
            ui.horizontal_wrapped(|ui| {
                ui.spacing_mut().item_spacing = egui::vec2(S1, S1);
                ui.label(
                    egui::RichText::new("Known:")
                        .font(theme::regular(12.0))
                        .color(pal().text_faint),
                );
                for name in names {
                    if widgets::btn_ghost(ui, name)
                        .on_hover_text(format!("Name them {name}"))
                        .clicked()
                    {
                        actions.push(Action::Name {
                            speaker_id: id,
                            name: name.to_owned(),
                        });
                    }
                }
            });
        }
    }
}

/// The page title with Back, and what the page is for.
fn header(ui: &mut egui::Ui, actions: &mut Vec<Action>) {
    ui.horizontal(|ui| {
        if widgets::icon_btn(ui, ph::ARROW_LEFT, 16.0, "Back to People").clicked() {
            actions.push(Action::Back);
        }
        widgets::elide(ui, "Review speakers", theme::semibold(18.0), pal().text);
    });
    ui.add(
        egui::Label::new(
            egui::RichText::new(
                "Listen to a few lines and say who it is. Each answer teaches Witness the voice for later meetings.",
            )
            .font(theme::regular(13.0))
            .color(pal().text_muted),
        )
        .wrap(),
    );
}

/// One line to listen to: the play disc, its time and its text (elided),
/// the whole row a button. Without a recording it is plain text.
fn clip_row(
    ui: &mut egui::Ui,
    audio: Option<&PathBuf>,
    clip: &SpeakerClip,
    playing: bool,
) -> Option<Action> {
    let time = fmt_ts(clip.start_ms);
    let quote = format!("\u{201c}{}\u{201d}", clip.text.trim());
    let Some(audio) = audio else {
        ui.horizontal(|ui| {
            ui.label(
                egui::RichText::new(&time)
                    .font(theme::regular(12.0))
                    .color(pal().text_faint),
            );
            widgets::elide(ui, &quote, theme::regular(13.0), pal().text_muted);
        });
        return None;
    };
    // A compact flat row (the kit's list_row padding is for list items):
    // the disc, the time, the elided quote; fill while playing, the hover
    // pill otherwise.
    let width = ui.available_width();
    let (rect, row) = ui.allocate_exact_size(egui::vec2(width, CLIP_ROW), Sense::click());
    if ui.is_rect_visible(rect) {
        let hovered = row.hovered();
        let painter = ui.painter();
        if playing {
            painter.rect_filled(rect, egui::CornerRadius::same(theme::R_MD), pal().bg_active);
        } else if hovered {
            widgets::paint_hover_pill(ui, rect);
        }
        let disc = egui::pos2(rect.left() + S2 + DISC / 2.0, rect.center().y);
        paint_clip_disc(painter, disc, playing, hovered);
        let mut x = disc.x + DISC / 2.0 + S2;
        let time_galley =
            painter.layout_no_wrap(time.clone(), theme::regular(12.0), pal().text_faint);
        painter.galley(
            egui::pos2(x, rect.center().y - time_galley.size().y / 2.0),
            time_galley.clone(),
            pal().text_faint,
        );
        x += time_galley.size().x + S2;
        let color: Color32 = if playing {
            pal().text
        } else {
            pal().text_muted
        };
        let mut job =
            egui::text::LayoutJob::simple_singleline(quote.clone(), theme::regular(13.0), color);
        job.wrap = egui::text::TextWrapping::truncate_at_width((rect.right() - S2 - x).max(10.0));
        let text = painter.layout_job(job);
        let elided = text.elided;
        painter.galley(
            egui::pos2(x, rect.center().y - text.size().y / 2.0),
            text,
            color,
        );
        if row.has_focus() && widgets::focus_visible(ui.ctx()) {
            painter.rect_stroke(
                rect,
                egui::CornerRadius::same(theme::R_MD),
                Stroke::new(2.0, pal().focus),
                egui::StrokeKind::Inside,
            );
        }
        if elided && hovered {
            row.clone().on_hover_text(clip.text.trim());
        }
    }
    let label = if playing {
        format!("Stop the line at {time}")
    } else {
        format!("Play the line at {time}: {}", clip.text.trim())
    };
    row.widget_info(|| WidgetInfo::labeled(WidgetType::Button, true, &label));
    if row.clicked() {
        return Some(if playing {
            Action::Stop
        } else {
            Action::Play {
                audio: audio.clone(),
                clip: clip.clone(),
            }
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use witness_core::db::ReviewSpeaker;

    fn person(id: i64, name: &str) -> PersonInfo {
        PersonInfo {
            id,
            name: name.into(),
            sample_seconds: 10.0,
            created_at: String::new(),
        }
    }

    fn item(id: i64, name: &str, person_id: Option<i64>) -> ReviewItem {
        ReviewItem {
            speaker: ReviewSpeaker {
                speaker_id: id,
                meeting_id: id * 10,
                meeting_title: format!("Meeting {id}"),
                started_at: "2026-08-01T09:00:00Z".into(),
                label: "S1".into(),
                display_name: name.into(),
                person_id,
                auto_labeled: person_id.is_some(),
                talk_ms: 60_000,
                has_audio: true,
                dismissed: false,
                clips: Vec::new(),
            },
            audio: None,
            closest: None,
        }
    }

    #[test]
    fn clips_stop_at_their_end_and_give_way_to_other_seeks() {
        let clip = ClipPlay::new(1, 10_000, 14_000);
        assert_eq!(clip.step(true, 10_000), ClipStep::Playing);
        assert_eq!(clip.step(true, 13_999), ClipStep::Playing);
        assert_eq!(clip.step(true, 14_000), ClipStep::Stop);
        assert_eq!(clip.step(false, 12_000), ClipStep::Over);
        // The user clicked another line.
        assert_eq!(clip.step(true, 2_000), ClipStep::Over);
        assert_eq!(clip.step(true, 40_000), ClipStep::Over);
        // Long lines are cut.
        let long = ClipPlay::new(2, 0, 90_000);
        assert_eq!(long.end_ms, CLIP_MAX_MS as u64);
        assert_eq!(long.step(true, CLIP_MAX_MS as u64), ClipStep::Stop);
    }

    #[test]
    fn suggestions_need_text_and_skip_the_exact_name() {
        let people = [person(1, "Alice"), person(2, "Alicia"), person(3, "Bob")];
        assert!(suggestions(&people, "  ").is_empty());
        assert_eq!(suggestions(&people, "ali"), vec!["Alice", "Alicia"]);
        // The exact name (any case) is what was typed already.
        assert!(suggestions(&people, "alice").is_empty());
        assert_eq!(suggestions(&people, "B"), vec!["Bob"]);
    }

    #[test]
    fn guesses_group_by_person_most_first() {
        let items = [
            item(1, "Speaker 1", None),
            item(2, "Bob", Some(20)),
            item(3, "Alice", Some(10)),
            item(4, "Alice", Some(10)),
            item(5, "Carol", Some(30)),
        ];
        let refs: Vec<&ReviewItem> = items.iter().collect();
        let groups = guess_groups(&refs);
        let summary: Vec<(i64, &str, usize)> =
            groups.iter().map(|g| (g.0, g.1, g.2.len())).collect();
        assert_eq!(
            summary,
            vec![(10, "Alice", 2), (20, "Bob", 1), (30, "Carol", 1)]
        );
    }
}
