//! Gives a display the resolution that fits a client best, and its own one back afterwards.

use std::{
    collections::HashMap,
    fs::{self, File, OpenOptions},
    io::{self, Read, Seek, Write},
    path::{Path, PathBuf},
    sync::LazyLock,
    thread,
    time::Duration,
};

use parking_lot::Mutex;
use serde::{Deserialize, Serialize};

/// Width and height of the desktop, and pictures a second. On Windows a desktop is measured in
/// pixels, and on macOS in points, which have several pixels each on a Retina display.
pub type ModeSize = (u32, u32, u32);

/// Smaller desktops are hard to use.
const SMALLEST: (u32, u32) = (800, 600);
/// Shapes that differ by less look the same, so that 1366x768 doesn't beat 1920x1080 by a hair.
const SAME_SHAPE: f64 = 0.02;
/// How often to try again to give a display its own mode back.
const RETRY: Duration = Duration::from_secs(2);
/// In the data directory while any display is changed.
const RECOVERY_FILE: &str = "display-mode-recovery.json";

/// Which of `modes` suits a client with a screen of `target` best: the closest shape, then the closest
/// size, then the highest refresh rate. `None` if that is the size of `current` already.
pub fn pick_best_mode(
    target: (u32, u32),
    current: (u32, u32),
    modes: &[ModeSize],
) -> Option<usize> {
    if target.0 == 0 || target.1 == 0 {
        return None;
    }
    let shape = |w: u32, h: u32| f64::from(w) / f64::from(h);
    let off = |&(w, h, _): &ModeSize| (shape(w, h) / shape(target.0, target.1)).ln().abs();
    // Sharpness that is missing shows more than some that is too much.
    let cost = |&(w, h, _): &ModeSize| {
        let area = |w: u32, h: u32| f64::from(w) * f64::from(h);
        let larger = (area(w, h) / area(target.0, target.1)).ln();
        if larger < 0.0 {
            -3.0 * larger
        } else {
            larger
        }
    };
    let usable = || {
        let modes = modes.iter().enumerate();
        modes.filter(|(_, m)| m.0 >= SMALLEST.0 && m.1 >= SMALLEST.1)
    };
    let closest = usable().map(|(_, m)| off(m)).min_by(f64::total_cmp)?;
    let (index, best) = usable()
        .filter(|(_, m)| off(m) <= closest + SAME_SHAPE)
        .min_by(|(_, a), (_, b)| cost(a).total_cmp(&cost(b)).then(b.2.cmp(&a.2)))?;
    ((best.0, best.1) != current).then_some(index)
}

/// The displays of a computer.
trait Displays {
    type Mode;

    fn size(mode: &Self::Mode) -> ModeSize;
    /// What tells modes of one size apart: the bits of a pixel on Windows, and on macOS how many
    /// pixels are on 100 points.
    fn density(mode: &Self::Mode) -> u32;
    /// `None` once the display is gone.
    fn current(&self, id: &str) -> Option<Self::Mode>;
    fn modes(&self, id: &str) -> Vec<Self::Mode>;
    /// Until this process ends at the latest, even if it crashes, and never in the user's settings.
    fn set(&self, id: &str, mode: &Self::Mode) -> Result<(), String>;
}

/// How the user had a display, for the next start if this process crashes.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct SavedMode {
    id: String,
    width: u32,
    height: u32,
    hz: u32,
    density: u32,
}

impl SavedMode {
    fn of<D: Displays>(id: &str, mode: &D::Mode) -> Self {
        let (width, height, hz) = D::size(mode);
        Self {
            id: id.into(),
            width,
            height,
            hz,
            density: D::density(mode),
        }
    }
}

/// The file with every [`SavedMode`]. It is locked while it exists, so that another Iris that starts
/// meanwhile doesn't take it for the remains of a crash.
struct Recovery {
    path: PathBuf,
    file: Option<File>,
}

impl Recovery {
    /// Opens the file of a process that has crashed. `None` if there is none, or it is in use.
    fn left_behind(&mut self) -> io::Result<Option<Vec<SavedMode>>> {
        let mut file = match OpenOptions::new().read(true).write(true).open(&self.path) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        if !lock(&file)? {
            return Ok(None);
        }
        let mut json = String::new();
        let read = file.read_to_string(&mut json);
        self.file = Some(file);
        read?;
        Ok(Some(serde_json::from_str(&json)?))
    }

    /// Without any modes, there is no file.
    fn save(&mut self, modes: &[SavedMode]) -> io::Result<()> {
        if modes.is_empty() {
            return match self.file.take() {
                Some(_locked) => fs::remove_file(&self.path),
                None => Ok(()),
            };
        }
        let file = match &mut self.file {
            Some(file) => file,
            none => {
                if let Some(dir) = self.path.parent() {
                    fs::create_dir_all(dir)?;
                }
                let mut options = OpenOptions::new();
                let options = options.write(true).create(true).truncate(false);
                let file = options.open(&self.path)?;
                if !lock(&file)? {
                    return Err(io::Error::other("another Iris is using it"));
                }
                none.insert(file)
            }
        };
        file.set_len(0)?;
        file.rewind()?;
        file.write_all(&serde_json::to_vec(modes)?)?;
        file.sync_data()
    }
}

/// False if another process has locked the file. The system unlocks it when this one ends.
// The minimum version is upstream's, and Iris is built with a newer one.
#[allow(clippy::incompatible_msrv)]
fn lock(file: &File) -> io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(fs::TryLockError::WouldBlock) => Ok(false),
        Err(fs::TryLockError::Error(e)) => Err(e),
    }
}

struct Changed<M> {
    /// How the user had it.
    original: M,
    holders: usize,
}

/// Remembers how the user had each display that has been changed. Sessions share it, because the
/// second one on a display would otherwise take the first one's mode for the user's.
struct Keeper<D: Displays> {
    displays: D,
    changed: Mutex<HashMap<String, Changed<D::Mode>>>,
    /// `None` until [`recover`](Self::recover). Locked only while `changed` is.
    recovery: Mutex<Option<Recovery>>,
}

impl<D: Displays> Keeper<D> {
    fn new(displays: D) -> Self {
        Self {
            displays,
            changed: Mutex::default(),
            recovery: Mutex::default(),
        }
    }

    /// Keeps the changes in `path` from now on, after undoing those that a crash left there. Returns
    /// the displays that have to be [restored](Self::restore) later.
    fn recover(&self, path: PathBuf) -> Vec<String> {
        let mut changed = self.changed.lock();
        let mut recovery = Recovery { path, file: None };
        let left = recovery.left_behind().unwrap_or_else(|e| {
            log::warn!("cannot read {}: {e}", recovery.path.display());
            None
        });
        *self.recovery.lock() = Some(recovery);
        for saved in left.unwrap_or_default() {
            let id = &saved.id;
            let now = self.displays.current(id);
            // Unplugged, or the system has undone the change itself.
            if now.is_none_or(|now| SavedMode::of::<D>(id, &now) == saved) {
                continue;
            }
            let mut modes = self.displays.modes(id).into_iter();
            match modes.find(|mode| SavedMode::of::<D>(id, mode) == saved) {
                Some(original) => {
                    let holders = 0;
                    changed.insert(id.clone(), Changed { original, holders });
                }
                None => log::warn!("display {id} no longer has the mode {saved:?}"),
            }
        }
        self.save(&changed);
        let ids: Vec<_> = changed.keys().cloned().collect();
        drop(changed);
        ids.into_iter()
            .filter(|id| self.restore(id).is_err())
            .collect()
    }

    /// Problems are only logged, as this is for crashes alone.
    fn save(&self, changed: &HashMap<String, Changed<D::Mode>>) {
        let Some(recovery) = &mut *self.recovery.lock() else {
            return;
        };
        let modes = changed.iter();
        let modes: Vec<_> = modes
            .map(|(id, entry)| SavedMode::of::<D>(id, &entry.original))
            .collect();
        if let Err(e) = recovery.save(&modes) {
            log::warn!("cannot save display modes for a crash: {e}");
        }
    }

    /// Changes the display if another mode fits better. True if [`release`](Self::release) has to
    /// follow.
    fn hold(&self, id: &str, target: (u32, u32)) -> Result<bool, String> {
        let mut changed = self.changed.lock();
        let current = self.displays.current(id).ok_or("the display has no mode")?;
        let (width, height, _) = D::size(&current);
        let mut modes = self.displays.modes(id);
        // Others would make everything on the display larger or smaller.
        modes.retain(|mode| D::density(mode) == D::density(&current));
        let sizes: Vec<_> = modes.iter().map(D::size).collect();
        let best = pick_best_mode(target, (width, height), &sizes);
        let first = !changed.contains_key(id);
        if best.is_none() && first {
            return Ok(false);
        }
        if first {
            let entry = Changed {
                original: current,
                holders: 0,
            };
            changed.insert(id.into(), entry);
            // First, in case of a crash right after the change.
            self.save(&changed);
        }
        if let Some(best) = best {
            if let Err(e) = self.displays.set(id, &modes[best]) {
                if first {
                    changed.remove(id);
                    self.save(&changed);
                }
                return Err(e);
            }
            let (to_width, to_height, hz) = sizes[best];
            log::info!("display {id}: {width}x{height} -> {to_width}x{to_height}, {hz} Hz");
        }
        if let Some(entry) = changed.get_mut(id) {
            entry.holders += 1;
        }
        Ok(true)
    }

    /// The last one to let go gives the display its own mode back.
    fn release(&self, id: &str) -> Result<(), String> {
        if let Some(entry) = self.changed.lock().get_mut(id) {
            entry.holders = entry.holders.saturating_sub(1);
        }
        self.restore(id)
    }

    /// Does nothing while anyone holds the display. After an error it can be tried again.
    fn restore(&self, id: &str) -> Result<(), String> {
        let mut changed = self.changed.lock();
        let Some(entry) = changed.get(id).filter(|entry| entry.holders == 0) else {
            return Ok(());
        };
        // The system has forgotten the change of a display that is gone.
        if self.displays.current(id).is_some() {
            self.displays.set(id, &entry.original)?;
            log::info!("display {id} has its own mode again");
        }
        changed.remove(id);
        self.save(&changed);
        Ok(())
    }
}

static KEEPER: LazyLock<Keeper<platform::System>> = LazyLock::new(|| Keeper::new(platform::System));

/// Gives displays their own modes back that a crash left changed. From now on, `dir` has what the next
/// start needs for that. Call it early, and before any [`DisplayModeGuard`].
pub fn recover_stale_modes(dir: &Path) {
    for id in KEEPER.recover(dir.join(RECOVERY_FILE)) {
        restore_later(id);
    }
}

/// How many pictures a second the display shows. `None` if the system doesn't say.
pub fn refresh_rate(id: &str) -> Option<u32> {
    let mode = platform::System.current(id)?;
    // 0 and 1 stand for the default of the hardware.
    Some(platform::System::size(&mode).2).filter(|&hz| hz > 1)
}

/// Tries until it works.
fn restore_later(id: String) {
    let retry = thread::Builder::new().name("display-mode".into());
    let spawned = retry.spawn(move || loop {
        thread::sleep(RETRY);
        if KEEPER.restore(&id).is_ok() {
            return;
        }
    });
    if let Err(e) = spawned {
        log::error!("cannot try again: {e}");
    }
}

/// While it exists, a display has another resolution than the user gave it.
pub struct DisplayModeGuard {
    id: String,
}

impl DisplayModeGuard {
    /// Changes the display with this [`id`](iris_proto::protocol::DisplayInfo::id) to the mode that
    /// is closest to `width`x`height`, which can take a second. `None` if it has that mode
    /// already. To change a display again, get the new guard before dropping the old one.
    pub fn acquire(id: &str, width: u32, height: u32) -> Result<Option<Self>, String> {
        let held = KEEPER.hold(id, (width, height))?;
        Ok(held.then(|| Self { id: id.into() }))
    }
}

impl Drop for DisplayModeGuard {
    fn drop(&mut self) {
        let Err(e) = KEEPER.release(&self.id) else {
            return;
        };
        // Windows refuses while the lock screen or a UAC prompt shows, unless this is the service.
        log::warn!("display {} keeps its mode for now: {e}", self.id);
        restore_later(std::mem::take(&mut self.id));
    }
}

/// Returns once the display has the size, because captures that start now would get the old one.
#[cfg(any(windows, target_os = "macos"))]
fn settle(done: impl Fn() -> bool) {
    let started = std::time::Instant::now();
    while !done() && started.elapsed() < Duration::from_secs(2) {
        thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(windows)]
mod platform {
    use windows::{
        core::PCWSTR,
        Win32::Graphics::Gdi::{
            ChangeDisplaySettingsExW, EnumDisplaySettingsExW, CDS_FULLSCREEN, DEVMODEW,
            DISP_CHANGE_SUCCESSFUL, DM_BITSPERPEL, DM_DISPLAYFREQUENCY, DM_INTERLACED,
            DM_PELSHEIGHT, DM_PELSWIDTH, ENUM_CURRENT_SETTINGS, ENUM_DISPLAY_SETTINGS_FLAGS,
            ENUM_DISPLAY_SETTINGS_MODE,
        },
    };

    use super::*;
    use crate::{displays::PhysicalPixels, win::follow_input_desktop};

    pub struct System;

    fn wide(id: &str) -> Vec<u16> {
        id.encode_utf16().chain([0]).collect()
    }

    fn mode(device: &[u16], which: ENUM_DISPLAY_SETTINGS_MODE) -> Option<DEVMODEW> {
        let mut mode = DEVMODEW {
            dmSize: size_of::<DEVMODEW>() as u16,
            ..Default::default()
        };
        // Without flags, only modes that both the graphics card and the monitor can show.
        let flags = ENUM_DISPLAY_SETTINGS_FLAGS(0);
        unsafe { EnumDisplaySettingsExW(PCWSTR(device.as_ptr()), which, &mut mode, flags) }
            .as_bool()
            .then_some(mode)
    }

    fn is_interlaced(mode: &DEVMODEW) -> bool {
        // SAFETY: for displays, this is the flags.
        unsafe { mode.Anonymous2.dmDisplayFlags & DM_INTERLACED.0 != 0 }
    }

    impl Displays for System {
        type Mode = DEVMODEW;

        fn size(mode: &DEVMODEW) -> ModeSize {
            (mode.dmPelsWidth, mode.dmPelsHeight, mode.dmDisplayFrequency)
        }

        fn current(&self, id: &str) -> Option<DEVMODEW> {
            let _dpi = PhysicalPixels::enter();
            // A monitor that is unplugged may have an empty one.
            mode(&wide(id), ENUM_CURRENT_SETTINGS).filter(|m| m.dmPelsWidth > 0)
        }

        fn density(mode: &DEVMODEW) -> u32 {
            mode.dmBitsPerPel
        }

        fn modes(&self, id: &str) -> Vec<DEVMODEW> {
            let _dpi = PhysicalPixels::enter();
            let device = wide(id);
            (0..)
                .map_while(|i| mode(&device, ENUM_DISPLAY_SETTINGS_MODE(i)))
                .filter(|m| !is_interlaced(m))
                .map(|mut m| {
                    // Not where the display is, which stays.
                    m.dmFields = DM_PELSWIDTH | DM_PELSHEIGHT | DM_BITSPERPEL | DM_DISPLAYFREQUENCY;
                    m
                })
                .collect()
        }

        fn set(&self, id: &str, mode: &DEVMODEW) -> Result<(), String> {
            let device = wide(id);
            // On a thread of its own, because it has to be on the desktop that shows.
            let change = || {
                follow_input_desktop();
                let _dpi = PhysicalPixels::enter();
                // Not saved, and Windows undoes it when this process ends.
                let flags = CDS_FULLSCREEN;
                let device = PCWSTR(device.as_ptr());
                unsafe { ChangeDisplaySettingsExW(device, Some(mode), None, flags, None) }
            };
            let result = thread::scope(|scope| scope.spawn(change).join())
                .map_err(|_| "changing the mode panicked")?;
            if result != DISP_CHANGE_SUCCESSFUL {
                return Err(format!("ChangeDisplaySettingsEx: {}", result.0));
            }
            settle(|| {
                self.current(id)
                    .is_some_and(|now| Self::size(&now) == Self::size(mode))
            });
            Ok(())
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::ptr;

    use objc2_core_foundation::{CFBoolean, CFDictionary, CFString};

    use super::*;
    use crate::mac::ffi::*;

    pub struct System;

    pub struct Mode(CGDisplayModeRef);

    // SAFETY: display modes never change, and Core Foundation counts references atomically.
    unsafe impl Send for Mode {}

    impl Drop for Mode {
        fn drop(&mut self) {
            unsafe { CGDisplayModeRelease(self.0) };
        }
    }

    impl Mode {
        fn points(&self) -> (usize, usize) {
            unsafe {
                (
                    CGDisplayModeGetWidth(self.0),
                    CGDisplayModeGetHeight(self.0),
                )
            }
        }
    }

    impl Displays for System {
        type Mode = Mode;

        fn size(mode: &Mode) -> ModeSize {
            // Pixels would make a client of 1920x1080 get a Retina desktop of 960x540 points.
            let (width, height) = mode.points();
            let hz = unsafe { CGDisplayModeGetRefreshRate(mode.0) };
            (width as u32, height as u32, hz.round() as u32)
        }

        fn density(mode: &Mode) -> u32 {
            let pixels = unsafe { CGDisplayModeGetPixelWidth(mode.0) };
            (pixels * 100 / mode.points().0.max(1)) as u32
        }

        fn current(&self, id: &str) -> Option<Mode> {
            let mode = unsafe { CGDisplayCopyDisplayMode(id.parse().ok()?) };
            (!mode.is_null()).then_some(Mode(mode))
        }

        fn modes(&self, id: &str) -> Vec<Mode> {
            let Ok(id) = id.parse() else {
                return Vec::new();
            };
            // Otherwise macOS leaves out Retina modes.
            let options = unsafe {
                CFDictionary::from_slices(
                    &[&*(kCGDisplayShowDuplicateLowResolutionModes as *const CFString)],
                    &[CFBoolean::new(true)],
                )
            };
            // SAFETY: the array has display modes, and each one that is kept is retained.
            unsafe {
                let all =
                    CGDisplayCopyAllDisplayModes(id, &*options as *const _ as CFDictionaryRef);
                if all.is_null() {
                    return Vec::new();
                }
                let modes = (0..CFArrayGetCount(all))
                    .map(|i| CFArrayGetValueAtIndex(all, i) as CGDisplayModeRef)
                    .filter(|&mode| CGDisplayModeIsUsableForDesktopGUI(mode))
                    .map(|mode| Mode(CFRetain(mode as CFTypeRef) as CGDisplayModeRef))
                    .collect();
                CFRelease(all);
                modes
            }
        }

        fn set(&self, id: &str, mode: &Mode) -> Result<(), String> {
            let display = id.parse().map_err(|_| format!("no display {id}"))?;
            unsafe {
                let mut config: CGDisplayConfigRef = ptr::null_mut();
                let e = CGBeginDisplayConfiguration(&mut config);
                if e != 0 {
                    return Err(format!("CGBeginDisplayConfiguration: {e}"));
                }
                let e = CGConfigureDisplayWithDisplayMode(config, display, mode.0, ptr::null());
                if e != 0 {
                    CGCancelDisplayConfiguration(config);
                    return Err(format!("CGConfigureDisplayWithDisplayMode: {e}"));
                }
                // Not saved, and macOS undoes it when this process ends.
                let e = CGCompleteDisplayConfiguration(config, kCGConfigureForAppOnly);
                if e != 0 {
                    return Err(format!("CGCompleteDisplayConfiguration: {e}"));
                }
            }
            settle(|| {
                let size = unsafe { CGDisplayBounds(display) }.size;
                (size.width as usize, size.height as usize) == mode.points()
            });
            Ok(())
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod platform {
    use super::*;

    pub struct System;

    impl Displays for System {
        type Mode = ModeSize;

        fn size(mode: &ModeSize) -> ModeSize {
            *mode
        }

        fn current(&self, _: &str) -> Option<ModeSize> {
            None
        }

        fn density(_: &ModeSize) -> u32 {
            0
        }

        fn modes(&self, _: &str) -> Vec<ModeSize> {
            Vec::new()
        }

        fn set(&self, _: &str, _: &ModeSize) -> Result<(), String> {
            Err("not supported on this OS".into())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const MODES: [ModeSize; 12] = [
        (640, 400, 60),
        (800, 600, 60),
        (1024, 768, 60),
        (1280, 800, 60),
        (1366, 768, 60),
        (1920, 1080, 60),
        (1920, 1080, 144),
        (1920, 1080, 120),
        (1920, 1200, 60),
        (2560, 1440, 60),
        (2560, 1600, 60),
        (3840, 2160, 60),
    ];
    const UHD: (u32, u32) = (3840, 2160);

    fn best(target: (u32, u32), current: (u32, u32)) -> Option<ModeSize> {
        pick_best_mode(target, current, &MODES).map(|i| MODES[i])
    }

    #[test]
    fn the_shape_of_the_client_comes_first() {
        // A MacBook, a Galaxy Tab and a window that is not quite 16:10.
        assert_eq!(best((2560, 1600), UHD), Some((2560, 1600, 60)));
        assert_eq!(best((2880, 1800), UHD), Some((2560, 1600, 60)));
        assert_eq!(best((1920, 1200), UHD), Some((1920, 1200, 60)));
        assert_eq!(best((1900, 1180), UHD), Some((1920, 1200, 60)));
        // Ordinary monitors.
        assert_eq!(best((2560, 1440), UHD), Some((2560, 1440, 60)));
        assert_eq!(best((2560, 1446), UHD), Some((2560, 1440, 60)));
        // A phone held upright gets the least wide one.
        assert_eq!(best((1080, 2400), UHD), Some((1024, 768, 60)));
        let turned = [(1920, 1080, 60), (1080, 1920, 60)];
        assert_eq!(pick_best_mode((1080, 2400), (1920, 1080), &turned), Some(1));
    }

    #[test]
    fn equal_sizes_go_by_the_refresh_rate() {
        assert_eq!(best((1920, 1080), UHD), Some((1920, 1080, 144)));
    }

    #[test]
    fn tiny_modes_are_never_picked() {
        assert_eq!(best((640, 400), UHD), Some((1280, 800, 60)));
        assert_eq!(pick_best_mode((640, 400), UHD, &MODES[..1]), None);
    }

    #[test]
    fn the_best_size_stays_as_it_is() {
        // Also at another refresh rate, which removes no black bars.
        assert_eq!(best((1920, 1080), (1920, 1080)), None);
        assert_eq!(best((2880, 1800), (2560, 1600)), None);
        assert_eq!(best((0, 0), UHD), None);
    }

    /// By its pixels, 1920x1080 would be half as large in points, and everything twice as large.
    #[test]
    fn retina_displays_are_matched_in_points() {
        let points = [
            (1024, 640, 120),
            (1147, 745, 120),
            (1512, 945, 120),
            (1512, 982, 120),
            (1800, 1125, 120),
            (1800, 1169, 120),
        ];
        let best = |target, current| pick_best_mode(target, current, &points).map(|i| points[i]);
        assert_eq!(best((1920, 1080), (1512, 982)), Some((1800, 1125, 120)));
        assert_eq!(best((1920, 1200), (1800, 1125)), None);
        // Another Mac.
        assert_eq!(best((1512, 982), (1800, 1169)), Some((1512, 982, 120)));
    }

    /// One display with [`MODES`], which is locked while `refuses`.
    struct Fake {
        now: Mutex<Option<ModeSize>>,
        refuses: Mutex<bool>,
    }

    impl Displays for Fake {
        type Mode = ModeSize;

        fn size(mode: &ModeSize) -> ModeSize {
            *mode
        }

        fn current(&self, _: &str) -> Option<ModeSize> {
            *self.now.lock()
        }

        fn density(_: &ModeSize) -> u32 {
            32
        }

        fn modes(&self, _: &str) -> Vec<ModeSize> {
            MODES.into()
        }

        fn set(&self, _: &str, mode: &ModeSize) -> Result<(), String> {
            if *self.refuses.lock() {
                return Err("locked".into());
            }
            *self.now.lock() = Some(*mode);
            Ok(())
        }
    }

    fn keeper() -> Keeper<Fake> {
        Keeper::new(Fake {
            now: Mutex::new(Some((3840, 2160, 60))),
            refuses: Mutex::default(),
        })
    }

    #[test]
    fn the_last_holder_gives_the_users_mode_back() {
        let keeper = keeper();
        let now = || keeper.displays.now.lock().unwrap();
        // It fits already, so there is nothing to undo.
        assert_eq!(keeper.hold("d", UHD), Ok(false));

        assert_eq!(keeper.hold("d", (2560, 1600)), Ok(true));
        // Another session, which mustn't take this for the user's mode, and the same size again.
        assert_eq!(keeper.hold("d", (1920, 1200)), Ok(true));
        assert_eq!(keeper.hold("d", (1920, 1200)), Ok(true));
        for _ in 0..2 {
            keeper.release("d").unwrap();
            assert_eq!(now(), (1920, 1200, 60));
        }
        keeper.release("d").unwrap();
        assert_eq!(now(), (3840, 2160, 60));
        assert!(keeper.changed.lock().is_empty());
    }

    #[test]
    fn the_users_mode_is_kept_until_the_system_takes_it() {
        let keeper = keeper();
        let now = || keeper.displays.now.lock().unwrap();
        keeper.hold("d", (2560, 1600)).unwrap();
        *keeper.displays.refuses.lock() = true;
        // The mode before stays, and so does what has to be undone.
        assert!(keeper.hold("d", (1920, 1200)).is_err());
        assert!(keeper.release("d").is_err());
        assert!(keeper.restore("d").is_err());
        assert_eq!(now(), (2560, 1600, 60));

        // A session that comes meanwhile isn't disturbed.
        assert_eq!(keeper.hold("d", (2560, 1600)), Ok(true));
        *keeper.displays.refuses.lock() = false;
        keeper.restore("d").unwrap();
        assert_eq!(now(), (2560, 1600, 60));
        keeper.release("d").unwrap();
        assert_eq!(now(), (3840, 2160, 60));

        // Unplugged.
        keeper.hold("d", (2560, 1600)).unwrap();
        *keeper.displays.now.lock() = None;
        keeper.release("d").unwrap();
        assert!(keeper.changed.lock().is_empty());
    }

    #[test]
    fn a_crash_leaves_a_file_that_the_next_start_restores_from() {
        let dir = std::env::temp_dir().join(format!("iris-recovery-{}", std::process::id()));
        let path = dir.join(RECOVERY_FILE);
        let read = || serde_json::from_slice::<Vec<SavedMode>>(&fs::read(&path).unwrap());
        let users = SavedMode::of::<Fake>("d", &(3840, 2160, 60));
        let put = |json: &[u8]| {
            fs::create_dir_all(&dir).unwrap();
            fs::write(&path, json).unwrap();
        };

        // Nothing to restore, and a clean end leaves nothing.
        let first = keeper();
        assert!(first.recover(path.clone()).is_empty());
        first.hold("d", (2560, 1600)).unwrap();
        assert!(path.exists());
        first.hold("d", (1920, 1200)).unwrap();
        first.release("d").unwrap();
        assert!(path.exists());
        first.release("d").unwrap();
        assert!(!path.exists());
        // Nor does a change that failed.
        *first.displays.refuses.lock() = true;
        assert!(first.hold("d", (2560, 1600)).is_err());
        assert!(!path.exists() && first.changed.lock().is_empty());
        *first.displays.refuses.lock() = false;

        // Another Iris that starts meanwhile leaves the display alone.
        first.hold("d", (2560, 1600)).unwrap();
        let second = keeper();
        *second.displays.now.lock() = Some((2560, 1600, 60));
        assert!(second.recover(path.clone()).is_empty());
        assert_eq!(*second.displays.now.lock(), Some((2560, 1600, 60)));
        assert!(path.exists());

        // The crash. The display is locked at first, and then used before it is restored.
        drop(first);
        assert_eq!(read().unwrap(), std::slice::from_ref(&users));
        *second.displays.refuses.lock() = true;
        assert_eq!(second.recover(path.clone()), ["d"]);
        assert!(path.exists());
        *second.displays.refuses.lock() = false;
        second.hold("d", (1920, 1200)).unwrap();
        second.release("d").unwrap();
        assert_eq!(*second.displays.now.lock(), Some((3840, 2160, 60)));
        assert!(!path.exists());

        // Already restored, damaged, or for a mode that is gone.
        let gone = SavedMode {
            hz: 1,
            ..users.clone()
        };
        for json in [
            serde_json::to_vec(&[&users]).unwrap(),
            b"[{".to_vec(),
            serde_json::to_vec(&[&gone]).unwrap(),
        ] {
            put(&json);
            let next = keeper();
            assert!(next.recover(path.clone()).is_empty());
            assert_eq!(*next.displays.now.lock(), Some((3840, 2160, 60)));
            assert!(!path.exists());
        }
        fs::remove_dir(&dir).unwrap();
    }

    /// Changes nothing.
    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    fn this_machines_modes_include_the_current_one() {
        for display in crate::displays::list_displays().unwrap() {
            let current = platform::System.current(&display.id).unwrap();
            let size = platform::System::size(&current);
            assert_eq!((size.0, size.1), (display.width, display.height));
            let modes = platform::System.modes(&display.id);
            assert!(modes.iter().any(|m| platform::System::size(m) == size));
        }
    }

    #[cfg(any(windows, target_os = "macos"))]
    #[test]
    #[ignore = "changes the resolution of the primary display for a moment"]
    fn the_real_display_changes_and_comes_back() {
        let primary = || crate::displays::list_displays().unwrap().remove(0);
        let before = primary();
        let guard = DisplayModeGuard::acquire(&before.id, 1024, 768).unwrap();
        assert!(guard.is_some());
        let during = primary();
        drop(guard);
        assert_ne!((during.width, during.height), (before.width, before.height));
        assert_eq!(primary(), before);
    }
}
