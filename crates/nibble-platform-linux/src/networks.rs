// SPDX-License-Identifier: GPL-3.0-or-later
//! Which network this machine is on, for "where to sync" (docs/protocol/03 §3.4a).
//!
//! - **Wi-Fi** is named by its SSID, from nl80211 over generic netlink. That needs no
//!   privileges and works whatever manages the connection (NetworkManager, iwd, ...).
//! - **Wired** is named by the hardware address of the default gateway (routing and neighbour
//!   tables over rtnetlink).
//! - Container, bridge and VPN interfaces are never "the network", and an interface that cannot
//!   be identified is not listed.
//!
//! An SSID or a gateway address can be copied by anyone, so this is about privacy, not
//! protection (09 §9.3). Network names are private: callers must not log them.
//!
//! The requests and parsers are written out here (a few fixed messages); the parsers take
//! whatever bytes arrive and skip what does not fit.

use std::fmt::Write as _;
use std::io;
use std::net::IpAddr;

use rtnetlink::sys::{Socket, SocketAddr};

use crate::iface;

/// A network this machine is on.
#[derive(Clone, PartialEq, Eq)]
pub struct Network {
    /// Stable identifier (`wifi:<SSID in hex>` or `wired:<gateway hardware address>`).
    pub id: String,
    /// For the user: the SSID, or "Wired network (interface, gateway)".
    pub name: String,
    /// The interface that is on it.
    pub interface: String,
}

impl std::fmt::Debug for Network {
    /// Without the names, which are private.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Network")
            .field("interface", &self.interface)
            .finish_non_exhaustive()
    }
}

const NETLINK_ROUTE: isize = 0;
const NETLINK_GENERIC: isize = 16;

const NLM_F_REQUEST: u16 = 0x01;
const NLM_F_DUMP: u16 = 0x300;
const NLMSG_ERROR: u16 = 2;
const NLMSG_DONE: u16 = 3;

const RTM_NEWLINK: u16 = 16;
const RTM_GETLINK: u16 = 18;
const RTM_NEWROUTE: u16 = 24;
const RTM_GETROUTE: u16 = 26;
const RTM_NEWNEIGH: u16 = 28;
const RTM_GETNEIGH: u16 = 30;

const IFLA_IFNAME: u16 = 3;
const IFLA_LINKINFO: u16 = 18;
const IFLA_INFO_KIND: u16 = 1;
const ARPHRD_ETHER: u16 = 1;
const RTA_OIF: u16 = 4;
const RTA_GATEWAY: u16 = 5;
const RTA_PRIORITY: u16 = 6;
const RT_TABLE_MAIN: u8 = 254;
const RTN_UNICAST: u8 = 1;
const NDA_DST: u16 = 1;
const NDA_LLADDR: u16 = 2;

const GENL_ID_CTRL: u16 = 0x10;
const CTRL_CMD_GETFAMILY: u8 = 3;
const CTRL_ATTR_FAMILY_ID: u16 = 1;
const CTRL_ATTR_FAMILY_NAME: u16 = 2;
const NL80211_CMD_GET_INTERFACE: u8 = 5;
const NL80211_ATTR_IFINDEX: u16 = 3;
const NL80211_ATTR_IFTYPE: u16 = 5;
const NL80211_ATTR_SSID: u16 = 52;
const NL80211_IFTYPE_STATION: u32 = 2;
const NL80211_IFTYPE_P2P_CLIENT: u32 = 8;

/// One netlink message: type and payload.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Message {
    kind: u16,
    body: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Link {
    index: u32,
    name: String,
    ethernet: bool,
    /// The kind of a software interface (`bridge`, `veth`, ...); `None` for hardware.
    kind: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Wireless {
    index: u32,
    /// The network it is connected to as a client.
    ssid: Option<Vec<u8>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DefaultRoute {
    index: u32,
    gateway: IpAddr,
    metric: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Neighbour {
    index: u32,
    ip: IpAddr,
    mac: [u8; 6],
}

fn u16_at(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_ne_bytes(
        b.get(at..at.checked_add(2)?)?.try_into().ok()?,
    ))
}

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_ne_bytes(
        b.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn align(n: usize) -> usize {
    n.saturating_add(3) & !3
}

/// The messages in one datagram. Stops at the first one whose length does not fit.
fn messages(mut data: &[u8]) -> Vec<Message> {
    let mut out = Vec::new();
    while let (Some(len), Some(kind)) = (u32_at(data, 0), u16_at(data, 4)) {
        let len = len as usize;
        let Some(body) = data.get(16..len) else {
            break;
        };
        out.push(Message {
            kind,
            body: body.to_vec(),
        });
        data = data.get(align(len)..).unwrap_or_default();
    }
    out
}

/// The attributes `(type, value)` after a fixed header of `header` bytes.
fn attributes(body: &[u8], header: usize) -> Vec<(u16, &[u8])> {
    let mut data = body.get(header..).unwrap_or_default();
    let mut out = Vec::new();
    while let (Some(len), Some(kind)) = (u16_at(data, 0), u16_at(data, 2)) {
        let len = usize::from(len);
        let Some(value) = data.get(4..len) else {
            break;
        };
        // The two top bits are flags (nested, byte order).
        out.push((kind & 0x3fff, value));
        data = data.get(align(len)..).unwrap_or_default();
    }
    out
}

fn find<'a>(attrs: &[(u16, &'a [u8])], kind: u16) -> Option<&'a [u8]> {
    attrs.iter().find(|(k, _)| *k == kind).map(|(_, v)| *v)
}

fn text(v: &[u8]) -> String {
    let end = v.iter().position(|b| *b == 0).unwrap_or(v.len());
    String::from_utf8_lossy(&v[..end]).into_owned()
}

fn ip(v: &[u8]) -> Option<IpAddr> {
    match v.len() {
        4 => Some(IpAddr::from(<[u8; 4]>::try_from(v).ok()?)),
        16 => Some(IpAddr::from(<[u8; 16]>::try_from(v).ok()?)),
        _ => None,
    }
}

/// `RTM_NEWLINK`: `ifinfomsg` (16 bytes) and attributes.
fn link(m: &Message) -> Option<Link> {
    if m.kind != RTM_NEWLINK {
        return None;
    }
    let attrs = attributes(&m.body, 16);
    Some(Link {
        index: u32_at(&m.body, 4)?,
        name: text(find(&attrs, IFLA_IFNAME)?),
        ethernet: u16_at(&m.body, 2)? == ARPHRD_ETHER,
        kind: find(&attrs, IFLA_LINKINFO)
            .and_then(|info| find(&attributes(info, 0), IFLA_INFO_KIND).map(text)),
    })
}

/// `RTM_NEWROUTE`: `rtmsg` (12 bytes) and attributes. Only unicast default routes of the main
/// table with one gateway.
fn default_route(m: &Message) -> Option<DefaultRoute> {
    let h = m.body.get(..12)?;
    let (dst_len, table, route_type) = (h[1], h[4], h[7]);
    if m.kind != RTM_NEWROUTE || dst_len != 0 || table != RT_TABLE_MAIN || route_type != RTN_UNICAST
    {
        return None;
    }
    let attrs = attributes(&m.body, 12);
    Some(DefaultRoute {
        index: u32_at(find(&attrs, RTA_OIF)?, 0)?,
        gateway: ip(find(&attrs, RTA_GATEWAY)?)?,
        metric: find(&attrs, RTA_PRIORITY)
            .and_then(|v| u32_at(v, 0))
            .unwrap_or(0),
    })
}

/// `RTM_NEWNEIGH`: `ndmsg` (12 bytes) and attributes.
fn neighbour(m: &Message) -> Option<Neighbour> {
    if m.kind != RTM_NEWNEIGH {
        return None;
    }
    let attrs = attributes(&m.body, 12);
    let mac = <[u8; 6]>::try_from(find(&attrs, NDA_LLADDR)?).ok()?;
    Some(Neighbour {
        index: u32_at(&m.body, 4)?,
        ip: ip(find(&attrs, NDA_DST)?)?,
        mac,
    })
    .filter(|n| n.mac != [0; 6])
}

/// The id of generic netlink family `family` in a `CTRL_CMD_GETFAMILY` answer.
fn family_id(m: &Message) -> Option<u16> {
    if m.kind != GENL_ID_CTRL {
        return None;
    }
    u16_at(find(&attributes(&m.body, 4), CTRL_ATTR_FAMILY_ID)?, 0)
}

/// An nl80211 interface: `genlmsghdr` (4 bytes) and attributes.
fn wireless(m: &Message, family: u16) -> Option<Wireless> {
    if m.kind != family {
        return None;
    }
    let attrs = attributes(&m.body, 4);
    let index = u32_at(find(&attrs, NL80211_ATTR_IFINDEX)?, 0)?;
    let client = find(&attrs, NL80211_ATTR_IFTYPE)
        .and_then(|v| u32_at(v, 0))
        .is_some_and(|t| t == NL80211_IFTYPE_STATION || t == NL80211_IFTYPE_P2P_CLIENT);
    let ssid = find(&attrs, NL80211_ATTR_SSID)
        .filter(|s| client && !s.is_empty() && s.len() <= 32)
        .map(<[u8]>::to_vec);
    Some(Wireless { index, ssid })
}

fn hex(bytes: &[u8], separator: &str) -> String {
    let mut s = String::new();
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 {
            s.push_str(separator);
        }
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// The networks, from what the kernel said.
fn identify(
    links: &[Link],
    wireless: &[Wireless],
    routes: &[DefaultRoute],
    neighbours: &[Neighbour],
) -> Vec<Network> {
    let mut out = Vec::new();
    for l in links {
        if let Some(w) = wireless.iter().find(|w| w.index == l.index) {
            // A Wi-Fi interface is never "wired", connected or not.
            if let Some(ssid) = &w.ssid {
                let name = String::from_utf8_lossy(ssid)
                    .chars()
                    .map(|c| if c.is_control() { '?' } else { c })
                    .collect();
                out.push(Network {
                    id: format!("wifi:{}", hex(ssid, "")),
                    name,
                    interface: l.name.clone(),
                });
            }
            continue;
        }
        let hardware = matches!(l.kind.as_deref(), None | Some("vlan" | "bond" | "team"));
        if !l.ethernet || !hardware || iface::is_virtual(&l.name) {
            continue;
        }
        let mut gateways: Vec<&DefaultRoute> =
            routes.iter().filter(|r| r.index == l.index).collect();
        // IPv4 first, then the preferred route: one stable answer.
        gateways.sort_by_key(|r| (r.gateway.is_ipv6(), r.metric, r.gateway));
        let found = gateways.iter().find_map(|r| {
            neighbours
                .iter()
                .find(|n| n.index == l.index && n.ip == r.gateway)
                .map(|n| (r.gateway, n.mac))
        });
        if let Some((gateway, mac)) = found {
            out.push(Network {
                id: format!("wired:{}", hex(&mac, ":")),
                name: format!("Wired network ({}, {gateway})", l.name),
                interface: l.name.clone(),
            });
        }
    }
    out
}

/// A request: header, fixed part, attributes.
fn request(kind: u16, flags: u16, fixed: &[u8], attrs: &[(u16, &[u8])]) -> Vec<u8> {
    let mut body = fixed.to_vec();
    for (k, v) in attrs {
        let len = u16::try_from(4 + v.len()).unwrap_or(u16::MAX);
        body.extend_from_slice(&len.to_ne_bytes());
        body.extend_from_slice(&k.to_ne_bytes());
        body.extend_from_slice(v);
        body.resize(align(body.len()), 0);
    }
    let mut out = Vec::new();
    let len = u32::try_from(16 + body.len()).unwrap_or(u32::MAX);
    out.extend_from_slice(&len.to_ne_bytes());
    out.extend_from_slice(&kind.to_ne_bytes());
    out.extend_from_slice(&(flags | NLM_F_REQUEST).to_ne_bytes());
    out.extend_from_slice(&[0; 8]); // sequence and port: one request per socket
    out.extend_from_slice(&body);
    out
}

/// The errno of an `NLMSG_ERROR` (0: an acknowledgement).
fn error_code(m: &Message) -> i32 {
    u32_at(&m.body, 0).map_or(0, |v| v.cast_signed().saturating_neg())
}

/// Send one request and collect the answer. The kernel answers netlink requests at once, so
/// the reads do not need a timeout.
fn ask(protocol: isize, request: &[u8]) -> io::Result<Vec<Message>> {
    let mut socket = Socket::new(protocol)?;
    socket.bind_auto()?;
    socket.send_to(request, &SocketAddr::new(0, 0), 0)?;
    let dump = u16_at(request, 6).is_some_and(|f| f & NLM_F_DUMP == NLM_F_DUMP);
    let mut out = Vec::new();
    // Far more datagrams than any table here needs.
    for _ in 0..10_000 {
        let (data, from) = socket.recv_from_full()?;
        if from.port_number() != 0 {
            continue; // not from the kernel
        }
        for m in messages(&data) {
            match m.kind {
                NLMSG_DONE => return Ok(out),
                NLMSG_ERROR => match error_code(&m) {
                    0 => return Ok(out),
                    e => return Err(io::Error::from_raw_os_error(e)),
                },
                _ => out.push(m),
            }
        }
        if !dump && !out.is_empty() {
            return Ok(out);
        }
    }
    Err(io::Error::other("netlink answer did not end"))
}

fn dump_wireless() -> io::Result<Vec<Wireless>> {
    let get = request(
        GENL_ID_CTRL,
        0,
        &[CTRL_CMD_GETFAMILY, 1, 0, 0],
        &[(CTRL_ATTR_FAMILY_NAME, b"nl80211\0")],
    );
    let family = match ask(NETLINK_GENERIC, &get) {
        Ok(m) => m.iter().find_map(family_id),
        // No such family: no Wi-Fi in this kernel.
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let Some(family) = family else {
        return Ok(Vec::new());
    };
    let dump = request(
        family,
        NLM_F_DUMP,
        &[NL80211_CMD_GET_INTERFACE, 0, 0, 0],
        &[],
    );
    Ok(ask(NETLINK_GENERIC, &dump)?
        .iter()
        .filter_map(|m| wireless(m, family))
        .collect())
}

/// The networks this machine is on now. Blocks for a few netlink round trips.
pub fn current_networks() -> io::Result<Vec<Network>> {
    let dump = |kind, header: usize| {
        ask(
            NETLINK_ROUTE,
            &request(kind, NLM_F_DUMP, &vec![0; header], &[]),
        )
    };
    let links: Vec<Link> = dump(RTM_GETLINK, 16)?.iter().filter_map(link).collect();
    let routes: Vec<DefaultRoute> = dump(RTM_GETROUTE, 12)?
        .iter()
        .filter_map(default_route)
        .collect();
    let neighbours: Vec<Neighbour> = dump(RTM_GETNEIGH, 12)?
        .iter()
        .filter_map(neighbour)
        .collect();
    Ok(identify(&links, &dump_wireless()?, &routes, &neighbours))
}

#[cfg(test)]
mod tests {
    use super::*;

    // The bytes are laid out as the kernel lays them out; names and addresses are made up.

    fn attr(kind: u16, value: &[u8]) -> Vec<u8> {
        let mut v = u16::try_from(4 + value.len())
            .unwrap()
            .to_ne_bytes()
            .to_vec();
        v.extend_from_slice(&kind.to_ne_bytes());
        v.extend_from_slice(value);
        v.resize(align(v.len()), 0);
        v
    }

    fn message(kind: u16, fixed: &[u8], attrs: &[Vec<u8>]) -> Vec<u8> {
        let mut body = fixed.to_vec();
        attrs.iter().for_each(|a| body.extend_from_slice(a));
        let mut v = u32::try_from(16 + body.len())
            .unwrap()
            .to_ne_bytes()
            .to_vec();
        v.extend_from_slice(&kind.to_ne_bytes());
        v.extend_from_slice(&[0; 10]);
        v.extend_from_slice(&body);
        v.resize(align(v.len()), 0);
        v
    }

    fn link_message(index: u32, name: &str, arphrd: u16, kind: Option<&str>) -> Vec<u8> {
        let mut fixed = vec![0, 0];
        fixed.extend_from_slice(&arphrd.to_ne_bytes());
        fixed.extend_from_slice(&index.to_ne_bytes());
        fixed.extend_from_slice(&[0; 8]);
        let mut attrs = vec![attr(IFLA_IFNAME, format!("{name}\0").as_bytes())];
        if let Some(k) = kind {
            let inner = attr(IFLA_INFO_KIND, format!("{k}\0").as_bytes());
            attrs.push(attr(IFLA_LINKINFO | 0x8000, &inner));
        }
        message(RTM_NEWLINK, &fixed, &attrs)
    }

    fn route_message(dst_len: u8, index: u32, gateway: &[u8], metric: u32) -> Vec<u8> {
        let fixed = [
            2,
            dst_len,
            0,
            0,
            RT_TABLE_MAIN,
            3,
            0,
            RTN_UNICAST,
            0,
            0,
            0,
            0,
        ];
        message(
            RTM_NEWROUTE,
            &fixed,
            &[
                attr(RTA_OIF, &index.to_ne_bytes()),
                attr(RTA_GATEWAY, gateway),
                attr(RTA_PRIORITY, &metric.to_ne_bytes()),
            ],
        )
    }

    fn neigh_message(index: u32, addr: &[u8], mac: &[u8]) -> Vec<u8> {
        let mut fixed = vec![2, 0, 0, 0];
        fixed.extend_from_slice(&index.to_ne_bytes());
        fixed.extend_from_slice(&[0; 4]);
        message(
            RTM_NEWNEIGH,
            &fixed,
            &[attr(NDA_DST, addr), attr(NDA_LLADDR, mac)],
        )
    }

    fn wifi_message(index: u32, iftype: u32, ssid: Option<&[u8]>) -> Vec<u8> {
        let mut attrs = vec![
            attr(NL80211_ATTR_IFINDEX, &index.to_ne_bytes()),
            attr(NL80211_ATTR_IFTYPE, &iftype.to_ne_bytes()),
        ];
        if let Some(s) = ssid {
            attrs.push(attr(NL80211_ATTR_SSID, s));
        }
        message(28, &[7, 1, 0, 0], &attrs)
    }

    const MAC: [u8; 6] = [0x02, 0x00, 0x5e, 0x10, 0x00, 0x01];

    fn parsed(data: &[u8]) -> Vec<Network> {
        let m = messages(data);
        identify(
            &m.iter().filter_map(link).collect::<Vec<_>>(),
            &m.iter().filter_map(|m| wireless(m, 28)).collect::<Vec<_>>(),
            &m.iter().filter_map(default_route).collect::<Vec<_>>(),
            &m.iter().filter_map(neighbour).collect::<Vec<_>>(),
        )
    }

    /// Messages of one dump kind each, as `current_networks` gets them.
    fn networks(links: &[Vec<u8>], wifi: &[Vec<u8>], rest: &[Vec<u8>]) -> Vec<Network> {
        let links = messages(&links.concat());
        let wifi = messages(&wifi.concat());
        let rest = messages(&rest.concat());
        identify(
            &links.iter().filter_map(link).collect::<Vec<_>>(),
            &wifi
                .iter()
                .filter_map(|m| wireless(m, 28))
                .collect::<Vec<_>>(),
            &rest.iter().filter_map(default_route).collect::<Vec<_>>(),
            &rest.iter().filter_map(neighbour).collect::<Vec<_>>(),
        )
    }

    #[test]
    fn wifi_by_ssid_and_wired_by_the_gateway() {
        let got = networks(
            &[
                link_message(2, "enp3s0", ARPHRD_ETHER, None),
                link_message(3, "wlan0", ARPHRD_ETHER, None),
            ],
            &[wifi_message(3, NL80211_IFTYPE_STATION, Some(b"Example"))],
            &[
                route_message(0, 2, &[192, 0, 2, 1], 100),
                route_message(0, 3, &[198, 51, 100, 1], 600),
                neigh_message(2, &[192, 0, 2, 1], &MAC),
            ],
        );
        assert_eq!(got.len(), 2);
        assert_eq!(got[0].id, "wired:02:00:5e:10:00:01");
        assert_eq!(got[0].name, "Wired network (enp3s0, 192.0.2.1)");
        assert_eq!(got[1].id, "wifi:4578616d706c65");
        assert_eq!(
            (got[1].name.as_str(), got[1].interface.as_str()),
            ("Example", "wlan0")
        );
        assert!(!format!("{got:?}").contains("Example"), "names are private");
    }

    #[test]
    fn virtual_interfaces_and_unknown_ones_are_no_network() {
        let gw = [192, 0, 2, 1];
        let mut links = Vec::new();
        let mut rest = Vec::new();
        let cases: [(&str, u16, Option<&str>); 6] = [
            ("br0", ARPHRD_ETHER, Some("bridge")),
            ("docker0", ARPHRD_ETHER, Some("bridge")),
            ("veth1", ARPHRD_ETHER, Some("veth")),
            ("tailscale0", 65534, Some("tun")),
            ("lan9", ARPHRD_ETHER, Some("wireguard")),
            ("virbr0", ARPHRD_ETHER, None),
        ];
        for (i, (name, arphrd, kind)) in (10u32..).zip(cases) {
            links.push(link_message(i, name, arphrd, kind));
            rest.push(route_message(0, i, &gw, 0));
            rest.push(neigh_message(i, &gw, &MAC));
        }
        // Hardware, but the gateway's address is not known (yet), or there is no gateway.
        links.push(link_message(2, "enp3s0", ARPHRD_ETHER, None));
        rest.push(route_message(0, 2, &gw, 0));
        links.push(link_message(3, "enp4s0", ARPHRD_ETHER, None));
        rest.push(route_message(24, 3, &gw, 0));
        rest.push(neigh_message(3, &gw, &MAC));
        links.push(link_message(4, "enp5s0", ARPHRD_ETHER, None));
        rest.push(route_message(0, 4, &gw, 0));
        rest.push(neigh_message(4, &gw, &[0; 6]));
        assert_eq!(networks(&links, &[], &rest), []);
    }

    #[test]
    fn a_wifi_interface_is_never_wired() {
        let gw = [192, 0, 2, 1];
        let links = [link_message(3, "wlan0", ARPHRD_ETHER, None)];
        let rest = [route_message(0, 3, &gw, 0), neigh_message(3, &gw, &MAC)];
        // Not connected, or an access point (its SSID is not a network we are on).
        for wifi in [
            wifi_message(3, NL80211_IFTYPE_STATION, None),
            wifi_message(3, 3, Some(b"Example")),
        ] {
            assert_eq!(networks(&links, &[wifi], &rest), []);
        }
    }

    #[test]
    fn family_id_and_errors() {
        let m = messages(&message(
            GENL_ID_CTRL,
            &[1, 2, 0, 0],
            &[
                attr(CTRL_ATTR_FAMILY_NAME, b"nl80211\0"),
                attr(CTRL_ATTR_FAMILY_ID, &28u16.to_ne_bytes()),
            ],
        ));
        assert_eq!(m.iter().find_map(family_id), Some(28));
        let m = messages(&message(NLMSG_ERROR, &(-2i32).to_ne_bytes(), &[]));
        assert_eq!(error_code(&m[0]), 2);
    }

    #[test]
    fn malformed_input_is_skipped() {
        let good = [
            link_message(3, "wlan0", ARPHRD_ETHER, Some("vlan")),
            wifi_message(3, NL80211_IFTYPE_STATION, Some(b"Example")),
            route_message(0, 3, &[192, 0, 2, 1], 0),
            neigh_message(3, &[192, 0, 2, 1], &MAC),
        ]
        .concat();
        assert_eq!(parsed(&good).len(), 1);
        // Every truncation, and every byte turned into 0 or 255: no panic.
        for end in 0..good.len() {
            let _ = parsed(&good[..end]);
        }
        for at in 0..good.len() {
            for value in [0, 1, 255] {
                let mut bad = good.clone();
                bad[at] = value;
                let _ = parsed(&bad);
            }
        }
        // Lengths that point past the end or before the start.
        assert_eq!(messages(&u32::MAX.to_ne_bytes().repeat(8)), []);
        assert_eq!(messages(&[0; 64]), []);
        assert!(attributes(&[0; 16], 0).is_empty());
        assert!(attributes(&[0; 4], 40).is_empty());
        // Wrong sizes of values.
        let short = message(
            RTM_NEWNEIGH,
            &[0; 12],
            &[attr(NDA_DST, &[1, 2, 3]), attr(NDA_LLADDR, &MAC)],
        );
        assert_eq!(messages(&short).iter().find_map(neighbour), None);
        let long = wifi_message(3, NL80211_IFTYPE_STATION, Some(&[b'a'; 33]));
        assert_eq!(
            messages(&long).iter().find_map(|m| wireless(m, 28)),
            Some(Wireless {
                index: 3,
                ssid: None
            })
        );
    }

    /// The real kernel answers the requests (nothing is printed: the names are private).
    #[test]
    fn real_queries_answer() {
        current_networks().unwrap();
    }
}
