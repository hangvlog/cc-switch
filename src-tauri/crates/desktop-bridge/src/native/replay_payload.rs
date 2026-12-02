//! The replay cursor and page budgets always use the original wire length.
use serde_json::Value;

pub(super) struct ReplayPayload {
    pub wire_len: usize,
    bytes: Box<[u8]>,
}

impl ReplayPayload {
    pub fn new(json: Vec<u8>, page_limit: usize) -> Self {
        let wire_len = json.len();
        let bytes = if wire_len > page_limit {
            // Such an event causes a cursor reset. Its body can never be returned.
            Box::default()
        } else {
            #[cfg(target_os = "macos")]
            if wire_len >= 256 {
                if let Some(bytes) = macos::compress(&json) {
                    return Self { wire_len, bytes };
                }
            }
            json.into_boxed_slice()
        };
        Self { wire_len, bytes }
    }

    pub fn decode(&self) -> Option<Value> {
        #[cfg(target_os = "macos")]
        if self.bytes.len() != self.wire_len {
            return macos::decode(&self.bytes, self.wire_len);
        }
        serde_json::from_slice(&self.bytes).ok()
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::{ffi::c_void, ptr};

    const COMPRESSION_LZ4: u32 = 0x100;

    #[link(name = "compression")]
    extern "C" {
        fn compression_encode_buffer(
            dst: *mut u8,
            dst_len: usize,
            src: *const u8,
            src_len: usize,
            scratch: *mut c_void,
            algorithm: u32,
        ) -> usize;
        fn compression_decode_buffer(
            dst: *mut u8,
            dst_len: usize,
            src: *const u8,
            src_len: usize,
            scratch: *mut c_void,
            algorithm: u32,
        ) -> usize;
    }

    pub(super) fn compress(src: &[u8]) -> Option<Box<[u8]>> {
        // Require a 25% saving. The system encoder returns zero if it cannot fit.
        let mut dst = vec![0; src.len() - src.len() / 4];
        let n = unsafe {
            compression_encode_buffer(
                dst.as_mut_ptr(),
                dst.len(),
                src.as_ptr(),
                src.len(),
                ptr::null_mut(),
                COMPRESSION_LZ4,
            )
        };
        if n == 0 {
            return None;
        }
        dst.truncate(n);
        Some(dst.into_boxed_slice())
    }

    pub(super) fn decode(src: &[u8], len: usize) -> Option<serde_json::Value> {
        let mut dst = vec![0; len];
        let n = unsafe {
            compression_decode_buffer(
                dst.as_mut_ptr(),
                len,
                src.as_ptr(),
                src.len(),
                ptr::null_mut(),
                COMPRESSION_LZ4,
            )
        };
        if n != len {
            return None;
        }
        serde_json::from_slice(&dst).ok()
    }
}
