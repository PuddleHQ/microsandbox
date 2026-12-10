//! Process-held cross-platform file locks.

use std::fs::{File, OpenOptions};
use std::io;
#[cfg(unix)]
use std::os::fd::AsRawFd;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(windows)]
use std::os::windows::io::AsRawHandle;
use std::path::Path;

#[cfg(windows)]
use windows_sys::Win32::Foundation::{ERROR_IO_PENDING, ERROR_LOCK_VIOLATION, HANDLE};
#[cfg(windows)]
use windows_sys::Win32::Storage::FileSystem::{
    LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx, UnlockFileEx,
};
#[cfg(windows)]
use windows_sys::Win32::System::IO::OVERLAPPED;

//--------------------------------------------------------------------------------------------------
// Functions
//--------------------------------------------------------------------------------------------------

/// Locks an immutable descriptor without locking its readable byte range on Windows.
/// Closing the file releases the marker; callers must not call `unlock` for this lock.
pub fn lock_descriptor(file: &File, exclusive: bool, nonblocking: bool) -> io::Result<bool> {
    #[cfg(unix)]
    {
        if exclusive {
            lock_exclusive_inner(file, nonblocking)
        } else {
            lock_shared(file).map(|()| true)
        }
    }
    #[cfg(windows)]
    {
        // Windows byte locks affect I/O through other handles, unlike flock. Reserve a
        // marker beyond any descriptor payload so cooperating readers can still read JSON.
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        overlapped.Anonymous.Anonymous.Offset = u32::MAX - 1;
        overlapped.Anonymous.Anonymous.OffsetHigh = u32::MAX;
        let flags = if exclusive {
            LOCKFILE_EXCLUSIVE_LOCK
        } else {
            0
        } | if nonblocking {
            LOCKFILE_FAIL_IMMEDIATELY
        } else {
            0
        };
        let result = unsafe {
            LockFileEx(
                file.as_raw_handle() as HANDLE,
                flags,
                0,
                1,
                0,
                &mut overlapped,
            )
        };
        if result != 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        if nonblocking
            && matches!(error.raw_os_error(), Some(code) if code as u32 == ERROR_LOCK_VIOLATION || code as u32 == ERROR_IO_PENDING)
        {
            return Ok(false);
        }
        Err(error)
    }
}

/// Opens or creates an owner-only lock file without truncating it.
pub fn open_lock_file(path: &Path) -> io::Result<File> {
    open_lock_file_with(path, true, false)
}

/// Opens an existing lock file without creating a missing path.
pub fn open_existing_lock_file(path: &Path) -> io::Result<File> {
    open_lock_file_with(path, false, false)
}

/// Creates a new lock file and fails if the path already exists.
pub fn create_new_lock_file(path: &Path) -> io::Result<File> {
    open_lock_file_with(path, false, true)
}

/// Acquires an exclusive process-held lock, blocking until it becomes available.
pub fn lock_exclusive(file: &File) -> io::Result<()> {
    lock_exclusive_inner(file, false).map(|_| ())
}

/// Pins immutable data against cooperative exclusive eviction until the file closes.
pub fn lock_shared(file: &File) -> io::Result<()> {
    lock_shared_inner(file, false).map(|_| ())
}

/// Attempts to acquire a shared process-held lock without blocking.
///
/// Returns `Ok(false)` only when another process currently owns an exclusive lock.
pub fn try_lock_shared(file: &File) -> io::Result<bool> {
    lock_shared_inner(file, true)
}

#[cfg(unix)]
fn lock_shared_inner(file: &File, nonblocking: bool) -> io::Result<bool> {
    let operation = if nonblocking {
        libc::LOCK_SH | libc::LOCK_NB
    } else {
        libc::LOCK_SH
    };
    loop {
        if unsafe { libc::flock(file.as_raw_fd(), operation) } == 0 {
            return Ok(true);
        }
        let error = io::Error::last_os_error();
        if error.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if nonblocking
            && matches!(
                error.raw_os_error(),
                Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN
            )
        {
            return Ok(false);
        }
        return Err(error);
    }
}

#[cfg(windows)]
fn lock_shared_inner(file: &File, nonblocking: bool) -> io::Result<bool> {
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    let flags = if nonblocking {
        LOCKFILE_FAIL_IMMEDIATELY
    } else {
        0
    };
    let result = unsafe {
        LockFileEx(
            file.as_raw_handle() as HANDLE,
            flags,
            0,
            u32::MAX,
            u32::MAX,
            &mut overlapped,
        )
    };
    if result != 0 {
        return Ok(true);
    }

    let error = io::Error::last_os_error();
    if nonblocking
        && matches!(
            error.raw_os_error(),
            Some(code) if code as u32 == ERROR_LOCK_VIOLATION || code as u32 == ERROR_IO_PENDING
        )
    {
        return Ok(false);
    }
    Err(error)
}

/// Attempts to acquire an exclusive process-held lock without blocking.
///
/// Returns `Ok(false)` only when another process currently owns the lock.
pub fn try_lock_exclusive(file: &File) -> io::Result<bool> {
    lock_exclusive_inner(file, true)
}

/// Releases an exclusive process-held lock.
pub fn unlock(file: &File) -> io::Result<()> {
    #[cfg(unix)]
    {
        let result = unsafe { libc::flock(file.as_raw_fd(), libc::LOCK_UN) };
        if result != 0 {
            return Err(io::Error::last_os_error());
        }
    }

    #[cfg(windows)]
    {
        let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
        let result = unsafe {
            UnlockFileEx(
                file.as_raw_handle() as HANDLE,
                0,
                u32::MAX,
                u32::MAX,
                &mut overlapped,
            )
        };
        if result == 0 {
            return Err(io::Error::last_os_error());
        }
    }

    Ok(())
}

/// Releases whatever lock the descriptor holds, then closes it.
///
/// A Unix `flock` belongs to the open file description, which a child forked by another
/// thread shares until it execs. Closing only this descriptor would keep the lock held
/// for that window, so a retry right after the close could find it busy. Windows does not
/// let children inherit these handles, and closing a handle releases its locks.
pub fn release(file: File) {
    #[cfg(unix)]
    unsafe {
        libc::flock(file.as_raw_fd(), libc::LOCK_UN);
    }
    drop(file);
}

/// A lock this process holds on an open lock file, released with [`release`] on drop.
#[derive(Debug)]
pub struct HeldLock(Option<File>);

impl HeldLock {
    /// Takes ownership of a file whose lock this process already holds.
    pub fn new(file: File) -> Self {
        Self(Some(file))
    }
}

impl Drop for HeldLock {
    fn drop(&mut self) {
        if let Some(file) = self.0.take() {
            release(file);
        }
    }
}

#[cfg(unix)]
fn lock_exclusive_inner(file: &File, nonblocking: bool) -> io::Result<bool> {
    let operation = if nonblocking {
        libc::LOCK_EX | libc::LOCK_NB
    } else {
        libc::LOCK_EX
    };
    let result = unsafe { libc::flock(file.as_raw_fd(), operation) };
    if result == 0 {
        return Ok(true);
    }

    let error = io::Error::last_os_error();
    if nonblocking
        && matches!(
            error.raw_os_error(),
            Some(code) if code == libc::EWOULDBLOCK || code == libc::EAGAIN
        )
    {
        return Ok(false);
    }
    Err(error)
}

fn open_lock_file_with(path: &Path, create: bool, create_new: bool) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options
        .create(create)
        .create_new(create_new)
        .truncate(false)
        .read(true)
        .write(true);
    #[cfg(unix)]
    options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    options.open(path)
}

#[cfg(windows)]
fn lock_exclusive_inner(file: &File, nonblocking: bool) -> io::Result<bool> {
    let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
    let flags = LOCKFILE_EXCLUSIVE_LOCK
        | if nonblocking {
            LOCKFILE_FAIL_IMMEDIATELY
        } else {
            0
        };
    let result = unsafe {
        LockFileEx(
            file.as_raw_handle() as HANDLE,
            flags,
            0,
            u32::MAX,
            u32::MAX,
            &mut overlapped,
        )
    };
    if result != 0 {
        return Ok(true);
    }

    let error = io::Error::last_os_error();
    if nonblocking
        && matches!(
            error.raw_os_error(),
            Some(code) if code as u32 == ERROR_LOCK_VIOLATION || code as u32 == ERROR_IO_PENDING
        )
    {
        return Ok(false);
    }
    Err(error)
}

//--------------------------------------------------------------------------------------------------
// Tests
//--------------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn process_lock_is_exclusive_and_reusable() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lease.lock");
        let first = open_lock_file(&path).unwrap();
        let second = open_lock_file(&path).unwrap();

        assert!(try_lock_exclusive(&first).unwrap());
        assert!(!try_lock_exclusive(&second).unwrap());
        unlock(&first).unwrap();
        assert!(try_lock_exclusive(&second).unwrap());
    }

    #[test]
    fn shared_locks_are_compatible_and_exclude_writers() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lease.lock");
        let first_reader = open_lock_file(&path).unwrap();
        let second_reader = open_lock_file(&path).unwrap();
        let writer = open_lock_file(&path).unwrap();

        assert!(try_lock_shared(&first_reader).unwrap());
        assert!(try_lock_shared(&second_reader).unwrap());
        assert!(!try_lock_exclusive(&writer).unwrap());
        unlock(&first_reader).unwrap();
        assert!(!try_lock_exclusive(&writer).unwrap());
        unlock(&second_reader).unwrap();
        assert!(try_lock_exclusive(&writer).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn release_frees_a_lock_that_a_forked_child_still_shares() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lease.lock");

        let closed = open_lock_file(&path).unwrap();
        assert!(try_lock_exclusive(&closed).unwrap());
        let child = fork_with_delayed_exec();
        drop(closed);
        assert!(
            !try_lock_exclusive(&open_lock_file(&path).unwrap()).unwrap(),
            "the forked child shares the lock until it execs"
        );
        child.join().unwrap();

        let released = open_lock_file(&path).unwrap();
        assert!(try_lock_exclusive(&released).unwrap());
        let child = fork_with_delayed_exec();
        release(released);
        assert!(try_lock_exclusive(&open_lock_file(&path).unwrap()).unwrap());
        child.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn dropping_a_held_lock_frees_it_while_a_forked_child_still_shares_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("transition.lock");

        let file = open_lock_file(&path).unwrap();
        assert!(try_lock_exclusive(&file).unwrap());
        let held = HeldLock::new(file);
        let child = fork_with_delayed_exec();
        drop(held);
        assert!(try_lock_exclusive(&open_lock_file(&path).unwrap()).unwrap());
        child.join().unwrap();
    }

    /// Forks a child that keeps every inherited descriptor for a while before it execs,
    /// as any process spawn from another thread does on a loaded machine. Returns once
    /// the child exists.
    #[cfg(unix)]
    fn fork_with_delayed_exec() -> std::thread::JoinHandle<()> {
        use std::os::unix::process::CommandExt;

        let mut fds = [0; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let [read_fd, write_fd] = fds;
        let spawner = std::thread::spawn(move || {
            let mut command = std::process::Command::new("true");
            unsafe {
                command.pre_exec(move || {
                    libc::write(write_fd, [1u8].as_ptr().cast(), 1);
                    libc::usleep(500_000);
                    Ok(())
                });
            }
            assert!(command.status().unwrap().success());
        });
        let mut forked = 0u8;
        assert_eq!(
            unsafe { libc::read(read_fd, (&raw mut forked).cast(), 1) },
            1
        );
        unsafe {
            libc::close(read_fd);
            libc::close(write_fd);
        }
        spawner
    }
}
