//! dvrctl-gui: SmartPSS-style viewer for Dahua devices (GTK4 + GStreamer).
//!
//! Debug environment variables (not secret, never print passwords):
//! - `DVRCTL_GUI_OPEN=dvr-108:1,dvr-109:2`  opens those channels on start.
//! - `DVRCTL_GUI_TEST_SOURCE=1`   local test pattern instead of the cameras
//!   (`=hd-falla`: HD fails on purpose, to try the fallback to SD; `=corte`: streams end
//!   every ~8 s; `=congela`: streams freeze every ~8 s; both to try reconnection).
//! - `DVRCTL_GUI_STATS=1`         prints fps and decoder of every cell every 10 s.
//! - `DVRCTL_GUI_DECODER=va|nv|sw` decoder preference (VA-API by default).
//! - `DVRCTL_GUI_SCRIPT="5:max 0; 15:restaurar"` timed actions (see script.rs).

mod add_dialog;
mod app;
mod cell;
mod forms;
mod layout;
mod player;
mod reconnect;
mod runtime;
mod script;
mod search_dialog;
mod session;
mod tree;

use gtk::prelude::*;
use gtk::{gdk, glib};

const APP_ID: &str = "io.github.dvrctl.Gui";

const CSS: &str = "
.video-grid { background-color: #111; }
.video-cell { background-color: black; border: 2px solid transparent; }
.video-cell.selected { border-color: #3584e4; }
.cell-title { color: white; background-color: rgba(0,0,0,0.6); padding: 2px 8px; border-radius: 4px; font-weight: bold; }
.cell-status { color: white; padding: 2px 8px; border-radius: 4px; font-size: smaller; }
.status-connecting { background-color: rgba(190,130,0,0.85); }
.status-live { background-color: rgba(30,140,60,0.85); }
.status-warning { background-color: rgba(200,110,0,0.9); }
.status-error { background-color: rgba(180,30,30,0.9); }
.quality-badge > button { min-height: 0; min-width: 0; padding: 1px 8px; font-size: smaller; font-weight: bold;
  color: white; background-color: rgba(0,0,0,0.6); }
.placeholder { color: #8a8a8a; }
";

fn main() -> glib::ExitCode {
    if let Err(e) = gst::init() {
        eprintln!("error: no se pudo iniciar GStreamer: {e}");
        return glib::ExitCode::FAILURE;
    }
    eprintln!("{}", player::prefer_decoders(player::DecoderPref::from_env()));
    // NON_UNIQUE: each launch is independent (no hand-off to an already running instance).
    let app = gtk::Application::builder()
        .application_id(APP_ID)
        .flags(gtk::gio::ApplicationFlags::NON_UNIQUE)
        .build();
    app.connect_activate(|app| {
        if let Some(settings) = gtk::Settings::default() {
            settings.set_gtk_interface_color_scheme(gtk::InterfaceColorScheme::Dark);
        }
        let css = gtk::CssProvider::new();
        css.load_from_string(CSS);
        if let Some(display) = gdk::Display::default() {
            gtk::style_context_add_provider_for_display(&display, &css, gtk::STYLE_PROVIDER_PRIORITY_APPLICATION);
        }
        app::build(app);
    });
    app.run()
}
