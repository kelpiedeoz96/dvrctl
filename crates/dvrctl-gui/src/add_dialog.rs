//! "Añadir dispositivo" / "Editar dispositivo" dialog.
//!
//! "Probar conexión" makes one digest-authenticated attempt (Dahua locks accounts after
//! several failures) and shows model and channels. Works for local and remote devices (IP or
//! domain) and through P2P by serial number: it goes the same way the video will (see
//! `endpoint::resolve`, which in `auto` checks the serial before sending the password).
//! The password goes to the keyring (or the 600 fallback file, with a warning).

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use dvrctl_core::config::{Connect, default_name};
use dvrctl_core::endpoint;
use dvrctl_core::p2p::TunnelOpts;
use dvrctl_core::probe::{self, DeviceInfo};
use dvrctl_core::secrets::{Location, Secrets};
use gtk::prelude::*;

use crate::app::App;
use crate::forms::{self, DeviceForm};
use crate::runtime;

/// Fields that determine whether a previous probe is still valid.
type ProbeKey = (String, u16, String, String, String, Connect);

fn key(f: &DeviceForm) -> ProbeKey {
    let f = f.normalized();
    (f.host, f.http_port, f.user, f.password, f.serial, f.connect)
}

/// Choices of the "Conexión" selector, in order.
const CONNECT_CHOICES: [(Connect, &str); 3] = [
    (Connect::Auto, "Auto: local si está en esta red, si no P2P"),
    (Connect::Local, "Local: solo por IP o dominio"),
    (Connect::P2p, "P2P: siempre por número de serie"),
];

struct Dialog {
    app: Rc<App>,
    window: gtk::Window,
    name: gtk::Entry,
    host: gtk::Entry,
    serial: gtk::Entry,
    connect: gtk::DropDown,
    http_port: gtk::SpinButton,
    rtsp_port: gtk::SpinButton,
    user: gtk::Entry,
    password: gtk::PasswordEntry,
    channels: gtk::SpinButton,
    remote_note: gtk::Label,
    result: gtk::Label,
    spinner: gtk::Spinner,
    test_button: gtk::Button,
    save_button: gtk::Button,
    editing: Option<String>,
    tested: RefCell<Option<(ProbeKey, DeviceInfo)>>,
    name_touched: Cell<bool>,
    setting_name: Cell<bool>,
    on_saved: Option<Rc<dyn Fn()>>,
}

pub fn open(app: &Rc<App>, form: DeviceForm, editing: Option<String>, on_saved: Option<Rc<dyn Fn()>>) {
    let window = gtk::Window::builder()
        .title(if editing.is_some() { "Editar dispositivo" } else { "Añadir dispositivo" })
        .modal(true)
        .destroy_with_parent(true)
        .resizable(false)
        .default_width(480)
        .build();
    if let Some(parent) = app.window() {
        window.set_transient_for(Some(parent));
        window.set_application(parent.application().as_ref());
    }

    let entry = |text: &str, placeholder: &str| {
        gtk::Entry::builder().text(text).placeholder_text(placeholder).hexpand(true).build()
    };
    let port = |value: u16| {
        let s = gtk::SpinButton::with_range(1.0, 65535.0, 1.0);
        s.set_value(value as f64);
        s
    };
    let name = entry(&form.name, "p. ej. dvr-108 o casa");
    let host = entry(&form.host, "192.168.1.108 o midvr.ejemplo.com (vacío: solo P2P)");
    let serial = entry(&form.serial, "en la etiqueta del equipo; se lee solo al probar");
    serial.set_tooltip_text(Some(
        "Número de serie para conectar por P2P (nube de Dahua) cuando no estás en la misma red.\n\
         Si lo dejas vacío y el equipo está en tu red, «Probar conexión» lo lee solo.",
    ));
    let connect = gtk::DropDown::from_strings(&CONNECT_CHOICES.map(|(_, l)| l));
    connect.set_selected(CONNECT_CHOICES.iter().position(|(c, _)| *c == form.connect).unwrap_or(0) as u32);
    connect.set_tooltip_text(Some(
        "Auto: si la IP responde y su número de serie coincide, local; si no, P2P.\n\
         Si en la IP hay otro equipo (otra red), no se le envía la clave.",
    ));
    let http_port = port(form.http_port);
    let rtsp_port = port(form.rtsp_port);
    let user = entry(&form.user, "admin");
    let password = gtk::PasswordEntry::builder()
        .show_peek_icon(true)
        .placeholder_text(if editing.is_some() { "(sin cambios)" } else { "" })
        .hexpand(true)
        .build();
    let channels = gtk::SpinButton::with_range(0.0, 256.0, 1.0);
    channels.set_value(form.channels as f64);
    channels.set_tooltip_text(Some("0 = detectar al probar la conexión"));

    let grid = gtk::Grid::builder().row_spacing(8).column_spacing(12).build();
    let rows: [(&str, &gtk::Widget); 9] = [
        ("Nombre", name.upcast_ref()),
        ("Host (IP o dominio)", host.upcast_ref()),
        ("Número de serie (P2P)", serial.upcast_ref()),
        ("Conexión", connect.upcast_ref()),
        ("Puerto HTTP", http_port.upcast_ref()),
        ("Puerto RTSP", rtsp_port.upcast_ref()),
        ("Usuario", user.upcast_ref()),
        ("Clave", password.upcast_ref()),
        ("Canales (0 = detectar)", channels.upcast_ref()),
    ];
    for (i, (label, widget)) in rows.iter().enumerate() {
        grid.attach(&gtk::Label::builder().label(*label).xalign(1.0).build(), 0, i as i32, 1, 1);
        grid.attach(*widget, 1, i as i32, 1, 1);
    }

    let remote_note = gtk::Label::builder()
        .label(
            "Equipo remoto: la clave viaja protegida (digest), pero el video RTSP va sin cifrar \
             por internet. Mejor a través de una VPN (WireGuard, Tailscale).",
        )
        .wrap(true)
        .xalign(0.0)
        .visible(false)
        .build();
    remote_note.add_css_class("warning");

    let spinner = gtk::Spinner::new();
    let result = gtk::Label::builder().wrap(true).xalign(0.0).hexpand(true).selectable(true).build();
    let result_row = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    result_row.append(&spinner);
    result_row.append(&result);

    let test_button = gtk::Button::with_label("Probar conexión");
    let cancel_button = gtk::Button::with_label("Cancelar");
    let save_button = gtk::Button::with_label("Guardar");
    save_button.add_css_class("suggested-action");
    let actions = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    actions.append(&test_button);
    actions.append(&gtk::Box::builder().hexpand(true).build());
    actions.append(&cancel_button);
    actions.append(&save_button);

    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .margin_start(16)
        .margin_end(16)
        .margin_top(16)
        .margin_bottom(16)
        .build();
    content.append(&grid);
    content.append(&remote_note);
    content.append(&result_row);
    content.append(&actions);
    window.set_child(Some(&content));
    window.set_default_widget(Some(&save_button));

    let dlg = Rc::new(Dialog {
        app: app.clone(),
        window: window.clone(),
        name,
        host,
        serial,
        connect,
        http_port,
        rtsp_port,
        user,
        password,
        channels,
        remote_note,
        result,
        spinner,
        test_button,
        save_button,
        name_touched: Cell::new(editing.is_some() || !form.name.is_empty()),
        editing,
        tested: RefCell::new(None),
        setting_name: Cell::new(false),
        on_saved,
    });

    // Suggest a name from the host until the user types one.
    let d = dlg.clone();
    dlg.name.connect_changed(move |_| {
        if !d.setting_name.get() {
            d.name_touched.set(true);
        }
    });
    let d = dlg.clone();
    dlg.host.connect_changed(move |e| {
        let host = e.text();
        d.remote_note.set_visible(!host.trim().is_empty() && !probe::is_local_host(&host));
        if !d.name_touched.get() {
            d.setting_name.set(true);
            d.name.set_text(&default_name(host.trim()));
            d.setting_name.set(false);
        }
    });
    let host_now = dlg.host.text();
    dlg.remote_note.set_visible(!host_now.trim().is_empty() && !probe::is_local_host(&host_now));

    let d = dlg.clone();
    dlg.test_button.connect_clicked(move |_| d.test(false));
    let d = dlg.clone();
    dlg.save_button.connect_clicked(move |_| d.save());
    let w = window.clone();
    cancel_button.connect_clicked(move |_| w.close());

    window.present();
}

impl Dialog {
    fn read(&self) -> DeviceForm {
        DeviceForm {
            name: self.name.text().to_string(),
            host: self.host.text().to_string(),
            http_port: self.http_port.value() as u16,
            rtsp_port: self.rtsp_port.value() as u16,
            user: self.user.text().to_string(),
            password: self.password.text().to_string(),
            channels: self.channels.value() as u32,
            serial: self.serial.text().to_string(),
            connect: CONNECT_CHOICES.get(self.connect.selected() as usize).map_or(Connect::Auto, |(c, _)| *c),
        }
        .normalized()
    }

    fn set_busy(&self, busy: bool, text: &str) {
        self.spinner.set_spinning(busy);
        self.test_button.set_sensitive(!busy);
        self.save_button.set_sensitive(!busy);
        self.result.remove_css_class("error");
        self.result.remove_css_class("success");
        self.result.set_text(text);
    }

    fn show_error(&self, msg: &str) {
        self.set_busy(false, msg);
        self.result.add_css_class("error");
    }

    /// Runs "Probar conexión". With `then_save`, saves right after a successful probe.
    fn test(self: &Rc<Self>, then_save: bool) {
        let form = self.read();
        if form.user.is_empty() {
            return self.show_error("Falta el usuario");
        }
        if let Err(e) = forms::validate(
            &DeviceForm { name: "x".into(), password: "x".into(), ..form.clone() },
            &[],
            None,
        ) {
            return self.show_error(&e);
        }
        if form.password.is_empty() && self.editing.is_none() {
            return self.show_error("Falta la clave");
        }
        let device = form.device(1);
        let busy = match device.connect_mode() {
            Connect::Local => format!("Conectando con {}:{}…", form.host, form.http_port),
            Connect::P2p => format!("Abriendo el túnel P2P con {} (puede tardar unos segundos)…", form.serial),
            Connect::Auto => format!("Buscando {} (local o P2P)…", form.host),
        };
        self.set_busy(true, &busy);

        let dir = self.app.dir().to_path_buf();
        let stored = self.editing.clone();
        let f = form.clone();
        let task = async move {
            // Editing with an empty password field: use the stored one.
            let password = if f.password.is_empty() {
                let name = stored.ok_or("Falta la clave")?;
                tokio::task::spawn_blocking(move || Secrets::open(&dir).get(&name).map(|(pw, _)| pw))
                    .await
                    .map_err(|e| e.to_string())?
                    .map_err(|e| format!("{e:#}"))?
            } else {
                f.password.clone()
            };
            // Same way the video goes; the tunnel (if any) closes when `ep` is dropped.
            let ep = endpoint::resolve(&device, &TunnelOpts::default()).await.map_err(|e| format!("{e:#}"))?;
            let info = probe::probe(&ep.host, ep.http_port, &f.user, &password, None)
                .await
                .map_err(|e| e.to_string())?;
            Ok::<_, String>((info, ep.summary(&device)))
        };
        let d = self.clone();
        runtime::run(task, move |res| match res.and_then(|r| r) {
            Ok((info, route)) => {
                if let Some(found) = &info.serial {
                    let typed = d.read().serial;
                    if typed.is_empty() {
                        d.serial.set_text(found);
                    } else if !typed.eq_ignore_ascii_case(found) {
                        return d.show_error(&format!(
                            "El equipo que respondió tiene el número de serie {found}, no {typed}. \
                             Revisa el número de serie o el host."
                        ));
                    }
                }
                d.set_busy(false, &format!("✓ {} · {} canales\nVía {route}", info.model, info.channels));
                d.result.add_css_class("success");
                if d.channels.value() as u32 == 0 {
                    d.channels.set_value(info.channels as f64);
                }
                *d.tested.borrow_mut() = Some((key(&d.read()), info));
                if then_save {
                    d.save();
                }
            }
            Err(e) => {
                let hint = if then_save { "\nO pon los canales a mano para guardarlo sin probar." } else { "" };
                d.show_error(&format!("{e}{hint}"));
            }
        });
    }

    fn save(self: &Rc<Self>) {
        let form = self.read();
        if let Err(e) = forms::validate(&form, &self.app.devices(), self.editing.as_deref()) {
            return self.show_error(&e);
        }
        let tested = self.tested.borrow().clone().filter(|(k, _)| *k == key(&form)).map(|(_, info)| info);
        let serial_found = tested.as_ref().and_then(|i| i.serial.clone());
        let (channels, model) = match (form.channels, tested) {
            (0, Some(info)) => (info.channels, Some(info.model)),
            // Channels unknown and not probed with these values: probe first.
            (0, None) => return self.test(true),
            (n, info) => (n, info.map(|i| i.model)),
        };

        self.set_busy(true, "Guardando…");
        let dir = self.app.dir().to_path_buf();
        let editing = self.editing.clone();
        let d = self.clone();
        runtime::run_blocking(
            move || {
                let secrets = Secrets::open(&dir);
                forms::save(&dir, &secrets, &form, channels, model, serial_found, editing.as_deref()).map_err(|e| format!("{e:#}"))
            },
            move |res| match res.and_then(|r| r) {
                Ok(location) => {
                    d.window.close();
                    d.app.reload_devices();
                    if let Some(cb) = &d.on_saved {
                        cb();
                    }
                    if let Location::File { path, reason } = location {
                        d.app.alert(
                            "La clave se guardó en un archivo, no en el keyring",
                            &format!(
                                "No se pudo usar el keyring del sistema ({reason}).\n\
                                 La clave está en {} con permisos 600.\n\
                                 Arranca un Secret Service (gnome-keyring o KWallet) y vuelve a guardar \
                                 el equipo para moverla al keyring.",
                                path.display()
                            ),
                        );
                    }
                }
                Err(e) => d.show_error(&e),
            },
        );
    }
}
