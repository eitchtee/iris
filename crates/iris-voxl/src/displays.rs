//! The displays a client can pick from, in the wire protocol's terms.

use iris_proto::protocol::DisplayInfo;

/// The host's active displays, the primary one first. Empty on a machine without any.
///
/// Positions and sizes are in the units the OS places input in: physical pixels on Windows,
/// points on macOS, where a display has `scale_factor` pixels per point.
pub fn list_displays() -> Result<Vec<DisplayInfo>, String> {
    let mut displays = platform::list()?;
    displays.sort_by_key(|d| !d.is_primary);
    Ok(displays)
}

#[cfg(target_os = "windows")]
pub(crate) use platform::{monitor_id, PhysicalPixels};

#[cfg(target_os = "windows")]
mod platform {
    use super::DisplayInfo;
    use crate::win::from_wide;
    use windows::core::BOOL;
    use windows::Win32::Foundation::{LPARAM, RECT};
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
    };
    use windows::Win32::UI::HiDpi::{
        GetDpiForMonitor, SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT,
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, MDT_EFFECTIVE_DPI,
    };
    use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;

    /// Makes this thread see physical pixels, whatever the process is set to.
    pub(crate) struct PhysicalPixels(DPI_AWARENESS_CONTEXT);

    impl PhysicalPixels {
        pub(crate) fn enter() -> Self {
            Self(unsafe {
                SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)
            })
        }
    }

    impl Drop for PhysicalPixels {
        fn drop(&mut self) {
            unsafe { SetThreadDpiAwarenessContext(self.0) };
        }
    }

    pub fn list() -> Result<Vec<DisplayInfo>, String> {
        let _dpi = PhysicalPixels::enter();
        let mut monitors: Vec<HMONITOR> = Vec::new();
        let ok = unsafe {
            EnumDisplayMonitors(
                None,
                None,
                Some(collect),
                LPARAM(&mut monitors as *mut _ as isize),
            )
        };
        if !ok.as_bool() {
            return Err("EnumDisplayMonitors failed".into());
        }
        // A monitor unplugged since then has no info any more.
        Ok(monitors.into_iter().filter_map(describe).collect())
    }

    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        monitors: LPARAM,
    ) -> BOOL {
        (*(monitors.0 as *mut Vec<HMONITOR>)).push(monitor);
        true.into()
    }

    fn monitor_info(monitor: HMONITOR) -> Option<MONITORINFOEXW> {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        let ptr = &mut info as *mut MONITORINFOEXW as *mut MONITORINFO;
        unsafe { GetMonitorInfoW(monitor, ptr) }
            .as_bool()
            .then_some(info)
    }

    /// The [`DisplayInfo::id`] of a monitor.
    pub(crate) fn monitor_id(monitor: HMONITOR) -> Option<String> {
        Some(from_wide(&monitor_info(monitor)?.szDevice))
    }

    fn describe(monitor: HMONITOR) -> Option<DisplayInfo> {
        let info = monitor_info(monitor)?;
        let r = info.monitorInfo.rcMonitor;
        // The GDI device name (\\.\DISPLAY1), which is also how capture finds the display.
        let id = from_wide(&info.szDevice);
        let (mut dpi, mut dpi_y) = (96, 96);
        if let Err(e) =
            unsafe { GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut dpi, &mut dpi_y) }
        {
            log::warn!("no scale for display {id}: {e}");
        }
        Some(DisplayInfo {
            // DISPLAY1. The driver's name is often "Generic PnP Monitor" for every display.
            name: id.trim_start_matches(r"\\.\").to_string(),
            id,
            x: r.left,
            y: r.top,
            width: (r.right - r.left) as u32,
            height: (r.bottom - r.top) as u32,
            scale_factor: dpi as f32 / 96.0,
            is_primary: info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY != 0,
        })
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use super::DisplayInfo;
    use crate::mac::ffi::{CGDisplayBounds, CGGetActiveDisplayList, CGMainDisplayID};
    use crate::mac::native_scale;

    pub fn list() -> Result<Vec<DisplayInfo>, String> {
        let mut ids = [0u32; 32];
        let mut n = 0u32;
        let err = unsafe { CGGetActiveDisplayList(ids.len() as u32, ids.as_mut_ptr(), &mut n) };
        if err != 0 {
            return Err(format!("CGGetActiveDisplayList failed: {err}"));
        }
        let main = unsafe { CGMainDisplayID() };
        Ok(ids[..n as usize]
            .iter()
            .enumerate()
            .map(|(i, &id)| {
                let b = unsafe { CGDisplayBounds(id) };
                DisplayInfo {
                    id: id.to_string(),
                    // CoreGraphics has no names, and AppKit's need the main thread.
                    name: format!("Display {}", i + 1),
                    x: b.origin.x as i32,
                    y: b.origin.y as i32,
                    width: b.size.width as u32,
                    height: b.size.height as u32,
                    scale_factor: native_scale(id) as f32,
                    is_primary: id == main,
                }
            })
            .collect())
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos")))]
mod platform {
    pub fn list() -> Result<Vec<super::DisplayInfo>, String> {
        Err("listing displays is not supported on this OS".into())
    }
}

#[cfg(all(test, any(target_os = "windows", target_os = "macos")))]
mod tests {
    use super::*;

    #[test]
    fn lists_this_machines_displays() {
        let displays = list_displays().unwrap();
        println!("{displays:#?}");
        let Some((first, rest)) = displays.split_first() else {
            return; // headless
        };
        assert!(first.is_primary);
        assert_eq!((first.x, first.y), (0, 0), "the primary is the origin");
        assert!(rest.iter().all(|d| !d.is_primary));
        for (i, d) in displays.iter().enumerate() {
            assert!(d.width > 0 && d.height > 0, "{d:?}");
            assert!((0.5..=5.0).contains(&d.scale_factor), "{d:?}");
            assert!(displays[..i].iter().all(|o| o.id != d.id), "{d:?}");
        }
    }
}
