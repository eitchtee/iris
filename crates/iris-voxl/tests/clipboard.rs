//! Uses the clipboard of a window station that nobody sees, so the one of whoever runs this stays
//! as it is. The whole process moves there, which is why this is not a unit test.
#![cfg(windows)]

use std::sync::mpsc;
use std::time::Duration;

use iris_proto::protocol::ClipboardContent::{self, ImagePng, Text};
use iris_voxl::clipboard::sync;
use iris_voxl::win::desktop::{read_clipboard, write_clipboard, ClipContent};
use windows::core::PCWSTR;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::System::StationsAndDesktops::{
    CreateWindowStationW, GetProcessWindowStation, GetUserObjectInformationW,
    SetProcessWindowStation, UOI_NAME,
};

#[test]
fn clipboard_goes_both_ways() {
    // Clipboards belong to window stations. WINSTA_ALL_ACCESS.
    let station = unsafe { CreateWindowStationW(PCWSTR::null(), 0, 0x37f, None) }.unwrap();
    unsafe { SetProcessWindowStation(station) }.unwrap();
    let mut name = [0u16; 8];
    let ours = unsafe {
        GetUserObjectInformationW(
            HANDLE(GetProcessWindowStation().unwrap().0),
            UOI_NAME,
            Some(name.as_mut_ptr().cast()),
            size_of_val(&name) as u32,
            None,
        )
    };
    // Any other name is longer than this buffer, or at least not that of the visible desktop.
    let visible = ours.is_ok() && String::from_utf16_lossy(&name).starts_with("WinSta0");
    assert!(!visible, "still on the clipboard of the user");

    let (sender, changes) = mpsc::channel::<ClipboardContent>();
    let clipboard = sync(move |c| sender.send(c).unwrap()).unwrap();
    let next = || changes.recv_timeout(Duration::from_secs(5)).unwrap();

    // Sent by a client: lands on the clipboard and is reported once.
    clipboard.send(Text("olá 🖥\r\nb".into())).unwrap();
    assert_eq!(next(), Text("olá 🖥\r\nb".into()));
    let Some(ClipContent::Text(text)) = read_clipboard() else {
        panic!("no text on the clipboard");
    };
    assert_eq!(text, "olá 🖥\r\nb");

    // Copied on this machine.
    assert!(write_clipboard(&ClipContent::Text("host".into())));
    assert_eq!(next(), Text("host".into()));

    let mut png = Vec::new();
    let mut encoder = png::Encoder::new(&mut png, 1, 1);
    encoder.set_color(png::ColorType::Rgba);
    let mut writer = encoder.write_header().unwrap();
    writer.write_image_data(&[1, 2, 3, 255]).unwrap();
    writer.finish().unwrap();
    clipboard.send(ImagePng(png.clone())).unwrap();
    assert_eq!(next(), ImagePng(png.clone()));
    let Some(ClipContent::Image(image)) = read_clipboard() else {
        panic!("no image on the clipboard");
    };
    assert_eq!(image[..png.len()], png, "Windows may round the size up");

    let echo = changes.recv_timeout(Duration::from_millis(700));
    assert!(echo.is_err(), "reported again: {echo:?}");
}
