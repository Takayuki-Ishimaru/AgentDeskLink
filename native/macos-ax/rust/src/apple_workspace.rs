use block2::RcBlock;
use objc2::{
    msg_send,
    rc::Retained,
    runtime::{AnyClass, AnyObject, Bool},
};
use std::{ffi::c_void, ptr};

#[link(name = "AppKit", kind = "framework")]
extern "C" {}

type FinishLaunch = unsafe extern "C" fn(*mut c_void, *const c_void, *const c_void);
type ReleaseContext = unsafe extern "C" fn(*mut c_void);

struct LaunchContext {
    context: *mut c_void,
    finish: FinishLaunch,
    release: ReleaseContext,
}

impl LaunchContext {
    fn finish(&self, app: *const AnyObject, error: *const AnyObject) {
        // The Objective-C block owns the retained Swift context. The callback
        // borrows its application and error for the duration of the call.
        unsafe { (self.finish)(self.context, app.cast(), error.cast()) };
    }
}

impl Drop for LaunchContext {
    fn drop(&mut self) {
        unsafe { (self.release)(self.context) };
    }
}

fn launch_completion(state: LaunchContext) -> RcBlock<dyn Fn(*const AnyObject, *const AnyObject)> {
    RcBlock::new(move |app, error| state.finish(app, error))
}

fn shared_workspace() -> Option<Retained<AnyObject>> {
    let class = AnyClass::get(c"NSWorkspace")?;
    unsafe { msg_send![class, sharedWorkspace] }
}

#[no_mangle]
pub extern "C" fn adl_mac_appkit_running_applications() -> *mut c_void {
    let Some(workspace) = shared_workspace() else {
        return ptr::null_mut();
    };
    let applications: Option<Retained<AnyObject>> =
        unsafe { msg_send![&*workspace, runningApplications] };
    applications.map_or(ptr::null_mut(), |applications| {
        Retained::into_raw(applications).cast()
    })
}

#[no_mangle]
pub extern "C" fn adl_mac_appkit_frontmost_application() -> *mut c_void {
    let Some(workspace) = shared_workspace() else {
        return ptr::null_mut();
    };
    let application: Option<Retained<AnyObject>> =
        unsafe { msg_send![&*workspace, frontmostApplication] };
    application.map_or(ptr::null_mut(), |application| {
        Retained::into_raw(application).cast()
    })
}

#[no_mangle]
pub extern "C" fn adl_mac_appkit_running_application(pid: i32) -> *mut c_void {
    let Some(class) = AnyClass::get(c"NSRunningApplication") else {
        return ptr::null_mut();
    };
    let application: Option<Retained<AnyObject>> =
        unsafe { msg_send![class, runningApplicationWithProcessIdentifier: pid] };
    application.map_or(ptr::null_mut(), |application| {
        Retained::into_raw(application).cast()
    })
}

fn background_configuration() -> Option<Retained<AnyObject>> {
    let class = AnyClass::get(c"NSWorkspaceOpenConfiguration")?;
    let config: Option<Retained<AnyObject>> = unsafe { msg_send![class, configuration] };
    let config = config?;
    unsafe {
        let () = msg_send![&*config, setActivates: Bool::NO];
        let () = msg_send![&*config, setHides: Bool::YES];
        let () = msg_send![&*config, setHidesOthers: Bool::NO];
        let () = msg_send![&*config, setAddsToRecentItems: Bool::NO];
        let () = msg_send![&*config, setPromptsUserIfNeeded: Bool::NO];
        let () = msg_send![&*config, setCreatesNewApplicationInstance: Bool::YES];
        let () = msg_send![&*config, setAllowsRunningApplicationSubstitution: Bool::NO];
    }
    Some(config)
}

#[no_mangle]
pub extern "C" fn adl_mac_appkit_background_configuration() -> *mut c_void {
    background_configuration().map_or(ptr::null_mut(), |configuration| {
        Retained::into_raw(configuration).cast()
    })
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_appkit_launch(
    url: *const c_void,
    configuration: *const c_void,
    context: *mut c_void,
    finish: Option<FinishLaunch>,
    release: Option<ReleaseContext>,
) -> bool {
    let (Some(url), Some(configuration)) = (unsafe { url.cast::<AnyObject>().as_ref() }, unsafe {
        configuration.cast::<AnyObject>().as_ref()
    }) else {
        return false;
    };
    let (Some(finish), Some(release)) = (finish, release) else {
        return false;
    };
    if context.is_null() {
        return false;
    }
    let Some(workspace) = shared_workspace() else {
        return false;
    };

    // NSWorkspace copies the completion block for use on its concurrent queue.
    // Swift provides a retained, thread-safe context and the block releases it.
    let state = LaunchContext {
        context,
        finish,
        release,
    };
    let completion = launch_completion(state);
    unsafe {
        let () = msg_send![
            &*workspace,
            openApplicationAtURL: url,
            configuration: configuration,
            completionHandler: &*completion
        ];
    }
    true
}

#[no_mangle]
pub unsafe extern "C" fn adl_mac_appkit_terminate(application: *const c_void) -> bool {
    let Some(application) = (unsafe { application.cast::<AnyObject>().as_ref() }) else {
        return false;
    };
    let accepted: Bool = unsafe { msg_send![application, terminate] };
    accepted.as_bool()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    };

    struct Counters {
        finishes: AtomicUsize,
        releases: AtomicUsize,
    }

    unsafe extern "C" fn finish(context: *mut c_void, _: *const c_void, _: *const c_void) {
        unsafe { &*context.cast::<Counters>() }
            .finishes
            .fetch_add(1, Ordering::Relaxed);
    }

    unsafe extern "C" fn release(context: *mut c_void) {
        unsafe { Arc::from_raw(context.cast::<Counters>()) }
            .releases
            .fetch_add(1, Ordering::Relaxed);
    }

    #[test]
    fn copied_completion_owns_the_context_until_the_last_block_is_released() {
        let counters = Arc::new(Counters {
            finishes: AtomicUsize::new(0),
            releases: AtomicUsize::new(0),
        });
        let block = launch_completion(LaunchContext {
            context: Arc::into_raw(Arc::clone(&counters)).cast_mut().cast(),
            finish,
            release,
        });
        let asynchronous_copy = block.clone();
        drop(block);
        assert_eq!(counters.releases.load(Ordering::Relaxed), 0);
        asynchronous_copy.call((ptr::null(), ptr::null()));
        assert_eq!(counters.finishes.load(Ordering::Relaxed), 1);
        assert_eq!(counters.releases.load(Ordering::Relaxed), 0);
        drop(asynchronous_copy);
        assert_eq!(counters.releases.load(Ordering::Relaxed), 1);
    }
}
