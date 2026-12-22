//! Moves the app data out of the folder earlier Windows builds used (#241).
//!
//! Those builds kept it in `\tmp\.tenby10` on the current drive. It now lives in the
//! user's own profile (see [`crate::env::get_app_home`]). On the first start after an
//! update, [`crate::env::prepare_app_home`] brings the existing data over.
//!
//! Four rules shape the code:
//!
//! - **Copy, then delete.** A file moved within a drive keeps the permissions it had. A
//!   new file takes those of its folder, and the profile's permissions are the point.
//! - **Nothing is lost.** The copy is finished under a temporary name and only then put
//!   in place. Until that moment the old folder is untouched, and any failure means the
//!   app keeps using it for this run and tries again on the next start.
//! - **Nothing is overwritten.** A folder already in the profile is left as it is.
//! - **Only this account's files.** `\tmp` is shared by everyone who uses the computer,
//!   so files owned by another account are neither taken nor deleted.
//!
//! The logic is plain file handling and is tested on every platform. Only the callers in
//! `env.rs` are Windows-only.

use std::fs::{self, File, TryLockError};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

const DATABASE: &str = "tenby10.db";
const LOCK: &str = "tenby10.lock";

/// How long to wait for something else to let go of a folder: another copy of the app, or a
/// virus scanner reading the files just written.
const TRIES: u32 = 10;
const WAIT: Duration = Duration::from_millis(if cfg!(test) { 5 } else { 300 });

#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    /// There was nothing to bring over.
    Nothing,
    /// The data is in the new folder.
    Moved,
    /// The data is still in the old folder, so this run has to use it from there.
    StillInOld,
}

/// Brings this account's data from `old` to `new`. `is_mine` says whether a file belongs
/// to the account the app runs under.
pub fn move_app_data(old: &Path, new: &Path, is_mine: &dyn Fn(&Path) -> bool) -> Outcome {
    // An earlier move that could not delete everything left it under this name.
    let done_with = with_suffix(old, ".moved");
    delete_own_files(&done_with, is_mine);

    let has_data = || is_own_file(&old.join(DATABASE), is_mine);
    if !has_data() {
        return Outcome::Nothing;
    }
    // `remove_dir` only ever removes an empty folder.
    if new.exists() && fs::remove_dir(new).is_err() {
        eprintln!(
            "[Data folder] Using {new:?}. Older data is still in {old:?} and was not merged."
        );
        return Outcome::Nothing;
    }

    // Held while copying, so an older version that is still running keeps its data, and
    // two starts at once cannot both move it.
    let mut lock = try_lock(old);
    for _ in 1..TRIES {
        if lock.is_some() {
            break;
        }
        std::thread::sleep(WAIT);
        if !has_data() {
            return Outcome::Nothing; // the other start finished the move
        }
        lock = try_lock(old);
    }
    let Some(lock) = lock else {
        eprintln!("[Data folder] {old:?} is in use, so the data stays there for now.");
        return Outcome::StillInOld;
    };

    let staged = with_suffix(new, ".moving");
    let _ = fs::remove_dir_all(&staged); // from a move that was cut short
    if let Err(err) = copy_own_files(old, &staged, is_mine).and_then(|()| rename(&staged, new)) {
        eprintln!(
            "[Data folder] Could not move {old:?} to {new:?}, so the data stays there for now: {err}"
        );
        let _ = fs::remove_dir_all(&staged);
        return Outcome::StillInOld;
    }

    // Renamed first: if deleting is cut short, what is left can't be taken for live data.
    drop(lock);
    let renamed = rename(old, &done_with).is_ok();
    let remaining = if renamed { &done_with } else { old };
    delete_own_files(remaining, is_mine);
    if remaining.exists() {
        eprintln!(
            "[Data folder] Moved to {new:?}, but some files could not be removed from {remaining:?}."
        );
    } else {
        println!("[Data folder] Moved from {old:?} to {new:?}.");
    }
    Outcome::Moved
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// Renames a folder. Windows refuses while anything has a file in it open, so this waits.
fn rename(from: &Path, to: &Path) -> io::Result<()> {
    for _ in 1..TRIES {
        if fs::rename(from, to).is_ok() {
            return Ok(());
        }
        std::thread::sleep(WAIT);
    }
    fs::rename(from, to)
}

/// A regular file, not a link to one, that belongs to this account.
fn is_own_file(path: &Path, is_mine: &dyn Fn(&Path) -> bool) -> bool {
    fs::symlink_metadata(path).is_ok_and(|meta| meta.is_file()) && is_mine(path)
}

/// The lock the desktop app holds while it runs, or `None` if something holds it.
fn try_lock(folder: &Path) -> Option<File> {
    let file = File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(folder.join(LOCK))
        .ok()?;
    match file.try_lock() {
        Ok(()) => Some(file),
        Err(TryLockError::WouldBlock | TryLockError::Error(_)) => None,
    }
}

/// Copies every file this account owns, and makes sure it reached the disk, because the
/// original is deleted next. The app keeps no folders in there.
fn copy_own_files(from: &Path, to: &Path, is_mine: &dyn Fn(&Path) -> bool) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let source = entry.path();
        if entry.file_name() == LOCK {
            continue;
        }
        if !is_own_file(&source, is_mine) {
            eprintln!("[Data folder] Left {source:?} where it is: not a file of this account.");
            continue;
        }
        let mut target = File::create_new(to.join(entry.file_name()))?;
        let copied = io::copy(&mut File::open(&source)?, &mut target)?;
        target.sync_all()?;
        if copied != fs::metadata(&source)?.len() {
            return Err(io::Error::other(format!(
                "{source:?} changed while it was copied"
            )));
        }
    }
    Ok(())
}

/// Deletes this account's files in `folder`, then the folder if that emptied it. A
/// `screenshots` folder can only be from a version that still made them
/// ([`crate::env::purge_legacy_screenshots`]), so it goes too.
fn delete_own_files(folder: &Path, is_mine: &dyn Fn(&Path) -> bool) {
    let Ok(entries) = fs::read_dir(folder) else {
        return;
    };
    for path in entries.flatten().map(|entry| entry.path()) {
        if is_own_file(&path, is_mine) {
            let _ = fs::remove_file(&path);
        } else if path.ends_with("screenshots") && is_mine(&path) {
            let _ = fs::remove_dir_all(&path);
        }
    }
    let _ = fs::remove_dir(folder);
}

/// Where earlier builds can have put the folder called `name`. Their path named no drive,
/// so it was on the current one, which for an installed app is normally the system drive.
#[cfg(windows)]
pub fn old_folders(name: &str) -> Vec<PathBuf> {
    let mut folders = Vec::new();
    if let Ok(path) = std::path::absolute(Path::new("/tmp").join(name)) {
        folders.push(path);
    }
    if let Some(mut drive) = std::env::var_os("SystemDrive") {
        drive.push("\\tmp");
        let path = PathBuf::from(drive).join(name);
        if !folders.contains(&path) {
            folders.push(path);
        }
    }
    folders
}

/// Whether `path` belongs to the account the app runs under. Windows gives what an
/// administrator creates in an elevated process to the Administrators group, so that
/// counts for members of the group, elevated now or not.
#[cfg(windows)]
pub fn owned_by_this_account(path: &Path) -> bool {
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::null_mut;
    use winapi::shared::winerror::ERROR_SUCCESS;
    use winapi::um::accctrl::SE_FILE_OBJECT;
    use winapi::um::aclapi::GetNamedSecurityInfoW;
    use winapi::um::securitybaseapi::{EqualSid, IsWellKnownSid};
    use winapi::um::winbase::LocalFree;
    use winapi::um::winnt::{
        OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID, TOKEN_GROUPS, TOKEN_USER,
        TokenGroups, TokenUser, WinBuiltinAdministratorsSid,
    };

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut owner: PSID = null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: `wide` is NUL-terminated and outlives the call. On success `owner` points
    // into `descriptor`, which is freed once, after its last use. The token buffers are
    // filled by the system with the type asked for, are aligned for it, and outlive the
    // pointers read from them.
    unsafe {
        let status = GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            null_mut(),
            null_mut(),
            null_mut(),
            &mut descriptor,
        );
        if status != ERROR_SUCCESS {
            return false;
        }
        let is_user = token_information(TokenUser).is_some_and(|buffer| {
            let user = &*buffer.as_ptr().cast::<TOKEN_USER>();
            EqualSid(owner, user.User.Sid) != 0
        });
        let is_mine = is_user
            || (IsWellKnownSid(owner, WinBuiltinAdministratorsSid) != 0
                && token_information(TokenGroups).is_some_and(|buffer| {
                    let groups = buffer.as_ptr().cast::<TOKEN_GROUPS>();
                    let first = (&raw const (*groups).Groups).cast();
                    let all: &[winapi::um::winnt::SID_AND_ATTRIBUTES] =
                        std::slice::from_raw_parts(first, (*groups).GroupCount as usize);
                    all.iter().any(|group| EqualSid(owner, group.Sid) != 0)
                }));
        LocalFree(descriptor.cast());
        is_mine
    }
}

/// One piece of information about the account this process runs under, in a buffer aligned
/// for any of the structures Windows returns.
#[cfg(windows)]
fn token_information(class: winapi::um::winnt::TOKEN_INFORMATION_CLASS) -> Option<Vec<u64>> {
    use std::ptr::null_mut;
    use winapi::um::handleapi::CloseHandle;
    use winapi::um::processthreadsapi::{GetCurrentProcess, OpenProcessToken};
    use winapi::um::securitybaseapi::GetTokenInformation;
    use winapi::um::winnt::TOKEN_QUERY;

    // SAFETY: the first call only asks for the size, and the second is given a buffer of at
    // least that many bytes. The token handle is closed once.
    unsafe {
        let mut token = null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let mut size = 0;
        GetTokenInformation(token, class, null_mut(), 0, &mut size);
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let ok = GetTokenInformation(token, class, buffer.as_mut_ptr().cast(), size, &mut size);
        CloseHandle(token);
        (ok != 0 && size > 0).then_some(buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Folders {
        root: PathBuf,
        old: PathBuf,
        new: PathBuf,
    }

    impl Folders {
        /// An old folder holding a database, a config and a lock file.
        fn new(tag: &str) -> Self {
            let root =
                std::env::temp_dir().join(format!("tenby10_move_{tag}_{}", std::process::id()));
            let _ = fs::remove_dir_all(&root);
            let (old, new) = (root.join("tmp/.tenby10"), root.join("profile/.tenby10"));
            fs::create_dir_all(&old).unwrap();
            fs::create_dir_all(new.parent().unwrap()).unwrap();
            fs::write(old.join(DATABASE), "records").unwrap();
            fs::write(old.join("config.json"), "settings").unwrap();
            fs::write(old.join(LOCK), "").unwrap();
            Self { root, old, new }
        }

        fn run(&self) -> Outcome {
            move_app_data(&self.old, &self.new, &|_| true)
        }

        fn assert_old_is_untouched(&self) {
            assert_eq!(read(&self.old.join(DATABASE)), "records");
            assert_eq!(read(&self.old.join("config.json")), "settings");
        }

        /// No half-finished copy and no leftovers beside either folder.
        fn assert_no_temporary_folders(&self) {
            assert!(!with_suffix(&self.new, ".moving").exists());
            assert!(!with_suffix(&self.old, ".moved").exists());
        }
    }

    impl Drop for Folders {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.root);
        }
    }

    fn read(path: &Path) -> String {
        fs::read_to_string(path).unwrap()
    }

    #[test]
    fn data_moves_and_the_old_folder_goes() {
        let f = Folders::new("moves");
        fs::write(f.old.join("tenby10.db-journal"), "journal").unwrap();
        fs::create_dir(f.old.join("screenshots")).unwrap();
        fs::write(f.old.join("screenshots/a.jpg"), "pixels").unwrap();

        assert_eq!(f.run(), Outcome::Moved);
        assert_eq!(read(&f.new.join(DATABASE)), "records");
        assert_eq!(read(&f.new.join("tenby10.db-journal")), "journal");
        assert_eq!(read(&f.new.join("config.json")), "settings");
        assert!(!f.new.join("screenshots").exists());
        assert!(!f.old.exists());
        f.assert_no_temporary_folders();

        assert_eq!(
            f.run(),
            Outcome::Nothing,
            "the next start has nothing to do"
        );
    }

    #[test]
    fn a_folder_already_in_use_is_never_overwritten() {
        let f = Folders::new("in_use");
        fs::create_dir(&f.new).unwrap();
        fs::write(f.new.join(DATABASE), "newer records").unwrap();

        assert_eq!(f.run(), Outcome::Nothing);
        assert_eq!(read(&f.new.join(DATABASE)), "newer records");
        f.assert_old_is_untouched();
    }

    #[test]
    fn an_empty_new_folder_does_not_stop_the_move() {
        let f = Folders::new("empty");
        fs::create_dir(&f.new).unwrap();
        assert_eq!(f.run(), Outcome::Moved);
        assert_eq!(read(&f.new.join(DATABASE)), "records");
    }

    #[test]
    fn another_accounts_data_is_neither_taken_nor_deleted() {
        let f = Folders::new("other_account");
        let outcome = move_app_data(&f.old, &f.new, &|_| false);
        assert_eq!(outcome, Outcome::Nothing);
        assert!(!f.new.exists());
        f.assert_old_is_untouched();
    }

    #[test]
    fn one_file_of_another_account_stays_behind() {
        let f = Folders::new("mixed");
        let outcome = move_app_data(&f.old, &f.new, &|path| !path.ends_with("config.json"));
        assert_eq!(outcome, Outcome::Moved);
        assert_eq!(read(&f.new.join(DATABASE)), "records");
        assert!(!f.new.join("config.json").exists());
        let left = with_suffix(&f.old, ".moved").join("config.json");
        assert_eq!(read(&left), "settings");
    }

    #[test]
    fn a_running_older_version_keeps_its_data() {
        let f = Folders::new("locked");
        let running = try_lock(&f.old).unwrap();
        assert_eq!(f.run(), Outcome::StillInOld);
        assert!(!f.new.exists());
        f.assert_old_is_untouched();

        drop(running);
        assert_eq!(f.run(), Outcome::Moved, "and moves on the next start");
    }

    #[test]
    fn a_failed_copy_changes_nothing_and_is_tried_again() {
        let f = Folders::new("failed");
        // The profile is a file, so nothing can be created in it.
        let profile = f.new.parent().unwrap();
        fs::remove_dir(profile).unwrap();
        fs::write(profile, "").unwrap();
        assert_eq!(f.run(), Outcome::StillInOld);
        f.assert_old_is_untouched();

        fs::remove_file(profile).unwrap();
        fs::create_dir(profile).unwrap();
        assert_eq!(f.run(), Outcome::Moved);
        assert_eq!(read(&f.new.join(DATABASE)), "records");
    }

    #[test]
    fn moves_that_were_cut_short_are_cleaned_up() {
        let f = Folders::new("cut_short");
        // Stopped while copying: a partial copy that must not be used.
        let staged = with_suffix(&f.new, ".moving");
        fs::create_dir(&staged).unwrap();
        fs::write(staged.join(DATABASE), "rec").unwrap();
        // Stopped while deleting.
        let done_with = with_suffix(&f.old, ".moved");
        fs::create_dir(&done_with).unwrap();
        fs::write(done_with.join(DATABASE), "older records").unwrap();

        assert_eq!(f.run(), Outcome::Moved);
        assert_eq!(read(&f.new.join(DATABASE)), "records");
        f.assert_no_temporary_folders();
    }

    #[cfg(unix)]
    #[test]
    fn a_link_is_not_followed() {
        let f = Folders::new("link");
        let elsewhere = f.root.join("elsewhere.txt");
        fs::write(&elsewhere, "someone else's").unwrap();
        std::os::unix::fs::symlink(&elsewhere, f.old.join("notes.txt")).unwrap();
        assert_eq!(f.run(), Outcome::Moved);
        assert!(!f.new.join("notes.txt").exists());
        assert_eq!(read(&elsewhere), "someone else's");
    }

    #[cfg(windows)]
    fn icacls(path: &Path, args: &[&str]) {
        let run = std::process::Command::new("icacls")
            .arg(path)
            .args(args)
            .output();
        assert!(run.unwrap().status.success(), "icacls {path:?} {args:?}");
    }

    #[cfg(windows)]
    #[test]
    fn ownership_is_read_from_windows() {
        let f = Folders::new("owner");
        let database = f.old.join(DATABASE);
        // In an elevated process, as in CI, a new file belongs to the Administrators group.
        assert!(owned_by_this_account(&database));
        // For everyone else it belongs to the user, so check that case by name as well.
        let user = std::env::var("USERNAME").unwrap();
        icacls(&database, &["/setowner", &user]);
        assert!(owned_by_this_account(&database));

        let system = std::env::var("SystemRoot").unwrap() + r"\System32\kernel32.dll";
        assert!(!owned_by_this_account(Path::new(&system)));
        assert!(!owned_by_this_account(&f.old.join("missing")));
    }

    /// The reason the data is copied and not renamed: see the module notes.
    #[cfg(windows)]
    #[test]
    fn moved_files_do_not_keep_the_old_permissions() {
        let f = Folders::new("permissions");
        // `WD` is Everyone in the permission strings icacls saves, in any language.
        let open_to_everyone = |path: &Path| {
            let saved = f.root.join("permissions.txt");
            icacls(path, &["/save", saved.to_str().unwrap()]);
            let utf16: Vec<u16> = fs::read(&saved)
                .unwrap()
                .chunks_exact(2)
                .map(|pair| u16::from_le_bytes([pair[0], pair[1]]))
                .collect();
            let permissions = String::from_utf16_lossy(&utf16);
            assert!(permissions.contains("D:"), "nothing read: {permissions}");
            permissions.contains(";;;WD)")
        };
        icacls(&f.old, &["/grant", "*S-1-1-0:(OI)(CI)M", "/t"]);
        assert!(open_to_everyone(&f.old.join(DATABASE)));

        assert_eq!(f.run(), Outcome::Moved);
        assert!(!open_to_everyone(&f.new));
        assert!(!open_to_everyone(&f.new.join(DATABASE)));
    }
}
