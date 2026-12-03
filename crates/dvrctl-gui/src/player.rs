//! One video stream: a GStreamer pipeline rendering into a GTK paintable.
//!
//! `rtspsrc` gets the password through its `user-pw` property, never inside the URL, so it
//! does not show up in GStreamer logs (`GST_DEBUG`) or error messages.
//!
//! Pipeline: rtspsrc (TCP) → decodebin3 (picks VA-API if available) →
//! glsinkbin(gtk4paintablesink) — or videoconvert → gtk4paintablesink without GL.
//! If the stream has audio: rtspsrc audio pad → decodebin3 → audioconvert → audioresample →
//! volume (muted until the user turns it on) → autoaudiosink (PipeWire/Pulse).

use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, anyhow};
use gst::prelude::*;
use gtk::gdk;

const FIRST_FRAME: &str = "dvrctl-first-frame";
const AUDIO_FOUND: &str = "dvrctl-audio-found";

/// Sound of a player: muted or not, and volume (1.0 = 100 %).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Sound {
    pub on: bool,
    pub volume: f64,
}

impl Default for Sound {
    fn default() -> Self {
        Sound { on: false, volume: 1.0 }
    }
}

/// Where an RTSP stream lives. `Debug` hides the password.
#[derive(Clone, PartialEq, Eq)]
pub struct StreamSpec {
    pub host: String,
    pub rtsp_port: u16,
    pub channel: u32,
    pub main: bool,
    pub user: String,
    pub password: String,
}

impl StreamSpec {
    /// RTSP URL without credentials.
    pub fn location(&self) -> String {
        format!(
            "rtsp://{}:{}/cam/realmonitor?channel={}&subtype={}",
            self.host,
            self.rtsp_port,
            self.channel,
            if self.main { 0 } else { 1 }
        )
    }
}

impl fmt::Debug for StreamSpec {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamSpec")
            .field("location", &self.location())
            .field("user", &self.user)
            .field("password", &"<oculta>")
            .finish()
    }
}

#[derive(Debug, Clone)]
pub enum Source {
    Rtsp(StreamSpec),
    /// Local `videotestsrc` (DVRCTL_GUI_TEST_SOURCE): lets the UI be tried without cameras.
    /// HD uses a different pattern and size so the quality switch is visible.
    /// `audio`: also a local tone, to try the speaker button without cameras.
    Test { hd: bool, fault: TestFault, audio: bool },
}

/// Simulated failures of the test source, to exercise reconnection without cameras.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TestFault {
    None,
    /// The stream ends (EOS) after this many frames, like a dropped connection.
    EndAfter(u32),
    /// Frames stop reaching the screen after this many, without any error (frozen stream).
    FreezeAfter(u32),
}

#[derive(Debug, Clone)]
pub enum Event {
    FirstFrame,
    /// The stream carries audio (its branch was set up, muted unless turned on).
    AudioFound,
    /// `auth`: the device rejected the credentials (must not be retried: Dahua locks accounts).
    Error { msg: String, auth: bool },
    Eos,
}

pub struct Player {
    pipeline: gst::Pipeline,
    paintable: gdk::Paintable,
    frames: Arc<AtomicU64>,
    decoder: Arc<Mutex<Option<String>>>,
    /// Wanted sound, and the `volume` element once the audio branch exists.
    sound: Arc<Mutex<(Sound, Option<gst::Element>)>>,
    /// Audio buffers that reached the volume element (DVRCTL_GUI_STATS).
    audio_buffers: Arc<AtomicU64>,
    _bus_watch: gst::bus::BusWatchGuard,
}

/// Which hardware decoder family decodebin3 should prefer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecoderPref {
    /// VA-API (on hybrid laptops it runs on the GPU driving the display: zero-copy to GL).
    Va,
    /// NVIDIA NVDEC (on a hybrid laptop, frames have to be copied to the display GPU).
    Nv,
    /// Software (libav).
    Sw,
}

impl DecoderPref {
    /// From `DVRCTL_GUI_DECODER` (va|nv|sw); VA-API by default.
    pub fn from_env() -> Self {
        match std::env::var("DVRCTL_GUI_DECODER").as_deref() {
            Ok("nv") => DecoderPref::Nv,
            Ok("sw") => DecoderPref::Sw,
            _ => DecoderPref::Va,
        }
    }
}

/// Adjusts plugin ranks so decodebin3 picks the preferred decoders. Call once after gst::init.
/// Returns a human-readable summary.
pub fn prefer_decoders(pref: DecoderPref) -> String {
    let registry = gst::Registry::get();
    let decoders = |plugin: &str| -> Vec<gst::PluginFeature> {
        registry
            .features_by_plugin(plugin)
            .into_iter()
            .filter(|f| {
                f.downcast_ref::<gst::ElementFactory>()
                    .and_then(|ef| ef.metadata("klass"))
                    .is_some_and(|k| k.contains("Decoder") && k.contains("Video"))
            })
            .collect()
    };
    let (va, nv) = (decoders("va"), decoders("nvcodec"));
    let set = |list: &[gst::PluginFeature], rank: gst::Rank| list.iter().for_each(|f| f.set_rank(rank));
    match pref {
        DecoderPref::Va => {
            set(&nv, gst::Rank::NONE);
            set(&va, gst::Rank::PRIMARY + 1);
        }
        DecoderPref::Nv => {
            set(&va, gst::Rank::NONE);
            set(&nv, gst::Rank::PRIMARY + 1);
        }
        DecoderPref::Sw => {
            set(&va, gst::Rank::NONE);
            set(&nv, gst::Rank::NONE);
        }
    }
    let available = if va.is_empty() && pref == DecoderPref::Va {
        " (no hay decodificadores VA-API: instala gst-plugin-va y mesa; se usará otro)"
    } else if nv.is_empty() && pref == DecoderPref::Nv {
        " (no hay decodificadores NVDEC; se usará otro)"
    } else {
        ""
    };
    format!("preferencia de decodificador: {pref:?}{available}")
}

fn make(factory: &str) -> Result<gst::Element> {
    gst::ElementFactory::make(factory).build().with_context(|| {
        format!("falta el elemento GStreamer «{factory}». Instala: sudo pacman -S {}", package_for(factory))
    })
}

fn package_for(factory: &str) -> &'static str {
    match factory {
        "gtk4paintablesink" => "gst-plugin-gtk4",
        "rtspsrc" => "gst-plugins-good",
        "glsinkbin" | "videoconvert" | "videotestsrc" | "decodebin3" | "audioconvert" | "audioresample"
        | "volume" | "audiotestsrc" => "gst-plugins-base",
        "autoaudiosink" => "gst-plugins-good",
        _ => "gst-plugins-base gst-plugins-good gst-plugins-bad gst-libav",
    }
}

/// Builds the sink end and returns (sink element, paintable).
fn make_sink() -> Result<(gst::Element, gdk::Paintable)> {
    let gtksink = make("gtk4paintablesink")?;
    let paintable = gtksink.property::<gdk::Paintable>("paintable");
    let has_gl = paintable.property::<Option<gdk::GLContext>>("gl-context").is_some();
    let sink = if has_gl {
        gst::ElementFactory::make("glsinkbin")
            .property("sink", &gtksink)
            .build()
            .context("falta glsinkbin (gst-plugins-base)")?
    } else {
        let bin = gst::Bin::new();
        let convert = make("videoconvert")?;
        bin.add_many([&convert, &gtksink])?;
        convert.link(&gtksink)?;
        let pad = convert.static_pad("sink").ok_or_else(|| anyhow!("videoconvert sin pad sink"))?;
        bin.add_pad(&gst::GhostPad::with_target(&pad)?)?;
        bin.upcast()
    };
    Ok((sink, paintable))
}

/// Builds the audio branch inside `pipeline` and returns (its sink pad, volume element).
/// Called from GStreamer threads when an audio pad appears.
fn add_audio_branch(pipeline: &gst::Pipeline, decode: bool) -> Result<(gst::Pad, gst::Element)> {
    let convert = make("audioconvert")?;
    let resample = make("audioresample")?;
    let volume = make("volume")?;
    // No audio device: keep the video going.
    let sink = make("autoaudiosink").or_else(|_| make("fakesink"))?;
    let mut chain = vec![convert.clone(), resample, volume.clone(), sink];
    let decoder = if decode { Some(make("decodebin3")?) } else { None };
    pipeline.add_many(&chain)?;
    gst::Element::link_many(&chain)?;
    let entry = match &decoder {
        Some(dec) => {
            pipeline.add(dec)?;
            let conv_sink = convert.static_pad("sink").ok_or_else(|| anyhow!("audioconvert sin pad"))?;
            let weak = conv_sink.downgrade();
            dec.connect_pad_added(move |_, pad| {
                if pad.name().starts_with("audio")
                    && let Some(sink) = weak.upgrade()
                    && !sink.is_linked()
                {
                    let _ = pad.link(&sink);
                }
            });
            chain.insert(0, dec.clone());
            dec.static_pad("sink").ok_or_else(|| anyhow!("decodebin3 sin pad"))?
        }
        None => convert.static_pad("sink").ok_or_else(|| anyhow!("audioconvert sin pad"))?,
    };
    for e in &chain {
        e.sync_state_with_parent()?;
    }
    Ok((entry, volume))
}

/// Counts the audio buffers that reach `volume` (to check the branch really gets sound).
fn count_audio(volume: &gst::Element, counter: &Arc<AtomicU64>) {
    if let Some(pad) = volume.static_pad("sink") {
        let counter = counter.clone();
        pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            counter.fetch_add(1, Ordering::Relaxed);
            gst::PadProbeReturn::Ok
        });
    }
}

fn apply_sound(volume: &gst::Element, sound: Sound) {
    volume.set_property("mute", !sound.on);
    volume.set_property("volume", sound.volume.clamp(0.0, 1.5));
}

impl Player {
    pub fn new(source: &Source, sound: Sound, on_event: impl Fn(Event) + 'static) -> Result<Self> {
        let pipeline = gst::Pipeline::new();
        let sound = Arc::new(Mutex::new((sound, None::<gst::Element>)));
        let audio_buffers = Arc::new(AtomicU64::new(0));
        let (sink, paintable) = make_sink()?;
        pipeline.add(&sink)?;
        let sink_pad = sink.static_pad("sink").ok_or_else(|| anyhow!("el sink no tiene pad"))?;

        match source {
            Source::Test { hd, fault, audio } => {
                let mut builder = gst::ElementFactory::make("videotestsrc")
                    .property("is-live", true)
                    .property_from_str("pattern", if *hd { "smpte" } else { "ball" });
                if let TestFault::EndAfter(n) = fault {
                    builder = builder.property("num-buffers", *n as i32);
                }
                let src = builder.build().context("falta videotestsrc (gst-plugins-base)")?;
                if let (TestFault::FreezeAfter(n), Some(pad)) = (fault, src.static_pad("src")) {
                    let limit = *n as u64;
                    let seen = AtomicU64::new(0);
                    pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
                        if seen.fetch_add(1, Ordering::Relaxed) < limit {
                            gst::PadProbeReturn::Ok
                        } else {
                            gst::PadProbeReturn::Drop
                        }
                    });
                }
                let (w, h) = if *hd { (1920, 1080) } else { (704, 576) };
                let caps = gst::Caps::builder("video/x-raw")
                    .field("width", w)
                    .field("height", h)
                    .field("framerate", gst::Fraction::new(15, 1))
                    .build();
                pipeline.add(&src)?;
                src.link_filtered(&sink, &caps)?;
                if *audio {
                    let tone = gst::ElementFactory::make("audiotestsrc")
                        .property("is-live", true)
                        .property("volume", 0.05f64)
                        .build()
                        .context("falta audiotestsrc (gst-plugins-base)")?;
                    pipeline.add(&tone)?;
                    let (entry, volume) = add_audio_branch(&pipeline, false)?;
                    count_audio(&volume, &audio_buffers);
                    tone.static_pad("src").ok_or_else(|| anyhow!("audiotestsrc sin pad"))?.link(&entry)?;
                    if let Ok(mut s) = sound.lock() {
                        apply_sound(&volume, s.0);
                        s.1 = Some(volume);
                    }
                    let msg = gst::message::Application::new(gst::Structure::new_empty(AUDIO_FOUND));
                    let _ = pipeline.post_message(msg);
                }
            }
            Source::Rtsp(spec) => {
                let src = gst::ElementFactory::make("rtspsrc")
                    .property("location", spec.location())
                    .property("user-id", &spec.user)
                    .property("user-pw", &spec.password)
                    .property("latency", 200u32)
                    .property("drop-on-latency", true)
                    .property_from_str("protocols", "tcp")
                    .build()
                    .context("falta rtspsrc (gst-plugins-good)")?;
                let decode = make("decodebin3")?;
                pipeline.add_many([&src, &decode])?;

                // Video, and audio if the stream has it (G.711 or AAC on Dahua).
                src.connect("select-stream", false, |args| {
                    let wanted = args.get(2).and_then(|v| v.get::<gst::Caps>().ok()).is_some_and(|caps| {
                        caps.structure(0)
                            .and_then(|s| s.get::<&str>("media").ok())
                            .is_some_and(|m| m == "video" || m == "audio")
                    });
                    Some(wanted.to_value())
                });

                let decode_weak = decode.downgrade();
                let pipeline_weak = pipeline.downgrade();
                let sound_for_pad = sound.clone();
                let audio_count = audio_buffers.clone();
                src.connect_pad_added(move |_, pad| {
                    let caps = pad.current_caps().unwrap_or_else(|| pad.query_caps(None));
                    let media = caps.structure(0).and_then(|s| s.get::<String>("media").ok()).unwrap_or_default();
                    if media == "audio" {
                        let Some(pipeline) = pipeline_weak.upgrade() else { return };
                        match add_audio_branch(&pipeline, true) {
                            Ok((entry, volume)) => {
                                count_audio(&volume, &audio_count);
                                if let Ok(mut s) = sound_for_pad.lock() {
                                    apply_sound(&volume, s.0);
                                    s.1 = Some(volume);
                                }
                                let _ = pad.link(&entry);
                                let msg = gst::message::Application::new(gst::Structure::new_empty(AUDIO_FOUND));
                                let _ = pipeline.post_message(msg);
                            }
                            Err(e) => eprintln!("aviso: sin audio en este stream: {e:#}"),
                        }
                        return;
                    }
                    let Some(decode) = decode_weak.upgrade() else { return };
                    if let Some(sink) = decode.static_pad("sink")
                        && !sink.is_linked()
                    {
                        let _ = pad.link(&sink);
                    }
                });

                let sink_weak = sink_pad.downgrade();
                decode.connect_pad_added(move |_, pad| {
                    if !pad.name().starts_with("video") {
                        return;
                    }
                    if let Some(sink) = sink_weak.upgrade()
                        && !sink.is_linked()
                    {
                        let _ = pad.link(&sink);
                    }
                });
            }
        }

        // Remember which decoder decodebin3 picked (to see whether VA-API is used).
        let decoder = Arc::new(Mutex::new(None));
        let dec = decoder.clone();
        pipeline.connect_deep_element_added(move |_, _, element| {
            if let Some(factory) = element.factory()
                && factory.metadata("klass").is_some_and(|k| k.contains("Decoder"))
                && let Ok(mut d) = dec.lock()
            {
                *d = Some(factory.name().to_string());
            }
        });

        // Count frames; announce the first one on the bus (handled on the GTK thread).
        let frames = Arc::new(AtomicU64::new(0));
        let counter = frames.clone();
        let pipeline_weak = pipeline.downgrade();
        sink_pad.add_probe(gst::PadProbeType::BUFFER, move |_, _| {
            if counter.fetch_add(1, Ordering::Relaxed) == 0
                && let Some(p) = pipeline_weak.upgrade()
            {
                let msg = gst::message::Application::new(gst::Structure::new_empty(FIRST_FRAME));
                let _ = p.post_message(msg);
            }
            gst::PadProbeReturn::Ok
        });

        let bus = pipeline.bus().ok_or_else(|| anyhow!("la pipeline no tiene bus"))?;
        let bus_watch = bus
            .add_watch_local(move |_, msg| {
                use gst::MessageView;
                match msg.view() {
                    MessageView::Error(err) => on_event(Event::Error {
                        msg: err.error().to_string(),
                        auth: err.error().matches(gst::ResourceError::NotAuthorized),
                    }),
                    MessageView::Eos(_) => on_event(Event::Eos),
                    MessageView::Application(app)
                        if app.structure().is_some_and(|s| s.name() == FIRST_FRAME) =>
                    {
                        on_event(Event::FirstFrame)
                    }
                    MessageView::Application(app)
                        if app.structure().is_some_and(|s| s.name() == AUDIO_FOUND) =>
                    {
                        on_event(Event::AudioFound)
                    }
                    _ => {}
                }
                gtk::glib::ControlFlow::Continue
            })
            .context("no se pudo vigilar el bus de GStreamer")?;

        Ok(Player { pipeline, paintable, frames, decoder, sound, audio_buffers, _bus_watch: bus_watch })
    }

    pub fn play(&self) -> Result<()> {
        self.pipeline
            .set_state(gst::State::Playing)
            .map(|_| ())
            .map_err(|_| anyhow!("no se pudo arrancar la reproducción"))
    }

    pub fn paintable(&self) -> &gdk::Paintable {
        &self.paintable
    }

    pub fn frames(&self) -> u64 {
        self.frames.load(Ordering::Relaxed)
    }

    /// Turns the sound on/off and sets the volume (applies now or when audio shows up).
    pub fn set_sound(&self, wanted: Sound) {
        if let Ok(mut s) = self.sound.lock() {
            s.0 = wanted;
            if let Some(v) = &s.1 {
                apply_sound(v, wanted);
            }
        }
    }

    /// Audio buffers played so far (`None`: the stream has no audio branch).
    pub fn audio_buffers(&self) -> Option<u64> {
        let has = self.sound.lock().is_ok_and(|s| s.1.is_some());
        has.then(|| self.audio_buffers.load(Ordering::Relaxed))
    }

    pub fn decoder(&self) -> Option<String> {
        self.decoder.lock().ok().and_then(|d| d.clone())
    }
}

impl Drop for Player {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec() -> StreamSpec {
        StreamSpec {
            host: "192.168.1.108".into(),
            rtsp_port: 554,
            channel: 3,
            main: false,
            user: "admin".into(),
            password: "SECRETO".into(),
        }
    }

    #[test]
    fn location_has_no_credentials() {
        let s = spec();
        assert_eq!(s.location(), "rtsp://192.168.1.108:554/cam/realmonitor?channel=3&subtype=1");
        assert!(!s.location().contains("SECRETO"));
        assert!(!s.location().contains("admin"));
        assert!(StreamSpec { main: true, ..s }.location().ends_with("subtype=0"));
    }

    #[test]
    fn debug_hides_password() {
        let dbg = format!("{:?}", Source::Rtsp(spec()));
        assert!(!dbg.contains("SECRETO"), "{dbg}");
        assert!(dbg.contains("<oculta>"));
    }
}
