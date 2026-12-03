//! Left panel: devices and their channels (GTK4 ListView + TreeListModel).
//!
//! Rows are plain `StringObject`s with an encoded `TreeItem`, which avoids writing GObject
//! subclasses for the items.

use std::cell::RefCell;
use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use dvrctl_core::config::Device;
use gtk::prelude::*;
use gtk::{gio, glib};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TreeItem {
    Device(String),
    Channel(String, u32),
}

impl TreeItem {
    pub fn encode(&self) -> String {
        match self {
            TreeItem::Device(name) => format!("dev:{name}"),
            TreeItem::Channel(name, ch) => format!("ch:{name}:{ch}"),
        }
    }

    pub fn decode(s: &str) -> Option<Self> {
        if let Some(name) = s.strip_prefix("dev:") {
            return Some(TreeItem::Device(name.to_string()));
        }
        // rsplit: device names may contain ':'.
        let (name, ch) = s.strip_prefix("ch:")?.rsplit_once(':')?;
        Some(TreeItem::Channel(name.to_string(), ch.parse().ok()?))
    }
}

/// How each device is being reached ("Local · SN verificado", "P2P relay · IP no responde"),
/// shown next to its name in the tree. Survives tree rebuilds; rows pick it up when bound.
#[derive(Default)]
pub struct RouteStatus {
    /// device → (short text, tooltip)
    texts: RefCell<HashMap<String, (String, String)>>,
    /// device → status label of its row, while bound (rows are recycled).
    labels: RefCell<HashMap<String, glib::WeakRef<gtk::Label>>>,
}

impl RouteStatus {
    pub fn set(&self, device: &str, short: &str, tooltip: &str) {
        self.texts.borrow_mut().insert(device.to_string(), (short.to_string(), tooltip.to_string()));
        let label = self.labels.borrow().get(device).and_then(|w| w.upgrade());
        if let Some(label) = label
            && label.widget_name() == device
        {
            show_status(&label, short, tooltip);
        }
    }

    pub fn clear(&self, device: &str) {
        self.texts.borrow_mut().remove(device);
        self.set_label_empty(device);
    }

    pub fn get(&self, device: &str) -> Option<(String, String)> {
        self.texts.borrow().get(device).cloned()
    }

    fn set_label_empty(&self, device: &str) {
        let label = self.labels.borrow().get(device).and_then(|w| w.upgrade());
        if let Some(label) = label
            && label.widget_name() == device
        {
            show_status(&label, "", "");
        }
    }

    fn bind(&self, device: Option<&str>, label: &gtk::Label) {
        match device {
            Some(name) => {
                label.set_widget_name(name);
                self.labels.borrow_mut().insert(name.to_string(), label.downgrade());
                let (short, tip) = self.get(name).unwrap_or_default();
                show_status(label, &short, &tip);
            }
            None => {
                label.set_widget_name("");
                show_status(label, "", "");
            }
        }
    }
}

fn show_status(label: &gtk::Label, short: &str, tooltip: &str) {
    label.set_text(short);
    label.set_visible(!short.is_empty());
    label.set_tooltip_text((!tooltip.is_empty()).then_some(tooltip));
}

/// Root rows (one per device).
pub fn root_items(devices: &[Device]) -> Vec<String> {
    devices.iter().map(|d| TreeItem::Device(d.name.clone()).encode()).collect()
}

/// Child rows of a device.
pub fn channel_items(device: &Device) -> Vec<String> {
    (1..=device.channels)
        .map(|ch| TreeItem::Channel(device.name.clone(), ch).encode())
        .collect()
}

/// Text shown for a row.
pub fn label(item: &TreeItem, devices: &BTreeMap<String, Device>) -> String {
    match item {
        TreeItem::Device(name) => match devices.get(name) {
            Some(d) if d.host.is_empty() => format!("{} (P2P)", d.name),
            Some(d) => format!("{} ({})", d.name, d.host),
            None => name.clone(),
        },
        TreeItem::Channel(_, ch) => format!("Canal {ch}"),
    }
}

/// Builds the tree widget. `on_open(device, channel)` runs on double click / Enter.
pub fn build(devices: &[Device], status: Rc<RouteStatus>, on_open: impl Fn(&str, u32) + 'static) -> gtk::Widget {
    if devices.is_empty() {
        let label = gtk::Label::new(Some(
            "No hay equipos guardados.\nPulsa «Añadir dispositivo»\no «Buscar en la red».",
        ));
        label.add_css_class("dim-label");
        label.set_justify(gtk::Justification::Center);
        label.set_vexpand(true);
        return label.upcast();
    }

    let by_name: BTreeMap<String, Device> = devices.iter().map(|d| (d.name.clone(), d.clone())).collect();
    let roots: Vec<String> = root_items(devices);
    let root = gtk::StringList::new(&roots.iter().map(String::as_str).collect::<Vec<_>>());

    let children = by_name.clone();
    let model = gtk::TreeListModel::new(root, false, true, move |obj| {
        let s = obj.downcast_ref::<gtk::StringObject>()?.string();
        match TreeItem::decode(&s)? {
            TreeItem::Device(name) => {
                let items = channel_items(children.get(&name)?);
                let list = gtk::StringList::new(&items.iter().map(String::as_str).collect::<Vec<_>>());
                Some(list.upcast::<gio::ListModel>())
            }
            TreeItem::Channel(..) => None,
        }
    });

    let factory = gtk::SignalListItemFactory::new();
    factory.connect_setup(|_, obj| {
        let Some(item) = obj.downcast_ref::<gtk::ListItem>() else { return };
        let row = gtk::Box::new(gtk::Orientation::Horizontal, 6);
        row.append(&gtk::Image::new());
        row.append(&gtk::Label::builder().xalign(0.0).hexpand(true).ellipsize(gtk::pango::EllipsizeMode::End).build());
        let route = gtk::Label::builder().xalign(1.0).visible(false).build();
        route.add_css_class("dim-label");
        route.add_css_class("caption");
        row.append(&route);
        let expander = gtk::TreeExpander::new();
        expander.set_child(Some(&row));

        // Channels can be dragged onto a video cell; the payload is the encoded TreeItem.
        let drag = gtk::DragSource::new();
        drag.set_actions(gtk::gdk::DragAction::COPY);
        let item_weak = item.downgrade();
        drag.connect_prepare(move |_, _, _| {
            let item = item_weak.upgrade()?;
            let row = item.item().and_downcast::<gtk::TreeListRow>()?;
            let text = row.item().and_downcast::<gtk::StringObject>()?.string();
            match TreeItem::decode(&text)? {
                TreeItem::Channel(..) => Some(gtk::gdk::ContentProvider::for_value(&text.to_string().to_value())),
                TreeItem::Device(_) => None,
            }
        });
        expander.add_controller(drag);

        // Right click on a device: Editar… / Quitar (actions live on the window).
        let menu_click = gtk::GestureClick::builder().button(3).build();
        let item_weak = item.downgrade();
        let expander_weak = expander.downgrade();
        menu_click.connect_pressed(move |_, _, x, y| {
            let (Some(item), Some(expander)) = (item_weak.upgrade(), expander_weak.upgrade()) else { return };
            let Some(text) = item
                .item()
                .and_downcast::<gtk::TreeListRow>()
                .and_then(|row| row.item().and_downcast::<gtk::StringObject>())
                .map(|s| s.string())
            else {
                return;
            };
            if let Some(TreeItem::Device(name)) = TreeItem::decode(&text) {
                show_device_menu(&expander, &name, x, y);
            }
        });
        expander.add_controller(menu_click);
        item.set_child(Some(&expander));
    });
    let labels = by_name;
    factory.connect_bind(move |_, obj| {
        let Some(item) = obj.downcast_ref::<gtk::ListItem>() else { return };
        let Some(row) = item.item().and_downcast::<gtk::TreeListRow>() else { return };
        let Some(expander) = item.child().and_downcast::<gtk::TreeExpander>() else { return };
        expander.set_list_row(Some(&row));
        let Some(text) = row.item().and_downcast::<gtk::StringObject>().map(|s| s.string()) else {
            return;
        };
        let Some(tree_item) = TreeItem::decode(&text) else { return };
        let Some(content) = expander.child().and_downcast::<gtk::Box>() else { return };
        if let Some(icon) = content.first_child().and_downcast::<gtk::Image>() {
            icon.set_icon_name(Some(match tree_item {
                TreeItem::Device(_) => "video-display-symbolic",
                TreeItem::Channel(..) => "camera-video-symbolic",
            }));
        }
        if let Some(label) = content.first_child().and_then(|c| c.next_sibling()).and_downcast::<gtk::Label>() {
            label.set_text(&label_text(&tree_item, &labels));
        }
        if let Some(route) = content.last_child().and_downcast::<gtk::Label>() {
            let device = match &tree_item {
                TreeItem::Device(name) => Some(name.as_str()),
                TreeItem::Channel(..) => None,
            };
            status.bind(device, &route);
        }
    });

    let selection = gtk::SingleSelection::new(Some(model));
    let view = gtk::ListView::new(Some(selection.clone()), Some(factory));
    view.add_css_class("navigation-sidebar");
    view.connect_activate(move |_, pos| {
        let Some(row) = selection.item(pos).and_downcast::<gtk::TreeListRow>() else { return };
        let Some(text) = row.item().and_downcast::<gtk::StringObject>().map(|s| s.string()) else {
            return;
        };
        match TreeItem::decode(&text) {
            Some(TreeItem::Channel(name, ch)) => on_open(&name, ch),
            Some(TreeItem::Device(_)) => row.set_expanded(!row.is_expanded()),
            None => {}
        }
    });

    gtk::ScrolledWindow::builder()
        .child(&view)
        .hscrollbar_policy(gtk::PolicyType::Never)
        .vexpand(true)
        .build()
        .upcast()
}

fn show_device_menu(anchor: &gtk::TreeExpander, name: &str, x: f64, y: f64) {
    let menu = gio::Menu::new();
    for (label, action) in [("Editar…", "win.edit-device"), ("Quitar", "win.remove-device")] {
        let item = gio::MenuItem::new(Some(label), None);
        item.set_action_and_target_value(Some(action), Some(&name.to_variant()));
        menu.append_item(&item);
    }
    let popover = gtk::PopoverMenu::from_model(Some(&menu));
    popover.set_parent(anchor);
    popover.set_has_arrow(false);
    popover.set_pointing_to(Some(&gtk::gdk::Rectangle::new(x as i32, y as i32, 1, 1)));
    popover.connect_closed(|p| {
        // Unparent after GTK finishes handling the click that closed it.
        let p = p.clone();
        glib::idle_add_local_once(move || p.unparent());
    });
    popover.popup();
}

fn label_text(item: &TreeItem, devices: &BTreeMap<String, Device>) -> glib::GString {
    label(item, devices).into()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dev(name: &str, channels: u32) -> Device {
        Device {
            name: name.into(),
            host: "192.168.1.108".into(),
            user: "admin".into(),
            channels,
            http_port: 80,
            rtsp_port: 554,
            model: None,
            serial: None,
            connect: None,
        }
    }

    #[test]
    fn encode_decode_roundtrip() {
        for item in [
            TreeItem::Device("dvr-108".into()),
            TreeItem::Channel("dvr-108".into(), 4),
            TreeItem::Channel("raro:nombre".into(), 12),
        ] {
            assert_eq!(TreeItem::decode(&item.encode()), Some(item));
        }
        assert_eq!(TreeItem::decode("ch:x:no"), None);
        assert_eq!(TreeItem::decode("basura"), None);
    }

    #[test]
    fn items_from_config() {
        let devices = vec![dev("dvr-108", 4), dev("dvr-109", 2)];
        assert_eq!(root_items(&devices), vec!["dev:dvr-108", "dev:dvr-109"]);
        assert_eq!(channel_items(&devices[1]), vec!["ch:dvr-109:1", "ch:dvr-109:2"]);
        let map: BTreeMap<_, _> = devices.iter().map(|d| (d.name.clone(), d.clone())).collect();
        assert_eq!(label(&TreeItem::Device("dvr-108".into()), &map), "dvr-108 (192.168.1.108)");
        assert_eq!(label(&TreeItem::Channel("dvr-108".into(), 3), &map), "Canal 3");
        let p2p = Device { host: String::new(), serial: Some("SN1234".into()), ..dev("remoto", 1) };
        let map: BTreeMap<_, _> = [("remoto".to_string(), p2p)].into();
        assert_eq!(label(&TreeItem::Device("remoto".into()), &map), "remoto (P2P)");
    }
}
