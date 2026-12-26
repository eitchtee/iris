//! The displays a client can pick from, in the wire protocol's terms.

use iris_proto::protocol::DisplayInfo;

/// The host's active displays, the primary one first. Empty on a machine without any.
/// On Windows the others follow in the order that Display Settings numbers them.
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
    use parking_lot::Mutex;
    use windows::core::BOOL;
    use windows::Win32::Devices::Display::{
        DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
        DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
        DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
        DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
    };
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
        let mut displays: Vec<_> = monitors.into_iter().filter_map(describe).collect();

        // Windows refuses to say while a secure desktop shows or over Remote Desktop. Without the
        // last answer, displays would change places whenever a UAC prompt opens.
        static KNOWN: Mutex<Vec<(String, String)>> = Mutex::new(Vec::new());
        let mut known = KNOWN.lock();
        match settings_order() {
            Ok(order) => *known = order,
            Err(e) => log::debug!("keeping the last display order: {e}"),
        }
        let place = |d: &DisplayInfo| known.iter().position(|(id, _)| *id == d.id);
        displays.sort_by_key(|d| (!d.is_primary, place(d).unwrap_or(usize::MAX)));
        for (i, d) in displays.iter_mut().enumerate() {
            d.name = match place(d).map(|at| known[at].1.as_str()) {
                Some(model) if !model.is_empty() => format!("Display {} · {model}", i + 1),
                _ => format!("Display {}", i + 1),
            };
        }
        Ok(displays)
    }

    /// The GDI device name and the monitor's model (may be empty) of each active display, in the
    /// order that Display Settings numbers them.
    ///
    /// shortcut: no documentation gives that order. That it is the reverse of the path order was
    /// seen on one PC with three monitors; revisit if another PC numbers them differently.
    fn settings_order() -> Result<Vec<(String, String)>, String> {
        let (mut paths, mut modes) = (Vec::new(), Vec::new());
        unsafe {
            let (mut n, mut m) = (0, 0);
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut n, &mut m)
                .ok()
                .map_err(|e| format!("GetDisplayConfigBufferSizes: {e}"))?;
            paths.resize(n as usize, DISPLAYCONFIG_PATH_INFO::default());
            modes.resize(m as usize, DISPLAYCONFIG_MODE_INFO::default());
            QueryDisplayConfig(
                QDC_ONLY_ACTIVE_PATHS,
                &mut n,
                paths.as_mut_ptr(),
                &mut m,
                modes.as_mut_ptr(),
                None,
            )
            .ok()
            .map_err(|e| format!("QueryDisplayConfig: {e}"))?;
            paths.truncate(n as usize);
        }
        let named = paths.iter().rev().filter_map(|path| {
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                    size: size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32,
                    adapterId: path.sourceInfo.adapterId,
                    id: path.sourceInfo.id,
                },
                ..Default::default()
            };
            let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME {
                header: DISPLAYCONFIG_DEVICE_INFO_HEADER {
                    r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
                    size: size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>() as u32,
                    adapterId: path.targetInfo.adapterId,
                    id: path.targetInfo.id,
                },
                ..Default::default()
            };
            // SAFETY: each header starts a packet of the size it gives. A failed request leaves
            // the name empty.
            unsafe {
                if DisplayConfigGetDeviceInfo((&raw mut source).cast()) != 0 {
                    return None;
                }
                DisplayConfigGetDeviceInfo((&raw mut target).cast());
            }
            Some((
                from_wide(&source.viewGdiDeviceName),
                from_wide(&target.monitorFriendlyDeviceName),
            ))
        });
        Ok(named.collect())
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
            // Depends on the other displays, so `list` fills it in.
            name: String::new(),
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
            assert!(d.name.starts_with(&format!("Display {}", i + 1)), "{d:?}");
        }
    }
}
