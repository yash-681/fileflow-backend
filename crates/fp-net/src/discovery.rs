//! LAN discovery over mDNS/DNS-SD (`_fileporter._tcp.local.`).
//!
//! Each computer advertises its device ID, name, OS and protocol version.
//! An advertisement is only a claim: the device ID is verified against the
//! certificate when we connect.

use std::net::{IpAddr, SocketAddr};

use fp_core::dto::Os;
use fp_core::{AppError, ErrorCode};
use mdns_sd::{ServiceDaemon, ServiceEvent, ServiceInfo};

pub const SERVICE_TYPE: &str = "_fileporter._tcp.local.";

#[derive(Debug, Clone, PartialEq)]
pub enum Found {
    Up {
        device_id: String,
        name: String,
        os: Os,
        addr: SocketAddr,
    },
    Down {
        device_id: String,
    },
}

pub struct Discovery {
    daemon: ServiceDaemon,
    ad: Advert,
}

/// What this device advertises, kept so it can be re-registered after a
/// rename or hidden and shown again.
struct Advert {
    device_id: String,
    host: String,
    name: String,
    os: Os,
    port: u16,
    visible: bool,
}

impl Advert {
    fn info(&self) -> Result<ServiceInfo, AppError> {
        let v = fp_core::PROTOCOL_VERSION.to_string();
        let props = [
            ("id", self.device_id.as_str()),
            ("name", self.name.as_str()),
            ("os", os_tag(self.os)),
            ("v", v.as_str()),
        ];
        Ok(ServiceInfo::new(
            SERVICE_TYPE,
            &self.device_id,
            &self.host,
            "",
            self.port,
            &props[..],
        )
        .map_err(blocked)?
        .enable_addr_auto())
    }
}

fn os_tag(os: Os) -> &'static str {
    match os {
        Os::Macos => "macos",
        Os::Windows => "windows",
        Os::Linux => "linux",
    }
}

fn blocked(e: impl std::fmt::Display) -> AppError {
    tracing::warn!(error = %e, "mDNS unavailable");
    AppError::new(
        ErrorCode::DiscoveryBlocked,
        "FilePorter can't look for other computers on this network. You can still add one by its IP address.",
    )
}

/// Prefer a private IPv4 address, then any IPv4, then IPv6.
fn best_addr(addrs: impl Iterator<Item = IpAddr>) -> Option<IpAddr> {
    let mut all: Vec<IpAddr> = addrs.collect();
    all.sort_by_key(|ip| match ip {
        IpAddr::V4(v4) if v4.is_private() => 0,
        IpAddr::V4(v4) if !v4.is_loopback() && !v4.is_link_local() => 1,
        IpAddr::V4(_) => 2,
        IpAddr::V6(_) => 3,
    });
    all.into_iter().next()
}

impl Discovery {
    /// Advertise this device and browse for others. `on` is called from the
    /// mDNS thread for every other FilePorter seen or lost.
    pub fn start(
        device_id: &str,
        name: &str,
        os: Os,
        port: u16,
        visible: bool,
        on: impl Fn(Found) + Send + 'static,
    ) -> Result<Self, AppError> {
        let daemon = ServiceDaemon::new().map_err(blocked)?;
        let ad = Advert {
            device_id: device_id.to_string(),
            host: format!("fp-{}.local.", &device_id[..12.min(device_id.len())]),
            name: name.to_string(),
            os,
            port,
            visible,
        };
        if visible {
            daemon.register(ad.info()?).map_err(blocked)?;
        }
        let events = daemon.browse(SERVICE_TYPE).map_err(blocked)?;

        let me = device_id.to_string();
        std::thread::Builder::new()
            .name("fp-discovery".into())
            .spawn(move || {
                while let Ok(ev) = events.recv() {
                    match ev {
                        ServiceEvent::ServiceResolved(s) => {
                            let Some(id) = s.get_property_val_str("id").map(str::to_owned) else {
                                continue;
                            };
                            if id == me {
                                continue;
                            }
                            let Some(ip) = best_addr(s.addresses.iter().map(|a| a.to_ip_addr()))
                            else {
                                continue;
                            };
                            let os = match s.get_property_val_str("os") {
                                Some("windows") => Os::Windows,
                                Some("linux") => Os::Linux,
                                _ => Os::Macos,
                            };
                            let name = s
                                .get_property_val_str("name")
                                .unwrap_or("Unknown computer")
                                .to_string();
                            on(Found::Up {
                                device_id: id,
                                name,
                                os,
                                addr: SocketAddr::new(ip, s.port),
                            });
                        }
                        ServiceEvent::ServiceRemoved(_, fullname) => {
                            // Instance name is the device ID.
                            let id = fullname.split('.').next().unwrap_or_default().to_string();
                            if !id.is_empty() && id != me {
                                on(Found::Down { device_id: id });
                            }
                        }
                        _ => {}
                    }
                }
            })
            .map_err(blocked)?;
        Ok(Self { daemon, ad })
    }

    fn fullname(&self) -> String {
        format!("{}.{}", self.ad.device_id, SERVICE_TYPE)
    }

    /// Stop or start advertising this device. Browsing for others goes on.
    pub fn set_visible(&mut self, visible: bool) -> Result<(), AppError> {
        if visible == self.ad.visible {
            return Ok(());
        }
        self.ad.visible = visible;
        if visible {
            self.daemon.register(self.ad.info()?).map_err(blocked)?;
        } else {
            let _ = self.daemon.unregister(&self.fullname()).map_err(blocked)?;
        }
        Ok(())
    }

    /// Advertise a new name (re-registers, so others see it at once).
    pub fn set_name(&mut self, name: &str) -> Result<(), AppError> {
        self.ad.name = name.to_string();
        if self.ad.visible {
            self.daemon.register(self.ad.info()?).map_err(blocked)?;
        }
        Ok(())
    }
}

impl Drop for Discovery {
    fn drop(&mut self) {
        let _ = self.daemon.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{Ipv4Addr, Ipv6Addr};

    #[test]
    fn prefers_private_ipv4() {
        let addrs = [
            IpAddr::V6(Ipv6Addr::LOCALHOST),
            IpAddr::V4(Ipv4Addr::new(169, 254, 1, 1)),
            IpAddr::V4(Ipv4Addr::new(192, 168, 1, 24)),
        ];
        assert_eq!(
            best_addr(addrs.into_iter()),
            Some(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 24)))
        );
        assert_eq!(best_addr(std::iter::empty()), None);
    }
}
