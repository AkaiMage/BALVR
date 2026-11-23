//! Client end of the compositor pipe. The runtime DLL uses this and does not own the headset.

use std::{
    ffi::c_void,
    fs::File,
    io::{self, Read, Write},
    os::windows::io::FromRawHandle,
    path::PathBuf,
    time::Duration,
};

use windows::{
    Win32::{
        Foundation::{
            CloseHandle, ERROR_ALREADY_EXISTS, GENERIC_READ, GENERIC_WRITE, GetLastError, HMODULE,
        },
        Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        },
        System::{
            LibraryLoader::{
                GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS,
                GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT, GetModuleFileNameW,
                GetModuleHandleExW,
            },
            Pipes::WaitNamedPipeW,
            Threading::{CreateMutexW, GetCurrentProcessId, ReleaseMutex, WaitForSingleObject},
        },
    },
    core::PCWSTR,
};

use crate::protocol::{
    self, CONTROLLERS, CONTROLLERS_RESULT, ControllersMsg, HAPTICS, HAPTICS_ACK, HELLO, HELLO_ACK,
    HapticsMsg, HelloAck, IMAGES_RELEASED, IMAGES_SHARED, IMAGES_SHARED_ACK, REQUEST_REFRESH_RATE,
    REQUEST_REFRESH_RATE_ACK, SHUTDOWN, SUBMIT, SUBMIT_ACK, SharedImageHandle, Submit, WAIT_FRAME,
    WAIT_FRAME_RESULT, WaitFrameResult,
};

pub struct CompositorLink {
    file: File,
    send_buf: Vec<u8>,
    response: Vec<u8>,
    pub ack: HelloAck,
}

fn pipe_name() -> Vec<u16> {
    protocol::PIPE_NAME
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect()
}

/// True when a pipe instance is free to connect. A 1ms timeout (ERROR_SEM_TIMEOUT) is not
/// proof the pipe exists: WaitNamedPipe can leave that code when nothing is listening.
fn compositor_pipe_present() -> bool {
    let wide = pipe_name();
    unsafe { WaitNamedPipeW(PCWSTR(wide.as_ptr()), 1) }.as_bool()
}

const MAX_CONNECT_LOG_BYTES: u64 = 256 * 1024;

fn connect_log_path() -> PathBuf {
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        let dir = PathBuf::from(local).join("BALVR").join("logs");
        if std::fs::create_dir_all(&dir).is_ok() {
            return dir.join("openxr_connect.log");
        }
    }
    std::env::temp_dir().join("balvr_openxr_connect.log")
}

pub(crate) fn trace_runtime(message: &str) {
    let message = format!("pid {}: {message}", unsafe { GetCurrentProcessId() });
    eprintln!("BALVR OpenXR: {message}");
    let path = connect_log_path();
    let truncate = std::fs::metadata(&path)
        .map(|meta| meta.len() >= MAX_CONNECT_LOG_BYTES)
        .unwrap_or(false);
    let line = format!("{message}\r\n");
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).write(true);
    if truncate {
        opts.truncate(true);
    } else {
        opts.append(true);
    }
    let _ = opts.open(path).and_then(|mut file| {
        use std::io::Write;
        file.write_all(line.as_bytes())
    });
}

fn runtime_directory() -> Option<PathBuf> {
    unsafe {
        let mut module = HMODULE::default();
        GetModuleHandleExW(
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            PCWSTR(runtime_directory as *const () as *const u16),
            &mut module,
        )
        .ok()?;
        let mut buffer = vec![0u16; 4096];
        let length = GetModuleFileNameW(Some(module), &mut buffer) as usize;
        if length == 0 || length >= buffer.len() {
            return None;
        }
        Some(
            PathBuf::from(String::from_utf16_lossy(&buffer[..length]))
                .parent()?
                .to_owned(),
        )
    }
}

fn wide_name(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(std::iter::once(0)).collect()
}

/// The compositor holds this mutex until it exits. Creating it here only tests that.
fn compositor_already_running() -> bool {
    let name = wide_name(r"Local\BALVROpenXRCompositorAlive");
    let handle = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) };
    let running = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
    if let Ok(handle) = handle {
        unsafe { CloseHandle(handle).ok() };
    }
    running
}

fn spawn_compositor() {
    let Some(dir) = runtime_directory() else {
        eprintln!("BALVR OpenXR: could not locate the runtime DLL");
        return;
    };
    let exe = dir.join("balvr_xr_compositor.exe");
    if !exe.exists() {
        eprintln!("BALVR OpenXR: compositor missing at {}", exe.display());
        return;
    }
    match std::process::Command::new(&exe).current_dir(&dir).spawn() {
        Ok(child) => eprintln!(
            "BALVR OpenXR: started compositor {} (pid {})",
            exe.display(),
            child.id()
        ),
        Err(error) => eprintln!("BALVR OpenXR: could not start compositor: {error}"),
    }
}

/// Games load only this DLL. If the dashboard did not start the compositor (SteamVR launches stop
/// it), start the exe that sits beside the DLL so the game does not become the server.
fn ensure_compositor() {
    if compositor_pipe_present() || compositor_already_running() {
        return;
    }
    let name = wide_name(r"Local\BALVROpenXRCompositorStart");
    let Ok(start) = (unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr())) }) else {
        return;
    };
    unsafe { WaitForSingleObject(start, 0xFFFFFFFF) };
    if !compositor_pipe_present() && !compositor_already_running() {
        spawn_compositor();
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while !compositor_pipe_present() && std::time::Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    unsafe {
        ReleaseMutex(start).ok();
        CloseHandle(start).ok();
    }
}

impl CompositorLink {
    pub fn connect() -> io::Result<Self> {
        match Self::connect_inner() {
            Ok(link) => {
                trace_runtime("connect: hello ok");
                Ok(link)
            }
            Err(error) => {
                trace_runtime(&format!("connect failed: {error}"));
                Err(error)
            }
        }
    }

    fn connect_inner() -> io::Result<Self> {
        trace_runtime("connect: start");
        ensure_compositor();
        let wide = pipe_name();
        let name = PCWSTR(wide.as_ptr());
        let started = std::time::Instant::now();
        loop {
            let _ = unsafe { WaitNamedPipeW(name, 500) };
            let handle = match unsafe {
                CreateFileW(
                    name,
                    GENERIC_READ.0 | GENERIC_WRITE.0,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    None,
                    OPEN_EXISTING,
                    FILE_ATTRIBUTE_NORMAL,
                    None,
                )
            } {
                Ok(handle) => handle,
                Err(error) => {
                    if started.elapsed() > Duration::from_secs(10) {
                        return Err(io::Error::other(format!(
                            "BALVR OpenXR compositor did not start ({error})"
                        )));
                    }
                    // The previous compositor may have hit its idle exit right after our initial
                    // check; respawn it if it is now gone.
                    if !compositor_pipe_present() && !compositor_already_running() {
                        ensure_compositor();
                    }
                    std::thread::sleep(Duration::from_millis(50));
                    continue;
                }
            };
            let mut file = unsafe { File::from_raw_handle(handle.0 as *mut c_void) };
            let mut response = Vec::new();
            let handshake = (|| -> io::Result<HelloAck> {
                protocol::write_packet(&mut file, HELLO, &protocol::encode_hello())?;
                let tag = protocol::read_packet(&mut file, &mut response)?;
                if tag != HELLO_ACK {
                    return Err(io::Error::other("compositor hello ack missing"));
                }
                let ack = protocol::decode_hello_ack(&response)?;
                if ack.version != protocol::PROTOCOL_VERSION {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!(
                            "compositor protocol {} != {}",
                            ack.version,
                            protocol::PROTOCOL_VERSION
                        ),
                    ));
                }
                Ok(ack)
            })();
            match handshake {
                Ok(ack) => {
                    return Ok(Self {
                        file,
                        send_buf: Vec::new(),
                        response,
                        ack,
                    });
                }
                Err(error) if error.kind() == io::ErrorKind::InvalidData => return Err(error),
                Err(error) => {
                    // Retry if the compositor closed the pipe mid-handshake during idle shutdown.
                    if started.elapsed() > Duration::from_secs(10) {
                        return Err(error);
                    }
                    drop(file);
                    if !compositor_pipe_present() && !compositor_already_running() {
                        ensure_compositor();
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        }
    }

    pub fn wait_frame(&mut self) -> io::Result<WaitFrameResult> {
        protocol::write_packet(&mut self.file, WAIT_FRAME, &[])?;
        let tag = protocol::read_packet(&mut self.file, &mut self.response)?;
        if tag != WAIT_FRAME_RESULT {
            return Err(io::Error::other("unexpected wait-frame reply"));
        }
        protocol::decode_wait_frame_result(&self.response)
    }

    pub fn submit(&mut self, submit: &Submit) -> io::Result<bool> {
        protocol::encode_submit_into(submit, &mut self.send_buf);
        protocol::write_packet(&mut self.file, SUBMIT, &self.send_buf)?;
        let tag = protocol::read_packet(&mut self.file, &mut self.response)?;
        if tag != SUBMIT_ACK || self.response.len() != 1 {
            return Err(io::Error::other("unexpected submit reply"));
        }
        Ok(self.response[0] != 0)
    }

    pub fn controllers(&mut self) -> io::Result<ControllersMsg> {
        protocol::write_packet(&mut self.file, CONTROLLERS, &[])?;
        let tag = protocol::read_packet(&mut self.file, &mut self.response)?;
        if tag != CONTROLLERS_RESULT {
            return Err(io::Error::other("unexpected controller reply"));
        }
        protocol::decode_controllers(&self.response)
    }

    pub fn haptics(&mut self, msg: &HapticsMsg) -> io::Result<()> {
        protocol::encode_haptics_into(msg, &mut self.send_buf);
        protocol::write_packet(&mut self.file, HAPTICS, &self.send_buf)?;
        let tag = protocol::read_packet(&mut self.file, &mut self.response)?;
        if tag != HAPTICS_ACK {
            return Err(io::Error::other("unexpected haptics reply"));
        }
        Ok(())
    }

    /// The game retains its original handles; the compositor owns duplicates for this connection.
    pub fn share_images(&mut self, handles: &[SharedImageHandle]) -> io::Result<()> {
        protocol::write_packet(
            &mut self.file,
            IMAGES_SHARED,
            &protocol::encode_handles(handles),
        )?;
        let tag = protocol::read_packet(&mut self.file, &mut self.response)?;
        if tag != IMAGES_SHARED_ACK {
            return Err(io::Error::other("unexpected image registration reply"));
        }
        Ok(())
    }

    pub fn release_images(&mut self, handles: &[SharedImageHandle]) -> io::Result<()> {
        protocol::write_packet(
            &mut self.file,
            IMAGES_RELEASED,
            &protocol::encode_handles(handles),
        )
    }

    pub fn shutdown(&mut self) -> io::Result<()> {
        protocol::write_packet(&mut self.file, SHUTDOWN, &[])
    }

    pub fn request_refresh_rate(&mut self, rate: f32) -> io::Result<bool> {
        protocol::write_packet(&mut self.file, REQUEST_REFRESH_RATE, &rate.to_le_bytes())?;
        let tag = protocol::read_packet(&mut self.file, &mut self.response)?;
        if tag != REQUEST_REFRESH_RATE_ACK || self.response.len() != 1 {
            return Err(io::Error::other("unexpected refresh rate reply"));
        }
        Ok(self.response[0] != 0)
    }
}

impl Read for CompositorLink {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.file.read(buf)
    }
}

impl Write for CompositorLink {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}
