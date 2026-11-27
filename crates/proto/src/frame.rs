//! 配对之后控制通道（以及事件通道）上的加密分帧。
//!
//! 明文每 1024 字节切成一帧，每帧在线路上是
//! `长度（2 字节小端）| 密文 | 认证标签（16 字节）`。
//! 加密用 ChaCha20-Poly1305：nonce 是 4 个零字节加 8 字节小端的帧计数器，
//! 收、发两个方向各自从 0 开始计数；附加认证数据就是那 2 个长度字节。
//!
//! 这里只管切帧、计数和拼包，真正的加解密通过 [`Aead`] 交给外面，
//! 这样分帧逻辑不依赖任何密码学库，可以单独测试。

/// 每帧最多承载的明文字节数。
pub const MAX_FRAME_PLAIN: usize = 1024;
/// 认证标签长度。
pub const TAG_LEN: usize = 16;
/// 还没凑成完整一帧的数据最多缓存这么多，防止对端一直不发完。
const MAX_PENDING: usize = 4 * 1024 * 1024;

/// 带附加数据的认证加密。
pub trait Aead {
    /// 返回 `密文 | 标签`，比明文长 [`TAG_LEN`] 字节。
    fn seal(&self, nonce: &[u8; 12], aad: &[u8], plain: &[u8]) -> Vec<u8>;
    /// 输入 `密文 | 标签`；校验不通过时返回 `None`。
    fn open(&self, nonce: &[u8; 12], aad: &[u8], sealed: &[u8]) -> Option<Vec<u8>>;
}

/// 计数器对应的 nonce：4 个零字节 + 8 字节小端计数。
pub fn counter_nonce(counter: u64) -> [u8; 12] {
    let mut nonce = [0u8; 12];
    nonce[4..].copy_from_slice(&counter.to_le_bytes());
    nonce
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameError {
    /// 标签校验失败：密钥不对、计数器错位，或数据被改动。
    BadTag,
    /// 对端发来的未完成数据超过上限。
    TooLarge,
}

impl std::fmt::Display for FrameError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            FrameError::BadTag => "加密帧校验失败",
            FrameError::TooLarge => "加密帧缓冲超过上限",
        })
    }
}

impl std::error::Error for FrameError {}

/// 发送方向：把明文切帧加密。
pub struct FrameWriter<C> {
    cipher: C,
    counter: u64,
}

impl<C: Aead> FrameWriter<C> {
    pub fn new(cipher: C) -> Self {
        Self { cipher, counter: 0 }
    }

    /// 下一帧将使用的计数值。
    pub fn counter(&self) -> u64 {
        self.counter
    }

    pub fn seal(&mut self, plain: &[u8]) -> Vec<u8> {
        let frames = plain.len().div_ceil(MAX_FRAME_PLAIN);
        let mut out = Vec::with_capacity(plain.len() + frames * (2 + TAG_LEN));
        for chunk in plain.chunks(MAX_FRAME_PLAIN) {
            let len = (chunk.len() as u16).to_le_bytes();
            out.extend_from_slice(&len);
            out.extend(self.cipher.seal(&counter_nonce(self.counter), &len, chunk));
            self.counter += 1;
        }
        out
    }
}

/// 接收方向：喂入收到的字节，吐出已经完整的帧里的明文。
pub struct FrameReader<C> {
    cipher: C,
    counter: u64,
    pending: Vec<u8>,
}

impl<C: Aead> FrameReader<C> {
    pub fn new(cipher: C) -> Self {
        Self {
            cipher,
            counter: 0,
            pending: Vec::new(),
        }
    }

    /// TCP 可能把一帧拆成几次送达，也可能一次送来好几帧。不完整的部分留到下次。
    pub fn feed(&mut self, data: &[u8]) -> Result<Vec<u8>, FrameError> {
        if data.len() > MAX_PENDING.saturating_sub(self.pending.len()) {
            return Err(FrameError::TooLarge);
        }
        self.pending.extend_from_slice(data);

        let mut plain = Vec::new();
        let mut used = 0;
        while let Some(&[lo, hi]) = self.pending.get(used..used + 2) {
            let len = usize::from(u16::from_le_bytes([lo, hi]));
            let end = used + 2 + len + TAG_LEN;
            if self.pending.len() < end {
                break;
            }
            let opened = self
                .cipher
                .open(
                    &counter_nonce(self.counter),
                    &[lo, hi],
                    &self.pending[used + 2..end],
                )
                .ok_or(FrameError::BadTag)?;
            plain.extend(opened);
            self.counter += 1;
            used = end;
        }
        self.pending.drain(..used);
        Ok(plain)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试用的假加密：密文是明文逐字节异或 0x5A，
    /// 标签记下 nonce、附加数据和明文长度，足以发现计数器或附加数据用错。
    struct Fake;

    impl Fake {
        fn tag(nonce: &[u8; 12], aad: &[u8], len: usize) -> [u8; TAG_LEN] {
            let mut tag = [0u8; TAG_LEN];
            tag[..12].copy_from_slice(nonce);
            tag[12] = aad[0];
            tag[13] = aad[1];
            tag[14..].copy_from_slice(&(len as u16).to_be_bytes());
            tag
        }
    }

    impl Aead for Fake {
        fn seal(&self, nonce: &[u8; 12], aad: &[u8], plain: &[u8]) -> Vec<u8> {
            let mut out: Vec<u8> = plain.iter().map(|b| b ^ 0x5A).collect();
            out.extend_from_slice(&Self::tag(nonce, aad, plain.len()));
            out
        }

        fn open(&self, nonce: &[u8; 12], aad: &[u8], sealed: &[u8]) -> Option<Vec<u8>> {
            let (body, tag) = sealed.split_at(sealed.len().checked_sub(TAG_LEN)?);
            (tag == Self::tag(nonce, aad, body.len()))
                .then(|| body.iter().map(|b| b ^ 0x5A).collect())
        }
    }

    #[test]
    fn nonce_layout() {
        assert_eq!(counter_nonce(0), [0; 12]);
        assert_eq!(
            counter_nonce(0x0102_0304_0506_0708),
            [0, 0, 0, 0, 8, 7, 6, 5, 4, 3, 2, 1]
        );
    }

    #[test]
    fn short_message_is_one_frame() {
        let mut writer = FrameWriter::new(Fake);
        let wire = writer.seal(b"hello");
        assert_eq!(wire.len(), 2 + 5 + TAG_LEN);
        assert_eq!(wire[..2], [5, 0]);
        // 标签里记着：nonce 全零（计数 0），附加数据是长度字节 05 00。
        assert_eq!(wire[7..19], [0; 12]);
        assert_eq!(wire[19..21], [5, 0]);
        assert_eq!(writer.counter(), 1);
    }

    #[test]
    fn long_message_is_split_at_1024_with_rising_counters() {
        let plain: Vec<u8> = (0..2500u32).map(|i| (i % 251) as u8).collect();
        let mut writer = FrameWriter::new(Fake);
        let wire = writer.seal(&plain);
        assert_eq!(wire.len(), 2500 + 3 * (2 + TAG_LEN));
        assert_eq!(writer.counter(), 3);
        assert_eq!(wire[..2], 1024u16.to_le_bytes());
        let second = 2 + 1024 + TAG_LEN;
        assert_eq!(wire[second..second + 2], 1024u16.to_le_bytes());
        let third = 2 * second;
        assert_eq!(wire[third..third + 2], 452u16.to_le_bytes());
        // 第三帧标签里的 nonce 应该是计数 2。
        let tag = &wire[wire.len() - TAG_LEN..];
        assert_eq!(tag[..12], counter_nonce(2));

        let mut reader = FrameReader::new(Fake);
        assert_eq!(reader.feed(&wire).unwrap(), plain);
    }

    #[test]
    fn reader_handles_bytes_arriving_in_pieces() {
        let mut writer = FrameWriter::new(Fake);
        let mut wire = writer.seal(b"first message");
        wire.extend(writer.seal(b"second"));

        let mut reader = FrameReader::new(Fake);
        let mut plain = Vec::new();
        for piece in wire.chunks(3) {
            plain.extend(reader.feed(piece).unwrap());
        }
        assert_eq!(plain, b"first messagesecond");
    }

    #[test]
    fn reader_keeps_its_own_counter() {
        let mut writer = FrameWriter::new(Fake);
        let first = writer.seal(b"one");
        let second = writer.seal(b"two");

        // 跳过第一帧直接喂第二帧：计数器对不上，必须失败。
        let mut reader = FrameReader::new(Fake);
        assert_eq!(reader.feed(&second), Err(FrameError::BadTag));

        let mut reader = FrameReader::new(Fake);
        assert_eq!(reader.feed(&first).unwrap(), b"one");
        assert_eq!(reader.feed(&second).unwrap(), b"two");
    }

    #[test]
    fn tampered_frame_is_rejected() {
        let mut wire = FrameWriter::new(Fake).seal(b"hello");
        let last = wire.len() - 1;
        wire[last] ^= 1;
        assert_eq!(FrameReader::new(Fake).feed(&wire), Err(FrameError::BadTag));
    }

    #[test]
    fn empty_input_yields_nothing() {
        assert!(FrameWriter::new(Fake).seal(b"").is_empty());
        assert!(FrameReader::new(Fake).feed(b"").unwrap().is_empty());
    }
}
