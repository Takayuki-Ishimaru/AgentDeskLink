use std::{
    ffi::c_void,
    num::NonZeroU32,
    sync::{
        atomic::{AtomicBool, Ordering},
        Mutex,
    },
};

const EVENT_OBJECT_DESTROY: u32 = 0x8001;
const OBJID_WINDOW: i32 = 0;
const CHILDID_SELF: i32 = 0;

fn is_window_destroy(event: u32, window: usize, object: i32, child: i32) -> bool {
    event == EVENT_OBJECT_DESTROY && window != 0 && object == OBJID_WINDOW && child == CHILDID_SELF
}

#[repr(C)]
struct Point {
    x: i32,
    y: i32,
}

#[repr(C)]
pub(crate) struct Message {
    window: *mut c_void,
    message: u32,
    wparam: usize,
    lparam: isize,
    time: u32,
    point: Point,
}

#[derive(Default)]
pub(crate) struct Signal {
    stopping: AtomicBool,
    thread_id: Mutex<Option<NonZeroU32>>,
}

impl Signal {
    pub(crate) fn publish_queue(&self, id: u32) -> bool {
        let Some(id) = NonZeroU32::new(id) else {
            return false;
        };
        let mut thread = self
            .thread_id
            .lock()
            .expect("window monitor signal poisoned");
        if self.stopping() {
            return false;
        }
        *thread = Some(id);
        true
    }

    pub(crate) fn stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    pub(crate) fn stop(&self, wake: impl FnOnce(NonZeroU32)) {
        // Ordered with queue publication. If the owner cannot post a quit yet,
        // the new thread will see the stop before entering its message loop.
        self.stopping.store(true, Ordering::SeqCst);
        let mut thread = self
            .thread_id
            .lock()
            .expect("window monitor signal poisoned");
        if let Some(id) = thread.take() {
            // Keep the worker from retiring its ID while it is being used.
            wake(id);
        }
    }

    pub(crate) fn retire(&self) {
        let mut thread = self
            .thread_id
            .lock()
            .expect("window monitor signal poisoned");
        *thread = None;
    }
}

#[cfg(windows)]
pub(crate) mod windows {
    use super::*;
    use std::{
        cell::Cell,
        ptr,
        sync::{mpsc, Arc},
        thread,
        time::Duration,
    };

    pub(crate) const WM_QUIT: u32 = 0x0012;
    pub(crate) const WM_USER: u32 = 0x0400;
    pub(crate) const PM_NOREMOVE: u32 = 0;
    const WINEVENT_OUTOFCONTEXT: u32 = 0;
    const WINEVENT_SKIPOWNPROCESS: u32 = 2;

    type Handle = *mut c_void;
    type Event = unsafe extern "system" fn(Handle, u32, Handle, i32, i32, u32, u32);
    type Notify = unsafe extern "C" fn(*mut c_void, usize);

    extern "system" {
        pub(crate) fn GetCurrentThreadId() -> u32;
    }

    #[link(name = "user32")]
    extern "system" {
        pub(crate) fn PeekMessageW(
            msg: *mut Message,
            window: Handle,
            min: u32,
            max: u32,
            remove: u32,
        ) -> i32;
        pub(crate) fn GetMessageW(msg: *mut Message, window: Handle, min: u32, max: u32) -> i32;
        pub(crate) fn TranslateMessage(msg: *const Message) -> i32;
        pub(crate) fn DispatchMessageW(msg: *const Message) -> isize;
        pub(crate) fn PostThreadMessageW(
            id: u32,
            message: u32,
            wparam: usize,
            lparam: isize,
        ) -> i32;
        fn SetWinEventHook(
            minimum: u32,
            maximum: u32,
            module: Handle,
            event: Event,
            process: u32,
            thread: u32,
            flags: u32,
        ) -> Handle;
        fn UnhookWinEvent(hook: Handle) -> i32;
    }

    #[derive(Clone, Copy)]
    struct Callback {
        notify: Notify,
        context: *mut c_void,
    }

    // The foreign caller keeps the context valid and thread-safe until the
    // monitor's owner joins the hook thread. Rust never dereferences it.
    unsafe impl Send for Callback {}

    thread_local! {
        static ACTIVE: Cell<Option<Callback>> = const { Cell::new(None) };
    }

    unsafe extern "system" fn event(
        _hook: Handle,
        event: u32,
        window: Handle,
        object: i32,
        child: i32,
        _thread: u32,
        _time: u32,
    ) {
        if !is_window_destroy(event, window as usize, object, child) {
            return;
        }
        if let Ok(Some(callback)) = ACTIVE.try_with(Cell::get) {
            unsafe { (callback.notify)(callback.context, window as usize) };
        }
    }

    fn pump(signal: Arc<Signal>, callback: Callback, ready: mpsc::SyncSender<bool>) {
        // MSG holds only pointers and integers, so zero is valid for every field.
        let mut message: Message = unsafe { std::mem::zeroed() };
        unsafe { PeekMessageW(&mut message, ptr::null_mut(), WM_USER, WM_USER, PM_NOREMOVE) };
        if !signal.publish_queue(unsafe { GetCurrentThreadId() }) {
            return;
        }
        ACTIVE.with(|active| active.set(Some(callback)));
        let hook = unsafe {
            SetWinEventHook(
                EVENT_OBJECT_DESTROY,
                EVENT_OBJECT_DESTROY,
                ptr::null_mut(),
                event,
                0,
                0,
                WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
            )
        };
        let _ = ready.send(!hook.is_null());
        if !hook.is_null() {
            while !signal.stopping()
                && unsafe { GetMessageW(&mut message, ptr::null_mut(), 0, 0) } > 0
            {
                unsafe {
                    TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
            unsafe { UnhookWinEvent(hook) };
        }
        ACTIVE.with(|active| active.set(None));
        signal.retire();
    }

    struct Monitor {
        signal: Arc<Signal>,
        thread: thread::JoinHandle<()>,
    }

    impl Monitor {
        fn stop(self) {
            self.signal.stop(|thread| {
                unsafe { PostThreadMessageW(thread.get(), WM_QUIT, 0, 0) };
            });
            let _ = self.thread.join();
        }
    }

    /// # Safety
    /// The borrowed context and its callback are thread-safe and remain valid
    /// through stop. The callback must not unwind or stop the monitor itself.
    #[no_mangle]
    pub unsafe extern "C" fn adl_uia_window_monitor_start(
        notify: Notify,
        context: *mut c_void,
    ) -> *mut c_void {
        let signal = Arc::new(Signal::default());
        let worker_signal = Arc::clone(&signal);
        let callback = Callback { notify, context };
        let (ready, confirmed) = mpsc::sync_channel(1);
        let Ok(thread) = thread::Builder::new()
            .name("adl-uia-window".to_owned())
            .spawn(move || pump(worker_signal, callback, ready))
        else {
            return ptr::null_mut();
        };
        let monitor = Monitor { signal, thread };
        if matches!(confirmed.recv_timeout(Duration::from_secs(2)), Ok(true)) {
            Box::into_raw(Box::new(monitor)).cast()
        } else {
            monitor.stop();
            ptr::null_mut()
        }
    }

    /// # Safety
    /// Consume a single live monitor obtained from start. Null is a no-op.
    /// The calling thread must be distinct from the monitor callback thread.
    #[no_mangle]
    pub unsafe extern "C" fn adl_uia_window_monitor_stop(monitor: *mut c_void) {
        if !monitor.is_null() {
            let monitor = unsafe { Box::from_raw(monitor.cast::<Monitor>()) };
            monitor.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, thread, time::Duration};

    #[test]
    fn callback_matches_only_destroy_of_a_window_object() {
        assert!(is_window_destroy(
            EVENT_OBJECT_DESTROY,
            1,
            OBJID_WINDOW,
            CHILDID_SELF
        ));
        assert!(!is_window_destroy(0x8000, 1, OBJID_WINDOW, CHILDID_SELF));
        assert!(!is_window_destroy(
            EVENT_OBJECT_DESTROY,
            1,
            -4,
            CHILDID_SELF
        ));
        assert!(!is_window_destroy(EVENT_OBJECT_DESTROY, 1, OBJID_WINDOW, 1));
        assert!(!is_window_destroy(
            EVENT_OBJECT_DESTROY,
            0,
            OBJID_WINDOW,
            CHILDID_SELF
        ));
    }

    #[test]
    fn message_uses_the_windows_sdk_layout() {
        let word_size = std::mem::size_of::<usize>();
        assert_eq!(std::mem::align_of::<Message>(), word_size);
        assert_eq!(
            std::mem::size_of::<Message>(),
            if word_size == 8 { 48 } else { 28 }
        );
    }

    #[test]
    fn stop_before_queue_publication_prevents_the_message_wait() {
        let signal = Signal::default();
        thread::scope(|scope| {
            let (proceed, wait) = mpsc::sync_channel(1);
            let worker_signal = &signal;
            let worker = scope.spawn(move || {
                wait.recv_timeout(Duration::from_secs(2)).unwrap();
                worker_signal.publish_queue(1234)
            });
            signal.stop(|_| panic!("queue was not published"));
            proceed.send(()).unwrap();
            assert!(!worker.join().unwrap());
        });
    }

    #[test]
    fn stop_after_queue_publication_finds_the_thread_to_wake() {
        let signal = Signal::default();
        assert!(signal.publish_queue(1234));
        let mut id = None;
        signal.stop(|thread| id = Some(thread.get()));
        assert_eq!(id, Some(1234));
        assert!(signal.stopping());
    }

    #[test]
    fn stop_never_posts_to_a_retired_thread_id() {
        let signal = Signal::default();
        assert!(signal.publish_queue(1234));
        signal.retire();
        signal.stop(|_| panic!("thread had retired"));
    }
}
