use super::{
    INLINE_STREAMS, MultiplexedSocketReader, MultiplexedSocketWriter, ReconstructedPacket,
    StreamQueueTable,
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
    ptr,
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

/// Read-ahead buffer size for `MultiplexedTcpReader`: amortizes prefix + shard reads across
/// roughly 16 shards per `recv()` syscall over wired USB TCP.
const TCP_READ_BUFFER_SIZE: usize = 256 * 1024;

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

struct TcpStreamInProgress {
    inline: [Option<InProgressPacket>; INLINE_STREAMS],
    overflow: HashMap<u16, InProgressPacket>,
}

impl TcpStreamInProgress {
    fn new() -> Self {
        Self {
            inline: [const { None }; INLINE_STREAMS],
            overflow: HashMap::new(),
        }
    }

    #[inline]
    fn get(&self, stream_id: u16) -> Option<&InProgressPacket> {
        let index = usize::from(stream_id);
        if let Some(slot) = self.inline.get(index) {
            slot.as_ref()
        } else {
            self.overflow.get(&stream_id)
        }
    }

    #[inline]
    fn get_mut(&mut self, stream_id: u16) -> Option<&mut InProgressPacket> {
        let index = usize::from(stream_id);
        if let Some(slot) = self.inline.get_mut(index) {
            slot.as_mut()
        } else {
            self.overflow.get_mut(&stream_id)
        }
    }

    #[inline]
    fn insert(&mut self, stream_id: u16, packet: InProgressPacket) {
        let index = usize::from(stream_id);
        if let Some(slot) = self.inline.get_mut(index) {
            *slot = Some(packet);
        } else {
            self.overflow.insert(stream_id, packet);
        }
    }

    #[inline]
    fn remove(&mut self, stream_id: u16) -> Option<InProgressPacket> {
        let index = usize::from(stream_id);
        if let Some(slot) = self.inline.get_mut(index) {
            slot.take()
        } else {
            self.overflow.remove(&stream_id)
        }
    }
}

pub struct MultiplexedTcpReader {
    inner: Socket,
    read_buf: Vec<u8>,
    read_pos: usize,
    read_len: usize,
    prefix: [u8; SHARD_PREFIX_SIZE],
    prefix_cursor: usize,
    shard: Option<ShardRead>,
    in_progress_packets: TcpStreamInProgress,
}

fn fill_read_buf(
    socket: &Socket,
    read_buf: &mut [u8],
    read_pos: &mut usize,
    read_len: &mut usize,
) -> ConResult<usize> {
    debug_assert_eq!(*read_pos, *read_len);
    *read_pos = 0;
    *read_len = 0;
    // Safety: `socket.recv` only writes initialized bytes into the slice.
    let dst = unsafe { &mut *(read_buf as *mut [u8] as *mut [MaybeUninit<u8>]) };
    let read = socket.recv(dst).handle_try_again()?;
    if read == 0 {
        con_bail!("TCP connection closed");
    }
    *read_len = read;
    Ok(read)
}

impl MultiplexedTcpReader {
    /// Starts reading the shard described by the prefix: continues its packet, or begins a new one
    /// with a free buffer of its stream, which a waiting old packet of the stream gives back.
    fn start_shard(&mut self, stream_queues: &StreamQueueTable) -> ConResult {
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
            .get(stream_id)
            .is_some_and(|packet| {
                packet.packet_index == packet_index
                    && packet.shards_count == shards_count
                    && packet.next_shard == shard_index
            });
        if !continues {
            if let Some(old) = self.in_progress_packets.remove(stream_id)
                && let (Some(buffer), Some(queues)) = (old.buffer, stream_queues.get(stream_id))
            {
                queues.used_buffer_sender.send(buffer).ok();
            }

            // Without a free buffer the packet is read and dropped rather than waited for: one
            // slow stream must not hold up the shards of every other stream behind it.
            let buffer = (shard_index == 0)
                .then(|| {
                    stream_queues
                        .get(stream_id)?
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
    // Drains all complete shards already sitting in `read_buf` (up to 16 per call) without
    // issuing a second blocking read once at least one shard has been processed.
    fn recv(&mut self, stream_queues: &StreamQueueTable) -> ConResult {
        for processed in 0..16usize {
            if self.shard.is_none() {
                // After completing >=1 shard, stop if read_buf doesn't hold the next prefix so we
                // don't block on another socket read before letting the caller check shutdown.
                if processed > 0 && self.read_len - self.read_pos < SHARD_PREFIX_SIZE {
                    break;
                }
                while self.prefix_cursor < SHARD_PREFIX_SIZE {
                    if self.read_pos == self.read_len {
                        fill_read_buf(
                            &self.inner,
                            &mut self.read_buf,
                            &mut self.read_pos,
                            &mut self.read_len,
                        )?;
                    }
                    let available = self.read_len - self.read_pos;
                    let take = available.min(SHARD_PREFIX_SIZE - self.prefix_cursor);
                    self.prefix[self.prefix_cursor..self.prefix_cursor + take]
                        .copy_from_slice(&self.read_buf[self.read_pos..self.read_pos + take]);
                    self.read_pos += take;
                    self.prefix_cursor += take;
                }
                self.prefix_cursor = 0;
                self.start_shard(stream_queues)?;
            }

            let Self {
                inner,
                read_buf,
                read_pos,
                read_len,
                shard: shard_slot,
                in_progress_packets,
                ..
            } = self;
            let shard = shard_slot.as_mut().unwrap();
            let packet = in_progress_packets.get_mut(shard.stream_id).unwrap();

            // After completing >=1 shard, only consume the next shard if its full payload is
            // already in read_buf; otherwise return and finish it on the next recv() call.
            if processed > 0 && (*read_len - *read_pos) < (shard.size - shard.cursor) {
                break;
            }

            while shard.cursor < shard.size {
                if *read_pos == *read_len {
                    fill_read_buf(inner, read_buf, read_pos, read_len)?;
                }
                let available = *read_len - *read_pos;
                let take = available.min(shard.size - shard.cursor);
                if let Some(buffer) = &mut packet.buffer {
                    let start = shard.offset + shard.cursor;
                    let dest = &mut buffer.spare_capacity_mut()[start..start + take];
                    // Safety: `MaybeUninit<u8>` has the same layout as `u8`.
                    unsafe {
                        ptr::copy_nonoverlapping(
                            read_buf.as_ptr().add(*read_pos),
                            dest.as_mut_ptr().cast(),
                            take,
                        );
                    }
                }
                *read_pos += take;
                shard.cursor += take;
            }

            packet.buffer_size = usize::max(packet.buffer_size, shard.offset + shard.size);
            packet.next_shard += 1;
            let stream_id = shard.stream_id;
            *shard_slot = None;

            if packet.next_shard == packet.shards_count {
                let packet = in_progress_packets.remove(stream_id).unwrap();
                if let (Some(mut buffer), Some(queues)) =
                    (packet.buffer, stream_queues.get(stream_id))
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
        read_buf: vec![0u8; TCP_READ_BUFFER_SIZE],
        read_pos: 0,
        read_len: 0,
        prefix: [0; SHARD_PREFIX_SIZE],
        prefix_cursor: 0,
        shard: None,
        in_progress_packets: TcpStreamInProgress::new(),
    };

    Ok((Box::new(writer), Box::new(reader)))
}
