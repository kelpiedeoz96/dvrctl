//! Main window: device tree, video grid, layout buttons and quality selector.

use std::cell::{Cell, OnceCell, RefCell};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};
use std::time::Instant;

use dvrctl_core::config::{self, Config, Connect, Device};
use dvrctl_core::endpoint::{self, Endpoint, Via};
use dvrctl_core::p2p::{self, Tunnel};
use dvrctl_core::secrets::{Location, Secrets};
use gtk::prelude::*;
use gtk::{gio, glib};

use crate::cell::{Attempt, CellAction, Handler, Request, VideoCell};
use crate::forms::{self, DeviceForm};
use crate::layout::{Layout, pick_target};
use crate::reconnect::Backoff;
use crate::player::{Sound, Source, StreamSpec, TestFault};
use crate::session::{CellPrefs, Quality, Session, WindowState, wants_main};
use crate::tree::{self, RouteStatus, TreeItem};

/// How a device is reached right now (one per device, shared by all its cells).
enum Route {
    /// `endpoint::resolve` is running; `attempt` identifies this attempt.
    Resolving { attempt: u64 },
    Ready {
        attempt: u64,
        host: String,
        rtsp_port: u16,
        via: Via,
        /// Decided local in `auto`: re-checked (serial included) before reconnecting.
        checked_local: bool,
        since: Instant,
        /// Kept alive while the route is in use; dropping it closes the tunnel.
        tunnel: Option<Tunnel>,
    },
    /// Resolution failed; another attempt is scheduled.
    Failed { attempt: u64, msg: String, retry_in: u64 },
}

/// What is known about a channel's audio, per stream (`None` = not known yet).
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct AudioAvail {
    main: Option<bool>,
    sub: Option<bool>,
    /// A DESCRIBE was already tried (never repeated in this session).
    tried: bool,
}

impl AudioAvail {
    fn any(&self) -> bool {
        self.main == Some(true) || self.sub == Some(true)
    }

    /// Sound wanted but only the main stream (HD) has it.
    fn only_main(&self) -> bool {
        self.main == Some(true) && self.sub != Some(true)
    }
}

/// Small notice on a cell that plays HD only because of the sound.
const AUDIO_HD_NOTE: &str = "HD por el audio (el SD no trae sonido)";

/// Answer of `App::target`.
enum Target {
    At(String, u16),
    Looking,
    /// Last attempt failed (message); next one in N seconds.
    Retrying(String, u64),
}

fn short_via(via: Via) -> &'static str {
    match via {
        Via::Local => "Local",
        Via::P2p(p2p::Route::Direct) => "P2P",
        Via::P2p(p2p::Route::Relay) => "P2P relay",
    }
}

impl Route {
    fn attempt(&self) -> u64 {
        match self {
            Route::Resolving { attempt } | Route::Ready { attempt, .. } | Route::Failed { attempt, .. } => *attempt,
        }
    }
}

/// Test modes (DVRCTL_GUI_TEST_SOURCE): local test pattern instead of cameras.
/// `hd-falla` additionally makes every HD stream fail, to exercise the fallback.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TestMode {
    Off,
    Pattern,
    HdFails,
    /// Streams end every ~8 s (reconnection test).
    Cut,
    /// Streams freeze every ~8 s without an error (frozen-stream watchdog test).
    Freeze,
}

pub struct App {
    me: Weak<App>,
    dir: PathBuf,
    devices: RefCell<Vec<Device>>,
    window: OnceCell<gtk::ApplicationWindow>,
    /// Holds the device tree; replaced when devices change.
    tree_slot: gtk::Box,
    secrets: OnceCell<Secrets>,
    /// Passwords already read from the keyring (memory only, never written or printed).
    passwords: RefCell<HashMap<String, String>>,
    test: TestMode,
    grid: gtk::Grid,
    cells: RefCell<Vec<Rc<VideoCell>>>,
    layout: Cell<Layout>,
    selected: Cell<usize>,
    maximized: Cell<Option<usize>>,
    session: RefCell<Session>,
    layout_buttons: RefCell<Vec<(Layout, gtk::ToggleButton)>>,
    routes: RefCell<HashMap<String, Route>>,
    route_backoff: RefCell<HashMap<String, Backoff>>,
    route_attempt: Cell<u64>,
    route_status: Rc<RouteStatus>,
    /// Audio per (device, channel), learned with DESCRIBE or from the player.
    audio: RefCell<HashMap<(String, u32), AudioAvail>>,
    /// Devices with a DESCRIBE task running.
    describing: RefCell<std::collections::HashSet<String>>,
    /// A gui.toml write is scheduled (volume changes are saved once the slider rests).
    save_scheduled: Cell<bool>,
}

impl App {
    fn handler(&self) -> Handler {
        let me = self.me.clone();
        Rc::new(move |index, action| {
            if let Some(app) = me.upgrade() {
                app.on_cell_action(index, action);
            }
        })
    }

    fn cell(&self, index: usize) -> Option<Rc<VideoCell>> {
        self.cells.borrow().get(index).cloned()
    }

    fn total_channels(&self) -> usize {
        self.devices.borrow().iter().map(|d| d.channels as usize).sum()
    }

    // ------------------------------------------------------------ layout

    pub fn set_layout(&self, layout: Layout) {
        self.apply_layout(layout, true);
    }

    /// Changes the layout. With `autofill`, "Todas" opens every channel.
    fn apply_layout(&self, layout: Layout, autofill: bool) {
        let n = layout.places(self.total_channels()).len();
        {
            let session = self.session.borrow();
            let mut cells = self.cells.borrow_mut();
            while cells.len() < n {
                let index = cells.len();
                let cell = VideoCell::new(index, session.cell_quality(index));
                cell.set_handler(self.handler());
                cells.push(cell);
            }
            // Cells beyond the new layout are dropped, which stops their streams.
            cells.truncate(n);
        }
        self.layout.set(layout);
        self.maximized.set(None);
        if self.selected.get() >= n {
            self.selected.set(0);
        }

        if layout == Layout::All && autofill {
            let all: Vec<(String, u32)> = self
                .devices
                .borrow()
                .iter()
                .flat_map(|d| (1..=d.channels).map(move |ch| (d.name.clone(), ch)))
                .collect();
            for (i, (dev, ch)) in all.iter().enumerate().take(n) {
                self.open_in(i, dev, *ch);
            }
            // Leftover cells of the square stay empty.
            for cell in self.cells.borrow().iter().skip(all.len()) {
                cell.clear();
            }
        }

        for (l, button) in self.layout_buttons.borrow().iter() {
            if *l == layout && !button.is_active() {
                button.set_active(true);
            }
        }
        self.relayout();
        self.refresh_all();
    }

    fn relayout(&self) {
        while let Some(child) = self.grid.first_child() {
            self.grid.remove(&child);
        }
        let cells = self.cells.borrow();
        match self.maximized.get() {
            Some(i) if i < cells.len() => self.grid.attach(cells[i].widget(), 0, 0, 1, 1),
            _ => {
                for (cell, p) in cells.iter().zip(self.layout.get().places(self.total_channels())) {
                    self.grid.attach(cell.widget(), p.col, p.row, p.width, p.height);
                }
            }
        }
        for (i, cell) in cells.iter().enumerate() {
            cell.set_selected(i == self.selected.get() && cells.len() > 1);
        }
    }

    fn select(&self, index: usize) {
        self.selected.set(index);
        let cells = self.cells.borrow();
        for (i, cell) in cells.iter().enumerate() {
            cell.set_selected(i == index && cells.len() > 1);
        }
    }

    fn toggle_maximize(&self, index: usize) {
        let new = if self.maximized.get() == Some(index) { None } else { Some(index) };
        self.maximized.set(new);
        self.select(index);
        self.relayout();
        self.refresh(index); // Auto quality: HD when maximized, SD when restored
    }

    pub fn unmaximize(&self) {
        if let Some(i) = self.maximized.get() {
            self.toggle_maximize(i);
        }
    }

    // ------------------------------------------------------------ opening streams

    /// Double click in the tree.
    pub fn open_from_tree(&self, device: &str, channel: u32) {
        let occupied: Vec<bool> = self.cells.borrow().iter().map(|c| c.assigned().is_some()).collect();
        let target = pick_target(self.selected.get(), &occupied);
        self.open_in(target, device, channel);
        self.select(target);
    }

    fn open_in(&self, index: usize, device: &str, channel: u32) {
        let Some(cell) = self.cell(index) else { return };
        let title = format!("{device} · Canal {channel}");
        let found = self.devices.borrow().iter().find(|d| d.name == device).cloned();
        match found {
            None => return cell.show_error(&title, "ese equipo no está en devices.toml"),
            Some(d) if channel == 0 || channel > d.channels => {
                return cell.show_error(&title, &format!("el equipo tiene canales 1 a {}", d.channels));
            }
            Some(_) => {}
        }
        cell.assign(device, channel);
        // The channel's own sound (muted by default); only one cell may sound.
        let (on, volume) = self.session.borrow().audio_of(device, channel);
        let someone_else = self.cells.borrow().iter().enumerate().any(|(i, c)| i != index && c.sound().on);
        cell.set_sound(Sound { on: on && !someone_else, volume: f64::from(volume) / 100.0 });
        cell.set_audio_note(None);
        cell.set_audio_available(self.audio.borrow().get(&(device.to_string(), channel)).is_some_and(|a| a.any()));
        self.refresh(index);
        self.release_unused_routes();
    }

    /// Makes cell `index` play what it should (channel × effective quality).
    fn refresh(&self, index: usize) {
        let Some(cell) = self.cell(index) else { return };
        let Some((device, channel)) = cell.assigned() else { return };
        let maximized = self.maximized.get() == Some(index);
        let main = wants_main(self.session.borrow().quality, cell.quality(), maximized);
        let title = format!("{device} · Canal {channel}");
        let (host, rtsp_port) = match self.target(&device) {
            Ok(Target::At(host, port)) => (host, port),
            Ok(Target::Looking) => {
                return cell.wait_route(&title, &format!("Buscando cómo llegar a {device}…"), false);
            }
            Ok(Target::Retrying(msg, secs)) => {
                return cell.wait_route(&title, &format!("Sin conexión con {device} · reintento en {secs} s: {msg}"), true);
            }
            Err(e) => return cell.show_error(&title, &e),
        };
        // Sound: show the speaker if the channel has audio; if it is on and only HD carries
        // it, play HD while it stays on (the DVR's config is never changed).
        let avail = self.audio_avail(&device, channel, &host, rtsp_port);
        cell.set_audio_available(avail.any());
        let forced = !main && cell.sound().on && avail.only_main();
        cell.set_audio_note(forced.then(|| AUDIO_HD_NOTE.to_string()));
        let main = main || forced;
        let request = Request { device: device.clone(), channel, main, at: format!("{host}:{rtsp_port}") };
        match self.source(&device, &host, rtsp_port, channel, main) {
            Ok(primary) => {
                let fallback = self
                    .source(&device, &host, rtsp_port, channel, !main)
                    .ok()
                    .map(|source| Attempt { source, main: !main });
                cell.open(request, title, Attempt { source: primary, main }, fallback);
            }
            Err(e) => cell.show_error(&title, &e),
        }
    }

    // ------------------------------------------------------------ audio

    /// What is known about the audio of a channel; starts a background DESCRIBE of the
    /// device's open channels if some are unknown.
    fn audio_avail(&self, device: &str, channel: u32, host: &str, rtsp_port: u16) -> AudioAvail {
        if self.test != TestMode::Off {
            // Test pattern: channel 1 has a tone in HD only (exercises the switch to HD).
            return AudioAvail { main: Some(channel == 1), sub: Some(false), tried: true };
        }
        let known = self.audio.borrow().get(&(device.to_string(), channel)).copied().unwrap_or_default();
        if !known.tried && !self.describing.borrow().contains(device) {
            self.start_describe(device, host, rtsp_port);
        }
        known
    }

    /// DESCRIBE (main and sub) of every open channel of `device` not asked yet, in series
    /// (one RTSP connection at a time, also through a P2P tunnel). Read-only.
    fn start_describe(&self, device: &str, host: &str, rtsp_port: u16) {
        let Some(d) = self.find_device(device) else { return };
        let mut channels: Vec<u32> = self
            .cells
            .borrow()
            .iter()
            .filter_map(|c| c.assigned())
            .filter(|(dev, _)| dev == device)
            .map(|(_, ch)| ch)
            .filter(|ch| !self.audio.borrow().get(&(device.to_string(), *ch)).is_some_and(|a| a.tried))
            .collect();
        channels.sort_unstable();
        channels.dedup();
        if channels.is_empty() {
            return;
        }
        let Ok(password) = self.password(&d) else { return };
        for ch in &channels {
            self.audio.borrow_mut().entry((device.to_string(), *ch)).or_default().tried = true;
        }
        self.describing.borrow_mut().insert(device.to_string());
        let (host, user, name) = (host.to_string(), d.user.clone(), d.name.clone());
        let label = name.clone();
        let me = self.me.clone();
        crate::runtime::run(
            async move {
                use dvrctl_core::rtsp::{Describer, Stream};
                let mut describer = Describer::new(&host, rtsp_port);
                let mut out = Vec::new();
                'all: for ch in channels {
                    let mut found = [None, None];
                    for (i, stream) in [Stream::Main, Stream::Sub].into_iter().enumerate() {
                        // Through a busy P2P relay an answer can be late: one more try with
                        // more time (a timeout is not a failed login).
                        for secs in [10, 20] {
                            let t = std::time::Duration::from_secs(secs);
                            match describer.describe(&user, &password, ch, stream, t).await {
                                Ok(info) => {
                                    found[i] = Some(info.has_audio());
                                    break;
                                }
                                // Never insist with a wrong password (Dahua locks the account).
                                Err(dvrctl_core::dahua::ApiError::Auth { .. }) => break 'all,
                                Err(e) => eprintln!(
                                    "aviso: {label} canal {ch} {}: no pude ver si trae audio ({e})",
                                    stream.label()
                                ),
                            }
                        }
                    }
                    out.push((ch, found[0], found[1]));
                }
                out
            },
            move |res| {
                let Some(app) = me.upgrade() else { return };
                app.describing.borrow_mut().remove(&name);
                if let Ok(found) = res {
                    for (ch, main, sub) in found {
                        app.learn_audio(&name, ch, main, sub);
                    }
                }
            },
        );
    }

    /// Records what is known about a channel's audio and updates its cells.
    fn learn_audio(&self, device: &str, channel: u32, main: Option<bool>, sub: Option<bool>) {
        {
            let mut audio = self.audio.borrow_mut();
            let a = audio.entry((device.to_string(), channel)).or_default();
            let before = (a.main, a.sub);
            // A detected audio track (`Some(true)`) is never overwritten by "no".
            if main.is_some() && a.main != Some(true) {
                a.main = main;
            }
            if sub.is_some() && a.sub != Some(true) {
                a.sub = sub;
            }
            if a.any() && (a.main, a.sub) != before {
                eprintln!(
                    "{device} canal {channel}: audio en {}",
                    match (a.main, a.sub) {
                        (Some(true), Some(true)) => "HD y SD",
                        (Some(true), _) => "HD (el SD no trae audio)",
                        _ => "SD",
                    }
                );
            }
        }
        let n = self.cells.borrow().len();
        for i in 0..n {
            if self.cell(i).and_then(|c| c.assigned()).is_some_and(|(d, ch)| d == device && ch == channel) {
                self.refresh(i);
            }
        }
    }

    /// The speaker or volume of cell `index` changed: only one cell sounds; save per channel.
    fn on_sound(&self, index: usize) {
        let Some(cell) = self.cell(index) else { return };
        let Some((device, channel)) = cell.assigned() else { return };
        let sound = cell.sound();
        if sound.on {
            let others: Vec<usize> = self
                .cells
                .borrow()
                .iter()
                .enumerate()
                .filter(|(i, c)| *i != index && c.sound().on)
                .map(|(i, _)| i)
                .collect();
            for i in others {
                if let Some(other) = self.cell(i) {
                    other.set_sound(Sound { on: false, ..other.sound() });
                    // It may have been playing HD only for the sound.
                    self.refresh(i);
                }
            }
        }
        let volume = (sound.volume * 100.0).round().clamp(0.0, 255.0) as u8;
        self.session.borrow_mut().set_audio(&device, channel, sound.on, volume);
        self.schedule_save();
        self.refresh(index);
    }

    /// Saves gui.toml a moment later (dragging the volume slider would write it many times).
    fn schedule_save(&self) {
        if self.save_scheduled.replace(true) {
            return;
        }
        let me = self.me.clone();
        glib::timeout_add_local_once(std::time::Duration::from_millis(800), move || {
            if let Some(app) = me.upgrade() {
                app.save_scheduled.set(false);
                app.save_session();
            }
        });
    }

    // ------------------------------------------------------------ routes (local / P2P)

    fn find_device(&self, name: &str) -> Option<Device> {
        self.devices.borrow().iter().find(|d| d.name == name).cloned()
    }

    /// Where to play `device` from right now. Starts looking it up if needed (the cells are
    /// refreshed when the answer arrives).
    fn target(&self, device: &str) -> Result<Target, String> {
        let d = self.find_device(device).ok_or_else(|| format!("{device} no está en devices.toml"))?;
        if self.test != TestMode::Off {
            return Ok(Target::At("127.0.0.1".into(), 0));
        }
        if d.connect_mode() == Connect::Local {
            if d.host.is_empty() {
                return Err(format!("{device} no tiene IP ni número de serie guardados"));
            }
            self.route_status.set(device, "Local", "Conexión local fijada en la configuración");
            return Ok(Target::At(d.host.clone(), d.rtsp_port));
        }
        let state = match self.routes.borrow().get(device) {
            Some(Route::Ready { host, rtsp_port, .. }) => Some(Target::At(host.clone(), *rtsp_port)),
            Some(Route::Resolving { .. }) => Some(Target::Looking),
            Some(Route::Failed { msg, retry_in, .. }) => Some(Target::Retrying(msg.clone(), *retry_in)),
            None => None,
        };
        match state {
            Some(t) => Ok(t),
            None => {
                self.start_resolve(&d);
                Ok(Target::Looking)
            }
        }
    }

    fn next_attempt(&self) -> u64 {
        self.route_attempt.set(self.route_attempt.get() + 1);
        self.route_attempt.get()
    }

    fn start_resolve(&self, d: &Device) {
        let attempt = self.next_attempt();
        self.routes.borrow_mut().insert(d.name.clone(), Route::Resolving { attempt });
        let tip = match d.connect_mode() {
            Connect::P2p => format!("Abriendo el túnel P2P (SN {})", d.serial.as_deref().unwrap_or("?")),
            _ => format!("Probando {}:{} y comprobando su número de serie", d.host, d.http_port),
        };
        self.route_status.set(&d.name, "Buscando…", &tip);
        let device = d.clone();
        let name = d.name.clone();
        let me = self.me.clone();
        crate::runtime::run(
            async move {
                endpoint::resolve(&device, &p2p::TunnelOpts::default()).await.map_err(|e| format!("{e:#}"))
            },
            move |res| {
                if let Some(app) = me.upgrade() {
                    app.on_resolved(&name, attempt, res.and_then(|r| r));
                }
            },
        );
    }

    fn on_resolved(&self, name: &str, attempt: u64, res: Result<Endpoint, String>) {
        let current = self.routes.borrow().get(name).map(Route::attempt);
        if current != Some(attempt) {
            return; // superseded or no longer needed: dropping the endpoint closes its tunnel
        }
        let Some(d) = self.find_device(name) else {
            self.routes.borrow_mut().remove(name);
            return;
        };
        match res {
            Ok(ep) => {
                let summary = ep.summary(&d);
                eprintln!("{name}: {summary}");
                self.route_status.set(name, &format!("{} · {}", short_via(ep.via), ep.why.short()), &summary);
                self.route_backoff.borrow_mut().remove(name);
                if let Some(t) = &ep.tunnel {
                    self.watch_tunnel(name, attempt, t);
                }
                let checked_local = ep.via == Via::Local && d.connect_mode() == Connect::Auto;
                self.routes.borrow_mut().insert(
                    name.to_string(),
                    Route::Ready {
                        attempt,
                        host: ep.host.clone(),
                        rtsp_port: ep.rtsp_port,
                        via: ep.via,
                        checked_local,
                        since: Instant::now(),
                        tunnel: ep.tunnel,
                    },
                );
            }
            Err(msg) => {
                let delay = self.route_backoff.borrow_mut().entry(name.to_string()).or_default().next_delay();
                eprintln!("{name}: error: {msg} (reintento en {} s)", delay.as_secs());
                self.route_status.set(name, "Sin conexión", &msg);
                self.routes
                    .borrow_mut()
                    .insert(name.to_string(), Route::Failed { attempt, msg, retry_in: delay.as_secs() });
                let me = self.me.clone();
                let name = name.to_string();
                glib::timeout_add_local_once(delay, move || {
                    let Some(app) = me.upgrade() else { return };
                    let still_failed = matches!(app.routes.borrow().get(&name), Some(Route::Failed { attempt: g, .. }) if *g == attempt);
                    if still_failed {
                        app.routes.borrow_mut().remove(&name);
                        app.refresh_device(&name);
                    }
                });
            }
        }
        self.refresh_device(name);
    }

    /// When the tunnel dies, forget the route: the cells look for a new one.
    fn watch_tunnel(&self, name: &str, attempt: u64, tunnel: &Tunnel) {
        let mut rx = tunnel.subscribe();
        let me = self.me.clone();
        let name = name.to_string();
        crate::runtime::run(
            async move {
                loop {
                    if let p2p::State::Down(why) = rx.borrow().clone() {
                        return Some(why);
                    }
                    if rx.changed().await.is_err() {
                        return None; // we closed it ourselves
                    }
                }
            },
            move |res| {
                let (Some(app), Ok(Some(why))) = (me.upgrade(), res) else { return };
                let ours = matches!(app.routes.borrow().get(&name), Some(Route::Ready { attempt: g, .. }) if *g == attempt);
                if ours {
                    eprintln!("{name}: el túnel P2P se cayó ({why}); busco ruta de nuevo");
                    app.routes.borrow_mut().remove(&name);
                    app.route_status.set(&name, "Túnel caído", &why);
                    app.refresh_device(&name);
                }
            },
        );
    }

    /// Refreshes every cell showing `device` (cells already playing from the same address
    /// are left alone).
    fn refresh_device(&self, device: &str) {
        let n = self.cells.borrow().len();
        for i in 0..n {
            if self.cell(i).and_then(|c| c.assigned()).is_some_and(|(d, _)| d == device) {
                self.refresh(i);
            }
        }
    }

    /// A cell wants to reconnect after failing at `failed_at`.
    fn on_retry(&self, index: usize, failed_at: Instant) {
        let Some(cell) = self.cell(index) else { return };
        let Some((device, _)) = cell.assigned() else { return };
        // Is the address it used still trustworthy?
        let stale = match self.routes.borrow().get(&device) {
            // Local in auto: the network may have changed (and the same IP may now be another
            // device): check again, serial number included, before sending the password.
            Some(Route::Ready { checked_local: true, since, .. }) => *since < failed_at,
            // A P2P tunnel that is still up stays (other channels use it); if it died,
            // `watch_tunnel` normally removed it already.
            Some(Route::Ready { tunnel: Some(t), .. }) => t.state() != p2p::State::Up,
            Some(Route::Ready { .. }) => false,
            Some(_) => true,
            None => self.test == TestMode::Off && self.find_device(&device).is_some_and(|d| d.connect_mode() != Connect::Local),
        };
        if !stale {
            return cell.retry_plan();
        }
        let resolving = matches!(self.routes.borrow().get(&device), Some(Route::Resolving { .. }));
        if !resolving {
            self.routes.borrow_mut().remove(&device);
        }
        cell.invalidate_for_retry();
        self.refresh(index);
    }

    /// Closes the routes (and tunnels) of devices no cell shows.
    fn release_unused_routes(&self) {
        let used: std::collections::HashSet<String> =
            self.cells.borrow().iter().filter_map(|c| c.assigned().map(|(d, _)| d)).collect();
        let unused: Vec<String> = self.routes.borrow().keys().filter(|k| !used.contains(*k)).cloned().collect();
        for name in unused {
            let gone = self.routes.borrow_mut().remove(&name);
            if let Some(Route::Ready { via: Via::P2p(_), .. }) = gone {
                eprintln!("{name}: túnel P2P cerrado (ninguna celda lo usa)");
            }
            self.route_status.clear(&name);
        }
    }

    fn refresh_all(&self) {
        let n = self.cells.borrow().len();
        for i in 0..n {
            self.refresh(i);
        }
        self.release_unused_routes();
    }

    /// What to play for `channel` of `device`, reached at `host:rtsp_port` (see `target`).
    fn source(&self, device: &str, host: &str, rtsp_port: u16, channel: u32, main: bool) -> Result<Source, String> {
        let d = self.find_device(device).ok_or_else(|| format!("{device} no está en devices.toml"))?;
        let password = match self.test {
            // Test pattern: channel 1 has a tone in HD only (see `audio_avail`).
            TestMode::Pattern => return Ok(Source::Test { hd: main, fault: TestFault::None, audio: main && channel == 1 }),
            TestMode::Cut => {
                return Ok(Source::Test { hd: main, fault: TestFault::EndAfter(120), audio: main && channel == 1 });
            }
            TestMode::Freeze => {
                return Ok(Source::Test { hd: main, fault: TestFault::FreezeAfter(120), audio: main && channel == 1 });
            }
            TestMode::HdFails if !main => return Ok(Source::Test { hd: false, fault: TestFault::None, audio: false }),
            // Nothing listens on 127.0.0.1:1: a guaranteed, local-only failure.
            TestMode::HdFails => {
                return Ok(Source::Rtsp(StreamSpec {
                    host: "127.0.0.1".into(),
                    rtsp_port: 1,
                    channel,
                    main,
                    user: "prueba".into(),
                    password: "prueba".into(),
                }));
            }
            TestMode::Off => self.password(&d)?,
        };
        Ok(Source::Rtsp(StreamSpec {
            host: host.to_string(),
            rtsp_port,
            channel,
            main,
            user: d.user.clone(),
            password,
        }))
    }

    fn password(&self, device: &Device) -> Result<String, String> {
        if let Some(pw) = self.passwords.borrow().get(&device.name) {
            return Ok(pw.clone());
        }
        // Opened lazily: talking to the keyring (D-Bus) is only needed to play.
        let secrets = self.secrets.get_or_init(|| Secrets::open(&self.dir));
        let (pw, location) = secrets.get(&device.name).map_err(|e| format!("{e:#}"))?;
        if let Location::File { path, reason } = location {
            eprintln!("aviso: clave leída de {} (sin keyring: {reason})", path.display());
        }
        self.passwords.borrow_mut().insert(device.name.clone(), pw.clone());
        Ok(pw)
    }

    // ------------------------------------------------------------ devices

    pub fn devices(&self) -> Vec<Device> {
        self.devices.borrow().clone()
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }

    pub fn window(&self) -> Option<&gtk::ApplicationWindow> {
        self.window.get()
    }

    fn rebuild_tree(&self) {
        while let Some(child) = self.tree_slot.first_child() {
            self.tree_slot.remove(&child);
        }
        let me = self.me.clone();
        let devices = self.devices.borrow().clone();
        self.tree_slot.append(&tree::build(&devices, self.route_status.clone(), move |name, ch| {
            if let Some(app) = me.upgrade() {
                app.open_from_tree(name, ch);
            }
        }));
    }

    /// Re-reads devices.toml after adding/editing/removing: rebuilds the tree, closes cells of
    /// removed devices and reconnects cells of edited ones.
    pub fn reload_devices(&self) {
        let cfg = match Config::load(&self.dir) {
            Ok(cfg) => cfg,
            Err(e) => return eprintln!("error: {e:#}"),
        };
        let old = self.devices.replace(cfg.devices);
        // Passwords may have changed: read them again when needed.
        self.passwords.borrow_mut().clear();
        // Host, serial or connection may have changed: look the route up again.
        for o in &old {
            if self.find_device(&o.name).as_ref() != Some(o) {
                self.routes.borrow_mut().remove(&o.name);
                self.route_backoff.borrow_mut().remove(&o.name);
                self.route_status.clear(&o.name);
            }
        }
        let cells = self.cells.borrow().clone();
        for cell in &cells {
            let Some((name, channel)) = cell.assigned() else { continue };
            let new = self.devices.borrow().iter().find(|d| d.name == name).cloned();
            match new {
                Some(d) if channel <= d.channels => {
                    if old.iter().find(|o| o.name == name) != Some(&d) {
                        cell.invalidate();
                    }
                }
                _ => cell.clear(),
            }
        }
        self.rebuild_tree();
        self.refresh_all();
    }

    fn ask_remove(&self, name: &str) {
        let Some(window) = self.window.get() else { return };
        let dialog = gtk::AlertDialog::builder()
            .modal(true)
            .message(format!("¿Quitar «{name}»?"))
            .detail("Se borrará de devices.toml junto con su clave. Las celdas que lo muestran se cerrarán.")
            .buttons(["Cancelar", "Quitar"])
            .cancel_button(0)
            .default_button(0)
            .build();
        let me = self.me.clone();
        let name = name.to_string();
        dialog.choose(Some(window), None::<&gio::Cancellable>, move |res| {
            if res != Ok(1) {
                return;
            }
            let Some(app) = me.upgrade() else { return };
            let dir = app.dir.clone();
            let target = name.clone();
            crate::runtime::run_blocking(
                move || forms::remove(&dir, &Secrets::open(&dir), &target).map_err(|e| format!("{e:#}")),
                move |res| {
                    let Some(app) = me.upgrade() else { return };
                    match res.and_then(|r| r) {
                        Ok(()) => app.reload_devices(),
                        Err(e) => app.alert(&format!("No se pudo quitar «{name}»"), &e),
                    }
                },
            );
        });
    }

    pub fn alert(&self, message: &str, detail: &str) {
        let dialog = gtk::AlertDialog::builder().modal(true).message(message).detail(detail).build();
        dialog.show(self.window.get());
    }

    fn install_actions(&self, window: &gtk::ApplicationWindow) {
        let add = gio::SimpleAction::new("add-device", None);
        let me = self.me.clone();
        add.connect_activate(move |_, _| {
            if let Some(app) = me.upgrade() {
                crate::add_dialog::open(&app, DeviceForm::default(), None, None);
            }
        });
        window.add_action(&add);

        let search = gio::SimpleAction::new("search-network", None);
        let me = self.me.clone();
        search.connect_activate(move |_, _| {
            if let Some(app) = me.upgrade() {
                crate::search_dialog::open(&app);
            }
        });
        window.add_action(&search);

        let edit = gio::SimpleAction::new("edit-device", Some(glib::VariantTy::STRING));
        let me = self.me.clone();
        edit.connect_activate(move |_, param| {
            let (Some(app), Some(name)) = (me.upgrade(), param.and_then(|p| p.get::<String>())) else { return };
            let device = app.devices.borrow().iter().find(|d| d.name == name).cloned();
            if let Some(d) = device {
                crate::add_dialog::open(&app, DeviceForm::from_device(&d), Some(name), None);
            }
        });
        window.add_action(&edit);

        let remove = gio::SimpleAction::new("remove-device", Some(glib::VariantTy::STRING));
        let me = self.me.clone();
        remove.connect_activate(move |_, param| {
            if let (Some(app), Some(name)) = (me.upgrade(), param.and_then(|p| p.get::<String>())) {
                app.ask_remove(&name);
            }
        });
        window.add_action(&remove);
    }

    // ------------------------------------------------------------ actions

    fn on_cell_action(&self, index: usize, action: CellAction) {
        match action {
            CellAction::Select => self.select(index),
            CellAction::ToggleMaximize => self.toggle_maximize(index),
            CellAction::Drop(item) => {
                if let Some(TreeItem::Channel(device, channel)) = TreeItem::decode(&item) {
                    self.open_in(index, &device, channel);
                    self.select(index);
                }
            }
            CellAction::Close => {
                if let Some(cell) = self.cell(index) {
                    cell.clear();
                }
                if self.maximized.get() == Some(index) {
                    self.unmaximize();
                }
                self.release_unused_routes();
            }
            CellAction::Retry(failed_at) => self.on_retry(index, failed_at),
            CellAction::Sound => self.on_sound(index),
            CellAction::AudioFound(main) => {
                if let Some((device, channel)) = self.cell(index).and_then(|c| c.assigned()) {
                    let (m, s) = if main { (Some(true), None) } else { (None, Some(true)) };
                    self.learn_audio(&device, channel, m, s);
                }
            }
            CellAction::QualityChanged => {
                // The cell already holds its choice; the snapshot picks it up.
                self.save_session();
                self.refresh(index);
            }
        }
    }

    fn set_global_quality(&self, q: Quality) {
        if self.session.borrow().quality == q {
            return;
        }
        self.session.borrow_mut().quality = q;
        self.save_session();
        self.refresh_all();
    }

    /// Current state as it goes to gui.toml: quality, layout, window size, and per cell its
    /// channel and quality override.
    fn snapshot(&self) -> Session {
        let mut s = self.session.borrow().clone();
        s.layout = self.layout.get();
        if let Some(w) = self.window.get() {
            let (width, height) = w.default_size();
            if width > 0 && height > 0 {
                s.window = Some(WindowState { width, height, maximized: w.is_maximized() });
            }
        }
        s.cells = self
            .cells
            .borrow()
            .iter()
            .enumerate()
            .filter_map(|(index, cell)| {
                let assigned = cell.assigned();
                let quality = cell.quality();
                (assigned.is_some() || quality.is_some()).then(|| CellPrefs {
                    index,
                    quality,
                    device: assigned.as_ref().map(|(d, _)| d.clone()),
                    channel: assigned.map(|(_, c)| c),
                })
            })
            .collect();
        s
    }

    fn save_session(&self) {
        let snapshot = self.snapshot();
        if let Err(e) = snapshot.save(&self.dir) {
            eprintln!("aviso: no se pudo guardar gui.toml: {e:#}");
        }
        *self.session.borrow_mut() = snapshot;
    }

    fn run_step(&self, step: crate::script::Step, window: &gtk::ApplicationWindow) {
        use crate::script::Step;
        match step {
            Step::Maximize(i) => self.toggle_maximize(i),
            Step::Restore => self.unmaximize(),
            Step::Quality(q) => self.set_global_quality(q),
            Step::CellQuality(i, q) => {
                if let Some(cell) = self.cell(i) {
                    cell.choose_quality(q);
                }
            }
            Step::Layout(l) => self.set_layout(l),
            Step::Open(i, dev, ch) => {
                self.open_in(i, &dev, ch);
                self.select(i);
            }
            Step::AddDialog => {
                let _ = gtk::prelude::WidgetExt::activate_action(window, "win.add-device", None);
            }
            Step::SearchDialog => {
                let _ = gtk::prelude::WidgetExt::activate_action(window, "win.search-network", None);
            }
            Step::Sound(i, on) => {
                if let Some(cell) = self.cell(i) {
                    cell.set_sound(Sound { on, ..cell.sound() });
                    self.on_sound(i);
                }
            }
            Step::Volume(i, v) => {
                if let Some(cell) = self.cell(i) {
                    cell.set_sound(Sound { volume: f64::from(v) / 100.0, ..cell.sound() });
                    self.on_sound(i);
                }
            }
            Step::DropTunnels => {
                let p2p: Vec<String> = self
                    .routes
                    .borrow()
                    .iter()
                    .filter(|(_, r)| matches!(r, Route::Ready { via: Via::P2p(_), .. }))
                    .map(|(n, _)| n.clone())
                    .collect();
                for name in p2p {
                    eprintln!("{name}: [prueba] cierro el túnel P2P");
                    self.routes.borrow_mut().remove(&name);
                    self.route_status.set(&name, "Túnel caído", "cerrado por DVRCTL_GUI_SCRIPT");
                }
            }
            Step::Capture(path) => {
                // The whole window; a few frames later if nothing was drawn yet.
                let target: gtk::Widget = window.clone().upcast();
                let tries = Cell::new(0);
                glib::timeout_add_local(std::time::Duration::from_millis(100), move || {
                    tries.set(tries.get() + 1);
                    match capture(&target, &path) {
                        Ok(()) => eprintln!("captura guardada en {path}"),
                        Err(_) if tries.get() < 20 => return glib::ControlFlow::Continue,
                        Err(e) => eprintln!("no se pudo guardar la captura {path}: {e}"),
                    }
                    glib::ControlFlow::Break
                });
            }
            Step::Quit => window.close(),
        }
    }

    /// Per-cell stats for DVRCTL_GUI_STATS.
    pub fn stats(&self) -> Vec<(usize, u64, String, u64, Option<String>)> {
        self.cells
            .borrow()
            .iter()
            .enumerate()
            .filter_map(|(i, c)| c.stats().map(|(id, t, f, d)| (i, id, t, f, d)))
            .collect()
    }
}

pub fn build(app: &gtk::Application) {
    let (dir, devices, load_error) = match config::config_dir() {
        Ok(dir) => match Config::load(&dir) {
            Ok(cfg) => (dir, cfg.devices, None),
            Err(e) => (dir, Vec::new(), Some(format!("{e:#}"))),
        },
        Err(e) => (PathBuf::new(), Vec::new(), Some(format!("{e:#}"))),
    };
    let (session, session_warning) = Session::load(&dir);
    if let Some(w) = session_warning {
        eprintln!("aviso: {w}");
    }
    let test = match std::env::var("DVRCTL_GUI_TEST_SOURCE").as_deref() {
        Ok("hd-falla") => TestMode::HdFails,
        Ok("corte") => TestMode::Cut,
        Ok("congela") => TestMode::Freeze,
        Ok(_) => TestMode::Pattern,
        Err(_) => TestMode::Off,
    };

    let grid = gtk::Grid::builder()
        .row_homogeneous(true)
        .column_homogeneous(true)
        .row_spacing(2)
        .column_spacing(2)
        .hexpand(true)
        .vexpand(true)
        .build();
    grid.add_css_class("video-grid");

    let initial_quality = session.quality;
    let state = Rc::new_cyclic(|me| App {
        me: me.clone(),
        dir,
        devices: RefCell::new(devices),
        window: OnceCell::new(),
        tree_slot: gtk::Box::builder().orientation(gtk::Orientation::Vertical).vexpand(true).build(),
        secrets: OnceCell::new(),
        passwords: RefCell::new(HashMap::new()),
        test,
        grid: grid.clone(),
        cells: RefCell::new(Vec::new()),
        layout: Cell::new(Layout::Four),
        selected: Cell::new(0),
        maximized: Cell::new(None),
        session: RefCell::new(session),
        layout_buttons: RefCell::new(Vec::new()),
        routes: RefCell::new(HashMap::new()),
        route_backoff: RefCell::new(HashMap::new()),
        route_attempt: Cell::new(0),
        route_status: Rc::new(RouteStatus::default()),
        audio: RefCell::new(HashMap::new()),
        describing: RefCell::new(std::collections::HashSet::new()),
        save_scheduled: Cell::new(false),
    });

    // ---- sidebar
    let sidebar = gtk::Box::new(gtk::Orientation::Vertical, 0);
    let heading = gtk::Label::builder()
        .label("Dispositivos")
        .xalign(0.0)
        .margin_start(12)
        .margin_top(10)
        .margin_bottom(6)
        .build();
    heading.add_css_class("heading");
    sidebar.append(&heading);
    if let Some(err) = &load_error {
        eprintln!("error: {err}");
        let label = gtk::Label::builder().label(format!("Error leyendo la configuración:\n{err}")).wrap(true).build();
        label.add_css_class("error");
        sidebar.append(&label);
    }
    state.rebuild_tree();
    sidebar.append(&state.tree_slot);
    let buttons = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(6)
        .margin_start(8)
        .margin_end(8)
        .margin_top(8)
        .margin_bottom(8)
        .build();
    let add_button = gtk::Button::builder()
        .label("Añadir dispositivo")
        .action_name("win.add-device")
        .tooltip_text("Equipo local o remoto, por IP o dominio")
        .build();
    add_button.add_css_class("suggested-action");
    buttons.append(&add_button);
    buttons.append(
        &gtk::Button::builder()
            .label("Buscar en la red")
            .action_name("win.search-network")
            .tooltip_text("Escaneo de puertos y ONVIF en tu red local")
            .build(),
    );
    sidebar.append(&buttons);

    // ---- header bar: layouts + global quality
    let header = gtk::HeaderBar::new();
    let layouts = gtk::Box::new(gtk::Orientation::Horizontal, 0);
    layouts.add_css_class("linked");
    let mut group: Option<gtk::ToggleButton> = None;
    for layout in Layout::ALL {
        let button = gtk::ToggleButton::builder()
            .label(layout.label())
            .tooltip_text(match layout {
                Layout::All => "Todos los canales de todos los equipos".to_string(),
                Layout::Three => "1 grande + 2".to_string(),
                l => format!("{} celdas", l.label()),
            })
            .build();
        if let Some(first) = &group {
            button.set_group(Some(first));
        } else {
            group = Some(button.clone());
        }
        let weak = Rc::downgrade(&state);
        button.connect_toggled(move |b| {
            if b.is_active()
                && let Some(app) = weak.upgrade()
                && (app.layout.get() != layout || layout == Layout::All)
            {
                app.set_layout(layout);
            }
        });
        layouts.append(&button);
        state.layout_buttons.borrow_mut().push((layout, button));
    }
    header.pack_start(&layouts);

    let quality = gtk::DropDown::from_strings(&Quality::ALL.map(|q| q.label()));
    quality.set_tooltip_text(Some(
        "Calidad global. Auto: SD en la cuadrícula y HD al maximizar.\nSD/HD: fuerzan esa calidad en todas las celdas.",
    ));
    quality.set_selected(Quality::ALL.iter().position(|q| *q == initial_quality).unwrap_or(0) as u32);
    let weak = Rc::downgrade(&state);
    quality.connect_selected_notify(move |dd| {
        if let (Some(app), Some(q)) = (weak.upgrade(), Quality::ALL.get(dd.selected() as usize)) {
            app.set_global_quality(*q);
        }
    });
    let quality_box = gtk::Box::new(gtk::Orientation::Horizontal, 6);
    quality_box.append(&gtk::Label::new(Some("Calidad")));
    quality_box.append(&quality);
    header.pack_end(&quality_box);

    // ---- window
    let paned = gtk::Paned::builder()
        .orientation(gtk::Orientation::Horizontal)
        .start_child(&sidebar)
        .end_child(&grid)
        .resize_start_child(false)
        .shrink_start_child(false)
        .position(240)
        .build();
    let window = gtk::ApplicationWindow::builder()
        .application(app)
        .title("dvrctl")
        .default_width(1280)
        .default_height(760)
        .child(&paned)
        .build();
    window.set_titlebar(Some(&header));
    state.install_actions(&window);
    let _ = state.window.set(window.clone());

    // Esc restores a maximized cell.
    let keys = gtk::EventControllerKey::new();
    let weak = Rc::downgrade(&state);
    keys.connect_key_pressed(move |_, key, _, _| {
        if key == gtk::gdk::Key::Escape
            && let Some(app) = weak.upgrade()
            && app.maximized.get().is_some()
        {
            app.unmaximize();
            return glib::Propagation::Stop;
        }
        glib::Propagation::Proceed
    });
    window.add_controller(keys);

    // Restore the last session: window size, layout and the channels that were open.
    let (layout, window_state) = {
        let s = state.session.borrow();
        (s.layout, s.window)
    };
    if let Some(w) = window_state {
        window.set_default_size(w.width.max(400), w.height.max(300));
        if w.maximized {
            window.maximize();
        }
    }
    let cell_count = layout.places(state.total_channels()).len();
    let (plan, skipped) = state.session.borrow().restore_plan(&state.devices(), cell_count);
    for note in &skipped {
        eprintln!("aviso: no se restauró {note}");
    }
    state.apply_layout(layout, plan.is_empty());
    for (index, device, channel) in plan {
        state.open_in(index, &device, channel);
    }

    // Closing the main window saves the session, closes the dialogs and stops every stream.
    let keep = state.clone();
    window.connect_close_request(move |main| {
        keep.save_session();
        if let Some(app) = main.application() {
            for w in app.windows() {
                if &w != main.upcast_ref::<gtk::Window>() {
                    w.destroy();
                }
            }
        }
        keep.cells.borrow_mut().clear();
        keep.routes.borrow_mut().clear(); // closes the P2P tunnels
        glib::Propagation::Proceed
    });
    window.present();

    if std::env::var_os("DVRCTL_GUI_STATS").is_some() {
        let weak = Rc::downgrade(&state);
        let mut last: HashMap<usize, (u64, u64)> = HashMap::new();
        glib::timeout_add_seconds_local(10, move || {
            let Some(app) = weak.upgrade() else { return glib::ControlFlow::Break };
            for (i, id, title, frames, decoder) in app.stats() {
                let prev = match last.get(&i) {
                    Some((pid, f)) if *pid == id => *f,
                    _ => 0,
                };
                last.insert(i, (id, frames));
                let fps = frames.saturating_sub(prev) as f64 / 10.0;
                eprintln!(
                    "[stats] celda {i}: {title}: {fps:.1} fps, {frames} frames, decodificador {}",
                    decoder.as_deref().unwrap_or("?")
                );
            }
            glib::ControlFlow::Continue
        });
    }

    if let Ok(text) = std::env::var("DVRCTL_GUI_SCRIPT") {
        match crate::script::parse(&text) {
            Ok(steps) => {
                for (secs, step) in steps {
                    let weak = Rc::downgrade(&state);
                    let window = window.clone();
                    glib::timeout_add_local_once(std::time::Duration::from_secs(secs), move || {
                        eprintln!("[script] t={secs}s {step:?}");
                        if let Some(app) = weak.upgrade() {
                            app.run_step(step, &window);
                        }
                    });
                }
            }
            Err(e) => eprintln!("aviso: DVRCTL_GUI_SCRIPT inválido: {e}"),
        }
    }

    // DVRCTL_GUI_OPEN=dvr-108:1[,dvr-109:2...] opens channels on start.
    if let Ok(list) = std::env::var("DVRCTL_GUI_OPEN") {
        for spec in list.split(',') {
            if let Some((name, ch)) = spec.trim().rsplit_once(':')
                && let Ok(ch) = ch.parse()
            {
                state.open_from_tree(name, ch);
            }
        }
    }
}

/// Renders `widget` (as it is on screen, without compositor effects) into a PNG file.
fn capture(widget: &gtk::Widget, path: &str) -> Result<(), String> {
    let (w, h) = (widget.width(), widget.height());
    let snapshot = gtk::Snapshot::new();
    gtk::WidgetPaintable::new(Some(widget)).snapshot(&snapshot, f64::from(w), f64::from(h));
    let node = snapshot.to_node().ok_or("la ventana no tiene nada que dibujar")?;
    let renderer = widget.native().and_then(|n| n.renderer()).ok_or("la ventana no tiene renderer")?;
    let bounds = gtk::graphene::Rect::new(0.0, 0.0, w as f32, h as f32);
    renderer.render_texture(&node, Some(&bounds)).save_to_png(path).map_err(|e| e.to_string())
}
