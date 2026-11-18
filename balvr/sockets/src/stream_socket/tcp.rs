use super::{
    MultiplexedSocketReader, MultiplexedSocketWriter, ReconstructedPacket, StreamRecvQueues,
};
use crate::LOCAL_IP;
use balvr_common::{ConResult, HandleTryAgain, ToCon, anyhow::Result, con_bail, info};
use balvr_session::{DscpTos, SocketBufferConfig};
use socket2::Socket;
use std::{
    collections::HashMap,
    io::Write,
    mem::{self, MaybeUninit},
    net::{IpAddr, SocketAddr, TcpListener, TcpStream},
    time::Duration,
};

// Packets travel in shards, like over UDP, so a small packet of one stream can go out between the
// shards of a big packet of another instead of waiting behind all of it.
pub const SHARD_PREFIX_SIZE: usize = mem::size_of::<u16>() // stream ID
    + mem::size_of::<u32>() // packet index
    + mem::size_of::<u32>() // shards count
    + mem::size_of::<u32>() // shard index
    + mem::size_of::<u32>(); // shard payload size

/// Most payload bytes in one shard: how far a small packet can wait behind a big one.
pub const MAX_SHARD_PAYLOAD: usize = 16 * 1024;

/// Most bytes the OS holds for sending. Sends block past it, so later shards still wait in the
/// app, where small packets can go ahead of them, instead of in an OS queue they would join last.
/// This is milliseconds of video at wired rates.
const MAX_SEND_BUFFER: usize = 512 * 1024;

/// Keeps the OS send queue short, whatever the configured send buffer.
fn cap_send_buffer(socket: &Socket) {
    // Windows reports a "Maximum" buffer as -1, which reads as usize::MAX.
    if socket
        .send_buffer_size()
        .is_ok_and(|size| size <= MAX_SEND_BUFFER)
    {
        return;
    }
    match socket.set_send_buffer_size(MAX_SEND_BUFFER) {
        Ok(()) => info!("Stream socket send buffer capped at {MAX_SEND_BUFFER}B"),
        Err(e) => info!("Error capping stream socket send buffer: {e}"),
    }
}

pub fn bind(
    timeout: Duration,
    port: u16,
    dscp: Option<DscpTos>,
    buffer_config: SocketBufferConfig,
) -> Result<TcpListener> {
    let socket = TcpListener::bind((LOCAL_IP, port))?.into();

    crate::set_socket_buffers(&socket, buffer_config).ok();
    cap_send_buffer(&socket);

    crate::set_dscp(&socket, dscp);

    socket.set_read_timeout(Some(timeout))?;

    Ok(socket.into())
}

pub fn accept_from_server(
    listener: &TcpListener,
    server_ip: Option<IpAddr>,
    timeout: Duration,
) -> ConResult<TcpStream> {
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

    Ok(socket)
}

pub fn connect_to_client(
    timeout: Duration,
    client_ips: &[IpAddr],
    port: u16,
    buffer_config: SocketBufferConfig,
) -> ConResult<TcpStream> {
    let split_timeout = timeout / client_ips.len().max(1) as u32;

    let mut res = balvr_common::try_again();
    for ip in client_ips {
        res = TcpStream::connect_timeout(&SocketAddr::new(*ip, port), split_timeout)
            .handle_try_again();

        if res.is_ok() {
            break;
        }
    }
    let socket = res?.into();

    crate::set_socket_buffers(&socket, buffer_config).ok();
    cap_send_buffer(&socket);
    socket.set_read_timeout(Some(timeout)).to_con()?;

    let socket = TcpStream::from(socket);

    socket.set_nodelay(true).to_con()?;

    Ok(socket)
}

pub struct MultiplexedTcpWriter {
    inner: TcpStream,
}

impl MultiplexedSocketWriter for MultiplexedTcpWriter {
    fn payload_offset(&self) -> usize {
        SHARD_PREFIX_SIZE
    }

    fn max_shard_payload(&self) -> usize {
        MAX_SHARD_PAYLOAD
    }

    fn send_shard(
        &mut self,
        stream_id: u16,
        packet_index: u32,
        buffer: &mut [u8],
        shard_index: usize,
        shards_count: usize,
    ) -> Result<()> {
        let payload_size = buffer.len() - SHARD_PREFIX_SIZE;

        // The prefix overlaps the end of the previous shard, which is already sent.
        let shard_start = shard_index * MAX_SHARD_PAYLOAD;
        let shard_size = usize::min(MAX_SHARD_PAYLOAD, payload_size - shard_start);
        let shard_view = &mut buffer[shard_start..][..SHARD_PREFIX_SIZE + shard_size];

        shard_view[0..2].copy_from_slice(&stream_id.to_le_bytes());
        shard_view[2..6].copy_from_slice(&packet_index.to_le_bytes());
        shard_view[6..10].copy_from_slice(&(shards_count as u32).to_le_bytes());
        shard_view[10..14].copy_from_slice(&(shard_index as u32).to_le_bytes());
        shard_view[14..18].copy_from_slice(&(shard_size as u32).to_le_bytes());

        self.inner.write_all(shard_view)?;

        Ok(())
    }
}

/// A packet whose shards are arriving. Its stream's shards come in order, between shards of other
/// streams. `buffer` is None while the shards are read and dropped: the stream is unknown, has no
/// free buffer, or the packet's start was missed.
struct InProgressPacket {
    packet_index: u32,
    shards_count: usize,
    next_shard: usize,
    buffer: Option<Vec<u8>>,
    buffer_size: usize,
}

/// The shard being read: whose packet it belongs to, where its payload goes in the packet buffer
/// and how much of it arrived.
struct ShardRead {
    stream_id: u16,
    offset: usize,
    size: usize,
    cursor: usize,
}

pub struct MultiplexedTcpReader {
    inner: Socket,
    prefix: [u8; SHARD_PREFIX_SIZE],
    prefix_cursor: usize,
    shard: Option<ShardRead>,
    in_progress_packets: HashMap<u16, InProgressPacket>,
    discard_buffer: Vec<MaybeUninit<u8>>,
}

fn recv_into(socket: &Socket, buffer: &mut [MaybeUninit<u8>]) -> ConResult<usize> {
    let read = socket.recv(buffer).handle_try_again()?;
    if read == 0 {
        con_bail!("TCP connection closed");
    }
    Ok(read)
}

impl MultiplexedTcpReader {
    /// Starts reading the shard described by the prefix: continues its packet, or begins a new one
    /// with a free buffer of its stream, which a waiting old packet of the stream gives back.
    fn start_shard(&mut self, stream_queues: &HashMap<u16, StreamRecvQueues>) -> ConResult {
        let prefix = &self.prefix;
        let stream_id = u16::from_le_bytes(prefix[0..2].try_into().unwrap());
        let packet_index = u32::from_le_bytes(prefix[2..6].try_into().unwrap());
        let shards_count = u32::from_le_bytes(prefix[6..10].try_into().unwrap()) as usize;
        let shard_index = u32::from_le_bytes(prefix[10..14].try_into().unwrap()) as usize;
        let shard_size = u32::from_le_bytes(prefix[14..18].try_into().unwrap()) as usize;

        // TCP does not corrupt bytes: a bad prefix means the stream lost its framing. Every shard
        // but the last is full, so the reassembled packet has no gaps.
        if shards_count == 0
            || shards_count > super::MAX_PACKET_BYTES.div_ceil(MAX_SHARD_PAYLOAD)
            || shard_index >= shards_count
            || shard_size > MAX_SHARD_PAYLOAD
            || (shard_index + 1 < shards_count && shard_size != MAX_SHARD_PAYLOAD)
        {
            con_bail!(
                "Corrupted stream shard: {shard_index} of {shards_count}, {shard_size} bytes"
            );
        }

        let continues = self
            .in_progress_packets
            .get(&stream_id)
            .is_some_and(|packet| {
                packet.packet_index == packet_index
                    && packet.shards_count == shards_count
                    && packet.next_shard == shard_index
            });
        if !continues {
            if let Some(old) = self.in_progress_packets.remove(&stream_id)
                && let (Some(buffer), Some(queues)) = (old.buffer, stream_queues.get(&stream_id))
            {
                queues.used_buffer_sender.send(buffer).ok();
            }

            // Without a free buffer the packet is read and dropped rather than waited for: one
            // slow stream must not hold up the shards of every other stream behind it.
            let buffer = (shard_index == 0)
                .then(|| {
                    stream_queues
                        .get(&stream_id)?
                        .used_buffer_receiver
                        .try_recv()
                        .ok()
                })
                .flatten()
                .map(|mut buffer| {
                    buffer.clear();
                    buffer.reserve(SHARD_PREFIX_SIZE + MAX_SHARD_PAYLOAD * shards_count);
                    // Receivers skip the prefix; it is copied so every byte up to the length is
                    // initialized.
                    for (byte, value) in buffer.spare_capacity_mut().iter_mut().zip(prefix) {
                        byte.write(*value);
                    }
                    buffer
                });

            self.in_progress_packets.insert(
                stream_id,
                InProgressPacket {
                    packet_index,
                    shards_count,
                    next_shard: shard_index,
                    buffer,
                    buffer_size: SHARD_PREFIX_SIZE,
                },
            );
        }

        self.shard = Some(ShardRead {
            stream_id,
            offset: SHARD_PREFIX_SIZE + shard_index * MAX_SHARD_PAYLOAD,
            size: shard_size,
            cursor: 0,
        });

        Ok(())
    }
}

impl MultiplexedSocketReader for MultiplexedTcpReader {
    fn payload_offset(&self) -> usize {
        SHARD_PREFIX_SIZE
    }

    // Resumable: a timeout keeps the shard read so far, and the next call carries on from it.
    fn recv(&mut self, stream_queues: &HashMap<u16, StreamRecvQueues>) -> ConResult {
        if self.shard.is_none() {
            while self.prefix_cursor < SHARD_PREFIX_SIZE {
                let prefix = &mut self.prefix[self.prefix_cursor..];
                // Safety: recv only writes initialized bytes into the slice
                let prefix = unsafe { &mut *(prefix as *mut [u8] as *mut [MaybeUninit<u8>]) };
                self.prefix_cursor += recv_into(&self.inner, prefix)?;
            }
            self.prefix_cursor = 0;
            self.start_shard(stream_queues)?;
        }

        let Self {
            inner,
            shard: shard_slot,
            in_progress_packets,
            discard_buffer,
            ..
        } = self;
        let shard = shard_slot.as_mut().unwrap();
        let packet = in_progress_packets.get_mut(&shard.stream_id).unwrap();

        while shard.cursor < shard.size {
            let remaining = shard.size - shard.cursor;
            let destination = match &mut packet.buffer {
                Some(buffer) => {
                    let start = shard.offset + shard.cursor;
                    &mut buffer.spare_capacity_mut()[start..start + remaining]
                }
                None => &mut discard_buffer[..remaining],
            };
            shard.cursor += recv_into(inner, destination)?;
        }

        packet.buffer_size = usize::max(packet.buffer_size, shard.offset + shard.size);
        packet.next_shard += 1;
        let stream_id = shard.stream_id;
        *shard_slot = None;

        if packet.next_shard == packet.shards_count {
            let packet = in_progress_packets.remove(&stream_id).unwrap();
            if let (Some(mut buffer), Some(queues)) = (packet.buffer, stream_queues.get(&stream_id))
            {
                // Safety: the prefix and every shard up to buffer_size were written above
                unsafe { buffer.set_len(packet.buffer_size) };
                queues
                    .packet_queue
                    .send(ReconstructedPacket {
                        index: packet.packet_index,
                        buffer,
                    })
                    .to_con()?;
            }
        }

        Ok(())
    }
}

pub fn split_multiplexed(
    socket: TcpStream,
) -> Result<(
    Box<dyn MultiplexedSocketWriter + Send>,
    Box<dyn MultiplexedSocketReader + Send>,
)> {
    let writer = MultiplexedTcpWriter {
        inner: socket.try_clone()?,
    };

    let reader = MultiplexedTcpReader {
        inner: socket.into(),
        prefix: [0; SHARD_PREFIX_SIZE],
        prefix_cursor: 0,
        shard: None,
        in_progress_packets: HashMap::new(),
        discard_buffer: vec![MaybeUninit::uninit(); MAX_SHARD_PAYLOAD],
    };

    Ok((Box::new(writer), Box::new(reader)))
}
