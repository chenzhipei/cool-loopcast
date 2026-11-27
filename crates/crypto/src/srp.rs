//! SRP-6a 客户端，HomeKit 配对（pair-setup）用的那一种。
//!
//! SRP 让双方用一个口令（这里是固定的 PIN）协商出共享密钥，口令本身不上线路。
//! 参数：RFC 5054 的 3072 位群，生成元 5，哈希 SHA-512，用户名固定为 `Pair-Setup`。
//!
//! 字节编码必须和对端逐字节一致，否则证明对不上、配对失败且没有任何提示。
//! 这里的约定与 pyatv 使用的 srptools 相同（pyatv 在 HomePod 上验证过）：
//! 大数参与哈希时用"最短大端字节"（不带前导零），只有计算 `k` 和 `u` 时
//! 按 RFC 5054 补齐到 N 的长度（384 字节）。
//!
//! 记号：N 群的模数，g 生成元，a 我们的私钥，A = g^a 我们的公钥，
//! B 对端的公钥，s 盐，x 由盐和口令算出的私有值，S 共享秘密，K = H(S) 会话密钥。

use num_bigint::BigUint;

use crate::sha512;

const N_HEX: &str = concat!(
    "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74",
    "020BBEA63B139B22514A08798E3404DDEF9519B3CD3A431B302B0A6DF25F1437",
    "4FE1356D6D51C245E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7ED",
    "EE386BFB5A899FA5AE9F24117C4B1FE649286651ECE45B3DC2007CB8A163BF05",
    "98DA48361C55D39A69163FA8FD24CF5F83655D23DCA3AD961C62F356208552BB",
    "9ED529077096966D670C354E4ABC9804F1746C08CA18217C32905E462E36CE3B",
    "E39E772C180E86039B2783A2EC07A28FB5C55DF06F4C52C9DE2BCBF695581718",
    "3995497CEA956AE515D2261898FA051015728E5A8AAAC42DAD33170D04507A33",
    "A85521ABDF1CBA64ECFB850458DBEF0A8AEA71575D060C7DB3970F85A6E1E4C7",
    "ABF5AE8CDB0933D71E8C94E04A25619DCEE3D2261AD2EE6BF12FFA06D98A0864",
    "D87602733EC86A64521F2B18177B200CBBE117577A615D6C770988C0BAD946E2",
    "08E24FA074E5AB3143DB5BFCE0FD108E4B82D120A93AD2CAFFFFFFFFFFFFFFFF",
);
const GENERATOR: u32 = 5;
/// N 的字节长度。
const N_LEN: usize = 384;
const USERNAME: &str = "Pair-Setup";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Error {
    /// 对端的公钥超长，或者模 N 为零（会让共享秘密变成可预测的值）。
    BadServerKey,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("对端发来的 SRP 公钥不合法")
    }
}

impl std::error::Error for Error {}

/// 握手里我们这一方的状态：私钥和公钥。
pub struct Client {
    n: BigUint,
    g: BigUint,
    a: BigUint,
    a_pub: BigUint,
}

/// 收到对端的盐和公钥之后算出的结果。
pub struct Session {
    /// K：64 字节的会话密钥，之后所有通道密钥都从它派生。
    pub key: [u8; 64],
    /// M1：发给对端，证明我们知道口令。
    pub client_proof: [u8; 64],
    /// M2：对端应该回的证明。
    server_proof: [u8; 64],
}

impl Session {
    /// 核对对端的证明，确认它也算出了同一个 K。
    pub fn verify_server(&self, proof: &[u8]) -> bool {
        proof == self.server_proof
    }
}

impl Client {
    /// `secret` 是私钥 a，必须是随机的 32 字节。
    pub fn new(secret: &[u8; 32]) -> Self {
        let n = BigUint::parse_bytes(N_HEX.as_bytes(), 16).expect("N 是合法的十六进制数");
        let g = BigUint::from(GENERATOR);
        let a = BigUint::from_bytes_be(secret);
        let a_pub = g.modpow(&a, &n);
        Self { n, g, a, a_pub }
    }

    /// 公钥 A，最短大端字节。
    pub fn public_key(&self) -> Vec<u8> {
        self.a_pub.to_bytes_be()
    }

    pub fn process(&self, pin: &str, salt: &[u8], server_public: &[u8]) -> Result<Session, Error> {
        let n = &self.n;
        if server_public.len() > N_LEN {
            return Err(Error::BadServerKey);
        }
        let b_pub = BigUint::from_bytes_be(server_public);
        let zero = BigUint::from(0u32);
        if &b_pub % n == zero {
            return Err(Error::BadServerKey);
        }

        let a_bytes = self.a_pub.to_bytes_be();
        let b_bytes = b_pub.to_bytes_be();
        let n_bytes = n.to_bytes_be();
        let g_bytes = self.g.to_bytes_be();

        // k = H(N | pad(g))，u = H(pad(A) | pad(B))，x = H(s | H(用户名 ":" 口令))。
        let k = number(&sha512(&[&n_bytes, &pad(&g_bytes)]));
        let u = number(&sha512(&[&pad(&a_bytes), &pad(&b_bytes)]));
        let identity = sha512(&[format!("{USERNAME}:{pin}").as_bytes()]);
        let x = number(&sha512(&[salt, &identity]));

        // S = (B - k * g^x) ^ (a + u * x) mod N。先把底数规约到 [0, N) 再做减法，避免出现负数。
        let v = self.g.modpow(&x, n);
        let kv = (&k * &v) % n;
        let base = ((&b_pub % n) + n - kv) % n;
        let exponent = &self.a + &u * &x;
        let shared = base.modpow(&exponent, n);
        let key = sha512(&[&shared.to_bytes_be()]);

        // M1 = H(H(N) xor H(g) | H(用户名) | s | A | B | K)，M2 = H(A | M1 | K)。
        let hash_n = sha512(&[&n_bytes]);
        let hash_g = sha512(&[&g_bytes]);
        let mut group = [0u8; 64];
        for (out, (left, right)) in group.iter_mut().zip(hash_n.iter().zip(hash_g.iter())) {
            *out = left ^ right;
        }
        let user = sha512(&[USERNAME.as_bytes()]);
        let client_proof = sha512(&[
            minimal(&group),
            minimal(&user),
            salt,
            &a_bytes,
            &b_bytes,
            &key,
        ]);
        let server_proof = sha512(&[&a_bytes, &client_proof, &key]);

        Ok(Session {
            key,
            client_proof,
            server_proof,
        })
    }
}

fn number(bytes: &[u8]) -> BigUint {
    BigUint::from_bytes_be(bytes)
}

/// 左侧补零到 N 的长度。
fn pad(bytes: &[u8]) -> Vec<u8> {
    let mut out = vec![0u8; N_LEN.saturating_sub(bytes.len())];
    out.extend_from_slice(bytes);
    out
}

/// 去掉前导零字节（全零时留一个），与"把哈希当整数再转回字节"的效果一致。
fn minimal(bytes: &[u8]) -> &[u8] {
    let first = bytes
        .iter()
        .position(|byte| *byte != 0)
        .unwrap_or(bytes.len().saturating_sub(1));
    &bytes[first..]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{hex, unhex};
    use crate::vectors::SRP_VECTORS;

    #[test]
    fn matches_reference_vectors() {
        for vector in SRP_VECTORS {
            let secret: [u8; 32] = unhex(vector.a).try_into().unwrap();
            let client = Client::new(&secret);
            assert_eq!(hex(&client.public_key()), vector.client_public);

            let session = client
                .process("3939", &unhex(vector.salt), &unhex(vector.server_public))
                .unwrap();
            assert_eq!(hex(&session.key), vector.session_key);
            assert_eq!(hex(&session.client_proof), vector.client_proof);
            assert!(session.verify_server(&unhex(vector.server_proof)));
            assert!(!session.verify_server(&[0u8; 64]));
        }
    }

    #[test]
    fn wrong_pin_gives_a_different_proof() {
        let vector = &SRP_VECTORS[0];
        let secret: [u8; 32] = unhex(vector.a).try_into().unwrap();
        let session = Client::new(&secret)
            .process("0000", &unhex(vector.salt), &unhex(vector.server_public))
            .unwrap();
        assert_ne!(hex(&session.client_proof), vector.client_proof);
    }

    #[test]
    fn rejects_bad_server_keys() {
        let client = Client::new(&[7u8; 32]);
        // 零。
        assert_eq!(
            client.process("3939", &[1; 16], &[0]).err(),
            Some(Error::BadServerKey)
        );
        // 恰好等于 N，模 N 为零。
        let n = BigUint::parse_bytes(N_HEX.as_bytes(), 16)
            .unwrap()
            .to_bytes_be();
        assert_eq!(
            client.process("3939", &[1; 16], &n).err(),
            Some(Error::BadServerKey)
        );
        // 超长。
        assert_eq!(
            client.process("3939", &[1; 16], &[1; N_LEN + 1]).err(),
            Some(Error::BadServerKey)
        );
    }

    #[test]
    fn minimal_strips_leading_zeros() {
        assert_eq!(minimal(&[0, 0, 5, 0]), &[5, 0]);
        assert_eq!(minimal(&[9]), &[9]);
        assert_eq!(minimal(&[0, 0]), &[0]);
    }
}
