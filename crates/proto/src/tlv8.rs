//! 配对消息用的 TLV8 编码。
//!
//! 每一项是 `类型（1 字节）| 长度（1 字节）| 值`。值超过 255 字节时拆成连续的
//! 几项，类型相同，除最后一项外长度都是 255；解码时再拼回去。

/// 配对消息里用到的类型号。
pub mod tag {
    pub const METHOD: u8 = 0x00;
    pub const SALT: u8 = 0x02;
    pub const PUBLIC_KEY: u8 = 0x03;
    pub const PROOF: u8 = 0x04;
    /// 握手进行到第几条消息（M1 = 1，M2 = 2 ……）。
    pub const STATE: u8 = 0x06;
    pub const ERROR: u8 = 0x07;
    pub const FLAGS: u8 = 0x13;
}

/// 数据在某一项中间断掉了。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Truncated;

impl std::fmt::Display for Truncated {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TLV8 数据不完整")
    }
}

impl std::error::Error for Truncated {}

/// 按给定顺序编码。
pub fn encode(items: &[(u8, &[u8])]) -> Vec<u8> {
    let mut out = Vec::new();
    for &(tag, value) in items {
        if value.is_empty() {
            out.extend_from_slice(&[tag, 0]);
            continue;
        }
        for chunk in value.chunks(255) {
            out.push(tag);
            out.push(chunk.len() as u8);
            out.extend_from_slice(chunk);
        }
    }
    out
}

/// 解码后的各项，保持原有顺序。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Items(Vec<(u8, Vec<u8>)>);

impl Items {
    /// 第一个类型为 `tag` 的值。
    pub fn get(&self, tag: u8) -> Option<&[u8]> {
        self.0
            .iter()
            .find(|(t, _)| *t == tag)
            .map(|(_, value)| value.as_slice())
    }

    /// 值恰好是一个字节时取出它（State、Error 都是这种）。
    pub fn byte(&self, tag: u8) -> Option<u8> {
        match self.get(tag) {
            Some([byte]) => Some(*byte),
            _ => None,
        }
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

/// 解码，并把被拆开的长值拼回去。
pub fn decode(mut data: &[u8]) -> Result<Items, Truncated> {
    let mut items: Vec<(u8, Vec<u8>)> = Vec::new();
    // 上一项是否是一个"满 255 字节"的分片：只有这时同类型的下一项才算续片。
    let mut previous_full = false;
    while !data.is_empty() {
        let [tag, len, rest @ ..] = data else {
            return Err(Truncated);
        };
        let len = usize::from(*len);
        if rest.len() < len {
            return Err(Truncated);
        }
        let (value, remaining) = rest.split_at(len);
        match items.last_mut() {
            Some((last_tag, last_value)) if previous_full && last_tag == tag => {
                last_value.extend_from_slice(value);
            }
            _ => items.push((*tag, value.to_vec())),
        }
        previous_full = len == 255;
        data = remaining;
    }
    Ok(Items(items))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_m1() {
        let m1 = encode(&[
            (tag::METHOD, &[0]),
            (tag::STATE, &[1]),
            (tag::FLAGS, &[0x10]),
        ]);
        assert_eq!(m1, [0x00, 1, 0, 0x06, 1, 1, 0x13, 1, 0x10]);
    }

    #[test]
    fn splits_and_rejoins_long_values() {
        let key: Vec<u8> = (0..384u32).map(|i| (i % 251) as u8).collect();
        let wire = encode(&[(tag::STATE, &[3]), (tag::PUBLIC_KEY, &key)]);
        // 3 字节的 State，加上 255 + 129 两个分片各带 2 字节头。
        assert_eq!(wire.len(), 3 + 2 + 255 + 2 + 129);
        assert_eq!(wire[3..5], [tag::PUBLIC_KEY, 255]);
        assert_eq!(wire[5 + 255..5 + 255 + 2], [tag::PUBLIC_KEY, 129]);

        let items = decode(&wire).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items.byte(tag::STATE), Some(3));
        assert_eq!(items.get(tag::PUBLIC_KEY), Some(key.as_slice()));
    }

    #[test]
    fn exact_multiple_of_255_round_trips() {
        let value = vec![7u8; 510];
        let items = decode(&encode(&[(tag::PROOF, &value)])).unwrap();
        assert_eq!(items.get(tag::PROOF), Some(value.as_slice()));
    }

    #[test]
    fn same_tag_after_a_short_item_is_a_new_item() {
        let items = decode(&[0x01, 1, 0xAA, 0x01, 1, 0xBB]).unwrap();
        assert_eq!(items.len(), 2);
        assert_eq!(items.get(0x01), Some(&[0xAA][..]));
    }

    #[test]
    fn empty_value_and_missing_tag() {
        let items = decode(&encode(&[(tag::ERROR, &[])])).unwrap();
        assert_eq!(items.get(tag::ERROR), Some(&[][..]));
        assert_eq!(items.byte(tag::ERROR), None);
        assert_eq!(items.get(tag::SALT), None);
        assert!(decode(&[]).unwrap().is_empty());
    }

    #[test]
    fn truncated_input_is_an_error() {
        assert_eq!(decode(&[0x06]), Err(Truncated));
        assert_eq!(decode(&[0x06, 2, 1]), Err(Truncated));
    }
}
