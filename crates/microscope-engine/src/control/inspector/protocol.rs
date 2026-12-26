use std::collections::BTreeSet;
use std::fmt::Write as _;
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;

use crate::debug_info::js_source_map::{Column, Line, Position};
use crate::runtime_model::{ReportedLocal, ReportedValue};

pub(in crate::control) fn is_script_frame(frame: &crate::StackFrame) -> bool {
    frame.recorded.as_ref().is_some_and(|recorded| {
        recorded.place.is_some()
            && matches!(
                recorded.language,
                crate::SourceLanguage::JavaScript | crate::SourceLanguage::TypeScript
            )
    })
}

pub(super) fn location(script: &str, position: Position) -> serde_json::Value {
    serde_json::json!({
        "scriptId": script,
        "lineNumber": position.line.zero_based(),
        "columnNumber": position.column.zero_based(),
    })
}

pub(super) fn position(location: &serde_json::Value) -> Option<Position> {
    let line = u32::try_from(location["lineNumber"].as_u64()?).ok()?;
    let column = u32::try_from(location["columnNumber"].as_u64()?).ok()?;
    Some(Position::new(
        Line::from_zero_based(line),
        Column::from_zero_based(column),
    ))
}

pub(super) fn scope_locals(
    properties: &serde_json::Value,
) -> std::result::Result<Vec<ReportedLocal>, Arc<str>> {
    let listed = properties["result"]
        .as_array()
        .ok_or_else(|| Arc::<str>::from("V8 listed no properties for the scope"))?;
    listed
        .iter()
        .map(|property| {
            let name = property["name"]
                .as_str()
                .ok_or_else(|| Arc::<str>::from("V8 listed a variable with no name"))?;
            let value = if property.get("value").is_none() {
                ReportedValue::Unavailable
            } else {
                reported_value(&property["value"])
            };
            Ok(ReportedLocal {
                name: name.into(),
                value,
                block: false,
            })
        })
        .collect()
}

pub(super) fn reported_value(object: &serde_json::Value) -> ReportedValue {
    let text = |key: &str| object[key].as_str().map(Arc::<str>::from);
    match object["type"].as_str() {
        Some("undefined") => ReportedValue::Undefined,
        Some("boolean") => object["value"]
            .as_bool()
            .map_or(ReportedValue::Unknown, ReportedValue::Boolean),
        Some("number") => match (
            object["value"].as_f64(),
            object["unserializableValue"].as_str(),
        ) {
            (Some(value), _) => ReportedValue::Number(value),
            (None, Some("NaN")) => ReportedValue::Number(f64::NAN),
            (None, Some("Infinity")) => ReportedValue::Number(f64::INFINITY),
            (None, Some("-Infinity")) => ReportedValue::Number(f64::NEG_INFINITY),
            (None, Some("-0")) => ReportedValue::Number(-0.0),
            _ => ReportedValue::Unknown,
        },
        Some("string") => text("value").map_or(ReportedValue::Unknown, ReportedValue::String),
        Some("bigint") => object["unserializableValue"]
            .as_str()
            .and_then(|digits| digits.strip_suffix('n'))
            .map_or(ReportedValue::Unknown, |digits| {
                ReportedValue::BigInt(digits.into())
            }),
        Some("symbol") => ReportedValue::Symbol,
        Some("object") if object["subtype"] == "null" => ReportedValue::Null,
        Some("object" | "function") => {
            text("className").map_or(ReportedValue::Unknown, ReportedValue::Object)
        }
        _ => ReportedValue::Unknown,
    }
}

pub(super) fn url_pattern(path: &str) -> String {
    let mut pattern = String::from(if path.starts_with('/') {
        "^(?:file://)?"
    } else {
        "^(?:file://)?(?:.*/)?"
    });
    for character in path.chars() {
        if character.is_ascii_alphanumeric() || "-_~/".contains(character) {
            pattern.push(character);
            continue;
        }
        let literal = if "\\^$.|?*+()[]{}".contains(character) {
            format!("\\{character}")
        } else {
            character.to_string()
        };
        if character == '.' {
            pattern.push_str(&literal);
            continue;
        }
        let mut bytes = [0; 4];
        let encoded = character
            .encode_utf8(&mut bytes)
            .bytes()
            .map(|byte| {
                let hex = format!("{byte:02X}");
                hex.chars()
                    .map(|digit| {
                        if digit.is_ascii_digit() {
                            digit.to_string()
                        } else {
                            format!("[{digit}{}]", digit.to_ascii_lowercase())
                        }
                    })
                    .fold(String::from("%"), |encoded, digit| encoded + &digit)
            })
            .collect::<String>();
        let _ = write!(pattern, "(?:{literal}|{encoded})");
    }
    pattern.push('$');
    pattern
}

#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn listeners(table: &str, inodes: &BTreeSet<u64>) -> Vec<SocketAddr> {
    const LISTEN: &str = "0A";

    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            let (local, state, inode) = (fields.get(1)?, fields.get(3)?, fields.get(9)?);
            if *state != LISTEN || !inodes.contains(&inode.parse().ok()?) {
                return None;
            }
            let (address, port) = local.split_once(':')?;
            let address = Ipv4Addr::from(u32::from_str_radix(address, 16).ok()?.swap_bytes());
            let port = u16::from_str_radix(port, 16).ok()?;
            address
                .is_loopback()
                .then(|| SocketAddr::V4(SocketAddrV4::new(address, port)))
        })
        .collect()
}

/// Returns `true` if `/proc/<pid>/net/tcp` has a `LISTEN` socket on loopback or wildcard
/// `0.0.0.0` for `port` whose inode is NOT owned by the process's own `own_inodes`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn port_occupied_by_other_v4(
    table: &str,
    own_inodes: &BTreeSet<u64>,
    port: u16,
) -> bool {
    const LISTEN: &str = "0A";

    table.lines().skip(1).any(|line| {
        let fields = line.split_whitespace().collect::<Vec<_>>();
        let (Some(&local), Some(&state), Some(&inode)) =
            (fields.get(1), fields.get(3), fields.get(9))
        else {
            return false;
        };
        if state != LISTEN {
            return false;
        }
        let Ok(inode) = inode.parse::<u64>() else {
            return false;
        };
        if own_inodes.contains(&inode) {
            return false;
        }
        let Some((addr_hex, port_hex)) = local.split_once(':') else {
            return false;
        };
        let (Ok(addr_raw), Ok(local_port)) = (
            u32::from_str_radix(addr_hex, 16),
            u16::from_str_radix(port_hex, 16),
        ) else {
            return false;
        };
        if local_port != port {
            return false;
        }
        let address = Ipv4Addr::from(addr_raw.swap_bytes());
        address.is_loopback() || address.is_unspecified()
    })
}

/// Returns `true` if `/proc/<pid>/net/tcp6` has a `LISTEN` socket on `::1`, `::`, or
/// `::ffff:127.x.x.x` / `::ffff:0.0.0.0` for `port` whose inode is NOT in `own_inodes`.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn port_occupied_by_other_v6(
    table: &str,
    own_inodes: &BTreeSet<u64>,
    port: u16,
) -> bool {
    const LISTEN: &str = "0A";

    table.lines().skip(1).any(|line| {
        let fields = line.split_whitespace().collect::<Vec<_>>();
        let (Some(&local), Some(&state), Some(&inode)) =
            (fields.get(1), fields.get(3), fields.get(9))
        else {
            return false;
        };
        if state != LISTEN {
            return false;
        }
        let Ok(inode) = inode.parse::<u64>() else {
            return false;
        };
        if own_inodes.contains(&inode) {
            return false;
        }
        let Some((addr_hex, port_hex)) = local.split_once(':') else {
            return false;
        };
        let Ok(local_port) = u16::from_str_radix(port_hex, 16) else {
            return false;
        };
        if local_port != port || addr_hex.len() != 32 {
            return false;
        }
        let Some(address) = parse_proc_ipv6(addr_hex) else {
            return false;
        };
        address.is_loopback()
            || address.is_unspecified()
            || address
                .to_ipv4_mapped()
                .is_some_and(|v4| v4.is_loopback() || v4.is_unspecified())
    })
}

fn parse_proc_ipv6(hex: &str) -> Option<Ipv6Addr> {
    let mut octets = [0_u8; 16];
    let (chunks, remainder) = hex.as_bytes().as_chunks::<8>();
    if !remainder.is_empty() || chunks.len() != 4 {
        return None;
    }
    for (idx, chunk) in chunks.iter().enumerate() {
        let text = std::str::from_utf8(chunk).ok()?;
        let word = u32::from_str_radix(text, 16).ok()?;
        let slot = octets.get_mut(idx * 4..idx * 4 + 4)?;
        slot.copy_from_slice(&word.to_ne_bytes());
    }
    Some(Ipv6Addr::from(octets))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn listeners_are_the_processs_loopback_sockets_that_listen() {
        let table = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:A1B2 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 41 1 0 100 0 0 10 0
   1: 00000000:1F90 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 42 1 0 100 0 0 10 0
   2: 0100007F:1F91 0100007F:D431 01 00000000:00000000 00:00000000 00000000  1000        0 43 1 0 100 0 0 10 0
   3: 0100007F:1F92 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 44 1 0 100 0 0 10 0
";
        assert_eq!(
            listeners(table, &BTreeSet::from([41, 42, 43])),
            vec!["127.0.0.1:41394".parse::<SocketAddr>().expect("an address")],
            "a socket of another process, one on every address, and a connection are not listeners"
        );
    }

    #[test]
    fn port_occupied_by_other_detects_v4_and_v6_listeners_excluding_self() {
        // 0x240D == 9229
        let v4 = "  sl  local_address rem_address   st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 0100007F:240D 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 100 1 0 100 0 0 10 0
   1: 00000000:240E 00000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 101 1 0 100 0 0 10 0
   2: 0100007F:240F 0100007F:D431 01 00000000:00000000 00:00000000 00000000  1000        0 102 1 0 100 0 0 10 0
";
        assert!(port_occupied_by_other_v4(v4, &BTreeSet::new(), 9229));
        assert!(!port_occupied_by_other_v4(v4, &BTreeSet::from([100]), 9229));
        assert!(port_occupied_by_other_v4(v4, &BTreeSet::new(), 9230));
        assert!(!port_occupied_by_other_v4(v4, &BTreeSet::new(), 9231));
        assert!(!port_occupied_by_other_v4(v4, &BTreeSet::new(), 9232));

        let v6 = "  sl  local_address                         remote_address                        st tx_queue rx_queue tr tm->when retrnsmt   uid  timeout inode
   0: 00000000000000000000000001000000:240D 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 200 1 0 100 0 0 10 0
   1: 00000000000000000000000000000000:240E 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 201 1 0 100 0 0 10 0
   2: 0000000000000000FFFF00000100007F:240F 00000000000000000000000000000000:0000 0A 00000000:00000000 00:00000000 00000000  1000        0 202 1 0 100 0 0 10 0
";
        assert!(port_occupied_by_other_v6(v6, &BTreeSet::new(), 9229));
        assert!(!port_occupied_by_other_v6(v6, &BTreeSet::from([200]), 9229));
        assert!(port_occupied_by_other_v6(v6, &BTreeSet::new(), 9230));
        assert!(port_occupied_by_other_v6(v6, &BTreeSet::new(), 9231));
        assert!(!port_occupied_by_other_v6(v6, &BTreeSet::new(), 9232));
    }
}
