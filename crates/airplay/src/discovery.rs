//! 用 mDNS 在局域网里找 AirPlay 接收端。
//!
//! AirPlay 2 设备广播 `_airplay._tcp` 服务，TXT 记录里带着设备标识、型号、
//! 系统版本和能力位图。控制端口从 SRV 记录取，不写死。

use std::collections::BTreeMap;
use std::net::IpAddr;
use std::time::{Duration, Instant};

use loopcast_proto::features::Features;
use mdns_sd::{ServiceDaemon, ServiceEvent};

use crate::{Error, Result};

const SERVICE_TYPE: &str = "_airplay._tcp.local.";

#[derive(Debug, Clone)]
pub struct Device {
    /// 显示名称，例如"卧室"。
    pub name: String,
    /// TXT 里的 `deviceid`，形如 MAC 地址。
    pub id: String,
    /// 型号标识，例如 `AudioAccessory5,1`（HomePod mini）。
    pub model: String,
    /// 系统版本，例如 `27.2.1`。
    pub os_version: String,
    /// 控制端口。
    pub port: u16,
    /// IPv4 在前，IPv6 在后。
    pub addresses: Vec<IpAddr>,
    /// TXT 里 `features` 的原文。
    pub features_text: String,
    /// 解析后的能力位图；原文格式不对时为 `None`。
    pub features: Option<Features>,
}

impl Device {
    /// 是否声明支持 transient 配对。
    pub fn supports_transient_pairing(&self) -> bool {
        self.features
            .is_some_and(Features::supports_transient_pairing)
    }

    /// 用来建立控制连接的地址：优先 IPv4。
    pub fn address(&self) -> Option<IpAddr> {
        self.addresses.first().copied()
    }
}

/// 浏览 `timeout` 这么久，返回找到的设备，按名称排序。
pub fn discover(timeout: Duration) -> Result<Vec<Device>> {
    let daemon = ServiceDaemon::new().map_err(discovery_error)?;
    let events = daemon.browse(SERVICE_TYPE).map_err(discovery_error)?;
    let deadline = Instant::now() + timeout;

    // 同一个设备可能被解析多次（每个网卡、每次更新各一次），按完整服务名去重。
    let mut found: BTreeMap<String, Device> = BTreeMap::new();
    while let Some(remaining) = deadline.checked_duration_since(Instant::now()) {
        let Ok(event) = events.recv_timeout(remaining) else {
            break;
        };
        if let ServiceEvent::ServiceResolved(service) = event {
            let text = |key: &str| {
                service
                    .get_property_val_str(key)
                    .unwrap_or_default()
                    .to_string()
            };
            let mut addresses: Vec<IpAddr> = service
                .get_addresses()
                .iter()
                .map(|address| address.to_ip_addr())
                .collect();
            addresses.sort_by_key(|address| (address.is_ipv6(), *address));

            let features_text = text("features");
            let device = Device {
                name: instance_name(&service.fullname),
                id: text("deviceid"),
                model: text("model"),
                os_version: text("osvers"),
                port: service.port,
                addresses,
                features: Features::parse(&features_text),
                features_text,
            };
            found.insert(service.fullname.clone(), device);
        }
    }

    // 关闭失败只说明后台线程已经退出，不影响结果。
    let _ = daemon.shutdown();
    let mut devices: Vec<Device> = found.into_values().collect();
    devices.sort_by(|left, right| left.name.cmp(&right.name));
    Ok(devices)
}

fn discovery_error(error: impl std::fmt::Display) -> Error {
    Error::Discovery(error.to_string())
}

/// `卧室._airplay._tcp.local.` → `卧室`
fn instance_name(fullname: &str) -> String {
    fullname
        .strip_suffix(SERVICE_TYPE)
        .map(|name| name.trim_end_matches('.'))
        .unwrap_or(fullname)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_the_service_suffix() {
        assert_eq!(instance_name("卧室._airplay._tcp.local."), "卧室");
        assert_eq!(
            instance_name("Living Room._airplay._tcp.local."),
            "Living Room"
        );
        assert_eq!(instance_name("something else"), "something else");
    }

    #[test]
    fn device_helpers() {
        let device = Device {
            name: "卧室".into(),
            id: String::new(),
            model: "AudioAccessory5,1".into(),
            os_version: "27.2.1".into(),
            port: 7000,
            addresses: vec![
                "192.0.2.10".parse().unwrap(),
                "2001:db8::1".parse().unwrap(),
            ],
            features_text: "0x4A7FCA00,0x3C354BD0".into(),
            features: Features::parse("0x4A7FCA00,0x3C354BD0"),
        };
        assert!(device.supports_transient_pairing());
        assert_eq!(device.address(), Some("192.0.2.10".parse().unwrap()));

        let unknown = Device {
            features: None,
            addresses: Vec::new(),
            ..device
        };
        assert!(!unknown.supports_transient_pairing());
        assert_eq!(unknown.address(), None);
    }
}
