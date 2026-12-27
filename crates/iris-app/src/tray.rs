//! The icon in the Windows system tray or the macOS menu bar, and its menu.

use std::sync::Arc;

use tokio::sync::mpsc::UnboundedSender;
use tray_icon::menu::{
    Icon as MenuIcon, IconMenuItem, Menu, MenuEvent, MenuItem, PredefinedMenuItem,
};
use tray_icon::{Icon, MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};

use crate::state::{HostPanelState, HostStatus, SavedDevice};
use crate::ui::theme;

#[cfg(not(target_os = "macos"))]
const ICON: &[u8] = include_bytes!("../assets/tray.png");
/// Black on transparent: macOS picks the color that shows on the menu bar.
#[cfg(target_os = "macos")]
const ICON: &[u8] = include_bytes!("../assets/tray-macos.png");

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    Open,
    /// To the saved device with this address.
    Connect(String),
    Quit,
}

impl Command {
    /// Addresses have a colon, so they are never one of the other names.
    fn id(&self) -> &str {
        match self {
            Self::Open => "open",
            Self::Connect(address) => address,
            Self::Quit => "quit",
        }
    }

    fn from_id(id: &str) -> Self {
        match id {
            "open" => Self::Open,
            "quit" => Self::Quit,
            address => Self::Connect(address.into()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    Separator,
    /// Text that cannot be clicked.
    Label(String),
    /// A label with a green dot.
    Online(String),
    Item(String, Command),
}

pub fn menu(host: &HostPanelState, devices: &[SavedDevice]) -> Vec<Entry> {
    let sharing = match host.status {
        _ if host.shared_by_service() => Entry::Online("Sharing (Service)".into()),
        HostStatus::Stopped => Entry::Label("Sharing: Off".into()),
        HostStatus::Starting => Entry::Label("Sharing: Starting…".into()),
        HostStatus::Listening { port } => Entry::Label(format!("Sharing: Active (:{port})")),
    };
    let mut entries = vec![
        Entry::Item("Open Iris".into(), Command::Open),
        sharing,
        Entry::Separator,
    ];
    if !devices.is_empty() {
        entries.push(Entry::Label("Saved Devices".into()));
        entries.extend(devices.iter().map(|device| {
            let connect = Command::Connect(device.address.clone());
            Entry::Item(device.name.clone(), connect)
        }));
        entries.push(Entry::Separator);
    }
    entries.push(Entry::Item("Quit Iris".into(), Command::Quit));
    entries
}

/// Replaces the menu. Dropping it removes the icon.
pub type Tray = Box<dyn Fn(&[Entry])>;

/// Must run on the main thread, once the app runs. `None` when the OS has no place for the icon.
pub fn create(commands: UnboundedSender<Command>) -> Option<Tray> {
    let image = image::load_from_memory(ICON).ok()?;
    let image = image.into_rgba8();
    let (width, height) = image.dimensions();
    let icon = Icon::from_rgba(image.into_raw(), width, height).ok()?;
    let builder = TrayIconBuilder::new();
    #[cfg(target_os = "macos")]
    let builder = builder.with_icon_templated(icon);
    #[cfg(not(target_os = "macos"))]
    let builder = builder.with_icon(icon);
    let icon = builder
        .with_tooltip("Iris")
        // On Windows a left click opens the window instead.
        .with_menu_on_left_click(cfg!(target_os = "macos"))
        .build()
        .ok()?;

    let clicks = commands.clone();
    TrayIconEvent::set_event_handler(Some(move |event| {
        let left_click = matches!(
            event,
            TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            }
        );
        if left_click && cfg!(windows) {
            let _ = clicks.send(Command::Open);
        }
    }));
    MenuEvent::set_event_handler(Some(Arc::new(move |event: MenuEvent| {
        let _ = commands.send(Command::from_id(event.id.as_ref()));
    })));
    Some(Box::new(move |entries| {
        // Without a menu the icon still opens the window on Windows.
        if let Ok(menu) = native_menu(entries) {
            icon.set_menu(Some(Box::new(menu)));
        }
    }))
}

fn native_menu(entries: &[Entry]) -> tray_icon::menu::Result<Menu> {
    let menu = Menu::new();
    // A single `&` marks the next letter as a shortcut.
    let text = |label: &str| label.replace('&', "&&");
    for entry in entries {
        match entry {
            Entry::Separator => menu.append(&PredefinedMenuItem::separator())?,
            Entry::Label(label) => menu.append(&MenuItem::new(text(label), false, None))?,
            Entry::Online(label) => {
                let item = IconMenuItem::new(text(label), false, green_dot(), None);
                menu.append(&item)?;
            }
            Entry::Item(label, command) => {
                let item = MenuItem::with_id(command.id(), text(label), true, None);
                menu.append(&item)?;
            }
        }
    }
    Ok(menu)
}

fn green_dot() -> Option<MenuIcon> {
    const SIZE: u32 = 16;
    let [_, red, green, blue] = theme::ONLINE.to_be_bytes();
    let dot = image::RgbaImage::from_fn(SIZE, SIZE, |x, y| {
        let [x, y] = [x, y].map(|at| at as f32 + 0.5 - SIZE as f32 / 2.0);
        // Fades out over the last pixel.
        let alpha = (4.5 - x.hypot(y)).clamp(0.0, 1.0) * 255.0;
        image::Rgba([red, green, blue, alpha as u8])
    });
    MenuIcon::from_rgba(dot.into_raw(), SIZE, SIZE).ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::ServiceState;

    fn device(name: &str, address: &str) -> SavedDevice {
        SavedDevice {
            name: name.into(),
            os: None,
            address: address.into(),
            alternate_addresses: Vec::new(),
            mac_addresses: Vec::new(),
            cert_sha256: [0; 32],
            prefs: Default::default(),
            custom_name: false,
        }
    }

    #[test]
    fn the_menu_has_the_sharing_status_and_every_saved_device() {
        let item = |label: &str, command| Entry::Item(label.into(), command);
        let label = |label: &str| Entry::Label(label.into());
        let devices = [device("desk", "desk:7890"), device("open", "10.0.0.2:1")];
        let mut host = HostPanelState {
            status: HostStatus::Listening { port: 7890 },
            ..Default::default()
        };
        assert_eq!(
            menu(&host, &devices),
            [
                item("Open Iris", Command::Open),
                label("Sharing: Active (:7890)"),
                Entry::Separator,
                label("Saved Devices"),
                item("desk", Command::Connect("desk:7890".into())),
                item("open", Command::Connect("10.0.0.2:1".into())),
                Entry::Separator,
                item("Quit Iris", Command::Quit),
            ]
        );
        host.status = HostStatus::Stopped;
        assert_eq!(
            menu(&host, &[]),
            [
                item("Open Iris", Command::Open),
                label("Sharing: Off"),
                Entry::Separator,
                item("Quit Iris", Command::Quit),
            ]
        );
        host.service = Some(ServiceState::Running);
        assert_eq!(
            menu(&host, &[])[1],
            Entry::Online("Sharing (Service)".into())
        );
        assert!(green_dot().is_some());
    }

    #[test]
    fn clicks_give_the_command_of_their_item() {
        for command in [
            Command::Open,
            Command::Connect("desk:7890".into()),
            Command::Quit,
        ] {
            assert_eq!(Command::from_id(command.id()), command);
        }
    }
}
