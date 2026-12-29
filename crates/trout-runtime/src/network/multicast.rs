//! IP multicast memberships and stable interface snapshots.
use super::*;
use std::net::Ipv4Addr;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
enum Group {
    V4(Ipv4Addr, Ipv4Addr),
    V6(Ipv6Addr, u32),
}

#[derive(Debug)]
pub(super) struct Options {
    memberships: BTreeSet<Group>,
    v4_loop: bool,
    v6_loop: bool,
    v4_interface: Ipv4Addr,
    v6_interface: u32,
    ttl: u8,
    hops: u8,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            memberships: BTreeSet::new(),
            v4_loop: true,
            v6_loop: true,
            v4_interface: Ipv4Addr::UNSPECIFIED,
            v6_interface: 0,
            ttl: 1,
            hops: 1,
        }
    }
}

impl Options {
    pub(super) fn loopback(&self, dst: IpAddr) -> bool {
        if dst.is_ipv4() {
            self.v4_loop
        } else {
            self.v6_loop
        }
    }
    pub(super) fn outbound(&self, src: SocketAddr, dst: SocketAddr) -> io::Result<SocketAddr> {
        match (src, dst) {
            (SocketAddr::V4(mut s), SocketAddr::V4(_)) => {
                if s.ip().is_unspecified() {
                    s.set_ip(if self.v4_interface.is_unspecified() {
                        Ipv4Addr::LOCALHOST
                    } else {
                        self.v4_interface
                    });
                }
                Ok(SocketAddr::V4(s))
            }
            (SocketAddr::V6(mut s), SocketAddr::V6(d)) if d.scope_id() <= 1 => {
                if s.ip().is_unspecified() {
                    s.set_ip(Ipv6Addr::LOCALHOST);
                }
                if s.ip().is_unicast_link_local() {
                    s.set_scope_id(if d.scope_id() != 0 {
                        d.scope_id()
                    } else {
                        self.v6_interface.max(1)
                    });
                }
                Ok(SocketAddr::V6(s))
            }
            _ => Err(ErrorKind::AddrNotAvailable.into()),
        }
    }

    pub(super) fn joined(&self, dst: IpAddr) -> bool {
        let group = match dst {
            IpAddr::V4(ip) => Group::V4(ip, Ipv4Addr::LOCALHOST),
            IpAddr::V6(ip) => Group::V6(ip, 1),
        };
        self.memberships.contains(&group)
    }
}

fn u32_value(buf: &[u8]) -> io::Result<u32> {
    let word = i64::from_le_bytes(buf.try_into().map_err(|_| ErrorKind::InvalidInput)?);
    u32::try_from(word).map_err(|_| ErrorKind::InvalidInput.into())
}

fn bool_value(buf: &[u8]) -> io::Result<bool> {
    match u32_value(buf)? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(ErrorKind::InvalidInput.into()),
    }
}

fn membership(op: Op, buf: &[u8]) -> io::Result<Group> {
    if matches!(op, Op::NetJoinV4 | Op::NetLeaveV4) && buf.len() == 8 {
        let addr = Ipv4Addr::from(<[u8; 4]>::try_from(&buf[..4]).unwrap());
        let iface = Ipv4Addr::from(<[u8; 4]>::try_from(&buf[4..]).unwrap());
        if addr.is_multicast() {
            return Ok(Group::V4(addr, iface));
        }
    }
    if matches!(op, Op::NetJoinV6 | Op::NetLeaveV6) && buf.len() == 20 {
        let addr = Ipv6Addr::from(<[u8; 16]>::try_from(&buf[..16]).unwrap());
        let iface = u32::from_le_bytes(buf[16..].try_into().unwrap());
        if addr.is_multicast() {
            return Ok(Group::V6(addr, iface));
        }
    }
    Err(ErrorKind::InvalidInput.into())
}

// BSD sockaddr_in6 may carry the interface index in the second address
// word. Trout keeps that zone separately in NetInterface.index.
#[cfg(any(target_vendor = "apple", test))]
fn bsd_interface_ip(ip: IpAddr, index: u32) -> IpAddr {
    if let IpAddr::V6(v6) = ip
        && v6.is_unicast_link_local()
    {
        let mut words = v6.segments();
        if u32::from(words[1]) == index {
            words[1] = 0;
            return IpAddr::V6(Ipv6Addr::from(words));
        }
    }
    ip
}

impl Network {
    pub fn multicast(&mut self, op: Op, id: i64, buf: &[u8], sim: bool) -> io::Result<i64> {
        if !sim && !cfg!(any(unix, windows)) {
            return Err(ErrorKind::Unsupported.into());
        }
        let socket = &mut self.entry(id)?.socket;
        match op {
            Op::NetJoinV4 | Op::NetJoinV6 | Op::NetLeaveV4 | Op::NetLeaveV6 => {
                let g = membership(op, buf)?;
                let join = matches!(op, Op::NetJoinV4 | Op::NetJoinV6);
                match socket {
                    #[cfg(any(unix, windows))]
                    Socket::Udp(s) => match (g, join) {
                        (Group::V4(a, i), true) => s.join_multicast_v4(&a, &i)?,
                        (Group::V4(a, i), false) => s.leave_multicast_v4(&a, &i)?,
                        (Group::V6(a, i), true) => s.join_multicast_v6(&a, i)?,
                        (Group::V6(a, i), false) => s.leave_multicast_v6(&a, i)?,
                    },
                    Socket::VUdp {
                        addr, multicast, ..
                    } => {
                        // Index zero and the default IPv4 interface both select
                        // the single simulated loopback interface.
                        let g = match g {
                            Group::V4(a, i)
                                if addr.is_ipv4() && (i.is_unspecified() || i.is_loopback()) =>
                            {
                                Group::V4(a, Ipv4Addr::LOCALHOST)
                            }
                            Group::V6(a, i) if addr.is_ipv6() && i <= 1 => Group::V6(a, 1),
                            _ => return Err(ErrorKind::AddrNotAvailable.into()),
                        };
                        if join && !multicast.memberships.insert(g) {
                            return Err(ErrorKind::AddrInUse.into());
                        }
                        if !join && !multicast.memberships.remove(&g) {
                            return Err(ErrorKind::AddrNotAvailable.into());
                        }
                    }
                    _ => return Err(ErrorKind::InvalidInput.into()),
                }
            }
            _ => match socket {
                #[cfg(any(unix, windows))]
                Socket::Udp(s) => {
                    let sock = socket2::SockRef::from(&*s);
                    match op {
                        Op::NetMulticastLoopV4 => s.set_multicast_loop_v4(bool_value(buf)?)?,
                        Op::NetMulticastLoopV6 => s.set_multicast_loop_v6(bool_value(buf)?)?,
                        Op::NetMulticastTtl | Op::NetMulticastHops => {
                            let n = u8::try_from(u32_value(buf)?)
                                .map_err(|_| ErrorKind::InvalidInput)?;
                            if op == Op::NetMulticastTtl {
                                s.set_multicast_ttl_v4(n.into())?;
                            } else {
                                sock.set_multicast_hops_v6(n.into())?;
                            }
                        }
                        Op::NetMulticastIfV4 => {
                            sock.set_multicast_if_v4(&Ipv4Addr::from(u32_value(buf)?))?
                        }
                        Op::NetMulticastIfV6 => sock.set_multicast_if_v6(u32_value(buf)?)?,
                        _ => return Err(ErrorKind::InvalidInput.into()),
                    }
                }
                Socket::VUdp {
                    addr, multicast, ..
                } => match (addr.is_ipv4(), op) {
                    (true, Op::NetMulticastLoopV4) => multicast.v4_loop = bool_value(buf)?,
                    (false, Op::NetMulticastLoopV6) => multicast.v6_loop = bool_value(buf)?,
                    (true, Op::NetMulticastTtl) => {
                        multicast.ttl =
                            u8::try_from(u32_value(buf)?).map_err(|_| ErrorKind::InvalidInput)?
                    }
                    (false, Op::NetMulticastHops) => {
                        multicast.hops =
                            u8::try_from(u32_value(buf)?).map_err(|_| ErrorKind::InvalidInput)?
                    }
                    (true, Op::NetMulticastIfV4) => {
                        let iface = Ipv4Addr::from(u32_value(buf)?);
                        if !iface.is_unspecified() && !iface.is_loopback() {
                            return Err(ErrorKind::AddrNotAvailable.into());
                        }
                        multicast.v4_interface = iface;
                    }
                    (false, Op::NetMulticastIfV6) => {
                        let iface = u32_value(buf)?;
                        if iface > 1 {
                            return Err(ErrorKind::AddrNotAvailable.into());
                        }
                        multicast.v6_interface = iface;
                    }
                    _ => return Err(ErrorKind::InvalidInput.into()),
                },
                _ => return Err(ErrorKind::InvalidInput.into()),
            },
        }
        Ok(0)
    }

    // Each record carries an index, name byte count, address count, UTF-8 name
    // and tagged addresses in network byte order. Counts are little-endian u32.
    pub fn interfaces(sim: bool) -> io::Result<Vec<u8>> {
        let mut groups: BTreeMap<(u32, String), BTreeSet<IpAddr>> = BTreeMap::new();
        if sim {
            groups.insert(
                (1, "lo".into()),
                BTreeSet::from([
                    IpAddr::V4(Ipv4Addr::LOCALHOST),
                    IpAddr::V6(Ipv6Addr::LOCALHOST),
                ]),
            );
        } else {
            #[cfg(any(unix, windows))]
            for iface in if_addrs::get_if_addrs()? {
                if let Some(index) = iface.index {
                    let ip = iface.ip();
                    #[cfg(target_vendor = "apple")]
                    let ip = bsd_interface_ip(ip, index);
                    groups.entry((index, iface.name)).or_default().insert(ip);
                }
            }
            #[cfg(not(any(unix, windows)))]
            return Err(ErrorKind::Unsupported.into());
        }
        let count = |n: usize| {
            u32::try_from(n)
                .map(u32::to_le_bytes)
                .map_err(|_| ErrorKind::OutOfMemory)
        };
        let mut data = Vec::from(count(groups.len())?);
        for ((index, name), ips) in groups {
            data.extend(index.to_le_bytes());
            data.extend(count(name.len())?);
            data.extend(count(ips.len())?);
            data.extend(name.bytes());
            for ip in ips {
                match ip {
                    IpAddr::V4(v) => {
                        data.push(4);
                        data.extend(v.octets());
                    }
                    IpAddr::V6(v) => {
                        data.push(6);
                        data.extend(v.octets());
                    }
                }
            }
        }
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::Services;

    #[test]
    fn interface_output_consumes_the_sized_snapshot() {
        let mut services = Services::seeded(117);
        let expected = Network::interfaces(true).unwrap();
        let mut out = vec![0; expected.len()];
        let size = expected.len() as i64;
        assert_eq!(services.input(Op::NetInterfacesSize, &[], 0, 0), size);
        assert_eq!(services.output(Op::NetInterfaces, &mut [], 0), -24);
        assert_eq!(services.output(Op::NetInterfaces, &mut out, 0), -5);
        assert_eq!(services.input(Op::NetInterfacesSize, &[], 0, 0), size);
        assert_eq!(services.output(Op::NetInterfaces, &mut out, 0), size);
        assert_eq!(out, expected);
        assert_eq!(services.output(Op::NetInterfaces, &mut out, 0), -5);
    }

    #[test]
    fn bsd_link_local_scope_is_kept_separate_from_address_bits() {
        let ip = "fe80:3::ab".parse().unwrap();
        assert_eq!(
            bsd_interface_ip(ip, 3),
            "fe80::ab".parse::<IpAddr>().unwrap()
        );
        assert_eq!(bsd_interface_ip(ip, 4), ip);
        let normal = "2001:3::ab".parse().unwrap();
        assert_eq!(bsd_interface_ip(normal, 3), normal);
    }

    #[test]
    fn virtual_multicast_reuse_fans_out_only_to_active_members() {
        let mut s = Services::seeded(117);
        let addr = b"0.0.0.0:9123";
        let a = s.input(Op::NetUdpBindOpts, addr, NET_OPT_REUSE_ADDR_TRUE, 10);
        let b = s.input(Op::NetUdpBindOpts, addr, NET_OPT_REUSE_ADDR_TRUE, 20);
        assert!(a > 0 && b > a);
        assert!(s.input(Op::NetUdpBind, addr, 0, 30) < 0);
        let group = [239, 255, 0, 9, 127, 0, 0, 1];
        assert_eq!(s.input(Op::NetJoinV4, &group, a, 0), 0);
        assert_eq!(s.input(Op::NetJoinV4, &group, b, 0), 0);
        let default_interface = [239, 255, 0, 9, 0, 0, 0, 0];
        assert_eq!(s.input(Op::NetJoinV4, &default_interface, a, 0), -17);
        assert_eq!(s.input(Op::NetTarget, b"239.255.0.9:9123", a, 0), 0);
        assert_eq!(s.input(Op::NetSendTo, b"A", a, 0), 1);
        let mut out = [0; 1];
        for member in [a, b] {
            assert_eq!(s.output(Op::NetRecvFrom, &mut out, member), 1);
            assert_eq!(&out, b"A");
        }
        assert_eq!(s.input(Op::NetLeaveV4, &default_interface, a, 0), 0);
        assert_eq!(s.input(Op::NetSendTo, b"B", a, 0), 1);
        assert_eq!(s.output(Op::NetRecvFrom, &mut out, a), -3);
        assert_eq!(s.output(Op::NetRecvFrom, &mut out, b), 1);
        assert_eq!(&out, b"B");
    }
}
