//! The zstd frame-header parser that `build.rs` uses to refuse frames
//! browsers would reject (RFC 9659: at most an 8 MB window), checked
//! against frames whose window is known, and against every compressed
//! asset the build produced.

#[path = "../build-support/zstd_window.rs"]
mod zstd_window;

use zstd_window::{ZSTD_HTTP_MAX_WINDOW, zstd_window_size};

#[test]
fn a_streamed_level_22_frame_declares_128_mib_through_the_window_descriptor() {
    // Without a content size the frame cannot be single-segment, so it
    // must declare its window through the window descriptor.
    let mut encoder = zstd::stream::Encoder::new(Vec::new(), 22).expect("encoder");
    encoder.include_contentsize(false).expect("no content size");
    std::io::Write::write_all(&mut encoder, b"flight academy").expect("write");
    let frame = encoder.finish().expect("finish");
    assert_eq!(frame[4] & 0b0010_0000, 0, "not single-segment");
    assert_eq!(zstd_window_size(&frame), Some(128 * 1024 * 1024));
}

#[test]
fn a_one_shot_frame_of_300_bytes_uses_the_two_byte_size_field() {
    let input = vec![b'a'; 300];
    let frame = zstd::bulk::compress(&input, 22).expect("compress");
    assert_eq!(frame[4] >> 6, 1, "2-byte content size");
    assert_eq!(
        zstd_window_size(&frame),
        Some(300),
        "the field holds size - 256"
    );
}

#[test]
fn an_empty_one_shot_frame_has_a_one_byte_size_of_zero() {
    let frame = zstd::bulk::compress(&[], 22).expect("compress");
    assert_eq!(frame[4] >> 6, 0, "1-byte content size");
    assert_eq!(zstd_window_size(&frame), Some(0));
}

#[test]
fn larger_inputs_use_the_four_byte_size_field() {
    let input = vec![b'x'; 70_000];
    let frame = zstd::bulk::compress(&input, 3).expect("compress");
    assert_eq!(frame[4] >> 6, 2, "4-byte content size");
    assert_eq!(zstd_window_size(&frame), Some(70_000));
}

#[test]
fn bytes_that_are_not_a_zstd_frame_are_rejected() {
    assert_eq!(zstd_window_size(b"\x1f\x8b\x08\x00"), None, "gzip magic");
    assert_eq!(
        zstd_window_size(&[0x28, 0xB5, 0x2F]),
        None,
        "truncated magic"
    );
    assert_eq!(
        zstd_window_size(&[0x28, 0xB5, 0x2F, 0xFD]),
        None,
        "no descriptor"
    );
}

#[test]
fn every_built_asset_fits_an_http_window() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("static");
    let mut checked = 0;
    let mut stack = vec![dir];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir).expect("read static dir") {
            let path = entry.expect("entry").path();
            if path.is_dir() {
                stack.push(path);
            } else if path.extension().is_some_and(|e| e == "zst") {
                let frame = std::fs::read(&path).expect("read asset");
                let window = zstd_window_size(&frame)
                    .unwrap_or_else(|| panic!("{} is not a zstd frame", path.display()));
                assert!(
                    window <= ZSTD_HTTP_MAX_WINDOW,
                    "{} needs a {window} byte window",
                    path.display()
                );
                checked += 1;
            }
        }
    }
    assert!(checked > 0, "the build wrote no .zst assets");
}
