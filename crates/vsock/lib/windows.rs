use std::collections::VecDeque;
use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use msb_krun::backends::vsock::{
    VsockConnectRequest, VsockConnectState, VsockNotifier, VsockPortBackend, VsockShutdown,
    VsockStreamBackend,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_BROKEN_PIPE, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, ERROR_MORE_DATA,
    ERROR_NO_DATA, ERROR_PIPE_BUSY, ERROR_PIPE_NOT_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_FAILED,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_FLAG_OVERLAPPED, OPEN_EXISTING, ReadFile, SECURITY_IDENTIFICATION,
    SECURITY_SQOS_PRESENT, WriteFile,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Pipes::WaitNamedPipeW;
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects,
};

use crate::common::{DEFAULT_MAX_ACTIVE_PEERS, PeerLease, PeerLimit};

//--------------------------------------------------------------------------------------------------
// Constants
//--------------------------------------------------------------------------------------------------

const LOCAL_PIPE_PREFIX: &str = r"\\.\pipe\";
const MAX_BUFFERED_BYTES: usize = 8 * 1024 * 1024;
const IO_CHUNK_SIZE: usize = 64 * 1024;
const PIPE_BUSY_WAIT_MS: u32 = 50;
/// How long a closed guest stream may keep writing its queued bytes to a pipe
/// server that has stopped reading.
const CLOSE_DRAIN_TIMEOUT: Duration = Duration::from_secs(30);
/// How often the close watchdog checks whether the draining worker is done.
const CLOSE_DRAIN_POLL: Duration = Duration::from_millis(10);

//--------------------------------------------------------------------------------------------------
// Types
//--------------------------------------------------------------------------------------------------

/// Factory that connects guest streams to one existing local Windows named pipe.
pub struct WindowsNamedPipePortBackend {
    path: PathBuf,
    peers: PeerLimit,
}

struct WindowsNamedPipeBackend {
    shared: Arc<SharedState>,
    worker: Option<JoinHandle<()>>,
    lease: Option<PeerLease>,
}

struct SharedState {
    state: Mutex<PipeState>,
    /// Auto-reset event the guest side sets after it changes `state`. The
    /// worker waits on it together with its pending pipe reads and writes, so
    /// a set that happens before the worker waits is not lost.
    wake_worker: Event,
    notifier: VsockNotifier,
}

struct PipeState {
    connection: ConnectionState,
    incoming: VecDeque<u8>,
    outgoing: VecDeque<u8>,
    /// The worker has taken bytes from `outgoing` and its pipe write has not
    /// finished yet.
    writing: bool,
    read_shutdown: bool,
    write_shutdown: bool,
    /// The guest closed the stream: write what is queued, then close the pipe.
    closing: bool,
    terminate: bool,
}

enum ConnectionState {
    Connecting,
    Connected,
    Failed(StoredError),
}

#[derive(Clone)]
struct StoredError {
    kind: io::ErrorKind,
    raw_os_error: Option<i32>,
    message: String,
}

struct PipeHandle(HANDLE);

/// A Win32 event object.
struct Event(HANDLE);

/// One overlapped read or write on the pipe. The kernel writes to `overlapped`
/// and `buffer` until the operation completes, so both live on the heap and
/// stay in place while `pending`.
struct PipeOp {
    overlapped: Box<OVERLAPPED>,
    event: Event,
    buffer: Vec<u8>,
    pending: bool,
}

/// The worker side of one guest stream: the pipe client handle and at most one
/// pending read and one pending write on it.
struct PipeWorker {
    pipe: PipeHandle,
    read: PipeOp,
    write: PipeOp,
    shared: Arc<SharedState>,
}

// Windows named-pipe handles are process-wide opaque values and all access to
// this one is confined to its worker thread.
unsafe impl Send for PipeHandle {}

// Event handles may be set, waited on and closed from any thread.
unsafe impl Send for Event {}
unsafe impl Sync for Event {}

//--------------------------------------------------------------------------------------------------
// Methods
//--------------------------------------------------------------------------------------------------

impl WindowsNamedPipePortBackend {
    /// Create a route to an existing local `\\.\pipe\...` named pipe.
    pub fn new(path: impl AsRef<Path>) -> io::Result<Self> {
        Self::with_max_active_peers(path, DEFAULT_MAX_ACTIVE_PEERS)
    }

    /// Create a route with an explicit cap on active guest connections.
    pub fn with_max_active_peers(path: impl AsRef<Path>, max: usize) -> io::Result<Self> {
        let path = path.as_ref().to_path_buf();
        validate_named_pipe_path(&path)?;
        if max == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "vsock stream peer limit must be non-zero",
            ));
        }
        Ok(Self {
            path,
            peers: PeerLimit::new(max),
        })
    }
}

impl StoredError {
    fn capture(error: io::Error) -> Self {
        Self {
            kind: error.kind(),
            raw_os_error: error.raw_os_error(),
            message: error.to_string(),
        }
    }

    fn to_io_error(&self) -> io::Error {
        self.raw_os_error
            .map(io::Error::from_raw_os_error)
            .unwrap_or_else(|| io::Error::new(self.kind, self.message.clone()))
    }
}

impl SharedState {
    fn fail(&self, error: io::Error) {
        let mut state = self.state.lock().unwrap();
        state.connection = ConnectionState::Failed(StoredError::capture(error));
        state.read_shutdown = true;
        state.write_shutdown = true;
        drop(state);
        let _ = self.notifier.notify();
    }

    /// The pipe server closed its end while the guest still had bytes to send.
    /// What the server sent before it closed is still readable, so the guest
    /// keeps the read side: it only loses the write side.
    fn break_write(&self) {
        let mut state = self.state.lock().unwrap();
        state.write_shutdown = true;
        state.outgoing.clear();
        state.writing = false;
        drop(state);
        let _ = self.notifier.notify();
    }

    fn close(&self) {
        let mut state = self.state.lock().unwrap();
        state.read_shutdown = true;
        state.write_shutdown = true;
        drop(state);
        let _ = self.notifier.notify();
    }
}

impl PipeHandle {
    fn raw(&self) -> HANDLE {
        self.0
    }
}

impl Event {
    fn new(manual_reset: bool) -> io::Result<Self> {
        let handle = unsafe {
            CreateEventW(
                std::ptr::null(),
                manual_reset.into(),
                false.into(),
                std::ptr::null(),
            )
        };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(handle))
    }

    fn set(&self) {
        unsafe {
            SetEvent(self.0);
        }
    }
}

impl PipeOp {
    fn new(buffer_len: usize) -> io::Result<Self> {
        Ok(Self {
            // An all-zero OVERLAPPED is its documented initial state.
            overlapped: Box::new(unsafe { std::mem::zeroed() }),
            // Manual reset: ReadFile and WriteFile reset it when they start and
            // the kernel sets it when they finish.
            event: Event::new(true)?,
            buffer: vec![0; buffer_len],
            pending: false,
        })
    }

    fn reset_overlapped(&mut self) {
        *self.overlapped = unsafe { std::mem::zeroed() };
        self.overlapped.hEvent = self.event.0;
    }

    fn start_read(&mut self, pipe: HANDLE, len: usize) -> io::Result<()> {
        self.reset_overlapped();
        let started = unsafe {
            ReadFile(
                pipe,
                self.buffer.as_mut_ptr(),
                len as u32,
                std::ptr::null_mut(),
                &mut *self.overlapped,
            )
        };
        self.mark_started(started)
    }

    fn start_write(&mut self, pipe: HANDLE) -> io::Result<()> {
        self.reset_overlapped();
        let started = unsafe {
            WriteFile(
                pipe,
                self.buffer.as_ptr(),
                self.buffer.len() as u32,
                std::ptr::null_mut(),
                &mut *self.overlapped,
            )
        };
        self.mark_started(started)
    }

    /// Records a started operation. One that finished at once also sets its
    /// event, so `finish` collects both kinds the same way.
    fn mark_started(&mut self, started: i32) -> io::Result<()> {
        if started == 0 {
            let error = io::Error::last_os_error();
            if !matches!(
                error.raw_os_error(),
                Some(code) if code == ERROR_IO_PENDING as i32 || code == ERROR_MORE_DATA as i32
            ) {
                return Err(error);
            }
        }
        self.pending = true;
        Ok(())
    }

    /// The byte count of a finished operation, or `None` while it is still
    /// running (or none was started).
    fn finish(&mut self, pipe: HANDLE) -> io::Result<Option<usize>> {
        if !self.pending {
            return Ok(None);
        }

        let mut transferred = 0;
        let finished =
            unsafe { GetOverlappedResult(pipe, &*self.overlapped, &mut transferred, false.into()) };
        if finished == 0 {
            let error = io::Error::last_os_error();
            match error.raw_os_error() {
                Some(code) if code == ERROR_IO_INCOMPLETE as i32 => return Ok(None),
                // A message-mode server wrote more than one read takes; the
                // rest arrives with the next read, as with a byte pipe.
                Some(code) if code == ERROR_MORE_DATA as i32 => {}
                _ => {
                    self.pending = false;
                    return Err(error);
                }
            }
        }
        self.pending = false;
        Ok(Some(transferred as usize))
    }

    /// Cancels a pending operation and waits until the kernel no longer uses
    /// its buffer.
    fn cancel(&mut self, pipe: HANDLE) {
        if !self.pending {
            return;
        }
        let mut transferred = 0;
        unsafe {
            CancelIoEx(pipe, &*self.overlapped);
            GetOverlappedResult(pipe, &*self.overlapped, &mut transferred, true.into());
        }
        self.pending = false;
    }
}

impl PipeWorker {
    fn new(pipe: PipeHandle, shared: Arc<SharedState>) -> io::Result<Self> {
        Ok(Self {
            pipe,
            read: PipeOp::new(IO_CHUNK_SIZE)?,
            write: PipeOp::new(0)?,
            shared,
        })
    }

    /// Moves bytes until the guest or the pipe server ends the stream. It never
    /// polls: each pass ends in a wait without a timeout on the guest's wake
    /// event and the pending read and write, so a reply from the pipe server
    /// reaches the guest as soon as the read finishes.
    fn run(&mut self) {
        loop {
            let (start_write, read_len) = {
                let mut state = self.shared.state.lock().unwrap();
                if state.terminate {
                    return;
                }
                let mut start_write = false;
                if !self.write.pending {
                    if state.closing && state.outgoing.is_empty() {
                        return;
                    }
                    let count = state.outgoing.len().min(IO_CHUNK_SIZE);
                    if count > 0 {
                        self.write.buffer.clear();
                        self.write.buffer.extend(state.outgoing.drain(..count));
                        state.writing = true;
                        start_write = true;
                    }
                }
                // A read stays pending after a read shutdown too, so the worker
                // notices the server closing; the bytes it takes are dropped.
                let read_len = if self.read.pending {
                    0
                } else {
                    MAX_BUFFERED_BYTES
                        .saturating_sub(state.incoming.len())
                        .min(IO_CHUNK_SIZE)
                };
                (start_write, read_len)
            };

            if start_write && let Err(error) = self.write.start_write(self.pipe.raw()) {
                if !is_closed_pipe(&error) {
                    self.shared.fail(error);
                    return;
                }
                self.shared.break_write();
            }
            if read_len > 0
                && let Err(error) = self.read.start_read(self.pipe.raw(), read_len)
            {
                self.end_on_read_error(error);
                return;
            }

            if let Err(error) = self.wait() {
                self.shared.fail(error);
                return;
            }

            match self.read.finish(self.pipe.raw()) {
                Ok(None) | Ok(Some(0)) => {}
                Ok(Some(read)) => {
                    let mut state = self.shared.state.lock().unwrap();
                    // After a read shutdown the guest takes no more bytes.
                    if !state.read_shutdown {
                        state.incoming.extend(&self.read.buffer[..read]);
                    }
                    drop(state);
                    let _ = self.shared.notifier.notify();
                }
                Err(error) => {
                    self.end_on_read_error(error);
                    return;
                }
            }

            // The read result goes first: a reply the server wrote before it
            // closed must reach the guest even when the write failed in the
            // same pass.
            match self.write.finish(self.pipe.raw()) {
                Ok(None) => {}
                Ok(Some(written)) => {
                    if written != self.write.buffer.len() {
                        self.shared.fail(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "Windows named pipe accepted only part of a stream write",
                        ));
                        return;
                    }
                    self.shared.state.lock().unwrap().writing = false;
                    let _ = self.shared.notifier.notify();
                }
                Err(error) if is_closed_pipe(&error) => self.shared.break_write(),
                Err(error) => {
                    self.shared.fail(error);
                    return;
                }
            }
        }
    }

    /// Blocks until the guest side changed something or a pending pipe
    /// operation finished.
    fn wait(&self) -> io::Result<()> {
        let mut handles = [self.shared.wake_worker.0; 3];
        let mut count = 1;
        for op in [&self.write, &self.read] {
            if op.pending {
                handles[count] = op.event.0;
                count += 1;
            }
        }
        let woken = unsafe { WaitForMultipleObjects(count as u32, handles.as_ptr(), 0, INFINITE) };
        if woken == WAIT_FAILED {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// The pipe server closing its end is the end of the stream; any other
    /// read error fails it.
    fn end_on_read_error(&self, error: io::Error) {
        if is_closed_pipe(&error) {
            self.shared.close()
        } else {
            self.shared.fail(error)
        }
    }
}

//--------------------------------------------------------------------------------------------------
// Trait Implementations
//--------------------------------------------------------------------------------------------------

impl VsockPortBackend for WindowsNamedPipePortBackend {
    fn connect(
        &self,
        _request: VsockConnectRequest,
        notifier: VsockNotifier,
    ) -> io::Result<Box<dyn VsockStreamBackend>> {
        let lease = self.peers.acquire()?;
        let shared = Arc::new(SharedState {
            state: Mutex::new(PipeState {
                connection: ConnectionState::Connecting,
                incoming: VecDeque::new(),
                outgoing: VecDeque::new(),
                writing: false,
                read_shutdown: false,
                write_shutdown: false,
                closing: false,
                terminate: false,
            }),
            wake_worker: Event::new(false)?,
            notifier,
        });
        let worker_shared = Arc::clone(&shared);
        let path = self.path.clone();
        let worker = std::thread::Builder::new()
            .name("vsock named pipe".to_string())
            .spawn(move || named_pipe_worker(path, worker_shared))?;

        Ok(Box::new(WindowsNamedPipeBackend {
            shared,
            worker: Some(worker),
            lease: Some(lease),
        }))
    }
}

impl VsockStreamBackend for WindowsNamedPipeBackend {
    fn connect_state(&self) -> io::Result<VsockConnectState> {
        match &self.shared.state.lock().unwrap().connection {
            ConnectionState::Connecting => Ok(VsockConnectState::Connecting),
            ConnectionState::Connected => Ok(VsockConnectState::Connected),
            ConnectionState::Failed(error) => Err(error.to_io_error()),
        }
    }

    fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let mut state = self.shared.state.lock().unwrap();
        if state.incoming.is_empty() {
            if let ConnectionState::Failed(error) = &state.connection {
                return Err(error.to_io_error());
            }
            return if state.read_shutdown {
                Ok(0)
            } else {
                Err(io::Error::from(io::ErrorKind::WouldBlock))
            };
        }

        let was_full = state.incoming.len() >= MAX_BUFFERED_BYTES;
        let count = buf.len().min(state.incoming.len());
        for slot in &mut buf[..count] {
            *slot = state.incoming.pop_front().unwrap();
        }
        drop(state);
        // The worker keeps a read pending while there is room; only a full
        // buffer leaves it without one.
        if was_full {
            self.shared.wake_worker.set();
        }
        Ok(count)
    }

    fn write(&self, buf: &[u8]) -> io::Result<usize> {
        let mut state = self.shared.state.lock().unwrap();
        if let ConnectionState::Failed(error) = &state.connection {
            return Err(error.to_io_error());
        }
        if state.write_shutdown {
            return Err(io::Error::from(io::ErrorKind::BrokenPipe));
        }
        if !matches!(state.connection, ConnectionState::Connected) {
            return Err(io::Error::from(io::ErrorKind::WouldBlock));
        }

        if buf.is_empty() {
            return Ok(0);
        }
        let count = buf
            .len()
            .min(MAX_BUFFERED_BYTES.saturating_sub(state.outgoing.len()));
        if count == 0 {
            return Err(io::Error::from(io::ErrorKind::WouldBlock));
        }
        state.outgoing.extend(&buf[..count]);
        drop(state);
        self.shared.wake_worker.set();
        Ok(count)
    }

    fn shutdown(&self, how: VsockShutdown) -> io::Result<()> {
        let mut state = self.shared.state.lock().unwrap();
        match how {
            VsockShutdown::Read => state.read_shutdown = true,
            VsockShutdown::Write => state.write_shutdown = true,
            VsockShutdown::Both => {
                // The guest sent its data before it closed. Bytes still in
                // `outgoing` are part of that data, so the worker writes them
                // before it closes the pipe instead of dropping them.
                state.read_shutdown = true;
                state.write_shutdown = true;
                state.closing = true;
            }
        }
        drop(state);
        self.shared.wake_worker.set();
        Ok(())
    }
}

impl Drop for WindowsNamedPipeBackend {
    fn drop(&mut self) {
        let drain = {
            let mut state = self.shared.state.lock().unwrap();
            let drain = state.closing
                && (!state.outgoing.is_empty() || state.writing)
                && matches!(state.connection, ConnectionState::Connected);
            if !drain {
                state.terminate = true;
            }
            drain
        };
        // A terminating worker wakes, cancels its pending pipe I/O and exits.
        // Without a drain this drop does not wait for it: the peer lease goes
        // with `self` at once and the thread is detached, so it can briefly
        // outlive the lease while the cancel completes.
        self.shared.wake_worker.set();
        let Some(worker) = self.worker.take() else {
            return;
        };
        if !drain {
            return;
        }

        // A closed guest stream still has bytes queued. Let the worker finish
        // writing them, but not forever: terminate it after a deadline. The
        // peer slot stays taken until the worker is done.
        let shared = Arc::clone(&self.shared);
        let lease = self.lease.take();
        // Without a watchdog thread the worker still drains; it only loses
        // its deadline.
        let _ = std::thread::Builder::new()
            .name("vsock named pipe close".to_string())
            .spawn(move || {
                let deadline = Instant::now() + CLOSE_DRAIN_TIMEOUT;
                while !worker.is_finished() && Instant::now() < deadline {
                    std::thread::sleep(CLOSE_DRAIN_POLL);
                }
                if !worker.is_finished() {
                    shared.state.lock().unwrap().terminate = true;
                    shared.wake_worker.set();
                    let _ = worker.join();
                }
                drop(lease);
            });
    }
}

impl Drop for PipeHandle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.raw());
        }
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}

impl Drop for PipeWorker {
    fn drop(&mut self) {
        // Before the pipe handle and the buffers go away.
        self.read.cancel(self.pipe.raw());
        self.write.cancel(self.pipe.raw());
    }
}

//--------------------------------------------------------------------------------------------------
// Functions
//--------------------------------------------------------------------------------------------------

/// The pipe server closed its end.
fn is_closed_pipe(error: &io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(code) if code == ERROR_BROKEN_PIPE as i32
            || code == ERROR_PIPE_NOT_CONNECTED as i32
            || code == ERROR_NO_DATA as i32
    )
}

fn validate_named_pipe_path(path: &Path) -> io::Result<()> {
    let text = path.as_os_str().to_string_lossy();
    let Some(name) = text.get(LOCAL_PIPE_PREFIX.len()..) else {
        return Err(invalid_pipe_path());
    };
    if !text[..LOCAL_PIPE_PREFIX.len()].eq_ignore_ascii_case(LOCAL_PIPE_PREFIX)
        || name.is_empty()
        || name
            .split(['\\', '/'])
            .any(|part| part.is_empty() || part == "." || part == "..")
    {
        return Err(invalid_pipe_path());
    }
    Ok(())
}

fn invalid_pipe_path() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        r"vsock host path must be a local Windows named pipe such as \\.\pipe\api",
    )
}

fn wide_null(value: &OsStr) -> Vec<u16> {
    value.encode_wide().chain(std::iter::once(0)).collect()
}

fn connect_named_pipe(path: &Path, shared: &SharedState) -> io::Result<PipeHandle> {
    let path = wide_null(path.as_os_str());
    loop {
        if shared.state.lock().unwrap().terminate {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "vsock named-pipe connection was cancelled",
            ));
        }

        let handle = unsafe {
            CreateFileW(
                path.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                0,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OVERLAPPED | SECURITY_SQOS_PRESENT | SECURITY_IDENTIFICATION,
                std::ptr::null_mut(),
            )
        };
        if handle != INVALID_HANDLE_VALUE {
            return Ok(PipeHandle(handle));
        }

        let error = io::Error::last_os_error();
        if error.raw_os_error() != Some(ERROR_PIPE_BUSY as i32) {
            return Err(error);
        }
        unsafe {
            WaitNamedPipeW(path.as_ptr(), PIPE_BUSY_WAIT_MS);
        }
    }
}

fn named_pipe_worker(path: PathBuf, shared: Arc<SharedState>) {
    let pipe = match connect_named_pipe(&path, &shared) {
        Ok(pipe) => pipe,
        Err(error) => {
            shared.fail(error);
            return;
        }
    };
    let mut worker = match PipeWorker::new(pipe, Arc::clone(&shared)) {
        Ok(worker) => worker,
        Err(error) => {
            shared.fail(error);
            return;
        }
    };
    {
        let mut state = shared.state.lock().unwrap();
        if state.terminate {
            return;
        }
        state.connection = ConnectionState::Connected;
    }
    let _ = shared.notifier.notify();

    worker.run();
}

//--------------------------------------------------------------------------------------------------
// Tests
//--------------------------------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use windows_sys::Win32::Foundation::ERROR_PIPE_CONNECTED;
    use windows_sys::Win32::Storage::FileSystem::PIPE_ACCESS_DUPLEX;
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE, PIPE_WAIT,
    };

    use super::*;

    #[test]
    fn rejects_remote_and_ambiguous_pipe_paths() {
        assert!(validate_named_pipe_path(Path::new(r"\\.\pipe\api")).is_ok());
        assert!(validate_named_pipe_path(Path::new(r"\\server\pipe\api")).is_err());
        assert!(validate_named_pipe_path(Path::new(r"\\.\pipe\..\api")).is_err());
        assert!(validate_named_pipe_path(Path::new(r"C:\api")).is_err());
    }

    #[test]
    fn guest_close_keeps_bytes_the_pipe_server_has_not_read_yet() {
        const LEN: usize = 256 * 1024;
        let name = format!(r"\\.\pipe\msb-vsock-close-test-{}", std::process::id());
        let wide = wide_null(OsStr::new(&name));
        // A 4 KiB pipe buffer and a server that reads late: most of the
        // stream is still queued in the backend when the guest closes.
        let server = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                4096,
                4096,
                0,
                std::ptr::null(),
            )
        };
        assert_ne!(server, INVALID_HANDLE_VALUE);
        let server = PipeHandle(server);
        let host = std::thread::spawn(move || {
            let connected = unsafe { ConnectNamedPipe(server.raw(), std::ptr::null_mut()) };
            if connected == 0 {
                assert_eq!(
                    io::Error::last_os_error().raw_os_error(),
                    Some(ERROR_PIPE_CONNECTED as i32)
                );
            }
            std::thread::sleep(Duration::from_millis(300));
            let mut total = 0;
            let mut buf = [0_u8; 8192];
            loop {
                let mut read = 0;
                let ok = unsafe {
                    ReadFile(
                        server.raw(),
                        buf.as_mut_ptr(),
                        buf.len() as u32,
                        &mut read,
                        std::ptr::null_mut(),
                    )
                };
                if ok == 0 || read == 0 {
                    break total;
                }
                total += read as usize;
            }
        });

        let service = WindowsNamedPipePortBackend::new(&name).unwrap();
        let endpoint = service
            .connect(
                VsockConnectRequest {
                    guest_cid: 3,
                    guest_port: 4001,
                    host_port: 5000,
                },
                VsockNotifier::new().unwrap(),
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while endpoint.connect_state().unwrap() != VsockConnectState::Connected {
            assert!(Instant::now() < deadline, "named-pipe connect timed out");
            std::thread::yield_now();
        }
        assert_eq!(endpoint.write(&vec![7_u8; LEN]).unwrap(), LEN);

        // What libkrun does when the guest closes: SHUTDOWN, then drop.
        endpoint.shutdown(VsockShutdown::Both).unwrap();
        drop(endpoint);
        assert_eq!(host.join().unwrap(), LEN);
    }

    #[test]
    fn named_pipe_backend_moves_stream_bytes_in_both_directions() {
        let name = format!(r"\\.\pipe\msb-vsock-test-{}", std::process::id());
        let wide = wide_null(OsStr::new(&name));
        let server = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_DUPLEX,
                PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                1,
                4096,
                4096,
                0,
                std::ptr::null(),
            )
        };
        assert_ne!(server, INVALID_HANDLE_VALUE);
        let server = PipeHandle(server);
        let host = std::thread::spawn(move || {
            let connected = unsafe { ConnectNamedPipe(server.raw(), std::ptr::null_mut()) };
            if connected == 0 {
                assert_eq!(
                    io::Error::last_os_error().raw_os_error(),
                    Some(ERROR_PIPE_CONNECTED as i32)
                );
            }

            let mut request = [0_u8; 5];
            let mut read = 0;
            assert_ne!(
                unsafe {
                    ReadFile(
                        server.raw(),
                        request.as_mut_ptr(),
                        request.len() as u32,
                        &mut read,
                        std::ptr::null_mut(),
                    )
                },
                0
            );
            assert_eq!(&request[..read as usize], b"guest");

            let mut written = 0;
            assert_ne!(
                unsafe {
                    WriteFile(
                        server.raw(),
                        b"host".as_ptr(),
                        4,
                        &mut written,
                        std::ptr::null_mut(),
                    )
                },
                0
            );
            assert_eq!(written, 4);
        });

        let service = WindowsNamedPipePortBackend::new(&name).unwrap();
        let endpoint = service
            .connect(
                VsockConnectRequest {
                    guest_cid: 3,
                    guest_port: 4000,
                    host_port: 5000,
                },
                VsockNotifier::new().unwrap(),
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(2);
        while endpoint.connect_state().unwrap() != VsockConnectState::Connected {
            assert!(Instant::now() < deadline, "named-pipe connect timed out");
            std::thread::yield_now();
        }
        assert_eq!(endpoint.write(b"guest").unwrap(), 5);

        let mut response = [0_u8; 4];
        loop {
            match endpoint.read(&mut response) {
                Ok(4) => break,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "named-pipe read timed out");
                    std::thread::yield_now();
                }
                result => panic!("unexpected named-pipe read result: {result:?}"),
            }
        }
        assert_eq!(&response, b"host");
        host.join().unwrap();
    }

    /// A reply the pipe server writes must reach the guest as soon as it is in
    /// the pipe: the guest's round trip is the server's delay plus under 2 ms,
    /// not a whole number of worker poll periods.
    #[test]
    fn host_reply_reaches_the_guest_within_2_ms_of_the_server_delay() {
        const ROUNDS: usize = 21;

        for delay in [0, 3, 12].map(Duration::from_millis) {
            let name = format!(
                r"\\.\pipe\msb-vsock-latency-test-{}-{}",
                std::process::id(),
                delay.as_millis()
            );
            let wide = wide_null(OsStr::new(&name));
            let server = unsafe {
                CreateNamedPipeW(
                    wide.as_ptr(),
                    PIPE_ACCESS_DUPLEX,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                    1,
                    4096,
                    4096,
                    0,
                    std::ptr::null(),
                )
            };
            assert_ne!(server, INVALID_HANDLE_VALUE);
            let server = PipeHandle(server);
            // Echo each one-byte request after `delay`. The server spins
            // instead of sleeping: a Windows sleep can end on the next 15.6 ms
            // timer tick, which would hide the backend's own latency.
            let host = std::thread::spawn(move || {
                let connected = unsafe { ConnectNamedPipe(server.raw(), std::ptr::null_mut()) };
                if connected == 0 {
                    assert_eq!(
                        io::Error::last_os_error().raw_os_error(),
                        Some(ERROR_PIPE_CONNECTED as i32)
                    );
                }
                for _ in 0..ROUNDS {
                    let mut request = [0_u8; 1];
                    let mut read = 0;
                    let ok = unsafe {
                        ReadFile(
                            server.raw(),
                            request.as_mut_ptr(),
                            1,
                            &mut read,
                            std::ptr::null_mut(),
                        )
                    };
                    assert!(ok != 0 && read == 1, "pipe server read failed");

                    let received = Instant::now();
                    while received.elapsed() < delay {
                        std::hint::spin_loop();
                    }

                    let mut written = 0;
                    let ok = unsafe {
                        WriteFile(
                            server.raw(),
                            request.as_ptr(),
                            1,
                            &mut written,
                            std::ptr::null_mut(),
                        )
                    };
                    assert!(ok != 0 && written == 1, "pipe server write failed");
                }
            });

            let service = WindowsNamedPipePortBackend::new(&name).unwrap();
            let endpoint = service
                .connect(
                    VsockConnectRequest {
                        guest_cid: 3,
                        guest_port: 4002,
                        host_port: 5000,
                    },
                    VsockNotifier::new().unwrap(),
                )
                .unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            while endpoint.connect_state().unwrap() != VsockConnectState::Connected {
                assert!(Instant::now() < deadline, "named-pipe connect timed out");
                std::thread::yield_now();
            }

            let mut round_trips = Vec::with_capacity(ROUNDS);
            for round in 0..ROUNDS {
                let request = [round as u8];
                let sent = Instant::now();
                assert_eq!(endpoint.write(&request).unwrap(), 1);
                let mut reply = [0_u8; 1];
                loop {
                    match endpoint.read(&mut reply) {
                        Ok(1) => break,
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            assert!(
                                sent.elapsed() < Duration::from_secs(2),
                                "named-pipe reply timed out"
                            );
                            std::hint::spin_loop();
                        }
                        result => panic!("unexpected named-pipe read result: {result:?}"),
                    }
                }
                round_trips.push(sent.elapsed());
                assert_eq!(reply, request);
            }
            host.join().unwrap();

            // The median keeps one descheduled round on a busy machine from
            // failing the test; a poll would move every round.
            round_trips.sort();
            let median = round_trips[ROUNDS / 2];
            assert!(
                median >= delay && median < delay + Duration::from_millis(2),
                "server delay {delay:?}: median guest round trip {median:?} is not the delay \
                 plus under 2 ms (all rounds, sorted: {round_trips:?})"
            );
        }
    }
}

/// Hostile cases for the named-pipe backend: streams dropped or shut down with
/// I/O in flight, many streams at once, back-pressure both ways, and pipe
/// server behaviour (zero-length writes, closing after a reply). Every wait is
/// bounded, so a lost wake-up fails a test instead of hanging the job.
#[cfg(test)]
mod hostile_tests {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::thread::JoinHandle;

    use windows_sys::Win32::Foundation::{
        ERROR_BROKEN_PIPE, ERROR_IO_PENDING, ERROR_PIPE_CONNECTED,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        FILE_FLAG_OVERLAPPED, FlushFileBuffers, PIPE_ACCESS_DUPLEX,
    };
    use windows_sys::Win32::System::IO::{GetOverlappedResult, OVERLAPPED};
    use windows_sys::Win32::System::Pipes::{
        ConnectNamedPipe, CreateNamedPipeW, PIPE_READMODE_BYTE, PIPE_TYPE_BYTE,
        PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
    };
    use windows_sys::Win32::System::Threading::{
        CreateEventW, GetCurrentProcess, GetProcessHandleCount,
    };

    use super::*;

    const CLOSED: [i32; 2] = [ERROR_BROKEN_PIPE as i32, ERROR_NO_DATA as i32];

    /// One overlapped pipe-server instance. Reads and writes may run on
    /// different threads at once, as a real host server's do.
    struct Server(HANDLE);

    unsafe impl Send for Server {}
    unsafe impl Sync for Server {}

    impl Server {
        fn create(name: &str) -> Self {
            let wide = wide_null(OsStr::new(name));
            let handle = unsafe {
                CreateNamedPipeW(
                    wide.as_ptr(),
                    PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED,
                    PIPE_TYPE_BYTE | PIPE_READMODE_BYTE | PIPE_WAIT,
                    PIPE_UNLIMITED_INSTANCES,
                    4096,
                    4096,
                    0,
                    std::ptr::null(),
                )
            };
            assert_ne!(handle, INVALID_HANDLE_VALUE, "CreateNamedPipeW {name}");
            Self(handle)
        }

        /// Runs one overlapped operation to its end.
        fn io(&self, start: impl FnOnce(*mut OVERLAPPED) -> i32) -> io::Result<usize> {
            let event = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
            assert!(!event.is_null());
            let mut overlapped: OVERLAPPED = unsafe { std::mem::zeroed() };
            overlapped.hEvent = event;
            let result = (|| {
                if start(&mut overlapped) == 0 {
                    let error = io::Error::last_os_error();
                    if error.raw_os_error() != Some(ERROR_IO_PENDING as i32) {
                        return Err(error);
                    }
                }
                let mut transferred = 0;
                if unsafe { GetOverlappedResult(self.0, &overlapped, &mut transferred, 1) } == 0 {
                    return Err(io::Error::last_os_error());
                }
                Ok(transferred as usize)
            })();
            unsafe { CloseHandle(event) };
            result
        }

        fn accept(&self) {
            match self.io(|overlapped| unsafe { ConnectNamedPipe(self.0, overlapped) }) {
                Ok(_) => {}
                Err(error) if error.raw_os_error() == Some(ERROR_PIPE_CONNECTED as i32) => {}
                Err(error) => panic!("ConnectNamedPipe: {error}"),
            }
        }

        fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
            self.io(|overlapped| unsafe {
                ReadFile(
                    self.0,
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    std::ptr::null_mut(),
                    overlapped,
                )
            })
        }

        fn write(&self, buf: &[u8]) -> io::Result<usize> {
            self.io(|overlapped| unsafe {
                WriteFile(
                    self.0,
                    buf.as_ptr(),
                    buf.len() as u32,
                    std::ptr::null_mut(),
                    overlapped,
                )
            })
        }

        fn read_exact(&self, len: usize) -> Vec<u8> {
            let mut data = vec![0; len];
            let mut filled = 0;
            while filled < len {
                let read = self.read(&mut data[filled..]).expect("server read");
                filled += read;
            }
            data
        }

        fn write_all(&self, data: &[u8]) {
            for chunk in data.chunks(64 * 1024) {
                assert_eq!(self.write(chunk).expect("server write"), chunk.len());
            }
        }

        /// Reads until the client end closes; returns the bytes and the error
        /// that ended the stream.
        fn read_until_closed(&self) -> (Vec<u8>, Option<i32>) {
            let mut data = Vec::new();
            let mut buf = vec![0; 64 * 1024];
            loop {
                match self.read(&mut buf) {
                    Ok(read) => data.extend_from_slice(&buf[..read]),
                    Err(error) => return (data, error.raw_os_error()),
                }
            }
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            unsafe { CloseHandle(self.0) };
        }
    }

    fn pipe_name(test: &str) -> String {
        format!(r"\\.\pipe\msb-vsock-hostile-{test}-{}", std::process::id())
    }

    fn pattern(seed: u8, len: usize) -> Vec<u8> {
        (0..len)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed) ^ (i >> 16) as u8)
            .collect()
    }

    fn connect(service: &WindowsNamedPipePortBackend, port: u32) -> Box<dyn VsockStreamBackend> {
        let endpoint = service
            .connect(
                VsockConnectRequest {
                    guest_cid: 3,
                    guest_port: port,
                    host_port: 5000,
                },
                VsockNotifier::new().unwrap(),
            )
            .unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        while endpoint.connect_state().unwrap() != VsockConnectState::Connected {
            assert!(Instant::now() < deadline, "named-pipe connect timed out");
            std::thread::yield_now();
        }
        endpoint
    }

    fn guest_write_all(endpoint: &dyn VsockStreamBackend, data: &[u8], limit: Duration) {
        let deadline = Instant::now() + limit;
        let mut sent = 0;
        while sent < data.len() {
            match endpoint.write(&data[sent..]) {
                Ok(written) => sent += written,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "guest write stalled at {sent} bytes"
                    );
                    std::thread::yield_now();
                }
                Err(error) => panic!("guest write failed at {sent} bytes: {error}"),
            }
        }
    }

    fn guest_read_exact(endpoint: &dyn VsockStreamBackend, len: usize, limit: Duration) -> Vec<u8> {
        let deadline = Instant::now() + limit;
        let mut data = vec![0; len];
        let mut filled = 0;
        while filled < len {
            match endpoint.read(&mut data[filled..]) {
                Ok(0) => panic!("guest saw end of stream after {filled} of {len} bytes"),
                Ok(read) => filled += read,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "guest read stalled at {filled} of {len}"
                    );
                    std::thread::yield_now();
                }
                Err(error) => panic!("guest read failed at {filled} of {len}: {error}"),
            }
        }
        data
    }

    fn join_within<T>(thread: JoinHandle<T>, limit: Duration, what: &str) -> T {
        let deadline = Instant::now() + limit;
        while !thread.is_finished() {
            assert!(
                Instant::now() < deadline,
                "{what} did not finish within {limit:?}"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        thread.join().unwrap()
    }

    fn handle_count() -> u32 {
        let mut count = 0;
        assert_ne!(
            unsafe { GetProcessHandleCount(GetCurrentProcess(), &mut count) },
            0
        );
        count
    }

    /// Dropping a stream whose worker has a read pending on an idle pipe
    /// closes the pipe at once and frees its peer slot.
    #[test]
    fn dropping_a_stream_with_a_read_pending_closes_the_pipe_at_once() {
        let name = pipe_name("drop-idle");
        let server = Server::create(&name);
        let (dropped_tx, dropped_rx) = mpsc::channel::<Instant>();
        let host = std::thread::spawn(move || {
            server.accept();
            let mut buf = [0_u8; 16];
            let result = server.read(&mut buf);
            let closed_at = Instant::now();
            let dropped_at = dropped_rx.recv().unwrap();
            (
                result.map_err(|e| e.raw_os_error()),
                closed_at.saturating_duration_since(dropped_at),
            )
        });

        let service = WindowsNamedPipePortBackend::with_max_active_peers(&name, 1).unwrap();
        let endpoint = connect(&service, 4100);
        std::thread::sleep(Duration::from_millis(100));
        let dropped_at = Instant::now();
        drop(endpoint);
        dropped_tx.send(dropped_at).unwrap();

        let (result, after_drop) = join_within(host, Duration::from_secs(5), "pipe server");
        assert_eq!(result, Err(Some(ERROR_BROKEN_PIPE as i32)));
        assert!(
            after_drop < Duration::from_secs(1),
            "pipe closed {after_drop:?} after the drop"
        );
        // The only peer slot is free again.
        drop(
            service
                .connect(
                    VsockConnectRequest {
                        guest_cid: 3,
                        guest_port: 4101,
                        host_port: 5000,
                    },
                    VsockNotifier::new().unwrap(),
                )
                .expect("peer slot still taken after the drop"),
        );
    }

    /// The guest reads part of a large reply and drops the stream while the
    /// pipe server is blocked writing the rest (the backend holds its 8 MiB
    /// cap): the server's write fails within a second, it does not hang.
    #[test]
    fn dropping_a_stream_mid_read_unblocks_a_server_stuck_writing() {
        const TOTAL: usize = 32 * 1024 * 1024;
        let name = pipe_name("drop-mid-read");
        let server = Server::create(&name);
        let reply = pattern(5, TOTAL);
        let expected_prefix = reply[..1024 * 1024].to_vec();
        let progress = Arc::new(AtomicUsize::new(0));
        let host_progress = Arc::clone(&progress);
        let host = std::thread::spawn(move || {
            server.accept();
            for chunk in reply.chunks(64 * 1024) {
                if let Err(error) = server.write(chunk) {
                    return (Instant::now(), error.raw_os_error());
                }
                host_progress.fetch_add(chunk.len(), Ordering::SeqCst);
            }
            (Instant::now(), None)
        });

        let service = WindowsNamedPipePortBackend::new(&name).unwrap();
        let endpoint = connect(&service, 4102);
        let prefix = guest_read_exact(&*endpoint, 1024 * 1024, Duration::from_secs(10));
        assert!(
            prefix == expected_prefix,
            "the first MiB of the reply differs"
        );

        // Wait until the server stops making progress: the backend is full.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut last = progress.load(Ordering::SeqCst);
        loop {
            std::thread::sleep(Duration::from_millis(300));
            let now = progress.load(Ordering::SeqCst);
            if now == last {
                break;
            }
            last = now;
            assert!(Instant::now() < deadline, "the server never blocked");
        }
        assert!(
            (MAX_BUFFERED_BYTES..TOTAL).contains(&last),
            "server wrote {last} bytes before blocking: the backend should buffer about 8 MiB"
        );

        let dropped_at = Instant::now();
        drop(endpoint);
        let (ended_at, error) = join_within(host, Duration::from_secs(5), "blocked pipe server");
        assert!(
            error.is_some_and(|code| CLOSED.contains(&code)),
            "server write ended with {error:?}"
        );
        let after = ended_at.saturating_duration_since(dropped_at);
        assert!(
            after < Duration::from_secs(1),
            "server unblocked {after:?} after the drop"
        );
    }

    /// 200 streams open, exchange a request and a reply, and close at once,
    /// three waves in a row through a route capped at 200 peers: every byte
    /// arrives, every pipe closes, every peer slot comes back and no handle
    /// is left behind.
    #[test]
    fn two_hundred_streams_open_echo_and_close_at_once_three_times() {
        const STREAMS: usize = 200;
        const REPLY: usize = 4096;
        let name = pipe_name("many");
        let service = WindowsNamedPipePortBackend::with_max_active_peers(&name, STREAMS).unwrap();
        let baseline = handle_count();

        for wave in 0..3_u8 {
            // One server instance and thread per stream: read the 8-byte id,
            // reply with the id and 4 KiB derived from it, then read until
            // the guest end closes.
            let hosts: Vec<_> = (0..STREAMS)
                .map(|_| {
                    let server = Server::create(&name);
                    std::thread::Builder::new()
                        .stack_size(256 * 1024)
                        .spawn(move || {
                            server.accept();
                            let id = server.read_exact(8);
                            let mut reply = id.clone();
                            reply.extend(pattern(id[0] ^ id[1], REPLY));
                            server.write_all(&reply);
                            let (rest, error) = server.read_until_closed();
                            (id, rest, error)
                        })
                        .unwrap()
                })
                .collect();

            // The guest side is one thread polling every stream, as the
            // libkrun muxer is.
            let endpoints: Vec<_> = (0..STREAMS)
                .map(|i| connect(&service, 10_000 + i as u32))
                .collect();
            let ids: Vec<[u8; 8]> = (0..STREAMS)
                .map(|i| {
                    let mut id = [wave, 0, 0, 0, 0, 0, 0, 0];
                    id[1..3].copy_from_slice(&(i as u16).to_le_bytes());
                    id
                })
                .collect();
            for (endpoint, id) in endpoints.iter().zip(&ids) {
                assert_eq!(endpoint.write(id).unwrap(), 8);
            }
            let mut replies = vec![Vec::new(); STREAMS];
            let deadline = Instant::now() + Duration::from_secs(30);
            let mut buf = [0_u8; 8192];
            while replies.iter().any(|reply| reply.len() < 8 + REPLY) {
                assert!(Instant::now() < deadline, "wave {wave}: replies stalled");
                for (endpoint, reply) in endpoints.iter().zip(&mut replies) {
                    match endpoint.read(&mut buf) {
                        Ok(0) => panic!("wave {wave}: end of stream before the reply"),
                        Ok(read) => reply.extend_from_slice(&buf[..read]),
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                        Err(error) => panic!("wave {wave}: guest read failed: {error}"),
                    }
                }
                std::thread::yield_now();
            }
            for (reply, id) in replies.iter().zip(&ids) {
                let mut expected = id.to_vec();
                expected.extend(pattern(id[0] ^ id[1], REPLY));
                assert!(
                    *reply == expected,
                    "wave {wave}: stream {id:?} got a wrong reply"
                );
            }

            // Every guest closes at once, as on a VM shutdown.
            for endpoint in &endpoints {
                endpoint.shutdown(VsockShutdown::Both).unwrap();
            }
            drop(endpoints);

            let mut seen = Vec::new();
            for host in hosts {
                let (id, rest, error) = join_within(host, Duration::from_secs(10), "pipe server");
                assert!(
                    rest.is_empty(),
                    "wave {wave}: {} stray bytes after the id",
                    rest.len()
                );
                assert_eq!(error, Some(ERROR_BROKEN_PIPE as i32), "wave {wave}");
                seen.push(id);
            }
            seen.sort();
            let mut sent = ids.iter().map(|id| id.to_vec()).collect::<Vec<_>>();
            sent.sort();
            assert_eq!(
                seen, sent,
                "wave {wave}: the servers saw other ids than were sent"
            );
        }

        // Workers are detached: give the last ones time to exit, then the
        // process must hold no more handles than before (200 streams leaking
        // one handle each would add 200).
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let now = handle_count();
            if now <= baseline + 20 {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "handles: {baseline} before 600 streams, {now} after"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// 64 streams each do 300 one-byte round trips at once against an echo
    /// server: no round may stall. A lost wake-up hangs a stream for good
    /// now that the worker waits without a timeout.
    #[test]
    fn ping_pong_on_64_streams_never_stalls() {
        const STREAMS: usize = 64;
        const ROUNDS: usize = 300;
        let name = pipe_name("ping-pong");
        let hosts: Vec<_> = (0..STREAMS)
            .map(|_| {
                let server = Server::create(&name);
                std::thread::Builder::new()
                    .stack_size(256 * 1024)
                    .spawn(move || {
                        server.accept();
                        let mut buf = [0_u8; 1];
                        loop {
                            match server.read(&mut buf) {
                                Ok(1) => assert_eq!(server.write(&buf).unwrap(), 1),
                                Ok(_) => {}
                                Err(error) => return error.raw_os_error(),
                            }
                        }
                    })
                    .unwrap()
            })
            .collect();
        let service = WindowsNamedPipePortBackend::new(&name).unwrap();
        let endpoints: Vec<_> = (0..STREAMS)
            .map(|i| connect(&service, 20_000 + i as u32))
            .collect();

        let mut round = vec![0_usize; STREAMS];
        let mut sent_at = vec![None::<Instant>; STREAMS];
        let mut slowest = Duration::ZERO;
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut buf = [0_u8; 4];
        while round.iter().any(|&done| done < ROUNDS) {
            assert!(Instant::now() < deadline, "rounds done: {round:?}");
            for (i, endpoint) in endpoints.iter().enumerate() {
                if round[i] == ROUNDS {
                    continue;
                }
                let byte = (round[i] as u8) ^ (i as u8);
                match sent_at[i] {
                    None => {
                        assert_eq!(endpoint.write(&[byte]).unwrap(), 1);
                        sent_at[i] = Some(Instant::now());
                    }
                    Some(sent) => match endpoint.read(&mut buf) {
                        Ok(1) => {
                            assert_eq!(buf[0], byte, "stream {i} round {}", round[i]);
                            slowest = slowest.max(sent.elapsed());
                            sent_at[i] = None;
                            round[i] += 1;
                        }
                        Ok(read) => panic!("stream {i}: read {read} bytes, expected 1"),
                        Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                            let waited = sent.elapsed();
                            assert!(
                                waited < Duration::from_secs(2),
                                "stream {i} round {} stalled for {waited:?}",
                                round[i]
                            );
                        }
                        Err(error) => panic!("stream {i}: {error}"),
                    },
                }
            }
            std::thread::yield_now();
        }
        println!("ping-pong: {STREAMS} streams x {ROUNDS} rounds, slowest round {slowest:?}");

        drop(endpoints);
        for host in hosts {
            let error = join_within(host, Duration::from_secs(10), "echo server");
            assert_eq!(error, Some(ERROR_BROKEN_PIPE as i32));
        }
    }

    /// A large reply is arriving when the guest closes: the request still
    /// reaches the server in full and the server's write fails at once
    /// instead of blocking forever. Twice: once after the guest saw the
    /// reply start, once while the guest's own request is still draining.
    #[test]
    fn a_reply_arriving_while_the_guest_closes_neither_hangs_nor_loses_the_request() {
        const REPLY: usize = 32 * 1024 * 1024;
        for (round, request_len, wait_for_reply) in
            [(0_u8, 64 * 1024, true), (1, 512 * 1024, false)]
        {
            let name = pipe_name(&format!("reply-on-close-{round}"));
            let server = Arc::new(Server::create(&name));
            let request = pattern(round, request_len);
            let host_reader = {
                let server = Arc::clone(&server);
                std::thread::spawn(move || {
                    server.accept();
                    server.read_until_closed()
                })
            };
            let service = WindowsNamedPipePortBackend::new(&name).unwrap();
            let endpoint = connect(&service, 4103);
            let host_writer = {
                let server = Arc::clone(&server);
                std::thread::spawn(move || {
                    for chunk in pattern(9, REPLY).chunks(64 * 1024) {
                        if let Err(error) = server.write(chunk) {
                            return (Instant::now(), error.raw_os_error());
                        }
                    }
                    (Instant::now(), None)
                })
            };

            guest_write_all(&*endpoint, &request, Duration::from_secs(10));
            if wait_for_reply {
                guest_read_exact(&*endpoint, 1, Duration::from_secs(10));
            }
            endpoint.shutdown(VsockShutdown::Both).unwrap();
            let closed_at = Instant::now();
            drop(endpoint);

            let (received, error) =
                join_within(host_reader, Duration::from_secs(10), "pipe server reader");
            assert_eq!(
                received.len(),
                request.len(),
                "round {round}: request length"
            );
            assert!(received == request, "round {round}: request bytes differ");
            assert_eq!(error, Some(ERROR_BROKEN_PIPE as i32), "round {round}");
            let (ended_at, error) =
                join_within(host_writer, Duration::from_secs(10), "pipe server writer");
            assert!(
                error.is_some_and(|code| CLOSED.contains(&code)),
                "round {round}: server reply write ended with {error:?}"
            );
            let after = ended_at.saturating_duration_since(closed_at);
            assert!(
                after < Duration::from_secs(2),
                "round {round}: writer ended {after:?} after the close"
            );
        }
    }

    /// A guest shutdown of both directions while the worker has a read
    /// pending and nothing queued closes the pipe at once, before the drop.
    #[test]
    fn shutdown_while_a_read_is_pending_closes_the_pipe() {
        let name = pipe_name("shutdown-pending-read");
        let server = Server::create(&name);
        let host = std::thread::spawn(move || {
            server.accept();
            let mut buf = [0_u8; 16];
            let result = server.read(&mut buf).map_err(|e| e.raw_os_error());
            (result, Instant::now())
        });
        let service = WindowsNamedPipePortBackend::new(&name).unwrap();
        let endpoint = connect(&service, 4104);
        std::thread::sleep(Duration::from_millis(100));

        let shut_at = Instant::now();
        endpoint.shutdown(VsockShutdown::Both).unwrap();
        let (result, closed_at) = join_within(host, Duration::from_secs(5), "pipe server");
        assert_eq!(result, Err(Some(ERROR_BROKEN_PIPE as i32)));
        let after = closed_at.saturating_duration_since(shut_at);
        assert!(
            after < Duration::from_secs(1),
            "pipe closed {after:?} after the shutdown"
        );

        let mut buf = [0_u8; 4];
        assert_eq!(endpoint.read(&mut buf).unwrap(), 0);
        assert_eq!(
            endpoint.write(b"x").unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    /// After a read shutdown the guest gets end of stream, not bytes the
    /// server sends later, and its own writes still reach the server.
    #[test]
    fn read_shutdown_hides_later_host_bytes_but_guest_writes_still_flow() {
        let name = pipe_name("read-shutdown");
        let server = Server::create(&name);
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let host = std::thread::spawn(move || {
            server.accept();
            go_rx.recv().unwrap();
            server.write_all(b"late");
            let after = server.read_exact(5);
            let (rest, error) = server.read_until_closed();
            (after, rest, error)
        });
        let service = WindowsNamedPipePortBackend::new(&name).unwrap();
        let endpoint = connect(&service, 4105);
        std::thread::sleep(Duration::from_millis(50));

        endpoint.shutdown(VsockShutdown::Read).unwrap();
        go_tx.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(200));
        let mut buf = [0_u8; 8];
        assert_eq!(
            endpoint.read(&mut buf).unwrap(),
            0,
            "bytes after the read shutdown"
        );
        guest_write_all(&*endpoint, b"after", Duration::from_secs(5));
        std::thread::sleep(Duration::from_millis(100));
        drop(endpoint);

        let (after, rest, error) = join_within(host, Duration::from_secs(5), "pipe server");
        assert_eq!(after, b"after");
        assert!(rest.is_empty());
        assert_eq!(error, Some(ERROR_BROKEN_PIPE as i32));
    }

    /// A zero-length server write is not end of stream: the guest gets the
    /// bytes that follow it.
    #[test]
    fn a_zero_length_reply_is_not_end_of_stream() {
        let name = pipe_name("zero-length");
        let server = Server::create(&name);
        let host = std::thread::spawn(move || {
            server.accept();
            assert_eq!(server.write(&[]).unwrap(), 0);
            std::thread::sleep(Duration::from_millis(50));
            assert_eq!(server.write(&[]).unwrap(), 0);
            server.write_all(b"after");
            server.read_until_closed()
        });
        let service = WindowsNamedPipePortBackend::new(&name).unwrap();
        let endpoint = connect(&service, 4106);

        let reply = guest_read_exact(&*endpoint, 5, Duration::from_secs(5));
        assert_eq!(reply, b"after");
        let mut buf = [0_u8; 8];
        assert_eq!(
            endpoint.read(&mut buf).unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        guest_write_all(&*endpoint, b"ok", Duration::from_secs(5));
        endpoint.shutdown(VsockShutdown::Both).unwrap();
        drop(endpoint);

        let (received, error) = join_within(host, Duration::from_secs(5), "pipe server");
        assert_eq!(received, b"ok");
        assert_eq!(error, Some(ERROR_BROKEN_PIPE as i32));
    }

    /// The server sends a 3 MiB reply and closes its end: the guest gets
    /// every byte, then end of stream.
    #[test]
    fn host_close_after_a_reply_delivers_every_byte_then_end_of_stream() {
        const LEN: usize = 3 * 1024 * 1024 + 7;
        let name = pipe_name("host-close");
        let server = Server::create(&name);
        let reply = pattern(3, LEN);
        let host_reply = reply.clone();
        let host = std::thread::spawn(move || {
            server.accept();
            server.write_all(&host_reply);
            assert_ne!(unsafe { FlushFileBuffers(server.0) }, 0);
            drop(server);
        });
        let service = WindowsNamedPipePortBackend::new(&name).unwrap();
        let endpoint = connect(&service, 4107);

        let received = guest_read_exact(&*endpoint, LEN, Duration::from_secs(20));
        assert!(received == reply, "reply bytes differ");
        join_within(host, Duration::from_secs(5), "pipe server");
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut buf = [0_u8; 8];
        loop {
            match endpoint.read(&mut buf) {
                Ok(0) => break,
                Ok(read) => panic!("{read} bytes after the end of the reply"),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "no end of stream after the server closed"
                    );
                    std::thread::yield_now();
                }
                Err(error) => panic!("guest read after the server closed: {error}"),
            }
        }
    }

    /// 16 MiB each way at once, with a 4 KiB pipe buffer: neither direction
    /// may wait for the other (a worker that blocks in a write while the
    /// server blocks in its own write deadlocks here).
    #[test]
    fn both_directions_at_full_speed_do_not_deadlock() {
        const LEN: usize = 16 * 1024 * 1024;
        let name = pipe_name("both-ways");
        let server = Arc::new(Server::create(&name));
        let up = pattern(1, LEN);
        let down = pattern(2, LEN);
        let host_reader = {
            let server = Arc::clone(&server);
            std::thread::spawn(move || {
                server.accept();
                server.read_exact(LEN)
            })
        };
        let service = WindowsNamedPipePortBackend::new(&name).unwrap();
        let endpoint = connect(&service, 4108);
        let host_writer = {
            let server = Arc::clone(&server);
            let down = down.clone();
            std::thread::spawn(move || server.write_all(&down))
        };

        let deadline = Instant::now() + Duration::from_secs(60);
        let mut sent = 0;
        let mut received = Vec::with_capacity(LEN);
        let mut buf = vec![0_u8; 64 * 1024];
        while sent < LEN || received.len() < LEN {
            assert!(
                Instant::now() < deadline,
                "stalled: sent {sent} of {LEN}, received {} of {LEN}",
                received.len()
            );
            if sent < LEN {
                match endpoint.write(&up[sent..]) {
                    Ok(written) => sent += written,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {}
                    Err(error) => panic!("guest write: {error}"),
                }
            }
            match endpoint.read(&mut buf) {
                Ok(0) => panic!("end of stream after {} bytes", received.len()),
                Ok(read) => received.extend_from_slice(&buf[..read]),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => std::thread::yield_now(),
                Err(error) => panic!("guest read: {error}"),
            }
        }
        assert!(received == down, "host-to-guest bytes differ");
        join_within(host_writer, Duration::from_secs(10), "pipe server writer");
        let uploaded = join_within(host_reader, Duration::from_secs(10), "pipe server reader");
        assert!(uploaded == up, "guest-to-host bytes differ");
    }

    /// The server answers early and closes while the guest is still sending
    /// a large body (a 413, an auth refusal): the guest still reads the whole
    /// reply, then end of stream. Its own writes fail with a broken pipe.
    #[test]
    fn an_early_host_reply_that_closes_during_an_upload_reaches_the_guest() {
        const REPLY: &[u8] = b"HTTP/1.1 413 Payload Too Large\r\ncontent-length: 0\r\n\r\n";
        let name = pipe_name("early-reply");
        let server = Server::create(&name);
        let host = std::thread::spawn(move || {
            server.accept();
            server.read_exact(1024);
            server.write_all(REPLY);
            assert_ne!(unsafe { FlushFileBuffers(server.0) }, 0);
            drop(server);
        });
        let service = WindowsNamedPipePortBackend::new(&name).unwrap();
        let endpoint = connect(&service, 4109);

        let upload = pattern(5, 10 * 1024 * 1024);
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut sent = 0;
        while sent < upload.len() {
            assert!(Instant::now() < deadline, "upload stalled at {sent}");
            match endpoint.write(&upload[sent..]) {
                Ok(written) => sent += written,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => std::thread::yield_now(),
                Err(_) => break,
            }
        }
        join_within(host, Duration::from_secs(5), "pipe server");

        let reply = guest_read_exact(&*endpoint, REPLY.len(), Duration::from_secs(5));
        assert_eq!(reply, REPLY);
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut buf = [0_u8; 8];
        loop {
            match endpoint.read(&mut buf) {
                Ok(0) => break,
                Ok(read) => panic!("{read} bytes after the reply"),
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "no end of stream after the reply"
                    );
                    std::thread::yield_now();
                }
                Err(error) => panic!("guest read after the reply: {error}"),
            }
        }
    }

    /// After a read shutdown the worker still notices the server closing, so
    /// the guest's next write fails without a failed write telling it first.
    #[test]
    fn a_host_close_after_a_read_shutdown_is_noticed_without_a_guest_write() {
        let name = pipe_name("close-after-read-shutdown");
        let server = Server::create(&name);
        let (close_tx, close_rx) = mpsc::channel::<()>();
        let host = std::thread::spawn(move || {
            server.accept();
            close_rx.recv().unwrap();
            drop(server);
        });
        let service = WindowsNamedPipePortBackend::new(&name).unwrap();
        let endpoint = connect(&service, 4110);

        endpoint.shutdown(VsockShutdown::Read).unwrap();
        std::thread::sleep(Duration::from_millis(50));
        close_tx.send(()).unwrap();
        join_within(host, Duration::from_secs(5), "pipe server");
        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(
            endpoint.write(b"x").unwrap_err().kind(),
            io::ErrorKind::BrokenPipe
        );
    }

    /// A zero-length guest write succeeds with a count of 0.
    #[test]
    fn a_zero_length_guest_write_is_not_would_block() {
        let name = pipe_name("zero-write");
        let server = Server::create(&name);
        let host = std::thread::spawn(move || {
            server.accept();
            server.read_until_closed()
        });
        let service = WindowsNamedPipePortBackend::new(&name).unwrap();
        let endpoint = connect(&service, 4111);

        assert_eq!(endpoint.write(&[]).unwrap(), 0);
        endpoint.shutdown(VsockShutdown::Both).unwrap();
        drop(endpoint);
        let (received, _) = join_within(host, Duration::from_secs(5), "pipe server");
        assert!(received.is_empty());
    }
}
