//! Network egress policy and SSRF address guards.
//!
//! Link-local and cloud metadata addresses (169.254.0.0/16, fe80::/10,
//! fd00:ec2::254, etc.) are refused in every mode, including after DNS
//! resolution and redirects.

use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use url::Url;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetworkPolicy {
    /// Allows loopback and RFC1918 private networks for local developer use,
    /// while still blocking link-local and cloud metadata addresses.
    AllowPrivate,
    /// Public internet hosts only. Blocks loopback, private, unspecified,
    /// multicast, link-local, and cloud metadata addresses.
    PublicOnly,
}

#[derive(Debug, Clone)]
pub struct Blocked(pub String);

impl fmt::Display for Blocked {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for Blocked {}

fn is_link_local_or_metadata_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    // 169.254.0.0/16 (APIPA + AWS/GCP/Azure IMDS 169.254.169.254)
    if o[0] == 169 && o[1] == 254 {
        return true;
    }
    // Alibaba Cloud metadata 100.100.100.200
    if o == [100, 100, 100, 200] {
        return true;
    }
    false
}

fn is_private_or_special_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_unspecified()
        || ip.is_multicast()
        // 0.0.0.0/8 ("this network")
        || o[0] == 0
        // 100.64.0.0/10 CGNAT
        || (o[0] == 100 && (64..=127).contains(&o[1]))
        // 198.18.0.0/15 benchmark
        || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
        // 240.0.0.0/4 reserved
        || o[0] >= 240
}

fn is_link_local_or_metadata_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_link_local_or_metadata_v4(v4);
    }
    let segs = ip.segments();
    // fe80::/10 link-local
    if (segs[0] & 0xffc0) == 0xfe80 {
        return true;
    }
    // AWS IPv6 IMDS fd00:ec2::254
    if segs == [0xfd00, 0x0ec2, 0, 0, 0, 0, 0, 0x0254] {
        return true;
    }
    false
}

fn is_private_or_special_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_private_or_special_v4(v4);
    }
    let segs = ip.segments();
    ip.is_loopback()
        || ip.is_unspecified()
        || ip.is_multicast()
        || (segs[0] & 0xfe00) == 0xfc00 // fc00::/7 unique local
        || (segs[0] & 0xffc0) == 0xfe80 // fe80::/10 link-local
        || (segs[0] == 0x2001 && segs[1] == 0x0db8) // documentation
}

pub fn check_ip(ip: IpAddr, policy: NetworkPolicy) -> Result<(), Blocked> {
    match ip {
        IpAddr::V4(v4) => {
            if is_link_local_or_metadata_v4(v4) {
                return Err(Blocked(format!(
                    "{v4} is a link-local or cloud metadata address and is always blocked"
                )));
            }
            if policy == NetworkPolicy::PublicOnly && is_private_or_special_v4(v4) {
                return Err(Blocked(format!(
                    "{v4} is a non-public address blocked under public-only policy"
                )));
            }
            Ok(())
        }
        IpAddr::V6(v6) => {
            if is_link_local_or_metadata_v6(v6) {
                return Err(Blocked(format!(
                    "{v6} is a link-local or cloud metadata address and is always blocked"
                )));
            }
            if policy == NetworkPolicy::PublicOnly && is_private_or_special_v6(v6) {
                return Err(Blocked(format!(
                    "{v6} is a non-public address blocked under public-only policy"
                )));
            }
            Ok(())
        }
    }
}

pub fn check_url(url: &Url, policy: NetworkPolicy) -> Result<(), Blocked> {
    match url.scheme() {
        "http" | "https" => {}
        other => {
            return Err(Blocked(format!(
                "unsupported URL scheme '{other}'; only http and https are allowed"
            )));
        }
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(Blocked("URLs with embedded credentials are not allowed".into()));
    }
    let host = url
        .host_str()
        .ok_or_else(|| Blocked("URL is missing a host".into()))?
        .to_ascii_lowercase();
    if host == "metadata.google.internal" || host == "metadata" {
        return Err(Blocked(format!("{host} is a cloud metadata hostname and is always blocked")));
    }
    if policy == NetworkPolicy::PublicOnly
        && (host == "localhost"
            || host.ends_with(".localhost")
            || host.ends_with(".local")
            || host.ends_with(".internal"))
    {
        return Err(Blocked(format!(
            "{host} is blocked under public-only policy"
        )));
    }
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        check_ip(ip, policy)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn metadata_always_blocked() {
        let imds: IpAddr = "169.254.169.254".parse().unwrap();
        assert!(check_ip(imds, NetworkPolicy::AllowPrivate).is_err());
        assert!(check_ip(imds, NetworkPolicy::PublicOnly).is_err());
        let v6_imds: IpAddr = "fd00:ec2::254".parse().unwrap();
        assert!(check_ip(v6_imds, NetworkPolicy::AllowPrivate).is_err());
        assert!(check_url(
            &Url::parse("http://metadata.google.internal/computeMetadata/v1/").unwrap(),
            NetworkPolicy::AllowPrivate
        )
        .is_err());
    }

    #[test]
    fn private_allowed_only_when_permitted() {
        let loopback: IpAddr = "127.0.0.1".parse().unwrap();
        assert!(check_ip(loopback, NetworkPolicy::AllowPrivate).is_ok());
        assert!(check_ip(loopback, NetworkPolicy::PublicOnly).is_err());
        let lan: IpAddr = "10.0.0.5".parse().unwrap();
        assert!(check_ip(lan, NetworkPolicy::AllowPrivate).is_ok());
        assert!(check_ip(lan, NetworkPolicy::PublicOnly).is_err());
        let pub_ip: IpAddr = "93.184.216.34".parse().unwrap();
        assert!(check_ip(pub_ip, NetworkPolicy::PublicOnly).is_ok());
    }
}
