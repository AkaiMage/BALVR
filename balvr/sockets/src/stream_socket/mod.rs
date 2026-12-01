// Note: for StreamSocket, the client uses a server socket, the server uses a client socket.
// This is because of certificate management. The server needs to trust a client and its certificate
//
// StreamSender and StreamReceiver endpoints allow for convenient conversion of the header to/from
// bytes while still handling the additional byte buffer with zero copies and extra allocations.

// Performance analysis:
// We want to minimize the transmission time for various sizes of packets.
// The write socket is locked *per shard*, not *per packet*, so a small packet waits at most one
// shard of a big one (hundreds or thousands of shards, for video) instead of all of it. Streams
// requested with `request_priority_stream` (audio, haptics) go further: while one of their
// packets waits for the socket, bulk senders stop between shards and let it through first.
// Note: We can't clone the underlying socket for each StreamSender and the mutex around the socket
// cannot be removed. This is because we need to make sure at least shards are written whole.

mod tcp;
mod udp;

use balvr_common::{AnyhowToCon, ConResult, HandleTryAgain, anyhow::Result, parking_lot::Mutex};
use balvr_session::{DscpTos, SocketBufferConfig, SocketProtocol};
use bincode::config;
use serde::{Serialize, de::DeserializeOwned};
use std::{
    cmp::Ordering,
    collections::HashMap,
    marker::PhantomData,
    mem,
    net::{IpAddr, TcpListener, UdpSocket},
    ops::{Deref, DerefMut},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering as AtomicOrdering},
        mpsc,
    },
    thread,
    time::Duration,
};

/// Largest packet a receiver reassembles. It bounds what a corrupt or spoofed shard prefix can make
/// the receiver reserve; video frames are far smaller.
const MAX_PACKET_BYTES: usize = 64 * 1024 * 1024;

trait MultiplexedSocketWriter {
    // Note: consts are not trait-safe, we require a method
    fn payload_offset(&self) -> usize;

    /// Most payload bytes one shard carries.
    fn max_shard_payload(&self) -> usize;

    /// Sends shard `shard_index` of the `shards_count` shards of the packet in `buffer`, whose
    /// payload starts at `payload_offset()`. Shards go in order: each one's prefix is written over
    /// the end of the shard before it.
    fn send_shard(
        &mut self,
        stream_id: u16,
        packet_index: u32,
        buffer: &mut [u8],
        shard_index: usize,
        shards_count: usize,
    ) -> Result<()>;
}

enum SocketWriter {
    Udp(udp::MultiplexedUdpWriter),
    Tcp(tcp::MultiplexedTcpWriter),
}

impl SocketWriter {
    #[inline]
    fn payload_offset(&self) -> usize {
        match self {
            Self::Udp(w) => w.payload_offset(),
            Self::Tcp(w) => w.payload_offset(),
        }
    }

    #[inline]
    fn max_shard_payload(&self) -> usize {
        match self {
            Self::Udp(w) => w.max_shard_payload(),
            Self::Tcp(w) => w.max_shard_payload(),
        }
    }

    #[inline]
    fn send_shard_range(
        &mut self,
        stream_id: u16,
        packet_index: u32,
        buffer: &mut [u8],
        start: usize,
        end: usize,
        shards_count: usize,
    ) -> Result<()> {
        match self {
            Self::Udp(w) => {
                for idx in start..end {
                    w.send_shard(stream_id, packet_index, buffer, idx, shards_count)?;
                }
            }
            Self::Tcp(w) => {
                for idx in start..end {
                    w.send_shard(stream_id, packet_index, buffer, idx, shards_count)?;
                }
            }
        }
        Ok(())
    }
}

enum SocketReader {
    Udp(udp::MultiplexedUdpReader),
    Tcp(tcp::MultiplexedTcpReader),
}

impl SocketReader {
    #[inline]
    fn payload_offset(&self) -> usize {
        match self {
            Self::Udp(r) => r.payload_offset(),
            Self::Tcp(r) => r.payload_offset(),
        }
    }

    #[inline]
    fn recv(&mut self, stream_queues: &StreamQueueTable) -> ConResult {
        match self {
            Self::Udp(r) => r.recv(stream_queues),
            Self::Tcp(r) => r.recv(stream_queues),
        }
    }
}

/// The writer all streams of a socket share.
struct SharedWriter {
    writer: Mutex<SocketWriter>,
    payload_offset: usize,
    max_shard_payload: usize,
    shards_per_burst: usize,
    /// Priority senders holding or waiting for `writer`. Bulk senders wait between shards while
    /// this is not zero.
    priority_senders: AtomicUsize,
}

impl SharedWriter {
    fn new(writer: SocketWriter) -> Arc<Self> {
        let payload_offset = writer.payload_offset();
        let max_shard_payload = writer.max_shard_payload();
        // Batch bulk shards up to ~16 KB per writer-lock acquisition (1 shard on 16 KB TCP,
        // ~11 shards on 1.4 KB UDP), cutting UDP lock/unlock traffic ~12x while keeping the
        // same ~16 KB preemption latency for priority audio/haptics.
        let shards_per_burst = (16 * 1024 / max_shard_payload.max(1)).max(1);
        Arc::new(Self {
            writer: Mutex::new(writer),
            payload_offset,
            max_shard_payload,
            shards_per_burst,
            priority_senders: AtomicUsize::new(0),
        })
    }

    /// Waits while a priority packet wants the socket. Those are a few shards at most.
    fn yield_to_priority(&self) {
        let mut spins = 0;
        while self.priority_senders.load(AtomicOrdering::Acquire) != 0 {
            if spins < 64 {
                thread::yield_now();
            } else {
                // The priority sender is blocked in the OS write; stop burning a core on it.
                thread::sleep(Duration::from_micros(200));
            }
            spins += 1;
        }
    }
}

struct ReconstructedPacket {
    index: u32,
    buffer: Vec<u8>,
}

const INLINE_STREAMS: usize = 16;

/// LIFO buffer free-list so the 1–2 actively used video buffers stay hot in L2/L3 cache instead
/// of rotating FIFO through 80 cold buffers (~40 MB).
type BufferPool = Arc<Mutex<Vec<Vec<u8>>>>;

struct StreamRecvQueues {
    used_buffers: BufferPool,
    packet_queue: mpsc::Sender<ReconstructedPacket>,
}

struct StreamQueueTable {
    inline: [Option<StreamRecvQueues>; INLINE_STREAMS],
    overflow: HashMap<u16, StreamRecvQueues>,
}

impl StreamQueueTable {
    fn new() -> Self {
        Self {
            inline: [const { None }; INLINE_STREAMS],
            overflow: HashMap::new(),
        }
    }

    fn insert(&mut self, stream_id: u16, queues: StreamRecvQueues) {
        let index = usize::from(stream_id);
        if let Some(slot) = self.inline.get_mut(index) {
            *slot = Some(queues);
        } else {
            self.overflow.insert(stream_id, queues);
        }
    }

    #[inline]
    fn get(&self, stream_id: u16) -> Option<&StreamRecvQueues> {
        let index = usize::from(stream_id);
        if let Some(slot) = self.inline.get(index) {
            slot.as_ref()
        } else {
            self.overflow.get(&stream_id)
        }
    }
}

trait MultiplexedSocketReader {
    fn payload_offset(&self) -> usize;

    fn recv(&mut self, stream_queues: &StreamQueueTable) -> ConResult;
}

/// Memory buffer that contains a hidden prefix
#[derive(Default)]
pub struct Buffer<H = ()> {
    inner: Vec<u8>,
    raw_payload_offset: usize, // this corresponds to prefix + header
    _phantom: PhantomData<H>,
}

impl<H> Deref for Buffer<H> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        &self.inner[self.raw_payload_offset..]
    }
}

impl<H> DerefMut for Buffer<H> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.inner[self.raw_payload_offset..]
    }
}

#[derive(Clone)]
pub struct StreamSender<H> {
    inner: Arc<SharedWriter>,
    stream_id: u16,
    /// Its packets go ahead of bulk shards waiting for the socket.
    priority: bool,
    payload_offset: usize,
    max_shard_payload: usize,
    shards_per_burst: usize,
    next_packet_index: u32,
    used_buffers: Vec<Vec<u8>>,
    _phantom: PhantomData<H>,
}

impl<H> StreamSender<H> {
    /// Shard and send a buffer with zero copies and zero allocations.
    /// The prefix of each shard is written over the previously sent shard to avoid reallocations.
    pub fn send(&mut self, mut buffer: Buffer<H>) -> Result<()> {
        let payload_size = buffer.inner.len() - self.payload_offset;
        let shards_count = if payload_size <= self.max_shard_payload {
            1
        } else {
            payload_size.div_ceil(self.max_shard_payload)
        };
        let packet_index = self.next_packet_index;

        if self.priority {
            self.inner
                .priority_senders
                .fetch_add(1, AtomicOrdering::AcqRel);
            let result = {
                let mut writer = self.inner.writer.lock();
                writer.send_shard_range(
                    self.stream_id,
                    packet_index,
                    &mut buffer.inner,
                    0,
                    shards_count,
                    shards_count,
                )
            };
            self.inner
                .priority_senders
                .fetch_sub(1, AtomicOrdering::AcqRel);
            result?;
        } else {
            let mut shard_index = 0;
            while shard_index < shards_count {
                self.inner.yield_to_priority();
                let burst_end = (shard_index + self.shards_per_burst).min(shards_count);
                {
                    let mut writer = self.inner.writer.lock();
                    writer.send_shard_range(
                        self.stream_id,
                        packet_index,
                        &mut buffer.inner,
                        shard_index,
                        burst_end,
                        shards_count,
                    )?;
                }
                shard_index = burst_end;
            }
        }

        self.used_buffers.push(buffer.inner);

        self.next_packet_index = self.next_packet_index.wrapping_add(1);

        Ok(())
    }
}

impl<H: Serialize> StreamSender<H> {
    pub fn get_buffer(&mut self, header: &H, raw_payload_len: usize) -> Result<Buffer<H>> {
        let mut buffer = self.used_buffers.pop().unwrap_or_default();

        buffer.resize(self.payload_offset, 0);

        let encoded_payload_size =
            bincode::serde::encode_into_std_write(header, &mut buffer, config::standard())?;

        let raw_payload_offset = self.payload_offset + encoded_payload_size;

        buffer.resize(raw_payload_offset + raw_payload_len, 0);

        Ok(Buffer {
            inner: buffer,
            raw_payload_offset,
            _phantom: PhantomData,
        })
    }

    /// Prepares a packet buffer containing `header` and `raw_payload` without zero-filling the
    /// payload bytes first (eliminates a redundant full-frame `memset(0)` on video packets).
    pub fn prepare_buffer_with_payload(
        &mut self,
        header: &H,
        raw_payload: &[u8],
    ) -> Result<Buffer<H>> {
        let mut buffer = self.used_buffers.pop().unwrap_or_default();

        buffer.truncate(0);
        buffer.resize(self.payload_offset, 0);

        let encoded_payload_size =
            bincode::serde::encode_into_std_write(header, &mut buffer, config::standard())?;

        let raw_payload_offset = self.payload_offset + encoded_payload_size;

        buffer.extend_from_slice(raw_payload);

        Ok(Buffer {
            inner: buffer,
            raw_payload_offset,
            _phantom: PhantomData,
        })
    }

    pub fn send_header_with_payload(&mut self, header: &H, raw_payload: &[u8]) -> Result<()> {
        let buffer = self.prepare_buffer_with_payload(header, raw_payload)?;
        self.send(buffer)
    }

    pub fn send_header(&mut self, header: &H) -> Result<()> {
        self.send_header_with_payload(header, &[])
    }
}

pub struct ReceiverData<H> {
    buffer: Vec<u8>,
    payload_offset: usize,
    used_buffers: BufferPool,
    had_packet_loss: bool,
    _phantom: PhantomData<H>,
}

impl<H> ReceiverData<H> {
    pub fn had_packet_loss(&self) -> bool {
        self.had_packet_loss
    }
}

impl<H: DeserializeOwned> ReceiverData<H> {
    pub fn get(&self) -> Result<(H, &[u8])> {
        let payload = &self.buffer[self.payload_offset..];

        let (header, decoded_size) =
            bincode::serde::decode_from_slice(payload, config::standard())?;

        Ok((header, &payload[decoded_size..]))
    }

    pub fn get_header(&self) -> Result<H> {
        Ok(self.get()?.0)
    }
}

impl<H> Drop for ReceiverData<H> {
    fn drop(&mut self) {
        self.used_buffers.lock().push(mem::take(&mut self.buffer));
    }
}

pub struct StreamReceiver<H> {
    payload_offset: usize,
    packet_receiver: mpsc::Receiver<ReconstructedPacket>,
    used_buffers: BufferPool,
    last_packet_index: Option<u32>,
    _phantom: PhantomData<H>,
}

// Wrapping comparison for packet indices.
// Problem: packet indices have a finite bit-width and we have to wrap around upon reaching the
// maximum value. This function provides proper ordering capability when wrapping around. The
// maximum index distance that two packets can have is u32::MAX / 2 (which is plenty for any
// reasonable circumstance).
fn wrapping_cmp(lhs: u32, rhs: u32) -> Ordering {
    const LOWER_BOUND: u32 = u32::MAX / 4;
    const UPPER_BOUND: u32 = u32::MAX - LOWER_BOUND;

    if lhs < LOWER_BOUND && rhs > UPPER_BOUND {
        // lhs wrapped around, so its "unwrapped" value would be `lhs as u64 + u32::MAX`
        Ordering::Greater
    } else if lhs > UPPER_BOUND && rhs < LOWER_BOUND {
        // rhs wrapped around
        Ordering::Less
    } else {
        lhs.cmp(&rhs)
    }
}

impl<H: DeserializeOwned + Serialize> StreamReceiver<H> {
    pub fn recv(&mut self, timeout: Duration) -> ConResult<ReceiverData<H>> {
        let packet = self
            .packet_receiver
            .recv_timeout(timeout)
            .handle_try_again()?;

        let mut had_packet_loss = false;

        if let Some(last_idx) = self.last_packet_index {
            // Use wrapping arithmetics
            match wrapping_cmp(packet.index, last_idx.wrapping_add(1)) {
                Ordering::Equal => (),
                Ordering::Greater => {
                    // Skipped some indices
                    had_packet_loss = true
                }
                Ordering::Less => {
                    // Old packet, discard
                    self.used_buffers.lock().push(packet.buffer);
                    return balvr_common::try_again();
                }
            }
        }
        self.last_packet_index = Some(packet.index);

        Ok(ReceiverData {
            buffer: packet.buffer,
            payload_offset: self.payload_offset,
            used_buffers: Arc::clone(&self.used_buffers),
            had_packet_loss,
            _phantom: PhantomData,
        })
    }
}

pub enum StreamSocketBuilder {
    Tcp(TcpListener),
    Udp(UdpSocket),
}

impl StreamSocketBuilder {
    pub fn listen_for_server(
        timeout: Duration,
        port: u16,
        stream_socket_config: SocketProtocol,
        stream_tos_config: Option<DscpTos>,
        buffer_config: SocketBufferConfig,
    ) -> Result<Self> {
        Ok(match stream_socket_config {
            SocketProtocol::Udp => {
                StreamSocketBuilder::Udp(udp::bind(port, stream_tos_config, buffer_config)?)
            }
            SocketProtocol::Tcp => StreamSocketBuilder::Tcp(tcp::bind(
                timeout,
                port,
                stream_tos_config,
                buffer_config,
            )?),
        })
    }

    pub fn accept_from_server(
        self,
        server_ip: IpAddr,
        port: u16,
        max_packet_size: usize,
        timeout: Duration,
    ) -> ConResult<StreamSocket> {
        let (send_socket, receive_socket) = match self {
            StreamSocketBuilder::Udp(socket) => {
                udp::connect(&socket, server_ip, port, timeout).to_con()?;
                udp::split_multiplexed(socket, max_packet_size).to_con()?
            }
            StreamSocketBuilder::Tcp(listener) => {
                let socket = tcp::accept_from_server(&listener, Some(server_ip), timeout)?;
                tcp::split_multiplexed(socket).to_con()?
            }
        };

        Ok(StreamSocket {
            send_socket: SharedWriter::new(send_socket),
            receive_socket,
            queues: StreamQueueTable::new(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    pub fn connect_to_client(
        timeout: Duration,
        client_ip: IpAddr,
        port: u16,
        protocol: SocketProtocol,
        dscp: Option<DscpTos>,
        buffer_config: SocketBufferConfig,
        max_packet_size: usize,
    ) -> ConResult<StreamSocket> {
        let (send_socket, receive_socket) = match protocol {
            SocketProtocol::Udp => {
                let socket = udp::bind(port, dscp, buffer_config).to_con()?;
                udp::connect(&socket, client_ip, port, timeout).to_con()?;
                udp::split_multiplexed(socket, max_packet_size).to_con()?
            }
            SocketProtocol::Tcp => {
                let socket = tcp::connect_to_client(timeout, &[client_ip], port, buffer_config)?;
                tcp::split_multiplexed(socket).to_con()?
            }
        };

        Ok(StreamSocket {
            send_socket: SharedWriter::new(send_socket),
            receive_socket,
            queues: StreamQueueTable::new(),
        })
    }
}

pub struct StreamSocket {
    send_socket: Arc<SharedWriter>,
    receive_socket: SocketReader,
    queues: StreamQueueTable,
}

impl StreamSocket {
    /// A stream whose packets wait their turn with the others, one shard at a time.
    pub fn request_stream<T>(&self, stream_id: u16) -> StreamSender<T> {
        self.new_sender(stream_id, false)
    }

    /// A stream of small packets, like audio, that bulk streams stop for between their shards.
    pub fn request_priority_stream<T>(&self, stream_id: u16) -> StreamSender<T> {
        self.new_sender(stream_id, true)
    }

    fn new_sender<T>(&self, stream_id: u16, priority: bool) -> StreamSender<T> {
        StreamSender {
            inner: Arc::clone(&self.send_socket),
            stream_id,
            priority,
            payload_offset: self.send_socket.payload_offset,
            max_shard_payload: self.send_socket.max_shard_payload,
            shards_per_burst: self.send_socket.shards_per_burst,
            next_packet_index: 0,
            used_buffers: vec![],
            _phantom: PhantomData,
        }
    }

    // max_concurrent_buffers: number of buffers allocated by this call which will be reused to
    // receive packets for this stream ID. If packets are not read fast enough, the shards received
    // for this particular stream will be discarded
    pub fn subscribe_to_stream<T>(
        &mut self,
        stream_id: u16,
        max_concurrent_buffers: usize,
    ) -> StreamReceiver<T> {
        let (packet_sender, packet_receiver) = mpsc::channel();
        let used_buffers = Arc::new(Mutex::new(vec![Vec::new(); max_concurrent_buffers]));

        self.queues.insert(
            stream_id,
            StreamRecvQueues {
                used_buffers: Arc::clone(&used_buffers),
                packet_queue: packet_sender,
            },
        );

        StreamReceiver {
            payload_offset: self.receive_socket.payload_offset(),
            packet_receiver,
            used_buffers,
            last_packet_index: None,
            _phantom: PhantomData,
        }
    }

    pub fn recv(&mut self) -> ConResult {
        self.receive_socket.recv(&self.queues)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use balvr_common::ConnectionError;
    use std::{
        net::TcpStream,
        thread,
        time::{Duration, Instant},
    };

    const BULK: u16 = 3;
    const PRIORITY: u16 = 2;

    /// A TCP stream socket pair on loopback: (sending side, receiving side).
    fn tcp_pair() -> (StreamSocket, StreamSocket) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let sending = TcpStream::connect(address).unwrap();
        let (receiving, _) = listener.accept().unwrap();
        receiving
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();

        let socket = |stream: TcpStream| {
            let (writer, reader) = tcp::split_multiplexed(stream).unwrap();
            StreamSocket {
                send_socket: SharedWriter::new(writer),
                receive_socket: reader,
                queues: StreamQueueTable::new(),
            }
        };
        (socket(sending), socket(receiving))
    }

    fn pattern(len: usize, seed: u8) -> Vec<u8> {
        (0..len)
            .map(|i| (i as u8).wrapping_mul(31).wrapping_add(seed))
            .collect()
    }

    #[test]
    fn udp_shards_rebuild_a_packet_with_a_short_final_shard() {
        use std::net::UdpSocket;

        let socket = || UdpSocket::bind("127.0.0.1:0").unwrap();
        let sending = socket();
        let receiving = socket();
        sending.connect(receiving.local_addr().unwrap()).unwrap();
        receiving.connect(sending.local_addr().unwrap()).unwrap();
        receiving
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();
        let wrap = |socket| {
            let (writer, reader) = udp::split_multiplexed(socket, 1200).unwrap();
            StreamSocket {
                send_socket: SharedWriter::new(writer),
                receive_socket: reader,
                queues: StreamQueueTable::new(),
            }
        };
        let (sending, mut receiving) = (wrap(sending), wrap(receiving));
        let mut receiver = receiving.subscribe_to_stream::<u32>(BULK, 2);
        let expected = pattern(2500, 7);
        sending
            .request_stream::<u32>(BULK)
            .send_header_with_payload(&18, &expected)
            .unwrap();

        let mut received = None;
        pump(&mut receiving, || {
            if let Ok(data) = receiver.recv(Duration::ZERO) {
                let (header, payload) = data.get().unwrap();
                received = Some((header, payload.to_vec()));
            }
            received.is_some()
        });
        assert_eq!(received, Some((18, expected)));
    }

    /// Reads the socket until `done` says to stop, or for 10 seconds.
    fn pump(socket: &mut StreamSocket, mut done: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !done() && Instant::now() < deadline {
            match socket.recv() {
                Ok(()) | Err(ConnectionError::TryAgain(_)) => (),
                Err(e) => panic!("{e}"),
            }
        }
    }

    #[test]
    fn tcp_shards_of_interleaved_streams_rebuild_whole_packets() {
        let (sending, mut receiving) = tcp_pair();
        let mut bulk_receiver = receiving.subscribe_to_stream::<u32>(BULK, 2);
        let mut priority_receiver = receiving.subscribe_to_stream::<u32>(PRIORITY, 2);

        let big = pattern(5 * tcp::MAX_SHARD_PAYLOAD + 123, 7);
        let small = pattern(100, 9);
        let mut bulk_sender = sending.request_stream::<u32>(BULK);
        let mut priority_sender = sending.request_priority_stream::<u32>(PRIORITY);
        let bulk = thread::spawn(move || bulk_sender.send_header_with_payload(&1, &big));
        priority_sender
            .send_header_with_payload(&2, &small)
            .unwrap();
        priority_sender.send_header(&3).unwrap();
        bulk.join().unwrap().unwrap();

        let mut received = Vec::new();
        pump(&mut receiving, || {
            while let Ok(data) = priority_receiver.recv(Duration::ZERO) {
                let (header, payload) = data.get().unwrap();
                received.push((header, payload.to_vec()));
            }
            while let Ok(data) = bulk_receiver.recv(Duration::ZERO) {
                let (header, payload) = data.get().unwrap();
                received.push((header, payload.to_vec()));
            }
            received.len() == 3
        });

        received.sort_by_key(|(header, _)| *header);
        assert_eq!(
            received,
            vec![
                (1, pattern(5 * tcp::MAX_SHARD_PAYLOAD + 123, 7)),
                (2, pattern(100, 9)),
                (3, vec![]),
            ]
        );
    }

    #[test]
    fn a_priority_packet_overtakes_a_big_packet_already_being_sent() {
        let (sending, mut receiving) = tcp_pair();
        let mut bulk_receiver = receiving.subscribe_to_stream::<()>(BULK, 1);
        let mut priority_receiver = receiving.subscribe_to_stream::<()>(PRIORITY, 1);

        // Far more than the OS send buffers hold, so the bulk sender is mid-packet, blocked on
        // the socket, when the priority packet is sent.
        let mut bulk_sender = sending.request_stream::<()>(BULK);
        let bulk = thread::spawn(move || {
            bulk_sender.send_header_with_payload(&(), &vec![1; 32 * 1024 * 1024])
        });
        thread::sleep(Duration::from_millis(100));
        let mut priority_sender = sending.request_priority_stream::<()>(PRIORITY);
        let priority =
            thread::spawn(move || priority_sender.send_header_with_payload(&(), &[2; 64]));

        let mut order = Vec::new();
        pump(&mut receiving, || {
            if priority_receiver.recv(Duration::ZERO).is_ok() {
                order.push(PRIORITY);
            }
            if bulk_receiver.recv(Duration::ZERO).is_ok() {
                order.push(BULK);
            }
            order.len() == 2
        });
        bulk.join().unwrap().unwrap();
        priority.join().unwrap().unwrap();

        assert_eq!(order, vec![PRIORITY, BULK]);
    }

    #[test]
    fn udp_reassembles_out_of_order_multi_word_shards_and_rejects_duplicates_and_short_shards() {
        use std::net::UdpSocket;

        const MAX_PACKET: usize = 64;
        const MAX_SHARD: usize = MAX_PACKET - udp::SHARD_PREFIX_SIZE; // 50 bytes
        const STREAM: u16 = 20; // exercises overflow table (>= INLINE_STREAMS)

        let raw_sender = UdpSocket::bind("127.0.0.1:0").unwrap();
        let raw_receiver = UdpSocket::bind("127.0.0.1:0").unwrap();
        raw_sender
            .connect(raw_receiver.local_addr().unwrap())
            .unwrap();
        raw_receiver
            .connect(raw_sender.local_addr().unwrap())
            .unwrap();
        raw_receiver
            .set_read_timeout(Some(Duration::from_millis(20)))
            .unwrap();

        let (_writer, reader) = udp::split_multiplexed(raw_receiver, MAX_PACKET).unwrap();
        let dummy = UdpSocket::bind("127.0.0.1:0").unwrap();
        let (dummy_writer, _) = udp::split_multiplexed(dummy, MAX_PACKET).unwrap();
        let mut receiving = StreamSocket {
            send_socket: SharedWriter::new(dummy_writer),
            receive_socket: reader,
            queues: StreamQueueTable::new(),
        };
        let mut receiver = receiving.subscribe_to_stream::<u32>(STREAM, 2);

        // 70 shards (> 64 bits so ShardBitset spans 2 u64 words), short final shard.
        let header: u32 = 42;
        let payload = pattern(69 * MAX_SHARD + 17, 3);
        let mut full_payload = bincode::serde::encode_to_vec(header, config::standard()).unwrap();
        full_payload.extend_from_slice(&payload);
        let shards_count = full_payload.len().div_ceil(MAX_SHARD);
        assert!(shards_count > 64);

        let build_shard = |packet_index: u32, shard_index: usize, truncate_by: usize| {
            let start = shard_index * MAX_SHARD;
            let end = usize::min(start + MAX_SHARD, full_payload.len()) - truncate_by;
            let mut datagram = Vec::with_capacity(udp::SHARD_PREFIX_SIZE + (end - start));
            datagram.extend_from_slice(&STREAM.to_le_bytes());
            datagram.extend_from_slice(&packet_index.to_le_bytes());
            datagram.extend_from_slice(&(shards_count as u32).to_le_bytes());
            datagram.extend_from_slice(&(shard_index as u32).to_le_bytes());
            datagram.extend_from_slice(&full_payload[start..end]);
            datagram
        };

        // Send a corrupted short non-final shard first; it must be rejected.
        raw_sender.send(&build_shard(0, 5, 10)).unwrap();
        // Send all valid shards in reverse order, plus a duplicate of shard 10.
        for shard_index in (0..shards_count).rev() {
            raw_sender.send(&build_shard(0, shard_index, 0)).unwrap();
            if shard_index == 10 {
                raw_sender.send(&build_shard(0, shard_index, 0)).unwrap();
            }
        }

        let mut received = None;
        pump(&mut receiving, || {
            if let Ok(data) = receiver.recv(Duration::ZERO) {
                let (h, p) = data.get().unwrap();
                received = Some((h, p.to_vec()));
            }
            received.is_some()
        });
        assert_eq!(received, Some((header, payload.clone())));

        // Send a second packet to confirm recycled buffer & bitset work cleanly.
        for shard_index in 0..shards_count {
            raw_sender.send(&build_shard(1, shard_index, 0)).unwrap();
        }
        let mut received2 = None;
        pump(&mut receiving, || {
            if let Ok(data) = receiver.recv(Duration::ZERO) {
                let (h, p) = data.get().unwrap();
                received2 = Some((h, p.to_vec()));
            }
            received2.is_some()
        });
        assert_eq!(received2, Some((header, payload)));
    }
}
