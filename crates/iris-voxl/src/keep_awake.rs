//! Keeps this computer and its displays from going to sleep.

use std::sync::{Arc, Weak};

use parking_lot::Mutex;

/// What all guards share. The system lets go once the last of them has dropped it.
static CURRENT: Mutex<Weak<os::Assertion>> = Mutex::new(Weak::new());

/// While at least one exists, the displays stay on.
pub struct KeepAwakeGuard {
    _assertion: Arc<os::Assertion>,
}

impl KeepAwakeGuard {
    /// Failures are only logged: a display that sleeps ends no session.
    pub fn acquire() -> Self {
        let mut current = CURRENT.lock();
        let assertion = current.upgrade().unwrap_or_else(|| {
            let new = Arc::new(os::Assertion::new());
            *current = Arc::downgrade(&new);
            new
        });
        Self {
            _assertion: assertion,
        }
    }

    /// How many exist in this process.
    pub fn count() -> usize {
        CURRENT.lock().strong_count()
    }
}

#[cfg(windows)]
mod os {
    use std::{
        sync::mpsc::{channel, Sender},
        thread,
    };

    use windows::Win32::System::Power::{
        SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED, ES_SYSTEM_REQUIRED,
    };

    /// Windows ties the request to the thread that made it, so it gets a thread of its own, which
    /// ends when this is dropped.
    pub struct Assertion {
        _release: Option<Sender<()>>,
    }

    impl Assertion {
        pub fn new() -> Self {
            let (release, released) = channel();
            let spawned = thread::Builder::new()
                .name("keep-awake".into())
                .spawn(move || {
                    let awake = ES_CONTINUOUS | ES_DISPLAY_REQUIRED | ES_SYSTEM_REQUIRED;
                    if unsafe { SetThreadExecutionState(awake) }.0 == 0 {
                        log::warn!("cannot keep the display awake");
                    }
                    // Nothing is ever sent.
                    let _ = released.recv();
                    unsafe { SetThreadExecutionState(ES_CONTINUOUS) };
                });
            if let Err(e) = &spawned {
                log::warn!("cannot keep the display awake: {e}");
            }
            Self {
                _release: spawned.is_ok().then_some(release),
            }
        }
    }
}

#[cfg(target_os = "macos")]
mod os {
    use objc2_core_foundation::CFString;

    use crate::mac::ffi::{
        kIOPMAssertionLevelOn, CFStringRef, IOPMAssertionCreateWithName, IOPMAssertionRelease,
    };

    pub struct Assertion(pub(super) Option<u32>);

    impl Assertion {
        pub fn new() -> Self {
            let kind = CFString::from_static_str("PreventUserIdleDisplaySleep");
            let reason = CFString::from_static_str("Iris remote session active");
            let mut id = 0;
            let r = unsafe {
                IOPMAssertionCreateWithName(
                    &*kind as *const _ as CFStringRef,
                    kIOPMAssertionLevelOn,
                    &*reason as *const _ as CFStringRef,
                    &mut id,
                )
            };
            if r != 0 {
                log::warn!("cannot keep the display awake: {r:#x}");
            }
            Self((r == 0).then_some(id))
        }
    }

    impl Drop for Assertion {
        fn drop(&mut self) {
            if let Some(id) = self.0 {
                unsafe { IOPMAssertionRelease(id) };
            }
        }
    }
}

#[cfg(not(any(windows, target_os = "macos")))]
mod os {
    pub struct Assertion;

    impl Assertion {
        pub fn new() -> Self {
            Self
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What the whole system is asked for, by any program.
    #[cfg(windows)]
    fn display_required() -> bool {
        use windows::Win32::System::Power::{
            CallNtPowerInformation, SystemExecutionState, ES_DISPLAY_REQUIRED,
        };
        let mut state = 0u32;
        let status = unsafe {
            CallNtPowerInformation(
                SystemExecutionState,
                None,
                0,
                Some((&raw mut state).cast()),
                size_of::<u32>() as u32,
            )
        };
        status.ok().unwrap();
        state & ES_DISPLAY_REQUIRED.0 != 0
    }

    // One test, because the guards of all tests in this process count.
    #[test]
    fn the_system_is_kept_awake_until_the_last_guard_is_gone() {
        assert_eq!(KeepAwakeGuard::count(), 0);
        let first = KeepAwakeGuard::acquire();
        let second = KeepAwakeGuard::acquire();
        assert_eq!(KeepAwakeGuard::count(), 2);
        assert!(Arc::ptr_eq(&first._assertion, &second._assertion));
        let assertion = Arc::downgrade(&first._assertion);
        drop(first);
        assert!(assertion.upgrade().is_some());

        // Its thread takes a moment.
        #[cfg(windows)]
        {
            let started = std::time::Instant::now();
            while !display_required() {
                assert!(started.elapsed().as_secs() < 5, "Windows was not asked");
                std::thread::sleep(std::time::Duration::from_millis(5));
            }
        }
        #[cfg(target_os = "macos")]
        assert!(second._assertion.0.is_some());

        drop(second);
        assert!(assertion.upgrade().is_none());
        assert_eq!(KeepAwakeGuard::count(), 0);
        let _again = KeepAwakeGuard::acquire();
        assert_eq!(KeepAwakeGuard::count(), 1);
    }
}
