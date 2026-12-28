//! Pure-Rust, zero-`unsafe` FIPS 180-4 SHA-256 cryptographic hash implementation.
//!
//! Provides deterministic 256-bit collision-resistant digests for
//! content-addressed artifacts incorporating untrusted plan text or external
//! provider outputs.

const INITIAL_STATE: [u32; 8] = [
    0x6a09_e667,
    0xbb67_ae85,
    0x3c6e_f372,
    0xa54f_f53a,
    0x510e_527f,
    0x9b05_688c,
    0x1f83_d9ab,
    0x5be0_cd19,
];

const ROUND_CONSTANTS: [u32; 64] = [
    0x428a_2f98,
    0x7137_4491,
    0xb5c0_fbcf,
    0xe9b5_dba5,
    0x3956_c25b,
    0x59f1_11f1,
    0x923f_82a4,
    0xab1c_5ed5,
    0xd807_aa98,
    0x1283_5b01,
    0x2431_85be,
    0x550c_7dc3,
    0x72be_5d74,
    0x80de_b1fe,
    0x9bdc_06a7,
    0xc19b_f174,
    0xe49b_69c1,
    0xefbe_4786,
    0x0fc1_9dc6,
    0x240c_a1cc,
    0x2de9_2c6f,
    0x4a74_84aa,
    0x5cb0_a9dc,
    0x76f9_88da,
    0x983e_5152,
    0xa831_c66d,
    0xb003_27c8,
    0xbf59_7fc7,
    0xc6e0_0bf3,
    0xd5a7_9147,
    0x06ca_6351,
    0x1429_2967,
    0x27b7_0a85,
    0x2e1b_2138,
    0x4d2c_6dfc,
    0x5338_0d13,
    0x650a_7354,
    0x766a_0abb,
    0x81c2_c92e,
    0x9272_2c85,
    0xa2bf_e8a1,
    0xa81a_664b,
    0xc24b_8b70,
    0xc76c_51a3,
    0xd192_e819,
    0xd699_0624,
    0xf40e_3585,
    0x106a_a070,
    0x19a4_c116,
    0x1e37_6c08,
    0x2748_774c,
    0x34b0_bcb5,
    0x391c_0cb3,
    0x4ed8_aa4a,
    0x5b9c_ca4f,
    0x682e_6ff3,
    0x748f_82ee,
    0x78a5_636f,
    0x84c8_7814,
    0x8cc7_0208,
    0x90be_fffa,
    0xa450_6ceb,
    0xbef9_a3f7,
    0xc671_78f2,
];

fn compress_block(state: &mut [u32; 8], block: &[u8; 64]) {
    let mut schedule = [0u32; 64];
    let (word_chunks, _) = block.as_chunks::<4>();
    for (slot, chunk) in schedule.iter_mut().zip(word_chunks.iter()) {
        *slot = u32::from_be_bytes(*chunk);
    }
    for idx in 16..64 {
        let s0 = schedule[idx - 15].rotate_right(7)
            ^ schedule[idx - 15].rotate_right(18)
            ^ (schedule[idx - 15] >> 3);
        let s1 = schedule[idx - 2].rotate_right(17)
            ^ schedule[idx - 2].rotate_right(19)
            ^ (schedule[idx - 2] >> 10);
        schedule[idx] =
            schedule[idx - 16].wrapping_add(s0).wrapping_add(schedule[idx - 7]).wrapping_add(s1);
    }

    let [mut wa, mut wb, mut wc, mut wd, mut we, mut wf, mut wg, mut wh] = *state;
    for (&round_k, &word) in ROUND_CONSTANTS.iter().zip(schedule.iter()) {
        let s1 = we.rotate_right(6) ^ we.rotate_right(11) ^ we.rotate_right(25);
        let ch = (we & wf) ^ ((!we) & wg);
        let temp1 = wh.wrapping_add(s1).wrapping_add(ch).wrapping_add(round_k).wrapping_add(word);
        let s0 = wa.rotate_right(2) ^ wa.rotate_right(13) ^ wa.rotate_right(22);
        let maj = (wa & wb) ^ (wa & wc) ^ (wb & wc);
        let temp2 = s0.wrapping_add(maj);

        wh = wg;
        wg = wf;
        wf = we;
        we = wd.wrapping_add(temp1);
        wd = wc;
        wc = wb;
        wb = wa;
        wa = temp1.wrapping_add(temp2);
    }

    state[0] = state[0].wrapping_add(wa);
    state[1] = state[1].wrapping_add(wb);
    state[2] = state[2].wrapping_add(wc);
    state[3] = state[3].wrapping_add(wd);
    state[4] = state[4].wrapping_add(we);
    state[5] = state[5].wrapping_add(wf);
    state[6] = state[6].wrapping_add(wg);
    state[7] = state[7].wrapping_add(wh);
}

/// Compute the FIPS 180-4 256-bit SHA-256 digest of `bytes`.
#[must_use]
pub fn sha256(bytes: &[u8]) -> [u8; 32] {
    let mut state = INITIAL_STATE;
    let (blocks, remainder) = bytes.as_chunks::<64>();
    for block in blocks {
        compress_block(&mut state, block);
    }

    let mut tail = [0u8; 64];
    tail[..remainder.len()].copy_from_slice(remainder);
    tail[remainder.len()] = 0x80;
    if remainder.len() >= 56 {
        compress_block(&mut state, &tail);
        tail = [0u8; 64];
    }

    let bit_len = (bytes.len() as u64).wrapping_mul(8);
    tail[56..64].copy_from_slice(&bit_len.to_be_bytes());
    compress_block(&mut state, &tail);

    let mut digest = [0u8; 32];
    for (idx, word) in state.iter().enumerate() {
        let base = idx * 4;
        digest[base..base + 4].copy_from_slice(&word.to_be_bytes());
    }
    digest
}

/// Compute the 64-character lowercase hexadecimal FIPS 180-4 SHA-256 digest of `bytes`.
#[must_use]
pub fn sha256_hex(bytes: &[u8]) -> String {
    let hex_bytes = sha256_hex_bytes(bytes);
    let mut hex = String::with_capacity(64);
    for byte in hex_bytes {
        hex.push(char::from(byte));
    }
    hex
}

/// Compute the 64-byte lowercase hexadecimal ASCII FIPS 180-4 SHA-256 digest of `bytes`.
#[must_use]
pub(crate) fn sha256_hex_bytes(bytes: &[u8]) -> [u8; 64] {
    const HEX_DIGITS: [u8; 16] = *b"0123456789abcdef";

    let digest = sha256(bytes);
    let mut out = [0u8; 64];
    for (idx, byte) in digest.into_iter().enumerate() {
        out[idx * 2] = HEX_DIGITS[usize::from(byte >> 4)];
        out[idx * 2 + 1] = HEX_DIGITS[usize::from(byte & 0x0f)];
    }
    out
}

/// Constant-time equality comparison over byte slices.
#[inline]
#[must_use]
pub(crate) fn constant_time_eq_bytes(lhs: &[u8], rhs: &[u8]) -> bool {
    if lhs.len() != rhs.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&left, &right) in lhs.iter().zip(rhs.iter()) {
        diff |= left ^ right;
    }
    diff == 0
}

#[cfg(test)]
#[path = "../tests/unit/sha256.rs"]
mod tests;

#[cfg(test)]
#[path = "../tests/property/sha256.rs"]
mod proptests;
