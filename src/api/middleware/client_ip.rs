//! Trusted client-address extraction.
//!
//! This is the single source of truth for "who is calling", used by every
//! abuse control: the public and admin rate limiters, the failed-auth budget,
//! and the email sign-in limits.
//!
//! # A forwarded address counts only when it is configured
//!
//! A header that carries the client's address is as trustworthy as whoever
//! wrote it. The proxy in front of an install rewrites the one it knows and
//! passes every other one on as the client sent it: nginx sets `X-Real-IP` and
//! forwards a client's `CF-Connecting-IP`. Which header is ours is therefore
//! deployment knowledge, `TRUSTED_CLIENT_IP_HEADER`. Without it the address of
//! the connection counts, wherever the connection comes from. That puts all
//! clients of an unnamed proxy in one bucket, so the server says so in its log.
//!
//! # `X-Forwarded-For`
//!
//! `X-Forwarded-For` is a list that each proxy **appends** to. Its leftmost
//! entry is whatever the original client sent. The genuine address is at the
//! RIGHT-hand end, behind however many proxies we actually operate: that count
//! is `TRUSTED_PROXY_HOPS`, and `0`, the default, means the header is not read.
//!
//! # IPv6
//!
//! A single IPv6 subscriber is routinely handed a whole /64, so keying on the
//! full address gives one client 2^64 fresh buckets. Rate-limit ids collapse an
//! IPv6 address to its /64 (see [`rate_limit_id`]).

use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, Ordering};

use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::{request::Parts, Extensions, HeaderMap};

use crate::config::TrustedProxySettings;

/// Stable bucket id used when no client address can be established.
///
/// Deliberately a single shared constant rather than a random per-request value:
/// a random id would let a caller escape rate limiting simply by omitting every
/// identifying header.
pub const UNKNOWN_CLIENT: &str = "unknown";

const FORWARDED_FOR: &str = "X-Forwarded-For";

/// The TCP peer of a request.
///
/// Present when the server runs with
/// `into_make_service_with_connect_info::<SocketAddr>()` (main.rs); absent for
/// a router driven directly, as the integration tests do.
pub fn peer_addr(extensions: &Extensions) -> Option<IpAddr> {
    extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ConnectInfo(addr)| addr.ip())
}

/// Handler extractor for [`peer_addr`]; never rejects.
#[derive(Debug, Clone, Copy, Default)]
pub struct PeerAddr(pub Option<IpAddr>);

impl<S: Send + Sync> FromRequestParts<S> for PeerAddr {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        Ok(Self(peer_addr(&parts.extensions)))
    }
}

/// Client id for abuse controls: [`resolve_client_addr`] as a rate-limit id, or
/// [`UNKNOWN_CLIENT`]. Callers namespace it into their own key.
pub fn client_ip_from_peer(
    headers: &HeaderMap,
    peer: Option<IpAddr>,
    settings: &TrustedProxySettings,
) -> String {
    resolve_client_addr(headers, peer, settings)
        .map(network_id)
        .unwrap_or_else(|| UNKNOWN_CLIENT.to_string())
}

/// The address of the client, given the request's TCP peer.
///
/// 1. The configured header (`TRUSTED_CLIENT_IP_HEADER`), from any peer: the
///    operator has said a proxy of theirs always sets it, and that nobody
///    reaches the server around it.
/// 2. `X-Forwarded-For`, counted from the RIGHT past `TRUSTED_PROXY_HOPS`
///    entries our own infrastructure appended.
/// 3. The peer.
///
/// A value that is no address is skipped as if it were not there.
pub fn resolve_client_addr(
    headers: &HeaderMap,
    peer: Option<IpAddr>,
    settings: &TrustedProxySettings,
) -> Option<IpAddr> {
    let mut hops = settings.forwarded_hops;
    let named = match settings.client_ip_header.as_deref() {
        // A list, whichever setting names it.
        Some(name) if name.eq_ignore_ascii_case(FORWARDED_FOR) => {
            hops = hops.max(1);
            None
        }
        // Of several lines the last one is the nearest proxy's.
        Some(name) => headers
            .get_all(name)
            .iter()
            .next_back()
            .and_then(|value| value.to_str().ok())
            .and_then(parse_addr),
        None => None,
    };
    named
        .or_else(|| forwarded_client(headers, hops))
        .or_else(|| {
            if hops == 0 && settings.client_ip_header.is_none() {
                warn_about_unnamed_proxy(headers, peer);
            }
            peer
        })
        .map(|addr| addr.to_canonical())
}

/// The entry of `X-Forwarded-For` that the outermost of our `hops` proxies wrote.
///
/// Each proxy APPENDS the address of its immediate peer. With `hops` proxies of
/// our own, the last `hops` entries are the ones they wrote, and the first of
/// those, index `len - hops`, is the address the outermost one observed: the
/// real client. Everything to its left is caller-supplied. A proxy may append by
/// adding a header line of its own, so all lines are read as one list.
fn forwarded_client(headers: &HeaderMap, hops: usize) -> Option<IpAddr> {
    if hops == 0 {
        return None;
    }
    let entries: Vec<&str> = headers
        .get_all(FORWARDED_FOR)
        .iter()
        .filter_map(|line| line.to_str().ok())
        .flat_map(|line| line.split(','))
        .collect();
    // Fewer entries than hops: not written by the proxies we expect.
    let index = entries.len().checked_sub(hops)?;
    parse_addr(entries[index])
}

/// An IP address, also as `address:port`, which some load balancers write.
fn parse_addr(raw: &str) -> Option<IpAddr> {
    let raw = raw.trim();
    raw.parse::<IpAddr>()
        .or_else(|_| raw.parse::<SocketAddr>().map(|addr| addr.ip()))
        .ok()
}

/// Say once that requests come through a proxy whose header is not configured:
/// its clients share every per-client limit, the ones on signing in included.
fn warn_about_unnamed_proxy(headers: &HeaderMap, peer: Option<IpAddr>) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !peer.is_some_and(is_internal_peer) || WARNED.load(Ordering::Relaxed) {
        return;
    }
    let Some(header) = ["CF-Connecting-IP", "X-Real-IP", FORWARDED_FOR]
        .into_iter()
        .find(|name| headers.contains_key(*name))
    else {
        return;
    };
    if !WARNED.swap(true, Ordering::Relaxed) {
        tracing::warn!(
            header,
            peer = ?peer,
            "Requests arrive through a proxy, and TRUSTED_CLIENT_IP_HEADER is not set: all its \
             clients count as one for rate limits and sign-in limits. Set it to the header \
             your proxy writes (CF-Connecting-IP behind Cloudflare, X-Real-IP behind nginx, \
             Traefik and ingress-nginx)"
        );
    }
}

/// Whether a peer is likely a proxy of our own deployment: loopback, RFC 1918
/// private, link-local, or IPv6 unique-local (IPv4-mapped IPv6 is judged as the
/// IPv4 address it carries). For the log only, never for trust.
fn is_internal_peer(peer: IpAddr) -> bool {
    match peer.to_canonical() {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private() || v4.is_link_local(),
        IpAddr::V6(v6) => v6.is_loopback() || v6.is_unique_local() || v6.is_unicast_link_local(),
    }
}

/// Reduce a client address to its rate-limit id: an IPv6 address becomes its
/// /64 (`2001:db8:1:2::/64`), IPv4 and IPv4-mapped IPv6 the plain IPv4
/// address. What is no address is [`UNKNOWN_CLIENT`].
pub fn rate_limit_id(addr: &str) -> String {
    parse_addr(addr).map_or_else(|| UNKNOWN_CLIENT.to_string(), network_id)
}

fn network_id(addr: IpAddr) -> String {
    match addr.to_canonical() {
        IpAddr::V4(v4) => v4.to_string(),
        IpAddr::V6(v6) => {
            let [a, b, c, d, ..] = v6.segments();
            format!("{}/64", Ipv6Addr::new(a, b, c, d, 0, 0, 0, 0))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PROXY: &str = "172.18.0.5";

    /// The id of a request that arrives from the proxy.
    fn client_ip(headers: &HeaderMap, settings: &TrustedProxySettings) -> String {
        client_ip_from_peer(headers, peer(PROXY), settings)
    }

    fn peer(addr: &str) -> Option<IpAddr> {
        Some(addr.parse().unwrap())
    }

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut h = HeaderMap::new();
        for (k, v) in pairs {
            h.append(
                axum::http::HeaderName::from_bytes(k.as_bytes()).unwrap(),
                v.parse().unwrap(),
            );
        }
        h
    }

    fn named(header: &str, hops: usize) -> TrustedProxySettings {
        TrustedProxySettings {
            client_ip_header: Some(header.to_string()),
            forwarded_hops: hops,
        }
    }

    fn hops(forwarded_hops: usize) -> TrustedProxySettings {
        TrustedProxySettings {
            client_ip_header: None,
            forwarded_hops,
        }
    }

    #[test]
    fn without_configuration_the_connection_counts() {
        let settings = TrustedProxySettings::default();
        let h = headers(&[
            ("CF-Connecting-IP", "1.2.3.4"),
            ("X-Real-IP", "5.6.7.8"),
            ("X-Forwarded-For", "9.9.9.9"),
        ]);
        for addr in [PROXY, "127.0.0.1", "10.1.2.3", "fd00::5", "203.0.113.9"] {
            assert_eq!(
                client_ip_from_peer(&h, peer(addr), &settings),
                rate_limit_id(addr),
                "peer {addr}"
            );
        }
        assert_eq!(client_ip_from_peer(&h, None, &settings), UNKNOWN_CLIENT);
    }

    #[test]
    fn only_the_named_header_counts() {
        let h = headers(&[
            ("CF-Connecting-IP", "1.2.3.4"),
            ("X-Real-IP", "203.0.113.7"),
            ("X-Forwarded-For", "1.2.3.4, 198.51.100.1"),
        ]);
        assert_eq!(client_ip(&h, &named("X-Real-IP", 0)), "203.0.113.7");
        assert_eq!(client_ip(&h, &named("x-real-ip", 1)), "203.0.113.7");
        // Its proxy may connect from anywhere.
        assert_eq!(
            client_ip_from_peer(&h, peer("198.51.100.9"), &named("X-Real-IP", 0)),
            "203.0.113.7"
        );
    }

    #[test]
    fn what_is_no_address_is_skipped() {
        for junk in ["", "   ", "unknown", "x1", "1.2.3", "1.2.3.4, 5.6.7.8"] {
            let h = headers(&[("X-Real-IP", junk), ("X-Forwarded-For", junk)]);
            assert_eq!(client_ip(&h, &named("X-Real-IP", 0)), PROXY, "{junk:?}");
        }
        let h = headers(&[
            ("X-Real-IP", "nobody"),
            ("X-Forwarded-For", "1.1.1.1, 203.0.113.7"),
        ]);
        assert_eq!(client_ip(&h, &named("X-Real-IP", 1)), "203.0.113.7");
        assert_eq!(rate_limit_id("nobody"), UNKNOWN_CLIENT);
    }

    #[test]
    fn ignores_spoofed_leftmost_forwarded_entry() {
        // Attacker sends "9.9.9.9"; our single proxy appends the address it
        // actually saw. With 1 trusted hop the LAST entry is the real client.
        for chain in [
            "9.9.9.9, 203.0.113.7",
            "a, b, c, 203.0.113.7",
            "203.0.113.7",
        ] {
            let h = headers(&[("X-Forwarded-For", chain)]);
            assert_eq!(client_ip(&h, &hops(1)), "203.0.113.7", "{chain}");
        }
    }

    #[test]
    fn a_proxy_may_append_a_line_of_its_own() {
        let h = headers(&[
            ("X-Forwarded-For", "9.9.9.9, 8.8.8.8"),
            ("X-Forwarded-For", "203.0.113.7"),
        ]);
        assert_eq!(client_ip(&h, &hops(1)), "203.0.113.7");
        let h = headers(&[("X-Real-IP", "9.9.9.9"), ("X-Real-IP", "203.0.113.7")]);
        assert_eq!(client_ip(&h, &named("X-Real-IP", 0)), "203.0.113.7");
    }

    #[test]
    fn two_hops_skips_both_proxy_entries() {
        // Cloudflare appends the client, nginx appends Cloudflare.
        let h = headers(&[("X-Forwarded-For", "spoof, 203.0.113.7, 172.16.0.9")]);
        assert_eq!(client_ip(&h, &hops(2)), "203.0.113.7");
    }

    #[test]
    fn a_shorter_chain_than_expected_is_not_guessed_at() {
        let h = headers(&[("X-Forwarded-For", "1.1.1.1, 2.2.2.2")]);
        assert_eq!(client_ip(&h, &hops(3)), PROXY);
    }

    #[test]
    fn forwarded_for_is_a_list_also_when_it_is_the_named_header() {
        let h = headers(&[("X-Forwarded-For", "9.9.9.9, 203.0.113.7")]);
        assert_eq!(client_ip(&h, &named("x-forwarded-for", 0)), "203.0.113.7");
        assert_eq!(client_ip(&h, &named("X-Forwarded-For", 2)), "9.9.9.9");
    }

    #[test]
    fn a_port_is_not_part_of_the_client() {
        for (value, id) in [
            ("203.0.113.7:51234", "203.0.113.7"),
            ("[2001:db8:1:2::9]:51234", "2001:db8:1:2::/64"),
        ] {
            let h = headers(&[("X-Forwarded-For", value)]);
            assert_eq!(client_ip(&h, &hops(1)), id);
        }
    }

    #[test]
    fn an_ipv6_client_is_its_network() {
        assert_eq!(rate_limit_id("2001:db8:1:2:3:4:5:6"), "2001:db8:1:2::/64");
        assert_eq!(rate_limit_id("2001:db8:1:2::1"), "2001:db8:1:2::/64");
        assert_ne!(
            rate_limit_id("2001:db8:1:2::1"),
            rate_limit_id("2001:db8:1:3::1")
        );
        assert_eq!(rate_limit_id("::ffff:203.0.113.7"), "203.0.113.7");
        let h = headers(&[("CF-Connecting-IP", "2001:db8:1:2:aaaa::1")]);
        assert_eq!(
            client_ip(&h, &named("CF-Connecting-IP", 0)),
            "2001:db8:1:2::/64"
        );
    }
}
