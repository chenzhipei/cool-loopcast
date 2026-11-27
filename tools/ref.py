"""cool-loopcast 的参考实现：SRP-6a（HomeKit transient 配对）、HKDF 控制密钥、
加密分帧。用来在动手写 Rust 之前验证算法，并给单元测试生成向量。

只依赖标准库；分帧部分另外需要 `cryptography`。
"""
import hashlib, hmac, struct

N_HEX = (
    "FFFFFFFFFFFFFFFFC90FDAA22168C234C4C6628B80DC1CD129024E088A67CC74"
    "020BBEA63B139B22514A08798E3404DDEF9519B3CD3A431B302B0A6DF25F1437"
    "4FE1356D6D51C245E485B576625E7EC6F44C42E9A637ED6B0BFF5CB6F406B7ED"
    "EE386BFB5A899FA5AE9F24117C4B1FE649286651ECE45B3DC2007CB8A163BF05"
    "98DA48361C55D39A69163FA8FD24CF5F83655D23DCA3AD961C62F356208552BB"
    "9ED529077096966D670C354E4ABC9804F1746C08CA18217C32905E462E36CE3B"
    "E39E772C180E86039B2783A2EC07A28FB5C55DF06F4C52C9DE2BCBF695581718"
    "3995497CEA956AE515D2261898FA051015728E5A8AAAC42DAD33170D04507A33"
    "A85521ABDF1CBA64ECFB850458DBEF0A8AEA71575D060C7DB3970F85A6E1E4C7"
    "ABF5AE8CDB0933D71E8C94E04A25619DCEE3D2261AD2EE6BF12FFA06D98A0864"
    "D87602733EC86A64521F2B18177B200CBBE117577A615D6C770988C0BAD946E2"
    "08E24FA074E5AB3143DB5BFCE0FD108E4B82D120A93AD2CAFFFFFFFFFFFFFFFF"
)
N = int(N_HEX, 16)
G = 5
N_LEN = 384
USER = b"Pair-Setup"

def H(*parts):
    h = hashlib.sha512()
    for p in parts:
        h.update(p)
    return h.digest()

def minimal(i):
    return i.to_bytes(max(1, (i.bit_length() + 7) // 8), "big")

def padded(i):
    return i.to_bytes(N_LEN, "big")

def strip(b):
    s = b.lstrip(b"\0")
    return s or b"\0"

def srp_client(a_bytes, pin, salt, b_pub_bytes):
    a = int.from_bytes(a_bytes, "big")
    A = pow(G, a, N)
    B = int.from_bytes(b_pub_bytes, "big")
    assert B % N != 0
    k = int.from_bytes(H(minimal(N), padded(G)), "big")
    x = int.from_bytes(H(salt, H(USER + b":" + pin)), "big")
    u = int.from_bytes(H(padded(A), padded(B)), "big")
    v = pow(G, x, N)
    S = pow((B - k * v) % N, a + u * x, N)
    K = H(minimal(S))
    hn_xor_hg = bytes(p ^ q for p, q in zip(H(minimal(N)), H(minimal(G))))
    M1 = H(strip(hn_xor_hg), strip(H(USER)), salt, minimal(A), minimal(B), K)
    M2 = H(minimal(A), M1, K)
    return dict(client_public=minimal(A), session_key=K, client_proof=M1, server_proof=M2)

def srp_server_public(pin, salt, b):
    k = int.from_bytes(H(minimal(N), padded(G)), "big")
    x = int.from_bytes(H(salt, H(USER + b":" + pin)), "big")
    v = pow(G, x, N)
    return minimal((k * v + pow(G, b, N)) % N)

def hkdf_sha512(salt, info, ikm, length=32):
    prk = hmac.new(salt, ikm, hashlib.sha512).digest()
    okm, t, i = b"", b"", 1
    while len(okm) < length:
        t = hmac.new(prk, t + info + bytes([i]), hashlib.sha512).digest()
        okm += t
        i += 1
    return okm[:length]

def nonce(counter):
    return b"\0\0\0\0" + struct.pack("<Q", counter)

def frame_seal(key, counter, plain):
    from cryptography.hazmat.primitives.ciphers.aead import ChaCha20Poly1305
    aead = ChaCha20Poly1305(key)
    out = b""
    for i in range(0, len(plain), 1024):
        chunk = plain[i:i + 1024]
        ln = struct.pack("<H", len(chunk))
        out += ln + aead.encrypt(nonce(counter), chunk, ln)
        counter += 1
    return out, counter

def frame_open(key, counter, data):
    from cryptography.hazmat.primitives.ciphers.aead import ChaCha20Poly1305
    aead = ChaCha20Poly1305(key)
    plain, pos = b"", 0
    while pos < len(data):
        ln = data[pos:pos + 2]
        n = struct.unpack("<H", ln)[0]
        plain += aead.decrypt(nonce(counter), data[pos + 2:pos + 2 + n + 16], ln)
        pos += 2 + n + 16
        counter += 1
    return plain, counter


def audio_packet(key, counter, first, sequence, rtp_time, ssrc, payload):
    """实时音频包：12 字节头 + 密文 + 标签 + 8 字节小端计数器。
    附加认证数据是头部的第 4-11 字节（RTP 时间戳和 SSRC）。"""
    from cryptography.hazmat.primitives.ciphers.aead import ChaCha20Poly1305
    header = bytes([0x80, 0xE0 if first else 0x60]) + struct.pack(">HII", sequence, rtp_time, ssrc)
    sealed = ChaCha20Poly1305(key).encrypt(nonce(counter), payload, header[4:12])
    return header + sealed + struct.pack("<Q", counter)
