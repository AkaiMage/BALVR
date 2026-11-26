//! On-demand localhost IPC bridge between a VR session (`balvr_server_core`) and the
//! `balvr_desktop_streamer --overlay` sidecar process.
//!
//! Zero cost when unused: the sidecar is only spawned when the headset first activates the in-VR
//! overlay (`DesktopOverlayActive(true)`). When deactivated (`DesktopOverlayActive(false)`), the
//! sidecar pauses capture/encoding immediately and resumes instantly on next activation.

use crate::{ConnectionContext, FILESYSTEM_LAYOUT};
use balvr_common::{error, info, parking_lot::Mutex, warn};
use balvr_filesystem as afs;
use balvr_packets::{
    DecoderInitializationConfig, ServerControlPacket,
    overlay_ipc::{self, OverlayIpcFromServer, OverlayIpcToServer, OverlayServerInit},
};
use std::{
    io::{BufReader, BufWriter},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
    sync::{Arc, atomic::Ordering},
    thread::{self, JoinHandle},
    time::Duration,
};

struct ActiveSidecar {
    child: Child,
    writer: Arc<Mutex<BufWriter<TcpStream>>>,
    reader_thread: Option<JoinHandle<()>>,
}

pub struct OverlayBridge {
    ctx: Arc<ConnectionContext>,
    init: OverlayServerInit,
    sidecar: Option<ActiveSidecar>,
}

impl OverlayBridge {
    pub fn new(ctx: Arc<ConnectionContext>, init: OverlayServerInit) -> Self {
        Self {
            ctx,
            init,
            sidecar: None,
        }
    }

    pub fn set_active(&mut self, active: bool) {
        if active && self.sidecar.is_none() {
            if let Err(e) = self.spawn_sidecar() {
                error!("Failed to start VR overlay desktop sidecar: {e}");
                return;
            }
        }
        if self.sidecar.is_some() {
            self.send(&OverlayIpcFromServer::SetActive(active));
        }
    }

    pub fn send(&mut self, msg: &OverlayIpcFromServer) {
        let write_err = {
            let Some(sidecar) = &self.sidecar else {
                return;
            };
            overlay_ipc::write_from_server(&mut *sidecar.writer.lock(), msg).err()
        };
        if let Some(e) = write_err {
            warn!("VR overlay sidecar IPC write failed: {e}");
            self.stop_sidecar();
        }
    }

    fn spawn_sidecar(&mut self) -> std::io::Result<()> {
        let Some(layout) = FILESYSTEM_LAYOUT.get() else {
            return Err(std::io::Error::other("filesystem layout not initialized"));
        };
        let exe = layout
            .executables_dir
            .join(afs::exec_fname("balvr_desktop_streamer"));
        if !exe.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("desktop streamer binary not found at {}", exe.display()),
            ));
        }

        let listener = TcpListener::bind("127.0.0.1:0")?;
        let port = listener.local_addr()?.port();

        let mut cmd = Command::new(&exe);
        cmd.args(["--overlay", "--overlay-port", &port.to_string()]);
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = cmd.spawn()?;
        info!(
            "Spawned VR overlay desktop sidecar (pid {}, port {port})",
            child.id()
        );

        // Wait up to 5 seconds for the sidecar to connect back.
        listener.set_nonblocking(true)?;
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let stream = loop {
            match listener.accept() {
                Ok((stream, _)) => break stream,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    if std::time::Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return Err(std::io::Error::new(
                            std::io::ErrorKind::TimedOut,
                            "timed out waiting for overlay sidecar to connect",
                        ));
                    }
                    thread::sleep(Duration::from_millis(20));
                }
                Err(e) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(e);
                }
            }
        };
        stream.set_nonblocking(false)?;
        let _ = stream.set_nodelay(true);

        let read_stream = stream.try_clone()?;
        let writer = Arc::new(Mutex::new(BufWriter::new(stream)));
        overlay_ipc::write_from_server(
            &mut *writer.lock(),
            &OverlayIpcFromServer::Start(self.init.clone()),
        )?;

        let ctx = Arc::clone(&self.ctx);
        let reader_writer = Arc::clone(&writer);
        let reader_thread = thread::spawn(move || {
            let mut reader = BufReader::new(read_stream);
            while let Ok(msg) = overlay_ipc::read_to_server(&mut reader) {
                match msg {
                    OverlayIpcToServer::Streams(streams) => {
                        ctx.desktop_control.lock().publish_streams(streams);
                    }
                    OverlayIpcToServer::Players(states) => {
                        ctx.desktop_control
                            .lock()
                            .send(&ServerControlPacket::DesktopPlayerStates(states));
                    }
                    OverlayIpcToServer::ShowSource(show) => {
                        ctx.desktop_control
                            .lock()
                            .send(&ServerControlPacket::DesktopShowSource(show));
                    }
                    OverlayIpcToServer::PcCompositeTextures(textures) => {
                        info!(
                            "VR overlay PC composite textures updated: {} texture(s)",
                            textures.len()
                        );
                        crate::set_pc_composite_textures(textures);
                    }
                    OverlayIpcToServer::DecoderConfig {
                        stream,
                        codec,
                        config_nal,
                    } => {
                        ctx.desktop_control.lock().set_decoder_config(
                            stream,
                            DecoderInitializationConfig {
                                codec,
                                config_buffer: config_nal,
                                ext_str: String::new(),
                            },
                        );
                    }
                    OverlayIpcToServer::Video {
                        stream,
                        timestamp_us,
                        is_idr,
                        is_frame_complete,
                        foveation_center,
                        nal,
                    } => {
                        let avoid_video_glitching = crate::HOT_SETTINGS
                            .avoid_video_glitching
                            .load(Ordering::Relaxed);
                        if let Some(outcome) = ctx.desktop_video.lock().send(
                            stream,
                            Duration::from_micros(timestamp_us),
                            is_idr,
                            is_frame_complete,
                            foveation_center,
                            nal,
                            avoid_video_glitching,
                        ) && outcome.request_idr
                        {
                            let _ = overlay_ipc::write_from_server(
                                &mut *reader_writer.lock(),
                                &OverlayIpcFromServer::DesktopRequestIdr(stream),
                            );
                        }
                    }
                }
            }
            crate::set_pc_composite_textures(Vec::new());
            info!("VR overlay desktop sidecar disconnected");
        });

        self.sidecar = Some(ActiveSidecar {
            child,
            writer,
            reader_thread: Some(reader_thread),
        });
        Ok(())
    }

    fn stop_sidecar(&mut self) {
        let Some(mut sidecar) = self.sidecar.take() else {
            return;
        };
        let _ = overlay_ipc::write_from_server(
            &mut *sidecar.writer.lock(),
            &OverlayIpcFromServer::Shutdown,
        );
        drop(sidecar.writer);
        if let Some(handle) = sidecar.reader_thread.take() {
            let _ = handle.join();
        }
        let _ = sidecar.child.kill();
        let _ = sidecar.child.wait();
    }
}

impl Drop for OverlayBridge {
    fn drop(&mut self) {
        self.stop_sidecar();
    }
}
