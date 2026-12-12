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
    ERROR_PIPE_BUSY, ERROR_PIPE_NOT_CONNECTED, GENERIC_READ, GENERIC_WRITE, HANDLE,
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
                let read_len = if state.read_shutdown || self.read.pending {
                    0
                } else {
                    MAX_BUFFERED_BYTES
                        .saturating_sub(state.incoming.len())
                        .min(IO_CHUNK_SIZE)
                };
                (start_write, read_len)
            };

            if start_write && let Err(error) = self.write.start_write(self.pipe.raw()) {
                self.shared.fail(error);
                return;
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
                Err(error) => {
                    self.shared.fail(error);
                    return;
                }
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
        match error.raw_os_error() {
            Some(code)
                if code == ERROR_BROKEN_PIPE as i32 || code == ERROR_PIPE_NOT_CONNECTED as i32 =>
            {
                self.shared.close()
            }
            _ => self.shared.fail(error),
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
        if let ConnectionState::Failed(error) = &state.connection {
            return Err(error.to_io_error());
        }
        if state.incoming.is_empty() {
            return if state.read_shutdown {
                Ok(0)
            } else {
                Err(io::Error::from(io::ErrorKind::WouldBlock))
            };
        }

        let count = buf.len().min(state.incoming.len());
        for slot in &mut buf[..count] {
            *slot = state.incoming.pop_front().unwrap();
        }
        drop(state);
        self.shared.wake_worker.set();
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
        // A terminating worker wakes, cancels its own pending pipe I/O and
        // exits, so dropping a guest connection cannot strand a thread outside
        // the peer limit even when the pipe server stopped reading.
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
