//! Native StatusNotifierItem (freedesktop system tray) integration.
//!
//! The standalone app registers a D-Bus tray item so it can live in the
//! desktop's tray (waybar, KDE, GNOME AppIndicator, ...) without depending on
//! the user's Quickshell configuration. Left-clicking the icon asks the daemon
//! to capture the screen; the context menu offers capture, cancel and quit.
//! All callbacks only enqueue a [`TrayAction`] on a channel polled by the
//! daemon event loop, so the tray never blocks or touches state directly.

use ksni::blocking::TrayMethods;
use ksni::menu::{MenuItem, StandardItem};
use ksni::{Icon, ToolTip};
use proxima_core::{decode_png, Limits};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::LazyLock;

/// Actions the daemon handles on behalf of the tray.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    /// Capture the focused output and open the editor (tray left click / menu).
    Capture,
    /// Cancel the active editing session, if any.
    Cancel,
    /// Stop the daemon cleanly.
    Quit,
}

const ICON_32: &[u8] = include_bytes!("../../../assets/icons/tray-32.png");
const ICON_64: &[u8] = include_bytes!("../../../assets/icons/tray-64.png");

/// Decode an embedded RGBA PNG into the ARGB32 network-byte-order format
/// required by the StatusNotifierItem specification.
fn decode_tray_icon(png: &[u8]) -> Option<Icon> {
    let image = decode_png(png, &Limits::default()).ok()?;
    let width = i32::try_from(image.width()).ok()?;
    let height = i32::try_from(image.height()).ok()?;
    let mut data = image.data().to_vec();
    for pixel in data.as_chunks_mut::<4>().0 {
        // RGBA -> ARGB
        pixel.rotate_right(1);
    }
    Some(Icon {
        width,
        height,
        data,
    })
}

static ICONS: LazyLock<Vec<Icon>> = LazyLock::new(|| {
    [ICON_32, ICON_64]
        .into_iter()
        .filter_map(decode_tray_icon)
        .collect()
});

/// The object registered on the session bus as a StatusNotifierItem.
pub struct ProximaTray {
    actions: Sender<TrayAction>,
    editing: bool,
}

impl ksni::Tray for ProximaTray {
    // Left click activates the item (captures); right click opens the menu.
    const MENU_ON_ACTIVATE: bool = false;

    fn id(&self) -> String {
        "proxima-screen-editing".to_owned()
    }

    fn title(&self) -> String {
        "Proxima 截图编辑".to_owned()
    }

    fn icon_name(&self) -> String {
        "proxima-screen-editing".to_owned()
    }

    fn icon_pixmap(&self) -> Vec<Icon> {
        ICONS.clone()
    }

    fn tool_tip(&self) -> ToolTip {
        ToolTip {
            icon_name: "proxima-screen-editing".to_owned(),
            icon_pixmap: Vec::new(),
            title: "Proxima 截图编辑".to_owned(),
            description: if self.editing {
                "正在编辑截图".to_owned()
            } else {
                "左键截取屏幕 · 右键打开菜单".to_owned()
            },
        }
    }

    fn activate(&mut self, _x: i32, _y: i32) {
        let _ = self.actions.send(TrayAction::Capture);
    }

    fn menu(&self) -> Vec<MenuItem<Self>> {
        vec![
            StandardItem {
                label: "截取屏幕".to_owned(),
                enabled: !self.editing,
                activate: Box::new(|this: &mut Self| {
                    let _ = this.actions.send(TrayAction::Capture);
                }),
                ..Default::default()
            }
            .into(),
            StandardItem {
                label: "取消当前编辑".to_owned(),
                enabled: self.editing,
                activate: Box::new(|this: &mut Self| {
                    let _ = this.actions.send(TrayAction::Cancel);
                }),
                ..Default::default()
            }
            .into(),
            MenuItem::Separator,
            StandardItem {
                label: "退出".to_owned(),
                activate: Box::new(|this: &mut Self| {
                    let _ = this.actions.send(TrayAction::Quit);
                }),
                ..Default::default()
            }
            .into(),
        ]
    }
}

/// Handle kept by the daemon so it can update tray state and shut it down.
pub struct TrayHandle {
    handle: ksni::blocking::Handle<ProximaTray>,
}

impl TrayHandle {
    /// Mirror whether an editing session is currently active.
    pub fn set_editing(&self, editing: bool) {
        let _ = self
            .handle
            .update(|tray: &mut ProximaTray| tray.editing = editing);
    }

    /// Unregister the tray item from the session bus.
    pub fn shutdown(self) {
        self.handle.shutdown().wait();
    }
}

/// Register the tray item on the session bus. The returned receiver delivers
/// [`TrayAction`]s to the daemon event loop. If the StatusNotifierWatcher is
/// not running yet it will be picked up automatically once it appears.
pub fn spawn() -> Result<(TrayHandle, Receiver<TrayAction>), String> {
    let (tx, rx) = mpsc::channel();
    let tray = ProximaTray {
        actions: tx,
        editing: false,
    };
    let handle = tray
        .assume_sni_available(true)
        .spawn()
        .map_err(|e| e.to_string())?;
    Ok((TrayHandle { handle }, rx))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_icons_decode_to_argb() {
        let icons = &*ICONS;
        assert_eq!(icons.len(), 2, "both embedded tray icons must decode");
        for icon in icons {
            assert!(icon.width > 0 && icon.height > 0);
            assert_eq!(icon.width, icon.height);
            assert_eq!(
                icon.data.len(),
                icon.width as usize * icon.height as usize * 4
            );
            // The icon is fully transparent in at least one corner pixel.
            assert_eq!(icon.data[0], 0, "corner pixel alpha should be 0");
        }
        assert!(icons.iter().any(|i| i.width == 32));
        assert!(icons.iter().any(|i| i.width == 64));
    }
}
