//! Keeps the app's background work going at full speed while its window is behind others,
//! minimized or hidden.
//!
//! macOS "App Nap" slows the timers and network of apps whose windows can't be seen, which
//! lets the connections to contacts lapse: shared folders stop, and members show as offline.
//! Windows can likewise throttle background processes. The app opts out of both while it runs,
//! but still lets the computer go to sleep.

/// Hold this while the app runs; dropping it gives the system its say back.
pub struct Awake {
    #[cfg(target_os = "macos")]
    _activity:
        objc2::rc::Retained<objc2::runtime::ProtocolObject<dyn objc2_foundation::NSObjectProtocol>>,
}

#[cfg(target_os = "macos")]
impl Drop for Awake {
    fn drop(&mut self) {
        // SAFETY: the activity is the one `beginActivityWithOptions` returned.
        unsafe { objc2_foundation::NSProcessInfo::processInfo().endActivity(&self._activity) };
    }
}

pub fn keep_awake() -> Awake {
    #[cfg(target_os = "macos")]
    {
        use objc2_foundation::{NSActivityOptions, NSProcessInfo, NSString};
        let activity = NSProcessInfo::processInfo().beginActivityWithOptions_reason(
            NSActivityOptions::UserInitiatedAllowingIdleSystemSleep,
            &NSString::from_str("Keeping shared folders and transfers going"),
        );
        Awake {
            _activity: activity,
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            PROCESS_POWER_THROTTLING_EXECUTION_SPEED,
            PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION, PROCESS_POWER_THROTTLING_STATE,
            ProcessPowerThrottling, SetProcessInformation,
        };
        // Opt out: the controlled throttles are listed in ControlMask and turned off in StateMask.
        let state = PROCESS_POWER_THROTTLING_STATE {
            Version: PROCESS_POWER_THROTTLING_CURRENT_VERSION,
            ControlMask: PROCESS_POWER_THROTTLING_EXECUTION_SPEED
                | PROCESS_POWER_THROTTLING_IGNORE_TIMER_RESOLUTION,
            StateMask: 0,
        };
        // SAFETY: a valid pointer to a struct of the size given; failure (older Windows) is fine.
        unsafe {
            SetProcessInformation(
                GetCurrentProcess(),
                ProcessPowerThrottling,
                (&raw const state).cast(),
                size_of::<PROCESS_POWER_THROTTLING_STATE>() as u32,
            );
        }
        Awake {}
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    Awake {}
}
