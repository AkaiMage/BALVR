// https://cs.android.com/android/platform/superproject/main/+/7dbe542b9a93fb3cee6c528e16e2d02a26da7cc0:packages/modules/adb/transport.cpp;l=1409
// The serial number is printed with a "%-22s" format, meaning that it's a left-aligned space-padded string of 22 characters.
const SERIAL_NUMBER_COLUMN_LENGTH: usize = 22;

// https://cs.android.com/android/platform/superproject/main/+/7dbe542b9a93fb3cee6c528e16e2d02a26da7cc0:packages/modules/adb/adb.h;l=104-122
#[derive(Debug)]
pub enum ConnectionState {
    Authorizing,
    Bootloader,
    Connecting,
    Detached,
    Device,
    Host,
    NoPermissions, // https://cs.android.com/android/platform/superproject/main/+/main:system/core/diagnose_usb/diagnose_usb.cpp;l=83-90
    Offline,
    Recovery,
    Rescue,
    Sideload,
    Unauthorized,
}

pub fn parse_connection_state(value: &str) -> Option<ConnectionState> {
    match value {
        "authorizing" => Some(ConnectionState::Authorizing),
        "bootloader" => Some(ConnectionState::Bootloader),
        "connecting" => Some(ConnectionState::Connecting),
        "detached" => Some(ConnectionState::Detached),
        "device" => Some(ConnectionState::Device),
        "host" => Some(ConnectionState::Host),
        "offline" => Some(ConnectionState::Offline),
        "recovery" => Some(ConnectionState::Recovery),
        "rescue" => Some(ConnectionState::Rescue),
        "sideload" => Some(ConnectionState::Sideload),
        "unauthorized" => Some(ConnectionState::Unauthorized),
        _ => None,
    }
}

fn parse_pair(pair: &str) -> Option<String> {
    let mut slice = pair.split(':');
    let _key = slice.next();

    slice.next().map(|value| value.to_string())
}

// https://cs.android.com/android/platform/superproject/main/+/7dbe542b9a93fb3cee6c528e16e2d02a26da7cc0:packages/modules/adb/adb.h;l=95-100
#[derive(Debug)]
pub enum TransportType {
    Usb,
    Local,
    Any,
    Host,
}

pub fn parse_transport_type(pair: &str) -> Option<TransportType> {
    let mut slice = pair.split(':');
    let _key = slice.next();

    if let Ok(value) = slice.next()?.parse::<u8>() {
        match value {
            0 => Some(TransportType::Usb),
            1 => Some(TransportType::Local),
            2 => Some(TransportType::Any),
            3 => Some(TransportType::Host),
            _ => None,
        }
    } else {
        None
    }
}

// https://cs.android.com/android/platform/superproject/main/+/7dbe542b9a93fb3cee6c528e16e2d02a26da7cc0:packages/modules/adb/transport.cpp;l=1398
#[derive(Debug)]
pub struct Device {
    pub connection_state: Option<ConnectionState>,
    pub device: Option<String>,
    pub model: Option<String>,
    pub product: Option<String>,
    pub serial: Option<String>,
    pub transport_type: Option<TransportType>,
}

pub fn parse_device(line: &str) -> Option<Device> {
    if line.len() < SERIAL_NUMBER_COLUMN_LENGTH
        || !line.is_char_boundary(SERIAL_NUMBER_COLUMN_LENGTH)
    {
        return None;
    }
    let (left, right) = line.split_at(SERIAL_NUMBER_COLUMN_LENGTH);
    let serial = (!left.contains("(no serial number)")).then(|| left.trim().to_owned());
    let mut remaining = right.trim();

    let connection_state = if remaining.starts_with("no permissions") {
        // Since the current user's name can be printed in the error message,
        // we are gambling that there's not a "]" in it.
        if let Some((_, right)) = remaining.split_once(']') {
            remaining = right;
            Some(ConnectionState::NoPermissions)
        } else {
            Some(ConnectionState::NoPermissions)
        }
    } else if let Some((left, right)) = remaining.split_once(' ') {
        remaining = right;
        parse_connection_state(left)
    } else {
        parse_connection_state(remaining)
    };

    let mut slices = remaining.split_whitespace();
    let product = slices.next().and_then(parse_pair);
    let model = slices.next().and_then(parse_pair);
    let device = slices.next().and_then(parse_pair);
    let transport_type = slices.next().and_then(parse_transport_type);

    Some(Device {
        connection_state,
        device,
        model,
        product,
        serial,
        transport_type,
    })
}

#[derive(Debug)]
pub struct ForwardedPorts {
    pub local: u16,
    pub remote: u16,
    pub serial: String,
}

pub fn parse_forwarded_ports(line: &str) -> Option<ForwardedPorts> {
    let mut slices = line.split_whitespace();
    let serial = slices.next();
    let local = parse_port(slices.next()?);
    let remote = parse_port(slices.next()?);

    if let Some(serial) = serial
        && let Some(local) = local
        && let Some(remote) = remote
    {
        Some(ForwardedPorts {
            local,
            remote,
            serial: serial.to_owned(),
        })
    } else {
        None
    }
}

fn parse_port(value: &str) -> Option<u16> {
    let mut slices = value.split(':');
    let _protocol = slices.next();
    let maybe_port = slices.next();

    maybe_port.and_then(|p| p.parse::<u16>().ok())
}

/// Headset Wi-Fi address from `ip -4 addr` output. Only `wlan*` interfaces count: a USB
/// tethering (`rndis0`) or Wi-Fi Direct (`p2p-wlan0-0`) address is unreachable once the cable is
/// unplugged, so saving one would replace a working fallback with a dead one.
pub fn wifi_ipv4(text: &str) -> Option<std::net::Ipv4Addr> {
    let mut current_iface = String::new();

    for line in text.lines() {
        let trimmed = line.trim();
        if let Some(iface) = header_interface_name(trimmed) {
            current_iface = iface.to_owned();
        }
        if current_iface.starts_with("wlan")
            && let Some(ip) = inet_ipv4(trimmed)
            && !ip.is_loopback()
            && !ip.is_unspecified()
            && !ip.is_link_local()
        {
            return Some(ip);
        }
    }

    None
}

/// Interface name from an `ip` header line (`5: wlan0: <...>`, `5: wlan0    inet ...` or
/// `7: rmnet0@if3: <...>`). Address lines start with `inet` and yield `None`.
fn header_interface_name(line: &str) -> Option<&str> {
    let (index, rest) = line.split_once(':')?;
    if index.is_empty() || !index.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    rest.trim()
        .split(|c: char| c == ':' || c == '@' || c.is_whitespace())
        .next()
        .filter(|name| !name.is_empty())
}

fn inet_ipv4(line: &str) -> Option<std::net::Ipv4Addr> {
    let mut parts = line.split_whitespace();
    while let Some(part) = parts.next() {
        if part == "inet" {
            let addr = parts.next()?.split('/').next()?;
            return addr.parse().ok();
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::{ConnectionState, parse_device, wifi_ipv4};

    #[test]
    fn device_authorization_without_metadata_is_observable() {
        let device = parse_device(&format!("{:<22} unauthorized", "pico-serial")).unwrap();
        assert!(matches!(
            device.connection_state,
            Some(ConnectionState::Unauthorized)
        ));
        let device = parse_device(&format!("{:<22} offline", "pico-serial")).unwrap();
        assert!(matches!(
            device.connection_state,
            Some(ConnectionState::Offline)
        ));
        let device = parse_device(&format!("{:<22} device", "pico-serial")).unwrap();
        assert!(matches!(
            device.connection_state,
            Some(ConnectionState::Device)
        ));
    }

    #[test]
    fn missing_usb_permissions_and_empty_listing_are_distinct() {
        let device = parse_device(&format!("{:<22} no permissions", "(no serial number)")).unwrap();
        assert!(matches!(
            device.connection_state,
            Some(ConnectionState::NoPermissions)
        ));
        assert!(device.serial.is_none());
        assert!(parse_device("").is_none());
    }

    #[test]
    fn wifi_address_prefers_wlan_over_usb_tethering() {
        let text = "\
1: lo: <LOOPBACK,UP,LOWER_UP>
    inet 127.0.0.1/8 scope host lo
3: rndis0: <BROADCAST,MULTICAST,UP,LOWER_UP>
    inet 192.168.42.129/24 scope global rndis0
5: wlan0: <BROADCAST,MULTICAST,UP,LOWER_UP>
    inet 192.168.1.42/24 brd 192.168.1.255 scope global wlan0
";
        assert_eq!(
            wifi_ipv4(text).map(|ip| ip.to_string()).as_deref(),
            Some("192.168.1.42")
        );
    }

    #[test]
    fn wifi_address_ignores_non_wlan_interfaces() {
        // Wi-Fi is off: only USB tethering and Wi-Fi Direct have addresses.
        let text = "\
3: rndis0: <BROADCAST,MULTICAST,UP,LOWER_UP>
    inet 192.168.42.129/24 scope global rndis0
5: wlan0: <NO-CARRIER,BROADCAST,MULTICAST,UP>
6: p2p-wlan0-0: <BROADCAST,MULTICAST,UP,LOWER_UP>
    inet 192.168.49.1/24 scope global p2p-wlan0-0:1
";
        assert_eq!(wifi_ipv4(text), None);
    }

    #[test]
    fn wifi_address_reads_one_line_ip_output() {
        let text = "\
1: lo    inet 127.0.0.1/8 scope host lo
3: wlan0    inet 10.0.0.8/24 brd 10.0.0.255 scope global wlan0
";
        assert_eq!(
            wifi_ipv4(text).map(|ip| ip.to_string()).as_deref(),
            Some("10.0.0.8")
        );
    }
}
