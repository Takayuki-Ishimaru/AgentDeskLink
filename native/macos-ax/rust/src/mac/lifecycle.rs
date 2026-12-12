//! macOS host of the application lifecycle (NSWorkspace launch and quit).
use super::app::{self, RunningApp};
use super::{process_start, run};
use crate::apple_workspace::adl_mac_appkit_launch;
use crate::failure::{fail, Failure, Outcome};
use crate::lifecycle_core::{ApplicationControl, ApplicationLifecycle, LaunchFinish, LifecycleHost};
use objc2::{rc::Retained, runtime::AnyObject};
use std::ffi::c_void;

/// `NSRunningApplication` handed between the main thread and the launch queue.
#[derive(Clone)]
pub struct MacApp(RunningApp);

// NSRunningApplication is documented as safe to use from any thread; only
// immutable identity properties are read off the main thread.
unsafe impl Send for MacApp {}
unsafe impl Sync for MacApp {}

pub struct MacLifecycleHost;

struct LaunchContext {
    finish: LaunchFinish<MacApp>,
}

unsafe extern "C" fn finish_launch(context: *mut c_void, application: *const c_void, error: *const c_void) {
    if context.is_null() {
        return;
    }
    let context = unsafe { &*context.cast::<LaunchContext>() };
    // The application and error are borrowed for this call only.
    let app = unsafe { RunningApp::from_borrowed(application) }.map(MacApp);
    let failure = (!error.is_null()).then_some(fail("E_BACKEND_UNAVAILABLE"));
    (context.finish)(app, failure);
}

unsafe extern "C" fn release_launch(context: *mut c_void) {
    if !context.is_null() {
        drop(unsafe { Box::from_raw(context.cast::<LaunchContext>()) });
    }
}

/// Fixed launch policy: never activates, hides, prompts or substitutes.
pub fn background_configuration() -> Option<Retained<AnyObject>> {
    unsafe {
        Retained::from_raw(crate::apple_workspace::adl_mac_appkit_background_configuration().cast::<AnyObject>())
    }
}

impl LifecycleHost for MacLifecycleHost {
    type App = MacApp;

    fn running_applications(&self) -> Outcome<Vec<MacApp>> {
        Ok(app::running_applications()?.into_iter().map(MacApp).collect())
    }

    fn application(&self, pid: i32) -> Option<MacApp> {
        app::application(pid).map(MacApp)
    }

    fn frontmost_pid(&self) -> Option<i32> {
        app::frontmost_application().map(|app| app.pid())
    }

    fn process_start(&self, pid: i32) -> Option<String> {
        process_start(pid)
    }

    fn pid(&self, app: &MacApp) -> i32 {
        app.0.pid()
    }

    fn is_terminated(&self, app: &MacApp) -> bool {
        app.0.is_terminated()
    }

    fn bundle_identifier(&self, app: &MacApp) -> Option<String> {
        app.0.bundle_identifier()
    }

    fn executable_path(&self, app: &MacApp) -> Option<String> {
        app.0.executable_path()
    }

    fn bundle_identity(&self, bundle_path: &str) -> Option<(String, String)> {
        app::bundle_identity(bundle_path)
    }

    fn launch(&self, bundle_path: &str, finish: LaunchFinish<MacApp>) -> Outcome<()> {
        let configuration = background_configuration().ok_or(fail("E_BACKEND_UNAVAILABLE"))?;
        let url = app::file_url(bundle_path).ok_or(fail("E_BACKEND_UNAVAILABLE"))?;
        let context = Box::into_raw(Box::new(LaunchContext { finish })).cast::<c_void>();
        // On success the completion block owns the context and releases it.
        let submitted = unsafe {
            adl_mac_appkit_launch(
                std::ptr::from_ref(&*url).cast(),
                std::ptr::from_ref(&*configuration).cast(),
                context,
                Some(finish_launch),
                Some(release_launch),
            )
        };
        if !submitted {
            unsafe { release_launch(context) };
            return Err(Failure { code: "E_BACKEND_UNAVAILABLE", uncertain: false });
        }
        Ok(())
    }

    fn terminate(&self, app: &MacApp) -> bool {
        app.0.terminate()
    }

    fn no_edited_documents(&self, pid: i32) -> bool {
        super::ax::no_edited_documents(pid)
    }

    fn wait(&self, seconds: f64) {
        run::wait(seconds);
    }

    fn uptime(&self) -> f64 {
        crate::util::uptime()
    }

    fn unix_time(&self) -> f64 {
        crate::util::unix_time()
    }
}

pub fn new_control(app_id: &str, app_path: &str, enabled: bool) -> Box<dyn ApplicationControl> {
    Box::new(ApplicationLifecycle::new(MacLifecycleHost, app_id, app_path, enabled))
}

#[cfg(test)]
mod tests {
    use super::*;
    use objc2::{msg_send, runtime::Bool};

    // tests/lifecycle/main.swift: "background launch never activates, hides other
    // apps, prompts or accepts substitution"
    #[test]
    #[ignore = "needs AppKit on a real Mac"]
    fn background_launch_never_activates_hides_other_apps_prompts_or_accepts_substitution() {
        let config = background_configuration().expect("NSWorkspaceOpenConfiguration");
        let (activates, hides, hides_others, prompts, recents, new_instance, substitution): (
            Bool, Bool, Bool, Bool, Bool, Bool, Bool,
        ) = unsafe {
            (
                msg_send![&*config, activates],
                msg_send![&*config, hides],
                msg_send![&*config, hidesOthers],
                msg_send![&*config, promptsUserIfNeeded],
                msg_send![&*config, addsToRecentItems],
                msg_send![&*config, createsNewApplicationInstance],
                msg_send![&*config, allowsRunningApplicationSubstitution],
            )
        };
        assert!(!activates.as_bool() && hides.as_bool() && !hides_others.as_bool());
        assert!(!prompts.as_bool() && !recents.as_bool());
        assert!(new_instance.as_bool() && !substitution.as_bool());
        let arguments: Retained<AnyObject> = unsafe { msg_send![&*config, arguments] };
        let argument_count: usize = unsafe { msg_send![&*arguments, count] };
        let environment: Retained<AnyObject> = unsafe { msg_send![&*config, environment] };
        let environment_count: usize = unsafe { msg_send![&*environment, count] };
        assert_eq!((argument_count, environment_count), (0, 0));
    }

    #[test]
    #[ignore = "needs AppKit on a real Mac"]
    fn a_bare_executable_is_not_launchable_through_the_real_host() {
        let control = new_control("local.adl.never", "/bin/sh", true);
        let mut check = || Ok(());
        assert_eq!(control.request("launch", &mut check).unwrap_err().code, "E_POLICY_DENIED");
        let status = control.request("status", &mut check).unwrap();
        assert_eq!(status["managed"], false);
    }
}
