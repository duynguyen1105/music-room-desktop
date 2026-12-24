//! Listen together: the page (start, join, the room), the host sending its playback
//! to the room, and guests following it. The connection itself is `crate::jam`.

use std::hash::{Hash, Hasher};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use egui::{Align2, Color32, Pos2, Rect, RichText, Sense, Ui, Vec2, pos2, vec2};

use super::pages::{divider, page_title, section_label, setting_row, settings_card};
use super::queue::Entry;
use super::widgets::{icon_at, menu_action, menu_body, menu_choice, menu_divider, menu_popup, more_button, pill, text_at};
use super::{Action, App, Page};
use crate::audio::AudioCmd;
use crate::jam::{ChatMsg, Cmd, Event, GuestCap, Jam, Member, QueueEntry, RoomState, Tick};
use crate::model::{Target, Track};
use crate::theme::{self, icon};

/// Guests further than this from the host jump to where the host is.
const MAX_DRIFT: Duration = Duration::from_millis(350);
/// A song with no more than this left was ending when the host moved on: the longest
/// crossfade a host can have, and some for a guest playing a little behind.
const ENDING: Duration = Duration::from_secs(super::CROSSFADE_MAX as u64 + 3);
/// How far from the host a guest may be while it crossfades, which a seek would end.
const FADE_DRIFT: Duration = Duration::from_secs(3);
/// How long a guest's song plays on for the host's next one to start before it stops
/// anyway: as long as a song waits for the next to load anywhere else.
const FADE_WAIT: Duration = Duration::from_secs(3);
/// The host re-sends its position this often while playing, so drift gets corrected.
const TICK_EVERY: Duration = Duration::from_secs(15);
/// Songs before / after the current one sent to guests (liked-songs queues are huge).
const BEFORE: usize = 20;
const AFTER: usize = 100;

/// How the host keeps the jam's queue in order (#510).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Order {
    /// As songs come in: people's after the current song, ahead of autoplay's.
    #[default]
    Added,
    /// People's songs take turns, and new ones join the turns as they come in.
    ByListener,
}

#[derive(Default)]
pub struct Session {
    conn: Option<Jam>,
    /// We started the room (until the server says who the host is).
    created: bool,
    welcomed: bool,
    reconnecting: bool,
    you: String,
    host: String,
    control: bool,
    /// Guests may add songs.
    queue: bool,
    /// Songs one guest may have waiting: the host picks it, guests get it with the state.
    guest_waiting: GuestCap,
    members: Vec<Member>,
    /// Host: how the queue is kept in order.
    pub order: Order,
    /// Host: the latest Play next, which By listener leaves next.
    next: Option<String>,
    /// The code typed on the page.
    code_input: String,
    /// The name others see (saved); empty: the account's name.
    pub name: String,
    /// This computer's lasting id in rooms (saved), by which the server knows the owner.
    pub uid: String,
    /// Rooms joined before, the latest first (saved): one click back in, after an update say.
    pub recent: Vec<String>,
    /// The room's repeat, which the Repeat buttons show in a room.
    pub repeat: super::Repeat,
    /// The room's owner (name, and member id while they're in it), whether that's us, and
    /// whether everyone may reorder and remove songs.
    room_owner: Option<String>,
    room_owner_id: Option<String>,
    own_room: bool,
    edit: bool,
    error: Option<String>,
    /// The room's chat, oldest first (shared with the web page), and what's typed.
    chat: Vec<ChatMsg>,
    chat_input: String,
    /// No beep for others' messages, no voice for an @mention (kept between rooms).
    chat_muted: bool,
    /// The room page shows the playing song's video beside the chat, as the web page
    /// does, unless hidden here (for this listener only, kept between runs).
    pub video_hidden: bool,
    /// Others' messages since the room's page was last on screen (the sidebar shows them).
    pub unread: usize,
    /// The new name being typed, while changing it.
    renaming: Option<String>,
    /// Put the cursor in the rename box / the chat box on the next frame.
    rename_focus: bool,
    chat_focus: bool,
    /// Scroll the chat to its latest line on the next frame.
    chat_jump: bool,

    // host
    /// Fingerprint of the last state sent, and where playback was then.
    sent_sig: u64,
    sent: Option<(Tick, Instant)>,
    /// Index in our queue of the first song sent (guests' indexes are relative to it).
    sent_from: usize,

    // guest
    /// The host's latest position.
    last: Option<(Tick, Instant)>,
    /// The song we started for the room, and when we asked for it.
    loaded: Option<String>,
    /// The last song reported to YouTube as played, so pauses don't count it twice.
    reported: Option<String>,
    load_started: Option<Instant>,
    /// Since when our song has played on for the host's next one to start, to fade into it.
    fade_wait: Option<Instant>,
    /// When the crossfade into the song we started for the room is over.
    fading: Option<Instant>,
    /// How long songs take to start here, so they're opened that far ahead.
    load_ms: u64,
    /// Steps of the YTM_JAM_SCRIPT dev hook already run.
    script_done: usize,
}

impl Session {
    pub fn active(&self) -> bool {
        self.conn.is_some()
    }

    pub fn is_host(&self) -> bool {
        self.active() && if self.welcomed { self.you == self.host } else { self.created }
    }

    /// In a room someone else hosts: playback follows the host.
    pub fn guest(&self) -> bool {
        self.active() && !self.is_host()
    }

    /// A guest the host hasn't let control playback.
    pub fn guest_without_control(&self) -> bool {
        self.guest() && !self.control
    }

    /// The room's playback speed, which a guest plays at too (1 outside a room).
    pub fn rate(&self) -> f32 {
        if !self.guest() {
            return 1.0;
        }
        self.last.as_ref().and_then(|(t, _)| t.rate).unwrap_or(1.0)
    }

    /// The room's code, once it has let you in.
    pub fn code(&self) -> Option<&str> {
        self.conn.as_ref().filter(|_| self.welcomed).map(|c| c.code.as_str())
    }

    pub fn member_count(&self) -> usize {
        self.members.len()
    }

    /// Songs can be added to the room from here.
    pub fn can_add(&self) -> bool {
        self.active() && (self.is_host() || self.queue)
    }

    /// The room's queue can be reordered and its songs removed from here.
    pub fn can_edit(&self) -> bool {
        self.active() && (self.is_host() || self.own_room || self.edit)
    }

    fn leave(&mut self) {
        // is_host() depends on conn still being present.
        let host = self.is_host();
        if let Some(c) = self.conn.take() {
            if host {
                c.end();
            }
            c.leave();
        }
    }
}

fn my_name(app: &App) -> String {
    [Some(app.jam.name.clone()), app.account_name.clone()]
        .into_iter()
        .flatten()
        .map(|n| n.trim().to_owned())
        .find(|n| !n.is_empty())
        .unwrap_or_else(|| crate::tr!("jam-guest").to_owned())
}

/// A new session, keeping what the page holds (the typed code, the name, chat sounds on or off).
fn fresh(app: &mut App, created: bool) {
    let code_input = std::mem::take(&mut app.jam.code_input);
    let name = std::mem::take(&mut app.jam.name);
    let uid = std::mem::take(&mut app.jam.uid);
    let recent = std::mem::take(&mut app.jam.recent);
    let (chat_muted, video_hidden) = (app.jam.chat_muted, app.jam.video_hidden);
    app.jam = Session { created, code_input, name, uid, recent, queue: true, edit: true, load_ms: 800, chat_muted, video_hidden, ..Default::default() };
}

/// Put `code` first in the recent rooms, once, keeping the latest few.
fn remember(recent: &mut Vec<String>, code: &str) {
    recent.retain(|c| c != code);
    recent.insert(0, code.to_owned());
    recent.truncate(8);
}

pub fn start(app: &mut App) {
    start_with(app, crate::jam::new_code());
}

fn start_with(app: &mut App, code: String) {
    leave(app);
    fresh(app, true);
    app.jam.conn = Some(Jam::start(&app.backend, code, true, my_name(app), app.jam.uid.clone()));
    // Guests get the host's exact upload: a song version standing in for a music video
    // goes back to the video, from the same point.
    app.play_listed_upload();
}

pub fn join(app: &mut App, code: &str) {
    let Some(code) = crate::jam::normalize_code(code) else {
        app.jam.error = Some(crate::tr!("jam-code-length").into());
        return;
    };
    if app.jam.conn.as_ref().is_some_and(|c| c.code == code) {
        return;
    }
    leave(app);
    // A guest plays at the host's position: where the track playing here was left is noted now.
    app.note_where_left();
    app.left_from = None;
    fresh(app, false);
    app.jam.conn = Some(Jam::start(&app.backend, code, false, my_name(app), app.jam.uid.clone()));
    app.play_listed_upload();
}

/// Leave the room (the host ends it for everyone). Playback carries on locally.
pub fn leave(app: &mut App) {
    let active = app.jam.active();
    app.jam.leave();
    fresh(app, false);
    if active {
        for entry in &mut app.queue.entries {
            entry.jam = None;
        }
        forget_queue_actions(app);
    }
    // A guest's queue was the host's: hidden explicit songs leave it.
    app.queue.drop_explicit();
}

/// Dev hooks: YTM_JAM_HOST=<code> starts a room with that code, YTM_JAM_JOIN=<code> joins one.
pub fn dev_hooks(app: &mut App) {
    if let Some(code) = super::dev_var("YTM_JAM_HOST").and_then(crate::jam::normalize_code) {
        app.go(Page::Jam);
        start_with(app, code);
    } else if let Some(code) = super::dev_var("YTM_JAM_JOIN") {
        app.go(Page::Jam);
        join(app, code);
    }
}

/// Dev hook: YTM_JAM_SCRIPT="<secs>:<action>,…" presses buttons at those app times, as
/// whoever this instance is (a guest's go to the host as requests). Actions: skip, prev,
/// toggle, seek=<secs>, add=<videoId> (titled with it), control=on|off, queue=on|off, the
/// host's order=added|listener, shuffle and cap=<songs>|unlimited, and say=<text> in the
/// room's chat.
pub fn dev_script(app: &mut App, ctx: &egui::Context, now: f64) {
    let Some(script) = super::dev_var("YTM_JAM_SCRIPT") else { return };
    for (i, step) in script.split(',').enumerate() {
        let Some((t, act)) = step.split_once(':') else { continue };
        let Ok(t) = t.parse::<f64>() else { continue };
        if i < app.jam.script_done {
            continue;
        }
        if now < t {
            // A paused app doesn't redraw on its own.
            ctx.request_repaint_after(Duration::from_secs_f64(t - now));
            break;
        }
        app.jam.script_done = i + 1;
        log::info!("jam: script {act}");
        match act {
            "skip" => app.next(),
            "prev" => app.prev(),
            "toggle" => app.toggle(),
            "control=on" => set_control(app, true, app.jam.queue),
            "control=off" => set_control(app, false, app.jam.queue),
            "queue=on" => set_control(app, app.jam.control, true),
            "queue=off" => set_control(app, app.jam.control, false),
            "order=added" => set_order(app, Order::Added),
            "order=listener" => set_order(app, Order::ByListener),
            "shuffle" => shuffle_once(app),
            "cap=unlimited" => app.jam.guest_waiting = GuestCap::UNLIMITED,
            a if a.starts_with("cap=") => {
                if let Ok(n) = a[4..].parse() {
                    app.jam.guest_waiting = GuestCap::songs(n);
                }
            }
            a if a.starts_with("add=") => {
                let track = crate::model::Track { id: a[4..].to_owned(), title: a[4..].to_owned(), artists: vec![], ..Default::default() };
                app.apply(Action::Enqueue(track));
            }
            a if a.starts_with("seek=") => {
                if let Ok(s) = a[5..].parse() {
                    app.apply(Action::Seek(s));
                }
            }
            a if a.starts_with("say=") => {
                if let Some(c) = &app.jam.conn {
                    c.chat(&a[4..]);
                }
            }
            _ => {}
        }
    }
}

/// A link (or a code from another launch) asked to join a room: its code is filled in on
/// the page, and joining waits for Join, so a web page can't put anyone in a room.
pub fn open_link(app: &mut App, code: String) {
    app.go(Page::Jam);
    let normalized = crate::jam::normalize_code(&code);
    if normalized.is_some() && app.jam.conn.as_ref().map(|c| Some(&c.code)) == Some(normalized.as_ref()) {
        return;
    }
    app.jam.code_input = normalized.unwrap_or(code);
    app.jam.error = None;
    if app.jam.conn.is_some() {
        app.toast(crate::tr!("jam-leave-before-joining"));
    }
}

/// Every frame: handle what arrived, then (host) send changes or (guest) catch up.
pub fn tick(app: &mut App) {
    let Some(conn) = &app.jam.conn else { return };
    let mut events = Vec::new();
    while let Some(e) = conn.try_recv() {
        events.push(e);
    }
    for e in events {
        on_event(app, e);
    }
    if !app.jam.welcomed || app.jam.reconnecting {
        return;
    }
    if app.jam.is_host() {
        host_send(app);
    } else {
        guest_follow(app);
    }
}

fn on_event(app: &mut App, e: Event) {
    let s = &mut app.jam;
    match e {
        Event::Welcome { you, host, control, queue, members } => {
            let rejoin = s.welcomed;
            s.welcomed = true;
            s.reconnecting = false;
            s.error = None;
            s.you = you;
            s.host = host;
            s.control = control;
            s.queue = queue;
            s.members = members;
            if let Some(code) = s.conn.as_ref().map(|c| c.code.clone()) {
                remember(&mut s.recent, &code);
            }
            // Send our state straight away when hosting.
            s.sent_sig = 0;
            if !rejoin && s.created {
                app.toast(crate::tr!("jam-started"));
            } else if !rejoin {
                app.toast(crate::tr!("jam-joined"));
            }
        }
        Event::Members { host, members } => {
            let promoted = s.you != s.host && host == s.you;
            s.host = host;
            s.members = members;
            if promoted {
                s.sent_sig = 0;
                // The queue is ours now: hidden explicit songs leave it.
                app.queue.drop_explicit();
                app.toast(crate::tr!("jam-became-host"));
            }
        }
        Event::Control { on, queue } => {
            s.control = on;
            s.queue = queue;
        }
        Event::Room { owner, owner_id, you, edit } => {
            s.room_owner = owner;
            s.room_owner_id = owner_id;
            s.own_room = you;
            s.edit = edit;
        }
        Event::State(state, at) => {
            if s.is_host() {
                return;
            }
            if let Some(mode) = state.repeat.as_deref() {
                s.repeat = match mode {
                    "all" => super::Repeat::All,
                    "one" => super::Repeat::One,
                    _ => super::Repeat::Off,
                };
            }
            // Kept if we become host, so the room's cap stays as it was.
            s.guest_waiting = state.guest_waiting;
            apply_state(app, state, at);
        }
        Event::Tick(t, at) => {
            if s.is_host() {
                return;
            }
            app.jam.last = Some((t, at));
            sync(app);
        }
        Event::Req { from, name, cmd } => {
            log::info!("jam: {name} asks {cmd:?}");
            host_request(app, from, name, cmd);
        }
        Event::Notice(m) => {
            log::info!("jam: {m}");
            app.toast(m);
        }
        Event::Reconnecting => s.reconnecting = true,
        Event::Closed(msg) => {
            let first = !s.welcomed;
            leave(app);
            if first {
                app.jam.error = Some(msg);
            } else {
                app.toast(msg);
            }
        }
        Event::History(msgs) => s.chat = msgs,
        Event::Chat(m) => {
            let me = my_name(app).to_lowercase();
            let mine = !m.bot && m.by.to_lowercase() == me;
            // A link or a /command is for the DJ, not for people: no sound for those.
            let talk = !m.text.trim_start().starts_with('/') && !m.text.contains("://");
            let mention = !mine && !m.bot && m.text.to_lowercase().contains(&format!("@{me}"));
            if !app.jam.chat_muted && !mine && !m.bot && talk {
                chime(mention);
            }
            if app.page != Page::Jam {
                if mention {
                    app.toast(format!("{}: {}", m.by, m.text));
                }
                if !mine && !m.bot {
                    app.jam.unread += 1;
                }
            }
            let chat = &mut app.jam.chat;
            chat.push(m);
            // The server keeps 50; a long session here keeps a little more.
            if chat.len() > 200 {
                chat.remove(0);
            }
        }
        Event::Reactions { id, reactions } => {
            if let Some(m) = s.chat.iter_mut().find(|m| m.id.as_deref() == Some(id.as_str())) {
                m.reactions = reactions;
            }
        }
    }
}

// ------------------------------------------------------------------------ host

/// The part of the queue the room sees, the playing song's position, and a signature
/// of what would be sent: it runs every frame, so the state itself is only built
/// (`host_state`) when the signature changed.
fn host_tick(app: &App) -> (std::ops::Range<usize>, Tick, u64) {
    let index = app.queue.index.unwrap_or(0);
    let from = index.saturating_sub(BEFORE);
    let to = (index + AFTER).min(app.queue.entries.len()).max(from);
    let vid = app.current().map(|t| t.id.clone()).unwrap_or_default();
    let (pos, playing) = match app.resume_at {
        Some(at) => (at, false),
        None => (app.audio.status.position(), app.playing()),
    };
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for entry in app.queue.entries.get(from..to).unwrap_or_default() {
        entry.track.id.hash(&mut h);
        entry.jam.hash(&mut h);
    }
    (index - from).hash(&mut h);
    vid.hash(&mut h);
    playing.hash(&mut h);
    app.generation.hash(&mut h);
    app.jam.guest_waiting.hash(&mut h);
    (from..to, Tick { vid, pos: pos.as_millis() as u64, playing, rate: None }, h.finish() | 1)
}

fn host_state(rows: &[Entry], index: usize, tick: &Tick, guest_waiting: GuestCap) -> RoomState {
    let queue = rows.iter().map(|e| e.track.clone()).collect();
    let by = rows.iter().filter_map(|e| Some((e.track.id.clone(), e.jam.as_ref()?.by.clone()?))).collect();
    let owner = rows.iter().filter_map(|e| Some((e.track.id.clone(), e.jam.as_ref()?.owner.clone()))).collect();
    let entries = if rows.iter().any(|e| e.jam.is_some()) {
        rows.iter().map(|e| e.jam.as_deref().cloned()).collect()
    } else {
        Vec::new()
    };
    RoomState { queue, index, by, owner, entries, vid: tick.vid.clone(), pos: tick.pos, playing: tick.playing, rate: None, repeat: None, guest_waiting }
}

fn host_send(app: &mut App) {
    let (range, tick, sig) = host_tick(app);
    let now = Instant::now();
    if app.jam.conn.is_none() {
        return;
    }
    let state = (sig != app.jam.sent_sig).then(|| {
        let index = app.queue.index.unwrap_or(0) - range.start;
        host_state(app.queue.entries.get(range).unwrap_or_default(), index, &tick, app.jam.guest_waiting)
    });
    let s = &mut app.jam;
    let Some(conn) = &s.conn else { return };
    if let Some(state) = state {
        log::info!(
            "jam: sending state ({} songs, {} KB, {} at {} ms, playing {})",
            state.queue.len(),
            serde_json::to_vec(&state).map_or(0, |v| v.len() / 1024),
            state.vid,
            state.pos,
            state.playing
        );
        conn.send_state(&state);
        s.sent_sig = sig;
        s.sent_from = app.queue.index.unwrap_or(0).saturating_sub(BEFORE);
        s.sent = Some((tick, now));
        return;
    }
    // A song still loading has no real position yet: send once it plays.
    if app.buffering {
        return;
    }
    let Some((sent, at)) = &s.sent else { return };
    // A seek: the position moved away from where it should be.
    let expected = sent.position_at(*at).as_millis() as i64;
    let jumped = (expected - tick.pos as i64).abs() > 1500;
    if jumped || (tick.playing && at.elapsed() >= TICK_EVERY) {
        log::debug!("jam: sending tick at {} ms", tick.pos);
        conn.send_tick(&tick);
        s.sent = Some((tick, now));
    }
}

/// The songs after the current one.
fn upcoming(app: &App) -> &[Entry] {
    let start = app.queue.index.map_or(0, |i| i + 1);
    app.queue.entries.get(start..).unwrap_or_default()
}

/// The cap, when `member` already has that many songs in `upcoming`: they can't add more.
fn cap_reached(upcoming: &[Entry], member: &str, cap: GuestCap) -> Option<u32> {
    cap.limit().filter(|&n| owned_count(upcoming, member) >= n as usize)
}

/// Songs in `entries` that `member` added.
fn owned_count(entries: &[Entry], member: &str) -> usize {
    entries.iter().filter(|e| e.jam.as_ref().is_some_and(|j| j.owner == member)).count()
}

fn host_request(app: &mut App, from: String, name: String, cmd: Cmd) {
    if !app.jam.is_host() {
        return;
    }
    if let Cmd::Add { track } | Cmd::Next { track } = &cmd {
        // The host's setting decides what the jam plays.
        if app.hide_explicit && track.explicit {
            app.toast(crate::tr!("jam-explicit-skipped", name = name.as_str()));
            return;
        }
        // Their app checks this too; two adds can cross the latest state, though.
        if from != app.jam.you
            && let Some(cap) = cap_reached(upcoming(app), &from, app.jam.guest_waiting)
        {
            log::info!("jam: {name} already has {cap} songs waiting");
            return;
        }
    }
    match cmd {
        Cmd::Add { track } | Cmd::Next { track } if track.id.is_empty() => {}
        Cmd::Add { track } => {
            app.toast(crate::tr!("jam-guest-added", name = name.as_str(), title = track.title.as_str()));
            let entry = Entry::new(track, Some(QueueEntry::new(from, Some(name))));
            let Some(i) = app.queue.index else {
                app.queue.enqueue(entry);
                app.play_current();
                return;
            };
            // After the current song and the other songs people added, ahead of autoplay. In
            // By listener at the end, after their other songs, for the turns to place it.
            let mut at = if app.jam.order == Order::ByListener { app.queue.entries.len() } else { i + 1 };
            while app.queue.entries.get(at).is_some_and(|e| e.jam.is_some()) {
                at += 1;
            }
            app.queue.insert_at(at, entry);
            app.prefetch_next();
            reorder(app);
        }
        Cmd::Next { track } => {
            app.toast(crate::tr!("jam-guest-queued-next", name = name.as_str(), title = track.title.as_str()));
            let jam = QueueEntry::new(from, Some(name));
            app.jam.next = Some(jam.id.clone());
            if app.queue.play_next(Entry::new(track, Some(jam))) {
                app.play_current();
            } else {
                app.prefetch_next();
            }
            reorder(app);
        }
        // The server only passes these on while guests may control playback.
        Cmd::Toggle => app.toggle(),
        Cmd::Skip => app.next(),
        Cmd::Prev => app.prev(),
        Cmd::Seek { pos } => app.apply(Action::Seek(pos as f32 / 1000.0)),
        Cmd::Jump { index } => {
            if let Some(i) = jump_target(app.jam.sent_from, index, app.queue.entries.len()) {
                app.queue.index = Some(i);
                app.queue.drop_explicit();
                app.play_current();
            }
        }
        // Music Room's server hosts every room and does these itself; no app is asked.
        Cmd::Move { .. } | Cmd::Remove { .. } | Cmd::Clear | Cmd::Shuffle | Cmd::Repeat { .. } => {}
    }
}

/// Songs the host adds have their own turn even if a guest queued the same song.
pub fn host_entry(app: &mut App, track: Track, next: bool) -> Entry {
    if !app.jam.is_host() || app.jam.you.is_empty() {
        return track.into();
    }
    let jam = QueueEntry::new(app.jam.you.clone(), None);
    if next {
        app.jam.next = Some(jam.id.clone());
    }
    Entry::new(track, Some(jam))
}

/// Host: the songs people queued, the host too, that haven't played yet, for `requeue`.
pub fn to_come(app: &App) -> Vec<Entry> {
    if app.jam.is_host() { app.queue.jam_to_come() } else { Vec::new() }
}

/// Host: a list played in the queue's place goes on after the songs people had queued,
/// which stay next, as they do for a song clicked (#774).
pub fn requeue(app: &mut App, queued: Vec<Entry>) {
    if queued.is_empty() {
        return;
    }
    app.queue.add_many(queued, true);
    reorder(app);
}

/// Host: keep the queue in `order` from now on. As added keeps the order it has. By
/// listener turns the player's Shuffle off (keeping the order), which would reshuffle
/// the playlist's next pages and, turned off, put back the order from before.
pub fn set_order(app: &mut App, order: Order) {
    app.jam.order = order;
    if order == Order::ByListener {
        app.queue.clear_shuffle();
    }
    reorder(app);
}

/// Host: the songs after the current one shuffled, once, the player's Shuffle off as for
/// By listener. New songs then go in as added (By listener would only put its turns back).
pub fn shuffle_once(app: &mut App) {
    let from = app.queue.index.map_or(0, |i| i + 1).min(app.queue.entries.len());
    // The songs to come come back in another order: nothing stays picked.
    app.queue.sel.clear();
    let (done, rest) = app.queue.entries.split_at_mut(from);
    super::shuffle(rest, done, |e| &e.track);
    app.queue.clear_shuffle();
    app.jam.order = Order::Added;
    app.jam.next = None;
    app.prefetch_next();
}

/// By listener: the songs after the current one, and after the latest Play next, put in
/// turns (`by_listener`) from the one after whoever added the song playing.
pub fn reorder(app: &mut App) {
    let (s, q) = (&mut app.jam, &mut app.queue);
    if s.order != Order::ByListener || !s.is_host() {
        return;
    }
    let mut from = q.index.map_or(0, |i| i + 1);
    let after = q.current_entry().and_then(|e| e.jam.as_ref()).map(|j| j.owner.as_str());
    if s.next.is_some() && s.next.as_deref() == q.entries.get(from).and_then(Entry::jam_id) {
        from += 1;
    } else {
        s.next = None;
    }
    let Some(rest) = q.entries.get(from..) else { return };
    let owners: Vec<Option<&str>> = rest.iter().map(|e| e.jam.as_ref().map(|j| j.owner.as_str())).collect();
    let listeners: Vec<&str> = s.members.iter().map(|m| m.id.as_str()).collect();
    let order = by_listener(&owners, &listeners, after);
    if order.iter().enumerate().all(|(i, &j)| i == j) {
        return;
    }
    // The songs to come come back in turns: nothing stays picked.
    q.sel.clear();
    let mut rest: Vec<Option<_>> = q.entries.drain(from..).map(Some).collect();
    q.entries.extend(order.into_iter().filter_map(|j| rest[j].take()));
    app.prefetch_next();
}

/// Host: a new queue replaced all or part of the old one.
pub fn queue_replaced(app: &mut App) {
    if app.jam.is_host() {
        forget_queue_actions(app);
    }
}

fn forget_queue_actions(app: &mut App) {
    app.jam.next = None;
    // An undo of the queue from before would bring back songs no one added now.
    if matches!(app.undo, Some(super::undo::Undo::Queue(_))) {
        app.undo = None;
    }
}

/// Host: the queue came back shuffled or not (a playlist's Shuffle, an undo). The player's
/// Shuffle is an order of the host's own, which By listener would undo, so then the order
/// goes back to As added; otherwise By listener puts it in turns again.
pub fn queue_came_back(app: &mut App) {
    if app.queue.shuffled() {
        app.jam.order = Order::Added;
    }
    reorder(app);
}

/// By listener's order for songs added by `owners` (member IDs; None for the playlist's
/// and autoplay's): one song from each listener in turn, each one's in the order they
/// were, skipping anyone with none left, then the songs no one added, as they were. The
/// turns go in `listeners`' order, from the one after `after` (whose song plays now);
/// people who left keep a turn, after them (by ID, so in the same order each time),
/// `after` too if they left.
/// Indexes into `owners`.
fn by_listener(owners: &[Option<&str>], listeners: &[&str], after: Option<&str>) -> Vec<usize> {
    let mut left: Vec<&str> = owners.iter().flatten().copied().chain(after).filter(|o| !listeners.contains(o)).collect();
    left.sort_unstable();
    left.dedup();
    let mut turns: Vec<&str> = listeners.to_vec();
    turns.extend(left);
    if let Some(p) = after.and_then(|a| turns.iter().position(|t| *t == a)) {
        turns.rotate_left(p + 1);
    }
    let mut songs = vec![std::collections::VecDeque::new(); turns.len()];
    let mut unowned = Vec::new();
    for (i, o) in owners.iter().enumerate() {
        match o.and_then(|o| turns.iter().position(|t| *t == o)) {
            Some(t) => songs[t].push_back(i),
            None => unowned.push(i),
        }
    }
    let mut out = Vec::with_capacity(owners.len());
    while out.len() + unowned.len() < owners.len() {
        out.extend(songs.iter_mut().filter_map(|s| s.pop_front()));
    }
    out.extend(unowned);
    out
}

/// Host, above the queue: how it's kept in order, and Shuffle once.
pub fn order_row(app: &mut App, ui: &mut Ui, pad: f32) {
    ui.horizontal(|ui| {
        ui.add_space(pad);
        let modes = [
            (Order::Added, crate::tr!("jam-order-added"), crate::tr!("jam-order-added-desc")),
            (Order::ByListener, crate::tr!("jam-order-by-listener"), crate::tr!("jam-order-by-listener-desc")),
        ];
        for (order, label, desc) in modes {
            if super::widgets::chip(ui, label, app.jam.order == order).on_hover_text(desc).clicked() {
                set_order(app, order);
            }
        }
        if super::widgets::icon_button(ui, icon::SHUFFLE, 14.0, crate::tr!("jam-shuffle-once"), false).clicked() {
            shuffle_once(app);
        }
    });
}

/// Where a guest's jump goes in the host's queue: `index` counts from the first song the
/// guests were sent (`sent_from`). None past the queue's end, including for an index too
/// large to add, which a guest's app can send as it likes.
fn jump_target(sent_from: usize, index: usize, len: usize) -> Option<usize> {
    sent_from.checked_add(index).filter(|&i| i < len)
}

/// Host: what guests may do (control playback, add songs).
fn set_control(app: &mut App, on: bool, queue: bool) {
    app.jam.control = on;
    app.jam.queue = queue;
    if let Some(c) = &app.jam.conn {
        c.set_control(on, queue);
    }
}

// ----------------------------------------------------------------------- guest

fn apply_state(app: &mut App, state: RoomState, at: Instant) {
    let tick = Tick { vid: state.vid.clone(), pos: state.pos, playing: state.playing, rate: state.rate };
    app.queue_source = None;
    app.queue_list = None;
    app.queue.fill = None;
    // The host's queue, in the host's order.
    app.queue.clear_shuffle();
    // The host's rows replace the guest's: nothing of theirs stays picked.
    app.queue.sel.clear();
    app.play_pending = None;
    app.queue_pending.clear();
    if state.queue.is_empty() {
        app.queue.entries.clear();
        app.queue.index = None;
        app.jam.loaded = None;
        app.audio.send(AudioCmd::Stop);
        app.jam.last = None;
        return;
    }
    app.queue.index = Some(state.index.min(state.queue.len() - 1));
    app.queue.entries = room_entries(state);
    app.jam.last = Some((tick, at));
    sync(app);
}

fn room_entries(state: RoomState) -> Vec<Entry> {
    let RoomState { queue, entries, by, owner, .. } = state;
    if entries.len() == queue.len() {
        return queue.into_iter().zip(entries).map(|(track, jam)| Entry::new(track, jam)).collect();
    }
    // Older hosts only provided one attribution per song.
    queue.into_iter().map(|track| {
        let by = by.get(&track.id).cloned();
        let owner = owner.get(&track.id).cloned();
        let jam = (by.is_some() || owner.is_some()).then(|| QueueEntry::new(owner.unwrap_or_default(), by));
        Entry::new(track, jam)
    }).collect()
}

/// Whether a guest crossfades into the room's next song: from a song that was ending,
/// which a host that crossfades leaves early, or from one the host skipped when skips
/// crossfade here too. `left` is how much of the guest's song was still to play.
fn fades_in(left: Option<Duration>, skips: bool) -> bool {
    skips || left.is_some_and(|l| l <= ENDING)
}

/// Get playback to where the host is.
fn sync(app: &mut App) {
    let Some((tick, at)) = app.jam.last.clone() else { return };
    if tick.vid.is_empty() {
        // Nothing here can play (the web page's SoundCloud song, or the queue ran out): stay quiet.
        if app.jam.loaded.take().is_some() || app.playing() {
            app.audio.send(AudioCmd::Stop);
        }
        return;
    }
    // A tick can name a song before its state arrives: wait for the state then.
    if app.current_id() != Some(tick.vid.as_str()) {
        match app.queue.entries.iter().position(|e| e.track.id == tick.vid) {
            Some(i) => app.queue.index = Some(i),
            None => return,
        }
    }
    let target = tick.position_at(at);
    if app.jam.loaded.as_deref() != Some(tick.vid.as_str()) || app.resume_at.is_some() {
        // The room moved on while our song was still playing: crossfade into the next
        // one, as the host's app did. Joining or resuming cuts over.
        let fade = app.crossfade
            && app.jam.loaded.is_some()
            && app.resume_at.is_none()
            && !app.buffering
            && app.playing()
            && fades_in(app.audio.status.duration().map(|d| d.saturating_sub(app.audio.status.position())), app.crossfade_skips);
        if tick.playing {
            app.jam.fade_wait = None;
            // Opened a little ahead: by the time it starts, the host is there.
            let ahead = Duration::from_millis(app.jam.load_ms);
            // Joining a song counts as a play; catching up on the same one doesn't.
            let report = app.jam.reported.as_deref() != Some(tick.vid.as_str());
            app.jam.reported = Some(tick.vid.clone());
            app.jam.loaded = Some(tick.vid.clone());
            app.jam.load_started = Some(Instant::now());
            app.jam.fading = fade.then(|| Instant::now() + Duration::from_secs(app.crossfade_secs as u64));
            let was = std::mem::replace(&mut app.handoff, fade);
            app.play_current_at(target + ahead, report);
            app.handoff = was;
        } else if fade && app.jam.fade_wait.get_or_insert_with(Instant::now).elapsed() < FADE_WAIT {
            // The host's next song is still loading: ours plays on until it starts, as
            // the host's does, to be faded out of then.
        } else if app.jam.loaded.as_deref() != Some(tick.vid.as_str()) || app.resume_at != Some(target) {
            app.jam.fade_wait = None;
            app.jam.fading = None;
            // Paused: show the song at the host's position without loading it.
            app.audio.send(AudioCmd::Stop);
            app.jam.loaded = None;
            app.resume_at = Some(target);
            app.audio.status.position_ms.store(target.as_millis() as u64, Ordering::Relaxed);
            app.audio.status.duration_ms.store(app.current().and_then(|t| t.duration).map_or(0, |d| d as u64 * 1000), Ordering::Relaxed);
            app.request_art();
            if let Some(t) = app.current().cloned() {
                app.show_in_media(&t);
            }
        }
        return;
    }
    app.jam.fade_wait = None;
    if app.buffering {
        return;
    }
    if tick.playing != app.playing() {
        app.audio.send(if tick.playing { AudioCmd::Resume } else { AudioCmd::Pause });
    }
    let pos = app.audio.status.position_smooth();
    let off = pos.as_millis() as i64 - target.as_millis() as i64;
    log::debug!("jam: {off:+} ms from the host (at {} ms, host {} ms)", pos.as_millis(), target.as_millis());
    // A seek ends a crossfade: until ours is over, only a host that went elsewhere in
    // the song is followed. `guest_follow` lines up once it's done.
    let fading = app.jam.fading.is_some_and(|until| Instant::now() < until);
    let most = if fading { FADE_DRIFT } else { MAX_DRIFT };
    if off.unsigned_abs() > most.as_millis() as u64 {
        log::info!("jam: {off:+} ms from the host, seeking");
        app.audio.send(if tick.playing { AudioCmd::SeekLive { pos: target, at: Instant::now() } } else { AudioCmd::Seek(target) });
    }
}

/// Guest: the room's song finished here. Someone has to tell the room to move on, as the web
/// page's browsers do; with only apps in the room, that's us (the server ignores late reports).
pub fn guest_finished(app: &mut App) {
    let Some((tick, _)) = &app.jam.last else { return };
    if let Some(c) = &app.jam.conn
        && !tick.vid.is_empty()
    {
        c.ended(&tick.vid, app.audio.status.position().as_millis() as u64);
    }
}

/// Chat sounds, played beside the music: a short soft beep for a message, the room's voice
/// ("Ê má!", the web page's mention sound) for an @mention.
fn chime(mention: bool) {
    static VOICE: &[u8] = include_bytes!("../../assets/sounds/ema.mp3");
    std::thread::spawn(move || {
        use rodio::Source;
        let Ok(sink) = rodio::DeviceSinkBuilder::open_default_sink() else { return };
        let player = rodio::Player::connect_new(sink.mixer());
        if mention {
            let Ok(voice) = rodio::Decoder::new(std::io::Cursor::new(VOICE)) else { return };
            player.set_volume(0.8);
            player.append(voice);
        } else {
            player.append(rodio::source::SineWave::new(660.0).take_duration(Duration::from_millis(180)).fade_out(Duration::from_millis(170)).amplify(0.08));
        }
        player.sleep_until_end();
    });
}
fn guest_follow(app: &mut App) {
    // The host's next song never started: stop waiting to fade into it.
    if app.jam.fade_wait.is_some_and(|t| t.elapsed() >= FADE_WAIT) {
        sync(app);
    }
    // Faded in: line up with the host, which a seek during the crossfade would have cut.
    if app.jam.fading.is_some_and(|until| Instant::now() >= until) {
        app.jam.fading = None;
        sync(app);
    }
    // A song we started for the room just began: learn how long that took, and
    // line up with the host.
    if let Some(t) = app.jam.load_started
        && !app.buffering
        && app.playing()
    {
        app.jam.load_started = None;
        let took = t.elapsed().as_millis() as u64;
        app.jam.load_ms = ((app.jam.load_ms + took.min(8000)) / 2).max(200);
        if let Some((tick, at)) = &app.jam.last {
            let off = app.audio.status.position().as_millis() as i64 - tick.position_at(*at).as_millis() as i64;
            log::info!("jam: song started after {took} ms, {off:+} ms from the host");
        }
        sync(app);
    }
}

/// Ask the host to do something (as a guest).
pub fn request(app: &mut App, cmd: Cmd) {
    if cmd.is_control() && !app.jam.control {
        app.toast(crate::tr!("jam-host-only-playback"));
        return;
    }
    if !cmd.is_control() && !app.jam.queue {
        app.toast(crate::tr!("jam-adding-off"));
        return;
    }
    if let Cmd::Add { track } | Cmd::Next { track } = &cmd
        && app.explicit_hidden(track)
    {
        return;
    }
    if !cmd.is_control()
        && let Some(cap) = cap_reached(upcoming(app), &app.jam.you, app.jam.guest_waiting)
    {
        log::info!("jam: {cap} songs already waiting");
        app.toast(crate::tr!("jam-queue-limit", count = cap));
        return;
    }
    match &cmd {
        Cmd::Add { .. } => app.toast(crate::tr!("jam-added")),
        Cmd::Next { .. } => app.toast(crate::tr!("jam-next")),
        _ => {}
    }
    if let Some(c) = &app.jam.conn {
        c.request(cmd);
    }
}

/// A guest's action: things that would change the room's playback go to the host
/// instead. Returns the action if it should run locally.
pub fn guest_action(app: &mut App, a: Action) -> Option<Action> {
    match a {
        Action::Play(tracks, i) | Action::PlayFound(tracks, i) | Action::PlayOffline(tracks, i) => {
            if let Some(t) = tracks.into_iter().nth(i) {
                if app.current_id() == Some(t.id.as_str()) {
                    request(app, Cmd::Toggle);
                } else {
                    request(app, Cmd::Add { track: t });
                }
            }
        }
        Action::Open(Target::Song(t)) | Action::Radio(t) | Action::Mix(t, _) | Action::Enqueue(t) => request(app, Cmd::Add { track: t }),
        Action::PlayNext(t) => request(app, Cmd::Next { track: t }),
        Action::PlayCollection(..) | Action::QueueCollection(..) | Action::Shuffle(_) | Action::PlayAll(_) => app.toast(crate::tr!("jam-add-one")),
        Action::QueueJump(i) => request(app, Cmd::Jump { index: i }),
        Action::QueueRemove(i) if app.jam.can_edit() => request(app, Cmd::Remove { index: i }),
        Action::QueueClear if app.jam.can_edit() => request(app, Cmd::Clear),
        // Play next: moved to just after the song playing (its final place, as /move takes it).
        Action::QueueNext(i) if app.jam.can_edit() => {
            let cur = app.queue.index.unwrap_or(0);
            let to = if i > cur { cur + 1 } else { cur };
            if to != i {
                request(app, Cmd::Move { from: i, to });
            }
        }
        // Moved here at once, so the row stays where it was dropped; the room's state follows.
        Action::QueueMove { from, gap, id, entry } if app.jam.can_edit() => {
            let to = if gap > from { gap - 1 } else { gap };
            if to == from {
                return None;
            }
            request(app, Cmd::Move { from, to });
            return Some(Action::QueueMove { from, gap, id, entry });
        }
        Action::QueueRemove(_) | Action::QueueNext(_) | Action::QueueClear | Action::QueueMove { .. } => queue_locked(app),
        Action::Seek(secs) => request(app, Cmd::Seek { pos: (secs.max(0.0) * 1000.0) as u64 }),
        Action::TogglePlay => request(app, Cmd::Toggle),
        a => return Some(a),
    }
    None
}

/// Why a member can't reorder or remove songs: the owner keeps that to themselves.
pub(super) fn queue_locked(app: &mut App) {
    let owner = app.jam.room_owner.clone().unwrap_or_default();
    app.toast(crate::tr!("room-queue-locked", owner = owner));
}

// ------------------------------------------------------------------------ page

pub fn page(app: &mut App, ui: &mut Ui) {
    let avail = ui.available_width();
    // With the video beside the chat, as wide as the web page lets them be.
    let w = avail.min(if shows_video(app) { 1280.0 } else if app.jam.active() { 880.0 } else { 720.0 });
    ui.horizontal(|ui| {
        ui.add_space(((avail - w) / 2.0).max(0.0));
        ui.vertical(|ui| {
            ui.set_width(w);
            if app.jam.active() {
                app.jam.unread = 0;
                room(app, ui);
            } else {
                page_title(ui, crate::tr!("nav-listen-together"));
                lobby(app, ui);
            }
        });
    });
}

fn dim(ui: &mut Ui, text: &str) {
    ui.label(RichText::new(text).font(theme::regular(13.5)).color(theme::text_dim()));
}

fn lobby(app: &mut App, ui: &mut Ui) {
    dim(ui, crate::tr!("jam-intro"));
    recent_rooms(app, ui);
    section_label(ui, crate::tr!("jam-start"), None);
    settings_card(ui, |ui| {
        let hint = app.account_name.clone().unwrap_or_else(|| crate::tr!("jam-guest").to_owned());
        setting_row(ui, crate::tr!("jam-name"), Some(crate::tr!("jam-name-desc")), |ui| {
            let (rect, _) = ui.allocate_exact_size(vec2(200.0, 36.0), Sense::hover());
            ui.painter().rect_filled(rect, theme::corner(10.0), theme::glass(0.08));
            let inner = rect.shrink2(vec2(12.0, 4.0));
            ui.put(
                inner,
                egui::TextEdit::singleline(&mut app.jam.name)
                    .hint_text(RichText::new(hint).color(theme::text_faint()))
                    .font(theme::regular(14.0))
                    .char_limit(32)
                    .frame(egui::Frame::NONE)
                    .align(egui::Align2::LEFT_CENTER)
                    .desired_width(inner.width()),
            );
        });
        divider(ui);
        setting_row(ui, crate::tr!("jam-host-session"), Some(crate::tr!("jam-host-desc")), |ui| {
            if pill(ui, crate::tr!("jam-start-button"), Some(icon::USERS), true).clicked() {
                start(app);
            }
        });
    });
    section_label(ui, crate::tr!("jam-join-session"), None);
    settings_card(ui, |ui| {
        ui.add_space(12.0);
        dim(ui, crate::tr!("jam-join-desc"));
        ui.add_space(10.0);
        let mut join_now = false;
        // Button on the right edge, the field filling the rest, both one height.
        ui.allocate_ui_with_layout(vec2(ui.available_width(), 42.0), egui::Layout::right_to_left(egui::Align::Center), |ui| {
            join_now |= pill(ui, crate::tr!("jam-join-button"), None, true).clicked();
            ui.add_space(10.0);
            let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 42.0), Sense::hover());
            ui.painter().rect_filled(rect, theme::corner(10.0), theme::glass(0.08));
            let inner = rect.shrink2(vec2(14.0, 4.0));
            let edit = ui.put(
                inner,
                egui::TextEdit::singleline(&mut app.jam.code_input)
                    .hint_text(RichText::new("ABC234, a room name or its link").color(theme::text_faint()))
                    .font(theme::semibold(16.0))
                    .char_limit(120)
                    .frame(egui::Frame::NONE)
                    .align(egui::Align2::LEFT_CENTER)
                    .desired_width(inner.width()),
            );
            if edit.changed() {
                app.jam.error = None;
            }
            join_now |= edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        });
        if join_now {
            let code = app.jam.code_input.clone();
            join(app, &code);
        }
        if let Some(e) = &app.jam.error {
            ui.add_space(8.0);
            ui.label(RichText::new(e).font(theme::regular(13.0)).color(theme::RED));
        }
        ui.add_space(14.0);
    });
}

/// The rooms joined before: Join goes back in, ✕ takes one off the list.
fn recent_rooms(app: &mut App, ui: &mut Ui) {
    if app.jam.recent.is_empty() {
        return;
    }
    section_label(ui, crate::tr!("jam-recent"), None);
    let (mut go, mut forget) = (None, None);
    settings_card(ui, |ui| {
        for (i, code) in app.jam.recent.iter().enumerate() {
            if i > 0 {
                divider(ui);
            }
            setting_row(ui, code, None, |ui| {
                if super::widgets::icon_button(ui, icon::X, 16.0, crate::tr!("jam-recent-forget"), false).clicked() {
                    forget = Some(i);
                }
                ui.add_space(6.0);
                if pill(ui, crate::tr!("jam-join-button"), None, false).clicked() {
                    go = Some(code.clone());
                }
            });
        }
    });
    if let Some(i) = forget {
        app.jam.recent.remove(i);
    }
    if let Some(code) = go {
        join(app, &code);
    }
}

/// The room, laid out like the web page: its name and who's in it on top, the chat filling
/// the rest of the window.
fn room(app: &mut App, ui: &mut Ui) {
    let code = app.jam.conn.as_ref().map(|c| c.code.clone()).unwrap_or_default();
    let host = app.jam.is_host();
    ui.add_space(4.0);
    ui.allocate_ui_with_layout(vec2(ui.available_width(), 60.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.vertical(|ui| {
            ui.set_max_width((ui.available_width() - 520.0).max(140.0));
            ui.spacing_mut().item_spacing.y = 2.0;
            ui.add(egui::Label::new(RichText::new(&code).font(theme::bold(28.0)).color(theme::text())).truncate());
            if !app.jam.welcomed || app.jam.reconnecting {
                ui.horizontal(|ui| {
                    super::widgets::loader(ui);
                    dim(ui, if app.jam.welcomed { crate::tr!("jam-reconnecting") } else { crate::tr!("jam-connecting") });
                });
            } else {
                dim(ui, if host { crate::tr!("jam-share-code") } else { crate::tr!("jam-you-joined") });
            }
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            room_menu(app, ui, &code, host);
            ui.add_space(4.0);
            if pill(ui, crate::tr!("ui-copy-link"), Some(icon::LINK), true).clicked() {
                app.share_pending = Some(crate::jam::share_link(&code));
                app.toast(crate::tr!("status-link-copied"));
            }
            ui.add_space(8.0);
            people(app, ui);
            ui.add_space(8.0);
            if pill(ui, if app.jam.video_hidden { crate::tr!("room-video-show") } else { crate::tr!("room-video-hide") }, Some(icon::PICTURE_IN_PICTURE), false).clicked() {
                app.jam.video_hidden = !app.jam.video_hidden;
            }
        });
    });
    ui.add_space(12.0);
    let Some(track) = shows_video(app).then(|| app.current().cloned()).flatten() else {
        chat(app, ui, &code);
        return;
    };
    let bottom = ui.clip_rect().bottom() - app.page_insets[1] - 24.0;
    let area = Rect::from_min_size(ui.cursor().min, vec2(ui.available_width(), (bottom - ui.cursor().top()).max(320.0)));
    ui.allocate_rect(area, Sense::hover());
    // Beside the chat when both fit, as on the web page; above it otherwise.
    let (video, rest) = if area.width() >= 900.0 {
        let w = (area.width() * 0.45).min(640.0);
        (Rect::from_min_size(area.min, vec2(w, w * 9.0 / 16.0)), Rect::from_min_max(pos2(area.left() + w + 16.0, area.top()), area.max))
    } else {
        let h = (area.height() * 0.4).min(area.width() * 9.0 / 16.0);
        (Rect::from_min_size(area.min, vec2(area.width(), h)), Rect::from_min_max(pos2(area.left(), area.top() + h + 12.0), area.max))
    };
    room_video(app, ui, video, &track);
    let mut column = ui.new_child(egui::UiBuilder::new().id_salt("room-chat-column").max_rect(rest).layout(egui::Layout::top_down(egui::Align::Min)));
    chat(app, &mut column, &code);
}

/// The room page is on screen with the playing song's video: its decoder stays running.
pub(super) fn shows_video(app: &App) -> bool {
    app.page == super::Page::Jam && app.jam.active() && !app.jam.video_hidden && app.current().is_some()
}

/// The playing song's video in `rect`, in time with the audio, or its picture while it
/// loads or when YouTube has none to show.
fn room_video(app: &mut App, ui: &mut Ui, rect: Rect, track: &crate::model::Track) {
    let frame = super::nowplaying::video_frame(app, ui.ctx(), track);
    let (w, h) = frame.as_ref().map_or((16.0, 9.0), |t| (t.size()[0] as f32, t.size()[1] as f32));
    let scale = (rect.width() / w.max(1.0)).min(rect.height() / h.max(1.0));
    let picture = Rect::from_center_size(rect.center(), vec2(w * scale, h * scale));
    match &frame {
        Some(tex) => {
            egui::Image::from_texture((tex.id(), picture.size())).corner_radius(egui::CornerRadius::same(12)).paint_at(ui, picture);
        }
        None => super::nowplaying::video_placeholder(ui, picture, track, 12.0),
    }
    ui.ctx().request_repaint_after(std::time::Duration::from_millis(33));
}

/// Who's listening, like the web page's people button: a click on someone @mentions them,
/// on yourself changes your name.
fn people(app: &mut App, ui: &mut Ui) {
    let resp = pill(ui, &crate::tr!("jam-listening-count", count = app.jam.members.len()), Some(icon::HEADPHONES), false);
    let (mut mention, mut rename_me) = (None, false);
    let accent = app.accent;
    let s = &app.jam;
    menu_popup(&resp).show(|ui| {
        menu_body(ui, 260.0);
        ui.add_space(4.0);
        ui.label(RichText::new(crate::tr!("jam-people")).font(theme::semibold(12.5)).color(theme::text_dim()));
        ui.add_space(4.0);
        for m in &s.members {
            let me = m.id == s.you;
            let (r, row) = ui.allocate_exact_size(vec2(ui.available_width(), 36.0), Sense::click());
            let row = row.on_hover_cursor(egui::CursorIcon::PointingHand);
            if row.hovered() {
                ui.painter().rect_filled(r, 8.0, theme::glass(0.08));
            }
            avatar(ui, pos2(r.left() + 18.0, r.center().y), 12.0, &m.name, false, accent);
            let name = if me { format!("{} ({})", m.name, crate::tr!("room-you")) } else { m.name.clone() };
            text_at(ui, pos2(r.left() + 38.0, r.center().y - 9.0), &name, theme::semibold(14.0), theme::text(), r.width() - 100.0);
            if me {
                super::vector::pencil(ui, pos2(r.right() - 16.0, r.center().y), 14.0, theme::text_dim());
            } else if m.id == s.host {
                ui.painter().text(pos2(r.right() - 8.0, r.center().y), Align2::RIGHT_CENTER, crate::tr!("jam-host"), theme::regular(12.5), theme::text_dim());
            } else if s.room_owner_id.as_deref() == Some(m.id.as_str()) {
                ui.painter().text(pos2(r.right() - 8.0, r.center().y), Align2::RIGHT_CENTER, crate::tr!("room-owner"), theme::regular(12.5), theme::text_dim());
            }
            if row.clicked() {
                if me {
                    rename_me = true;
                } else {
                    mention = Some(m.name.clone());
                }
                ui.close();
            }
        }
        ui.add_space(6.0);
        let desc = match (s.queue, s.control) {
            (true, true) => crate::tr!("jam-guest-can-do-both"),
            (true, false) => crate::tr!("jam-guest-can-add"),
            (false, true) => crate::tr!("jam-guest-can-control"),
            (false, false) => crate::tr!("jam-host-controls"),
        };
        // Out of the menu's justified layout, which would spread a wrapped line's words apart.
        ui.with_layout(egui::Layout::top_down(egui::Align::Min), |ui| {
            ui.add(egui::Label::new(RichText::new(desc).font(theme::regular(12.5)).color(theme::text_faint())).wrap());
            if !s.edit && !s.own_room {
                let owner = s.room_owner.clone().unwrap_or_default();
                ui.add(egui::Label::new(RichText::new(crate::tr!("room-queue-locked", owner = owner)).font(theme::regular(12.5)).color(theme::text_faint())).wrap());
            }
        });
        ui.add_space(4.0);
    });
    if rename_me {
        start_rename(app);
    }
    if let Some(n) = mention {
        let input = &mut app.jam.chat_input;
        if !input.is_empty() && !input.ends_with(' ') {
            input.push(' ');
        }
        input.push_str(&format!("@{n} "));
        app.jam.chat_focus = true;
    }
}

/// The room's ⋯ menu: its code, chat sounds, the host's switches, and leaving.
fn room_menu(app: &mut App, ui: &mut Ui, code: &str, host: bool) {
    let (rect, _) = ui.allocate_exact_size(Vec2::splat(34.0), Sense::hover());
    let more = more_button(ui, rect, egui::Id::unique("room-more"), crate::tr!("ui-more-options"));
    menu_popup(&more).show(|ui| {
        menu_body(ui, 240.0);
        if code.len() == crate::jam::CODE_LEN && menu_action(ui, Some(icon::COPY), crate::tr!("jam-copy-code")) {
            app.share_pending = Some(code.to_owned());
            app.toast(crate::tr!("jam-code-copied"));
        }
        if menu_choice(ui, crate::tr!("room-chat-sounds"), !app.jam.chat_muted) {
            app.jam.chat_muted = !app.jam.chat_muted;
        }
        if host {
            let (queue, on) = (app.jam.queue, app.jam.control);
            if menu_choice(ui, crate::tr!("jam-allow-add"), queue) {
                set_control(app, on, !queue);
            }
            if menu_choice(ui, crate::tr!("jam-allow-control"), on) {
                set_control(app, !on, queue);
            }
        }
        // The room's owner (the server's rooms have one): may everyone reorder and remove songs?
        if app.jam.own_room && menu_choice(ui, crate::tr!("room-allow-edit"), app.jam.edit) {
            if let Some(c) = &app.jam.conn {
                c.settings(!app.jam.edit);
            }
        }
        menu_divider(ui);
        if menu_action(ui, Some(icon::LOG_OUT), if host { crate::tr!("jam-end") } else { crate::tr!("jam-leave") }) {
            leave(app);
        }
    });
}

fn start_rename(app: &mut App) {
    app.jam.renaming = Some(my_name(app));
    app.jam.rename_focus = true;
}

/// Go by `raw` from now on: in the room (everyone sees it change) and next time.
fn rename(app: &mut App, raw: &str) {
    let next: String = raw.trim().chars().take(32).collect();
    app.jam.renaming = None;
    if next.is_empty() || next == my_name(app) {
        return;
    }
    app.jam.name = next.clone();
    if let Some(c) = &app.jam.conn {
        c.rename(&next);
    }
}

/// The web page's quick reactions, in its order.
const QUICK: [&str; 6] = ["👀", "👍", "❤️", "😂", "🔥", "🎶"];
const QUICK_W: f32 = 28.0;
/// Lucide's send (ISC), which the icon font's subset hasn't got.
const SEND: &str = "M14.536 21.686a.5.5 0 0 0 .937-.024l6.5-19a.496.496 0 0 0-.635-.635l-19 6.5a.5.5 0 0 0-.024.937l7.93 3.18a2 2 0 0 1 1.112 1.11zm7.318-19.539-10.94 10.939";
/// The web page's colours for people (its `HUES`), picked by name the same way, so someone
/// looks the same in the app and in a browser.
const HUES: [Color32; 7] = [
    Color32::from_rgb(0xff, 0xb5, 0x47),
    Color32::from_rgb(0xff, 0x7a, 0x59),
    Color32::from_rgb(0x7f, 0xd1, 0xb9),
    Color32::from_rgb(0x8f, 0xb8, 0xff),
    Color32::from_rgb(0xf2, 0x9a, 0xc7),
    Color32::from_rgb(0xc9, 0xe3, 0x7a),
    Color32::from_rgb(0xf5, 0xd7, 0x6e),
];

fn hue(name: &str) -> Color32 {
    HUES[(name.chars().fold(7u32, |h, c| h.wrapping_mul(31).wrapping_add(c as u32)) % HUES.len() as u32) as usize]
}

/// A name in its colour, darker on a light background, where the pastel would be hard to read.
fn name_color(name: &str) -> Color32 {
    if theme::light() { theme::lerp_color(hue(name), Color32::BLACK, 0.45) } else { hue(name) }
}

/// Someone's round avatar with their initial, or the DJ's.
fn avatar(ui: &Ui, c: Pos2, r: f32, name: &str, bot: bool, accent: Color32) {
    if bot {
        ui.painter().circle_filled(c, r, accent);
        icon_at(ui, c, icon::HEADPHONES, r * 1.05, Color32::WHITE);
        return;
    }
    ui.painter().circle_filled(c, r, hue(name));
    let initial: String = name.chars().next().into_iter().flat_map(char::to_uppercase).collect();
    ui.painter().text(c, Align2::CENTER_CENTER, initial, theme::bold(r * 0.95), Color32::from_rgb(0x1b, 0x17, 0x14));
}

/// Minutes this computer's clock is ahead of UTC, for messages' times of day.
static UTC_OFFSET: std::sync::LazyLock<i64> = std::sync::LazyLock::new(|| i64::from(crate::ytmapi::utc_offset_minutes()));

/// A message's time of day here, as "14:05".
fn clock(at: u64) -> String {
    if at == 0 {
        return String::new();
    }
    let mins = (at as i64 / 60_000 + *UTC_OFFSET).rem_euclid(24 * 60);
    format!("{:02}:{:02}", mins / 60, mins % 60)
}

/// A message's text: @names and links in the accent colour, as the web page shows them.
fn text_job(text: &str, accent: Color32, bot: bool) -> egui::text::LayoutJob {
    let base = egui::TextFormat { font_id: theme::regular(14.5), color: if bot { theme::text_dim() } else { theme::text() }, ..Default::default() };
    let mut job = egui::text::LayoutJob::default();
    for (i, word) in text.split(' ').enumerate() {
        if i > 0 {
            job.append(" ", 0.0, base.clone());
        }
        let format = if word.len() > 1 && word.starts_with('@') {
            egui::TextFormat { font_id: theme::semibold(14.5), color: accent, ..base.clone() }
        } else if word.starts_with("http://") || word.starts_with("https://") {
            egui::TextFormat { color: accent, underline: egui::Stroke::new(1.0, theme::with_alpha(accent, 0.6)), ..base.clone() }
        } else {
            base.clone()
        };
        job.append(word, 0.0, format);
    }
    job
}

/// The chat, like the web page's: one person's lines in a row under one name, reactions
/// under a line and a bar of quick ones over it on hover, lines that @mention you lit up.
fn messages(ui: &mut Ui, chat: &[ChatMsg], me: &str, accent: Color32, react: &mut Option<(String, String)>) {
    if chat.is_empty() {
        ui.add_space(10.0);
        dim(ui, crate::tr!("room-chat-empty"));
        return;
    }
    let width = ui.available_width();
    let mut prev: Option<&ChatMsg> = None;
    let notice = |m: &ChatMsg| m.bot && m.id.is_none();
    let mut run: Vec<&str> = Vec::new();
    // The line whose reaction bar the pointer is on keeps it: that bar reaches up over the line
    // above, which would light up too, two bars showing.
    let hover_key = egui::Id::unique("room-chat-hover");
    let held = ui.data(|d| d.get_temp::<(usize, Rect)>(hover_key)).filter(|(_, bar)| ui.rect_contains_pointer(*bar)).map(|(i, _)| i);
    for (i, m) in chat.iter().enumerate() {
        // Joined, left, renamed: quiet, a run of them on one line.
        if notice(m) {
            run.push(m.text.trim_start_matches("👋 "));
            if chat.get(i + 1).is_some_and(|n| notice(n)) {
                continue;
            }
            ui.add_space(6.0);
            let line = std::mem::take(&mut run).join(" · ");
            ui.vertical_centered(|ui| ui.add(egui::Label::new(RichText::new(line).font(theme::regular(12.5)).color(theme::text_faint())).wrap()));
            prev = None;
            continue;
        }
        let cont = !m.bot && prev.is_some_and(|p| p.by == m.by && m.at.saturating_sub(p.at) < 5 * 60_000);
        let mentioned = !m.bot && m.by.to_lowercase() != me && m.text.to_lowercase().contains(&format!("@{me}"));
        ui.add_space(if cont { 1.0 } else { 8.0 });
        let bg = ui.painter().add(egui::Shape::Noop);
        let row = ui
            .push_id(i, |ui| {
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = 10.0;
                    let (av, _) = ui.allocate_exact_size(vec2(32.0, if cont { 1.0 } else { 32.0 }), Sense::hover());
                    if !cont {
                        avatar(ui, av.center(), 16.0, &m.by, m.bot, accent);
                    }
                    ui.vertical(|ui| {
                        ui.spacing_mut().item_spacing.y = 3.0;
                        if !cont {
                            ui.horizontal(|ui| {
                                ui.spacing_mut().item_spacing.x = 8.0;
                                ui.label(RichText::new(&m.by).font(theme::semibold(14.0)).color(if m.bot { accent } else { name_color(&m.by) }));
                                ui.label(RichText::new(clock(m.at)).font(theme::regular(11.5)).color(theme::text_faint()));
                            });
                        }
                        ui.add(egui::Label::new(text_job(&m.text, accent, m.bot)).wrap());
                        reactions(ui, m, accent, react);
                    });
                })
            })
            .inner
            .response
            .rect;
        let rect = Rect::from_min_max(pos2(row.left() - 4.0, row.top() - 3.0), pos2(row.left() + width - 2.0, row.bottom() + 3.0));
        let bar = m.id.as_ref().map(|_| {
            let w = QUICK.len() as f32 * QUICK_W + 8.0;
            Rect::from_min_size(pos2(rect.right() - w - 6.0, rect.top() - 12.0), vec2(w, 32.0))
        });
        let hovered = match held {
            Some(h) => h == i,
            None => ui.rect_contains_pointer(rect),
        };
        if hovered && let Some(b) = bar {
            ui.data_mut(|d| d.insert_temp(hover_key, (i, b)));
        }
        let shapes = if mentioned {
            vec![egui::Shape::rect_filled(rect, 8.0, theme::with_alpha(accent, 0.12)), egui::Shape::rect_filled(Rect::from_min_size(rect.min, vec2(3.0, rect.height())), 1.5, accent)]
        } else if hovered {
            vec![egui::Shape::rect_filled(rect, 8.0, theme::glass(0.05))]
        } else {
            Vec::new()
        };
        ui.painter().set(bg, egui::Shape::Vec(shapes));
        if let (true, Some(id), Some(bar)) = (hovered, &m.id, bar) {
            quick_bar(ui, bar, id, react);
        }
        prev = (!m.bot).then_some(m);
    }
}

fn quick_bar(ui: &mut Ui, bar: Rect, id: &str, react: &mut Option<(String, String)>) {
    ui.painter().rect(bar, 10.0, theme::panel(0.98), egui::Stroke::new(1.0, theme::glass(0.14)), egui::StrokeKind::Inside);
    for (k, e) in QUICK.iter().enumerate() {
        let r = Rect::from_min_size(pos2(bar.left() + 4.0 + k as f32 * QUICK_W, bar.top() + 2.0), vec2(QUICK_W, 28.0));
        let resp = ui.interact(r, egui::Id::unique(("room-react", id, k)), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
        if resp.hovered() {
            ui.painter().rect_filled(r.shrink(1.0), 7.0, theme::glass(0.14));
        }
        ui.painter().text(r.center(), Align2::CENTER_CENTER, *e, theme::regular(16.0), theme::text());
        if resp.clicked() {
            *react = Some((id.to_owned(), (*e).to_owned()));
        }
    }
}

/// A line's reactions: a click adds yours or takes it back; hovering says who.
fn reactions(ui: &mut Ui, m: &ChatMsg, accent: Color32, react: &mut Option<(String, String)>) {
    if m.reactions.is_empty() {
        return;
    }
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing = vec2(6.0, 4.0);
        let mut all: Vec<_> = m.reactions.iter().collect();
        all.sort_by(|a, b| a.0.cmp(b.0));
        for (emoji, r) in all {
            let who: Vec<&str> = r.mine.then_some(crate::tr!("room-you")).into_iter().chain(r.others.iter().map(String::as_str)).collect();
            let chip = egui::Button::new(RichText::new(format!("{emoji} {}", r.n)).font(theme::semibold(12.5)).color(if r.mine { accent } else { theme::text_dim() }))
                .fill(if r.mine { theme::with_alpha(accent, 0.16) } else { theme::glass(0.07) })
                .stroke(egui::Stroke::new(1.0, if r.mine { theme::with_alpha(accent, 0.55) } else { theme::glass(0.10) }))
                .corner_radius(11.0)
                .min_size(vec2(0.0, 24.0));
            if ui.add(chip).on_hover_text(crate::tr!("room-reacted", names = who.join(", "))).clicked()
                && let Some(id) = &m.id
            {
                *react = Some((id.clone(), emoji.clone()));
            }
        }
    });
}

/// While an @name is being typed at the end of the message: where it starts, and who it could be.
fn mention_names(app: &App, me: &str) -> (usize, Vec<String>) {
    let input = &app.jam.chat_input;
    let start = input.rfind(' ').map_or(0, |i| i + 1);
    let Some(typed) = input[start..].strip_prefix('@') else { return (start, Vec::new()) };
    let typed = typed.to_lowercase();
    let mut names: Vec<String> = Vec::new();
    for m in &app.jam.members {
        let name = m.name.to_lowercase();
        if name != me && name != typed && name.starts_with(&typed) && !names.contains(&m.name) {
            names.push(m.name.clone());
        }
    }
    names.truncate(5);
    (start, names)
}

/// The room's chat: the messages, scrolling on their own in the room the window leaves, then
/// who you're chatting as, and the box to write in (Enter sends; `/nick <name>` renames).
fn chat(app: &mut App, ui: &mut Ui, code: &str) {
    let accent = app.accent;
    let me = my_name(app);
    let me_lower = me.to_lowercase();
    let bottom = ui.clip_rect().bottom() - app.page_insets[1] - 24.0;
    // Never taller than the window leaves, so the box to write in stays on screen.
    let (card, _) = ui.allocate_exact_size(vec2(ui.available_width(), (bottom - ui.cursor().top()).max(200.0)), Sense::hover());
    ui.painter().rect(card, 16.0, theme::glass(0.04), egui::Stroke::new(1.0, theme::glass(0.08)), egui::StrokeKind::Inside);
    let inner = card.shrink2(vec2(14.0, 12.0));
    let (start, names) = mention_names(app, &me_lower);
    let foot_h = 26.0 + 8.0 + 44.0 + if names.is_empty() { 0.0 } else { 34.0 };
    let list_rect = Rect::from_min_max(inner.min, pos2(inner.right(), inner.bottom() - foot_h - 6.0));
    let foot_rect = Rect::from_min_max(pos2(inner.left(), inner.bottom() - foot_h), inner.max);

    let mut react = None;
    let jump = std::mem::take(&mut app.jam.chat_jump);
    let mut list = ui.new_child(egui::UiBuilder::new().id_salt("room-chat-list").max_rect(list_rect).layout(egui::Layout::top_down(egui::Align::Min)));
    let out = egui::ScrollArea::vertical().id_salt("room-chat").auto_shrink(false).stick_to_bottom(true).show(&mut list, |ui| {
        messages(ui, &app.jam.chat, &me_lower, accent, &mut react);
        ui.add_space(4.0);
        if jump {
            ui.scroll_to_cursor(Some(egui::Align::BOTTOM));
        }
    });
    // Scrolled up a way: a button back down, as on the web page.
    if out.state.clamped_offset().y + out.inner_rect.height() < out.content_size.y - 80.0 {
        let g = ui.painter().layout_no_wrap(format!("↓  {}", crate::tr!("room-jump-latest")), theme::semibold(13.0), Color32::WHITE);
        let r = Rect::from_center_size(pos2(out.inner_rect.center().x, out.inner_rect.bottom() - 24.0), vec2(g.size().x + 32.0, 32.0));
        let resp = ui.interact(r, egui::Id::unique("room-jump"), Sense::click()).on_hover_cursor(egui::CursorIcon::PointingHand);
        ui.painter().rect_filled(r, 16.0, if resp.hovered() { theme::lerp_color(accent, Color32::BLACK, 0.15) } else { accent });
        ui.painter().galley(r.center() - g.size() / 2.0, g, Color32::WHITE);
        if resp.clicked() {
            app.jam.chat_jump = true;
            ui.ctx().request_repaint();
        }
    }

    let mut foot = ui.new_child(egui::UiBuilder::new().id_salt("room-chat-foot").max_rect(foot_rect).layout(egui::Layout::top_down(egui::Align::Min)));
    name_line(app, &mut foot, &me, accent);
    foot.add_space(8.0);
    if !names.is_empty() {
        foot.horizontal(|ui| {
            for n in &names {
                let chip = egui::Button::new(RichText::new(format!("@{n}")).font(theme::semibold(13.0)).color(accent)).fill(theme::glass(0.08)).corner_radius(12.0).min_size(vec2(0.0, 26.0));
                if ui.add(chip).clicked() {
                    app.jam.chat_input.truncate(start);
                    app.jam.chat_input.push_str(&format!("@{n} "));
                    app.jam.chat_focus = true;
                }
            }
        });
        foot.add_space(8.0);
    }
    if let Some(text) = composer(app, &mut foot, code, accent) {
        match text.trim().strip_prefix("/nick ") {
            Some(name) => rename(app, name),
            None => {
                if let Some(c) = &app.jam.conn {
                    c.chat(text.trim());
                }
            }
        }
    }
    if let (Some((id, emoji)), Some(c)) = (react, &app.jam.conn) {
        c.react(&id, &emoji);
    }
}

/// Who you're chatting as, and changing it: the web page's people list or `/nick`.
fn name_line(app: &mut App, ui: &mut Ui, me: &str, accent: Color32) {
    let (mut start, mut save, mut cancel) = (false, None, false);
    ui.allocate_ui_with_layout(vec2(ui.available_width(), 26.0), egui::Layout::left_to_right(egui::Align::Center), |ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (r, _) = ui.allocate_exact_size(Vec2::splat(20.0), Sense::hover());
        avatar(ui, r.center(), 10.0, me, false, accent);
        dim(ui, crate::tr!("room-chatting-as"));
        match &mut app.jam.renaming {
            None => {
                ui.label(RichText::new(me).font(theme::semibold(13.5)).color(name_color(me)));
                let change = ui.add(egui::Button::new(RichText::new(crate::tr!("room-change-name")).font(theme::regular(13.0)).color(accent)).frame(false));
                start = change.on_hover_cursor(egui::CursorIcon::PointingHand).clicked();
            }
            Some(buf) => {
                let (field, _) = ui.allocate_exact_size(vec2(180.0, 26.0), Sense::hover());
                ui.painter().rect_filled(field, 8.0, theme::glass(0.10));
                let inner = field.shrink2(vec2(8.0, 2.0));
                let edit = ui.put(inner, egui::TextEdit::singleline(buf).font(theme::semibold(13.5)).char_limit(32).frame(egui::Frame::NONE).align(Align2::LEFT_CENTER).desired_width(inner.width()));
                if std::mem::take(&mut app.jam.rename_focus) {
                    edit.request_focus();
                }
                let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
                let ok = ui.add(egui::Button::new(RichText::new(crate::tr!("room-save-name")).font(theme::semibold(13.0)).color(accent)).frame(false));
                if ok.clicked() || enter {
                    save = Some(buf.clone());
                }
                let no = ui.add(egui::Button::new(RichText::new(crate::tr!("room-cancel")).font(theme::regular(13.0)).color(theme::text_dim())).frame(false));
                cancel = no.clicked() || ui.input(|i| i.key_pressed(egui::Key::Escape));
            }
        }
    });
    if start {
        start_rename(app);
    }
    if let Some(name) = save {
        rename(app, &name);
    } else if cancel {
        app.jam.renaming = None;
    }
}

/// The box to write in, with the send button at its end. Returns what's sent.
fn composer(app: &mut App, ui: &mut Ui, code: &str, accent: Color32) -> Option<String> {
    let mut send = None;
    ui.allocate_ui_with_layout(vec2(ui.available_width(), 44.0), egui::Layout::right_to_left(egui::Align::Center), |ui| {
        let ready = !app.jam.chat_input.trim().is_empty();
        let (r, go) = ui.allocate_exact_size(Vec2::splat(40.0), Sense::click());
        let go = super::widgets::named(go, crate::tr!("room-send")).on_hover_text(crate::tr!("room-send")).on_hover_cursor(egui::CursorIcon::PointingHand);
        ui.painter().circle_filled(r.center(), 20.0, if ready { accent } else { theme::glass(0.10) });
        super::vector::lucide(ui, SEND, r.center() + vec2(-1.0, 1.0), 18.0, if ready { Color32::WHITE } else { theme::text_faint() });
        ui.add_space(8.0);
        let (field, _) = ui.allocate_exact_size(vec2(ui.available_width(), 44.0), Sense::hover());
        ui.painter().rect_filled(field, 22.0, theme::glass(0.08));
        let inner = field.shrink2(vec2(18.0, 4.0));
        let edit = ui.put(
            inner,
            egui::TextEdit::singleline(&mut app.jam.chat_input)
                .hint_text(RichText::new(crate::tr!("room-chat-hint", room = code)).color(theme::text_faint()))
                .font(theme::regular(14.5))
                .char_limit(500)
                .frame(egui::Frame::NONE)
                .align(Align2::LEFT_CENTER)
                .desired_width(inner.width()),
        );
        if std::mem::take(&mut app.jam.chat_focus) {
            edit.request_focus();
        }
        let enter = edit.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter));
        if (go.clicked() || enter) && ready {
            send = Some(std::mem::take(&mut app.jam.chat_input));
            edit.request_focus();
        }
    });
    send
}

#[cfg(test)]
mod chat_tests {
    use super::{HUES, hue};

    /// Indexes the web page's colorOf gives these names (worked out in a browser).
    #[test]
    fn names_get_the_web_pages_colours() {
        for (name, i) in [("An", 4), ("Duy", 6), ("Nguyễn Duy Nguyên", 4), ("web-tester-long-name", 2), ("🎧dj", 0)] {
            assert_eq!(hue(name), HUES[i], "{name}");
        }
    }
}

#[cfg(test)]
mod order_tests {
    use super::{Entry, GuestCap, QueueEntry, RoomState, Tick, Track, by_listener, host_state, owned_count, room_entries};

    #[test]
    fn moving_and_playing_a_duplicate_only_changes_its_own_listener_count() {
        let mut queue = super::super::queue::Queue::new(super::super::queue::Repeat::Off);
        let song = Track { id: "same-song".into(), ..Default::default() };
        queue.enqueue(song.clone());
        for (owner, name) in [("a", "Alice"), ("b", "Bob")] {
            queue.enqueue(Entry::new(song.clone(), Some(QueueEntry::new(owner.into(), Some(name.into())))));
        }
        queue.enqueue(song);
        assert!(queue.move_track(2, 1));
        assert_eq!(owned_count(&queue.entries[1..], "a"), 1);
        assert_eq!(owned_count(&queue.entries[1..], "b"), 1);
        assert!(queue.advance());
        assert_eq!(queue.current_entry().and_then(|e| e.jam.as_ref()).unwrap().by.as_deref(), Some("Bob"));
        assert_eq!(queue.entries[2].jam.as_ref().unwrap().by.as_deref(), Some("Alice"));
        assert_eq!(owned_count(&queue.entries[2..], "a"), 1);
        assert_eq!(owned_count(&queue.entries[2..], "b"), 0);
        assert!(queue.entries[3].jam.is_none());
    }

    #[test]
    fn room_state_keeps_each_occurrence_and_reads_legacy_hosts() {
        let song = Track { id: "dQw4w9WgXcQ".into(), ..Default::default() };
        let a = QueueEntry::new("a".into(), Some("Alice".into()));
        let b = QueueEntry::new("b".into(), Some("Bob".into()));
        let entries = [
            Entry::new(song.clone(), Some(a.clone())),
            Entry::from(song.clone()),
            Entry::new(song.clone(), Some(b.clone())),
        ];
        let tick = Tick { vid: song.id.clone(), pos: 0, playing: true, rate: None };
        let state = host_state(&entries, 0, &tick, GuestCap::default());
        assert_eq!(state.queue, vec![song; 3]);
        let wire = serde_json::to_vec(&state).unwrap();
        let queue = room_entries(serde_json::from_slice(&wire).unwrap());
        assert_eq!(queue[0].jam.as_deref(), Some(&a));
        assert!(queue[1].jam.is_none());
        assert_eq!(queue[2].jam.as_deref(), Some(&b));
        assert_ne!(a.id, b.id);

        let legacy = RoomState { entries: vec![], ..state };
        let wire = serde_json::to_vec(&legacy).unwrap();
        let queue = room_entries(serde_json::from_slice(&wire).unwrap());
        assert!(queue.iter().all(|e| e.jam.as_ref().is_some_and(|j| j.owner == "b" && j.by.as_deref() == Some("Bob"))));
    }

    /// The owners in By listener's order.
    fn turns<'a>(owners: &[Option<&'a str>], listeners: &[&str], after: Option<&str>) -> Vec<Option<&'a str>> {
        by_listener(owners, listeners, after).into_iter().map(|i| owners[i]).collect()
    }

    #[test]
    fn listeners_take_turns_and_those_out_of_songs_are_skipped() {
        let (a, b, c) = (Some("a"), Some("b"), Some("c"));
        assert_eq!(turns(&[a, a, a, b, c, c], &["a", "b", "c"], None), [a, b, c, a, c, a]);
        // Each one's songs stay in their order.
        assert_eq!(by_listener(&[a, a, b, a], &["a", "b"], None), [0, 2, 1, 3]);
    }

    #[test]
    fn turns_start_after_whoever_added_the_song_playing() {
        let (a, b, c) = (Some("a"), Some("b"), Some("c"));
        assert_eq!(turns(&[a, b, c], &["a", "b", "c"], Some("a")), [b, c, a]);
        // Also when they have nothing waiting.
        assert_eq!(turns(&[a, c], &["a", "b", "c"], Some("b")), [c, a]);
        // Someone who left, with nothing waiting: from the one after them.
        assert_eq!(turns(&[b, a], &["a", "b"], Some("x")), [a, b]);
        let y = Some("y");
        assert_eq!(turns(&[y, a, b], &["a", "b"], Some("x")), [y, a, b]);
    }

    #[test]
    fn songs_no_one_added_go_after_in_their_order() {
        let (a, b) = (Some("a"), Some("b"));
        assert_eq!(by_listener(&[None, a, None, a, b, None], &["a", "b"], None), [1, 4, 3, 0, 2, 5]);
        assert_eq!(by_listener(&[None, None], &["a"], None), [0, 1]);
        assert!(by_listener(&[], &["a"], None).is_empty());
    }

    #[test]
    fn someone_who_left_keeps_a_turn_after_those_here() {
        let (a, b, gone) = (Some("a"), Some("b"), Some("gone"));
        assert_eq!(turns(&[gone, gone, a, b], &["a", "b"], None), [a, b, gone, gone]);
        // Those who left go by ID, however their songs are placed now.
        let (x, y) = (Some("x"), Some("y"));
        assert_eq!(turns(&[y, x, a], &["a", "b"], None), [a, x, y]);
        assert_eq!(turns(&[x, y, a], &["a", "b"], None), [a, x, y]);
        assert_eq!(turns(&[y, a, x], &["a", "b"], Some("x")), [y, a, x]);
    }
}

#[cfg(test)]
mod cap_tests {
    use super::{Entry, GuestCap, QueueEntry, RoomState, Tick, Track, cap_reached, host_state};

    fn read(extra: &str) -> RoomState {
        serde_json::from_str(&format!(r#"{{"queue":[],"index":0,"vid":"","pos":0,"playing":false{extra}}}"#)).unwrap()
    }

    #[test]
    fn the_cap_reads_as_five_from_older_hosts_and_null_as_unlimited() {
        assert_eq!(read("").guest_waiting, GuestCap::songs(5));
        assert_eq!(read(r#","guest_waiting":null"#).guest_waiting, GuestCap::UNLIMITED);
        assert_eq!(read(r#","guest_waiting":20"#).guest_waiting, GuestCap::songs(20));
    }

    #[test]
    fn the_hosts_cap_reaches_guests_including_unlimited() {
        let tick = Tick { vid: "dQw4w9WgXcQ".into(), pos: 0, playing: true, rate: None };
        for cap in [GuestCap::songs(5), GuestCap::songs(20), GuestCap::UNLIMITED] {
            let wire = serde_json::to_string(&host_state(&[], 0, &tick, cap)).unwrap();
            assert_eq!(serde_json::from_str::<RoomState>(&wire).unwrap().guest_waiting, cap, "{wire}");
        }
    }

    /// Upcoming songs: `n` that `guest` added, one someone else added, one nobody added.
    fn queued(n: usize) -> Vec<Entry> {
        let song = Track { id: "dQw4w9WgXcQ".into(), ..Default::default() };
        let added = |owner: &str| Entry::new(song.clone(), Some(QueueEntry::new(owner.into(), None)));
        std::iter::repeat_with(|| added("guest")).take(n).chain([added("other"), Entry::from(song.clone())]).collect()
    }

    #[test]
    fn a_guest_adds_until_their_waiting_songs_reach_the_hosts_cap() {
        let five = GuestCap::songs(5);
        let ten = GuestCap::songs(10);
        assert_eq!(cap_reached(&queued(4), "guest", five), None);
        assert_eq!(cap_reached(&queued(5), "guest", five), Some(5));
        assert_eq!(cap_reached(&queued(5), "guest", ten), None);
        assert_eq!(cap_reached(&queued(9), "guest", ten), None);
        assert_eq!(cap_reached(&queued(10), "guest", ten), Some(10));
        // Only their own songs count.
        assert_eq!(cap_reached(&queued(5), "other", five), None);
    }

    #[test]
    fn unlimited_never_refuses_and_a_lower_cap_waits_for_songs_to_play() {
        assert_eq!(cap_reached(&queued(100), "guest", GuestCap::UNLIMITED), None);
        // The cap went from 20 to 5 with 12 waiting: no more until they're under 5.
        assert_eq!(cap_reached(&queued(12), "guest", GuestCap::songs(5)), Some(5));
    }
}

#[cfg(test)]
mod fade_tests {
    use std::time::Duration;

    #[test]
    fn a_guest_fades_out_of_an_ending_song_but_not_a_skipped_one() {
        let left = |s| Some(Duration::from_secs(s));
        assert!(super::fades_in(left(5), false));
        assert!(super::fades_in(left(12), false));
        assert!(!super::fades_in(left(90), false));
        assert!(!super::fades_in(None, false));
        assert!(super::fades_in(left(90), true));
    }
}

#[cfg(test)]
mod jump_tests {
    #[test]
    fn a_jump_lands_in_the_queue_or_nowhere() {
        assert_eq!(super::jump_target(3, 2, 10), Some(5));
        assert_eq!(super::jump_target(3, 7, 10), None);
        assert_eq!(super::jump_target(3, usize::MAX, 10), None);
    }
}

#[cfg(test)]
mod leave_tests {
    use super::*;
    use serde_json::{Value, json};

    fn connected(created: bool, welcomed: bool, host: &str) -> (Session, impl FnMut() -> Vec<Value>) {
        let (conn, commands) = Jam::test_connection();
        (Session { conn: Some(conn), created, welcomed, you: "me".into(), host: host.into(), ..Default::default() }, commands)
    }

    #[test]
    fn a_host_ends_the_room_before_leaving_including_after_promotion() {
        for created in [false, true] {
            let (mut session, mut commands) = connected(created, true, "me");
            session.leave();
            let commands = commands();
            assert!(!session.active());
            assert_eq!(commands.first(), Some(&json!({ "t": "end" })));
            assert!(commands.len() > 1);
            assert!(commands[1..].iter().all(|m| m == &json!({ "t": "bye" })));
        }
    }

    #[test]
    fn a_room_joined_again_moves_to_the_top_once_and_the_list_keeps_the_latest_eight() {
        let mut recent = vec![];
        for code in ["a", "b", "c", "a"] {
            super::remember(&mut recent, code);
        }
        assert_eq!(recent, ["a", "c", "b"]);
        for i in 0..10 {
            super::remember(&mut recent, &i.to_string());
        }
        assert_eq!(recent, ["9", "8", "7", "6", "5", "4", "3", "2"]);
    }

    #[test]
    fn a_guest_only_leaves_even_if_they_originally_created_the_room() {
        for created in [false, true] {
            let (mut session, mut commands) = connected(created, true, "other");
            session.leave();
            let commands = commands();
            assert!(!session.active());
            assert!(!commands.is_empty());
            assert!(commands.iter().all(|m| m == &json!({ "t": "bye" })));
        }
    }

    #[test]
    fn leaving_before_welcome_uses_the_created_role() {
        for created in [false, true] {
            let (mut session, mut commands) = connected(created, false, "");
            session.leave();
            let commands = commands();
            assert_eq!(commands.iter().any(|m| m["t"] == "end"), created);
            assert_eq!(commands.last(), Some(&json!({ "t": "bye" })));
        }
    }

    #[test]
    fn leaving_an_inactive_session_does_not_send_more_commands() {
        let (mut session, mut commands) = connected(true, true, "me");
        session.leave();
        assert!(!commands().is_empty());
        session.leave();
        assert!(commands().is_empty());
        Session::default().leave();
    }

    #[test]
    fn dropping_a_connection_does_not_end_the_room() {
        let (session, mut commands) = connected(true, true, "me");
        drop(session);
        assert_eq!(commands(), vec![json!({ "t": "bye" })]);
    }
}
