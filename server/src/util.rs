use std::net::IpAddr;
use std::time::{SystemTime, UNIX_EPOCH};

use rand::RngExt;

const ID_ALPHABET: &[u8] = b"abcdefghijkmnpqrstuvwxyz23456789";

/// Short random id for URLs (no ambiguous characters).
pub fn short_id(len: usize) -> String {
    let mut rng = rand::rng();
    (0..len)
        .map(|_| ID_ALPHABET[rng.random_range(0..ID_ALPHABET.len())] as char)
        .collect()
}

/// 256-bit secret token as hex.
pub fn secret_token() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill(&mut bytes);
    hex::encode(bytes)
}

/// Disk space for recordings: about 2-2.5 GB per hour of 1080p plus ~1 GB for the
/// quality ladder. Below this the admin page warns and a new broadcast is logged.
pub const LOW_DISK_BYTES: u64 = 10 * 1_000_000_000;

/// Free (for this user) and total bytes of the filesystem holding `path`.
#[cfg(unix)]
#[allow(clippy::unnecessary_cast, clippy::useless_conversion)]
pub fn disk_space(path: &std::path::Path) -> Option<(u64, u64)> {
    use std::os::unix::ffi::OsStrExt;
    let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
    // SAFETY: statvfs only writes into the zeroed struct we own; the path is NUL-terminated.
    let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::statvfs(c_path.as_ptr(), &mut st) } != 0 {
        return None;
    }
    let unit = st.f_frsize as u64;
    Some((st.f_bavail as u64 * unit, st.f_blocks as u64 * unit))
}

#[cfg(not(unix))]
pub fn disk_space(_path: &std::path::Path) -> Option<(u64, u64)> {
    None
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Addresses that cannot belong to a viewer on the public internet.
pub fn is_local_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            v4.is_private() || v4.is_loopback() || v4.is_link_local() || {
                // 100.64.0.0/10 carrier-grade NAT is not "local" for us.
                false
            }
        }
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_local_ip(IpAddr::V4(v4));
            }
            v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local()
        }
    }
}

/// Key for per-client limits. An IPv6 client usually controls a whole /64,
/// so IPv6 addresses are grouped by their /64 prefix; IPv4 stays as is.
pub fn ip_bucket(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V4(_) => ip,
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                let s = v6.segments();
                IpAddr::V6(std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
            }
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ip_buckets() {
        let v4: IpAddr = "203.0.113.7".parse().unwrap();
        assert_eq!(ip_bucket(v4), v4);
        let a: IpAddr = "2a00:1450:4010:c05::66".parse().unwrap();
        let b: IpAddr = "2a00:1450:4010:c05:ffff:1:2:3".parse().unwrap();
        assert_eq!(ip_bucket(a), ip_bucket(b));
        assert_eq!(ip_bucket(a), "2a00:1450:4010:c05::".parse::<IpAddr>().unwrap());
        assert_ne!(ip_bucket(a), ip_bucket("2a00:1450:4010:c06::66".parse().unwrap()));
        assert_eq!(ip_bucket("::ffff:198.51.100.2".parse().unwrap()), "198.51.100.2".parse::<IpAddr>().unwrap());
    }

    #[test]
    fn short_ids_use_alphabet() {
        let id = short_id(10);
        assert_eq!(id.len(), 10);
        assert!(id.bytes().all(|b| ID_ALPHABET.contains(&b)));
    }

    #[test]
    fn local_ips() {
        assert!(is_local_ip("192.168.1.5".parse().unwrap()));
        assert!(is_local_ip("10.0.0.1".parse().unwrap()));
        assert!(is_local_ip("::ffff:172.16.0.3".parse().unwrap()));
        assert!(!is_local_ip("93.184.216.34".parse().unwrap()));
        assert!(!is_local_ip("2a00:1450:4010::66".parse().unwrap()));
    }
}
