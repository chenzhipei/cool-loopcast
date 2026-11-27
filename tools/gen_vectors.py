"""生成 cool-loopcast 单元测试用的数据。

用法（在仓库根目录）：
    python tools/gen_vectors.py vectors > crates/crypto/src/vectors.rs
    python tools/gen_vectors.py bplist  > crates/proto/src/testdata/info.bplist.hex

依赖：Python 3.9+ 标准库，外加 `cryptography`（只用于 ChaCha20-Poly1305）。
随机数种子固定，重复运行的输出不变。生成 vectors.rs 之后运行一次 `cargo fmt --all`。

SRP、HKDF、分帧的参考实现在 tools/ref.py，是独立写的；它算出的结果已经和
srptools / pyatv 产生的向量逐字节核对一致（核对用的向量来自 simonaircast 项目，
没有收进本仓库）。
"""
import hashlib
import os
import plistlib
import random
import struct
import sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import ref  # noqa: E402

if len(sys.argv) != 2 or sys.argv[1] not in ("vectors", "bplist"):
    sys.exit(__doc__)

if sys.argv[1] == "bplist":
    # 一份仿 GET /info 回复的字典，覆盖读取器支持的各种类型。
    info = {
        "name": "卧室",
        "model": "AudioAccessory5,1",
        "osBuildVersion": "24K157",
        "sourceVersion": "1005.13.2",
        "initialVolume": -20.5,
        "features": 4338040863612520960,
        "statusFlags": 4,
        "keepAliveLowPower": True,
        "isMuted": False,
        "pk": bytes(range(32)),
        "supportedFormats": {"lowLatencyAudioStream": 0, "audioStream": 21235712},
        "displays": [],
        "txtAirPlay": bytes(range(200)),
        "negative": -3,
        "big": 2**40,
        "list": [1, "two", 3.0, [True]],
        "long-ascii-key-over-fifteen": "x" * 300,
    }
    sys.stdout.write(plistlib.dumps(info, fmt=plistlib.FMT_BINARY, sort_keys=True).hex())
    sys.exit(0)

rng = random.Random(20261124)
PIN = b"3939"

def srp_vector(want_short_a=False, want_short_b=False):
    while True:
        a = rng.randbytes(32)
        salt = rng.randbytes(16)
        b = rng.getrandbits(256)
        B = ref.srp_server_public(PIN, salt, b)
        out = ref.srp_client(a, PIN, salt, B)
        short_a = len(out["client_public"]) < ref.N_LEN
        short_b = len(B) < ref.N_LEN
        if short_a == want_short_a and short_b == want_short_b:
            return a, salt, B, out

print("// 由 tools/gen_vectors.py 生成，不要手改。")
print("pub struct SrpVector {\n    pub a: &'static str,\n    pub salt: &'static str,\n    pub server_public: &'static str,\n    pub client_public: &'static str,\n    pub session_key: &'static str,\n    pub client_proof: &'static str,\n    pub server_proof: &'static str,\n}\n")
print("pub const SRP_VECTORS: &[SrpVector] = &[")
for short_a, short_b, note in [(False, False, "普通情况"), (False, False, "普通情况"), (True, False, "A 的最高字节为 0"), (False, True, "B 的最高字节为 0")]:
    a, salt, B, out = srp_vector(short_a, short_b)
    print(f"    // {note}")
    print("    SrpVector {")
    print(f'        a: "{a.hex()}",')
    print(f'        salt: "{salt.hex()}",')
    print(f'        server_public: "{B.hex()}",')
    for k in ("client_public", "session_key", "client_proof", "server_proof"):
        print(f'        {k}: "{out[k].hex()}",')
    print("    },")
print("];\n")

shared = hashlib.sha512(b"cool-loopcast test shared secret").digest()
w = ref.hkdf_sha512(b"Control-Salt", b"Control-Write-Encryption-Key", shared)
r = ref.hkdf_sha512(b"Control-Salt", b"Control-Read-Encryption-Key", shared)
print(f'pub const SHARED: &str = "{shared.hex()}";')
print(f'pub const CONTROL_WRITE_KEY: &str = "{w.hex()}";')
print(f'pub const CONTROL_READ_KEY: &str = "{r.hex()}";')
# 事件通道由音箱发起请求，所以密钥方向和名字相反：我们用 Read 那把写，用 Write 那把读。
ew = ref.hkdf_sha512(b"Events-Salt", b"Events-Read-Encryption-Key", shared)
er = ref.hkdf_sha512(b"Events-Salt", b"Events-Write-Encryption-Key", shared)
print(f'pub const EVENTS_OUR_WRITE_KEY: &str = "{ew.hex()}";')
print(f'pub const EVENTS_OUR_READ_KEY: &str = "{er.hex()}";')

msg1 = b"GET /info RTSP/1.0\r\nCSeq: 0\r\nUser-Agent: AirPlay/550.10\r\n\r\n"
msg2 = bytes((i * 7) % 251 for i in range(1500))
f1, c = ref.frame_seal(w, 0, msg1)
f2, c2 = ref.frame_seal(w, c, msg2)
assert c == 1 and c2 == 3 and len(f2) == 1500 + 2 * 18
print(f'pub const FRAME_1_PLAIN: &str = "{msg1.hex()}";')
print(f'pub const FRAME_1_SEALED: &str = "{f1.hex()}";')
print("/// 第二条消息是 1500 字节：第 i 个字节为 (i * 7) % 251。密文太长，只比对 SHA-512。")
print(f'pub const FRAME_2_SEALED_SHA512: &str = "{hashlib.sha512(f2).hexdigest()}";')
print(f"pub const FRAME_2_SEALED_LEN: usize = {len(f2)};")

# 音频包：两个连续的包，载荷是几个采样的大端字节。
audio_key = hashlib.sha256(b"cool-loopcast test audio key").digest()
payload = struct.pack(">8h", 0, 1, -1, 32767, -32768, 1000, -1000, 12345)
p0 = ref.audio_packet(audio_key, 0, True, 0xFFFF, 11025, 0xDEADBEEF, payload)
p1 = ref.audio_packet(audio_key, 1, False, 0x0000, 11377, 0xDEADBEEF, payload)
print(f'pub const AUDIO_KEY: &str = "{audio_key.hex()}";')
print(f'pub const AUDIO_PAYLOAD: &str = "{payload.hex()}";')
print(f'pub const AUDIO_PACKET_0: &str = "{p0.hex()}";')
print(f'pub const AUDIO_PACKET_1: &str = "{p1.hex()}";')
