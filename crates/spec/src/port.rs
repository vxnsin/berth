use std::fmt;
use std::net::IpAddr;
use std::str::FromStr;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// A port published besides `port`: `1935`, `8443:443`, `5060:5060/udp` or `127.0.0.1:9000:9000`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Port {
    /// None is every address of the machine.
    pub ip: Option<IpAddr>,
    pub host: u16,
    pub container: u16,
    pub udp: bool,
}

impl Port {
    pub fn proto(&self) -> &'static str {
        if self.udp { "udp" } else { "tcp" }
    }
}

impl FromStr for Port {
    type Err = String;

    fn from_str(s: &str) -> Result<Port, String> {
        let bad = || {
            format!("'{s}' is not a port like 1935, 8443:443, 5060:5060/udp or 127.0.0.1:9000:9000")
        };
        let (spec, proto) = s.split_once('/').unwrap_or((s, "tcp"));
        let udp = match proto {
            "tcp" => false,
            "udp" => true,
            _ => return Err(bad()),
        };
        let num = |x: &str| x.parse::<u16>().ok().filter(|p| *p > 0).ok_or_else(bad);
        let mut parts = spec.rsplitn(3, ':');
        let container = num(parts.next().unwrap_or_default())?;
        let host = parts.next().map_or(Ok(container), num)?;
        let ip = parts
            .next()
            .map(|ip| {
                let ip = ip
                    .strip_prefix('[')
                    .and_then(|i| i.strip_suffix(']'))
                    .unwrap_or(ip);
                ip.parse::<IpAddr>().map_err(|_| bad())
            })
            .transpose()?
            .filter(|ip| !ip.is_unspecified());
        Ok(Port {
            ip,
            host,
            container,
            udp,
        })
    }
}

impl fmt::Display for Port {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.ip {
            Some(IpAddr::V6(ip)) => write!(f, "[{ip}]:")?,
            Some(ip) => write!(f, "{ip}:")?,
            None => {}
        }
        write!(f, "{}:{}", self.host, self.container)?;
        if self.udp {
            f.write_str("/udp")
        } else {
            Ok(())
        }
    }
}

impl Serialize for Port {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Port {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Port, D::Error> {
        struct Visitor;
        impl serde::de::Visitor<'_> for Visitor {
            type Value = Port;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("a port like 1935 or 8443:443")
            }
            fn visit_u64<E: serde::de::Error>(self, n: u64) -> Result<Port, E> {
                self.visit_str(&n.to_string())
            }
            fn visit_str<E: serde::de::Error>(self, s: &str) -> Result<Port, E> {
                s.parse().map_err(E::custom)
            }
        }
        d.deserialize_any(Visitor)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_and_writes_ports() {
        for (text, back) in [
            ("1935", "1935:1935"),
            ("8443:443", "8443:443"),
            ("5060:5060/udp", "5060:5060/udp"),
            ("127.0.0.1:9000:90", "127.0.0.1:9000:90"),
            ("[::1]:9000:90", "[::1]:9000:90"),
            ("0.0.0.0:80:80/tcp", "80:80"),
        ] {
            let p: Port = text.parse().unwrap();
            assert_eq!(p.to_string(), back);
            assert_eq!(back.parse::<Port>().unwrap(), p);
        }
        for bad in [
            "",
            "0",
            "70000",
            "a:1",
            "1:",
            "1/sctp",
            "host:1:2",
            "1000-1010:1000-1010",
        ] {
            assert!(bad.parse::<Port>().is_err(), "{bad}");
        }
    }
}
