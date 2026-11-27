//! 配对用到的密码学。
//!
//! 原语（SHA-512、HKDF、ChaCha20-Poly1305、大数运算、系统随机数）全部来自成熟的库，
//! 这里只做两件事：把它们包成本项目需要的几个函数，以及实现 SRP 的协议流程（[`srp`]）。
//!
//! 这个 crate 依赖外部库。无依赖、能离线自测的部分都在 `loopcast-proto`。

pub mod srp;

#[cfg(test)]
mod vectors;

use chacha20poly1305::aead::{Aead as _, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use hkdf::Hkdf;
use loopcast_proto::frame::Aead;
use sha2::{Digest, Sha512};

/// 把几段数据依次喂进 SHA-512。
pub fn sha512(parts: &[&[u8]]) -> [u8; 64] {
    let mut hasher = Sha512::new();
    for part in parts {
        hasher.update(part);
    }
    hasher.finalize().into()
}

/// HKDF-SHA-512，输出 32 字节。AirPlay 的所有会话密钥都这样从共享密钥派生。
pub fn hkdf_sha512(salt: &str, info: &str, secret: &[u8]) -> [u8; 32] {
    let mut key = [0u8; 32];
    Hkdf::<Sha512>::new(Some(salt.as_bytes()), secret)
        .expand(info.as_bytes(), &mut key)
        .expect("32 字节是合法的 HKDF-SHA-512 输出长度");
    key
}

/// 控制通道的一对密钥：`(我们发送用, 我们接收用)`。
pub fn control_keys(shared: &[u8; 64]) -> ([u8; 32], [u8; 32]) {
    (
        hkdf_sha512("Control-Salt", "Control-Write-Encryption-Key", shared),
        hkdf_sha512("Control-Salt", "Control-Read-Encryption-Key", shared),
    )
}

/// 事件通道的一对密钥：`(我们发送用, 我们接收用)`。
///
/// 事件通道上音箱是发请求的一方，所以密钥的名字是站在它的角度起的，
/// 和控制通道正好相反：我们用名为 Read 的那把加密，用名为 Write 的那把解密。
pub fn event_keys(shared: &[u8; 64]) -> ([u8; 32], [u8; 32]) {
    (
        hkdf_sha512("Events-Salt", "Events-Read-Encryption-Key", shared),
        hkdf_sha512("Events-Salt", "Events-Write-Encryption-Key", shared),
    )
}

/// 从操作系统取 `N` 个随机字节。
pub fn random<const N: usize>() -> Result<[u8; N], String> {
    let mut bytes = [0u8; N];
    getrandom::fill(&mut bytes).map_err(|error| format!("取系统随机数失败：{error}"))?;
    Ok(bytes)
}

/// ChaCha20-Poly1305，接到 `loopcast-proto` 的分帧代码上。
pub struct ChaCha {
    aead: ChaCha20Poly1305,
}

impl ChaCha {
    pub fn new(key: &[u8; 32]) -> Self {
        Self {
            aead: ChaCha20Poly1305::new(&(*key).into()),
        }
    }
}

impl Aead for ChaCha {
    fn seal(&self, nonce: &[u8; 12], aad: &[u8], plain: &[u8]) -> Vec<u8> {
        let nonce: Nonce = (*nonce).into();
        self.aead
            .encrypt(&nonce, Payload { msg: plain, aad })
            .expect("内存里的 ChaCha20-Poly1305 加密不会失败")
    }

    fn open(&self, nonce: &[u8; 12], aad: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
        let nonce: Nonce = (*nonce).into();
        self.aead.decrypt(&nonce, Payload { msg: sealed, aad }).ok()
    }
}

#[cfg(test)]
pub(crate) mod testutil {
    pub fn unhex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    }

    pub fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|byte| format!("{byte:02x}")).collect()
    }
}

#[cfg(test)]
mod tests {
    use loopcast_proto::frame::{FrameReader, FrameWriter};

    use super::testutil::{hex, unhex};
    use super::*;
    use crate::vectors::*;

    fn shared() -> [u8; 64] {
        unhex(SHARED).try_into().unwrap()
    }

    #[test]
    fn control_keys_match_reference() {
        let (write, read) = control_keys(&shared());
        assert_eq!(hex(&write), CONTROL_WRITE_KEY);
        assert_eq!(hex(&read), CONTROL_READ_KEY);
    }

    #[test]
    fn event_keys_match_reference_and_differ_from_control_keys() {
        let (write, read) = event_keys(&shared());
        assert_eq!(hex(&write), EVENTS_OUR_WRITE_KEY);
        assert_eq!(hex(&read), EVENTS_OUR_READ_KEY);
        let (control_write, control_read) = control_keys(&shared());
        assert_ne!(write, control_write);
        assert_ne!(read, control_read);
    }

    #[test]
    fn framing_matches_reference() {
        let (write, _) = control_keys(&shared());
        let mut writer = FrameWriter::new(ChaCha::new(&write));

        let first = writer.seal(&unhex(FRAME_1_PLAIN));
        assert_eq!(hex(&first), FRAME_1_SEALED);

        // 第二条消息跨两帧，接着用计数器 1 和 2。
        let message: Vec<u8> = (0..1500u32).map(|i| ((i * 7) % 251) as u8).collect();
        let second = writer.seal(&message);
        assert_eq!(second.len(), FRAME_2_SEALED_LEN);
        assert_eq!(hex(&sha512(&[&second])), FRAME_2_SEALED_SHA512);

        let mut reader = FrameReader::new(ChaCha::new(&write));
        assert_eq!(reader.feed(&first).unwrap(), unhex(FRAME_1_PLAIN));
        assert_eq!(reader.feed(&second).unwrap(), message);
    }

    #[test]
    fn audio_packets_match_reference() {
        use loopcast_proto::rtp::{AudioSealer, audio_header, pcm_payload};

        let key: [u8; 32] = unhex(AUDIO_KEY).try_into().unwrap();
        let payload = pcm_payload(&[0, 1, -1, 32767, -32768, 1000, -1000, 12345]);
        assert_eq!(hex(&payload), AUDIO_PAYLOAD);

        // 序号从 0xFFFF 回绕到 0，RTP 时间戳每包加 352，计数器 0、1。
        let mut sealer = AudioSealer::new(ChaCha::new(&key));
        let first = sealer.seal(&audio_header(true, 0xFFFF, 11_025, 0xDEAD_BEEF), &payload);
        let second = sealer.seal(&audio_header(false, 0, 11_377, 0xDEAD_BEEF), &payload);
        assert_eq!(hex(&first), AUDIO_PACKET_0);
        assert_eq!(hex(&second), AUDIO_PACKET_1);
    }

    #[test]
    fn wrong_key_or_tampering_is_rejected() {
        let (write, read) = control_keys(&shared());
        let sealed = FrameWriter::new(ChaCha::new(&write)).seal(b"hello");

        assert!(FrameReader::new(ChaCha::new(&read)).feed(&sealed).is_err());

        let mut tampered = sealed.clone();
        tampered[3] ^= 1;
        assert!(
            FrameReader::new(ChaCha::new(&write))
                .feed(&tampered)
                .is_err()
        );

        assert_eq!(
            FrameReader::new(ChaCha::new(&write)).feed(&sealed).unwrap(),
            b"hello"
        );
    }

    #[test]
    fn random_bytes_differ() {
        let a: [u8; 32] = random().unwrap();
        let b: [u8; 32] = random().unwrap();
        assert_ne!(a, b);
    }
}
