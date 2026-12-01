use super::{
    INLINE_STREAMS, MultiplexedSocketReader, MultiplexedSocketWriter, ReconstructedPacket,
    SocketReader, SocketWriter, StreamQueueTable,
};
use crate::LOCAL_IP;
use balvr_common::{
    ConResult,
    anyhow::{Result, ensure},
};
use balvr_session::{DscpTos, SocketBufferConfig};
use socket2::Socket;
use std::{
    cmp::Ordering,
    collections::HashMap,
    mem,
    net::{IpAddr, UdpSocket},
    time::Duration,
};

#[cfg(not(any(target_os = "linux", target_os = "android")))]
use balvr_common::HandleTryAgain;
#[cfg(not(any(target_os = "linux", target_os = "android")))]
use std::mem::MaybeUninit;
#[cfg(any(target_os = "linux", target_os = "android"))]
use std::{io, os::fd::AsRawFd, ptr};

pub const SHARD_PREFIX_SIZE: usize = mem::size_of::<u16>() // stream ID
    + mem::size_of::<u32>() // packet index
    + mem::size_of::<u32>() // shards count
    + mem::size_of::<u32>(); // shards index

/// Maximum number of recycled bitset backing vectors retained by a UDP reader.
const MAX_FREE_BITSETS: usize = 64;

/// Maximum datagrams drained per `recvmmsg` syscall on Linux/Android.
#[cfg(any(target_os = "linux", target_os = "android"))]
const UDP_RECV_BATCH_SIZE: usize = 32;

// Create tokio socket, convert to socket2, apply settings, convert back to tokio. This is done to
// let tokio set all the internal parameters it needs from the start.
pub fn bind(
    port: u16,
    dscp: Option<DscpTos>,
    buffer_config: SocketBufferConfig,
) -> Result<UdpSocket> {
    let socket = UdpSocket::bind((LOCAL_IP, port))?.into();

    crate::set_socket_buffers(&socket, buffer_config).ok();
    crate::set_dscp(&socket, dscp);

    Ok(socket.into())
}

pub fn connect(socket: &UdpSocket, peer_ip: IpAddr, port: u16, timeout: Duration) -> Result<()> {
    socket.connect((peer_ip, port))?;
    socket.set_read_timeout(Some(timeout))?;

    Ok(())
}

pub struct MultiplexedUdpWriter {
    inner: UdpSocket,
    max_packet_size: usize,
}

impl MultiplexedSocketWriter for MultiplexedUdpWriter {
    fn payload_offset(&self) -> usize {
        SHARD_PREFIX_SIZE
    }

    fn max_shard_payload(&self) -> usize {
        self.max_packet_size - SHARD_PREFIX_SIZE
    }

    fn send_shard(
        &mut self,
        stream_id: u16,
        packet_index: u32,
        buffer: &mut [u8],
        shard_index: usize,
        shards_count: usize,
    ) -> Result<()> {
        let max_shard_size = self.max_shard_payload();
        let payload_size = buffer.len() - SHARD_PREFIX_SIZE;

        // this overlaps with the previous shard, this is intended behavior and allows to
        // reduce allocations
        let shard_start_position = shard_index * max_shard_size;
        let shard_size = usize::min(max_shard_size, payload_size - shard_start_position);

        let shard_view = &mut buffer[shard_start_position..][..SHARD_PREFIX_SIZE + shard_size];

        shard_view[0..2].copy_from_slice(&stream_id.to_le_bytes());
        shard_view[2..6].copy_from_slice(&packet_index.to_le_bytes());
        shard_view[6..10].copy_from_slice(&(shards_count as u32).to_le_bytes());
        shard_view[10..14].copy_from_slice(&(shard_index as u32).to_le_bytes());

        self.inner.send(shard_view)?;

        Ok(())
    }
}

/// Compact recycled bitset tracking received shard indices without per-packet `HashSet` allocations.
struct ShardBitset {
    words: Vec<u64>,
    received: usize,
}

impl ShardBitset {
    fn from_pool(pool: &mut Vec<Vec<u64>>, shards_count: usize) -> Self {
        let word_count = shards_count.div_ceil(64);
        let mut words = pool.pop().unwrap_or_default();
        words.clear();
        words.resize(word_count, 0);
        Self { words, received: 0 }
    }

    #[inline]
    fn contains(&self, index: usize) -> bool {
        (self.words[index >> 6] & (1u64 << (index & 63))) != 0
    }

    #[inline]
    fn insert(&mut self, index: usize) {
        let mask = 1u64 << (index & 63);
        let word = &mut self.words[index >> 6];
        if (*word & mask) == 0 {
            *word |= mask;
            self.received += 1;
        }
    }

    #[inline]
    fn len(&self) -> usize {
        self.received
    }

    fn recycle(self, pool: &mut Vec<Vec<u64>>) {
        if pool.len() < MAX_FREE_BITSETS {
            pool.push(self.words);
        }
    }
}

struct InProgressPacket {
    buffer: Vec<u8>,    // contains the prefix
    buffer_size: usize, // size of the packet counting prefix
    shards_count: usize,
    received_shards: ShardBitset,
}

struct UdpStreamInProgress {
    inline: [Vec<(u32, InProgressPacket)>; INLINE_STREAMS],
    overflow: HashMap<u16, Vec<(u32, InProgressPacket)>>,
}

impl UdpStreamInProgress {
    fn new() -> Self {
        Self {
            inline: [const { Vec::new() }; INLINE_STREAMS],
            overflow: HashMap::new(),
        }
    }

    #[inline]
    fn entry_mut(&mut self, stream_id: u16) -> &mut Vec<(u32, InProgressPacket)> {
        let index = usize::from(stream_id);
        if let Some(slot) = self.inline.get_mut(index) {
            slot
        } else {
            self.overflow.entry(stream_id).or_default()
        }
    }
}

pub struct MultiplexedUdpReader {
    inner: Socket,
    max_packet_size: usize,
    max_shards: usize,
    in_progress_packets: UdpStreamInProgress,
    free_bitsets: Vec<Vec<u64>>,
    #[cfg(any(target_os = "linux", target_os = "android"))]
    scratch: Vec<u8>,
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    scratch: Vec<MaybeUninit<u8>>,
}

fn process_datagram(
    max_packet_size: usize,
    max_shards: usize,
    in_progress_table: &mut UdpStreamInProgress,
    free_bitsets: &mut Vec<Vec<u64>>,
    stream_queues: &StreamQueueTable,
    datagram: &[u8],
) {
    let received_size = datagram.len();
    if !(SHARD_PREFIX_SIZE..=max_packet_size).contains(&received_size) {
        return;
    }

    let max_shard_data_size = max_packet_size - SHARD_PREFIX_SIZE;

    // The values obtained from the prefix (stream ID, packet index, shards count, shard index)
    // could be corrupted somehow. Validate all fields before indexing buffers.
    let stream_id = u16::from_le_bytes(datagram[0..2].try_into().unwrap());
    let packet_index = u32::from_le_bytes(datagram[2..6].try_into().unwrap());
    let maybe_shards_count = u32::from_le_bytes(datagram[6..10].try_into().unwrap()) as usize;
    let shard_index = u32::from_le_bytes(datagram[10..14].try_into().unwrap()) as usize;

    // Every shard but the last is full. A short non-final shard would leave uninitialized bytes
    // inside the packet, so reject it before updating packet state.
    if maybe_shards_count == 0
        || maybe_shards_count > max_shards
        || shard_index >= maybe_shards_count
        || (shard_index + 1 < maybe_shards_count && received_size != max_packet_size)
    {
        return;
    }

    let Some(queues) = stream_queues.get(stream_id) else {
        return;
    };
    let in_progress_packets = in_progress_table.entry_mut(stream_id);

    let packet_pos = if let Some(pos) = in_progress_packets
        .iter()
        .position(|(idx, _)| *idx == packet_index)
    {
        pos
    } else if let Some(mut buffer) = queues.used_buffers.lock().pop().or_else(|| {
        // By default, try to dequeue a used buffer. In case none were found, recycle the oldest
        // in-progress packet, chances are its buffer is "dead" because one of its shards has
        // been dropped by the network.
        let oldest_pos = in_progress_packets
            .iter()
            .enumerate()
            .min_by(|(_, (lhs, _)), (_, (rhs, _))| super::wrapping_cmp(*lhs, *rhs))
            .map(|(pos, _)| pos)?;
        let (_, evicted) = in_progress_packets.swap_remove(oldest_pos);
        evicted.received_shards.recycle(free_bitsets);
        Some(evicted.buffer)
    }) {
        // The first shard prefix dictates the expected number of shards. The reserved capacity
        // is an upper bound because the final shard may be shorter than `max_shard_data_size`.
        buffer.clear();
        buffer.reserve(SHARD_PREFIX_SIZE + max_shard_data_size * maybe_shards_count);
        // Receivers skip the prefix; initialize it once so every byte up to `buffer_size` is
        // initialized when `set_len` runs on completion.
        for (dst, &byte) in buffer
            .spare_capacity_mut()
            .iter_mut()
            .zip(&datagram[..SHARD_PREFIX_SIZE])
        {
            dst.write(byte);
        }

        in_progress_packets.push((
            packet_index,
            InProgressPacket {
                buffer,
                buffer_size: SHARD_PREFIX_SIZE,
                shards_count: maybe_shards_count,
                received_shards: ShardBitset::from_pool(free_bitsets, maybe_shards_count),
            },
        ));
        in_progress_packets.len() - 1
    } else {
        // This branch may be hit if the consumer thread for the stream hangs.
        return;
    };

    let in_progress_packet = &mut in_progress_packets[packet_pos].1;

    if maybe_shards_count != in_progress_packet.shards_count
        || in_progress_packet.received_shards.contains(shard_index)
    {
        return;
    }

    let payload = &datagram[SHARD_PREFIX_SIZE..received_size];
    let payload_dest_start = SHARD_PREFIX_SIZE + shard_index * max_shard_data_size;
    let payload_dest_end = payload_dest_start + payload.len();

    let dest =
        &mut in_progress_packet.buffer.spare_capacity_mut()[payload_dest_start..payload_dest_end];
    // Safety: `MaybeUninit<u8>` has the same layout as `u8`.
    unsafe {
        std::ptr::copy_nonoverlapping(payload.as_ptr(), dest.as_mut_ptr().cast(), payload.len());
    }

    in_progress_packet.buffer_size = usize::max(in_progress_packet.buffer_size, payload_dest_end);
    in_progress_packet.received_shards.insert(shard_index);

    // Check if packet is complete and send
    if in_progress_packet.received_shards.len() == in_progress_packet.shards_count {
        let (_, mut packet) = in_progress_packets.swap_remove(packet_pos);
        packet.received_shards.recycle(free_bitsets);
        // Safety: the prefix and every shard up to `packet.buffer_size` have been initialized.
        unsafe { packet.buffer.set_len(packet.buffer_size) };

        queues
            .packet_queue
            .send(ReconstructedPacket {
                index: packet_index,
                buffer: packet.buffer,
            })
            .ok();

        // Discard older in-progress packets and recycle their buffers & bitsets
        let mut i = 0;
        while i < in_progress_packets.len() {
            if super::wrapping_cmp(in_progress_packets[i].0, packet_index) == Ordering::Less {
                let (_, old_packet) = in_progress_packets.swap_remove(i);
                old_packet.received_shards.recycle(free_bitsets);
                queues.used_buffers.lock().push(old_packet.buffer);
            } else {
                i += 1;
            }
        }
    }
}

impl MultiplexedSocketReader for MultiplexedUdpReader {
    fn payload_offset(&self) -> usize {
        SHARD_PREFIX_SIZE
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn recv(&mut self, stream_queues: &StreamQueueTable) -> ConResult {
        let slot_stride = self.max_packet_size + 1;
        let mut iovecs: [libc::iovec; UDP_RECV_BATCH_SIZE] = unsafe { mem::zeroed() };
        let mut msgs: [libc::mmsghdr; UDP_RECV_BATCH_SIZE] = unsafe { mem::zeroed() };

        for i in 0..UDP_RECV_BATCH_SIZE {
            iovecs[i].iov_base = unsafe { self.scratch.as_mut_ptr().add(i * slot_stride).cast() };
            iovecs[i].iov_len = slot_stride;
            msgs[i].msg_hdr.msg_iov = &mut iovecs[i];
            msgs[i].msg_hdr.msg_iovlen = 1;
        }

        // Wait up to SO_RCVTIMEO for the first datagram, then drain up to UDP_RECV_BATCH_SIZE - 1
        // additional queued datagrams non-blocking in the same syscall.
        let received = unsafe {
            libc::recvmmsg(
                self.inner.as_raw_fd(),
                msgs.as_mut_ptr(),
                UDP_RECV_BATCH_SIZE as libc::c_uint,
                libc::MSG_WAITFORONE as _,
                ptr::null_mut(),
            )
        };

        if received < 0 {
            let err = io::Error::last_os_error();
            return if balvr_common::is_retryable_io_error(&err) {
                balvr_common::try_again()
            } else {
                Err(balvr_common::ConnectionError::Other(err.into()))
            };
        }

        let Self {
            max_packet_size,
            max_shards,
            in_progress_packets,
            free_bitsets,
            scratch,
            ..
        } = self;

        for (i, msg) in msgs.iter().take(received as usize).enumerate() {
            if (msg.msg_hdr.msg_flags & libc::MSG_TRUNC) != 0 {
                continue;
            }
            let len = msg.msg_len as usize;
            if len > *max_packet_size {
                continue;
            }
            let start = i * slot_stride;
            process_datagram(
                *max_packet_size,
                *max_shards,
                in_progress_packets,
                free_bitsets,
                stream_queues,
                &scratch[start..start + len],
            );
        }

        Ok(())
    }

    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    fn recv(&mut self, stream_queues: &StreamQueueTable) -> ConResult {
        let received_size = self.inner.recv(&mut self.scratch);
        // Windows reports WSAEMSGSIZE when a datagram was truncated (and consumes it).
        #[cfg(windows)]
        if received_size
            .as_ref()
            .is_err_and(|error| error.raw_os_error() == Some(10040))
        {
            return balvr_common::try_again();
        }
        let received_size = received_size.handle_try_again()?;
        if received_size > self.max_packet_size {
            return balvr_common::try_again();
        }

        let Self {
            max_packet_size,
            max_shards,
            in_progress_packets,
            free_bitsets,
            scratch,
            ..
        } = self;
        // Safety: `socket.recv` initialized `scratch[..received_size]`.
        let datagram =
            unsafe { std::slice::from_raw_parts(scratch.as_ptr().cast::<u8>(), received_size) };
        process_datagram(
            *max_packet_size,
            *max_shards,
            in_progress_packets,
            free_bitsets,
            stream_queues,
            datagram,
        );

        Ok(())
    }
}

pub(super) fn split_multiplexed(
    socket: UdpSocket,
    max_packet_size: usize,
) -> Result<(SocketWriter, SocketReader)> {
    ensure!(
        (SHARD_PREFIX_SIZE + 1..=65_507).contains(&max_packet_size),
        "Invalid UDP packet size: {max_packet_size}"
    );
    let writer = MultiplexedUdpWriter {
        inner: socket.try_clone()?,
        max_packet_size,
    };

    #[cfg(any(target_os = "linux", target_os = "android"))]
    let scratch = vec![0u8; UDP_RECV_BATCH_SIZE * (max_packet_size + 1)];
    #[cfg(not(any(target_os = "linux", target_os = "android")))]
    let scratch = vec![MaybeUninit::uninit(); max_packet_size + 1];

    let max_shards = super::MAX_PACKET_BYTES.div_ceil(max_packet_size - SHARD_PREFIX_SIZE);
    let reader = MultiplexedUdpReader {
        inner: socket.into(),
        max_packet_size,
        max_shards,
        in_progress_packets: UdpStreamInProgress::new(),
        free_bitsets: Vec::new(),
        scratch,
    };

    Ok((SocketWriter::Udp(writer), SocketReader::Udp(reader)))
}
