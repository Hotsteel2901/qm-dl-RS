//! 网易云 weapi 请求体加密。
//!
//! 网页端 music.163.com 的 /weapi/* 接口要求 POST body 形如：
//!
//!     params=<base64(AES-CBC(key2, base64(AES-CBC(预设key, JSON))))>
//!     &encSecKey=<RSA(key2 反转后的大端整数, 指数 65537, 模数见下)>
//!
//! - 预设 key 是前端 core.js 里写死的 0CoJUm6Qyw8W8jud，IV 固定为 0102030405060708；
//! - key2 每次请求随机生成 16 个 ASCII 字符（字母/数字）；
//! - RSA 是无填充的教科书式实现：把 key2 反转后按大端解释成整数，模幂后再补零到
//!   256 位十六进制。
//!
//! 这里全部用纯 Rust 实现（AES-128 + 1024 位模幂），不额外引入加密依赖。

use base64::Engine;

/// 前端写死的 AES 预设 key（16 字节 ASCII）。
const PRESET_KEY: &[u8; 16] = b"0CoJUm6Qyw8W8jud";
/// 固定 IV：0102030405060708。
const IV: &[u8; 16] = b"0102030405060708";

/// RSA 公钥模数（1024 位，little-endian 的 32 个 u32 limb）。
const MODULUS: [u32; 32] = [
    0x0a22b8e7, 0xce0462db, 0xc6935b3e, 0x6b8e289d, 0x52741d54, 0x7b97ddef, 0x5d3e8204, 0x13cfe487,
    0x10b424d8, 0x32575cce, 0x6bee2559, 0x3685b7a4, 0x5c4f7f0c, 0x4af6c9d0, 0xc9387011, 0xbda92557,
    0x4e0312ec, 0x69528010, 0x6135fccf, 0x4ee341f5, 0x417629ec, 0x5aa76d2e, 0x876aea8a, 0x2b3ab17a,
    0xb7b72515, 0x8ace615b, 0x152b5ff6, 0xf22677ec, 0x2901477d, 0x2dbc3566, 0x259df864, 0xe0b509f6,
];

/// RSA 公钥指数 65537。
const RSA_EXPONENT: u32 = 0x10001;

/// 生成一次 weapi 表单：params=...&encSecKey=...（已做 URL 编码）。
pub fn weapi_form(json: &str) -> String {
    let key2 = random_key16();
    let key2 = String::from_utf8_lossy(&key2).to_string();
    weapi_form_with_key(json, &key2)
}

/// 用指定 key2 生成 weapi 表单。生产代码请用 weapi_form；固定 key2 主要用于单测。
pub fn weapi_form_with_key(json: &str, key2: &str) -> String {
    let key2 = normalize_key(key2);
    let first = aes_cbc_pkcs7(PRESET_KEY, json.as_bytes());
    let first_b64 = base64::engine::general_purpose::STANDARD.encode(&first);
    let params = aes_cbc_pkcs7(&key2, first_b64.as_bytes());
    let params_b64 = base64::engine::general_purpose::STANDARD.encode(&params);
    let enc_sec_key = rsa_encrypt_key(&key2);
    format!(
        "params={}&encSecKey={}",
        form_encode(&params_b64),
        form_encode(&enc_sec_key)
    )
}

/// 把任意字符串规整成 16 字节 key：不足补 0，超出截断。
fn normalize_key(key: &str) -> [u8; 16] {
    let mut out = [b'0'; 16];
    for (slot, byte) in out.iter_mut().zip(key.as_bytes()) {
        *slot = *byte;
    }
    out
}

/// x-www-form-urlencoded 编码（等价于 JS encodeURIComponent 的字符集）。
fn form_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{:02X}", byte)),
        }
    }
    out
}

/// 生成 16 位随机 ASCII key（字母 + 数字）。优先 /dev/urandom，失败时用时间熵兜底。
fn random_key16() -> [u8; 16] {
    const CHARS: &[u8] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";
    let mut raw = [0u8; 16];
    let mut ok = false;
    if let Ok(mut file) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        ok = file.read_exact(&mut raw).is_ok();
    }
    if !ok {
        // 退化路径：纳秒时间 + 进程号做 xorshift，仅用于请求签名。
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9e37_79b9_7f4a_7c15);
        let mut state = (nanos ^ ((std::process::id() as u64) << 32)) | 1;
        for slot in raw.iter_mut() {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            *slot = (state >> 24) as u8;
        }
    }
    let mut key = [b'a'; 16];
    for (slot, byte) in key.iter_mut().zip(raw) {
        *slot = CHARS[byte as usize % CHARS.len()];
    }
    key
}

// ==================== AES-128-CBC ====================

#[rustfmt::skip]
const SBOX: [u8; 256] = [
    0x63, 0x7c, 0x77, 0x7b, 0xf2, 0x6b, 0x6f, 0xc5, 0x30, 0x01, 0x67, 0x2b, 0xfe, 0xd7, 0xab, 0x76,
    0xca, 0x82, 0xc9, 0x7d, 0xfa, 0x59, 0x47, 0xf0, 0xad, 0xd4, 0xa2, 0xaf, 0x9c, 0xa4, 0x72, 0xc0,
    0xb7, 0xfd, 0x93, 0x26, 0x36, 0x3f, 0xf7, 0xcc, 0x34, 0xa5, 0xe5, 0xf1, 0x71, 0xd8, 0x31, 0x15,
    0x04, 0xc7, 0x23, 0xc3, 0x18, 0x96, 0x05, 0x9a, 0x07, 0x12, 0x80, 0xe2, 0xeb, 0x27, 0xb2, 0x75,
    0x09, 0x83, 0x2c, 0x1a, 0x1b, 0x6e, 0x5a, 0xa0, 0x52, 0x3b, 0xd6, 0xb3, 0x29, 0xe3, 0x2f, 0x84,
    0x53, 0xd1, 0x00, 0xed, 0x20, 0xfc, 0xb1, 0x5b, 0x6a, 0xcb, 0xbe, 0x39, 0x4a, 0x4c, 0x58, 0xcf,
    0xd0, 0xef, 0xaa, 0xfb, 0x43, 0x4d, 0x33, 0x85, 0x45, 0xf9, 0x02, 0x7f, 0x50, 0x3c, 0x9f, 0xa8,
    0x51, 0xa3, 0x40, 0x8f, 0x92, 0x9d, 0x38, 0xf5, 0xbc, 0xb6, 0xda, 0x21, 0x10, 0xff, 0xf3, 0xd2,
    0xcd, 0x0c, 0x13, 0xec, 0x5f, 0x97, 0x44, 0x17, 0xc4, 0xa7, 0x7e, 0x3d, 0x64, 0x5d, 0x19, 0x73,
    0x60, 0x81, 0x4f, 0xdc, 0x22, 0x2a, 0x90, 0x88, 0x46, 0xee, 0xb8, 0x14, 0xde, 0x5e, 0x0b, 0xdb,
    0xe0, 0x32, 0x3a, 0x0a, 0x49, 0x06, 0x24, 0x5c, 0xc2, 0xd3, 0xac, 0x62, 0x91, 0x95, 0xe4, 0x79,
    0xe7, 0xc8, 0x37, 0x6d, 0x8d, 0xd5, 0x4e, 0xa9, 0x6c, 0x56, 0xf4, 0xea, 0x65, 0x7a, 0xae, 0x08,
    0xba, 0x78, 0x25, 0x2e, 0x1c, 0xa6, 0xb4, 0xc6, 0xe8, 0xdd, 0x74, 0x1f, 0x4b, 0xbd, 0x8b, 0x8a,
    0x70, 0x3e, 0xb5, 0x66, 0x48, 0x03, 0xf6, 0x0e, 0x61, 0x35, 0x57, 0xb9, 0x86, 0xc1, 0x1d, 0x9e,
    0xe1, 0xf8, 0x98, 0x11, 0x69, 0xd9, 0x8e, 0x94, 0x9b, 0x1e, 0x87, 0xe9, 0xce, 0x55, 0x28, 0xdf,
    0x8c, 0xa1, 0x89, 0x0d, 0xbf, 0xe6, 0x42, 0x68, 0x41, 0x99, 0x2d, 0x0f, 0xb0, 0x54, 0xbb, 0x16,
];

fn xtime(value: u8) -> u8 {
    (value << 1) ^ if value & 0x80 != 0 { 0x1b } else { 0 }
}

fn expand_key(key: &[u8; 16]) -> [u8; 176] {
    const RCON: [u8; 10] = [0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1b, 0x36];
    let mut words = [0u8; 176];
    words[..16].copy_from_slice(key);
    for round in 4..44 {
        let base = (round - 1) * 4;
        let mut temp = [
            words[base],
            words[base + 1],
            words[base + 2],
            words[base + 3],
        ];
        if round % 4 == 0 {
            temp = [
                SBOX[temp[1] as usize] ^ RCON[round / 4 - 1],
                SBOX[temp[2] as usize],
                SBOX[temp[3] as usize],
                SBOX[temp[0] as usize],
            ];
        }
        let prev = (round - 4) * 4;
        for offset in 0..4 {
            words[round * 4 + offset] = words[prev + offset] ^ temp[offset];
        }
    }
    words
}

fn add_round_key(block: &mut [u8; 16], round_key: &[u8]) {
    for (slot, key) in block.iter_mut().zip(round_key) {
        *slot ^= *key;
    }
}

fn sub_bytes(block: &mut [u8; 16]) {
    for slot in block.iter_mut() {
        *slot = SBOX[*slot as usize];
    }
}

fn shift_rows(block: &mut [u8; 16]) {
    let mut out = [0u8; 16];
    for column in 0..4 {
        for row in 0..4 {
            out[column * 4 + row] = block[((column + row) % 4) * 4 + row];
        }
    }
    *block = out;
}

fn mix_columns(block: &mut [u8; 16]) {
    for column in 0..4 {
        let at = column * 4;
        let a0 = block[at];
        let a1 = block[at + 1];
        let a2 = block[at + 2];
        let a3 = block[at + 3];
        block[at] = xtime(a0) ^ (xtime(a1) ^ a1) ^ a2 ^ a3;
        block[at + 1] = a0 ^ xtime(a1) ^ (xtime(a2) ^ a2) ^ a3;
        block[at + 2] = a0 ^ a1 ^ xtime(a2) ^ (xtime(a3) ^ a3);
        block[at + 3] = (xtime(a0) ^ a0) ^ a1 ^ a2 ^ xtime(a3);
    }
}

fn encrypt_block(round_keys: &[u8; 176], block: &mut [u8; 16]) {
    add_round_key(block, &round_keys[..16]);
    for round in 1..10 {
        sub_bytes(block);
        shift_rows(block);
        mix_columns(block);
        add_round_key(block, &round_keys[round * 16..round * 16 + 16]);
    }
    sub_bytes(block);
    shift_rows(block);
    add_round_key(block, &round_keys[160..176]);
}

/// AES-128-CBC + PKCS#7 填充加密。
pub fn aes_cbc_pkcs7(key: &[u8; 16], data: &[u8]) -> Vec<u8> {
    let round_keys = expand_key(key);
    let pad = 16 - data.len() % 16;
    let mut out = Vec::with_capacity(data.len() + pad);
    let mut prev = *IV;
    let mut offset = 0;
    while offset < data.len() {
        let take = (data.len() - offset).min(16);
        let mut block = [pad as u8; 16];
        block[..take].copy_from_slice(&data[offset..offset + take]);
        for (slot, p) in block.iter_mut().zip(prev) {
            *slot ^= p;
        }
        encrypt_block(&round_keys, &mut block);
        out.extend_from_slice(&block);
        prev = block;
        offset += take;
    }
    // 数据长度恰为 16 的整数倍时也要补一整块。
    if pad == 16 {
        let mut block = [0x10u8; 16];
        for (slot, p) in block.iter_mut().zip(prev) {
            *slot ^= p;
        }
        encrypt_block(&round_keys, &mut block);
        out.extend_from_slice(&block);
    }
    out
}

// ==================== RSA（1024 位模幂） ====================

/// 1024 位无符号整数：32 个 u32 limb，低字在前。
#[derive(Clone, Copy, PartialEq, Eq)]
struct U1024([u32; 32]);

impl U1024 {
    const ZERO: U1024 = U1024([0u32; 32]);
    const ONE: U1024 = {
        let mut limbs = [0u32; 32];
        limbs[0] = 1;
        U1024(limbs)
    };

    /// 从大端字节序列构造（长度 ≤ 128）。
    fn from_be_bytes(bytes: &[u8]) -> U1024 {
        let mut limbs = [0u32; 32];
        for (index, byte) in bytes.iter().rev().enumerate() {
            limbs[index / 4] |= (*byte as u32) << ((index % 4) * 8);
        }
        U1024(limbs)
    }

    fn bit(&self, index: usize) -> bool {
        (self.0[index / 32] >> (index % 32)) & 1 == 1
    }

    fn bits(&self) -> usize {
        for index in (0..32).rev() {
            if self.0[index] != 0 {
                return index * 32 + (32 - self.0[index].leading_zeros() as usize);
            }
        }
        0
    }

    fn to_hex_be(&self) -> String {
        let mut out = String::with_capacity(256);
        for index in (0..32).rev() {
            out.push_str(&format!("{:08x}", self.0[index]));
        }
        out
    }
}

fn cmp_u1024(a: &U1024, b: &U1024) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    for index in (0..32).rev() {
        match a.0[index].cmp(&b.0[index]) {
            Ordering::Equal => continue,
            other => return other,
        }
    }
    Ordering::Equal
}

/// a + b，返回 (低 1024 位, 是否进位)。
fn add_u1024(a: &U1024, b: &U1024) -> (U1024, bool) {
    let mut limbs = [0u32; 32];
    let mut carry = 0u64;
    for index in 0..32 {
        let sum = a.0[index] as u64 + b.0[index] as u64 + carry;
        limbs[index] = sum as u32;
        carry = sum >> 32;
    }
    (U1024(limbs), carry != 0)
}

/// a - b（要求 a ≥ b）。
fn sub_u1024(a: &U1024, b: &U1024) -> U1024 {
    let mut limbs = [0u32; 32];
    let mut borrow = 0i64;
    for index in 0..32 {
        let mut diff = a.0[index] as i64 - b.0[index] as i64 - borrow;
        if diff < 0 {
            diff += 1i64 << 32;
            borrow = 1;
        } else {
            borrow = 0;
        }
        limbs[index] = diff as u32;
    }
    U1024(limbs)
}

/// (a + b) mod m。
fn add_mod(a: &U1024, b: &U1024, m: &U1024) -> U1024 {
    let (mut sum, carry) = add_u1024(a, b);
    if carry {
        // 进位说明和无溢出时仍 ≥ 2^1024 > m，减一次 m 即可（a,b<m ⇒ 和<2m）。
        sum = sub_u1024(&sum, m);
    } else if cmp_u1024(&sum, m) != std::cmp::Ordering::Less {
        sum = sub_u1024(&sum, m);
    }
    sum
}

/// (a * b) mod m：逐位双倍加法，1024 位规模下足够快。
fn mul_mod(a: &U1024, b: &U1024, m: &U1024) -> U1024 {
    let mut result = U1024::ZERO;
    let mut current = *a;
    let bits = b.bits();
    for index in 0..bits {
        if b.bit(index) {
            result = add_mod(&result, &current, m);
        }
        current = add_mod(&current, &current, m);
    }
    result
}

/// base^exp mod m。
fn mod_pow(base: &U1024, exponent: u32, m: &U1024) -> U1024 {
    let mut result = U1024::ONE;
    let mut current = *base;
    let mut exp = exponent;
    while exp > 0 {
        if exp & 1 == 1 {
            result = mul_mod(&result, &current, m);
        }
        current = mul_mod(&current, &current, m);
        exp >>= 1;
    }
    result
}

/// 对 key2 做网易云同款 RSA：反转字符串 → 大端整数 → 模幂 → 256 位十六进制。
fn rsa_encrypt_key(key2: &[u8; 16]) -> String {
    let reversed: Vec<u8> = key2.iter().rev().copied().collect();
    let value = U1024::from_be_bytes(&reversed);
    let modulus = U1024(MODULUS);
    mod_pow(&value, RSA_EXPONENT, &modulus).to_hex_be()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aes_matches_fips197_vector() {
        let key: [u8; 16] = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        let round_keys = expand_key(&key);
        let mut block: [u8; 16] = [
            0x00, 0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88, 0x99, 0xaa, 0xbb, 0xcc, 0xdd,
            0xee, 0xff,
        ];
        encrypt_block(&round_keys, &mut block);
        assert_eq!(
            block,
            [
                0x69, 0xc4, 0xe0, 0xd8, 0x6a, 0x7b, 0x04, 0x30, 0xd8, 0xcd, 0xb7, 0x80, 0x70, 0xb4,
                0xc5, 0x5a
            ]
        );
    }

    #[test]
    fn weapi_form_matches_reference_vector() {
        // 参考向量由独立 Python 实现（openssl AES + pow() 模幂）生成。
        let plain = r#"{"ids":"[109198]","level":"lossless","encodeType":"flac","csrf_token":""}"#;
        let form = weapi_form_with_key(plain, "abcdefghijklmnop");
        assert_eq!(
            form,
            "params=zHQSR78oR41%2BrX%2BJwkOvrBgJb1kiyitezdv3zMuy%2BYbV%2B5Z4T2KNnj8VVZz9mQ4j3NfTlK%2B61p%2BNqk24ZXWi7sAzQ5qFSD9swaVy3zYM10Blvo8JPp051s24btJop2K273eDaTB7EvH9EZsLVvIrtg%3D%3D&encSecKey=d15a1683c992095d0c234c19966605c5c5964911268bbeda8cb8d08d834913e59d53b32358903a121b5fca784c1f5ae44951fd02524df58ecc98e52cc7cf8689b42c2e93ddf05b0592512d87f5960467e2f086c018849d76014d323500e30f13ef4cafbb0cf5a66731a3f1776c75ca35d0062dac70a3e33245afabcf47938487"
        );
    }

    #[test]
    fn rsa_output_is_256_hex_chars() {
        let key = *b"0000000000000002";
        let hex = rsa_encrypt_key(&key);
        assert_eq!(hex.len(), 256);
        assert!(hex
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
    }

    #[test]
    fn form_encode_escapes_plus_slash_equals() {
        assert_eq!(form_encode("a+b/c="), "a%2Bb%2Fc%3D");
        assert_eq!(form_encode("AZaz09-_.~"), "AZaz09-_.~");
    }
}
