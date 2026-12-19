use std::fmt;
use std::net::{Ipv4Addr, Ipv6Addr};

use super::model::Abi;

pub const AF_UNSPEC: u16 = 0;

pub const AF_UNIX: u16 = 1;

pub const AF_INET: u16 = 2;

pub const AF_INET6: u16 = 10;

pub const DARWIN_AF_INET6: u16 = 30;

pub const AF_NETLINK: u16 = 16;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SocketAddress {
    Inet {
        address: Ipv4Addr,
        port: u16,
    },
    Inet6 {
        address: Ipv6Addr,
        port: u16,
        flow: u32,
        scope: u32,
    },

    Unix(Vec<u8>),
    Netlink {
        pid: u32,
        groups: u32,
    },

    Other {
        family: u16,
        data: Vec<u8>,
    },
    Unspecified,
}

impl SocketAddress {
    #[must_use]
    pub fn parse(bytes: &[u8]) -> Option<Self> {
        Self::parse_for(Abi::X86_64, bytes)
    }

    #[must_use]
    pub fn parse_for(abi: Abi, bytes: &[u8]) -> Option<Self> {
        let is_darwin = abi.is_darwin();
        let (header, rest) = bytes.split_first_chunk::<2>()?;
        let family = if is_darwin {
            let f = u16::from(header[1]);
            if f == DARWIN_AF_INET6 { AF_INET6 } else { f }
        } else {
            u16::from_le_bytes(*header)
        };
        let port = |rest: &[u8]| Some(u16::from_be_bytes(rest.get(..2)?.try_into().ok()?));
        let word = |slice: Option<&[u8]>| Some(u32::from_le_bytes(slice?.try_into().ok()?));

        Some(match family {
            AF_INET => Self::Inet {
                port: port(rest)?,
                address: Ipv4Addr::from(<[u8; 4]>::try_from(rest.get(2..6)?).ok()?),
            },
            AF_INET6 => Self::Inet6 {
                port: port(rest)?,
                flow: u32::from_be_bytes(rest.get(2..6)?.try_into().ok()?),
                address: Ipv6Addr::from(<[u8; 16]>::try_from(rest.get(6..22)?).ok()?),
                scope: word(rest.get(22..26)).unwrap_or(0),
            },
            AF_UNIX => {
                let path = if !is_darwin && rest.first() == Some(&0) {
                    rest.to_vec()
                } else {
                    rest.split(|&byte| byte == 0)
                        .next()
                        .unwrap_or_default()
                        .to_vec()
                };

                Self::Unix(path)
            }
            AF_NETLINK if !is_darwin => Self::Netlink {
                pid: word(rest.get(2..6))?,
                groups: word(rest.get(6..10))?,
            },
            AF_UNSPEC => Self::Unspecified,
            family => Self::Other {
                family,
                data: rest.to_vec(),
            },
        })
    }

    #[must_use]
    pub fn endpoint(&self) -> String {
        match self {
            Self::Inet { address, port } => format!("{address}:{port}"),
            Self::Inet6 { address, port, .. } => format!("[{address}]:{port}"),
            Self::Unix(path) if path.first() == Some(&0) => {
                format!(
                    "@{}",
                    String::from_utf8_lossy(path.get(1..).unwrap_or_default())
                )
            }
            Self::Unix(path) => String::from_utf8_lossy(path).into_owned(),
            Self::Netlink { pid, .. } => format!("{pid}"),
            Self::Other { family, .. } => format!("family {family}"),
            Self::Unspecified => "unspecified".to_owned(),
        }
    }
}

impl fmt::Display for SocketAddress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Inet { address, port } => write!(
                f,
                "{{sa_family=AF_INET, sin_port=htons({port}), sin_addr=inet_addr(\"{address}\")}}"
            ),
            Self::Inet6 {
                address,
                port,
                flow,
                scope,
            } => write!(
                f,
                "{{sa_family=AF_INET6, sin6_port=htons({port}), sin6_flowinfo=htonl({flow}), \
                 inet_pton(AF_INET6, \"{address}\", &sin6_addr), sin6_scope_id={scope}}}"
            ),
            Self::Unix(path) if path.is_empty() => write!(f, "{{sa_family=AF_UNIX}}"),
            Self::Unix(path) if path.first() == Some(&0) => write!(
                f,
                "{{sa_family=AF_UNIX, sun_path=@{:?}}}",
                String::from_utf8_lossy(path.get(1..).unwrap_or_default())
            ),
            Self::Unix(path) => write!(
                f,
                "{{sa_family=AF_UNIX, sun_path={:?}}}",
                String::from_utf8_lossy(path)
            ),
            Self::Netlink { pid, groups } => write!(
                f,
                "{{sa_family=AF_NETLINK, nl_pid={pid}, nl_groups={groups:08x}}}"
            ),
            Self::Other { family, .. } => write!(f, "{{sa_family={family}, sa_data=...}}"),
            Self::Unspecified => write!(f, "{{sa_family=AF_UNSPEC}}"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unix_and_inet6_addresses_parse_and_print_as_strace_does() {
        let mut unix = vec![1, 0];
        unix.extend_from_slice(b"/run/app.sock\0\0\0");
        assert_eq!(
            SocketAddress::parse(&unix).expect("unix").to_string(),
            "{sa_family=AF_UNIX, sun_path=\"/run/app.sock\"}"
        );
        let mut inet6 = vec![10, 0, 0, 80, 0, 0, 0, 0];
        inet6.extend_from_slice(&Ipv6Addr::LOCALHOST.octets());
        inet6.extend_from_slice(&[0, 0, 0, 0]);
        assert_eq!(
            SocketAddress::parse(&inet6).expect("inet6").endpoint(),
            "[::1]:80"
        );
        assert_eq!(SocketAddress::parse(&[2]), None);

        // BSD/Darwin sockaddr starts with `[sa_len, sa_family]` and uses `AF_INET6 = 30`.
        let darwin_inet = [16_u8, 2, 0x1f, 0x90, 127, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0];
        assert_eq!(
            SocketAddress::parse_for(Abi::DarwinBsd, &darwin_inet)
                .expect("darwin ipv4")
                .endpoint(),
            "127.0.0.1:8080"
        );
        let mut darwin_inet6 = vec![28_u8, 30, 0x01, 0xbb, 0, 0, 0, 0];
        darwin_inet6.extend_from_slice(&Ipv6Addr::LOCALHOST.octets());
        darwin_inet6.extend_from_slice(&[0, 0, 0, 0]);
        assert_eq!(
            SocketAddress::parse_for(Abi::DarwinBsd, &darwin_inet6)
                .expect("darwin ipv6")
                .endpoint(),
            "[::1]:443"
        );
        let mut darwin_unix = vec![20_u8, 1];
        darwin_unix.extend_from_slice(b"/tmp/mac.sock\0");
        assert_eq!(
            SocketAddress::parse_for(Abi::DarwinBsd, &darwin_unix)
                .expect("darwin unix")
                .endpoint(),
            "/tmp/mac.sock"
        );
    }
}
