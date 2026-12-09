use crate::{CONTROL_PORT, LOCAL_IP};
use balvr_common::{
    ConResult, HandleTryAgain, ToCon,
    anyhow::{Result, ensure},
    con_bail,
};
use balvr_session::{DscpTos, SocketBufferConfig};
use bincode::config;
use serde::{Serialize, de::DeserializeOwned};
use std::{
    io::{Read, Write},
    marker::PhantomData,
    mem,
    net::{IpAddr, SocketAddr, TcpListener, TcpStream},
    time::{Duration, Instant},
};

// This corresponds to the length of the payload
const FRAMED_PREFIX_LENGTH: usize = mem::size_of::<u32>();
// Control packets are a few KB at most. A larger length prefix is a corrupt or hostile stream.
const MAX_FRAMED_PAYLOAD_LENGTH: usize = 16 * 1024 * 1024;

pub fn bind(
    timeout: Duration,
    port: u16,
    dscp: Option<DscpTos>,
    buffer_config: SocketBufferConfig,
) -> Result<TcpListener> {
    let socket = TcpListener::bind((LOCAL_IP, port))?.into();

    crate::set_socket_buffers(&socket, buffer_config).ok();

    crate::set_dscp(&socket, dscp);

    socket.set_read_timeout(Some(timeout))?;

    Ok(socket.into())
}

pub fn accept_from_server(
    listener: &TcpListener,
    server_ip: Option<IpAddr>,
    timeout: Duration,
) -> ConResult<(TcpStream, IpAddr)> {
    // Uses timeout set during bind()
    let (socket, server_address) = listener.accept().handle_try_again()?;

    if let Some(ip) = server_ip
        && server_address.ip() != ip
    {
        con_bail!(
            "Connected to wrong client: Expected: {ip}, Found {}",
            server_address.ip()
        );
    }

    socket.set_read_timeout(Some(timeout)).to_con()?;
    socket.set_nodelay(true).to_con()?;

    Ok((socket, server_address.ip()))
}

pub fn connect_to_client(
    timeout: Duration,
    client_ips: &[IpAddr],
    port: u16,
    buffer_config: SocketBufferConfig,
) -> ConResult<(TcpStream, IpAddr)> {
    let split_timeout = timeout / client_ips.len().max(1) as u32;

    let mut res = balvr_common::try_again();
    let mut connected_ip = None;
    for ip in client_ips {
        res = TcpStream::connect_timeout(&SocketAddr::new(*ip, port), split_timeout)
            .handle_try_again();

        if res.is_ok() {
            connected_ip = Some(*ip);
            break;
        }
    }
    let socket = res?.into();
    let peer_ip = connected_ip.unwrap();

    crate::set_socket_buffers(&socket, buffer_config).ok();
    socket.set_read_timeout(Some(timeout)).to_con()?;

    let socket = TcpStream::from(socket);

    socket.set_nodelay(true).to_con()?;

    Ok((socket, peer_ip))
}

fn framed_send<S: Serialize>(
    socket: &mut TcpStream,
    buffer: &mut Vec<u8>,
    packet: &S,
) -> Result<()> {
    buffer.resize(FRAMED_PREFIX_LENGTH, 0);

    let encoded_size = bincode::serde::encode_into_std_write(packet, buffer, config::standard())?;
    ensure!(
        encoded_size <= MAX_FRAMED_PAYLOAD_LENGTH,
        "Control packet too large: {encoded_size} bytes"
    );

    buffer[0..FRAMED_PREFIX_LENGTH].copy_from_slice(&(encoded_size as u32).to_le_bytes());

    socket.write_all(buffer)?;

    Ok(())
}

enum FrameReadPhase {
    Prefix {
        buf: [u8; FRAMED_PREFIX_LENGTH],
        filled: usize,
    },
    Payload {
        filled: usize,
    },
}

impl FrameReadPhase {
    const fn new() -> Self {
        Self::Prefix {
            buf: [0; FRAMED_PREFIX_LENGTH],
            filled: 0,
        }
    }
}

pub(crate) struct FramedReader {
    buffer: Vec<u8>,
    phase: FrameReadPhase,
}

impl FramedReader {
    pub(crate) fn new() -> Self {
        Self {
            buffer: Vec::new(),
            phase: FrameReadPhase::new(),
        }
    }

    fn recv<R: DeserializeOwned>(
        &mut self,
        socket: &mut TcpStream,
        timeout: Duration,
    ) -> ConResult<R> {
        let deadline = Instant::now() + timeout;

        loop {
            match &mut self.phase {
                FrameReadPhase::Prefix { buf, filled } => {
                    while *filled < FRAMED_PREFIX_LENGTH {
                        match socket.read(&mut buf[*filled..]) {
                            Ok(0) => con_bail!("Control socket closed by peer"),
                            Ok(count) => {
                                #[cfg(target_os = "linux")]
                                {
                                    use std::os::fd::AsRawFd;
                                    let one: libc::c_int = 1;
                                    unsafe {
                                        libc::setsockopt(
                                            socket.as_raw_fd(),
                                            libc::IPPROTO_TCP,
                                            libc::TCP_QUICKACK,
                                            &one as *const _ as *const libc::c_void,
                                            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                                        );
                                    }
                                }
                                *filled += count;
                                if *filled < FRAMED_PREFIX_LENGTH && Instant::now() >= deadline {
                                    return balvr_common::try_again();
                                }
                            }
                            Err(e) if balvr_common::is_retryable_io_error(&e) => {
                                if Instant::now() >= deadline {
                                    return balvr_common::try_again();
                                }
                            }
                            Err(e) => return Err(e).handle_try_again(),
                        }
                    }
                    let payload_size = u32::from_le_bytes(*buf) as usize;
                    if payload_size > MAX_FRAMED_PAYLOAD_LENGTH {
                        con_bail!("Control packet too large: {payload_size} bytes");
                    }
                    self.buffer.resize(payload_size, 0);
                    self.phase = FrameReadPhase::Payload { filled: 0 };
                }
                FrameReadPhase::Payload { filled } => {
                    let target_len = self.buffer.len();
                    while *filled < target_len {
                        match socket.read(&mut self.buffer[*filled..target_len]) {
                            Ok(0) => con_bail!("Control socket closed by peer"),
                            Ok(count) => {
                                #[cfg(target_os = "linux")]
                                {
                                    use std::os::fd::AsRawFd;
                                    let one: libc::c_int = 1;
                                    unsafe {
                                        libc::setsockopt(
                                            socket.as_raw_fd(),
                                            libc::IPPROTO_TCP,
                                            libc::TCP_QUICKACK,
                                            &one as *const _ as *const libc::c_void,
                                            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                                        );
                                    }
                                }
                                *filled += count;
                                if *filled < target_len && Instant::now() >= deadline {
                                    return balvr_common::try_again();
                                }
                            }
                            Err(e) if balvr_common::is_retryable_io_error(&e) => {
                                if Instant::now() >= deadline {
                                    return balvr_common::try_again();
                                }
                            }
                            Err(e) => return Err(e).handle_try_again(),
                        }
                    }
                    break;
                }
            }
        }

        // Reset phase before deserializing so a corrupt payload never leaves the reader stuck in
        // `Payload { filled: target_len }` re-decoding the same buffer on future `recv()` calls.
        self.phase = FrameReadPhase::new();

        let (packet, _) = bincode::serde::decode_from_slice(
            &self.buffer,
            config::standard().with_limit::<MAX_FRAMED_PAYLOAD_LENGTH>(),
        )
        .to_con()?;

        Ok(packet)
    }
}

pub struct ControlSocketSender<T> {
    pub(crate) inner: TcpStream,
    pub(crate) buffer: Vec<u8>,
    pub(crate) _phantom: PhantomData<T>,
}

impl<S: Serialize> ControlSocketSender<S> {
    pub fn send(&mut self, packet: &S) -> Result<()> {
        framed_send(&mut self.inner, &mut self.buffer, packet)
    }
}

pub struct ControlSocketReceiver<T> {
    pub(crate) inner: TcpStream,
    pub(crate) reader: FramedReader,
    pub(crate) _phantom: PhantomData<T>,
}

impl<R: DeserializeOwned> ControlSocketReceiver<R> {
    pub fn recv(&mut self, timeout: Duration) -> ConResult<R> {
        self.reader.recv(&mut self.inner, timeout)
    }
}

pub fn get_server_listener(timeout: Duration) -> Result<TcpListener> {
    let listener = bind(timeout, CONTROL_PORT, None, SocketBufferConfig::default())?;

    Ok(listener)
}

// Proto-control-socket that can send and receive any packet. After the split, only the packets of
// the specified types can be exchanged
pub struct ProtoControlSocket {
    pub(crate) inner: TcpStream,
    reader: FramedReader,
}

pub enum PeerType<'a> {
    AnyClient(Vec<IpAddr>),
    Server(&'a TcpListener),
}

impl ProtoControlSocket {
    pub fn connect_to(timeout: Duration, peer: PeerType<'_>) -> ConResult<(Self, IpAddr)> {
        let (socket, peer_ip) = match peer {
            PeerType::AnyClient(ips) => {
                connect_to_client(timeout, &ips, CONTROL_PORT, SocketBufferConfig::default())?
            }
            PeerType::Server(listener) => accept_from_server(listener, None, timeout)?,
        };

        Ok((
            Self {
                inner: socket,
                reader: FramedReader::new(),
            },
            peer_ip,
        ))
    }

    pub fn send<S: Serialize>(&mut self, packet: &S) -> Result<()> {
        framed_send(&mut self.inner, &mut vec![], packet)
    }

    pub fn recv<R: DeserializeOwned>(&mut self, timeout: Duration) -> ConResult<R> {
        self.reader.recv(&mut self.inner, timeout)
    }

    pub fn split<S: Serialize, R: DeserializeOwned>(
        self,
        timeout: Duration,
    ) -> Result<(ControlSocketSender<S>, ControlSocketReceiver<R>)> {
        self.inner.set_read_timeout(Some(timeout))?;

        Ok((
            ControlSocketSender {
                inner: self.inner.try_clone()?,
                buffer: vec![0; FRAMED_PREFIX_LENGTH],
                _phantom: PhantomData,
            },
            ControlSocketReceiver {
                inner: self.inner,
                reader: self.reader,
                _phantom: PhantomData,
            },
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use balvr_common::ConnectionError;

    #[test]
    fn partial_prefix_resumes_and_eof_ends_receive() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let mut peer = TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (mut socket, _) = listener.accept().unwrap();
        let timeout = Duration::from_secs(1);
        socket.set_read_timeout(Some(timeout)).unwrap();
        let mut reader = FramedReader::new();

        peer.write_all(&[1, 0]).unwrap();
        assert!(matches!(
            reader.recv::<u8>(&mut socket, Duration::ZERO),
            Err(ConnectionError::TryAgain(_))
        ));
        peer.write_all(&[0, 0, 42]).unwrap();
        assert_eq!(
            reader
                .recv::<u8>(&mut socket, timeout)
                .unwrap_or_else(|error| panic!("{error}")),
            42,
        );

        drop(peer);
        assert!(matches!(
            reader.recv::<u8>(&mut socket, timeout),
            Err(ConnectionError::Other(_))
        ));
    }
}
