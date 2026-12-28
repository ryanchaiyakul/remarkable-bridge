#![no_main]

use libfuzzer_sys::fuzz_target;
use rm_bridge_core::protocol::{
    classify_host_frame, FrameDecoder, HostFrame, PushResult, StrokeBatch, MAX_POINTS, MAX_STROKES,
};

fuzz_target!(|data: &[u8]| {
    // Use a small max frame size (4 KiB) so libFuzzer explores full frames rapidly.
    const BUF_SIZE: usize = 4096;
    let mut dec = FrameDecoder::new();
    let mut payload_buf = [0u8; BUF_SIZE];
    let mut batch = StrokeBatch::<MAX_STROKES, MAX_POINTS>::new_empty();

    let mut offset = 0usize;
    while offset < data.len() {
        // Vary chunk size deterministically from the stream itself to exercise arbitrary splits.
        let chunk_len = usize::from(data[offset] % 17) + 1;
        let end = (offset + chunk_len).min(data.len());
        let mut slice = &data[offset..end];

        while !slice.is_empty() {
            match dec.push(slice, &mut payload_buf, BUF_SIZE) {
                Ok(PushResult::NeedMore { consumed }) => {
                    assert!(consumed <= slice.len());
                    if consumed == 0 {
                        break;
                    }
                    slice = &slice[consumed..];
                }
                Ok(PushResult::FrameReady { consumed, header }) => {
                    assert!(consumed <= slice.len());
                    let payload_len = header.len as usize;
                    assert!(payload_len <= BUF_SIZE);
                    let payload = &payload_buf[..payload_len];
                    if let Ok(HostFrame::DrawStrokes { payload, .. }) =
                        classify_host_frame(header, payload)
                    {
                        let _ = batch.parse_from_payload(payload);
                    }
                    slice = &slice[consumed..];
                }
                Err(_) => {
                    // Fatal framing error: decoder resets cleanly; stop this stream.
                    return;
                }
            }
        }
        offset = end;
    }
});
