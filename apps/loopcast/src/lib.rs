//! loopcast 应用层的公共部分。命令行程序（`loopcast`）和托盘程序（`loopcast-tray`）都用它。

pub mod daily;
pub mod icon;
pub mod playback;
pub mod sources;
pub mod tone;

use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use loopcast_airplay::WireLog;
use loopcast_airplay::control::AIRPLAY_PORT;
use loopcast_airplay::discovery::{self, Device};

pub type CommandResult = Result<(), Box<dyn std::error::Error>>;

/// 取 `--name 值` 形式的选项。
pub fn option<'a>(args: &'a [String], name: &str) -> Option<&'a str> {
    let position = args.iter().position(|arg| arg == name)?;
    args.get(position + 1).map(String::as_str)
}

pub fn flag(args: &[String], name: &str) -> bool {
    args.iter().any(|arg| arg == name)
}

/// 取一个整数选项，没给时用默认值。
pub fn number(args: &[String], name: &str, default: u64) -> Result<u64, String> {
    match option(args, name) {
        Some(text) => text
            .parse::<u64>()
            .map_err(|_| format!("{name} 需要一个非负整数，收到的是 `{text}`")),
        None => Ok(default),
    }
}

/// 把名称或 IP 解析成控制连接的地址。
pub fn resolve(target: &str) -> Result<SocketAddr, Box<dyn std::error::Error>> {
    if let Ok(ip) = target.parse::<IpAddr>() {
        return Ok(SocketAddr::new(ip, AIRPLAY_PORT));
    }
    let devices = discovery::discover(Duration::from_secs(3))?;
    let device = devices
        .iter()
        .find(|device| device.name == target)
        .or_else(|| {
            devices
                .iter()
                .find(|device| device.name.to_lowercase() == target.to_lowercase())
        });
    let Some(device) = device else {
        let names: Vec<&str> = devices.iter().map(|device| device.name.as_str()).collect();
        return Err(format!(
            "没有找到名为 `{target}` 的设备。找到的有：{}",
            if names.is_empty() {
                "（无）".to_string()
            } else {
                names.join("、")
            }
        )
        .into());
    };
    let ip = device
        .address()
        .ok_or_else(|| format!("`{}` 没有广播任何地址", device.name))?;
    Ok(SocketAddr::new(ip, device.port))
}

/// 没有指定音箱时替用户挑一台：局域网里恰好只有一台能用的，就是它。
/// "能用"指支持免密码的 transient 配对。挑不出来时，错误信息里说明看到了什么。
pub fn pick_device(devices: &[Device]) -> Result<&Device, String> {
    let names = |list: &[&Device]| -> String {
        list.iter()
            .map(|device| device.name.as_str())
            .collect::<Vec<_>>()
            .join("、")
    };
    let usable: Vec<&Device> = devices
        .iter()
        .filter(|device| device.supports_transient_pairing())
        .collect();
    match usable.as_slice() {
        [only] => Ok(only),
        [] if devices.is_empty() => Err("局域网里没有找到 AirPlay 设备".into()),
        [] => Err(format!(
            "找到了 AirPlay 设备，但都不支持免密码配对：{}",
            names(&devices.iter().collect::<Vec<_>>())
        )),
        several => Err(format!(
            "找到 {} 台可用的设备，请用 --to 指定一台：{}",
            several.len(),
            names(several)
        )),
    }
}

/// 带了 `--wire-log` 时，返回一个把明文打印到标准错误的日志出口。
pub fn wire_log(args: &[String]) -> Option<WireLog> {
    flag(args, "--wire-log").then(|| Arc::new(|text: &str| eprintln!("{text}")) as WireLog)
}

#[cfg(test)]
mod tests {
    use loopcast_airplay::proto::features::Features;

    use super::*;

    fn device(name: &str, usable: bool) -> Device {
        Device {
            name: name.into(),
            id: String::new(),
            model: String::new(),
            os_version: String::new(),
            port: 7000,
            addresses: Vec::new(),
            features_text: String::new(),
            features: usable.then_some(Features(1 << Features::TRANSIENT_PAIRING)),
        }
    }

    #[test]
    fn the_only_usable_device_is_picked_automatically() {
        let devices = [device("电视", false), device("卧室", true)];
        assert_eq!(pick_device(&devices).unwrap().name, "卧室");
    }

    #[test]
    fn with_no_obvious_choice_the_error_says_what_was_seen() {
        assert!(pick_device(&[]).unwrap_err().contains("没有找到"));

        let unusable = pick_device(&[device("电视", false)]).unwrap_err();
        assert!(unusable.contains("电视") && unusable.contains("不支持"));

        let several = pick_device(&[device("卧室", true), device("客厅", true)]).unwrap_err();
        assert!(several.contains("--to") && several.contains("卧室") && several.contains("客厅"));
    }
}
