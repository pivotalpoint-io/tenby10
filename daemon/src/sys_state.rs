#[cfg(target_os = "macos")]
pub fn is_locked_or_asleep() -> bool {
    use std::panic;

    // Use catch_unwind to provide defensive programming against unexpected panics in unsafe code
    let result = panic::catch_unwind(|| {
        #[link(name = "CoreGraphics", kind = "framework")]
        unsafe extern "C" {
            fn CGSessionCopyCurrentDictionary() -> *mut std::ffi::c_void;
            fn CGMainDisplayID() -> u32;
            fn CGDisplayIsAsleep(display: u32) -> u32;
        }

        #[link(name = "CoreFoundation", kind = "framework")]
        unsafe extern "C" {
            fn CFDictionaryGetValue(
                dict: *mut std::ffi::c_void,
                key: *mut std::ffi::c_void,
            ) -> *mut std::ffi::c_void;
            fn CFStringCreateWithCString(
                alloc: *mut std::ffi::c_void,
                c_str: *const i8,
                encoding: u32,
            ) -> *mut std::ffi::c_void;
            fn CFBooleanGetValue(boolean: *mut std::ffi::c_void) -> bool;
            fn CFRelease(cf: *mut std::ffi::c_void);
        }

        unsafe {
            // 1. Check Display Sleep State
            let display_id = CGMainDisplayID();
            if CGDisplayIsAsleep(display_id) != 0 {
                return true;
            }

            // 2. Check Session Lock State
            let dict = CGSessionCopyCurrentDictionary();
            if dict.is_null() {
                // Defensive: No UI session dict usually means locked/asleep or login screen
                return true;
            }

            let key_str = std::ffi::CString::new("CGSSessionScreenIsLocked").unwrap_or_default();
            if key_str.as_bytes().is_empty() {
                CFRelease(dict);
                return false; // Fallback safely
            }

            // 0x08000100 is kCFStringEncodingUTF8
            let key = CFStringCreateWithCString(std::ptr::null_mut(), key_str.as_ptr(), 0x08000100);

            if key.is_null() {
                CFRelease(dict);
                return false;
            }

            let mut is_locked = false;
            let val = CFDictionaryGetValue(dict, key);
            if !val.is_null() {
                is_locked = CFBooleanGetValue(val);
            }

            CFRelease(key);
            CFRelease(dict);

            is_locked
        }
    });

    // Fallback gracefully to `false` if any panic occurs in the FFI boundary
    result.unwrap_or(false)
}

/// Asks Windows whether this session is locked. The front window cannot answer that: while
/// the sign-in screen is up, Windows gives other processes no front window at all.
#[cfg(target_os = "windows")]
pub fn is_locked_or_asleep() -> bool {
    // No answer counts as unlocked, as on macOS.
    session_flags() == Some(WTS_SESSIONSTATE_LOCK)
}

// From wtsapi32.h. The `winapi` crate declares none of these.
#[cfg(target_os = "windows")]
const WTS_SESSIONSTATE_LOCK: i32 = 0;

/// The lock flag Windows keeps for the session this process runs in: 0 locked, 1 unlocked,
/// -1 unknown.
#[cfg(target_os = "windows")]
fn session_flags() -> Option<i32> {
    use std::ffi::c_void;

    const WTS_CURRENT_SESSION: u32 = u32::MAX;
    const WTS_SESSION_INFO_EX: i32 = 25;

    /// The start of `WTSINFOEXW`; the names and times after the flag are not read.
    #[repr(C)]
    struct SessionInfo {
        level: u32,
        /// The rest is 8-byte aligned, for the timestamps further on.
        _padding: u32,
        _session_id: u32,
        _connect_state: i32,
        session_flags: i32,
    }

    #[link(name = "wtsapi32")]
    unsafe extern "system" {
        fn WTSQuerySessionInformationW(
            server: *mut c_void,
            session_id: u32,
            info_class: i32,
            buffer: *mut *mut c_void,
            bytes: *mut u32,
        ) -> i32;
        fn WTSFreeMemory(memory: *mut c_void);
    }

    let mut buffer = std::ptr::null_mut();
    let mut bytes = 0;
    // SAFETY: a null server is this computer, and both out-pointers are valid. On success
    // Windows owns a buffer of `bytes` bytes, read only when it is long enough and freed once.
    unsafe {
        if WTSQuerySessionInformationW(
            std::ptr::null_mut(),
            WTS_CURRENT_SESSION,
            WTS_SESSION_INFO_EX,
            &mut buffer,
            &mut bytes,
        ) == 0
            || buffer.is_null()
        {
            return None;
        }
        let flags = if bytes as usize >= size_of::<SessionInfo>() {
            let info = buffer.cast::<SessionInfo>().read_unaligned();
            (info.level == 1).then_some(info.session_flags)
        } else {
            None
        };
        WTSFreeMemory(buffer);
        flags
    }
}

#[cfg(not(any(target_os = "macos", target_os = "windows")))]
pub fn is_locked_or_asleep() -> bool {
    // Linux/Other fallback
    false
}

#[cfg(all(test, target_os = "windows"))]
mod tests {
    use super::*;

    /// Tests run in a signed-in, unlocked session. Any other value here means the answer is
    /// read from the wrong place in the buffer.
    #[test]
    fn windows_reports_an_unlocked_session() {
        assert_eq!(session_flags(), Some(1));
        assert!(!is_locked_or_asleep());
    }
}
