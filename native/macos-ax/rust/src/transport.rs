use std::collections::VecDeque;
use std::io::{self, BufRead};
use std::ptr;
use std::slice;
use std::sync::Mutex;

const MAX_FRAME_BYTES: usize = 65_536;
const MAX_REQUESTS: usize = 64;

struct Request {
    data: Box<[u8]>,
    too_long: bool,
}

fn read_frame(reader: &mut impl BufRead) -> io::Result<Option<Request>> {
    let mut data = Vec::new();
    let mut too_long = false;
    loop {
        let chunk = reader.fill_buf()?;
        if chunk.is_empty() {
            // EOF does not publish an unfinished line.
            return Ok(None);
        }

        let newline = chunk.iter().position(|&byte| byte == b'\n');
        let length = newline.unwrap_or(chunk.len());
        let kept = length.min(MAX_FRAME_BYTES - data.len());
        data.extend_from_slice(&chunk[..kept]);
        too_long |= kept < length;
        reader.consume(length + usize::from(newline.is_some()));

        if newline.is_some() {
            return Ok(Some(Request {
                data: data.into_boxed_slice(),
                too_long,
            }));
        }
    }
}

#[repr(C)]
pub struct Frame {
    bytes: *mut u8,
    length: usize,
    present: bool,
    too_long: bool,
}

impl From<Option<Request>> for Frame {
    fn from(request: Option<Request>) -> Self {
        match request {
            Some(Request { data, too_long }) => {
                let length = data.len();
                let bytes = if length == 0 {
                    ptr::null_mut()
                } else {
                    Box::into_raw(data).cast::<u8>()
                };
                Self {
                    bytes,
                    length,
                    present: true,
                    too_long,
                }
            }
            None => Self {
                bytes: ptr::null_mut(),
                length: 0,
                present: false,
                too_long: false,
            },
        }
    }
}

#[no_mangle]
pub extern "C" fn adl_mac_read_stdin_frame() -> Frame {
    read_frame(&mut io::stdin().lock()).ok().flatten().into()
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_frame_release(frame: Frame) {
    if !frame.bytes.is_null() {
        // The caller consumes a descriptor returned by Rust exactly once.
        let data = ptr::slice_from_raw_parts_mut(frame.bytes, frame.length);
        drop(unsafe { Box::from_raw(data) });
    }
}

#[repr(C)]
pub struct Enqueue {
    accepted: bool,
    schedule: bool,
}

#[repr(C)]
pub struct Take {
    frame: Frame,
    closed: bool,
}

#[repr(C)]
pub struct Finish {
    more: bool,
    closed: bool,
}

#[derive(Default)]
struct QueueState {
    pending: VecDeque<Request>,
    active: bool,
    draining: bool,
    closed: bool,
}

impl QueueState {
    fn enqueue(&mut self, bytes: &[u8], too_long: bool) -> Enqueue {
        self.enqueue_owned(|| Request {
            data: bytes.into(),
            too_long,
        })
    }

    fn enqueue_owned(&mut self, request: impl FnOnce() -> Request) -> Enqueue {
        if self.closed || self.pending.len() + usize::from(self.active) >= MAX_REQUESTS {
            return Enqueue {
                accepted: false,
                schedule: false,
            };
        }
        self.pending.push_back(request());
        let schedule = !self.draining;
        self.draining = true;
        Enqueue {
            accepted: true,
            schedule,
        }
    }

    fn take_request(&mut self) -> Option<Request> {
        if self.active {
            return None;
        }
        let request = self.pending.pop_front();
        self.active = request.is_some();
        self.draining = self.active;
        request
    }

    fn take(&mut self) -> Take {
        let request = self.take_request();
        Take {
            frame: request.into(),
            closed: self.closed,
        }
    }

    fn finish(&mut self) -> Finish {
        self.active = false;
        let more = !self.pending.is_empty();
        self.draining = more;
        Finish {
            more,
            closed: self.closed,
        }
    }

    fn close(&mut self) -> bool {
        self.closed = true;
        let schedule = !self.draining;
        self.draining = true;
        schedule
    }
}

#[derive(Default)]
pub struct RequestQueue(Mutex<QueueState>);

#[cfg(any(target_os = "macos", test))]
#[derive(Debug, Eq, PartialEq)]
pub(crate) enum DispatchNext {
    Wait,
    More,
    Closed,
}

#[cfg(any(target_os = "macos", test))]
impl RequestQueue {
    pub(crate) fn read_from(
        &self,
        reader: &mut impl BufRead,
        mut consume: impl FnMut(&[u8]) -> bool,
        closed: impl FnOnce(),
        wake: impl Fn(),
    ) {
        while let Ok(Some(request)) = read_frame(reader) {
            if !request.too_long && consume(&request.data) {
                continue;
            }
            let status = self.0.lock().unwrap().enqueue_owned(|| request);
            if !status.accepted {
                break;
            }
            if status.schedule {
                wake();
            }
        }
        closed();
        let schedule = self.0.lock().unwrap().close();
        if schedule {
            wake();
        }
    }

    pub(crate) fn dispatch_one(&self, operate: impl FnOnce(&[u8], bool)) -> DispatchNext {
        let request = {
            let mut state = self.0.lock().unwrap();
            if state.active {
                // A native run-loop callback may pump a nested run loop.
                return DispatchNext::Wait;
            }
            let request = state.take_request();
            let Some(request) = request else {
                return if state.closed {
                    DispatchNext::Closed
                } else {
                    DispatchNext::Wait
                };
            };
            request
        };
        operate(&request.data, request.too_long);
        let state = self.0.lock().unwrap().finish();
        if state.more {
            DispatchNext::More
        } else if state.closed {
            DispatchNext::Closed
        } else {
            DispatchNext::Wait
        }
    }
}

#[no_mangle]
pub extern "C" fn adl_mac_queue_new() -> *mut RequestQueue {
    Box::into_raw(Box::new(RequestQueue::default()))
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_queue_free(queue: *mut RequestQueue) {
    // Swift releases the queue only after both users have dropped it.
    drop(unsafe { Box::from_raw(queue) });
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_queue_enqueue(
    queue: *const RequestQueue,
    bytes: *const u8,
    length: usize,
    too_long: bool,
) -> Enqueue {
    if length > MAX_FRAME_BYTES {
        return Enqueue {
            accepted: false,
            schedule: false,
        };
    }
    let bytes = if length == 0 {
        &[]
    } else {
        // Swift keeps the contiguous input alive for the duration of this call.
        unsafe { slice::from_raw_parts(bytes, length) }
    };
    unsafe { &*queue }
        .0
        .lock()
        .unwrap()
        .enqueue(bytes, too_long)
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_queue_take(queue: *const RequestQueue) -> Take {
    unsafe { &*queue }.0.lock().unwrap().take()
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_queue_finish(queue: *const RequestQueue) -> Finish {
    unsafe { &*queue }.0.lock().unwrap().finish()
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_queue_close(queue: *const RequestQueue) -> bool {
    unsafe { &*queue }.0.lock().unwrap().close()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::collections::HashSet;
    use std::io::Read;

    #[test]
    fn stdio_dispatch_consumes_control_messages_and_drains_after_eof_in_order() {
        let queue = RequestQueue::default();
        let closed = Cell::new(false);
        let wakes = Cell::new(0);
        let cancels = Cell::new(0);
        let mut bytes = b"one\ncancel\n\n".to_vec();
        bytes.extend(vec![b'x'; MAX_FRAME_BYTES + 1]);
        bytes.extend(b"\nunterminated");
        queue.read_from(
            &mut io::BufReader::with_capacity(40, bytes.as_slice()),
            |data| {
                if data == b"cancel" {
                    cancels.set(cancels.get() + 1);
                    true
                } else {
                    assert!(data.len() < MAX_FRAME_BYTES);
                    false
                }
            },
            || closed.set(true),
            || wakes.set(wakes.get() + 1),
        );
        assert!(closed.get());
        assert_eq!((cancels.get(), wakes.get()), (1, 1));
        assert_eq!(
            queue.dispatch_one(|data, long| {
                assert_eq!(data, b"one");
                assert!(!long);
                assert_eq!(
                    queue.dispatch_one(|_, _| panic!("reentrant dispatch")),
                    DispatchNext::Wait
                );
            }),
            DispatchNext::More
        );
        assert_eq!(
            queue.dispatch_one(|data, long| assert!(data.is_empty() && !long)),
            DispatchNext::More
        );
        assert_eq!(
            queue.dispatch_one(|data, long| assert!(data.len() == MAX_FRAME_BYTES && long)),
            DispatchNext::Closed
        );
        assert_eq!(
            queue.dispatch_one(|_, _| panic!("unpublished frame")),
            DispatchNext::Closed
        );
    }

    #[test]
    fn closing_a_running_dispatch_leaves_chained_work_for_the_outer_turn() {
        let queue = RequestQueue::default();
        let status = queue.dispatch_one(|_, _| panic!("unexpected initial request"));
        assert_eq!(status, DispatchNext::Wait);
        assert!(queue.0.lock().unwrap().enqueue(b"first", false).schedule);
        let first_status = queue.dispatch_one(|data, _| {
            assert_eq!(data, b"first");
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let mut reader: &[u8] = b"cancel\nsecond\n";
                    queue.read_from(
                        &mut reader,
                        |data| data == b"cancel",
                        || {},
                        || panic!("reader scheduled an active dispatcher"),
                    );
                });
            });
            assert_eq!(
                queue.dispatch_one(|_, _| panic!("reentrant second turn")),
                DispatchNext::Wait
            );
        });
        assert_eq!(first_status, DispatchNext::More);
        assert_eq!(
            queue.dispatch_one(|data, _| assert_eq!(data, b"second")),
            DispatchNext::Closed
        );
    }

    fn frame_data(frame: Frame) -> Option<(Vec<u8>, bool)> {
        let data = if !frame.present {
            None
        } else if frame.length == 0 {
            Some((Vec::new(), frame.too_long))
        } else {
            Some((
                unsafe { slice::from_raw_parts(frame.bytes, frame.length) }.to_vec(),
                frame.too_long,
            ))
        };
        unsafe { adl_mac_frame_release(frame) };
        data
    }

    #[test]
    fn framing_preserves_exact_lines_empty_lines_and_raw_bytes() {
        let mut reader = io::BufReader::with_capacity(2, &b"a\r\n\n\xff\nunterminated"[..]);
        for expected in [&b"a\r"[..], &b""[..], &b"\xff"[..]] {
            let frame = read_frame(&mut reader).unwrap().unwrap();
            assert_eq!(&*frame.data, expected);
            assert!(!frame.too_long);
        }
        assert!(read_frame(&mut reader).unwrap().is_none());
    }

    #[test]
    fn oversize_line_discards_only_excess_bytes_and_recovers_on_newline() {
        let mut input = vec![b'a'; MAX_FRAME_BYTES];
        input.push(b'\n');
        input.extend(vec![b'b'; MAX_FRAME_BYTES + 1]);
        input.extend(b"\nnext\n");
        let mut reader = io::BufReader::with_capacity(101, input.as_slice());
        let exact = read_frame(&mut reader).unwrap().unwrap();
        assert_eq!(&*exact.data, vec![b'a'; MAX_FRAME_BYTES]);
        assert!(!exact.too_long);
        let oversized = read_frame(&mut reader).unwrap().unwrap();
        assert_eq!(&*oversized.data, vec![b'b'; MAX_FRAME_BYTES]);
        assert!(oversized.too_long);
        let next = read_frame(&mut reader).unwrap().unwrap();
        assert_eq!(&*next.data, b"next");
        assert!(!next.too_long);
        assert!(read_frame(&mut reader).unwrap().is_none());
    }

    #[test]
    fn read_failure_never_returns_a_partial_frame() {
        let mut reader = io::BufReader::new((&b"partial"[..]).chain(FailingRead));
        assert_eq!(
            read_frame(&mut reader).err().unwrap().kind(),
            io::ErrorKind::Other
        );
    }

    struct FailingRead;

    impl Read for FailingRead {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::Other.into())
        }
    }

    #[test]
    fn queue_keeps_fifo_metadata_and_schedules_one_drainer() {
        let queue = adl_mac_queue_new();
        unsafe {
            let bytes = [7, 8];
            let first = adl_mac_queue_enqueue(queue, bytes.as_ptr(), bytes.len(), true);
            let second = adl_mac_queue_enqueue(queue, ptr::null(), 0, false);
            assert!(first.accepted && first.schedule && second.accepted && !second.schedule);
            let take = adl_mac_queue_take(queue);
            assert!(!take.closed);
            assert_eq!(frame_data(take.frame), Some((bytes.to_vec(), true)));
            assert!(frame_data(adl_mac_queue_take(queue).frame).is_none());
            assert!(adl_mac_queue_finish(queue).more);
            assert_eq!(
                frame_data(adl_mac_queue_take(queue).frame),
                Some((vec![], false))
            );
            assert!(!adl_mac_queue_finish(queue).more);
            assert!(adl_mac_queue_enqueue(queue, ptr::null(), 0, false).schedule);
            adl_mac_queue_free(queue);
        }
    }

    #[test]
    fn queue_counts_in_flight_request_in_budget_and_drains_on_close() {
        let mut queue = QueueState::default();
        for index in 0..MAX_REQUESTS as u8 {
            assert!(queue.enqueue(&[index], false).accepted);
        }
        assert!(!queue.enqueue(&[], false).accepted);
        assert_eq!(frame_data(queue.take().frame), Some((vec![0], false)));
        assert!(!queue.enqueue(&[], false).accepted);
        assert!(queue.finish().more);
        let last = queue.enqueue(&[64], false);
        assert!(last.accepted && !last.schedule);
        assert!(!queue.close());
        assert!(!queue.enqueue(&[], false).accepted);
        for index in 1..=MAX_REQUESTS as u8 {
            let next = queue.take();
            assert!(next.closed);
            assert_eq!(frame_data(next.frame), Some((vec![index], false)));
            let state = queue.finish();
            assert!(state.closed);
            assert_eq!(state.more, index < MAX_REQUESTS as u8);
        }
        let mut empty = QueueState::default();
        assert!(empty.close());
        let state = empty.take();
        assert!(state.closed);
        assert!(frame_data(state.frame).is_none());
    }

    #[test]
    fn concurrent_producers_accept_only_the_limit_and_one_schedules() {
        let queue = RequestQueue::default();
        let schedule_count = std::thread::scope(|scope| {
            let queue = &queue;
            let producers: Vec<_> = (0..128_u8)
                .map(|index| {
                    scope.spawn(move || queue.0.lock().unwrap().enqueue(&[index], false).schedule)
                })
                .collect();
            producers
                .into_iter()
                .map(|producer| producer.join().unwrap())
                .filter(|&schedule| schedule)
                .count()
        });
        assert_eq!(schedule_count, 1);
        let mut queue = queue.0.into_inner().unwrap();
        let mut received = HashSet::new();
        while let Some((bytes, _)) = frame_data(queue.take().frame) {
            assert!(received.insert(bytes));
            queue.finish();
        }
        assert_eq!(received.len(), MAX_REQUESTS);
    }
}
