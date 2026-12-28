use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Why an address is not a public unicast address.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Range {
    Unspecified,
    Loopback,
    Private,
    SharedCgnat,
    LinkLocal,
    UniqueLocal,
    Multicast,
    Documentation,
    Benchmarking,
    CloudMetadata,
    ProtocolAssignment,
    Ipv4Mapped,
    Nat64,
    SixToFour,
    Reserved,
}

// Most sit inside a range refused anyway. 168.63.129.16 does not.
const METADATA_V4: [Ipv4Addr; 6] = [
    Ipv4Addr::new(169, 254, 169, 254),
    Ipv4Addr::new(169, 254, 170, 2),
    Ipv4Addr::new(169, 254, 170, 23),
    Ipv4Addr::new(100, 100, 100, 200),
    Ipv4Addr::new(168, 63, 129, 16),
    Ipv4Addr::new(192, 0, 0, 192),
];

const METADATA_V6: [Ipv6Addr; 3] = [
    Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x254),
    Ipv6Addr::new(0xfd00, 0xec2, 0, 0, 0, 0, 0, 0x23),
    Ipv6Addr::new(0xfd20, 0xce, 0, 0, 0, 0, 0, 0x254),
];

/// Which addresses the fetcher may connect to.
#[derive(Clone, Copy, Debug)]
pub struct AddressPolicy {
    loopback: bool,
}

impl AddressPolicy {
    /// Public unicast addresses only.
    pub const fn public() -> Self {
        Self { loopback: false }
    }

    /// Public unicast addresses and this machine's loopback, for tests with local servers.
    #[cfg(feature = "insecure-test-hooks")]
    pub const fn public_and_loopback_for_tests() -> Self {
        Self { loopback: true }
    }

    pub fn check(&self, address: IpAddr) -> Result<(), Range> {
        if self.loopback && address.is_loopback() {
            return Ok(());
        }
        let refused = match address {
            IpAddr::V4(v4) => refused_v4(v4),
            IpAddr::V6(v6) => refused_v6(v6),
        };
        refused.map_or(Ok(()), Err)
    }
}

fn refused_v4(address: Ipv4Addr) -> Option<Range> {
    if METADATA_V4.contains(&address) {
        return Some(Range::CloudMetadata);
    }
    let [a, b, c, _] = address.octets();
    Some(match (a, b, c) {
        (0, _, _) => Range::Unspecified,
        (10, _, _) | (192, 168, _) => Range::Private,
        (172, 16..=31, _) => Range::Private,
        (100, 64..=127, _) => Range::SharedCgnat,
        (127, _, _) => Range::Loopback,
        (169, 254, _) => Range::LinkLocal,
        (192, 0, 0) => Range::ProtocolAssignment,
        (192, 0, 2) | (198, 51, 100) | (203, 0, 113) => Range::Documentation,
        (192, 88, 99) => Range::Reserved,
        (198, 18..=19, _) => Range::Benchmarking,
        (224..=239, _, _) => Range::Multicast,
        (240..=255, _, _) => Range::Reserved,
        _ => return None,
    })
}

// Only 2000::/3 is global unicast, so everything outside it is refused.
fn refused_v6(address: Ipv6Addr) -> Option<Range> {
    if METADATA_V6.contains(&address) {
        return Some(Range::CloudMetadata);
    }
    let [a, b, c, ..] = address.segments();
    Some(if address.is_unspecified() {
        Range::Unspecified
    } else if address.is_loopback() {
        Range::Loopback
    } else if address.to_ipv4_mapped().is_some() {
        Range::Ipv4Mapped
    } else if a == 0x64 && b == 0xff9b {
        Range::Nat64
    } else if a & 0xfe00 == 0xfc00 {
        Range::UniqueLocal
    } else if a & 0xffc0 == 0xfe80 {
        Range::LinkLocal
    } else if a & 0xff00 == 0xff00 {
        Range::Multicast
    } else if a & 0xe000 != 0x2000 {
        Range::Reserved
    } else if a == 0x2001 && b == 2 && c == 0 {
        Range::Benchmarking
    } else if a == 0x2001 && b < 0x200 {
        Range::ProtocolAssignment
    } else if (a == 0x2001 && b == 0x0db8) || (a == 0x3fff && b < 0x1000) {
        Range::Documentation
    } else if a == 0x2002 {
        Range::SixToFour
    } else {
        return None;
    })
}
