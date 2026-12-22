//! Notices when Windows keeps typing and clicks from tenby10.
//!
//! Windows does not pass input in a program with higher rights, such as one that runs as
//! administrator, to the hooks of a process without them. A minute of work there reaches the
//! database with zero input. This module only detects that, so the app can say so: the one
//! signal left is the time of the last input, which shows neither what it was nor how much,
//! so no count is estimated and no score changes.

/// Whether the front program has higher rights than tenby10 and Windows had input within the
/// last minute. Ask only about a minute in which tenby10 counted none.
#[cfg(target_os = "windows")]
pub fn is_hidden_now() -> bool {
    hides_input(
        windows::own_level(),
        windows::front_level(),
        windows::idle_ms(),
    )
}

/// Other systems have no such rule.
#[cfg(not(target_os = "windows"))]
pub fn is_hidden_now() -> bool {
    false
}

/// The rule itself. An unreadable level says nothing, so it never raises the notice.
#[cfg(any(windows, test))]
fn hides_input(own: Option<u32>, front: Option<u32>, idle_ms: Option<u32>) -> bool {
    const MINUTE_MS: u32 = 60_000;
    matches!((own, front), (Some(own), Some(front)) if front > own)
        && idle_ms.is_some_and(|idle| idle < MINUTE_MS)
}

#[cfg(target_os = "windows")]
mod windows {
    use std::ptr::null_mut;
    use winapi::um::handleapi::CloseHandle;
    use winapi::um::processthreadsapi::{GetCurrentProcess, OpenProcess, OpenProcessToken};
    use winapi::um::securitybaseapi::{
        GetSidSubAuthority, GetSidSubAuthorityCount, GetTokenInformation,
    };
    use winapi::um::sysinfoapi::GetTickCount;
    use winapi::um::winnt::{
        HANDLE, PROCESS_QUERY_LIMITED_INFORMATION, TOKEN_MANDATORY_LABEL, TOKEN_QUERY,
        TokenIntegrityLevel,
    };
    use winapi::um::winuser::{
        GetForegroundWindow, GetLastInputInfo, GetWindowThreadProcessId, LASTINPUTINFO,
    };

    pub fn own_level() -> Option<u32> {
        // SAFETY: the returned pseudo-handle is always valid and is not closed.
        unsafe { integrity_level(GetCurrentProcess()) }
    }

    pub fn front_level() -> Option<u32> {
        // SAFETY: a null window yields process 0, which cannot be opened. The handle is
        // checked before use and closed once.
        unsafe {
            let mut process_id = 0;
            GetWindowThreadProcessId(GetForegroundWindow(), &mut process_id);
            let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, process_id);
            if process.is_null() {
                return None;
            }
            let level = integrity_level(process);
            CloseHandle(process);
            level
        }
    }

    /// Milliseconds since any keyboard or mouse input in this session.
    pub fn idle_ms() -> Option<u32> {
        let mut last = LASTINPUTINFO {
            cbSize: size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        // SAFETY: `last` is valid and states its own size. Both clocks wrap together.
        unsafe {
            (GetLastInputInfo(&mut last) != 0).then(|| GetTickCount().wrapping_sub(last.dwTime))
        }
    }

    /// The integrity level Windows compares: 0x2000 for a normal program, 0x3000 for one
    /// that runs as administrator.
    ///
    /// # Safety
    /// `process` must be an open handle with the right to query it.
    unsafe fn integrity_level(process: HANDLE) -> Option<u32> {
        // SAFETY: the buffer is aligned and larger than any integrity label, its size is
        // passed on, and the label is read only after Windows has filled it.
        unsafe {
            let mut token = null_mut();
            if OpenProcessToken(process, TOKEN_QUERY, &mut token) == 0 {
                return None;
            }
            let mut buffer = [0u64; 16];
            let mut size = size_of_val(&buffer) as u32;
            let read = GetTokenInformation(
                token,
                TokenIntegrityLevel,
                buffer.as_mut_ptr().cast(),
                size,
                &mut size,
            );
            CloseHandle(token);
            if read == 0 {
                return None;
            }
            let sid = (*buffer.as_ptr().cast::<TOKEN_MANDATORY_LABEL>()).Label.Sid;
            let last = (*GetSidSubAuthorityCount(sid)).checked_sub(1)?;
            Some(*GetSidSubAuthority(sid, u32::from(last)))
        }
    }

    #[cfg(test)]
    mod tests {
        /// The real calls answer with plausible values on the machine that runs the tests.
        #[test]
        fn windows_answers_for_this_process() {
            let level = super::own_level().expect("a process can read its own level");
            assert!((0x1000..=0x4000).contains(&level), "{level:#x}");
            assert!(super::idle_ms().is_some());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::hides_input;

    const NORMAL: Option<u32> = Some(0x2000);
    const ADMINISTRATOR: Option<u32> = Some(0x3000);

    #[test]
    fn only_a_program_with_higher_rights_hides_input() {
        assert!(hides_input(NORMAL, ADMINISTRATOR, Some(500)));
        assert!(!hides_input(NORMAL, NORMAL, Some(500)));
        assert!(!hides_input(ADMINISTRATOR, ADMINISTRATOR, Some(500)));
        assert!(!hides_input(ADMINISTRATOR, NORMAL, Some(500)));
    }

    #[test]
    fn nobody_at_the_keyboard_is_not_hidden_input() {
        assert!(!hides_input(NORMAL, ADMINISTRATOR, Some(60_000)));
    }

    #[test]
    fn an_unreadable_answer_raises_nothing() {
        assert!(!hides_input(NORMAL, None, Some(500)));
        assert!(!hides_input(None, ADMINISTRATOR, Some(500)));
        assert!(!hides_input(NORMAL, ADMINISTRATOR, None));
    }
}
