//! Access tokens, per-port `HttpOnly` cookies, and `Host`/`Origin` checks,
//! which keep other web pages and DNS rebinding away from the debugger.

use std::fmt::Write as _;
use std::net::SocketAddr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    /// Runs and changes the program.
    Control,
    /// Only looks, such as someone a LAN link was shared with.
    View,
}

pub struct Tokens {
    control: String,
    view: String,
}

impl Tokens {
    pub fn mint() -> Result<Self, getrandom::Error> {
        Ok(Self {
            control: format!("c-{}", random_hex()?),
            view: format!("v-{}", random_hex()?),
        })
    }

    pub fn token(&self, role: Role) -> &str {
        match role {
            Role::Control => &self.control,
            Role::View => &self.view,
        }
    }

    pub fn role(&self, token: &str) -> Option<Role> {
        if same(token, &self.control) {
            Some(Role::Control)
        } else if same(token, &self.view) {
            Some(Role::View)
        } else {
            None
        }
    }
}

/// Compares in constant time so timing cannot leak a token's prefix.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len()
        && a.bytes()
            .zip(b.bytes())
            .fold(0, |difference, (a, b)| difference | (a ^ b))
            == 0
}

fn random_hex() -> Result<String, getrandom::Error> {
    let mut bytes = [0_u8; 16];
    getrandom::fill(&mut bytes)?;
    Ok(bytes.iter().fold(String::new(), |mut text, byte| {
        let _ = write!(text, "{byte:02x}");
        text
    }))
}

/// Named by port so two servers on one host keep their own cookies.
pub fn cookie_name(port: u16) -> String {
    format!("microscope-{port}")
}

pub fn set_cookie(port: u16, token: &str) -> String {
    format!(
        "{}={token}; Path=/; HttpOnly; SameSite=Strict",
        cookie_name(port)
    )
}

pub fn cookie(header: &str, port: u16) -> Option<&str> {
    let name = cookie_name(port);
    header.split(';').find_map(|pair| {
        let (key, value) = pair.trim().split_once('=')?;
        (key == name).then_some(value)
    })
}

/// The `Host` and `Origin` values this server answers.
///
/// A wildcard bind (`0.0.0.0`, `[::]`) allows any IP literal on its port and
/// the machine's hostname, but never other names, which DNS rebinding needs.
pub struct Origins {
    hosts: Vec<String>,
    every_address: Option<u16>,
}

impl Origins {
    pub fn new(address: SocketAddr, hostname: Option<&str>) -> Self {
        let port = address.port();
        let literal = match address {
            SocketAddr::V4(v4) => format!("{}:{port}", v4.ip()),
            SocketAddr::V6(v6) => format!("[{}]:{port}", v6.ip()),
        };

        let every_address = address.ip().is_unspecified().then_some(port);
        let mut hosts = Vec::new();
        if let Some(hostname) = hostname.filter(|name| !name.is_empty() && every_address.is_some())
        {
            hosts.push(format!("{}:{port}", hostname.to_ascii_lowercase()));
        }

        hosts.push(literal);
        // A wildcard bind answers on loopback too.
        if address.ip().is_loopback() || every_address.is_some() {
            hosts.push(format!("localhost:{port}"));
        }

        Self {
            hosts,
            every_address,
        }
    }

    pub fn knows(&self, host: &str) -> bool {
        self.hosts.iter().any(|known| known == host)
            || self.every_address.is_some_and(|port| {
                host.parse::<SocketAddr>()
                    .is_ok_and(|address| address.port() == port)
            })
    }

    /// Whether a request came from this server's own page.
    pub fn allows(&self, host: Option<&str>, origin: Option<&str>) -> bool {
        let Some(host) = host.filter(|host| self.knows(host)) else {
            return false;
        };

        origin
            .and_then(|origin| origin.strip_prefix("http://"))
            .is_some_and(|rest| rest == host)
    }

    /// The host links name.
    #[expect(
        clippy::indexing_slicing,
        reason = "new always adds the address itself to hosts"
    )]
    pub fn primary(&self) -> &str {
        &self.hosts[0]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokens_grant_their_role_and_nothing_else() {
        let tokens = Tokens {
            control: "c-1234".to_owned(),
            view: "v-5678".to_owned(),
        };
        assert_eq!(tokens.role("c-1234"), Some(Role::Control));
        assert_eq!(tokens.role("v-5678"), Some(Role::View));
        for wrong in ["", "c-123", "c-12345", "c-1235", "v-1234", "C-1234"] {
            assert_eq!(tokens.role(wrong), None, "{wrong:?}");
        }

        let minted = Tokens::mint().expect("mint");
        assert_ne!(minted.token(Role::Control), minted.token(Role::View));
        assert_eq!(minted.token(Role::Control).len(), 2 + 32);
        assert_ne!(
            minted.token(Role::Control),
            Tokens::mint().expect("mint").token(Role::Control)
        );
    }

    #[test]
    fn the_cookie_is_found_by_this_servers_name() {
        let header = "theme=dark; microscope-9000=v-other; microscope-7341=c-abc ; x=y";
        assert_eq!(cookie(header, 7341), Some("c-abc"));
        assert_eq!(cookie(header, 9000), Some("v-other"));
        assert_eq!(cookie(header, 1), None);
        assert_eq!(
            set_cookie(7341, "c-abc"),
            "microscope-7341=c-abc; Path=/; HttpOnly; SameSite=Strict"
        );
    }

    #[test]
    fn only_this_servers_own_pages_are_allowed() {
        let origins = Origins::new("127.0.0.1:7341".parse().expect("address"), Some("box1"));
        let allows = |host, origin| origins.allows(host, origin);
        assert!(allows(
            Some("127.0.0.1:7341"),
            Some("http://127.0.0.1:7341")
        ));
        assert!(allows(
            Some("localhost:7341"),
            Some("http://localhost:7341")
        ));

        assert!(!allows(Some("127.0.0.1:7341"), Some("http://evil.example")));
        assert!(!allows(
            Some("127.0.0.1:7341"),
            Some("http://127.0.0.1:5173")
        ));
        assert!(!allows(
            Some("evil.example:7341"),
            Some("http://evil.example:7341")
        ));
        assert!(!allows(
            Some("127.0.0.1:7341"),
            Some("http://localhost:7341")
        ));
        assert!(!allows(
            Some("127.0.0.1:7341"),
            Some("https://127.0.0.1:7341")
        ));
        assert!(!allows(Some("box1:7341"), Some("http://box1:7341")));
        assert!(!allows(Some("127.0.0.1:7341"), None));
        assert!(!allows(None, Some("http://127.0.0.1:7341")));
        assert_eq!(origins.primary(), "127.0.0.1:7341");
    }

    #[test]
    fn every_address_is_any_ip_on_its_port_and_the_hostname() {
        for listen in ["0.0.0.0:7341", "[::]:7341"] {
            let origins = Origins::new(listen.parse().expect("address"), Some("Box1"));
            assert_eq!(origins.primary(), "box1:7341");
            for host in [
                "box1:7341",
                "localhost:7341",
                "100.74.16.70:7341",
                "[fd7a::1]:7341",
                "127.0.0.1:7341",
            ] {
                assert!(origins.knows(host), "{listen} {host}");
                assert!(
                    origins.allows(Some(host), Some(&format!("http://{host}"))),
                    "{listen} {host}"
                );
            }

            for host in [
                "100.74.16.70:7342",
                "evil.example:7341",
                "box1",
                "box1.evil.example:7341",
            ] {
                assert!(!origins.knows(host), "{listen} {host}");
            }

            assert!(!origins.allows(Some("10.0.0.1:7341"), Some("http://10.0.0.2:7341")));
        }

        let nameless = Origins::new("0.0.0.0:7341".parse().expect("address"), Some(""));
        assert_eq!(nameless.primary(), "0.0.0.0:7341");
    }
}
