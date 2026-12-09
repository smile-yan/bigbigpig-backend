//! Port of the `Sec-MS-GEC` v2 token from `rany2/edge-tts` (`src/edge_tts/drm.py`).
//!
//! The token is `"<cs64>-<sha256>"` where both digests are computed over
//! `"{windows_ticks}{TRUSTED_CLIENT_TOKEN}"` — windows ticks being the Unix
//! timestamp shifted to the Windows epoch, floored to a 5-minute boundary and
//! scaled to 100-nanosecond units. The SHA-256 is a *modified* variant
//! (different initialization state and a doctored schedule) and the CS64 half
//! is a custom hash over the digest — both are ported verbatim so the output
//! matches the Python reference bit for bit.

pub(crate) const TRUSTED_CLIENT_TOKEN: &str = "6A5AA1D4EAFF4E9FB37E23D68491D6F4";
const WIN_EPOCH: f64 = 11_644_473_600.0;
const SECS_TO_TICKS: f64 = 1e9 / 100.0;

const SHA256_INITIAL: [u32; 8] = [
    0x6A09E667, 0xBB67AE85, 0x3C6EF372, 0xA54FF53A, 0x510E527F, 0x9B05688C, 0x1F83D9AB, 0x5BE0CD19,
];
const SHA256_STATE: [u32; 8] = [
    0xFD9FBEA2, 0x91243CE7, 0xBE499094, 0xCD2E1E0A, 0x6C006F49, 0x04BD35AB, 0xFEB0A7E4, 0x03EFFBD2,
];
const SHA256_SCHEDULE: [u32; 14] = [
    0xEB24BF9E, 0x1558691F, 0xA0C09EE2, 0x0CFA32BA, 0xA622EE8C, 0xD1DD9491, 0xC0DD25A0, 0xF9E70AB6,
    0xF0C31573, 0x7058CE4E, 0x7188E606, 0x00E5AB33, 0xD258B060, 0x72766564,
];
const SHA256_ROUND_CONSTANTS: [u32; 64] = [
    0x428A2F98, 0x71374491, 0xB5C0FBCF, 0xE9B5DBA5, 0x3956C25B, 0x59F111F1, 0x923F82A4, 0xAB1C5ED5,
    0xD807AA98, 0x12835B01, 0x243185BE, 0x550C7DC3, 0x72BE5D74, 0x80DEB1FE, 0x9BDC06A7, 0xC19BF174,
    0xE49B69C1, 0xEFBE4786, 0x0FC19DC6, 0x240CA1CC, 0x2DE92C6F, 0x4A7484AA, 0x5CB0A9DC, 0x76F988DA,
    0x983E5152, 0xA831C66D, 0xB00327C8, 0xBF597FC7, 0xC6E00BF3, 0xD5A79147, 0x06CA6351, 0x14292967,
    0x27B70A85, 0x2E1B2138, 0x4D2C6DFC, 0x53380D13, 0x650A7354, 0x766A0ABB, 0x81C2C92E, 0x92722C85,
    0xA2BFE8A1, 0xA81A664B, 0xC24B8B70, 0xC76C51A3, 0xD192E819, 0xD6990624, 0xF40E3585, 0x106AA070,
    0x19A4C116, 0x1E376C08, 0x2748774C, 0x34B0BCB5, 0x391C0CB3, 0x4ED8AA4A, 0x5B9CCA4F, 0x682E6FF3,
    0x748F82EE, 0x78A5636F, 0x84C87814, 0x8CC70208, 0x90BEFFFA, 0xA4506CEB, 0xBEF9A3F7, 0xC67178F2,
];
const SHA256_ADJUSTMENT: u32 = 0xC9DC06A7;
const SIGMA0_ADJUSTMENT: u32 = 0x059C0B80;
const SIGMA1_ADJUSTMENT: u32 = 0x000B92C0;

const CS64_COEFFICIENTS: [(u32, u32); 14] = [
    (0xE82E91B1, 0xB32700D0),
    (0x44DE24C6, 0x88DFF51D),
    (0x3BEB65BC, 0x29514038),
    (0xC89C5933, 0xB328CBDF),
    (0x8D1EC211, 0xD405B4D5),
    (0x314EF5D5, 0x26E55F3C),
    (0xE92491B1, 0x607801C6),
    (0xF0A5B9D5, 0x82B2C1FB),
    (0x06064CF3, 0xFA51A3DA),
    (0xDA79FA60, 0x207CC464),
    (0xBED20560, 0x3C3C74F3),
    (0x89F9C9F8, 0xD2D14B61),
    (0x35FA38C6, 0xBB04A2C1),
    (0xCB49E3C6, 0xC5626167),
];
const CS64_FACTOR: u32 = 0x82893933;
const CS64_ADJUSTMENT0: u32 = 0xF2F90B1A;
const CS64_ADJUSTMENT1: u32 = 0x0B1A0000;

#[inline]
fn rol16(value: u32) -> u32 {
    value.rotate_left(16)
}

#[inline]
fn sigma0(value: u32) -> u32 {
    (value >> 7) ^ (value << 25) ^ (value >> 18) ^ (value << 14) ^ (value >> 3)
}

#[inline]
fn sigma1(value: u32) -> u32 {
    (value >> 17) ^ (value << 15) ^ (value >> 19) ^ (value << 13) ^ (value >> 10)
}

/// Split data into little-endian 32-bit words, zero-padded to an even count.
fn words_le4_even(data: &[u8]) -> Vec<u32> {
    let mut padded = data.to_vec();
    while !padded.len().is_multiple_of(4) {
        padded.push(0);
    }
    let mut words: Vec<u32> = padded
        .chunks_exact(4)
        .map(|chunk| u32::from_le_bytes(chunk.try_into().expect("chunk of 4")))
        .collect();
    if words.len() % 2 == 1 {
        words.push(0);
    }
    words
}

fn expand_schedule(words: &mut Vec<u32>, first_word: usize) {
    for index in first_word..64 {
        let x = words[index - 2];
        let y = words[index - 15];
        words.push(
            sigma1(x)
                .wrapping_add(words[index - 7])
                .wrapping_add(sigma0(y))
                .wrapping_add(words[index - 16]),
        );
    }
}

/// Standard SHA-256 round function (the Python original computes the same
/// values via unbounded ints and masks at assignment; wrapping u32 math is
/// bit-identical).
fn sha256_rounds(state: [u32; 8], words: &[u32], first_round: usize) -> [u32; 8] {
    let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut h] = state;
    // `_SHA256_BLOCK_CONSTANTS` in the reference: the round constants with
    // index 14 swapped for SHA256_ADJUSTMENT.
    let block_constants = {
        let mut constants = SHA256_ROUND_CONSTANTS;
        constants[14] = SHA256_ADJUSTMENT;
        constants
    };
    let constants: &[u32] = if first_round == 14 {
        &block_constants
    } else {
        &SHA256_ROUND_CONSTANTS
    };
    let aligned = 64usize.min(first_round.div_ceil(8) * 8);
    for index in first_round..aligned {
        let big_sigma1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
        let ch = g ^ (e & (f ^ g));
        let t1 = h
            .wrapping_add(big_sigma1)
            .wrapping_add(ch)
            .wrapping_add(constants[index])
            .wrapping_add(words[index]);
        let big_sigma0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
        let maj = (a & b) | (c & (a | b));
        let t2 = big_sigma0.wrapping_add(maj);
        h = g;
        g = f;
        f = e;
        e = d.wrapping_add(t1);
        d = c;
        c = b;
        b = a;
        a = t1.wrapping_add(t2);
    }
    for index in (aligned..64).step_by(8) {
        // Eight unrolled rounds; `state[..]` tracks the working registers in
        // their rotated roles exactly like the Python original.
        macro_rules! round {
            ($a:ident, $b:ident, $c:ident, $d:ident, $e:ident, $f:ident, $g:ident, $h:ident,
             $i:expr) => {{
                let big_sigma1 = $e.rotate_right(6) ^ $e.rotate_right(11) ^ $e.rotate_right(25);
                let ch = $g ^ ($e & ($f ^ $g));
                let t1 = $h
                    .wrapping_add(big_sigma1)
                    .wrapping_add(ch)
                    .wrapping_add(constants[$i])
                    .wrapping_add(words[$i]);
                $d = $d.wrapping_add(t1);
                let big_sigma0 = $a.rotate_right(2) ^ $a.rotate_right(13) ^ $a.rotate_right(22);
                let maj = ($a & $b) | ($c & ($a | $b));
                $h = t1.wrapping_add(big_sigma0).wrapping_add(maj);
            }};
        }
        round!(a, b, c, d, e, f, g, h, index);
        round!(h, a, b, c, d, e, f, g, index + 1);
        round!(g, h, a, b, c, d, e, f, index + 2);
        round!(f, g, h, a, b, c, d, e, index + 3);
        round!(e, f, g, h, a, b, c, d, index + 4);
        round!(d, e, f, g, h, a, b, c, index + 5);
        round!(c, d, e, f, g, h, a, b, index + 6);
        round!(b, c, d, e, f, g, h, a, index + 7);
        // After the eight rounds every register was updated exactly once and
        // the rotated roles are back to their original names; the next
        // block-of-eight continues with `a..h` directly.
    }
    [a, b, c, d, e, f, g, h]
}

/// Mid-state after processing the first (salt) block's 7-byte prefix — the
/// Python original precomputes this with an `lru_cache` because the token
/// salt always starts with the same 7 bytes for a given timestamp length.
fn sha256_init(salt: &[u8]) -> [u32; 8] {
    debug_assert_eq!(salt.len(), 7);
    let mut words: Vec<u32> = vec![0; 14];
    // Python reads big-endian ints of 3 and 4 bytes; left-pad the 3-byte one.
    words.push(u32::from_be_bytes([0, salt[0], salt[1], salt[2]]));
    words.push(u32::from_be_bytes(salt[3..7].try_into().expect("4 bytes")));
    for index in 16..30 {
        let mut value = SHA256_SCHEDULE[index - 16] as u64;
        // The reference guards are `index - 2 >= 14` / `index - 7 >= 14` /
        // `index - 15 >= 14`, i.e. active from indices 16, 21 and 29.
        if index >= 16 {
            value += if index == 16 {
                // `index - 2 == 14` and this is the first schedule word that
                // mixes state, so sigma1 is doctored once.
                (sigma1(words[index - 2]) ^ SIGMA1_ADJUSTMENT) as u64
            } else {
                sigma1(words[index - 2]) as u64
            };
        }
        if index >= 21 {
            value += words[index - 7] as u64;
        }
        if index >= 29 {
            value += if index == 29 {
                (sigma0(words[index - 15]) ^ SIGMA0_ADJUSTMENT) as u64
            } else {
                sigma0(words[index - 15]) as u64
            };
        }
        words.push(value as u32);
    }
    let last = (sigma1(words[28]) as u64)
        + words[23] as u64
        + (sigma0(words[15]) as u64)
        + words[14] as u64
        + SHA256_ADJUSTMENT as u64
        - SHA256_ROUND_CONSTANTS[14] as u64;
    words.push(last as u32);
    expand_schedule(&mut words, 31);
    let working = sha256_rounds(SHA256_STATE, &words, 14);
    std::array::from_fn(|i| SHA256_INITIAL[i].wrapping_add(working[i]))
}

/// The modified SHA-256 used by the token: same padding as FIPS 180-4, but
/// the state starts from [`sha256_init`] instead of `SHA256_INITIAL`.
fn sha256_digest(data: &[u8]) -> [u8; 32] {
    debug_assert!(
        data.len() >= 7,
        "token salt must contain at least seven bytes"
    );
    let length = 57usize
        .checked_add(data.len())
        .expect("token data length overflows");
    let mut padded = data[7..].to_vec();
    padded.push(0x80);
    let zeros = (55usize.wrapping_sub(length)) % 64;
    padded.extend(std::iter::repeat_n(0, zeros));
    padded.extend_from_slice(&((length as u64) * 8).to_be_bytes());

    let mut state = sha256_init(&data[..7]);
    for block in padded.chunks_exact(64) {
        let mut words: Vec<u32> = block
            .chunks_exact(4)
            .map(|chunk| u32::from_be_bytes(chunk.try_into().expect("chunk of 4")))
            .collect();
        expand_schedule(&mut words, 16);
        let working = sha256_rounds(state, &words, 0);
        for i in 0..8 {
            state[i] = state[i].wrapping_add(working[i]);
        }
    }

    let mut out = [0u8; 32];
    for (chunk, word) in out.chunks_exact_mut(4).zip(state) {
        chunk.copy_from_slice(&word.to_be_bytes());
    }
    out
}

/// The custom CS64 hash over the (modified) SHA-256 digest.
fn cs64_digest(data: &[u8], digest: &[u8; 32]) -> (u32, u32) {
    let key_a = u32::from_le_bytes(digest[0..4].try_into().expect("4 bytes")) | 1;
    let key_b = u32::from_le_bytes(digest[4..8].try_into().expect("4 bytes")) | 1;
    let factors = [
        key_a.wrapping_mul(CS64_FACTOR),
        key_b.wrapping_mul(CS64_FACTOR),
    ];
    let mut terms: Vec<u32> = CS64_COEFFICIENTS
        .iter()
        .enumerate()
        .map(|(index, (coefficient, _))| coefficient.wrapping_mul(factors[index % 2]))
        .collect();
    let mut offsets: Vec<u32> = CS64_COEFFICIENTS
        .iter()
        .map(|&(_, offset)| offset)
        .collect();

    let mut prefixed = vec![0u8];
    prefixed.extend_from_slice(data);
    for (index, word) in words_le4_even(&prefixed).into_iter().enumerate() {
        // u64/u128 headroom where the Python original relies on unbounded
        // ints; every appended value is masked like the reference.
        let mut term = (word as u64) * (if index % 2 == 0 { key_a } else { key_b }) as u64;
        let mut offset = (rol16(word) as u64)
            * (if index % 2 == 0 {
                0xEF0569FBu64
            } else {
                0xC31713DBu64
            });
        if index == 0 {
            term += (CS64_ADJUSTMENT0 as u64) * (factors[0] as u64);
            offset += CS64_ADJUSTMENT1 as u64;
        }
        terms.push(term as u32);
        offsets.push(offset as u32);
    }

    let (mut swap_acc, mut swap_last, mut state, mut acc) = (0u32, 0u32, 0u32, 0u32);
    for index in (0..terms.len()).step_by(2) {
        let (x, y) = (terms[index], terms[index + 1]);

        let t = rol16(offsets[index].wrapping_add(x));
        let q = t.wrapping_mul(0x76F50F34);
        swap_acc = swap_acc.wrapping_add(rol16(q).wrapping_mul(0xC3EFEA97).wrapping_add(q));

        let t = rol16(offsets[index + 1].wrapping_add(y));
        let q = t.wrapping_mul(0x1881CE3C);
        swap_last = rol16(q).wrapping_mul(0x35BD1EC9).wrapping_add(q);
        swap_acc = swap_acc.wrapping_add(swap_last);

        state = state.wrapping_mul(key_a).wrapping_add(x);
        state = rol16(state).wrapping_mul(0xCF98B111);
        state = rol16(state).wrapping_mul(0x87085B9F);
        state = rol16(state).wrapping_mul(0x12CEB96D);
        state = rol16(state).wrapping_mul(0x257E1D83);
        acc = acc.wrapping_add(state);

        let mut t = state.wrapping_mul(key_b).wrapping_add(y);
        t = rol16(t).wrapping_mul(0xA27416F5);
        t = rol16(t).wrapping_mul(0xD38396FF);
        state = rol16(rol16(t).wrapping_mul(0x7C932B89)).wrapping_mul(0xBFA49F69);
        acc = acc.wrapping_add(state);
    }
    (swap_last ^ state, swap_acc ^ acc)
}

/// `("<cs64>", "<sha256 hex>")` uppercase, matching `_token_hash` in the
/// Python reference.
fn token_hash(data: &[u8]) -> (String, String) {
    fn hex_upper(bytes: &[u8]) -> String {
        use std::fmt::Write;
        let mut out = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            write!(out, "{byte:02X}").expect("write to String");
        }
        out
    }

    let digest = sha256_digest(data);
    let (cs64_a, cs64_b) = cs64_digest(data, &digest);
    let mut cs64_bytes = [0u8; 8];
    cs64_bytes[..4].copy_from_slice(&cs64_a.to_le_bytes());
    cs64_bytes[4..].copy_from_slice(&cs64_b.to_le_bytes());
    (hex_upper(&cs64_bytes), hex_upper(&digest))
}

/// Generate a v2 `Sec-MS-GEC` token for the given Unix timestamp (seconds,
/// may include a fractional part like Python's `time.time()`).
pub fn generate_sec_ms_gec(unix_timestamp: f64) -> String {
    let mut ticks = unix_timestamp + WIN_EPOCH;
    ticks -= ticks % 300.0;
    ticks *= SECS_TO_TICKS;
    // `ticks` is a whole number of 100ns units well below 2^54, so the f64 is
    // exact and `{:.0}` prints the integer digits, like Python's `f"{ticks:.0f}"`.
    let data = format!("{ticks:.0}{TRUSTED_CLIENT_TOKEN}");
    let (cs64, sha256) = token_hash(data.as_bytes());
    format!("{cs64}-{sha256}")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Vectors captured from `generate_sec_ms_gec_v2` of the Python original
    /// (rany2/edge-tts master). If these drift, Microsoft has rotated the
    /// algorithm and the port must be re-synced.
    #[test]
    fn token_matches_python_reference_vectors() {
        let cases: [(f64, &str); 4] = [
            (
                1_700_000_000.0,
                "2CD23A2CA0B2595A-F3C846C370E05F9CC83ACC5F995C5F5D87A4D0F14CE8936A0F902E64099E38A2",
            ),
            (
                1_765_500_000.0,
                "DBE532B022E6E31D-8606767F2A266492EF26583C68B7088D08CBE3B2D1FAEC1E4C0F68B771D0A595",
            ),
            (
                0.0,
                "52BC7A17B50DFEC9-28C4394775C8751CD2F6859C030C06DB1489ACAB3B3A7651831FC26895177ED6",
            ),
            (
                1_765_244_622.7,
                "F5CC149C3DFBC527-3CC6BFB6236122BE12D50E07508ED38BE278468F85C3CE2883AF5430C39444C2",
            ),
        ];
        for (ts, expected) in cases {
            assert_eq!(generate_sec_ms_gec(ts), expected, "timestamp {ts}");
        }
    }

    #[test]
    fn token_has_v2_shape() {
        let token = generate_sec_ms_gec(1_700_000_000.0);
        let (cs64, sha256) = token.split_once('-').expect("cs64-sha256 format");
        assert_eq!(cs64.len(), 16);
        assert_eq!(sha256.len(), 64);
        assert!(cs64.chars().all(|c| c.is_ascii_hexdigit()));
        assert!(sha256.chars().all(|c| c.is_ascii_hexdigit()));
    }
}
