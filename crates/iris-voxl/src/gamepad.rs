//! Virtual gamepads for remote controllers.

pub use iris_proto::frame::{GamepadState, MAX_GAMEPADS};

/// How fast a game wants the motors of a gamepad to run from now on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RumbleEvent {
    pub index: u8,
    /// The heavy motor.
    pub low_freq: u16,
    /// The light motor.
    pub high_freq: u16,
}

/// The virtual gamepads of one session. Dropping it unplugs them.
pub trait GamepadInjector: Send {
    /// Sets what is held on a gamepad. The first call for an index below [`MAX_GAMEPADS`] plugs that
    /// gamepad in, which can take a while.
    fn update(&mut self, index: u8, state: GamepadState) -> Result<(), String>;

    /// Lets go of everything. The gamepads stay plugged in.
    fn release_all(&mut self);
}

/// Whether [`create_gamepad_injector`] can work now.
pub fn gamepad_available() -> bool {
    #[cfg(windows)]
    return vigem_client::Client::connect().is_ok();
    #[cfg(not(windows))]
    false
}

/// `on_rumble` is called on another thread whenever the motors change, and must return quickly.
pub fn create_gamepad_injector(
    on_rumble: Box<dyn Fn(RumbleEvent) + Send + Sync>,
) -> Result<Box<dyn GamepadInjector>, String> {
    #[cfg(windows)]
    return Ok(Box::new(vigem::VigemInjector::new(on_rumble)?));
    #[cfg(not(windows))]
    {
        drop(on_rumble);
        Err("virtual gamepad requires Windows with ViGEmBus".into())
    }
}

#[cfg(windows)]
mod vigem {
    use std::{
        pin::pin,
        sync::{
            atomic::{AtomicBool, Ordering::Relaxed},
            Arc,
        },
        thread::{self, JoinHandle},
        time::{Duration, Instant},
    };

    use vigem_client::{Client, TargetId, XButtons, XGamepad, XRequestNotification, Xbox360Wired};

    use super::{GamepadInjector, GamepadState, RumbleEvent, MAX_GAMEPADS};

    /// How often to look for a change of the motors.
    const RUMBLE_TICK: Duration = Duration::from_millis(8);

    const READY_TIMEOUT: Duration = Duration::from_secs(2);
    /// Windows takes a report about every 4 ms.
    const REPORT_TIMEOUT: Duration = Duration::from_millis(50);

    type OnRumble = Arc<dyn Fn(RumbleEvent) + Send + Sync>;

    pub struct VigemInjector {
        client: Arc<Client>,
        on_rumble: OnRumble,
        slots: [Slot; MAX_GAMEPADS as usize],
    }

    #[derive(Default)]
    enum Slot {
        #[default]
        Empty,
        Plugged(Plugged),
        /// Not tried again, because the driver can take long to say no.
        Failed(String),
    }

    struct Plugged {
        /// Unplugs itself when dropped.
        target: Xbox360Wired<Arc<Client>>,
        stop: Arc<AtomicBool>,
        rumble: Option<JoinHandle<()>>,
    }

    impl VigemInjector {
        pub fn new(on_rumble: Box<dyn Fn(RumbleEvent) + Send + Sync>) -> Result<Self, String> {
            let client = Client::connect().map_err(|e| format!("cannot reach ViGEmBus: {e}"))?;
            Ok(Self {
                client: Arc::new(client),
                on_rumble: on_rumble.into(),
                slots: Default::default(),
            })
        }
    }

    impl GamepadInjector for VigemInjector {
        fn update(&mut self, index: u8, state: GamepadState) -> Result<(), String> {
            let slot = self
                .slots
                .get_mut(usize::from(index))
                .ok_or("no such gamepad")?;
            if let Slot::Empty = slot {
                *slot = match Plugged::new(self.client.clone(), index, self.on_rumble.clone()) {
                    Ok(plugged) => Slot::Plugged(plugged),
                    Err(e) => {
                        log::warn!("cannot plug in virtual gamepad {index}: {e}");
                        Slot::Failed(e.to_string())
                    }
                };
            }
            match slot {
                Slot::Plugged(plugged) => {
                    submit(&mut plugged.target, &report(state), REPORT_TIMEOUT)
                        .map_err(|e| e.to_string())
                }
                Slot::Failed(e) => Err(e.clone()),
                Slot::Empty => unreachable!("plugged in above"),
            }
        }

        fn release_all(&mut self) {
            for slot in &mut self.slots {
                if let Slot::Plugged(plugged) = slot {
                    let nothing = XGamepad::default();
                    if let Err(e) = submit(&mut plugged.target, &nothing, REPORT_TIMEOUT) {
                        log::warn!("cannot release a virtual gamepad: {e}");
                    }
                }
            }
        }
    }

    /// The driver refuses a report until Windows has taken the one before, and doesn't keep it.
    fn submit(
        target: &mut Xbox360Wired<Arc<Client>>,
        report: &XGamepad,
        limit: Duration,
    ) -> Result<(), vigem_client::Error> {
        let started = Instant::now();
        while let Err(e) = target.update(report) {
            if started.elapsed() > limit {
                return Err(e);
            }
            thread::sleep(Duration::from_millis(1));
        }
        Ok(())
    }

    impl Plugged {
        fn new(
            client: Arc<Client>,
            index: u8,
            on_rumble: OnRumble,
        ) -> Result<Self, vigem_client::Error> {
            let mut target = Xbox360Wired::new(client, TargetId::XBOX360_WIRED);
            target.plugin()?;
            target.wait_ready()?;
            submit(&mut target, &XGamepad::default(), READY_TIMEOUT)?;
            let request = target.request_notification()?;
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = stop.clone();
            let rumble = thread::spawn(move || watch_rumble(request, index, &stopped, &*on_rumble));
            Ok(Self {
                target,
                stop,
                rumble: Some(rumble),
            })
        }
    }

    impl Drop for Plugged {
        fn drop(&mut self) {
            self.stop.store(true, Relaxed);
            if let Some(rumble) = self.rumble.take() {
                let _ = rumble.join();
            }
        }
    }

    /// The crate's own thread waits without a limit, which can hang if the gamepad is unplugged
    /// between two requests.
    fn watch_rumble(
        request: XRequestNotification,
        index: u8,
        stop: &AtomicBool,
        on_rumble: &dyn Fn(RumbleEvent),
    ) {
        // The driver writes to it.
        let mut request = pin!(request);
        let mut last = (0, 0);
        request.as_mut().request();
        while !stop.load(Relaxed) {
            match request.as_mut().poll(false) {
                Ok(None) => thread::sleep(RUMBLE_TICK),
                Ok(Some(motors)) => {
                    let motors = (motors.large_motor, motors.small_motor);
                    // Games repeat themselves.
                    if motors != last {
                        last = motors;
                        on_rumble(RumbleEvent {
                            index,
                            low_freq: u16::from(motors.0) * 257,
                            high_freq: u16::from(motors.1) * 257,
                        });
                    }
                    request.as_mut().request();
                }
                Err(_) => return,
            }
        }
    }

    fn report(state: GamepadState) -> XGamepad {
        XGamepad {
            buttons: XButtons(state.buttons),
            left_trigger: state.left_trigger,
            right_trigger: state.right_trigger,
            thumb_lx: state.lx,
            thumb_ly: state.ly,
            thumb_rx: state.rx,
            thumb_ry: state.ry,
        }
    }
}

#[cfg(all(test, windows))]
mod tests {
    use std::{
        sync::mpsc,
        thread,
        time::{Duration, Instant},
    };

    use iris_proto::frame::gamepad_buttons;
    use windows::Win32::UI::Input::XboxController::{
        XInputGetState, XInputSetState, XINPUT_GAMEPAD, XINPUT_STATE, XINPUT_VIBRATION,
    };

    use super::*;

    fn read(user: u32) -> Option<XINPUT_GAMEPAD> {
        let mut state = XINPUT_STATE::default();
        (unsafe { XInputGetState(user, &mut state) } == 0).then_some(state.Gamepad)
    }

    fn wait_for<T>(mut look: impl FnMut() -> Option<T>) -> T {
        let started = Instant::now();
        loop {
            if let Some(found) = look() {
                return found;
            }
            assert!(started.elapsed() < Duration::from_secs(10), "timed out");
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Reads the gamepad back the way games do.
    #[test]
    #[ignore = "needs ViGEmBus, and plugs in a gamepad"]
    fn games_see_the_gamepad_until_it_is_dropped() {
        assert!(gamepad_available());
        let (sender, rumbles) = mpsc::channel();
        let mut injector = create_gamepad_injector(Box::new(move |rumble| {
            let _ = sender.send(rumble);
        }))
        .unwrap();
        let state = GamepadState {
            buttons: gamepad_buttons::Y | gamepad_buttons::DPAD_LEFT,
            left_trigger: 7,
            right_trigger: 255,
            lx: -32768,
            ly: 32767,
            rx: 1234,
            ry: -4321,
        };
        injector.update(2, state).unwrap();
        assert!(injector.update(MAX_GAMEPADS, state).is_err());

        let user = wait_for(|| {
            (0..4).find(|user| {
                read(*user).is_some_and(|pad| {
                    let seen = GamepadState {
                        buttons: pad.wButtons.0,
                        left_trigger: pad.bLeftTrigger,
                        right_trigger: pad.bRightTrigger,
                        lx: pad.sThumbLX,
                        ly: pad.sThumbLY,
                        rx: pad.sThumbRX,
                        ry: pad.sThumbRY,
                    };
                    seen == state
                })
            })
        });

        // Right after one another, faster than Windows takes them.
        for buttons in [gamepad_buttons::A, 0, gamepad_buttons::B] {
            injector
                .update(2, GamepadState { buttons, ..state })
                .unwrap();
        }
        wait_for(|| read(user).filter(|pad| pad.wButtons.0 == gamepad_buttons::B));

        for (low, high) in [(0xFF00, 0x8000), (0, 0)] {
            let speed = XINPUT_VIBRATION {
                wLeftMotorSpeed: low,
                wRightMotorSpeed: high,
            };
            assert_eq!(unsafe { XInputSetState(user, &speed) }, 0);
            let expected = RumbleEvent {
                index: 2,
                low_freq: (low >> 8) * 257,
                high_freq: (high >> 8) * 257,
            };
            let limit = Duration::from_secs(5);
            assert_eq!(rumbles.recv_timeout(limit), Ok(expected));
        }

        injector.release_all();
        wait_for(|| read(user).filter(|pad| pad.wButtons.0 == 0 && pad.sThumbLY == 0));
        drop(injector);
        wait_for(|| read(user).is_none().then_some(()));
    }
}
