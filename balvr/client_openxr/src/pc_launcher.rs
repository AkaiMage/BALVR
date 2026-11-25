use balvr_packets::{LAUNCHER_PORT, LauncherRequest, LauncherResponse, LauncherStatus};
use std::{
    io::{BufRead, BufReader, Write},
    net::{IpAddr, Ipv4Addr, SocketAddr, TcpStream, UdpSocket},
    thread,
    time::Duration,
};

#[derive(Clone)]
pub struct DiscoveredPcAgent {
    pub ip: IpAddr,
    pub status: LauncherStatus,
    pub via_usb: bool,
}

pub fn send_launcher_tcp(ip: IpAddr, req: &LauncherRequest) -> Option<LauncherResponse> {
    let addr = SocketAddr::new(ip, LAUNCHER_PORT);
    let mut stream = TcpStream::connect_timeout(&addr, Duration::from_millis(250)).ok()?;
    let _ = stream.set_read_timeout(Some(Duration::from_millis(400)));
    let _ = stream.set_write_timeout(Some(Duration::from_millis(400)));
    let bytes = req.to_json_bytes().ok()?;
    stream.write_all(&bytes).ok()?;
    let mut line = String::new();
    let mut reader = BufReader::new(stream);
    reader.read_line(&mut line).ok()?;
    LauncherResponse::from_json_str(&line).ok()
}

fn probe_lan_agent(client_hostname: &str) -> Option<DiscoveredPcAgent> {
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0)).ok()?;
    let _ = socket.set_broadcast(true);
    let _ = socket.set_read_timeout(Some(Duration::from_millis(250)));
    let req = LauncherRequest::Status {
        client_hostname: client_hostname.to_owned(),
    };
    let bytes = req.to_json_bytes().ok()?;
    let _ = socket.send_to(
        &bytes,
        SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), LAUNCHER_PORT),
    );
    let mut buf = [0u8; 1024];
    let (len, peer) = socket.recv_from(&mut buf).ok()?;
    let text = std::str::from_utf8(&buf[..len]).ok()?;
    if let Ok(LauncherResponse::Status(status)) = LauncherResponse::from_json_str(text) {
        Some(DiscoveredPcAgent {
            ip: peer.ip(),
            status,
            via_usb: false,
        })
    } else {
        None
    }
}

pub fn probe_pc_agent(client_hostname: &str) -> Option<DiscoveredPcAgent> {
    let req = LauncherRequest::Status {
        client_hostname: client_hostname.to_owned(),
    };
    // Prefer USB (`adb reverse tcp:9945 tcp:9945`) over LAN broadcast.
    let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
    if let Some(LauncherResponse::Status(status)) = send_launcher_tcp(loopback, &req) {
        return Some(DiscoveredPcAgent {
            ip: loopback,
            status,
            via_usb: true,
        });
    }
    probe_lan_agent(client_hostname)
}

/// Sends a remote launcher command (`LaunchVr`, `LaunchDesktop`, `StopAll`) asynchronously over
/// USB loopback first, falling back to LAN agent discovery.
pub fn send_request_async(client_hostname: String, req: LauncherRequest) {
    thread::spawn(move || {
        let loopback = IpAddr::V4(Ipv4Addr::LOCALHOST);
        if send_launcher_tcp(loopback, &req).is_some() {
            return;
        }
        if let Some(agent) = probe_lan_agent(&client_hostname) {
            let _ = send_launcher_tcp(agent.ip, &req);
        }
    });
}
