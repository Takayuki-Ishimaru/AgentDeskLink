use std::{
    collections::{BTreeSet, VecDeque},
    io::{self, BufRead},
    sync::atomic::{AtomicBool, Ordering},
};

const LINE_LIMIT: usize = 65_536;
const QUEUE_LIMIT: usize = 64;

struct Frame {
    bytes: Vec<u8>,
    oversized: bool,
}

/// Leave one byte of room for a CRLF delimiter. Drain oversized frames without
/// retaining their contents so the next frame still starts on a line boundary.
fn read_frame(input: &mut impl BufRead, stopping: &AtomicBool) -> io::Result<Option<Frame>> {
    let mut bytes = Vec::new();
    let mut oversized = false;
    let mut saw_newline = false;
    while !stopping.load(Ordering::Acquire) {
        let chunk = input.fill_buf()?;
        if chunk.is_empty() {
            break;
        }
        let newline = chunk.iter().position(|&byte| byte == b'\n');
        let payload = newline.unwrap_or(chunk.len());
        let keep = payload.min(LINE_LIMIT + 1 - bytes.len());
        bytes.extend_from_slice(&chunk[..keep]);
        oversized |= keep < payload;
        saw_newline = newline.is_some();
        input.consume(payload + usize::from(saw_newline));
        if saw_newline {
            break;
        }
    }
    if stopping.load(Ordering::Acquire) || (!saw_newline && bytes.is_empty()) {
        return Ok(None);
    }
    if saw_newline && !oversized && bytes.last() == Some(&b'\r') {
        bytes.pop();
    }
    oversized |= bytes.len() > LINE_LIMIT;
    bytes.truncate(LINE_LIMIT);
    Ok(Some(Frame { bytes, oversized }))
}

#[derive(Default)]
struct Identity {
    id: Option<Vec<u8>>,
    cancellation: bool,
}

struct Pending {
    frame: Frame,
    id: Option<Vec<u8>>,
    cancelled: bool,
}

#[derive(Default)]
struct Queue {
    pending: VecDeque<Pending>,
    pre_cancelled: BTreeSet<Vec<u8>>,
    active: Option<Vec<u8>>,
    active_cancelled: bool,
    eof: bool,
    overflow: bool,
}

impl Queue {
    fn enqueue(&mut self, frame: Frame, identity: Identity) {
        if identity.cancellation {
            if let Some(id) = identity.id {
                self.cancel(id);
                return;
            }
        }
        if self.pending.len() == QUEUE_LIMIT {
            self.mark_overflow();
            return;
        }
        let cancelled = identity
            .id
            .as_ref()
            .is_some_and(|id| self.pre_cancelled.remove(id));
        self.pending.push_back(Pending {
            frame,
            id: identity.id,
            cancelled,
        });
    }

    fn cancel(&mut self, id: Vec<u8>) {
        if self.active.as_ref() == Some(&id) {
            self.active_cancelled = true;
            return;
        }
        let mut found = false;
        for request in &mut self.pending {
            if request.id.as_ref() == Some(&id) {
                request.cancelled = true;
                found = true;
            }
        }
        if found || self.pre_cancelled.contains(&id) {
            return;
        }
        if self.pre_cancelled.len() == QUEUE_LIMIT {
            self.mark_overflow();
        } else {
            self.pre_cancelled.insert(id);
        }
    }

    fn mark_overflow(&mut self) {
        self.overflow = true;
        self.active_cancelled = true;
    }

    fn end_input(&mut self) {
        self.eof = true;
        self.active_cancelled = true;
    }

    fn finish_dispatch(&mut self) {
        self.active = None;
    }

    fn next(&mut self) -> Option<Frame> {
        if self.overflow {
            return None;
        }
        let request = self.pending.pop_front()?;
        self.active = request.id;
        self.active_cancelled = request.cancelled || self.eof;
        Some(request.frame)
    }
}

#[cfg(windows)]
pub(crate) use windows::{adl_uia_serve_requests, adl_uia_write_response};
#[cfg(windows)]
mod windows {
    use super::*;
    use std::{
        ffi::c_void,
        io::Write,
        os::windows::io::{AsRawHandle, RawHandle},
        slice,
        sync::{Arc, Condvar, Mutex},
        thread,
        time::Duration,
    };

    const REQUEST_ID_LIMIT: usize = 128;

    extern "system" {
        fn CancelSynchronousIo(thread: RawHandle) -> i32;
        fn GetStdHandle(kind: u32) -> RawHandle;
    }

    type Classify = unsafe extern "C" fn(*const u8, usize, *mut u8, usize, *mut usize) -> bool;
    type Dispatch = unsafe extern "C" fn(*mut c_void, *const u8, usize, bool) -> bool;
    type Cancel = unsafe extern "C" fn(*mut c_void, bool);

    struct CancelFlag {
        context: *mut c_void,
        set: Cancel,
    }

    // The native caller passes a C++ atomic with lifetime extending through
    // the reader join. Only its thread-safe setter may touch it here.
    unsafe impl Sync for CancelFlag {}
    unsafe impl Send for CancelFlag {}

    impl CancelFlag {
        fn set(&self, value: bool) {
            unsafe { (self.set)(self.context, value) }
        }
    }

    struct Reader {
        queue: Mutex<Queue>,
        changed: Condvar,
        stopping: AtomicBool,
        cancel: CancelFlag,
    }

    impl Reader {
        fn read(&self, classify: Classify) {
            let mut input = io::stdin().lock();
            while let Ok(Some(frame)) = read_frame(&mut input, &self.stopping) {
                let identity = identity(&frame, classify);
                let mut queue = self.queue.lock().expect("reader queue poisoned");
                queue.enqueue(frame, identity);
                self.cancel.set(queue.active_cancelled);
                self.changed.notify_one();
                if queue.overflow {
                    break;
                }
            }
            let mut queue = self.queue.lock().expect("reader queue poisoned");
            queue.end_input();
            self.cancel.set(true);
            self.changed.notify_one();
        }

        fn next(&self) -> Option<Frame> {
            let queue = self.queue.lock().expect("reader queue poisoned");
            let mut queue = self
                .changed
                .wait_while(queue, |queue| queue.pending.is_empty() && !queue.eof)
                .expect("reader queue poisoned");
            let frame = queue.next()?;
            self.cancel.set(queue.active_cancelled);
            Some(frame)
        }
    }

    fn identity(frame: &Frame, classify: Classify) -> Identity {
        if frame.oversized || frame.bytes.is_empty() {
            return Identity::default();
        }
        let mut bytes = [0_u8; REQUEST_ID_LIMIT];
        let mut length = 0;
        let cancellation = unsafe {
            classify(
                frame.bytes.as_ptr(),
                frame.bytes.len(),
                bytes.as_mut_ptr(),
                bytes.len(),
                &mut length,
            )
        };
        let id = bytes
            .get(..length)
            .filter(|id| !id.is_empty())
            .map(<[u8]>::to_vec);
        Identity {
            cancellation: cancellation && id.is_some(),
            id,
        }
    }

    /// # Safety
    /// `data` must refer to `length` readable bytes through return.
    #[no_mangle]
    pub unsafe extern "C" fn adl_uia_write_response(data: *const u8, length: usize) -> bool {
        const STD_OUTPUT_HANDLE: u32 = (-11_i32) as u32;
        let handle = unsafe { GetStdHandle(STD_OUTPUT_HANDLE) };
        if data.is_null() || handle.is_null() || handle as isize == -1 {
            return false;
        }
        let bytes = unsafe { slice::from_raw_parts(data, length) };
        let mut output = io::stdout().lock();
        output
            .write_all(bytes)
            .and_then(|()| output.write_all(b"\n"))
            .and_then(|()| output.flush())
            .is_ok()
    }

    /// Run the request pump on the caller's COM MTA thread. The classifier is
    /// stateless and runs on the reader thread. Dispatch owns all backend state.
    ///
    /// # Safety
    /// Both contexts and their callbacks remain valid through return. `set`
    /// must permit concurrent calls. The classifier must honor the ID output
    /// capacity. Callbacks must not unwind or retain pointers into input frames.
    #[no_mangle]
    pub unsafe extern "C" fn adl_uia_serve_requests(
        classify: Classify,
        dispatch: Dispatch,
        dispatch_context: *mut c_void,
        set: Cancel,
        cancel_context: *mut c_void,
    ) -> bool {
        let reader = Arc::new(Reader {
            queue: Mutex::new(Queue::default()),
            changed: Condvar::new(),
            stopping: AtomicBool::new(false),
            cancel: CancelFlag {
                context: cancel_context,
                set,
            },
        });
        let worker = Arc::clone(&reader);
        let Ok(worker) = thread::Builder::new()
            .name("adl-uia-stdin".into())
            .spawn(move || worker.read(classify))
        else {
            return false;
        };
        while let Some(frame) = reader.next() {
            let stop = unsafe {
                dispatch(
                    dispatch_context,
                    frame.bytes.as_ptr(),
                    frame.bytes.len(),
                    frame.oversized,
                )
            };
            reader
                .queue
                .lock()
                .expect("reader queue poisoned")
                .finish_dispatch();
            if stop {
                break;
            }
        }
        reader.stopping.store(true, Ordering::Release);
        // A single cancel could race a pending startup of the synchronous read.
        // Retry until the worker observes stopping and the borrowed flag is idle.
        while !worker.is_finished() {
            unsafe { CancelSynchronousIo(worker.as_raw_handle()) };
            thread::sleep(Duration::from_millis(5));
        }
        worker.join().is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn submit(queue: &mut Queue, id: &str, cancellation: bool) {
        queue.enqueue(
            Frame {
                bytes: id.as_bytes().to_vec(),
                oversized: false,
            },
            Identity {
                id: Some(id.as_bytes().to_vec()),
                cancellation,
            },
        );
    }

    #[test]
    fn drains_oversized_frame_and_accepts_exact_crlf_boundary() {
        let mut data = vec![b'a'; LINE_LIMIT];
        data.extend_from_slice(b"\r\n");
        data.extend(vec![b'b'; LINE_LIMIT + 100]);
        data.extend_from_slice(b"\r\n\nnext");
        let mut input = io::BufReader::with_capacity(7, data.as_slice());
        let stop = AtomicBool::new(false);
        let exact = read_frame(&mut input, &stop).unwrap().unwrap();
        assert_eq!(exact.bytes.len(), LINE_LIMIT);
        assert!(!exact.oversized);
        let over = read_frame(&mut input, &stop).unwrap().unwrap();
        assert_eq!(over.bytes.len(), LINE_LIMIT);
        assert!(over.oversized);
        assert!(read_frame(&mut input, &stop)
            .unwrap()
            .unwrap()
            .bytes
            .is_empty());
        assert_eq!(
            read_frame(&mut input, &stop).unwrap().unwrap().bytes,
            b"next"
        );
        assert!(read_frame(&mut input, &stop).unwrap().is_none());
    }

    #[test]
    fn cancellation_reaches_active_queued_and_future_requests_without_dispatch() {
        let mut queue = Queue::default();
        submit(&mut queue, "a", false);
        assert_eq!(queue.next().unwrap().bytes, b"a");
        assert!(!queue.active_cancelled);
        submit(&mut queue, "a", true);
        assert!(queue.active_cancelled);
        submit(&mut queue, "b", false);
        submit(&mut queue, "b", true);
        submit(&mut queue, "c", true);
        submit(&mut queue, "c", false);
        submit(&mut queue, "d", false);
        queue.finish_dispatch();
        assert_eq!(queue.next().unwrap().bytes, b"b");
        assert!(queue.active_cancelled);
        queue.finish_dispatch();
        assert_eq!(queue.next().unwrap().bytes, b"c");
        assert!(queue.active_cancelled);
        queue.finish_dispatch();
        assert_eq!(queue.next().unwrap().bytes, b"d");
        assert!(!queue.active_cancelled);
        assert!(queue.next().is_none());
    }

    #[test]
    fn eof_cancels_active_and_drains_queued_requests_in_order() {
        let mut queue = Queue::default();
        submit(&mut queue, "a", false);
        submit(&mut queue, "b", false);
        queue.next().unwrap();
        queue.end_input();
        assert!(queue.active_cancelled);
        queue.finish_dispatch();
        assert_eq!(queue.next().unwrap().bytes, b"b");
        assert!(queue.active_cancelled);
        assert!(queue.next().is_none());
    }

    #[test]
    fn overflow_of_either_queue_fails_closed() {
        for cancellation in [false, true] {
            let mut queue = Queue::default();
            submit(&mut queue, "active", false);
            queue.next().unwrap();
            for i in 0..QUEUE_LIMIT {
                submit(&mut queue, &i.to_string(), cancellation);
            }
            if cancellation {
                submit(&mut queue, "0", true);
            }
            assert!(!queue.overflow);
            submit(&mut queue, "overflow", cancellation);
            assert!(queue.active_cancelled);
            assert!(queue.next().is_none());
        }
    }
}
