//! WASAPI output devices, shared by loopback capture (`audio`) and the microphone (`mic`).
//! Split from upstream's `win/audio.rs` so it builds without Opus.

use std::ffi::c_void;
use windows::core::PCWSTR;
use windows::Win32::Devices::FunctionDiscovery::PKEY_Device_FriendlyName;
use windows::Win32::Media::Audio::{
    eConsole, eRender, IMMDevice, IMMDeviceEnumerator, MMDeviceEnumerator, DEVICE_STATE_ACTIVE,
    WAVEFORMATEX,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_ALL, COINIT_MULTITHREADED, STGM_READ,
};

pub const RATE: u32 = 48000;
const WAVE_FORMAT_PCM: u16 = 1;
const WAVE_FORMAT_IEEE_FLOAT: u16 = 3;

/// Starts COM on this thread (multithreaded apartment), once.
pub fn com_init() {
    let _ = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
}

fn enumerator() -> Result<IMMDeviceEnumerator, String> {
    unsafe { CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) }.map_err(|e| e.to_string())
}

/// Active output devices as (name, ID).
pub fn render_devices() -> Vec<(String, String)> {
    let mut out = Vec::new();
    let Ok(en) = enumerator() else {
        return out;
    };
    let Ok(list) = (unsafe { en.EnumAudioEndpoints(eRender, DEVICE_STATE_ACTIVE) }) else {
        return out;
    };
    for i in 0..unsafe { list.GetCount() }.unwrap_or(0) {
        let Ok(d) = (unsafe { list.Item(i) }) else {
            continue;
        };
        let name = unsafe { d.OpenPropertyStore(STGM_READ) }
            .and_then(|p| unsafe { p.GetValue(&PKEY_Device_FriendlyName) })
            .map(|v| v.to_string())
            .unwrap_or_default();
        if let Some(id) = device_id(&d) {
            out.push((name, id));
        }
    }
    out
}

fn device_id(d: &IMMDevice) -> Option<String> {
    unsafe {
        let p = d.GetId().ok()?;
        let s = p.to_string().ok();
        CoTaskMemFree(Some(p.0 as *const c_void));
        s
    }
}

/// The device with `id`, or the default output device.
pub fn device(id: Option<&str>) -> Result<IMMDevice, String> {
    let en = enumerator()?;
    unsafe {
        match id {
            Some(id) => {
                let w = super::wide(id);
                en.GetDevice(PCWSTR(w.as_ptr()))
            }
            None => en.GetDefaultAudioEndpoint(eRender, eConsole),
        }
    }
    .map_err(|e| e.to_string())
}

/// 16-bit or float PCM at 48 kHz; WASAPI converts from the device's own format.
pub fn wave_format(channels: u16, float: bool) -> WAVEFORMATEX {
    let bits = if float { 32 } else { 16 };
    let align = channels * bits / 8;
    WAVEFORMATEX {
        wFormatTag: if float {
            WAVE_FORMAT_IEEE_FLOAT
        } else {
            WAVE_FORMAT_PCM
        },
        nChannels: channels,
        nSamplesPerSec: RATE,
        nAvgBytesPerSec: RATE * align as u32,
        nBlockAlign: align,
        wBitsPerSample: bits,
        cbSize: 0,
    }
}
