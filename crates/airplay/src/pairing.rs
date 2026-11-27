//! transient 配对：让音箱接受我们，并协商出加密控制通道的密钥。
//!
//! 这是 HomeKit pair-setup 的简化版：只走前四条消息（M1–M4），用固定的 PIN 做
//! SRP 握手，不交换长期密钥，也不做 pair-verify。握手得到的 SRP 会话密钥就是
//! 之后所有通道密钥的来源。
//!
//! 流程（与 pyatv 一致，simonaircast 已在这台 HomePod mini 27.2.1 上跑通）：
//!
//! 1. `POST /pair-pin-start`，空正文。
//! 2. `POST /pair-setup`，M1：我们要求用 transient 方式。
//!    回 M2：音箱的盐和 SRP 公钥。
//! 3. `POST /pair-setup`，M3：我们的 SRP 公钥和证明。
//!    回 M4：音箱的证明。
//! 4. 核对音箱的证明，派生控制通道密钥，连接切换到加密。

use loopcast_crypto::srp;
use loopcast_proto::rtsp::{Protocol, Request};
use loopcast_proto::tlv8::{self, tag};

use crate::control::Connection;
use crate::{Error, Result};

/// transient 配对用的固定 PIN。
const PIN: &str = "3939";
/// M1 里 Flags 的取值，表示 transient。
const FLAG_TRANSIENT: u8 = 0x10;
/// 配对请求用的 User-Agent（与 pyatv 相同）。
const USER_AGENT_PAIRING: &str = "AirPlay/320.20";

/// 在一条刚建立的连接上完成 transient 配对，并把连接切换到加密。
/// 返回 64 字节的共享密钥，之后的事件通道等密钥也从它派生。
pub fn pair_transient(connection: &mut Connection) -> Result<[u8; 64]> {
    connection.request_ok(pairing_request("/pair-pin-start", Vec::new()))?;

    // M1 → M2
    let m1 = tlv8::encode(&[
        (tag::METHOD, &[0]),
        (tag::STATE, &[1]),
        (tag::FLAGS, &[FLAG_TRANSIENT]),
    ]);
    let m2 = exchange(connection, m1, 2)?;
    let salt = field(&m2, tag::SALT, "盐")?;
    let server_public = field(&m2, tag::PUBLIC_KEY, "SRP 公钥")?;

    let secret: [u8; 32] = loopcast_crypto::random().map_err(Error::Pairing)?;
    let client = srp::Client::new(&secret);
    let session = client
        .process(PIN, salt, server_public)
        .map_err(|error| Error::Pairing(error.to_string()))?;

    // M3 → M4
    let public = client.public_key();
    let m3 = tlv8::encode(&[
        (tag::STATE, &[3]),
        (tag::PUBLIC_KEY, &public),
        (tag::PROOF, &session.client_proof),
    ]);
    let m4 = exchange(connection, m3, 4)?;
    if !session.verify_server(field(&m4, tag::PROOF, "证明")?) {
        return Err(Error::Pairing(
            "音箱返回的 SRP 证明对不上，双方算出的密钥不同".into(),
        ));
    }

    let (write_key, read_key) = loopcast_crypto::control_keys(&session.key);
    connection.enable_encryption(&write_key, &read_key);
    Ok(session.key)
}

fn pairing_request(path: &str, body: Vec<u8>) -> Request {
    let request = Request::new("POST", path, Protocol::Http11)
        .header("User-Agent", USER_AGENT_PAIRING)
        .header("Connection", "keep-alive")
        .header("X-Apple-HKP", 4);
    if body.is_empty() {
        request.header("Content-Type", "application/octet-stream")
    } else {
        request.body("application/octet-stream", body)
    }
}

/// 发一条 pair-setup 消息，检查回来的是预期的那一步。
fn exchange(connection: &mut Connection, body: Vec<u8>, expected: u8) -> Result<tlv8::Items> {
    let response = connection.request_ok(pairing_request("/pair-setup", body))?;
    let items = tlv8::decode(&response.body)?;
    if let Some(code) = items.get(tag::ERROR) {
        return Err(Error::Pairing(format!(
            "音箱在 M{expected} 返回错误：{}",
            describe_error(code)
        )));
    }
    match items.byte(tag::STATE) {
        Some(state) if state == expected => Ok(items),
        other => Err(Error::Pairing(format!(
            "期待 M{expected}，音箱回的 State 是 {other:?}"
        ))),
    }
}

fn field<'a>(items: &'a tlv8::Items, tag: u8, name: &str) -> Result<&'a [u8]> {
    items
        .get(tag)
        .ok_or_else(|| Error::Pairing(format!("音箱的回复里缺少{name}（TLV 类型 {tag:#04x}）")))
}

/// 错误码的含义按 HomeKit 配件协议规范，未在真机上逐个验证。
fn describe_error(code: &[u8]) -> String {
    let meaning = match code {
        [1] => "未知错误",
        [2] => "认证失败（PIN 或证明不对）",
        [3] => "尝试过于频繁，需要等待",
        [4] => "已达到配对数量上限",
        [5] => "失败次数过多",
        [6] => "当前不接受配对",
        [7] => "正忙，稍后再试",
        _ => "未知的错误码",
    };
    format!("{meaning}（代码 {code:?}）")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_start_has_no_body_or_length() {
        let wire = pairing_request("/pair-pin-start", Vec::new()).encode();
        assert_eq!(
            wire,
            b"POST /pair-pin-start HTTP/1.1\r\nUser-Agent: AirPlay/320.20\r\n\
              Connection: keep-alive\r\nX-Apple-HKP: 4\r\n\
              Content-Type: application/octet-stream\r\n\r\n"
        );
    }

    #[test]
    fn pair_setup_carries_the_tlv() {
        let wire = pairing_request("/pair-setup", vec![0, 1, 0]).encode();
        let text = String::from_utf8_lossy(&wire);
        assert!(text.starts_with("POST /pair-setup HTTP/1.1\r\n"));
        assert!(text.contains("\r\nContent-Length: 3\r\n\r\n"));
        assert!(wire.ends_with(&[0, 1, 0]));
    }

    #[test]
    fn error_codes_are_described() {
        assert!(describe_error(&[2]).contains("认证失败"));
        assert!(describe_error(&[9]).contains("未知的错误码"));
    }
}
