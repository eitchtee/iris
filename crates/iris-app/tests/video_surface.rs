//! Shows video in a real window, with the GPU that draws it.
#![cfg(windows)]

use std::cell::{Cell, RefCell};
use std::rc::Rc;
use std::time::{Duration, Instant};

use gpui::{
    canvas, prelude::*, px, size, AnyWindowHandle, App, AsyncApp, Bounds, Context, Window,
    WindowBounds, WindowHandle, WindowOptions,
};
use iris_app::backends::decoder::factory;
use iris_app::integration::FrameReceiver;
use iris_app::video_surface::VideoFrameSurface;
use iris_proto::{frame::BinaryFrame, protocol::VideoCodec};
use iris_voxl::encoder_trait::{EncoderConfig, Frame, FrameFormat, Plane, VideoEncoder};
use iris_voxl::hw_encoder::MediaFoundationEncoder;

struct Video {
    surface: Option<VideoFrameSurface>,
    painting: Rc<RefCell<Duration>>,
}

impl Render for Video {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        let (surface, painting) = (self.surface.clone(), self.painting.clone());
        let paint = move |bounds, (), window: &mut Window, _: &mut App| {
            let began = Instant::now();
            if let Some(surface) = surface {
                surface.paint(bounds, window);
            }
            *painting.borrow_mut() += began.elapsed();
        };
        canvas(|_, _, _| (), paint).size_full()
    }
}

/// Blue on the left and red on the right, and the other way round every second time.
fn halves(width: usize, height: usize, swapped: bool) -> Vec<u8> {
    let pixel = |x| match (x < width / 2) != swapped {
        true => [255, 0, 0, 255],
        false => [0, 0, 255, 255],
    };
    let row: Vec<u8> = (0..width).flat_map(pixel).collect();
    row.repeat(height)
}

#[test]
#[ignore = "opens a window and needs a hardware encoder: use --release --nocapture to measure"]
fn windows_show_each_picture_without_reading_it_from_the_gpu() {
    const PICTURES: usize = 60;
    let (width, height) = (3840, 2160);
    let config = EncoderConfig {
        codec: VideoCodec::H264,
        width: width as u32,
        height: height as u32,
        fps: 60,
        max_kbps: 35_000,
        min_kbps: 500,
    };
    let mut encoder = MediaFoundationEncoder::new(&config, &FrameFormat::Bgra).unwrap();
    let packets = (0..PICTURES).map(|i| {
        let pixels = halves(width, height, i % 2 == 1);
        let planes = [Plane {
            data: &pixels,
            stride: width * 4,
        }];
        let frame = Frame {
            format: FrameFormat::Bgra,
            planes: &planes,
            timestamp_us: i as u64,
        };
        let packet = encoder.encode(&frame).unwrap().unwrap();
        BinaryFrame::Video {
            keyframe: packet.is_keyframe,
            codec: VideoCodec::H264,
            timestamp_us: i as u64,
            display_gen: 1,
            data: packet.data,
        }
    });
    let packets: Vec<_> = packets.collect();

    let finished = Rc::new(Cell::new(false));
    let done = finished.clone();
    gpui_platform::application().run(move |cx| {
        let painting = Rc::new(RefCell::new(Duration::ZERO));
        let bounds = Bounds::new(Default::default(), size(px(640.), px(360.)));
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(bounds)),
            focus: false,
            show: false,
            ..Default::default()
        };
        let video = Video {
            surface: None,
            painting: painting.clone(),
        };
        let window = cx.open_window(options, |_, cx| cx.new(|_| video));
        let run = async move |cx: &mut AsyncApp| {
            let window = window.await.unwrap();
            // Hidden windows only take their size when they are told again.
            let resized = window.update(cx, |_, window, _| window.resize(size(px(640.), px(361.))));
            resized.unwrap();
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
            cx.update(|cx| show(window, &packets, &painting, cx));
            done.set(true);
            cx.update(|cx| cx.quit());
        };
        cx.spawn(run).detach();
    });
    assert!(finished.get());
}

fn show(
    window: WindowHandle<Video>,
    packets: &[BinaryFrame],
    painting: &RefCell<Duration>,
    cx: &mut App,
) {
    for through_memory in [false, true] {
        painting.take();
        let mut decoder: Box<dyn FrameReceiver> = factory()().unwrap();
        let mut decoding = Duration::ZERO;
        for (i, packet) in packets.iter().enumerate() {
            let began = Instant::now();
            let picture = decoder.receive_surface(packet.clone()).unwrap().unwrap();
            decoding += began.elapsed();
            let mut surface = picture.surface;
            let shared = matches!(surface, VideoFrameSurface::Shared(_));
            assert!(shared, "read back, though one GPU does it all");
            if through_memory {
                let mut copy = surface.to_rgba().unwrap();
                copy.pixels_mut().for_each(|pixel| pixel.0.swap(0, 2));
                surface =
                    VideoFrameSurface::from_bgra(copy.width(), copy.height(), copy.into_raw())
                        .unwrap();
            }
            window
                .update(cx, |video, window, cx| {
                    if let Some(old) = video.surface.replace(surface) {
                        old.drop_in(Some(window), cx);
                    }
                    window.refresh();
                    cx.notify();
                })
                .unwrap();
            // Untyped, because drawing borrows the view.
            let shown = AnyWindowHandle::from(window)
                .update(cx, |_, window, cx| {
                    window.draw(cx).clear(cx);
                    window.render_to_image().unwrap()
                })
                .unwrap();
            let red_left = i % 2 == 1;
            for (x, red) in [
                (shown.width() / 4, red_left),
                (shown.width() * 3 / 4, !red_left),
            ] {
                let [r, _, b, _] = shown.get_pixel(x, shown.height() / 2).0;
                assert_eq!((r > 200, b > 200), (red, !red), "picture {i} at {x}");
            }
        }
        let ms = |time: Duration| time.as_secs_f64() * 1000.0 / packets.len() as f64;
        println!(
            "through memory: {through_memory}; decoding {:.2} ms, painting {:.2} ms",
            ms(decoding),
            ms(painting.take())
        );
    }
}
