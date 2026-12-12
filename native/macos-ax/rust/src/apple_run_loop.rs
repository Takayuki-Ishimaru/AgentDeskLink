use crate::transport::{DispatchNext, RequestQueue};
use block2::{Block, RcBlock};
use std::{cell::Cell, ffi::c_void, io, ptr, sync::mpsc, thread, time::Duration};

type CfRef = *const c_void;
type CfMut = *mut c_void;
type FilterFrame = unsafe extern "C" fn(*const u8, usize) -> bool;
type DispatchFrame = unsafe extern "C" fn(CfMut, *const u8, usize, bool);
type ReaderClosed = unsafe extern "C" fn();

#[repr(C)]
struct SourceContext {
    version: isize,
    info: CfMut,
    retain: Option<unsafe extern "C" fn(CfRef) -> CfRef>,
    release: Option<unsafe extern "C" fn(CfRef)>,
    copy_description: Option<unsafe extern "C" fn(CfRef) -> CfRef>,
    equal: Option<unsafe extern "C" fn(CfRef, CfRef) -> u8>,
    hash: Option<unsafe extern "C" fn(CfRef) -> usize>,
    schedule: Option<unsafe extern "C" fn(CfMut, CfRef, CfRef)>,
    cancel: Option<unsafe extern "C" fn(CfMut, CfRef, CfRef)>,
    perform: Option<unsafe extern "C" fn(CfMut)>,
}

#[link(name = "CoreFoundation", kind = "framework")]
extern "C" {
    fn CFRetain(value: CfRef) -> CfRef;
    fn CFRelease(value: CfRef);
    fn CFRunLoopGetMain() -> CfRef;
    fn CFRunLoopGetCurrent() -> CfRef;
    fn CFRunLoopRun();
    fn CFRunLoopRunInMode(mode: CfRef, seconds: f64, return_after_source: u8) -> i32;
    fn CFRunLoopStop(run_loop: CfRef);
    fn CFRunLoopWakeUp(run_loop: CfRef);
    fn CFRunLoopPerformBlock(run_loop: CfRef, mode: CfRef, block: &Block<dyn Fn()>);
    fn CFRunLoopSourceCreate(allocator: CfRef, order: isize, context: *mut SourceContext) -> CfRef;
    fn CFRunLoopSourceSignal(source: CfRef);
    fn CFRunLoopSourceInvalidate(source: CfRef);
    fn CFRunLoopAddSource(run_loop: CfRef, source: CfRef, mode: CfRef);
    static kCFRunLoopDefaultMode: CfRef;
    static kCFRunLoopCommonModes: CfRef;
}

struct Owned(CfRef);

impl Drop for Owned {
    fn drop(&mut self) {
        unsafe { CFRelease(self.0) };
    }
}

impl Owned {
    fn stop_run_loop(&self) {
        unsafe { CFRunLoopStop(self.0) };
    }
}

#[no_mangle]
pub extern "C" fn adl_mac_run_loop_current() -> CfMut {
    let run_loop = unsafe { CFRunLoopGetCurrent() };
    if run_loop.is_null() {
        return ptr::null_mut();
    }
    unsafe { CFRetain(run_loop) }.cast_mut()
}

#[no_mangle]
pub extern "C" fn adl_mac_run_loop_run() {
    unsafe { CFRunLoopRun() };
}

#[no_mangle]
pub extern "C" fn adl_mac_run_loop_wait(seconds: f64) {
    if seconds.is_finite() && seconds >= 0.0 {
        unsafe { CFRunLoopRunInMode(kCFRunLoopDefaultMode, seconds, 0) };
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_run_loop_schedule_stop(run_loop: CfRef) {
    if run_loop.is_null() {
        return;
    }
    // The pending stop owns the loop until its block is executed or discarded.
    let held = Owned(unsafe { CFRetain(run_loop) });
    let stop = RcBlock::new(move || held.stop_run_loop());
    unsafe {
        CFRunLoopPerformBlock(run_loop, kCFRunLoopCommonModes, &stop);
        CFRunLoopWakeUp(run_loop);
    }
}

type LoopWorker = unsafe extern "C" fn(CfMut, *const LoopStartup);
type ReleaseWorker = unsafe extern "C" fn(CfMut);
pub struct LoopStartup(mpsc::SyncSender<()>);

struct Worker {
    context: CfMut,
    run: LoopWorker,
    release: ReleaseWorker,
}

// The caller supplies a retained, thread-safe context for the worker.
unsafe impl Send for Worker {}

impl Worker {
    fn run(&self, ready: mpsc::SyncSender<()>) {
        let startup = LoopStartup(ready);
        unsafe { (self.run)(self.context, &startup) };
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        unsafe { (self.release)(self.context) };
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_run_loop_start(
    context: CfMut,
    run: Option<LoopWorker>,
    release: Option<ReleaseWorker>,
    semantic: bool,
) -> bool {
    let (Some(run), Some(release)) = (run, release) else {
        return false;
    };
    let worker = Worker {
        context,
        run,
        release,
    };
    let (send, receive) = mpsc::sync_channel(1);
    let name = if semantic {
        "adl.semantic-input-observer"
    } else {
        "adl.physical-input-observer"
    };
    if thread::Builder::new()
        .name(name.into())
        .spawn(move || worker.run(send))
        .is_err()
    {
        return false;
    }
    receive.recv_timeout(Duration::from_secs(1)).is_ok()
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_run_loop_ready(startup: *const LoopStartup) {
    if let Some(startup) = unsafe { startup.as_ref() } {
        let _ = startup.0.try_send(());
    }
}

#[derive(Clone, Copy)]
struct SourceSignal {
    source: CfRef,
    run_loop: CfRef,
}

// The reader only signals and wakes these objects. They stay live on the main
// thread until the reader has joined. It never touches the dispatcher context.
unsafe impl Send for SourceSignal {}

impl SourceSignal {
    fn wake(self) {
        unsafe {
            CFRunLoopSourceSignal(self.source);
            CFRunLoopWakeUp(self.run_loop);
        }
    }
}

struct MainDispatch<'a> {
    queue: &'a RequestQueue,
    context: CfMut,
    handle: DispatchFrame,
    signal: Cell<Option<SourceSignal>>,
    finished: Cell<bool>,
}

unsafe extern "C" fn dispatch_source(info: CfMut) {
    let main = unsafe { &*info.cast::<MainDispatch<'_>>() };
    let Some(signal) = main.signal.get() else {
        return;
    };
    let status = main.queue.dispatch_one(|data, too_long| unsafe {
        (main.handle)(main.context, data.as_ptr(), data.len(), too_long);
    });
    match status {
        DispatchNext::Wait => {}
        DispatchNext::More => signal.wake(),
        DispatchNext::Closed => {
            main.finished.set(true);
            unsafe { CFRunLoopStop(signal.run_loop) };
        }
    }
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_run_stdio(
    context: CfMut,
    handle: Option<DispatchFrame>,
    filter: Option<FilterFrame>,
    reader_closed: Option<ReaderClosed>,
) -> bool {
    let (Some(handle), Some(filter), Some(reader_closed)) = (handle, filter, reader_closed) else {
        return false;
    };
    let run_loop = unsafe { CFRunLoopGetMain() };
    if run_loop.is_null() || run_loop != unsafe { CFRunLoopGetCurrent() } {
        return false;
    }

    let queue = RequestQueue::default();
    let main = MainDispatch {
        queue: &queue,
        context,
        handle,
        signal: Cell::new(None),
        finished: Cell::new(false),
    };
    let mut source_context = SourceContext {
        version: 0,
        info: ptr::from_ref(&main).cast_mut().cast(),
        retain: None,
        release: None,
        copy_description: None,
        equal: None,
        hash: None,
        schedule: None,
        cancel: None,
        perform: Some(dispatch_source),
    };
    let source = unsafe { CFRunLoopSourceCreate(ptr::null(), 0, &mut source_context) };
    if source.is_null() {
        return false;
    }
    let source = Owned(source);
    let signal = SourceSignal {
        source: source.0,
        run_loop,
    };
    main.signal.set(Some(signal));
    unsafe { CFRunLoopAddSource(run_loop, source.0, kCFRunLoopDefaultMode) };

    let finished = thread::scope(|scope| {
        let queue = &queue;
        let reader = thread::Builder::new()
            .name("adl.stdin".into())
            .spawn_scoped(scope, move || {
                queue.read_from(
                    &mut io::stdin().lock(),
                    |data| unsafe { filter(data.as_ptr(), data.len()) },
                    || unsafe { reader_closed() },
                    || signal.wake(),
                );
            });
        let Ok(reader) = reader else {
            return false;
        };

        while !main.finished.get() {
            unsafe { CFRunLoopRun() };
        }
        reader.join().is_ok()
    });

    // Source context points to main on this stack. Invalidate it before the
    // context goes away, after the reader can no longer signal the source.
    unsafe { CFRunLoopSourceInvalidate(source.0) };
    finished
}
