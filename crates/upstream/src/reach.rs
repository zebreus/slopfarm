//! The addresses that a client connects to: all, or for URLs that consumers give, only
//! public ones and those in some private networks, so that a URL cannot lead to
//! slopfarm's own host or its LAN.

use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, LazyLock};
use std::task::{Context, Poll};

use futures_util::future::BoxFuture;
use hyper_util::client::legacy::connect::dns::Name;
use ipnet::IpNet;

/// The networks that are not on the internet: IANA's special-purpose ones, such as
/// private, shared, loopback, link-local, multicast, documentation and reserved
/// networks, and for IPv6 all but global unicast, `2000::/3`.
static LOCAL: LazyLock<Vec<IpNet>> = LazyLock::new(|| {
    [
        "0.0.0.0/8",
        "10.0.0.0/8",
        "100.64.0.0/10",
        "127.0.0.0/8",
        "169.254.0.0/16",
        "172.16.0.0/12",
        "192.0.0.0/24",
        "192.0.2.0/24",
        "192.168.0.0/16",
        "198.18.0.0/15",
        "198.51.100.0/24",
        "203.0.113.0/24",
        "224.0.0.0/3",
        "::/3",
        "2001::/32",
        "2001:db8::/32",
        "2002::/16",
        "3fff::/20",
        "4000::/2",
        "8000::/1",
    ]
    .iter()
    .map(|net| net.parse().expect("the networks are valid"))
    .collect()
});

/// The addresses that a client connects to: all, or public ones and those in the
/// private networks it holds. As the resolver of a client, it finds only those.
#[derive(Debug, Clone, Default)]
pub(crate) struct Reach(Option<Arc<[IpNet]>>);

impl Reach {
    /// Public addresses and those in the `private` networks.
    pub(crate) fn public(private: Vec<IpNet>) -> Self {
        Self(Some(private.into()))
    }

    /// Whether the client may connect to an address. An IPv4 address in IPv6, such as
    /// `::ffff:127.0.0.1`, counts as the IPv4 address.
    pub(crate) fn allows(&self, ip: IpAddr) -> bool {
        let ip = ip.to_canonical();
        let within = |nets: &[IpNet]| nets.iter().any(|net| net.contains(&ip));
        self.0
            .as_deref()
            .is_none_or(|private| within(private) || !within(&LOCAL))
    }
}

impl tower_service::Service<Name> for Reach {
    type Response = std::vec::IntoIter<SocketAddr>;
    type Error = io::Error;
    type Future = BoxFuture<'static, io::Result<Self::Response>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, name: Name) -> Self::Future {
        let reach = self.clone();
        Box::pin(async move {
            let found = tokio::net::lookup_host((name.as_str(), 0)).await?;
            let reached: Vec<_> = found.filter(|address| reach.allows(address.ip())).collect();
            if reached.is_empty() {
                return Err(io::Error::other(format!("{} has no public address", name.as_str())));
            }
            Ok(reached.into_iter())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_addresses_and_the_given_networks_are_reached() {
        let dn42 = Reach::public(vec!["172.20.0.0/14".parse().unwrap(), "fd00::/8".parse().unwrap()]);
        for (ip, reached) in [
            ("1.1.1.1", true),
            ("2606:4700:4700::1111", true),
            ("::ffff:1.1.1.1", true),
            ("172.20.1.2", true),
            ("fd42:d42:d42::1", true),
            ("127.0.0.1", false),
            ("::1", false),
            ("::ffff:127.0.0.1", false),
            ("0.0.0.0", false),
            ("10.1.2.3", false),
            ("172.16.0.1", false),
            ("192.168.1.1", false),
            ("169.254.169.254", false),
            ("100.64.0.1", false),
            ("255.255.255.255", false),
            ("fe80::1", false),
            ("fc00::1", false),
            ("64:ff9b::7f00:1", false),
            ("2001:db8::1", false),
        ] {
            assert_eq!(dn42.allows(ip.parse().unwrap()), reached, "{ip}");
        }
        assert!(
            Reach::default().allows("127.0.0.1".parse().unwrap()),
            "a client of the configuration reaches all"
        );
    }
}
