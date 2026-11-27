//! 苹果的二进制属性列表（binary plist，`bplist00`）读取。
//!
//! AirPlay 2 控制消息的正文几乎都是这种格式，比如 `GET /info` 的回复和 SETUP 的请求。
//! [`parse`] 读，[`to_bytes`] 写。
//!
//! 文件结构：8 字节的 `bplist00`，一串对象，一张偏移表（第 i 项是第 i 个对象的
//! 起始位置），最后 32 字节的尾部说明偏移表在哪、有多少对象、根对象是哪个。
//! 每个对象的第一个字节高 4 位是类型，低 4 位是长度或子类型；长度为 15 时，
//! 真实长度紧跟在后面，用一个整数对象表示。

use std::fmt;

/// 嵌套层数上限，同时防住对象互相引用成环。
const MAX_DEPTH: usize = 32;
/// 一次解析最多访问这么多个对象，防住"小文件展开成巨量数据"。
const MAX_VISITS: usize = 100_000;

#[derive(Debug, Clone, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int(i64),
    Real(f64),
    /// 自 2001-01-01 起的秒数。
    Date(f64),
    Data(Vec<u8>),
    String(String),
    Uid(u64),
    Array(Vec<Value>),
    /// 保持文件里的顺序。
    Dict(Vec<(String, Value)>),
}

impl Value {
    /// 用一组键值对构造字典，顺序保持不变。
    pub fn dict<const N: usize>(entries: [(&str, Value); N]) -> Value {
        Value::Dict(
            entries
                .into_iter()
                .map(|(key, value)| (key.to_string(), value))
                .collect(),
        )
    }

    /// 字典里按键取值；不是字典或没有这个键时返回 `None`。
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Dict(entries) => entries
                .iter()
                .find(|(name, _)| name == key)
                .map(|(_, value)| value),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::String(text) => Some(text),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(number) => Some(*number),
            _ => None,
        }
    }

    /// 实数原样返回，整数也转成实数（有的字段两种写法都出现过）。
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Real(number) => Some(*number),
            Value::Int(number) => Some(*number as f64),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(flag) => Some(*flag),
            _ => None,
        }
    }

    pub fn as_data(&self) -> Option<&[u8]> {
        match self {
            Value::Data(bytes) => Some(bytes),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&[Value]> {
        match self {
            Value::Array(items) => Some(items),
            _ => None,
        }
    }

    fn write(&self, f: &mut fmt::Formatter<'_>, indent: usize) -> fmt::Result {
        let pad = "  ".repeat(indent + 1);
        match self {
            Value::Null => f.write_str("null"),
            Value::Bool(flag) => write!(f, "{flag}"),
            Value::Int(number) => write!(f, "{number}"),
            Value::Real(number) => write!(f, "{number:?}"),
            Value::Date(seconds) => write!(f, "date({seconds:?})"),
            Value::Uid(id) => write!(f, "uid({id})"),
            Value::String(text) => write!(f, "{text:?}"),
            Value::Data(bytes) => {
                write!(f, "<{} 字节 ", bytes.len())?;
                for byte in bytes.iter().take(24) {
                    write!(f, "{byte:02x}")?;
                }
                f.write_str(if bytes.len() > 24 { "…>" } else { ">" })
            }
            Value::Array(items) if items.is_empty() => f.write_str("[]"),
            // 全是简单值的数组排成一行，日志里省地方。
            Value::Array(items)
                if items
                    .iter()
                    .all(|item| !matches!(item, Value::Array(_) | Value::Dict(_))) =>
            {
                f.write_str("[")?;
                for (index, item) in items.iter().enumerate() {
                    if index > 0 {
                        f.write_str(", ")?;
                    }
                    item.write(f, indent)?;
                }
                f.write_str("]")
            }
            Value::Array(items) => {
                f.write_str("[\n")?;
                for item in items {
                    f.write_str(&pad)?;
                    item.write(f, indent + 1)?;
                    f.write_str("\n")?;
                }
                write!(f, "{}]", "  ".repeat(indent))
            }
            Value::Dict(entries) if entries.is_empty() => f.write_str("{}"),
            Value::Dict(entries) => {
                f.write_str("{\n")?;
                for (key, value) in entries {
                    write!(f, "{pad}{key}: ")?;
                    value.write(f, indent + 1)?;
                    f.write_str("\n")?;
                }
                write!(f, "{}}}", "  ".repeat(indent))
            }
        }
    }
}

impl From<&str> for Value {
    fn from(text: &str) -> Self {
        Value::String(text.to_string())
    }
}

impl From<String> for Value {
    fn from(text: String) -> Self {
        Value::String(text)
    }
}

impl From<bool> for Value {
    fn from(flag: bool) -> Self {
        Value::Bool(flag)
    }
}

impl From<i64> for Value {
    fn from(number: i64) -> Self {
        Value::Int(number)
    }
}

impl From<i32> for Value {
    fn from(number: i32) -> Self {
        Value::Int(number.into())
    }
}

impl From<u32> for Value {
    fn from(number: u32) -> Self {
        Value::Int(number.into())
    }
}

impl From<u16> for Value {
    fn from(number: u16) -> Self {
        Value::Int(number.into())
    }
}

impl From<f64> for Value {
    fn from(number: f64) -> Self {
        Value::Real(number)
    }
}

impl From<Vec<u8>> for Value {
    fn from(bytes: Vec<u8>) -> Self {
        Value::Data(bytes)
    }
}

impl From<Vec<Value>> for Value {
    fn from(items: Vec<Value>) -> Self {
        Value::Array(items)
    }
}

/// 多行缩进的可读形式，用在明文日志里。
impl fmt::Display for Value {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.write(f, 0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// 开头不是 `bplist00`，或者短得连尾部都放不下。
    NotBplist,
    /// 某个偏移或长度指到了数据之外。
    OutOfBounds,
    /// 不认识的对象类型字节。
    UnknownObject(u8),
    /// 字典的键不是字符串。
    KeyNotString,
    /// 嵌套太深，或对象互相引用成环。
    TooDeep,
    /// 对象总数超过上限。
    TooManyObjects,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::NotBplist => f.write_str("不是二进制 plist"),
            Error::OutOfBounds => f.write_str("plist 里的偏移或长度越界"),
            Error::UnknownObject(marker) => write!(f, "plist 里有不认识的对象类型 {marker:#04x}"),
            Error::KeyNotString => f.write_str("plist 字典的键不是字符串"),
            Error::TooDeep => f.write_str("plist 嵌套过深"),
            Error::TooManyObjects => f.write_str("plist 对象过多"),
        }
    }
}

impl std::error::Error for Error {}

/// 解析一个完整的二进制 plist，返回根对象。
pub fn parse(data: &[u8]) -> Result<Value, Error> {
    const TRAILER: usize = 32;
    if data.len() < 8 + TRAILER || &data[..8] != b"bplist00" {
        return Err(Error::NotBplist);
    }
    let trailer = &data[data.len() - TRAILER..];
    let offset_size = usize::from(trailer[6]);
    let ref_size = usize::from(trailer[7]);
    let object_count = be_usize(&trailer[8..16])?;
    let root = be_usize(&trailer[16..24])?;
    let table_start = be_usize(&trailer[24..32])?;
    if !(1..=8).contains(&offset_size) || !(1..=8).contains(&ref_size) {
        return Err(Error::OutOfBounds);
    }

    let body = &data[..data.len() - TRAILER];
    let table_len = object_count
        .checked_mul(offset_size)
        .ok_or(Error::OutOfBounds)?;
    let table = slice(body, table_start, table_len)?;
    let offsets = table
        .chunks(offset_size)
        .map(be_usize)
        .collect::<Result<Vec<usize>, Error>>()?;

    let mut reader = Reader {
        data: body,
        offsets,
        ref_size,
        visits: 0,
    };
    reader.object(root, 0)
}

/// 把一个值编码成二进制 plist。
///
/// 对象按"先自己、再子对象"的顺序排列，根对象是第 0 个。不做去重
/// （相同的字符串会各存一份），格式允许这样，文件只是稍大一点。
pub fn to_bytes(value: &Value) -> Vec<u8> {
    let mut nodes = Vec::new();
    flatten(value, &mut nodes);
    let ref_size = byte_width(nodes.len() as u64);

    let mut out = b"bplist00".to_vec();
    let mut offsets = Vec::with_capacity(nodes.len());
    for node in &nodes {
        offsets.push(out.len() as u64);
        encode_node(node, ref_size, &mut out);
    }

    let table_start = out.len() as u64;
    let offset_size = byte_width(table_start);
    for offset in &offsets {
        push_be(&mut out, *offset, offset_size);
    }

    out.extend_from_slice(&[0, 0, 0, 0, 0, 0, offset_size as u8, ref_size as u8]);
    out.extend_from_slice(&(nodes.len() as u64).to_be_bytes());
    out.extend_from_slice(&0u64.to_be_bytes());
    out.extend_from_slice(&table_start.to_be_bytes());
    out
}

/// 写入时的一个对象。容器里存的是子对象的编号。
enum Node<'a> {
    Leaf(&'a Value),
    Key(&'a str),
    Array(Vec<usize>),
    Dict(Vec<usize>, Vec<usize>),
}

/// 把值展开成对象列表，返回它自己的编号。
fn flatten<'a>(value: &'a Value, nodes: &mut Vec<Node<'a>>) -> usize {
    let index = nodes.len();
    match value {
        Value::Array(items) => {
            nodes.push(Node::Array(Vec::new()));
            let refs = items.iter().map(|item| flatten(item, nodes)).collect();
            nodes[index] = Node::Array(refs);
        }
        Value::Dict(entries) => {
            nodes.push(Node::Dict(Vec::new(), Vec::new()));
            let mut keys = Vec::with_capacity(entries.len());
            for (key, _) in entries {
                keys.push(nodes.len());
                nodes.push(Node::Key(key));
            }
            let values = entries
                .iter()
                .map(|(_, item)| flatten(item, nodes))
                .collect();
            nodes[index] = Node::Dict(keys, values);
        }
        leaf => nodes.push(Node::Leaf(leaf)),
    }
    index
}

fn encode_node(node: &Node<'_>, ref_size: usize, out: &mut Vec<u8>) {
    match node {
        Node::Key(text) => encode_string(text, out),
        Node::Array(refs) => {
            push_marker(out, 0xA, refs.len());
            for index in refs {
                push_be(out, *index as u64, ref_size);
            }
        }
        Node::Dict(keys, values) => {
            push_marker(out, 0xD, keys.len());
            for index in keys.iter().chain(values) {
                push_be(out, *index as u64, ref_size);
            }
        }
        Node::Leaf(value) => match value {
            Value::Null => out.push(0x00),
            Value::Bool(false) => out.push(0x08),
            Value::Bool(true) => out.push(0x09),
            Value::Int(number) => encode_int(*number, out),
            Value::Real(number) => {
                out.push(0x23);
                out.extend_from_slice(&number.to_be_bytes());
            }
            Value::Date(seconds) => {
                out.push(0x33);
                out.extend_from_slice(&seconds.to_be_bytes());
            }
            Value::Data(bytes) => {
                push_marker(out, 0x4, bytes.len());
                out.extend_from_slice(bytes);
            }
            Value::String(text) => encode_string(text, out),
            Value::Uid(id) => {
                let width = byte_width(*id);
                out.push(0x80 | (width as u8 - 1));
                push_be(out, *id, width);
            }
            // 容器在 flatten 里已经换成了 Node::Array / Node::Dict。
            Value::Array(_) | Value::Dict(_) => unreachable!("容器不会作为叶子出现"),
        },
    }
}

/// 纯 ASCII 的字符串按单字节存，其余按 UTF-16 大端存。
fn encode_string(text: &str, out: &mut Vec<u8>) {
    if text.is_ascii() {
        push_marker(out, 0x5, text.len());
        out.extend_from_slice(text.as_bytes());
    } else {
        let units: Vec<u16> = text.encode_utf16().collect();
        push_marker(out, 0x6, units.len());
        for unit in units {
            out.extend_from_slice(&unit.to_be_bytes());
        }
    }
}

/// 非负数用能装下的最短宽度（1、2、4、8 字节），负数一律 8 字节。
fn encode_int(number: i64, out: &mut Vec<u8>) {
    match u64::try_from(number) {
        Ok(unsigned) => {
            let width = byte_width(unsigned);
            out.push(0x10 | width.trailing_zeros() as u8);
            push_be(out, unsigned, width);
        }
        Err(_) => {
            out.push(0x13);
            out.extend_from_slice(&number.to_be_bytes());
        }
    }
}

/// 类型字节。长度不到 15 时直接放在低 4 位，否则低 4 位写 15，后面跟一个整数对象。
fn push_marker(out: &mut Vec<u8>, kind: u8, len: usize) {
    if len < 0x0F {
        out.push((kind << 4) | len as u8);
    } else {
        out.push((kind << 4) | 0x0F);
        encode_int(len as i64, out);
    }
}

/// 装下 `value` 需要的字节数，只取 1、2、4、8。
fn byte_width(value: u64) -> usize {
    match value {
        0..=0xFF => 1,
        0x100..=0xFFFF => 2,
        0x1_0000..=0xFFFF_FFFF => 4,
        _ => 8,
    }
}

fn push_be(out: &mut Vec<u8>, value: u64, width: usize) {
    out.extend_from_slice(&value.to_be_bytes()[8 - width..]);
}

struct Reader<'a> {
    data: &'a [u8],
    offsets: Vec<usize>,
    ref_size: usize,
    visits: usize,
}

impl Reader<'_> {
    fn object(&mut self, index: usize, depth: usize) -> Result<Value, Error> {
        if depth > MAX_DEPTH {
            return Err(Error::TooDeep);
        }
        self.visits += 1;
        if self.visits > MAX_VISITS {
            return Err(Error::TooManyObjects);
        }
        let start = *self.offsets.get(index).ok_or(Error::OutOfBounds)?;
        let marker = *self.data.get(start).ok_or(Error::OutOfBounds)?;
        let low = usize::from(marker & 0x0F);

        match marker >> 4 {
            0x0 => match marker {
                0x00 => Ok(Value::Null),
                0x08 => Ok(Value::Bool(false)),
                0x09 => Ok(Value::Bool(true)),
                other => Err(Error::UnknownObject(other)),
            },
            0x1 => Ok(Value::Int(self.int(start + 1, low)?)),
            0x2 | 0x3 => {
                let number = match low {
                    2 => {
                        let bytes: [u8; 4] = self.array(start + 1)?;
                        f64::from(f32::from_be_bytes(bytes))
                    }
                    3 => f64::from_be_bytes(self.array(start + 1)?),
                    _ => return Err(Error::UnknownObject(marker)),
                };
                Ok(if marker >> 4 == 0x2 {
                    Value::Real(number)
                } else {
                    Value::Date(number)
                })
            }
            0x4 => {
                let (len, at) = self.length(start, low)?;
                Ok(Value::Data(slice(self.data, at, len)?.to_vec()))
            }
            0x5 => {
                let (len, at) = self.length(start, low)?;
                let bytes = slice(self.data, at, len)?;
                Ok(Value::String(String::from_utf8_lossy(bytes).into_owned()))
            }
            0x6 => {
                // UTF-16 大端，长度按 16 位单元计。
                let (len, at) = self.length(start, low)?;
                let bytes = slice(self.data, at, len.checked_mul(2).ok_or(Error::OutOfBounds)?)?;
                let units: Vec<u16> = bytes
                    .chunks_exact(2)
                    .map(|pair| u16::from_be_bytes([pair[0], pair[1]]))
                    .collect();
                Ok(Value::String(String::from_utf16_lossy(&units)))
            }
            0x8 => {
                let bytes = slice(self.data, start + 1, low + 1)?;
                Ok(Value::Uid(be_usize(bytes)? as u64))
            }
            0xA => {
                let (len, at) = self.length(start, low)?;
                let refs = self.refs(at, len)?;
                let mut items = Vec::with_capacity(refs.len());
                for index in refs {
                    items.push(self.object(index, depth + 1)?);
                }
                Ok(Value::Array(items))
            }
            0xD => {
                // 先是全部键的引用，再是全部值的引用。
                let (len, at) = self.length(start, low)?;
                let keys = self.refs(at, len)?;
                let values_at = at + len * self.ref_size;
                let values = self.refs(values_at, len)?;
                let mut entries = Vec::with_capacity(len);
                for (key, value) in keys.into_iter().zip(values) {
                    let Value::String(key) = self.object(key, depth + 1)? else {
                        return Err(Error::KeyNotString);
                    };
                    entries.push((key, self.object(value, depth + 1)?));
                }
                Ok(Value::Dict(entries))
            }
            _ => Err(Error::UnknownObject(marker)),
        }
    }

    /// 读 `2^power` 字节的大端整数。1、2、4 字节按无符号，8 字节按有符号，
    /// 16 字节只取低 8 字节。
    fn int(&self, at: usize, power: usize) -> Result<i64, Error> {
        if power > 4 {
            return Err(Error::OutOfBounds);
        }
        let bytes = slice(self.data, at, 1 << power)?;
        let tail = &bytes[bytes.len().saturating_sub(8)..];
        let mut wide = [0u8; 8];
        wide[8 - tail.len()..].copy_from_slice(tail);
        Ok(i64::from_be_bytes(wide))
    }

    /// 对象的长度和内容起始位置。低 4 位是 15 时，长度写在后面的整数对象里。
    fn length(&self, start: usize, low: usize) -> Result<(usize, usize), Error> {
        if low != 0x0F {
            return Ok((low, start + 1));
        }
        let marker = *self.data.get(start + 1).ok_or(Error::OutOfBounds)?;
        if marker >> 4 != 0x1 {
            return Err(Error::UnknownObject(marker));
        }
        let power = usize::from(marker & 0x0F);
        let len = usize::try_from(self.int(start + 2, power)?).map_err(|_| Error::OutOfBounds)?;
        Ok((len, start + 2 + (1 << power)))
    }

    /// 从 `at` 起读 `count` 个对象引用。
    fn refs(&self, at: usize, count: usize) -> Result<Vec<usize>, Error> {
        let len = count.checked_mul(self.ref_size).ok_or(Error::OutOfBounds)?;
        slice(self.data, at, len)?
            .chunks(self.ref_size)
            .map(be_usize)
            .collect()
    }

    fn array<const N: usize>(&self, at: usize) -> Result<[u8; N], Error> {
        let mut out = [0u8; N];
        out.copy_from_slice(slice(self.data, at, N)?);
        Ok(out)
    }
}

fn slice(data: &[u8], start: usize, len: usize) -> Result<&[u8], Error> {
    let end = start.checked_add(len).ok_or(Error::OutOfBounds)?;
    data.get(start..end).ok_or(Error::OutOfBounds)
}

/// 最多 8 字节的大端无符号整数。
fn be_usize(bytes: &[u8]) -> Result<usize, Error> {
    if bytes.len() > 8 {
        return Err(Error::OutOfBounds);
    }
    let mut wide = [0u8; 8];
    wide[8 - bytes.len()..].copy_from_slice(bytes);
    usize::try_from(u64::from_be_bytes(wide)).map_err(|_| Error::OutOfBounds)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unhex(text: &str) -> Vec<u8> {
        (0..text.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&text[i..i + 2], 16).unwrap())
            .collect()
    }

    /// 用 Python 的 plistlib 生成的一份仿 `GET /info` 回复，见 `tools/gen_vectors.py`。
    const INFO: &str = include_str!("testdata/info.bplist.hex");

    fn info() -> Value {
        parse(&unhex(INFO.trim())).unwrap()
    }

    #[test]
    fn reads_strings_including_non_ascii() {
        let info = info();
        assert_eq!(info.get("name").and_then(Value::as_str), Some("卧室"));
        assert_eq!(
            info.get("model").and_then(Value::as_str),
            Some("AudioAccessory5,1")
        );
        assert_eq!(
            info.get("osBuildVersion").and_then(Value::as_str),
            Some("24K157")
        );
        // 超过 14 个字符的字符串和键走"长度另存"的分支。
        let long = info
            .get("long-ascii-key-over-fifteen")
            .and_then(Value::as_str)
            .unwrap();
        assert_eq!(long.len(), 300);
        assert!(long.bytes().all(|b| b == b'x'));
    }

    #[test]
    fn reads_numbers_and_bools() {
        let info = info();
        assert_eq!(
            info.get("features").and_then(Value::as_i64),
            Some(4_338_040_863_612_520_960)
        );
        assert_eq!(info.get("statusFlags").and_then(Value::as_i64), Some(4));
        assert_eq!(info.get("negative").and_then(Value::as_i64), Some(-3));
        assert_eq!(info.get("big").and_then(Value::as_i64), Some(1 << 40));
        assert_eq!(
            info.get("initialVolume").and_then(Value::as_f64),
            Some(-20.5)
        );
        assert_eq!(info.get("statusFlags").and_then(Value::as_f64), Some(4.0));
        assert_eq!(
            info.get("keepAliveLowPower").and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(info.get("isMuted").and_then(Value::as_bool), Some(false));
    }

    #[test]
    fn reads_data_arrays_and_nested_dicts() {
        let info = info();
        let pk: Vec<u8> = (0..32).collect();
        assert_eq!(info.get("pk").and_then(Value::as_data), Some(pk.as_slice()));
        assert_eq!(
            info.get("txtAirPlay")
                .and_then(Value::as_data)
                .map(<[u8]>::len),
            Some(200)
        );
        assert_eq!(
            info.get("displays").and_then(Value::as_array),
            Some(&[][..])
        );
        assert_eq!(
            info.get("list"),
            Some(&Value::Array(vec![
                Value::Int(1),
                Value::String("two".into()),
                Value::Real(3.0),
                Value::Array(vec![Value::Bool(true)]),
            ]))
        );
        let formats = info.get("supportedFormats").unwrap();
        assert_eq!(
            formats.get("audioStream").and_then(Value::as_i64),
            Some(21_235_712)
        );
        assert_eq!(info.get("missing"), None);
        assert_eq!(Value::Int(1).get("x"), None);
    }

    #[test]
    fn display_is_readable() {
        let text = info().to_string();
        assert!(text.starts_with("{\n"));
        assert!(text.contains("\n  name: \"卧室\"\n"));
        assert!(text.contains("\n  initialVolume: -20.5\n"));
        assert!(text.contains("\n  displays: []\n"));
        // 含嵌套数组的数组逐项换行；全是简单值的数组排成一行。
        assert!(text.contains("\n  list: [\n    1\n    \"two\"\n    3.0\n    [true]\n  ]\n"));
        let flat = Value::Array(vec![71.into(), 72.into(), "x".into()]);
        assert_eq!(flat.to_string(), "[71, 72, \"x\"]");
        assert!(text.contains("\n  supportedFormats: {\n    audioStream: 21235712\n"));
        assert!(
            text.contains("\n  pk: <32 字节 000102030405060708090a0b0c0d0e0f1011121314151617…>\n")
        );
        assert!(text.ends_with("\n}"));
    }

    #[test]
    fn writer_round_trips_every_type() {
        let value = Value::dict([
            ("name", "卧室".into()),
            ("ascii", "plain".into()),
            ("long", "x".repeat(300).into()),
            ("yes", true.into()),
            ("no", false.into()),
            ("small", 7.into()),
            ("byte", 255.into()),
            ("word", 256.into()),
            ("port", 50610u16.into()),
            ("wide", 88_200.into()),
            ("huge", (1i64 << 40).into()),
            ("negative", (-3).into()),
            ("real", (-20.5).into()),
            ("key", vec![9u8; 32].into()),
            ("blob", (0..=255u8).collect::<Vec<u8>>().into()),
            ("null", Value::Null),
            ("date", Value::Date(1234.5)),
            ("uid", Value::Uid(300)),
            ("empty", Value::Array(Vec::new())),
            (
                "streams",
                vec![Value::dict([("type", 96.into()), ("ct", 1.into())])].into(),
            ),
        ]);
        let bytes = to_bytes(&value);
        assert!(bytes.starts_with(b"bplist00"));
        assert_eq!(parse(&bytes).unwrap(), value);
    }

    #[test]
    fn writer_uses_two_byte_refs_past_255_objects() {
        let items: Vec<Value> = (0..300).map(Value::Int).collect();
        let value = Value::Array(items);
        let bytes = to_bytes(&value);
        // 尾部第 8 个字节是引用宽度。
        assert_eq!(bytes[bytes.len() - 32 + 7], 2);
        assert_eq!(parse(&bytes).unwrap(), value);
    }

    #[test]
    fn writer_known_bytes_for_a_tiny_dict() {
        // {"a": 1}：对象 0 是字典，对象 1 是键 "a"，对象 2 是整数 1。
        let bytes = to_bytes(&Value::dict([("a", 1.into())]));
        let mut expected = b"bplist00".to_vec();
        expected.extend_from_slice(&[0xD1, 1, 2]); // 字典：1 项，键是对象 1，值是对象 2
        expected.extend_from_slice(&[0x51, b'a']); // ASCII 字符串，长度 1
        expected.extend_from_slice(&[0x10, 1]); // 1 字节整数
        expected.extend_from_slice(&[8, 11, 13]); // 偏移表
        expected.extend_from_slice(&[0, 0, 0, 0, 0, 0, 1, 1]); // 偏移宽 1，引用宽 1
        expected.extend_from_slice(&3u64.to_be_bytes()); // 3 个对象
        expected.extend_from_slice(&0u64.to_be_bytes()); // 根是对象 0
        expected.extend_from_slice(&15u64.to_be_bytes()); // 偏移表位置
        assert_eq!(bytes, expected);
    }

    #[test]
    fn re_encoding_a_parsed_plist_keeps_its_content() {
        let original = info();
        assert_eq!(parse(&to_bytes(&original)).unwrap(), original);
    }

    #[test]
    fn rejects_non_plists() {
        assert_eq!(parse(b""), Err(Error::NotBplist));
        assert_eq!(
            parse(b"<?xml version=\"1.0\"?><plist></plist>      "),
            Err(Error::NotBplist)
        );
        assert_eq!(parse(&[0u8; 64]), Err(Error::NotBplist));
    }

    #[test]
    fn never_panics_on_truncated_or_corrupted_input() {
        let good = unhex(INFO.trim());
        for cut in 0..good.len() {
            let _ = parse(&good[..cut]);
        }
        // 逐字节翻转：结果可以是错误，也可以是另一份合法数据，但不能崩溃。
        for position in 0..good.len() {
            let mut bad = good.clone();
            bad[position] ^= 0xFF;
            let _ = parse(&bad);
        }
    }

    #[test]
    fn self_referencing_array_is_rejected() {
        // 一个数组，唯一的元素引用它自己。
        let mut data = b"bplist00".to_vec();
        data.extend_from_slice(&[0xA1, 0x00]); // 对象 0：长度 1 的数组，元素是对象 0
        data.push(8); // 偏移表：对象 0 在偏移 8
        let mut trailer = [0u8; 32];
        trailer[6] = 1; // 偏移占 1 字节
        trailer[7] = 1; // 引用占 1 字节
        trailer[15] = 1; // 1 个对象
        trailer[31] = 10; // 偏移表在偏移 10
        data.extend_from_slice(&trailer);
        assert_eq!(parse(&data), Err(Error::TooDeep));
    }
}
