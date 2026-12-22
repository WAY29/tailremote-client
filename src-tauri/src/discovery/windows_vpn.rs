//! Read known tunnel destinations from Windows, never VPN keys or public endpoints.
use super::{direct, Device};
use std::{collections::HashMap, io, net::IpAddr, ptr, slice};
use windows_sys::Win32::{
    NetworkManagement::{
        IpHelper::{
            FreeMibTable, GetBestInterfaceEx, GetIfEntry2, GetIfTable2, GetIpForwardTable2,
            GetIpNetTable2, MIB_IF_ROW2, MIB_IPFORWARD_ROW2, MIB_IPNET_ROW2,
        },
        Ndis::IfOperStatusUp,
    },
    Networking::WinSock::{
        NlnsProbe, NlnsReachable, AF_INET, AF_INET6, AF_UNSPEC, MIB_IPPROTO_LOCAL, SOCKADDR_INET,
    },
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Vpn {
    WireGuard,
    ZeroTier,
}

fn adapter_kind(field: &[u16]) -> Option<Vpn> {
    let end = field.iter().position(|&c| c == 0).unwrap_or(field.len());
    let name = String::from_utf16_lossy(&field[..end]).to_ascii_lowercase();
    if name.starts_with("wireguard") {
        return Some(Vpn::WireGuard);
    }
    if name.contains("zerotier") || name.starts_with("zttap") {
        return Some(Vpn::ZeroTier);
    }
    None
}

fn adapter(row: &MIB_IF_ROW2) -> Option<Vpn> {
    if row.OperStatus != IfOperStatusUp {
        return None;
    }
    adapter_kind(&row.Description).or_else(|| adapter_kind(&row.Alias))
}

fn trusted_tunnel(row: &MIB_IF_ROW2) -> bool {
    // Aliases are useful discovery hints, not grounds to grant browser permissions.
    row.OperStatus == IfOperStatusUp && adapter_kind(&row.Description).is_some()
}

fn address(addr: &SOCKADDR_INET) -> Option<IpAddr> {
    // SAFETY: si_family selects the active SOCKADDR_INET union member.
    unsafe {
        match addr.si_family {
            AF_INET => Some(IpAddr::from(addr.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes())),
            AF_INET6 => Some(IpAddr::from(addr.Ipv6.sin6_addr.u.Byte)),
            _ => None,
        }
    }
}

fn candidate(row: &MIB_IPNET_ROW2, interfaces: &HashMap<u32, Vpn>) -> Option<Device> {
    if !(NlnsProbe..=NlnsReachable).contains(&row.State) {
        return None;
    }
    let source = match interfaces.get(&row.InterfaceIndex)? {
        // WireGuard is a layer-3 tunnel: its dynamic entries have no Ethernet address.
        Vpn::WireGuard => "WireGuard",
        Vpn::ZeroTier if row.PhysicalAddressLength == 6 && row.PhysicalAddress[0] & 1 == 0 => {
            "ZeroTier"
        }
        Vpn::ZeroTier => return None,
    };
    direct(address(&row.Address)?, 7444, None, source)
}

fn wireguard_route(row: &MIB_IPFORWARD_ROW2, interfaces: &HashMap<u32, Vpn>) -> Option<Device> {
    if interfaces.get(&row.InterfaceIndex) != Some(&Vpn::WireGuard)
        || row.Loopback
        || row.Protocol == MIB_IPPROTO_LOCAL
        || row.ValidLifetime == 0
    {
        return None;
    }
    // A hub's AllowedIPs subnet is a route, not a list of members.
    let prefix = &row.DestinationPrefix;
    let ip = address(&prefix.Prefix)?;
    if prefix.PrefixLength != if ip.is_ipv4() { 32 } else { 128 } {
        return None;
    }
    direct(ip, 7444, None, "WireGuard")
}

fn best_interface(addr: &SOCKADDR_INET) -> Option<u32> {
    let mut index = 0;
    let result = unsafe { GetBestInterfaceEx(ptr::from_ref(addr).cast(), &mut index) };
    (result == 0).then_some(index)
}

pub(super) fn vpn_route(ip: IpAddr) -> bool {
    let mut addr = SOCKADDR_INET::default();
    match ip {
        IpAddr::V4(ip) => {
            addr.Ipv4.sin_family = AF_INET;
            addr.Ipv4.sin_addr.S_un.S_addr = u32::from_ne_bytes(ip.octets());
        }
        IpAddr::V6(ip) => {
            addr.Ipv6.sin6_family = AF_INET6;
            addr.Ipv6.sin6_addr.u.Byte = ip.octets();
        }
    }
    let Some(index) = best_interface(&addr) else {
        return false;
    };
    let mut row = MIB_IF_ROW2 {
        InterfaceIndex: index,
        ..Default::default()
    };
    unsafe { GetIfEntry2(&mut row) == 0 && trusted_tunnel(&row) }
}

pub(super) fn devices() -> io::Result<Vec<Device>> {
    let mut adapters = ptr::null_mut();
    // SAFETY: IP Helper returns NumEntries contiguous rows. Copy out only the
    // interface indexes and device values before freeing each OS-owned table.
    unsafe {
        let error = GetIfTable2(&mut adapters);
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error as i32));
        }
        let rows = slice::from_raw_parts(
            ptr::addr_of!((*adapters).Table).cast::<MIB_IF_ROW2>(),
            (*adapters).NumEntries as usize,
        );
        let interfaces: HashMap<_, _> = rows
            .iter()
            .filter_map(|r| Some((r.InterfaceIndex, adapter(r)?)))
            .collect();
        FreeMibTable(adapters.cast());
        if interfaces.is_empty() {
            return Ok(Vec::new());
        }

        let mut neighbors = ptr::null_mut();
        let error = GetIpNetTable2(AF_UNSPEC, &mut neighbors);
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error as i32));
        }
        let rows = slice::from_raw_parts(
            ptr::addr_of!((*neighbors).Table).cast::<MIB_IPNET_ROW2>(),
            (*neighbors).NumEntries as usize,
        );
        let mut devices = Vec::new();
        for row in rows {
            let Some(device) = candidate(row, &interfaces) else {
                continue;
            };
            // Reject cached destinations that now route to an overlapping LAN instead.
            if best_interface(&row.Address) == Some(row.InterfaceIndex) {
                devices.push(device);
            }
        }
        FreeMibTable(neighbors.cast());
        if interfaces.values().any(|vpn| *vpn == Vpn::WireGuard) {
            let mut routes = ptr::null_mut();
            let error = GetIpForwardTable2(AF_UNSPEC, &mut routes);
            if error != 0 {
                return Err(io::Error::from_raw_os_error(error as i32));
            }
            let rows = slice::from_raw_parts(
                ptr::addr_of!((*routes).Table).cast::<MIB_IPFORWARD_ROW2>(),
                (*routes).NumEntries as usize,
            );
            for row in rows {
                if let Some(device) = wireguard_route(row, &interfaces) {
                    if best_interface(&row.DestinationPrefix.Prefix) == Some(row.InterfaceIndex) {
                        devices.push(device);
                    }
                }
            }
            FreeMibTable(routes.cast());
        }
        Ok(devices)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::Networking::WinSock::{NlnsIncomplete, NlnsStale};

    #[test]
    fn read_local_vpn_snapshot_without_connecting() {
        let snapshot = devices().unwrap();
        let count = snapshot.iter().filter(|d| d.source == "WireGuard").count();
        let routed = snapshot
            .iter()
            .filter(|d| d.source == "WireGuard")
            .filter(|d| {
                super::super::vpn_http_endpoint(&url::Url::parse(&d.origin).unwrap()).is_some()
            })
            .count();
        println!("WireGuard candidates: {count}, matching active tunnel routes: {routed}");
        assert!(snapshot.iter().all(|d| d.origin.ends_with(":7444")));
    }

    #[test]
    fn an_adapter_alias_cannot_grant_web_permissions() {
        let mut row = MIB_IF_ROW2 {
            OperStatus: IfOperStatusUp,
            ..Default::default()
        };
        for (slot, c) in row.Alias.iter_mut().zip("WireGuard Tunnel".encode_utf16()) {
            *slot = c;
        }
        assert_eq!(adapter(&row), Some(Vpn::WireGuard));
        assert!(!trusted_tunnel(&row));
        row.Description = row.Alias;
        assert!(trusted_tunnel(&row));
        row.OperStatus = 2;
        assert!(!trusted_tunnel(&row));
    }

    #[test]
    fn only_up_supported_tunnel_adapters() {
        let mut row = MIB_IF_ROW2 {
            OperStatus: IfOperStatusUp,
            ..Default::default()
        };
        for (description, expected) in [
            ("Ethernet", None),
            ("Wintun Userspace Tunnel", None),
            ("ZeroTier One Virtual Port", Some(Vpn::ZeroTier)),
            ("WireGuard Tunnel #2", Some(Vpn::WireGuard)),
        ] {
            row.Description.fill(0);
            for (unit, ch) in row.Description.iter_mut().zip(description.encode_utf16()) {
                *unit = ch;
            }
            assert_eq!(adapter(&row), expected);
        }
        row.OperStatus = 2;
        assert_eq!(adapter(&row), None);
    }

    #[test]
    fn only_resolved_private_neighbors_of_the_selected_adapter() {
        let interfaces = HashMap::from([(7, Vpn::ZeroTier)]);
        let mut row = MIB_IPNET_ROW2 {
            InterfaceIndex: 7,
            State: NlnsStale,
            PhysicalAddressLength: 6,
            ..Default::default()
        };
        row.PhysicalAddress[0] = 0x02;
        row.Address.Ipv4.sin_family = AF_INET;
        row.Address.Ipv4.sin_addr.S_un.S_addr = u32::from_ne_bytes([10, 42, 0, 17]);
        let device = candidate(&row, &interfaces).unwrap();
        assert_eq!(device.origin, "http://10.42.0.17:7444");
        assert_eq!(device.source, "ZeroTier");
        assert!(candidate(&row, &HashMap::new()).is_none());
        row.State = NlnsIncomplete;
        assert!(candidate(&row, &interfaces).is_none());
        row.State = NlnsReachable;
        row.Address.Ipv4.sin_addr.S_un.S_addr = u32::from_ne_bytes([8, 8, 8, 8]);
        assert!(candidate(&row, &interfaces).is_none());
        row.Address.Ipv6.sin6_family = AF_INET6;
        row.Address.Ipv6.sin6_addr.u.Byte =
            "fd00::17".parse::<std::net::Ipv6Addr>().unwrap().octets();
        assert_eq!(
            candidate(&row, &interfaces).unwrap().origin,
            "http://[fd00::17]:7444"
        );
    }

    #[test]
    fn wireguard_hub_uses_dynamic_destinations_without_a_mac_address() {
        let interfaces = HashMap::from([(7, Vpn::WireGuard)]);
        let mut row = MIB_IPNET_ROW2 {
            InterfaceIndex: 7,
            State: NlnsReachable,
            ..Default::default()
        };
        row.Address.Ipv4.sin_family = AF_INET;
        row.Address.Ipv4.sin_addr.S_un.S_addr = u32::from_ne_bytes([10, 8, 0, 3]);
        let device = candidate(&row, &interfaces).unwrap();
        assert_eq!(device.origin, "http://10.8.0.3:7444");
        assert_eq!(device.source, "WireGuard");
        assert!(candidate(&row, &HashMap::from([(7, Vpn::ZeroTier)])).is_none());
        row.State = NlnsIncomplete;
        assert!(candidate(&row, &interfaces).is_none());
    }

    #[test]
    fn wireguard_accepts_host_routes_not_subnets_or_local_addresses() {
        let interfaces = HashMap::from([(3, Vpn::WireGuard)]);
        let mut row = MIB_IPFORWARD_ROW2 {
            InterfaceIndex: 3,
            ValidLifetime: u32::MAX,
            ..Default::default()
        };
        row.DestinationPrefix.Prefix.Ipv4.sin_family = AF_INET;
        row.DestinationPrefix.Prefix.Ipv4.sin_addr.S_un.S_addr = u32::from_ne_bytes([10, 8, 0, 3]);
        for prefix in [0, 24, 31] {
            row.DestinationPrefix.PrefixLength = prefix;
            assert!(wireguard_route(&row, &interfaces).is_none());
        }
        row.DestinationPrefix.PrefixLength = 32;
        assert_eq!(
            wireguard_route(&row, &interfaces).unwrap().origin,
            "http://10.8.0.3:7444"
        );
        row.DestinationPrefix.Prefix.Ipv6.sin6_family = AF_INET6;
        row.DestinationPrefix.Prefix.Ipv6.sin6_addr.u.Byte =
            "fd00::3".parse::<std::net::Ipv6Addr>().unwrap().octets();
        row.DestinationPrefix.PrefixLength = 128;
        assert_eq!(
            wireguard_route(&row, &interfaces).unwrap().origin,
            "http://[fd00::3]:7444"
        );
        row.Protocol = MIB_IPPROTO_LOCAL;
        assert!(wireguard_route(&row, &interfaces).is_none());
    }
}
