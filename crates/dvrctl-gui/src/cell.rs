//! A video cell: picture + overlay with name, status and quality.
//!
//! Switching streams (channel or quality) is make-before-break: the new player starts in the
//! background and only replaces the old one when its first frame arrives, so the cell never
//! goes black. If the requested stream fails (or shows nothing for FIRST_FRAME_TIMEOUT),
//! the cell falls back to the other one (HD ↔ SD) and says so.

use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::time::{Duration, Instant};

use gtk::prelude::*;
use gtk::{gio, glib};

use crate::player::{Event, Player, Sound, Source};
use crate::reconnect::{Backoff, STALL_TIMEOUT, StallDetector};
use crate::session::{Quality, stream_label};

const FIRST_FRAME_TIMEOUT: Duration = Duration::from_secs(10);

/// What the cell asks of the app.
#[derive(Debug, Clone)]
pub enum CellAction {
    Select,
    ToggleMaximize,
    /// Something dropped on the cell (an encoded tree item).
    Drop(String),
    /// The per-cell quality was changed in the menu (the cell already holds it).
    QualityChanged,
    /// "Cerrar" in the cell menu.
    Close,
    /// Time to reconnect after a failure at the given instant. The app checks the device's
    /// route first (in `auto` the network may have changed), then calls `retry_plan` or
    /// reopens with a new address.
    Retry(Instant),
    /// The user changed the sound (speaker button or volume); the cell already holds it.
    Sound,
    /// The stream on screen turned out to carry audio (`true` = main stream).
    AudioFound(bool),
}

pub type Handler = Rc<dyn Fn(usize, CellAction)>;

/// The stream the app wants in this cell. Used to skip reopening an identical request
/// (including when we are showing the fallback for it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub device: String,
    pub channel: u32,
    pub main: bool,
    /// `host:port` it plays from (a new P2P tunnel or a change local ↔ P2P reopens it).
    pub at: String,
}

#[derive(Debug, Clone)]
pub struct Attempt {
    pub source: Source,
    pub main: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Status {
    Connecting,
    Live,
    Warning,
    Error,
}

/// What a cell wants to play: the requested stream and the alternative if it fails.
/// Reconnections always start again from `primary`, so that a device that was down comes
/// back on the requested quality, not on the alternative.
#[derive(Debug, Clone)]
struct Plan {
    primary: Attempt,
    fallback: Option<Attempt>,
}

struct Slot {
    id: u64,
    title: String,
    plan: Plan,
    main: bool,
    note: Option<String>,
    player: Player,
    started: Instant,
}

struct Pending {
    slot: Slot,
    /// Whether the plan's fallback can still be tried if this attempt fails.
    can_fallback: bool,
}

#[derive(Default)]
struct State {
    next_id: u64,
    current: Option<Slot>,
    pending: Option<Pending>,
    request: Option<Request>,
    assigned: Option<(String, u32)>,
    quality: Option<Quality>,
    /// The stream on screen failed (error, end or frozen): its last image stays while we reconnect.
    current_failed: bool,
    backoff: Backoff,
    /// Bumped by every user action; a scheduled reconnection only runs if it is unchanged.
    retry_seq: u64,
    stall: Option<StallDetector>,
    /// What to restart when the app answers a `Retry` with `retry_plan`.
    retry: Option<(String, Plan)>,
    /// The next `open` comes from a retry: keep the backoff growing.
    keep_backoff: bool,
    sound: Sound,
    /// Why the cell plays HD although its quality says SD (sound only in HD).
    audio_note: Option<String>,
}

pub struct VideoCell {
    index: usize,
    root: gtk::Overlay,
    frame: gtk::Box,
    picture: gtk::Picture,
    title: gtk::Label,
    status: gtk::Label,
    placeholder: gtk::Label,
    quality_button: gtk::MenuButton,
    quality_action: gio::SimpleAction,
    audio_box: gtk::Box,
    speaker: gtk::ToggleButton,
    volume: gtk::Scale,
    /// Set while widgets are updated from code (their signals must not emit actions).
    updating: std::cell::Cell<bool>,
    state: RefCell<State>,
    handler: RefCell<Option<Handler>>,
}

impl VideoCell {
    pub fn new(index: usize, quality: Option<Quality>) -> Rc<Self> {
        let picture = gtk::Picture::builder()
            .content_fit(gtk::ContentFit::Contain)
            .hexpand(true)
            .vexpand(true)
            .build();
        let frame = gtk::Box::new(gtk::Orientation::Vertical, 0);
        frame.add_css_class("video-cell");
        frame.append(&picture);

        let root = gtk::Overlay::new();
        root.set_child(Some(&frame));

        let placeholder = gtk::Label::new(Some("Arrastra un canal aquí\no haz doble clic en el árbol"));
        placeholder.set_justify(gtk::Justification::Center);
        placeholder.add_css_class("placeholder");
        root.add_overlay(&placeholder);

        let title = gtk::Label::builder()
            .xalign(0.0)
            .visible(false)
            .ellipsize(gtk::pango::EllipsizeMode::End)
            .build();
        title.add_css_class("cell-title");
        let status = gtk::Label::builder().xalign(0.0).visible(false).wrap(true).build();
        status.add_css_class("cell-status");
        let badges = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(4)
            .halign(gtk::Align::Start)
            .valign(gtk::Align::Start)
            .margin_start(6)
            .margin_top(6)
            .margin_end(60)
            .can_target(false)
            .build();
        badges.append(&title);
        badges.append(&status);
        root.add_overlay(&badges);

        // Per-cell quality: a small button showing what the cell plays, with a radio menu.
        let menu = gio::Menu::new();
        for (label, token) in [
            ("Usar la global", "global"),
            ("Auto (SD; HD al maximizar)", "auto"),
            ("SD (substream)", "sd"),
            ("HD (principal)", "hd"),
        ] {
            menu.append(Some(label), Some(&format!("cell.quality::{token}")));
        }
        let close_section = gio::Menu::new();
        close_section.append(Some("Cerrar"), Some("cell.close"));
        menu.append_section(None, &close_section);
        let quality_button = gtk::MenuButton::builder()
            .label("–")
            .menu_model(&menu)
            .halign(gtk::Align::End)
            .valign(gtk::Align::Start)
            .margin_top(6)
            .margin_end(6)
            .tooltip_text("Calidad de esta celda")
            .build();
        quality_button.add_css_class("quality-badge");

        // Sound: speaker toggle + volume popover. Only shown for channels with audio.
        let speaker = gtk::ToggleButton::builder()
            .icon_name("audio-volume-muted-symbolic")
            .tooltip_text("Activar el sonido de esta celda (solo suena una a la vez)")
            .build();
        let volume = gtk::Scale::with_range(gtk::Orientation::Vertical, 0.0, 150.0, 5.0);
        volume.set_inverted(true);
        volume.set_value(100.0);
        volume.set_size_request(-1, 140);
        volume.add_mark(100.0, gtk::PositionType::Right, Some("100 %"));
        let popover = gtk::Popover::builder().child(&volume).build();
        let volume_button = gtk::MenuButton::builder().popover(&popover).tooltip_text("Volumen").build();
        let audio_box = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .visible(false)
            .build();
        audio_box.add_css_class("linked");
        audio_box.add_css_class("quality-badge");
        audio_box.append(&speaker);
        audio_box.append(&volume_button);
        let corner = gtk::Box::builder()
            .orientation(gtk::Orientation::Horizontal)
            .spacing(4)
            .halign(gtk::Align::End)
            .valign(gtk::Align::Start)
            .margin_top(6)
            .margin_end(6)
            .build();
        quality_button.set_margin_top(0);
        quality_button.set_margin_end(0);
        corner.append(&audio_box);
        corner.append(&quality_button);
        root.add_overlay(&corner);

        let quality_action = gio::SimpleAction::new_stateful(
            "quality",
            Some(glib::VariantTy::STRING),
            &Quality::to_token(quality).to_variant(),
        );
        let close_action = gio::SimpleAction::new("close", None);
        let group = gio::SimpleActionGroup::new();
        group.add_action(&quality_action);
        group.add_action(&close_action);
        root.insert_action_group("cell", Some(&group));

        let cell = Rc::new(VideoCell {
            index,
            root,
            frame,
            picture,
            title,
            status,
            placeholder,
            quality_button,
            quality_action,
            audio_box,
            speaker,
            volume,
            updating: std::cell::Cell::new(false),
            state: RefCell::new(State { quality, ..Default::default() }),
            handler: RefCell::new(None),
        });
        cell.connect_signals(&close_action);
        cell
    }

    fn connect_signals(self: &Rc<Self>, close_action: &gio::SimpleAction) {
        // Frozen-stream watchdog; stops by itself when the cell is dropped.
        let weak = Rc::downgrade(self);
        glib::timeout_add_seconds_local(2, move || match weak.upgrade() {
            Some(cell) => {
                cell.check_stall();
                glib::ControlFlow::Continue
            }
            None => glib::ControlFlow::Break,
        });

        let weak = Rc::downgrade(self);
        close_action.connect_activate(move |_, _| {
            if let Some(cell) = weak.upgrade() {
                cell.emit(CellAction::Close);
            }
        });

        let weak = Rc::downgrade(self);
        self.quality_action.connect_activate(move |action, param| {
            let (Some(cell), Some(token)) = (weak.upgrade(), param.and_then(|p| p.get::<String>())) else {
                return;
            };
            action.set_state(&token.to_variant());
            let q = Quality::from_token(&token);
            cell.state.borrow_mut().quality = q;
            cell.emit(CellAction::QualityChanged);
        });

        let weak = Rc::downgrade(self);
        self.speaker.connect_toggled(move |b| {
            let Some(cell) = weak.upgrade() else { return };
            cell.update_speaker_icon();
            if cell.updating.get() {
                return;
            }
            cell.state.borrow_mut().sound.on = b.is_active();
            cell.apply_sound();
            cell.emit(CellAction::Sound);
        });
        let weak = Rc::downgrade(self);
        self.volume.connect_value_changed(move |scale| {
            let Some(cell) = weak.upgrade() else { return };
            if cell.updating.get() {
                return;
            }
            cell.state.borrow_mut().sound.volume = scale.value() / 100.0;
            cell.apply_sound();
            cell.emit(CellAction::Sound);
        });

        let click = gtk::GestureClick::new();
        let weak = Rc::downgrade(self);
        click.connect_pressed(move |_, n_press, _, _| {
            if let Some(cell) = weak.upgrade() {
                cell.emit(if n_press == 2 { CellAction::ToggleMaximize } else { CellAction::Select });
            }
        });
        self.root.add_controller(click);

        let drop = gtk::DropTarget::new(String::static_type(), gtk::gdk::DragAction::COPY);
        let weak = Rc::downgrade(self);
        drop.connect_drop(move |_, value, _, _| {
            match (weak.upgrade(), value.get::<String>()) {
                (Some(cell), Ok(item)) => {
                    cell.emit(CellAction::Drop(item));
                    true
                }
                _ => false,
            }
        });
        self.root.add_controller(drop);
    }

    fn emit(&self, action: CellAction) {
        let handler = self.handler.borrow().clone();
        if let Some(h) = handler {
            h(self.index, action);
        }
    }

    pub fn set_handler(&self, handler: Handler) {
        *self.handler.borrow_mut() = Some(handler);
    }

    pub fn widget(&self) -> &gtk::Overlay {
        &self.root
    }

    pub fn set_selected(&self, selected: bool) {
        if selected {
            self.frame.add_css_class("selected");
        } else {
            self.frame.remove_css_class("selected");
        }
    }

    pub fn assigned(&self) -> Option<(String, u32)> {
        self.state.borrow().assigned.clone()
    }

    pub fn assign(&self, device: &str, channel: u32) {
        let mut st = self.state.borrow_mut();
        st.assigned = Some((device.to_string(), channel));
        st.keep_backoff = false;
    }

    /// Restarts the plan of the last failure (answer to `CellAction::Retry` when the
    /// device's address is still valid).
    pub fn retry_plan(self: &Rc<Self>) {
        let retry = {
            let mut st = self.state.borrow_mut();
            st.keep_backoff = false;
            if st.request.is_none() { None } else { st.retry.take() }
        };
        if let Some((title, plan)) = retry {
            self.start(title, plan, false, None);
        }
    }

    /// Forgets the current request because the device's address must be looked up again;
    /// the next `open` continues the backoff instead of resetting it.
    pub fn invalidate_for_retry(&self) {
        let mut st = self.state.borrow_mut();
        st.request = None;
        st.retry = None;
        st.keep_backoff = true;
    }

    /// The device's address is being looked up (or failed and will be retried). A stream
    /// that still plays is left alone.
    pub fn wait_route(&self, title: &str, text: &str, problem: bool) {
        {
            let st = self.state.borrow();
            if st.current.is_some() && !st.current_failed {
                return;
            }
        }
        self.title.set_text(title);
        self.title.set_visible(true);
        self.placeholder.set_visible(false);
        self.set_status(if problem { Status::Warning } else { Status::Connecting }, text);
    }

    pub fn quality(&self) -> Option<Quality> {
        self.state.borrow().quality
    }

    /// Sets the per-cell quality as if chosen in its menu.
    pub fn choose_quality(&self, q: Option<Quality>) {
        self.quality_action.activate(Some(&Quality::to_token(q).to_variant()));
    }

    // ------------------------------------------------------------ sound

    pub fn sound(&self) -> Sound {
        self.state.borrow().sound
    }

    /// Sets the sound from code (restored session, another cell turned on): no action emitted.
    pub fn set_sound(&self, sound: Sound) {
        self.state.borrow_mut().sound = sound;
        self.updating.set(true);
        self.speaker.set_active(sound.on);
        self.volume.set_value(sound.volume * 100.0);
        self.updating.set(false);
        self.update_speaker_icon();
        self.apply_sound();
    }

    /// Shows or hides the speaker (only channels with audio have it).
    pub fn set_audio_available(&self, available: bool) {
        self.audio_box.set_visible(available);
        // Leave room for the speaker next to the quality badge (narrow cells ellipsize the title).
        if let Some(badges) = self.title.parent() {
            badges.set_margin_end(if available { 140 } else { 60 });
        }
    }

    /// While the sound is on, this cell plays HD because SD has no audio (`note` says so).
    pub fn set_audio_note(&self, note: Option<String>) {
        self.state.borrow_mut().audio_note = note;
    }

    fn update_speaker_icon(&self) {
        let on = self.speaker.is_active();
        self.speaker.set_icon_name(if on { "audio-volume-high-symbolic" } else { "audio-volume-muted-symbolic" });
        self.speaker.set_tooltip_text(Some(if on {
            "Silenciar esta celda"
        } else {
            "Activar el sonido de esta celda (solo suena una a la vez)"
        }));
    }

    fn apply_sound(&self) {
        let st = self.state.borrow();
        let sound = st.sound;
        for p in [st.current.as_ref().map(|c| &c.player), st.pending.as_ref().map(|p| &p.slot.player)]
            .into_iter()
            .flatten()
        {
            p.set_sound(sound);
        }
    }

    /// Opens `primary` for `request` (no-op if it is already the current request).
    /// `fallback` is tried if `primary` fails before showing a frame.
    pub fn open(self: &Rc<Self>, request: Request, title: String, primary: Attempt, fallback: Option<Attempt>) {
        if self.state.borrow().request.as_ref() == Some(&request) {
            return;
        }
        {
            let mut st = self.state.borrow_mut();
            st.request = Some(request);
            st.retry_seq += 1; // cancels any scheduled reconnection
            st.retry = None;
            if !std::mem::take(&mut st.keep_backoff) {
                st.backoff.reset();
            }
        }
        self.start(title, Plan { primary, fallback }, false, None);
    }

    /// Forgets the current request so the next refresh reopens the stream (e.g. after the
    /// device's host or password changed). The current image stays until the new one arrives.
    pub fn invalidate(&self) {
        self.state.borrow_mut().request = None;
    }

    /// Stops everything and shows the empty cell.
    pub fn clear(&self) {
        {
            let mut st = self.state.borrow_mut();
            st.pending = None;
            st.current = None;
            st.request = None;
            st.assigned = None;
            st.current_failed = false;
            st.stall = None;
            st.retry_seq += 1;
            st.backoff.reset();
            st.retry = None;
            st.keep_backoff = false;
            st.sound = Sound::default();
            st.audio_note = None;
        }
        self.set_audio_available(false);
        self.set_sound(Sound::default());
        self.picture.set_paintable(None::<&gtk::gdk::Paintable>);
        self.title.set_visible(false);
        self.status.set_visible(false);
        self.status.set_tooltip_text(None);
        self.quality_button.set_label("–");
        self.placeholder.set_visible(true);
    }

    pub fn show_error(&self, title: &str, msg: &str) {
        eprintln!("{title}: error: {msg}");
        self.title.set_text(title);
        self.title.set_visible(true);
        self.placeholder.set_visible(false);
        self.set_status(Status::Error, &format!("Error: {msg}"));
    }

    fn start(self: &Rc<Self>, title: String, plan: Plan, use_fallback: bool, note: Option<String>) {
        let attempt = match (use_fallback, &plan.fallback) {
            (true, Some(fb)) => fb.clone(),
            _ => plan.primary.clone(),
        };
        let can_fallback = !use_fallback && plan.fallback.is_some();
        let id = {
            let mut st = self.state.borrow_mut();
            st.next_id += 1;
            st.pending = None; // a previous pending switch is abandoned
            st.next_id
        };
        let weak: Weak<Self> = Rc::downgrade(self);
        let sound = self.state.borrow().sound;
        let player = Player::new(&attempt.source, sound, move |ev| {
            if let Some(cell) = weak.upgrade() {
                cell.on_event(id, ev);
            }
        })
        .and_then(|p| p.play().map(|()| p));
        let player = match player {
            Ok(p) => p,
            Err(e) => {
                let msg = format!("{e:#}");
                return if can_fallback {
                    self.start_fallback(title, plan, &msg)
                } else {
                    self.fail(title, plan, &msg, false)
                };
            }
        };

        let (has_current, reconnecting) = {
            let st = self.state.borrow();
            (st.current.is_some(), st.current_failed || st.backoff.failures() > 0)
        };
        if !has_current {
            self.title.set_text(&title);
            self.title.set_visible(true);
        }
        self.placeholder.set_visible(false);
        let q = stream_label(attempt.main);
        let what = if reconnecting {
            format!("Reconectando a {title} {q}…")
        } else if has_current {
            format!("Cambiando a {title} {q}…")
        } else {
            format!("Conectando a {title} {q}…")
        };
        self.set_status(Status::Connecting, &what);
        self.state.borrow_mut().pending = Some(Pending {
            slot: Slot { id, title, main: attempt.main, plan, note, player, started: Instant::now() },
            can_fallback,
        });

        // A stream that connects but never shows a frame counts as failed. Only while it is
        // still pending: once it is on screen, the timeout must do nothing.
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(FIRST_FRAME_TIMEOUT, move || {
            let Some(cell) = weak.upgrade() else { return };
            let still_pending = cell.state.borrow().pending.as_ref().is_some_and(|p| p.slot.id == id);
            if still_pending {
                let msg = format!("sin imagen tras {} s", FIRST_FRAME_TIMEOUT.as_secs());
                cell.on_event(id, Event::Error { msg, auth: false });
            }
        });
    }

    fn start_fallback(self: &Rc<Self>, title: String, plan: Plan, why: &str) {
        let failed = stream_label(plan.primary.main);
        let other = stream_label(!plan.primary.main);
        let note = format!("{failed} no disponible, usando {other}");
        eprintln!("{title}: {failed} falló ({why}); pruebo {other}");
        self.status.set_tooltip_text(Some(&format!("{note}.\nMotivo: {why}")));
        self.start(title, plan, true, Some(note));
    }

    /// A stream could not be shown (or stopped). Schedules a reconnection with growing delays,
    /// except for wrong credentials: retrying those would get the account locked by Dahua.
    fn fail(self: &Rc<Self>, title: String, plan: Plan, msg: &str, auth: bool) {
        eprintln!("{title}: error: {msg}");
        self.title.set_text(&title);
        self.title.set_visible(true);
        self.placeholder.set_visible(false);
        if auth {
            self.status.set_tooltip_text(Some(msg));
            self.set_status(
                Status::Error,
                "Usuario o clave incorrectos. Corrígelos con clic derecho › Editar… \
                 (no reintento, para no bloquear la cuenta)",
            );
            return;
        }
        let failed_at = Instant::now();
        let (delay, failures, seq) = {
            let mut st = self.state.borrow_mut();
            let delay = st.backoff.next_delay();
            (delay, st.backoff.failures(), st.retry_seq)
        };
        self.status.set_tooltip_text(Some(msg));
        self.set_status(
            Status::Warning,
            &format!("Sin señal · reintento en {} s (intento {failures})", delay.as_secs()),
        );
        let weak = Rc::downgrade(self);
        glib::timeout_add_local_once(delay, move || {
            let Some(cell) = weak.upgrade() else { return };
            let still_wanted = {
                let mut st = cell.state.borrow_mut();
                let wanted = st.retry_seq == seq && st.request.is_some();
                if wanted {
                    st.retry = Some((title, plan));
                }
                wanted
            };
            if still_wanted {
                cell.emit(CellAction::Retry(failed_at));
            }
        });
    }

    /// Called every 2 s: a live stream whose frames stopped counts as failed.
    fn check_stall(self: &Rc<Self>) {
        let stalled = {
            let mut st = self.state.borrow_mut();
            if st.pending.is_some() || st.current_failed {
                return;
            }
            let Some((id, frames)) = st.current.as_ref().map(|c| (c.id, c.player.frames())) else { return };
            let Some(detector) = st.stall.as_mut() else { return };
            detector.is_stalled(frames, Instant::now(), STALL_TIMEOUT).then_some(id)
        };
        if let Some(id) = stalled {
            let msg = format!("sin imagen nueva desde hace {} s", STALL_TIMEOUT.as_secs());
            self.on_event(id, Event::Error { msg, auth: false });
        }
    }

    fn on_event(self: &Rc<Self>, id: u64, ev: Event) {
        // An end of stream is a failure like any other: the device or the network dropped it.
        let ev = match ev {
            Event::Eos => Event::Error { msg: "el equipo cerró el stream".into(), auth: false },
            other => other,
        };
        let mut st = self.state.borrow_mut();
        let is_pending = st.pending.as_ref().is_some_and(|p| p.slot.id == id);
        let is_current = st.current.as_ref().is_some_and(|s| s.id == id);
        if !is_pending && !is_current {
            return; // event from a player that was already replaced
        }
        match ev {
            Event::AudioFound => {
                let main = if is_pending {
                    st.pending.as_ref().map(|p| p.slot.main)
                } else {
                    st.current.as_ref().map(|c| c.main)
                };
                drop(st);
                if let Some(main) = main {
                    self.emit(CellAction::AudioFound(main));
                }
            }
            Event::FirstFrame if is_pending => {
                let Some(pending) = st.pending.take() else { return };
                let slot = pending.slot;
                let ms = slot.started.elapsed().as_millis();
                let decoder = slot.player.decoder().unwrap_or_else(|| "?".into());
                eprintln!(
                    "{} {}: primer frame en {ms} ms, decodificador {decoder}",
                    slot.title,
                    stream_label(slot.main)
                );
                self.picture.set_paintable(Some(slot.player.paintable()));
                self.title.set_text(&slot.title);
                self.title.set_visible(true);
                self.quality_button.set_label(stream_label(slot.main));
                let note = slot.note.clone();
                let audio_note = st.audio_note.clone().filter(|_| slot.main);
                st.stall = Some(StallDetector::new(slot.player.frames(), Instant::now()));
                st.current = Some(slot); // the previous player is dropped here (→ NULL)
                st.current_failed = false;
                st.backoff.reset();
                drop(st);
                match (note, audio_note) {
                    (Some(n), _) => self.set_status(Status::Warning, &format!("En vivo · {n}")),
                    // Not a problem, just why it is HD: a small notice, not a warning.
                    (None, Some(n)) => {
                        self.status.set_tooltip_text(Some(&format!("{n}. Se vuelve a SD al silenciar.")));
                        self.set_status(Status::Live, &format!("En vivo · {n}"));
                    }
                    (None, None) => {
                        self.status.set_tooltip_text(None);
                        self.set_status(Status::Live, "En vivo");
                    }
                }
            }
            Event::FirstFrame => {}
            Event::Error { msg, auth } if is_pending => {
                let Some(pending) = st.pending.take() else { return };
                let current_ok = st.current.is_some() && !st.current_failed;
                drop(st);
                let Pending { slot, can_fallback } = pending;
                match can_fallback {
                    // Wrong credentials would fail on the other stream too: don't try it.
                    true if !auth => self.start_fallback(slot.title, slot.plan, &msg),
                    _ if current_ok && !auth => {
                        // A switch failed but the old stream still plays: keep it, just report.
                        eprintln!("{}: error: {msg}", slot.title);
                        self.set_status(Status::Warning, &format!("No se pudo cambiar: {msg}"));
                    }
                    _ => self.fail(slot.title, slot.plan, &msg, auth),
                }
            }
            Event::Error { msg, auth } => {
                // The stream on screen failed. Its last image stays until the reconnection works.
                st.current_failed = true;
                let Some(cur) = st.current.as_ref() else { return };
                let (title, plan) = (cur.title.clone(), cur.plan.clone());
                let switching = st.pending.is_some();
                drop(st);
                if switching {
                    // A new stream is already on its way; it will replace this one.
                    self.set_status(Status::Warning, &format!("Sin señal: {msg}"));
                } else {
                    self.fail(title, plan, &msg, auth);
                }
            }
            Event::Eos => {}
        }
    }

    fn set_status(&self, status: Status, text: &str) {
        for class in ["status-connecting", "status-live", "status-warning", "status-error"] {
            self.status.remove_css_class(class);
        }
        self.status.add_css_class(match status {
            Status::Connecting => "status-connecting",
            Status::Live => "status-live",
            Status::Warning => "status-warning",
            Status::Error => "status-error",
        });
        self.status.set_text(text);
        self.status.set_visible(true);
        if std::env::var_os("DVRCTL_GUI_STATS").is_some() {
            eprintln!("[estado] celda {}: {status:?}: {text}", self.index);
        }
    }

    /// (player id, title + quality, frames, decoder) of what is on screen, for DVRCTL_GUI_STATS.
    pub fn stats(&self) -> Option<(u64, String, u64, Option<String>)> {
        let st = self.state.borrow();
        st.current.as_ref().map(|s| {
            let decoder = match (s.player.decoder(), s.player.audio_buffers()) {
                (d, Some(n)) => Some(format!("{}, audio {n} bloques", d.as_deref().unwrap_or("?"))),
                (d, None) => d,
            };
            (s.id, format!("{} {}", s.title, stream_label(s.main)), s.player.frames(), decoder)
        })
    }
}
