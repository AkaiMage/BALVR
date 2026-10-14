//! Client end of the compositor pipe. The runtime DLL uses this and does not own the headset.

use std::{
    ffi::c_void,
    fs::File,
    io::{self, Read, Write},
    os::windows::io::FromRawHandle,
    time::Duration,
};

use windows::{
    Win32::{
        Foundation::{GENERIC_READ, GENERIC_WRITE},
        Storage::FileSystem::{
            CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING,
        },
        System::Pipes::WaitNamedPipeW,
    },
    core::PCWSTR,
};

use crate::protocol::{
    self, HelloAck, PoseMsg, Submit, WaitFrameResult, HELLO, HELLO_ACK, LOCATE_HEAD, POSE,
    SHUTDOWN, SUBMIT, SUBMIT_ACK, WAIT_FRAME, WAIT_FRAME_RESULT,
};

pub struct SendHandle {
    pub pid: u32,
}

pub struct CompositorLink {
    file: File,
    pub ack: HelloAck,
}

impl CompositorLink {
    pub fn connect() -> io::Result<Self> {
        let wide: Vec<u16> = protocol::PIPE_NAME
            .encode_utf16()
            .chain(std::iter::once(0))
            .collect();
        let name = PCWSTR(wide.as_ptr());
        let started = std::time::Instant::now();
        let handle = loop {
            unsafe { WaitNamedPipeW(name, 500).ok() };
            match unsafe {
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
                Ok(handle) => break handle,
                Err(error) => {
                    if started.elapsed() > Duration::from_secs(10) {
                        return Err(io::Error::other(format!(
                            "ALVR OpenXR compositor is not running ({error}). Launch it from the dashboard."
                        )));
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        };
        let mut file = unsafe { File::from_raw_handle(handle.0 as *mut c_void) };
        protocol::write_packet(&mut file, HELLO, &protocol::encode_hello())?;
        let (tag, payload) = protocol::read_packet(&mut file)?;
        if tag != HELLO_ACK {
            return Err(io::Error::other("compositor hello ack missing"));
        }
        let ack = protocol::decode_hello_ack(&payload)?;
        if ack.version != protocol::PROTOCOL_VERSION {
            return Err(io::Error::other(format!(
                "compositor protocol {} != {}",
                ack.version,
                protocol::PROTOCOL_VERSION
            )));
        }
        Ok(Self { file, ack })
    }

    pub fn compositor(&self) -> SendHandle {
        SendHandle { pid: self.ack.pid }
    }

    pub fn wait_frame(&mut self) -> io::Result<WaitFrameResult> {
        protocol::write_packet(&mut self.file, WAIT_FRAME, &[])?;
        let (tag, payload) = protocol::read_packet(&mut self.file)?;
        if tag != WAIT_FRAME_RESULT {
            return Err(io::Error::other("unexpected wait-frame reply"));
        }
        protocol::decode_wait_frame_result(&payload)
    }

    pub fn locate_head(&mut self) -> io::Result<PoseMsg> {
        protocol::write_packet(&mut self.file, LOCATE_HEAD, &[])?;
        let (tag, payload) = protocol::read_packet(&mut self.file)?;
        if tag != POSE {
            return Err(io::Error::other("unexpected pose reply"));
        }
        protocol::decode_pose(&payload)
    }

    pub fn submit(&mut self, submit: &Submit) -> io::Result<bool> {
        protocol::write_packet(&mut self.file, SUBMIT, &protocol::encode_submit(submit))?;
        let (tag, payload) = protocol::read_packet(&mut self.file)?;
        if tag != SUBMIT_ACK || payload.is_empty() {
            return Err(io::Error::other("unexpected submit reply"));
        }
        Ok(payload[0] != 0)
    }

    pub fn shutdown(&mut self) -> io::Result<()> {
        protocol::write_packet(&mut self.file, SHUTDOWN, &[])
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
