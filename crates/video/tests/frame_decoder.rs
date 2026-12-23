//! Decodes a tiny MP4 (one second of red, then one of blue) into frames with the system libmpv.
#![cfg(target_os = "linux")]

use std::time::{Duration, Instant};

use frame_video::{FrameDecoder, MpvLibrary, RgbaFrame};

const RED_THEN_BLUE: &[u8] = include_bytes!("fixtures/red_blue.mp4");

fn first_pixel(frame: &RgbaFrame) -> &[u8] {
    &frame.data[..4]
}

fn is_red(frame: &RgbaFrame) -> bool {
    matches!(first_pixel(frame), [200..=255, 0..=40, 0..=40, 255])
}

fn is_blue(frame: &RgbaFrame) -> bool {
    matches!(first_pixel(frame), [0..=40, 0..=40, 200..=255, 255])
}

#[test]
fn decodes_seeks_and_plays_an_in_memory_video() {
    if MpvLibrary::load(None).is_err() {
        eprintln!("skipped: libmpv is not installed");
        return;
    }
    let decoder = FrameDecoder::open(RED_THEN_BLUE, |w, h| (w / 2, h / 2)).expect("open");
    assert_eq!(decoder.natural_size(), (64, 32));
    let first = decoder.take_frame().expect("first frame");
    assert_eq!((first.width, first.height), (32, 16));
    assert!(is_red(&first), "{:?}", first_pixel(&first));
    assert!(decoder.take_frame().is_none(), "paused until requested");

    // 3.5 s is 1.5 s into the second loop.
    decoder.seek(3.5);
    let sought = decoder.take_frame().expect("frame after a seek");
    assert!(is_blue(&sought), "{:?}", first_pixel(&sought));
    decoder.recycle(sought);

    // Playing on from there loops back to red.
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        decoder.request();
        if decoder.take_frame().is_some_and(|frame| is_red(&frame)) {
            break;
        }
        assert!(Instant::now() < deadline, "the video did not loop");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn rejects_data_that_is_not_a_video() {
    assert!(FrameDecoder::open(b"not a video at all", |w, h| (w, h)).is_err());
}
