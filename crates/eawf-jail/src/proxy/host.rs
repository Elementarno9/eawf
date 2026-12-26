//! The canonical form of a requested host, and the addresses no jail may
//! reach.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// The cloud metadata host names, denied like the metadata addresses
/// whatever they resolve to.
const METADATA_NAMES: [&str; 1] = ["metadata.google.internal"]; // eawf: allow-leak

/// The longest host name DNS carries, without the root dot.
const MAX_NAME_LEN: usize = 253;

/// The longest label DNS carries.
const MAX_LABEL_LEN: usize = 63;

/// A host in the one form every rule compares: a lower-case DNS name with
/// no trailing dot, or an IP address.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Host {
    /// A DNS name of letters, digits, dots and hyphens.
    Name(String),
    /// An IPv4 address in dotted-quad form or a bracketed IPv6 address.
    Ip(IpAddr),
}

impl Host {
    /// Canonicalises the host part of a `CONNECT` authority.
    ///
    /// A name is lower-cased and loses one trailing dot. It is refused when
    /// it holds anything outside letters, digits, dots and hyphens (a null
    /// byte, white space, an underscore, a non-ASCII letter), when a label
    /// is empty, longer than 63 bytes or starts or ends with a hyphen, and
    /// when its last label is numeric: the resolver reads `127.1`,
    /// `2130706433` or `0x7f.0.0.1` as an IPv4 address, so such a name
    /// would reach an address no rule saw. An IPv6 address comes in
    /// brackets, with no zone.
    ///
    /// Returns `None` when `raw` does not canonicalise.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        if let Some(inner) = raw.strip_prefix('[') {
            let address = inner.strip_suffix(']')?;
            return address
                .parse::<Ipv6Addr>()
                .ok()
                .map(|ip| Self::Ip(ip.into()));
        }
        let lowered = raw.to_ascii_lowercase();
        let name = lowered.strip_suffix('.').unwrap_or(&lowered);
        if name.is_empty() || name.len() > MAX_NAME_LEN {
            return None;
        }
        if !name
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || b".-".contains(&byte))
        {
            return None;
        }
        if let Ok(ip) = name.parse::<Ipv4Addr>() {
            return Some(Self::Ip(ip.into()));
        }
        let labels_valid = name.split('.').all(|label| {
            !label.is_empty()
                && label.len() <= MAX_LABEL_LEN
                && !label.starts_with('-')
                && !label.ends_with('-')
        });
        let last = name.rsplit('.').next().unwrap_or(name);
        let numeric_last = last.bytes().all(|byte| byte.is_ascii_digit()) || last.starts_with("0x");
        (labels_valid && !numeric_last).then(|| Self::Name(name.to_owned()))
    }

    /// Returns the name, or `None` for an address.
    #[must_use]
    pub fn name(&self) -> Option<&str> {
        match self {
            Self::Name(name) => Some(name),
            Self::Ip(_) => None,
        }
    }

    /// Returns the registrable domain the research quota counts: for a
    /// name, the public suffix with one more label (`docs.example.co.uk`
    /// gives `example.co.uk`), or the name itself when it is a public
    /// suffix; for an address, the address.
    #[must_use]
    pub fn registrable_domain(&self) -> String {
        match self {
            Self::Name(name) => psl::domain_str(name).unwrap_or(name).to_owned(),
            Self::Ip(_) => self.to_string(),
        }
    }

    /// Returns whether the host is in class `local`: a loopback,
    /// unspecified, private, shared, link-local or metadata address, or a
    /// name that always means one (`localhost` and its subdomains, the
    /// metadata host names).
    #[must_use]
    pub fn is_local(&self) -> bool {
        match self {
            Self::Name(name) => {
                name == "localhost"
                    || name.ends_with(".localhost")
                    || METADATA_NAMES.contains(&name.as_str())
            }
            Self::Ip(ip) => is_local_address(*ip),
        }
    }
}

impl fmt::Display for Host {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Name(name) => formatter.write_str(name),
            Self::Ip(IpAddr::V4(ip)) => write!(formatter, "{ip}"),
            Self::Ip(IpAddr::V6(ip)) => write!(formatter, "[{ip}]"),
        }
    }
}

/// Returns whether `ip` is an address no jail may reach. The metadata
/// addresses `169.254.169.254` and `169.254.170.2` are link-local, the
/// IPv6 metadata address `fd00:ec2::254` is unique-local, and the shared
/// address range of RFC 6598 holds another cloud's metadata address, so
/// the ranges cover them. The IETF protocol assignments of RFC 6890, the
/// benchmarking range of RFC 2544 and the reserved range of RFC 1112 (with
/// the broadcast address) are local too.
///
/// An IPv4-mapped or NAT64 (RFC 6052 well-known prefix) IPv6 address is
/// judged by the IPv4 address it carries, since that is where it leads.
/// The deprecated IPv4-compatible form and 6to4 (RFC 7526) are local
/// whatever they carry: no host of an open class needs them, and their
/// relays could reach an address no rule saw.
#[must_use]
pub fn is_local_address(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [first, second, third, _] = ip.octets();
            first == 0
                || first >= 240
                || ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || (first == 100 && (64..128).contains(&second))
                || (first, second, third) == (192, 0, 0)
                || (first == 198 && (second & 0xfe) == 18)
        }
        IpAddr::V6(ip) => {
            if let Some(mapped) = ip.to_ipv4_mapped() {
                return is_local_address(IpAddr::V4(mapped));
            }
            let segments = ip.segments();
            if segments[..6] == [0x64, 0xff9b, 0, 0, 0, 0] {
                let [high, low] = [segments[6], segments[7]];
                let embedded = (u32::from(high) << 16) | u32::from(low);
                return is_local_address(IpAddr::V4(embedded.into()));
            }
            let first = segments[0];
            segments[..6] == [0; 6]
                || first == 0x2002
                || (first & 0xfe00) == 0xfc00
                || (first & 0xffc0) == 0xfe80
                || (first & 0xffc0) == 0xfec0
        }
    }
}
