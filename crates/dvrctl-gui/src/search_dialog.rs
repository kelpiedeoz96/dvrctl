//! "Buscar en la red": port scan + ONVIF on the local network, with "Añadir…" per result.

use std::cell::RefCell;
use std::rc::{Rc, Weak};
use std::time::Instant;

use dvrctl_core::config::default_name;
use dvrctl_core::discover::{self, OnvifOutcome, ScanOptions, ScanReport};
use dvrctl_core::net::{self, Cidr};
use gtk::prelude::*;

use crate::app::App;
use crate::forms::DeviceForm;
use crate::runtime;

struct Search {
    me: Weak<Search>,
    app: Rc<App>,
    cidr: gtk::Entry,
    button: gtk::Button,
    spinner: gtk::Spinner,
    status: gtk::Label,
    hint: gtk::Label,
    list: gtk::ListBox,
    report: RefCell<Option<ScanReport>>,
}

pub fn open(app: &Rc<App>) {
    let window = gtk::Window::builder()
        .title("Buscar en la red")
        .modal(true)
        .destroy_with_parent(true)
        .default_width(900)
        .default_height(440)
        .build();
    if let Some(parent) = app.window() {
        window.set_transient_for(Some(parent));
        window.set_application(parent.application().as_ref());
    }

    let cidr = gtk::Entry::builder()
        .placeholder_text("192.168.1.0/24")
        .width_chars(20)
        .tooltip_text("Red a escanear (por defecto, la tuya)")
        .build();
    if let Ok((detected, _)) = net::detect_local_subnet() {
        cidr.set_text(&detected.to_string());
    }
    let button = gtk::Button::with_label("Buscar");
    button.add_css_class("suggested-action");
    let spinner = gtk::Spinner::new();
    let status = gtk::Label::builder().xalign(0.0).hexpand(true).build();
    let top = gtk::Box::new(gtk::Orientation::Horizontal, 8);
    top.append(&gtk::Label::new(Some("Red")));
    top.append(&cidr);
    top.append(&button);
    top.append(&spinner);
    top.append(&status);

    let hint = gtk::Label::builder().wrap(true).xalign(0.0).selectable(true).visible(false).build();
    hint.add_css_class("warning");

    let list = gtk::ListBox::builder().selection_mode(gtk::SelectionMode::None).build();
    list.set_placeholder(Some(&gtk::Label::new(Some("Sin resultados todavía"))));
    let scrolled = gtk::ScrolledWindow::builder().child(&list).vexpand(true).build();

    let note = gtk::Label::builder()
        .label("Para equipos en otra red (por IP pública o dominio) usa «Añadir dispositivo».")
        .xalign(0.0)
        .build();
    note.add_css_class("dim-label");

    let content = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(10)
        .margin_start(14)
        .margin_end(14)
        .margin_top(14)
        .margin_bottom(14)
        .build();
    content.append(&top);
    content.append(&hint);
    content.append(&scrolled);
    content.append(&note);
    window.set_child(Some(&content));
    window.set_default_widget(Some(&button));

    let search = Rc::new_cyclic(|me| Search {
        me: me.clone(),
        app: app.clone(),
        cidr,
        button,
        spinner,
        status,
        hint,
        list,
        report: RefCell::new(None),
    });
    let s = search.clone();
    search.button.connect_clicked(move |_| s.run());
    let s = search.clone();
    search.cidr.connect_activate(move |_| s.run());

    window.present();
    search.run();
}

impl Search {
    fn run(&self) {
        let text = self.cidr.text();
        let cidr: Cidr = match text.trim().parse() {
            Ok(c) => c,
            Err(e) => return self.status.set_text(&format!("{e:#}")),
        };
        self.button.set_sensitive(false);
        self.spinner.set_spinning(true);
        self.hint.set_visible(false);
        self.status.set_text(&format!("Buscando en {cidr} (puertos 554/37777 + ONVIF)…"));
        let started = Instant::now();
        let me = self.me.clone();
        runtime::run(
            async move { discover::scan(cidr, &ScanOptions::default()).await.map_err(|e| format!("{e:#}")) },
            move |res| {
                let Some(s) = me.upgrade() else { return };
                s.button.set_sensitive(true);
                s.spinner.set_spinning(false);
                match res.and_then(|r| r) {
                    Ok(report) => {
                        s.status.set_text(&format!(
                            "{} equipo(s) en {:.1} s",
                            report.hosts.len(),
                            started.elapsed().as_secs_f64()
                        ));
                        let mut hints = Vec::new();
                        if let OnvifOutcome::Failed(e) = &report.onvif {
                            hints.push(format!("El descubrimiento ONVIF no funcionó ({e}); solo se escanearon puertos."));
                        }
                        if let Some(h) = report.onvif_hint(net::ufw_enabled()) {
                            hints.push(format!("Nota: {h}"));
                        }
                        s.hint.set_text(&hints.join("\n"));
                        s.hint.set_visible(!hints.is_empty());
                        *s.report.borrow_mut() = Some(report);
                        s.render();
                    }
                    Err(e) => s.status.set_text(&e),
                }
            },
        );
    }

    /// (Re)draws the result rows; also called after a device is added from here.
    fn render(&self) {
        while let Some(row) = self.list.first_child() {
            self.list.remove(&row);
        }
        let report = self.report.borrow();
        let Some(report) = report.as_ref() else { return };
        let devices = self.app.devices();
        for h in &report.hosts {
            let row = gtk::Box::builder()
                .spacing(12)
                .margin_start(6)
                .margin_end(6)
                .margin_top(4)
                .margin_bottom(4)
                .build();
            let mut via = Vec::new();
            for p in &h.open_ports {
                via.push(p.to_string());
            }
            if h.onvif.is_some() {
                via.push("ONVIF".into());
            }
            // Line 1: IP and model. Line 2: MAC, what answered, Dahua verdict.
            let line1 = gtk::Label::builder()
                .label(format!("{}   {}", h.ip, h.model().unwrap_or("")))
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .build();
            line1.add_css_class("heading");
            let line2 = gtk::Label::builder()
                .label(format!(
                    "{} · {} · Dahua: {}",
                    h.mac.as_deref().unwrap_or("MAC ?"),
                    via.join(", "),
                    h.verdict().label()
                ))
                .xalign(0.0)
                .ellipsize(gtk::pango::EllipsizeMode::End)
                .build();
            line2.add_css_class("dim-label");
            let text = gtk::Box::builder().orientation(gtk::Orientation::Vertical).spacing(2).hexpand(true).build();
            text.append(&line1);
            text.append(&line2);
            row.append(&text);

            let ip_text = h.ip.to_string();
            let saved = devices.iter().find(|d| d.host == ip_text);
            match saved {
                Some(d) => {
                    let saved = gtk::Label::new(Some(&format!("Guardado: {}", d.name)));
                    saved.add_css_class("success");
                    row.append(&saved);
                }
                None => {
                    let add = gtk::Button::with_label("Añadir…");
                    let me = self.me.clone();
                    add.connect_clicked(move |_| {
                        let Some(s) = me.upgrade() else { return };
                        let form = DeviceForm { name: default_name(&ip_text), host: ip_text.clone(), ..Default::default() };
                        let me = s.me.clone();
                        let on_saved: Rc<dyn Fn()> = Rc::new(move || {
                            if let Some(s) = me.upgrade() {
                                s.render();
                            }
                        });
                        crate::add_dialog::open(&s.app, form, None, Some(on_saved));
                    });
                    row.append(&add);
                }
            }
            self.list.append(&row);
        }
    }
}
