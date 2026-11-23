//! Reading the window a zstd frame needs from its header, shared by
//! `build.rs` (which refuses to ship a frame browsers would reject) and
//! the tests that check this parser against known frames.

/// The largest zstd window an HTTP client must accept (RFC 9659 §3).
pub const ZSTD_HTTP_MAX_WINDOW: u64 = 8 * 1024 * 1024;

/// The window a zstd frame needs to decode, read from its header (RFC 8878
/// §3.1.1.1). `None` when the bytes are not a zstd frame.
pub fn zstd_window_size(frame: &[u8]) -> Option<u64> {
    if frame.get(..4)? != [0x28, 0xB5, 0x2F, 0xFD] {
        return None;
    }
    let descriptor = *frame.get(4)?;
    let single_segment = descriptor & 0b0010_0000 != 0;
    if !single_segment {
        // Window_Descriptor: exponent in the top five bits, mantissa below.
        let wd = *frame.get(5)?;
        let base = 1u64 << (10 + u64::from(wd >> 3));
        return Some(base + (base / 8) * u64::from(wd & 0b111));
    }
    // A single-segment frame decodes within its content size, which follows
    // the descriptor (and the dictionary ID, if any).
    let dict_id_len = [0usize, 1, 2, 4][usize::from(descriptor & 0b11)];
    let size_len = [1usize, 2, 4, 8][usize::from(descriptor >> 6)];
    let start = 5 + dict_id_len;
    let field = frame.get(start..start + size_len)?;
    let mut size = 0u64;
    for (i, byte) in field.iter().enumerate() {
        size |= u64::from(*byte) << (8 * i);
    }
    if size_len == 2 {
        size += 256;
    }
    Some(size)
}
