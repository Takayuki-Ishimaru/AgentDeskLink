use std::ffi::c_char;
use std::io::{self, Write};
use std::slice;

const MAX_RESPONSE_BYTES: usize = 65_536;
const MAX_CAPTURE_RESPONSE_BYTES: usize = 12 * 1024 * 1024;

fn write_response(
    output: &mut impl Write,
    response: &[u8],
    request_id: &[u8],
    capture: bool,
) -> io::Result<()> {
    let max_bytes = if capture {
        MAX_CAPTURE_RESPONSE_BYTES
    } else {
        MAX_RESPONSE_BYTES
    };
    if response.len() > max_bytes {
        let mut error = br#"{"ok":false,"request_id":""#.to_vec();
        for &byte in request_id {
            match byte {
                b'"' => error.extend_from_slice(br#"\""#),
                b'\\' => error.extend_from_slice(br"\\"),
                0..=0x1f => write!(error, "\\u{byte:04x}")?,
                _ => error.push(byte),
            }
        }
        error.extend_from_slice(br#"","error":{"code":"E_RESOURCE_LIMIT"}}"#);
        output.write_all(&error)?;
    } else {
        output.write_all(response)?;
    }
    output.write_all(b"\n")?;
    output.flush()
}

unsafe fn bytes<'a>(pointer: *const u8, length: usize) -> &'a [u8] {
    if length == 0 {
        &[]
    } else {
        // Swift keeps the input buffers alive for this synchronous call.
        unsafe { slice::from_raw_parts(pointer, length) }
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_write_jsonl_response(
    response: *const u8,
    length: usize,
    request_id: *const c_char,
    request_id_length: usize,
    capture: bool,
) -> bool {
    let response = unsafe { bytes(response, length) };
    let request_id = unsafe { bytes(request_id.cast(), request_id_length) };
    write_response(&mut io::stdout().lock(), response, request_id, capture).is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn semantic_response_at_the_bound_is_kept_and_overflow_has_the_same_error_shape() {
        let mut response = vec![b'a'; MAX_RESPONSE_BYTES];
        let mut output = Vec::new();
        write_response(&mut output, &response, b"unused", false).unwrap();
        assert_eq!(&output[..MAX_RESPONSE_BYTES], &response);
        assert_eq!(&output[MAX_RESPONSE_BYTES..], b"\n");

        response.push(b'a');
        output.clear();
        let request_id = "r_\"\\\r\n\0\t🧪";
        write_response(&mut output, &response, request_id.as_bytes(), false).unwrap();
        assert_eq!(
            output,
            concat!(
                r#"{"ok":false,"request_id":"r_\"\\\u000d\u000a\u0000\u0009🧪","error":{"code":"E_RESOURCE_LIMIT"}}"#,
                "\n"
            )
            .as_bytes()
        );
    }

    #[test]
    fn capture_response_uses_its_separate_bound() {
        let response = vec![b'a'; MAX_CAPTURE_RESPONSE_BYTES + 1];
        let mut exact = Vec::new();
        write_response(
            &mut exact,
            &response[..MAX_CAPTURE_RESPONSE_BYTES],
            b"capture",
            true,
        )
        .unwrap();
        assert_eq!(
            &exact[..MAX_CAPTURE_RESPONSE_BYTES],
            &response[..MAX_CAPTURE_RESPONSE_BYTES]
        );
        assert_eq!(&exact[MAX_CAPTURE_RESPONSE_BYTES..], b"\n");

        exact.clear();
        write_response(&mut exact, &response, b"capture", true).unwrap();
        assert_eq!(
            exact,
            b"{\"ok\":false,\"request_id\":\"capture\",\"error\":{\"code\":\"E_RESOURCE_LIMIT\"}}\n"
        );
    }

    #[test]
    fn plain_envelopes_keep_their_bytes_and_each_line_is_flushed() {
        #[derive(Default)]
        struct Output {
            bytes: Vec<u8>,
            flushes: usize,
        }
        impl Write for Output {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                let length = bytes.len().min(2);
                self.bytes.extend_from_slice(&bytes[..length]);
                Ok(length)
            }

            fn flush(&mut self) -> io::Result<()> {
                self.flushes += 1;
                Ok(())
            }
        }

        let mut output = Output::default();
        let plain = br#"{"released_input":false}"#;
        let envelope = br#"{"error":{"code":"E_INVALID_ARGUMENT"},"may_have_executed":false,"ok":false,"request_id":""}"#;
        for response in [plain.as_slice(), envelope.as_slice(), b""] {
            write_response(&mut output, response, b"not echoed", false).unwrap();
        }
        let expected = [plain.as_slice(), b"\n", envelope.as_slice(), b"\n\n"].concat();
        assert_eq!(output.bytes, expected);
        assert_eq!(output.flushes, 3);
    }

    #[test]
    fn flushing_failure_is_returned_to_swift() {
        struct BrokenOutput;
        impl Write for BrokenOutput {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
        }
        let error = write_response(&mut BrokenOutput, b"{}", b"", false).unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }
}
