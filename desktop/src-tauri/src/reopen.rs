//! Shows the running app's window when tenby10 is started again on Windows.
//!
//! macOS tells a running app that its icon was clicked. Windows starts a second process
//! instead, which finds the lock taken (`run` in lib.rs). It signals the running copy
//! through a named event and exits. The event carries no data.

use std::path::Path;
use std::ptr::null_mut;
use winapi::um::handleapi::CloseHandle;
use winapi::um::synchapi::{CreateEventW, OpenEventW, SetEvent, WaitForSingleObject};
use winapi::um::winbase::{INFINITE, WAIT_OBJECT_0};
use winapi::um::winnt::{EVENT_MODIFY_STATE, HANDLE};
use winapi::um::winuser::{AllowSetForegroundWindow, ASFW_ANY};

/// The running copy's side. Lives as long as the process.
pub struct ReopenRequests(HANDLE);

// SAFETY: an event handle can be used from any thread.
unsafe impl Send for ReopenRequests {}

impl ReopenRequests {
    /// Call while holding the lock on `app_home`. A request made before the first
    /// [`wait`](Self::wait) is kept.
    pub fn listen(app_home: &Path) -> Option<Self> {
        let name = event_name(app_home);
        // SAFETY: `name` ends in a null and outlives the call.
        let event = unsafe { CreateEventW(null_mut(), 0, 0, name.as_ptr()) };
        (!event.is_null()).then_some(Self(event))
    }

    /// Blocks until another start asks for the window. False if waiting failed.
    pub fn wait(&self) -> bool {
        // SAFETY: the handle is open for the life of `self`.
        unsafe { WaitForSingleObject(self.0, INFINITE) == WAIT_OBJECT_0 }
    }
}

/// Asks the copy that holds the lock on `app_home` to show its window. False if none of
/// this user's running copies answers to that folder.
pub fn request_window(app_home: &Path) -> bool {
    let name = event_name(app_home);
    // SAFETY: `name` ends in a null and outlives the call, and the handle is closed once.
    unsafe {
        let event = OpenEventW(EVENT_MODIFY_STATE, 0, name.as_ptr());
        if event.is_null() {
            return false;
        }
        // Windows lets only the app the user just started take focus. Pass that on.
        AllowSetForegroundWindow(ASFW_ANY);
        let sent = SetEvent(event) != 0;
        CloseHandle(event);
        sent
    }
}

/// One name per data folder, like the lock, so a development build and the installed app
/// do not answer for each other. `Local\` keeps it within the signed-in session.
fn event_name(app_home: &Path) -> Vec<u16> {
    let folder = app_home.to_string_lossy().to_lowercase().replace('\\', "/");
    format!("Local\\tenby10-show-window-{folder}")
        .encode_utf16()
        .chain([0])
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_request_reaches_only_the_copy_using_the_same_folder() {
        let home = std::env::temp_dir().join(format!("tenby10-reopen-{}", std::process::id()));
        assert!(!request_window(&home), "nothing is running yet");

        let requests = ReopenRequests::listen(&home).expect("the event is created");
        assert!(!request_window(&home.join("other")));
        assert!(request_window(&home));
        assert!(requests.wait(), "a request made before the wait is kept");
    }
}
