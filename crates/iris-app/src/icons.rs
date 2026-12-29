//! The icons, embedded in the program.

use std::borrow::Cow;

use gpui::{AssetSource, SharedString};

macro_rules! icons {
    ($($name:ident = $file:literal;)*) => {
        $(pub const $name: &str = concat!("icons/", $file);)*
        const ALL: &[(&str, &[u8])] =
            &[$(($name, include_bytes!(concat!("../assets/icons/", $file)))),*];
    };
}

icons! {
    ACTIVITY = "activity.svg";
    ARROW_UP = "arrow-up.svg";
    CAMERA = "camera.svg";
    CHECK = "check.svg";
    CHEVRON_DOWN = "chevron-down.svg";
    CHEVRON_LEFT = "chevron-left.svg";
    CHEVRON_RIGHT = "chevron-right.svg";
    CHEVRON_UP = "chevron-up.svg";
    CLOSE = "x.svg";
    COPY = "copy.svg";
    DOWNLOAD = "download.svg";
    EYE = "eye.svg";
    FILE = "file.svg";
    FOLDER = "folder.svg";
    GAMEPAD = "gamepad.svg";
    GRIP = "grip.svg";
    KEYBOARD = "keyboard.svg";
    LOCK = "lock.svg";
    MIC = "mic.svg";
    MAXIMIZE = "maximize-2.svg";
    MINIMIZE = "minimize-2.svg";
    MONITOR = "monitor.svg";
    MORE = "more-vertical.svg";
    OS_APPLE = "os-apple.svg";
    OS_GENERIC = "os-generic.svg";
    OS_WINDOWS = "os-windows.svg";
    POWER = "power.svg";
    RECORD = "record.svg";
    RESTART = "restart.svg";
    SETTINGS = "settings.svg";
    SHARE = "share.svg";
    SHIELD_ALERT = "shield-alert.svg";
    SLIDERS = "sliders.svg";
    UNPLUG = "unplug.svg";
    UPLOAD = "upload.svg";
    VIDEO = "video.svg";
    VOLUME = "volume-2.svg";
    VOLUME_MUTED = "volume-x.svg";
}

pub struct IrisAssets;

impl AssetSource for IrisAssets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        let found = ALL.iter().find(|(name, _)| *name == path);
        Ok(found.map(|(_, bytes)| Cow::Borrowed(*bytes)))
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        let names = ALL.iter().map(|(name, _)| *name);
        Ok(names
            .filter(|name| name.starts_with(path))
            .map(Into::into)
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use gpui::SvgRenderer;

    use super::*;

    /// GPUI leaves out an icon it cannot draw without telling anyone.
    #[test]
    fn every_icon_draws_something() {
        let renderer = SvgRenderer::new(Arc::new(IrisAssets));
        let names = IrisAssets.list("icons/").unwrap();
        assert_eq!(names.len(), ALL.len());
        for name in names {
            let svg = IrisAssets.load(&name).unwrap().unwrap();
            let image = renderer.render_single_frame(&svg, 1.0).unwrap();
            let pixels = image.as_bytes(0).unwrap();
            assert!(pixels.iter().any(|byte| *byte != 0), "{name} is blank");
        }
        assert!(IrisAssets.load("icons/missing.svg").unwrap().is_none());
    }
}
