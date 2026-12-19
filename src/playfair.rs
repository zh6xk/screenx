#![allow(
    clippy::double_parens,
    clippy::precedence,
    clippy::needless_range_loop,
    clippy::identity_op
)]

//! Pure-Rust FairPlay v3 (`playfair`) handshake (`/fp-setup`) and `ekey` decryption
//! for AirPlay Mirroring (Wi-Fi & USB DirectLink).
//!
//! Verified bit-for-bit against `libairplay.dll` FairPlay v3 across all 4 modes (`0..=3`).

use std::ops::{Add, BitAnd, BitOr, BitXor, Div, Mul, Neg, Not, Rem, Shl, Shr, Sub};

use crate::playfair_tables::{
    FPLY_M2, FPLY_M4_HEADER, MD5_SINE_K, MESSAGE_IV, MESSAGE_KEY, TABLE_S1, TABLE_S2, TABLE_S3,
    TABLE_S4, TABLE_S5, TABLE_S6, TABLE_S7, TABLE_S8, TABLE_S9, TABLE_S10, T_KEY, X_KEY, Z_KEY,
};

/// Tracks per-connection FairPlay v3 `/fp-setup` state (`M1 -> M2`, `M3 -> M4`).
#[derive(Clone, Debug, Default)]
pub struct PlayFairSession {
    pub m3: Option<[u8; 164]>,
}

impl PlayFairSession {
    pub fn new() -> Self {
        Self { m3: None }
    }

    /// Processes a `/fp-setup` request body (`16`-byte M1 or `164`-byte M3) and returns
    /// the corresponding FairPlay v3 response (`142`-byte M2 or `32`-byte M4).
    pub fn handle_fp_setup(&mut self, req: &[u8]) -> Option<Vec<u8>> {
        if req.len() < 16 || &req[0..4] != b"FPLY" {
            return None;
        }
        // M1 (16 bytes): header [FPLY, 0x03, 0x01, 0x01, ...] with mode in byte 14 (0..=3)
        if req.len() == 16 {
            let mode = (req[14] as usize) & 3;
            return Some(FPLY_M2[mode].to_vec());
        }
        // M3 (164 bytes): header [FPLY, 0x03, 0x01, 0x03, ...], last 20 bytes echoed into M4
        if req.len() >= 164 {
            let mut m3 = [0u8; 164];
            m3.copy_from_slice(&req[..164]);
            self.m3 = Some(m3);

            let mut m4 = Vec::with_capacity(32);
            m4.extend_from_slice(&FPLY_M4_HEADER);
            m4.extend_from_slice(&m3[144..164]);
            return Some(m4);
        }
        None
    }
}

/// Decrypts a 72-byte AirPlay `SETUP` FairPlay `ekey` using the 164-byte `/fp-setup` M3 message,
/// producing the 16-byte raw FairPlay AES key.
pub fn playfair_decrypt(message3: &[u8; 164], cipher_text: &[u8; 72]) -> [u8; 16] {
    let chunk1 = &cipher_text[16..32];
    let chunk2 = &cipher_text[56..72];

    let sap_key = generate_session_key(&DEFAULT_SAP, message3);
    let key_schedule = generate_key_schedule(&sap_key);

    let mut block_in = [0u8; 16];
    z_xor(chunk2, &mut block_in, 1);
    cycle(&mut block_in, &key_schedule);

    let mut key_out = [0u8; 16];
    for i in 0..16 {
        key_out[i] = block_in[i] ^ chunk1[i];
    }
    let tmp = key_out;
    x_xor(&tmp, &mut key_out, 1);
    let tmp2 = key_out;
    z_xor(&tmp2, &mut key_out, 1);
    key_out
}

static SAP_KEY_MATERIAL: [u8; 16] = [
    0xA1, 0x1A, 0x4A, 0x83, 0xF2, 0x7A, 0x75, 0xEE,
    0xA2, 0x1A, 0x7D, 0xB8, 0x8D, 0x77, 0x92, 0xAB,
];

// Suppress unused warning if sap_key_material is kept for completeness with playfair reference
const _: &[u8; 16] = &SAP_KEY_MATERIAL;

static INDEX_MANGLE: [u8; 11] = [
    0x01, 0x02, 0x04, 0x08, 0x10, 0x20, 0x40, 0x80, 0x1B, 0x36, 0x6C,
];

static INITIAL_SESSION_KEY: [u8; 16] = [
    0xDC, 0xDC, 0xF3, 0xB9, 0x0B, 0x74, 0xDC, 0xFB,
    0x86, 0x7F, 0xF7, 0x60, 0x16, 0x72, 0x90, 0x51,
];

static STATIC_SOURCE_1: [u8; 17] = [
    0xFA, 0x9C, 0xAD, 0x4D, 0x4B, 0x68, 0x26, 0x8C,
    0x7F, 0xF3, 0x88, 0x99, 0xDE, 0x92, 0x2E, 0x95, 0x1E,
];

static STATIC_SOURCE_2: [u8; 47] = [
    0xEC, 0x4E, 0x27, 0x5E, 0xFD, 0xF2, 0xE8, 0x30,
    0x97, 0xAE, 0x70, 0xFB, 0xE0, 0x00, 0x3F, 0x1C,
    0x39, 0x80, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x10,
    0x09, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
];

static DEFAULT_SAP: [u8; 276] = [
    0x00, 0x03, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79,
    0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79,
    0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79,
    0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79, 0x79,
    0x79, 0x79, 0x79, 0x79, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
    0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x02, 0x03, 0x02, 0x53,
    0x00, 0x01, 0xcc, 0x34, 0x2a, 0x5e, 0x5b, 0x1a, 0x67, 0x73, 0xc2, 0x0e, 0x21, 0xb8, 0x22, 0x4d,
    0xf8, 0x62, 0x48, 0x18, 0x64, 0xef, 0x81, 0x0a, 0xae, 0x2e, 0x37, 0x03, 0xc8, 0x81, 0x9c, 0x23,
    0x53, 0x9d, 0xe5, 0xf5, 0xd7, 0x49, 0xbc, 0x5b, 0x7a, 0x26, 0x6c, 0x49, 0x62, 0x83, 0xce, 0x7f,
    0x03, 0x93, 0x7a, 0xe1, 0xf6, 0x16, 0xde, 0x0c, 0x15, 0xff, 0x33, 0x8c, 0xca, 0xff, 0xb0, 0x9e,
    0xaa, 0xbb, 0xe4, 0x0f, 0x5d, 0x5f, 0x55, 0x8f, 0xb9, 0x7f, 0x17, 0x31, 0xf8, 0xf7, 0xda, 0x60,
    0xa0, 0xec, 0x65, 0x79, 0xc3, 0x3e, 0xa9, 0x83, 0x12, 0xc3, 0xb6, 0x71, 0x35, 0xa6, 0x69, 0x4f,
    0xf8, 0x23, 0x05, 0xd9, 0xba, 0x5c, 0x61, 0x5f, 0xa2, 0x54, 0xd2, 0xb1, 0x83, 0x45, 0x83, 0xce,
    0xe4, 0x2d, 0x44, 0x26, 0xc8, 0x35, 0xa7, 0xa5, 0xf6, 0xc8, 0x42, 0x1c, 0x0d, 0xa3, 0xf1, 0xc7,
    0x00, 0x50, 0xf2, 0xe5, 0x17, 0xf8, 0xd0, 0xfa, 0x77, 0x8d, 0xfb, 0x82, 0x8d, 0x40, 0xc7, 0x8e,
    0x94, 0x1e, 0x1e, 0x1e,
];

static MD5_SHIFT: [u32; 64] = [
    7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22, 7, 12, 17, 22,
    5,  9, 14, 20, 5,  9, 14, 20, 5,  9, 14, 20, 5,  9, 14, 20,
    4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23, 4, 11, 16, 23,
    6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21, 6, 10, 15, 21,
];

#[inline]
fn xor_blocks(a: &[u8], b: &[u8], out: &mut [u8]) {
    for i in 0..16 {
        out[i] = a[i] ^ b[i];
    }
}

#[inline]
fn z_xor(inp: &[u8], out: &mut [u8], blocks: usize) {
    for j in 0..blocks {
        for i in 0..16 {
            out[j * 16 + i] = inp[j * 16 + i] ^ Z_KEY[i];
        }
    }
}

#[inline]
fn x_xor(inp: &[u8], out: &mut [u8], blocks: usize) {
    for j in 0..blocks {
        for i in 0..16 {
            out[j * 16 + i] = inp[j * 16 + i] ^ X_KEY[i];
        }
    }
}

#[inline]
fn t_xor(inp: &[u8], out: &mut [u8; 16]) {
    for i in 0..16 {
        out[i] = inp[i] ^ T_KEY[i];
    }
}

#[inline]
fn table_index(i: usize) -> &'static [u8] {
    let base = ((31 * i) % 0x28) << 8;
    &TABLE_S1[base..base + 256]
}

#[inline]
fn message_table_index(i: usize) -> &'static [u8] {
    let base = ((97 * i) % 144) << 8;
    &TABLE_S2[base..base + 256]
}

#[inline]
fn permute_table_2(i: usize) -> &'static [u8] {
    let base = ((71 * i) % 144) << 8;
    &TABLE_S4[base..base + 256]
}

fn permute_block_1(block: &mut [u8; 16]) {
    block[0] = TABLE_S3[block[0] as usize];
    block[4] = TABLE_S3[0x400 + block[4] as usize];
    block[8] = TABLE_S3[0x800 + block[8] as usize];
    block[12] = TABLE_S3[0xc00 + block[12] as usize];

    let mut tmp = block[13];
    block[13] = TABLE_S3[0x100 + block[9] as usize];
    block[9] = TABLE_S3[0xd00 + block[5] as usize];
    block[5] = TABLE_S3[0x900 + block[1] as usize];
    block[1] = TABLE_S3[0x500 + tmp as usize];

    tmp = block[2];
    block[2] = TABLE_S3[0xa00 + block[10] as usize];
    block[10] = TABLE_S3[0x200 + tmp as usize];
    tmp = block[6];
    block[6] = TABLE_S3[0xe00 + block[14] as usize];
    block[14] = TABLE_S3[0x600 + tmp as usize];

    tmp = block[3];
    block[3] = TABLE_S3[0xf00 + block[7] as usize];
    block[7] = TABLE_S3[0x300 + block[11] as usize];
    block[11] = TABLE_S3[0x700 + block[15] as usize];
    block[15] = TABLE_S3[0xb00 + tmp as usize];
}

fn permute_block_2(block: &mut [u8; 16], round: usize) {
    block[0] = permute_table_2(round * 16)[block[0] as usize];
    block[4] = permute_table_2(round * 16 + 4)[block[4] as usize];
    block[8] = permute_table_2(round * 16 + 8)[block[8] as usize];
    block[12] = permute_table_2(round * 16 + 12)[block[12] as usize];

    let mut tmp = block[13];
    block[13] = permute_table_2(round * 16 + 13)[block[9] as usize];
    block[9] = permute_table_2(round * 16 + 9)[block[5] as usize];
    block[5] = permute_table_2(round * 16 + 5)[block[1] as usize];
    block[1] = permute_table_2(round * 16 + 1)[tmp as usize];

    tmp = block[2];
    block[2] = permute_table_2(round * 16 + 2)[block[10] as usize];
    block[10] = permute_table_2(round * 16 + 10)[tmp as usize];
    tmp = block[6];
    block[6] = permute_table_2(round * 16 + 6)[block[14] as usize];
    block[14] = permute_table_2(round * 16 + 14)[tmp as usize];

    tmp = block[3];
    block[3] = permute_table_2(round * 16 + 3)[block[7] as usize];
    block[7] = permute_table_2(round * 16 + 7)[block[11] as usize];
    block[11] = permute_table_2(round * 16 + 11)[block[15] as usize];
    block[15] = permute_table_2(round * 16 + 15)[tmp as usize];
}

#[inline]
fn read_le_u32(buf: &[u8], word_idx: usize) -> u32 {
    let b = word_idx * 4;
    u32::from_le_bytes([buf[b], buf[b + 1], buf[b + 2], buf[b + 3]])
}

#[inline]
fn write_le_u32(buf: &mut [u8], word_idx: usize, val: u32) {
    let b = word_idx * 4;
    buf[b..b + 4].copy_from_slice(&val.to_le_bytes());
}

fn generate_key_schedule(key_material: &[u8; 16]) -> [[u32; 4]; 11] {
    let mut key_schedule = [[0xdeadbeefu32; 4]; 11];
    let mut buffer = [0u8; 16];
    t_xor(key_material, &mut buffer);
    let mut ti = 0usize;

    for round in 0..11 {
        key_schedule[round][0] = read_le_u32(&buffer, 0);
        let table1 = table_index(ti);
        let table2 = table_index(ti + 1);
        let table3 = table_index(ti + 2);
        let table4 = table_index(ti + 3);
        ti += 4;

        buffer[0] ^= table1[buffer[0x0d] as usize] ^ INDEX_MANGLE[round];
        buffer[1] ^= table2[buffer[0x0e] as usize];
        buffer[2] ^= table3[buffer[0x0f] as usize];
        buffer[3] ^= table4[buffer[0x0c] as usize];

        key_schedule[round][1] = read_le_u32(&buffer, 1);
        let kd1 = read_le_u32(&buffer, 1) ^ read_le_u32(&buffer, 0);
        write_le_u32(&mut buffer, 1, kd1);

        key_schedule[round][2] = read_le_u32(&buffer, 2);
        let kd2 = read_le_u32(&buffer, 2) ^ kd1;
        write_le_u32(&mut buffer, 2, kd2);

        key_schedule[round][3] = read_le_u32(&buffer, 3);
        let kd3 = read_le_u32(&buffer, 3) ^ kd2;
        write_le_u32(&mut buffer, 3, kd3);
    }
    key_schedule
}

fn cycle(block: &mut [u8; 16], key_schedule: &[[u32; 4]; 11]) {
    for w in 0..4 {
        let v = read_le_u32(block, w) ^ key_schedule[10][w];
        write_le_u32(block, w, v);
    }
    permute_block_1(block);

    for round in 0..9 {
        let key0 = key_schedule[9 - round][0].to_le_bytes();
        let ptr1 = TABLE_S5[(block[3] ^ key0[3]) as usize];
        let ptr2 = TABLE_S6[(block[2] ^ key0[2]) as usize];
        let ptr3 = TABLE_S8[(block[0] ^ key0[0]) as usize];
        let ptr4 = TABLE_S7[(block[1] ^ key0[1]) as usize];
        write_le_u32(block, 0, ptr1 ^ ptr2 ^ ptr3 ^ ptr4);

        let key1 = key_schedule[9 - round][1].to_le_bytes();
        let ptr2_b = TABLE_S5[(block[7] ^ key1[3]) as usize];
        let ptr1_b = TABLE_S6[(block[6] ^ key1[2]) as usize];
        let ptr4_b = TABLE_S7[(block[5] ^ key1[1]) as usize];
        let ptr3_b = TABLE_S8[(block[4] ^ key1[0]) as usize];
        write_le_u32(block, 1, ptr1_b ^ ptr2_b ^ ptr3_b ^ ptr4_b);

        let key2 = key_schedule[9 - round][2].to_le_bytes();
        let key3 = key_schedule[9 - round][3].to_le_bytes();
        let w2 = TABLE_S5[(block[11] ^ key2[3]) as usize]
            ^ TABLE_S6[(block[10] ^ key2[2]) as usize]
            ^ TABLE_S7[(block[9] ^ key2[1]) as usize]
            ^ TABLE_S8[(block[8] ^ key2[0]) as usize];
        let w3 = TABLE_S5[(block[15] ^ key3[3]) as usize]
            ^ TABLE_S6[(block[14] ^ key3[2]) as usize]
            ^ TABLE_S7[(block[13] ^ key3[1]) as usize]
            ^ TABLE_S8[(block[12] ^ key3[0]) as usize];
        write_le_u32(block, 2, w2);
        write_le_u32(block, 3, w3);

        permute_block_2(block, 8 - round);
    }

    for w in 0..4 {
        let v = read_le_u32(block, w) ^ key_schedule[0][w];
        write_le_u32(block, w, v);
    }
}

fn decrypt_message(message_in: &[u8; 164]) -> [u8; 128] {
    let mut decrypted_message = [0u8; 128];
    let mut buffer = [0u8; 16];
    let mode = (message_in[12] as usize) & 3;

    for i in 0..8usize {
        for j in 0..16usize {
            if mode == 3 {
                buffer[j] = message_in[(0x80 - 0x10 * i) + j];
            } else {
                buffer[j] = message_in[(0x10 * (i + 1)) + j];
            }
        }

        for j in 0..9usize {
            let base = 0x80 - 0x10 * j;
            buffer[0x0] = message_table_index(base)[buffer[0x0] as usize] ^ MESSAGE_KEY[mode][base];
            buffer[0x4] =
                message_table_index(base + 0x4)[buffer[0x4] as usize] ^ MESSAGE_KEY[mode][base + 0x4];
            buffer[0x8] =
                message_table_index(base + 0x8)[buffer[0x8] as usize] ^ MESSAGE_KEY[mode][base + 0x8];
            buffer[0xc] =
                message_table_index(base + 0xc)[buffer[0xc] as usize] ^ MESSAGE_KEY[mode][base + 0xc];

            let mut tmp = buffer[0x0d];
            buffer[0xd] =
                message_table_index(base + 0xd)[buffer[0x9] as usize] ^ MESSAGE_KEY[mode][base + 0xd];
            buffer[0x9] =
                message_table_index(base + 0x9)[buffer[0x5] as usize] ^ MESSAGE_KEY[mode][base + 0x9];
            buffer[0x5] =
                message_table_index(base + 0x5)[buffer[0x1] as usize] ^ MESSAGE_KEY[mode][base + 0x5];
            buffer[0x1] =
                message_table_index(base + 0x1)[tmp as usize] ^ MESSAGE_KEY[mode][base + 0x1];

            tmp = buffer[0x02];
            buffer[0x2] =
                message_table_index(base + 0x2)[buffer[0xa] as usize] ^ MESSAGE_KEY[mode][base + 0x2];
            buffer[0xa] =
                message_table_index(base + 0xa)[tmp as usize] ^ MESSAGE_KEY[mode][base + 0xa];
            tmp = buffer[0x06];
            buffer[0x6] =
                message_table_index(base + 0x6)[buffer[0xe] as usize] ^ MESSAGE_KEY[mode][base + 0x6];
            buffer[0xe] =
                message_table_index(base + 0xe)[tmp as usize] ^ MESSAGE_KEY[mode][base + 0xe];

            tmp = buffer[0x3];
            buffer[0x3] =
                message_table_index(base + 0x3)[buffer[0x7] as usize] ^ MESSAGE_KEY[mode][base + 0x3];
            buffer[0x7] =
                message_table_index(base + 0x7)[buffer[0xb] as usize] ^ MESSAGE_KEY[mode][base + 0x7];
            buffer[0xb] =
                message_table_index(base + 0xb)[buffer[0xf] as usize] ^ MESSAGE_KEY[mode][base + 0xb];
            buffer[0xf] =
                message_table_index(base + 0xf)[tmp as usize] ^ MESSAGE_KEY[mode][base + 0xf];

            let w0 = TABLE_S9[buffer[0x0] as usize]
                ^ TABLE_S9[0x100 + buffer[0x1] as usize]
                ^ TABLE_S9[0x200 + buffer[0x2] as usize]
                ^ TABLE_S9[0x300 + buffer[0x3] as usize];
            let w1 = TABLE_S9[buffer[0x4] as usize]
                ^ TABLE_S9[0x100 + buffer[0x5] as usize]
                ^ TABLE_S9[0x200 + buffer[0x6] as usize]
                ^ TABLE_S9[0x300 + buffer[0x7] as usize];
            let w2 = TABLE_S9[buffer[0x8] as usize]
                ^ TABLE_S9[0x100 + buffer[0x9] as usize]
                ^ TABLE_S9[0x200 + buffer[0xa] as usize]
                ^ TABLE_S9[0x300 + buffer[0xb] as usize];
            let w3 = TABLE_S9[buffer[0xc] as usize]
                ^ TABLE_S9[0x100 + buffer[0xd] as usize]
                ^ TABLE_S9[0x200 + buffer[0xe] as usize]
                ^ TABLE_S9[0x300 + buffer[0xf] as usize];
            write_le_u32(&mut buffer, 0, w0);
            write_le_u32(&mut buffer, 1, w1);
            write_le_u32(&mut buffer, 2, w2);
            write_le_u32(&mut buffer, 3, w3);
        }

        buffer[0x0] = TABLE_S10[(0x0 << 8) + buffer[0x0] as usize];
        buffer[0x4] = TABLE_S10[(0x4 << 8) + buffer[0x4] as usize];
        buffer[0x8] = TABLE_S10[(0x8 << 8) + buffer[0x8] as usize];
        buffer[0xc] = TABLE_S10[(0xc << 8) + buffer[0xc] as usize];

        let mut tmp = buffer[0x0d];
        buffer[0xd] = TABLE_S10[(0xd << 8) + buffer[0x9] as usize];
        buffer[0x9] = TABLE_S10[(0x9 << 8) + buffer[0x5] as usize];
        buffer[0x5] = TABLE_S10[(0x5 << 8) + buffer[0x1] as usize];
        buffer[0x1] = TABLE_S10[(0x1 << 8) + tmp as usize];

        tmp = buffer[0x02];
        buffer[0x2] = TABLE_S10[(0x2 << 8) + buffer[0xa] as usize];
        buffer[0xa] = TABLE_S10[(0xa << 8) + tmp as usize];
        tmp = buffer[0x06];
        buffer[0x6] = TABLE_S10[(0x6 << 8) + buffer[0xe] as usize];
        buffer[0xe] = TABLE_S10[(0xe << 8) + tmp as usize];

        tmp = buffer[0x3];
        buffer[0x3] = TABLE_S10[(0x3 << 8) + buffer[0x7] as usize];
        buffer[0x7] = TABLE_S10[(0x7 << 8) + buffer[0xb] as usize];
        buffer[0xb] = TABLE_S10[(0xb << 8) + buffer[0xf] as usize];
        buffer[0xf] = TABLE_S10[(0xf << 8) + tmp as usize];

        if mode <= 2 {
            if i > 0 {
                xor_blocks(
                    &buffer,
                    &message_in[0x10 * i..0x10 * i + 16],
                    &mut decrypted_message[0x10 * i..0x10 * i + 16],
                );
            } else {
                xor_blocks(
                    &buffer,
                    &MESSAGE_IV[mode],
                    &mut decrypted_message[0x10 * i..0x10 * i + 16],
                );
            }
        } else {
            let dst = 0x70 - 0x10 * i;
            if i < 7 {
                xor_blocks(
                    &buffer,
                    &message_in[dst..dst + 16],
                    &mut decrypted_message[dst..dst + 16],
                );
            } else {
                xor_blocks(&buffer, &MESSAGE_IV[mode], &mut decrypted_message[dst..dst + 16]);
            }
        }
    }

    decrypted_message
}

fn modified_md5(original_block_in: &[u8], key_in: &[u8; 16]) -> [u8; 16] {
    let mut block_in = [0u8; 64];
    block_in.copy_from_slice(&original_block_in[..64]);

    let key_words = [
        read_le_u32(key_in, 0),
        read_le_u32(key_in, 1),
        read_le_u32(key_in, 2),
        read_le_u32(key_in, 3),
    ];

    let mut a = key_words[0];
    let mut b = key_words[1];
    let mut c = key_words[2];
    let mut d = key_words[3];

    for i in 0..64usize {
        let j = if i < 16 {
            i
        } else if i < 32 {
            (5 * i + 1) % 16
        } else if i < 48 {
            (3 * i + 5) % 16
        } else {
            (7 * i) % 16
        };

        let input = u32::from_be_bytes([
            block_in[4 * j],
            block_in[4 * j + 1],
            block_in[4 * j + 2],
            block_in[4 * j + 3],
        ]);

        let z_base = a.wrapping_add(input).wrapping_add(MD5_SINE_K[i]);
        let f_val = if i < 16 {
            (b & c) | ((!b) & d)
        } else if i < 32 {
            (b & d) | (c & (!d))
        } else if i < 48 {
            b ^ c ^ d
        } else {
            c ^ (b | (!d))
        };

        let z = z_base.wrapping_add(f_val).rotate_left(MD5_SHIFT[i]).wrapping_add(b);
        let tmp = d;
        d = c;
        c = b;
        b = z;
        a = tmp;

        if i == 31 {
            let swap_words = |buf: &mut [u8; 64], idx_a: usize, idx_b: usize| {
                if idx_a != idx_b {
                    for k in 0..4 {
                        buf.swap(idx_a * 4 + k, idx_b * 4 + k);
                    }
                }
            };
            swap_words(&mut block_in, (a & 15) as usize, (b & 15) as usize);
            swap_words(&mut block_in, (c & 15) as usize, (d & 15) as usize);
            swap_words(&mut block_in, ((a >> 4) & 15) as usize, ((b >> 4) & 15) as usize);
            swap_words(&mut block_in, ((a >> 8) & 15) as usize, ((b >> 8) & 15) as usize);
            swap_words(&mut block_in, ((a >> 12) & 15) as usize, ((b >> 12) & 15) as usize);
        }
    }

    let mut out = [0u8; 16];
    write_le_u32(&mut out, 0, key_words[0].wrapping_add(a));
    write_le_u32(&mut out, 1, key_words[1].wrapping_add(b));
    write_le_u32(&mut out, 2, key_words[2].wrapping_add(c));
    write_le_u32(&mut out, 3, key_words[3].wrapping_add(d));
    out
}

#[inline]
fn rol8_u8(input: u8, count: u32) -> u8 {
    let c = count & 7;
    if c == 0 {
        input
    } else {
        input.rotate_left(c)
    }
}

fn sap_hash(block_in: &[u8]) -> [u8; 16] {
    let mut buffer0: [u8; 20] = [
        0x96, 0x5F, 0xC6, 0x53, 0xF8, 0x46, 0xCC, 0x18, 0xDF, 0xBE,
        0xB2, 0xF8, 0x38, 0xD7, 0xEC, 0x22, 0x03, 0xD1, 0x20, 0x8F,
    ];
    let mut buffer1 = [0u8; 210];
    let mut buffer2: [u8; 35] = [
        0x43, 0x54, 0x62, 0x7A, 0x18, 0xC3, 0xD6, 0xB3, 0x9A, 0x56,
        0xF6, 0x1C, 0x14, 0x3F, 0x0C, 0x1D, 0x3B, 0x36, 0x83, 0xB1,
        0x39, 0x51, 0x4A, 0xAA, 0x09, 0x3E, 0xFE, 0x44, 0xAF, 0xDE,
        0xC3, 0x20, 0x9D, 0x42, 0x3A,
    ];
    let mut buffer3 = [0u8; 132];
    let mut buffer4: [u8; 21] = [
        0xED, 0x25, 0xD1, 0xBB, 0xBC, 0x27, 0x9F, 0x02, 0xA2, 0xA9,
        0x11, 0x00, 0x0C, 0xB3, 0x52, 0xC0, 0xBD, 0xE3, 0x1B, 0x49,
        0xC7,
    ];
    let i0_index: [usize; 11] = [18, 22, 23, 0, 5, 19, 32, 31, 10, 21, 30];

    for i in 0..210usize {
        let in_word = read_le_u32(block_in, (i % 64) >> 2);
        let in_byte = ((in_word >> ((3 - (i % 4)) << 3)) & 0xff) as u8;
        buffer1[i] = in_byte;
    }

    for i in 0..840u32 {
        let x = buffer1[(i.wrapping_sub(155) as usize) % 210];
        let y = buffer1[(i.wrapping_sub(57) as usize) % 210];
        let z = buffer1[(i.wrapping_sub(13) as usize) % 210];
        let w = buffer1[(i as usize) % 210];
        buffer1[(i as usize) % 210] = rol8_u8(y, 5)
            .wrapping_add(rol8_u8(z, 3) ^ w)
            .wrapping_sub(rol8_u8(x, 7));
    }

    garble(
        &mut buffer0,
        &mut buffer1,
        &mut buffer2,
        &mut buffer3,
        &mut buffer4,
    );

    let mut key_out = [0xE1u8; 16];
    for i in 0..11usize {
        if i == 3 {
            key_out[i] = 0x3d;
        } else {
            key_out[i] = key_out[i].wrapping_add(buffer3[i0_index[i] * 4]);
        }
    }

    for i in 0..20usize {
        key_out[i % 16] ^= buffer0[i];
    }
    for i in 0..35usize {
        key_out[i % 16] ^= buffer2[i];
    }
    for i in 0..210usize {
        key_out[i % 16] ^= buffer1[i];
    }

    for _ in 0..16 {
        for i in 0..16u32 {
            let x = key_out[(i.wrapping_sub(7) as usize) % 16];
            let y = key_out[(i as usize) % 16];
            let z = key_out[(i.wrapping_sub(37) as usize) % 16];
            let w = key_out[(i.wrapping_sub(177) as usize) % 16];
            key_out[i as usize] = rol8_u8(x, 1) ^ y ^ rol8_u8(z, 6) ^ rol8_u8(w, 5);
        }
    }

    key_out
}

fn generate_session_key(old_sap: &[u8; 276], message_in: &[u8; 164]) -> [u8; 16] {
    let decrypted_message = decrypt_message(message_in);
    let mut new_sap = [0u8; 320];
    new_sap[0x000..0x011].copy_from_slice(&STATIC_SOURCE_1);
    new_sap[0x011..0x091].copy_from_slice(&decrypted_message);
    new_sap[0x091..0x111].copy_from_slice(&old_sap[0x80..0x100]);
    new_sap[0x111..0x140].copy_from_slice(&STATIC_SOURCE_2);

    let mut session_key = INITIAL_SESSION_KEY;
    for round in 0..5usize {
        let base = &new_sap[round * 64..(round + 1) * 64];
        let md5 = modified_md5(base, &session_key);
        session_key = sap_hash(base);
        for i in 0..4usize {
            let sum = read_le_u32(&session_key, i).wrapping_add(read_le_u32(&md5, i));
            write_le_u32(&mut session_key, i, sum);
        }
    }

    for i in (0..16).step_by(4) {
        session_key.swap(i, i + 3);
        session_key.swap(i + 1, i + 2);
    }

    for b in &mut session_key {
        *b ^= 121;
    }
    session_key
}

#[derive(Copy, Clone, Debug, Default)]
struct W(u32);

impl Add for W {
    type Output = W;
    #[inline]
    fn add(self, rhs: W) -> W {
        W(self.0.wrapping_add(rhs.0))
    }
}
impl Sub for W {
    type Output = W;
    #[inline]
    fn sub(self, rhs: W) -> W {
        W(self.0.wrapping_sub(rhs.0))
    }
}
impl Mul for W {
    type Output = W;
    #[inline]
    fn mul(self, rhs: W) -> W {
        W(self.0.wrapping_mul(rhs.0))
    }
}
impl Div for W {
    type Output = W;
    #[inline]
    fn div(self, rhs: W) -> W {
        W(self.0 / rhs.0)
    }
}
impl Rem for W {
    type Output = W;
    #[inline]
    fn rem(self, rhs: W) -> W {
        W(self.0 % rhs.0)
    }
}
impl BitAnd for W {
    type Output = W;
    #[inline]
    fn bitand(self, rhs: W) -> W {
        W(self.0 & rhs.0)
    }
}
impl BitOr for W {
    type Output = W;
    #[inline]
    fn bitor(self, rhs: W) -> W {
        W(self.0 | rhs.0)
    }
}
impl BitXor for W {
    type Output = W;
    #[inline]
    fn bitxor(self, rhs: W) -> W {
        W(self.0 ^ rhs.0)
    }
}
impl Not for W {
    type Output = W;
    #[inline]
    fn not(self) -> W {
        W(!self.0)
    }
}
impl Neg for W {
    type Output = W;
    #[inline]
    fn neg(self) -> W {
        W(self.0.wrapping_neg())
    }
}
impl Shl<W> for W {
    type Output = W;
    #[inline]
    fn shl(self, rhs: W) -> W {
        W(self.0.wrapping_shl(rhs.0))
    }
}
impl Shr<W> for W {
    type Output = W;
    #[inline]
    fn shr(self, rhs: W) -> W {
        W(self.0.wrapping_shr(rhs.0))
    }
}

#[inline]
fn rb(buf: &[u8], idx: W) -> W {
    W(buf[idx.0 as usize] as u32)
}

#[inline]
fn rol8(input: W, count: W) -> W {
    let b = input.0 & 0xff;
    let c = count.0 & 7;
    if c == 0 {
        W(b)
    } else {
        W(((b << c) & 0xff) | (b >> (8 - c)))
    }
}

#[inline]
fn rol8x(input: W, count: W) -> W {
    let b = input.0 & 0xff;
    let c = count.0;
    W((b << c) | (b >> (8 - c)))
}

#[inline]
fn weird_ror8(input: W, count: W) -> W {
    let c = count.0;
    if c == 0 {
        return W(0);
    }
    let b = input.0 & 0xff;
    W(((b >> c) & 0xff) | (b << (8 - c)))
}

#[inline]
fn weird_rol8(input: W, count: W) -> W {
    let c = count.0;
    if c == 0 {
        return W(0);
    }
    let b = input.0 & 0xff;
    W(((b << c) & 0xff) | (b >> (8 - c)))
}

#[inline]
fn weird_rol32(input: W, count: W) -> W {
    let c = count.0;
    if c == 0 {
        return W(0);
    }
    let b = input.0 & 0xff;
    W((b << c) ^ (b >> (8 - c)))
}

#[allow(non_snake_case, unused_parens, unused_assignments, clippy::identity_op)]
fn garble(
    buffer0: &mut [u8; 20],
    buffer1: &mut [u8; 210],
    buffer2: &mut [u8; 35],
    buffer3: &mut [u8; 132],
    buffer4: &mut [u8; 21],
) {
    let (mut tmp, mut tmp2, mut tmp3) = (W(0), W(0), W(0));
    let (mut A, mut B, mut C, mut D, mut E) = (W(0), W(0), W(0), W(0), W(0));
    let (mut M, mut J, mut G, mut F, mut H, mut K) = (W(0), W(0), W(0), W(0), W(0), W(0));
    let (mut R, mut S, mut T, mut U, mut V, mut W_var, mut X, mut Y, mut Z) =
        (W(0), W(0), W(0), W(0), W(0), W(0), W(0), W(0), W(0));
    buffer2[(W(12)).0 as usize] = (W(0x14) + (((rb(buffer1, W(64)) & W(92)) | ((rb(buffer1, W(99)) / W(3)) & W(35))) & rb(buffer4, rol8x(rb(buffer4, (rb(buffer1, W(206)) % W(21))),W(4)) % W(21)))).0 as u8;
    buffer1[(W(4)).0 as usize] = ((rb(buffer1, W(99)) / W(5)) * (rb(buffer1, W(99)) / W(5)) * W(2)).0 as u8;
    buffer2[(W(34)).0 as usize] = (W(0xb8)).0 as u8;
    { let idx = (W(153)).0 as usize; let v = ((rb(buffer2, rb(buffer1, W(203)) % W(35)) * rb(buffer2, rb(buffer1, W(203)) % W(35)) * rb(buffer1, W(190)))).0 as u8; buffer1[idx] ^= v; }
    { let idx = (W(3)).0 as usize; let v = ((((rb(buffer4, rb(buffer1, W(205)) % W(21))>>W(1)) & W(80)) | W(0xe6440))).0 as u8; buffer0[idx] = buffer0[idx].wrapping_sub(v); }
    buffer0[(W(16)).0 as usize] = (W(0x93)).0 as u8;
    buffer0[(W(13)).0 as usize] = (W(0x62)).0 as u8;
    { let idx = (W(33)).0 as usize; let v = ((rb(buffer4, rb(buffer1, W(36)) % W(21)) & W(0xf6))).0 as u8; buffer1[idx] = buffer1[idx].wrapping_sub(v); }
    tmp2 = rb(buffer2, rb(buffer1, W(67)) % W(35));
    buffer2[(W(12)).0 as usize] = (W(0x07)).0 as u8;
    tmp = rb(buffer0, rb(buffer1, W(181)) % W(20));
    { let idx = (W(2)).0 as usize; let v = (W(3136)).0 as u8; buffer1[idx] = buffer1[idx].wrapping_sub(v); }
    buffer0[(W(19)).0 as usize] = (rb(buffer4, rb(buffer1, W(58)) % W(21))).0 as u8;
    buffer3[(W(0)).0 as usize] = (W(92) - rb(buffer2, rb(buffer1, W(32)) % W(35))).0 as u8;
    buffer3[(W(4)).0 as usize] = (rb(buffer2, rb(buffer1, W(15)) % W(35)) + W(0x9e)).0 as u8;
    { let idx = (W(34)).0 as usize; let v = ((rb(buffer4, ((rb(buffer2, rb(buffer1, W(15)) % W(35)) + W(0x9e)) & W(0xff)) % W(21)) / W(5))).0 as u8; buffer1[idx] = buffer1[idx].wrapping_add(v); }
    { let idx = (W(19)).0 as usize; let v = (W(0xfffffee6) - ((rb(buffer0, rb(buffer3, W(4)) % W(20))>>W(1)) & W(102))).0 as u8; buffer0[idx] = buffer0[idx].wrapping_add(v); }
    buffer1[(W(15)).0 as usize] = ((W(3)*(((rb(buffer1, W(72)) >> (rb(buffer4, rb(buffer1, W(190)) % W(21)) & W(7))) ^ (rb(buffer1, W(72)) << ((W(7) - (rb(buffer4, rb(buffer1, W(190)) % W(21))-W(1))&W(7))))) - (W(3)*rb(buffer4, rb(buffer1, W(126)) % W(21))))) ^ rb(buffer1, W(15))).0 as u8;
    { let idx = (W(15)).0 as usize; let v = (rb(buffer2, rb(buffer1, W(181)) % W(35)) * rb(buffer2, rb(buffer1, W(181)) % W(35)) * rb(buffer2, rb(buffer1, W(181)) % W(35))).0 as u8; buffer0[idx] ^= v; }
    { let idx = (W(4)).0 as usize; let v = (rb(buffer1, W(202))/W(3)).0 as u8; buffer2[idx] ^= v; }
    A = W(92) - rb(buffer0, rb(buffer3, W(0)) % W(20));
    E = (A & W(0xc6)) | (!rb(buffer1, W(105)) & W(0xc6)) | (A & (!rb(buffer1, W(105))));
    { let idx = (W(1)).0 as usize; let v = ((E*E*E)).0 as u8; buffer2[idx] = buffer2[idx].wrapping_add(v); }
    { let idx = (W(19)).0 as usize; let v = (((W(224) | (rb(buffer4, rb(buffer1, W(92)) % W(21)) & W(27))) * rb(buffer2, rb(buffer1, W(41)) % W(35))) / W(3)).0 as u8; buffer0[idx] ^= v; }
    { let idx = (W(140)).0 as usize; let v = (weird_ror8(W(92), rb(buffer1, W(5)) & W(7))).0 as u8; buffer1[idx] = buffer1[idx].wrapping_add(v); }
    { let idx = (W(12)).0 as usize; let v = (((((!rb(buffer1, W(4))) ^ rb(buffer2, rb(buffer1, W(12)) % W(35))) | rb(buffer1, W(182))) & W(192)) | (((!rb(buffer1, W(4))) ^ rb(buffer2, rb(buffer1, W(12)) % W(35))) & rb(buffer1, W(182)))).0 as u8; buffer2[idx] = buffer2[idx].wrapping_add(v); }
    { let idx = (W(36)).0 as usize; let v = (W(125)).0 as u8; buffer1[idx] = buffer1[idx].wrapping_add(v); }
    buffer1[(W(124)).0 as usize] = (rol8x((((W(74) & rb(buffer1, W(138))) | ((W(74) | rb(buffer1, W(138))) & rb(buffer0, W(15)))) & rb(buffer0, rb(buffer1, W(43)) % W(20))) | (((W(74) & rb(buffer1, W(138))) | ((W(74) | rb(buffer1, W(138))) & rb(buffer0, W(15))) | rb(buffer0, rb(buffer1, W(43)) % W(20))) & W(95)), W(4))).0 as u8;
    buffer3[(W(8)).0 as usize] = (((((rb(buffer0, rb(buffer3, W(4)) % W(20)) & W(95))) & ((rb(buffer4, rb(buffer1, W(68)) % W(21)) & W(46)) << W(1))) | W(16)) ^ W(92)).0 as u8;
    A = rb(buffer1, W(177)) + rb(buffer4, rb(buffer1, W(79)) % W(21));
    D = (((A >> W(1)) | ((W(3) * rb(buffer1, W(148))) / W(5))) & rb(buffer2, W(1))) | ((A >> W(1)) & ((W(3) * rb(buffer1, W(148)))/W(5)));
    buffer3[(W(12)).0 as usize] = (((-W(34) - D))).0 as u8;
    A = W(8) - ((rb(buffer2, W(22)) & W(7)));
    B = (rb(buffer1, W(33)) >> (A & W(7)));
    C = rb(buffer1, W(33)) << (rb(buffer2, W(22)) & W(7));
    { let idx = (W(16)).0 as usize; let v = (((rb(buffer2, rb(buffer3, W(0)) % W(35)) & W(159)) | rb(buffer0, rb(buffer3, W(4)) % W(20)) | W(8)) - ((B^C) | W(128))).0 as u8; buffer2[idx] = buffer2[idx].wrapping_add(v); }
    { let idx = (W(14)).0 as usize; let v = (rb(buffer2, rb(buffer3, W(12)) % W(35))).0 as u8; buffer0[idx] ^= v; }
    A = weird_rol8(rb(buffer4, rb(buffer0, rb(buffer1, W(201)) % W(20)) % W(21)), ((rb(buffer2, rb(buffer1, W(112)) % W(35)) << W(1)) & W(7)));
    D = (rb(buffer0, rb(buffer1, W(208)) % W(20)) & W(131)) | (rb(buffer0, rb(buffer1, W(164)) % W(20)) & W(124));
    { let idx = (W(19)).0 as usize; let v = ((A & (D/W(5))) | ((A | (D/W(5))) & W(37))).0 as u8; buffer1[idx] = buffer1[idx].wrapping_add(v); }
    buffer2[(W(8)).0 as usize] = (weird_ror8(W(140), ((rb(buffer4, rb(buffer1, W(45)) % W(21)) + W(92)) * (rb(buffer4, rb(buffer1, W(45)) % W(21)) + W(92))) & W(7))).0 as u8;
    buffer1[(W(190)).0 as usize] = (W(56)).0 as u8;
    { let idx = (W(8)).0 as usize; let v = (rb(buffer3, W(0))).0 as u8; buffer2[idx] ^= v; }
    buffer1[(W(53)).0 as usize] = (!((rb(buffer0, rb(buffer1, W(83)) % W(20)) | W(204))/W(5))).0 as u8;
    { let idx = (W(13)).0 as usize; let v = (rb(buffer0, rb(buffer1, W(41)) % W(20))).0 as u8; buffer0[idx] = buffer0[idx].wrapping_add(v); }
    buffer0[(W(10)).0 as usize] = (((rb(buffer2, rb(buffer3, W(0)) % W(35)) & rb(buffer1, W(2))) | ((rb(buffer2, rb(buffer3, W(0)) % W(35)) | rb(buffer1, W(2))) & rb(buffer3, W(12)))) / W(15)).0 as u8;
    A = (((W(56) | (rb(buffer4, rb(buffer1, W(2)) % W(21)) & W(68))) | rb(buffer2, rb(buffer3, W(8)) % W(35))) & W(42)) | (((rb(buffer4, rb(buffer1, W(2)) % W(21)) & W(68)) | W(56)) & rb(buffer2, rb(buffer3, W(8)) % W(35)));
    buffer3[(W(16)).0 as usize] = ((A*A) + W(110)).0 as u8;
    buffer3[(W(20)).0 as usize] = (W(202) - rb(buffer3, W(16))).0 as u8;
    buffer3[(W(24)).0 as usize] = (rb(buffer1, W(151))).0 as u8;
    { let idx = (W(13)).0 as usize; let v = (rb(buffer4, rb(buffer3, W(0)) % W(21))).0 as u8; buffer2[idx] ^= v; }
    B = ((rb(buffer2, rb(buffer1, W(179)) % W(35)) - W(38)) & W(177)) | (rb(buffer3, W(12)) & W(177));
    C = ((rb(buffer2, rb(buffer1, W(179)) % W(35)) - W(38))) & rb(buffer3, W(12));
    buffer3[(W(28)).0 as usize] = (W(30) + ((B | C) * (B | C))).0 as u8;
    buffer3[(W(32)).0 as usize] = (rb(buffer3, W(28)) + W(62)).0 as u8;
    A = ((rb(buffer3, W(20)) + (rb(buffer3, W(0)) & W(74))) | !rb(buffer4, rb(buffer3, W(0)) % W(21))) & W(121);
    B = ((rb(buffer3, W(20)) + (rb(buffer3, W(0)) & W(74))) & !rb(buffer4, rb(buffer3, W(0)) % W(21)));
    tmp3 = (A|B);
    C = ((((A|B) ^ W(0xffffffa6)) | rb(buffer3, W(0))) & W(4)) | (((A|B) ^ W(0xffffffa6)) & rb(buffer3, W(0)));
    buffer1[(W(47)).0 as usize] = ((rb(buffer2, rb(buffer1, W(89)) % W(35)) + C) ^ rb(buffer1, W(47))).0 as u8;
    buffer3[(W(36)).0 as usize] = (((rol8((tmp & W(179)) + W(68), W(2)) & rb(buffer0, W(3))) | (tmp2 & !rb(buffer0, W(3)))) - W(15)).0 as u8;
    { let idx = (W(123)).0 as usize; let v = (W(221)).0 as u8; buffer1[idx] ^= v; }
    A = ((rb(buffer4, rb(buffer3, W(0)) % W(21))) / W(3)) - rb(buffer2, rb(buffer3, W(4)) % W(35));
    C = (((rb(buffer3, W(0)) & W(163)) + W(92)) & W(246)) | (rb(buffer3, W(0)) & W(92));
    E = ((C | rb(buffer3, W(24))) & W(54)) | (C & rb(buffer3, W(24)));
    buffer3[(W(40)).0 as usize] = (A - E).0 as u8;
    buffer3[(W(44)).0 as usize] = (tmp3 ^ W(81) ^ (((rb(buffer3, W(0)) >> W(1)) & W(101)) + W(26))).0 as u8;
    buffer3[(W(48)).0 as usize] = (rb(buffer2, rb(buffer3, W(4)) % W(35)) & W(27)).0 as u8;
    buffer3[(W(52)).0 as usize] = (W(27)).0 as u8;
    buffer3[(W(56)).0 as usize] = (W(199)).0 as u8;
    buffer3[(W(64)).0 as usize] = (rb(buffer3, W(4)) + (((((((rb(buffer3, W(40)) | rb(buffer3, W(24))) & W(177)) | (rb(buffer3, W(40)) & rb(buffer3, W(24)))) & ((((rb(buffer4, rb(buffer3, W(0)) % W(20)) & W(177)) | W(176))) | ((rb(buffer4, rb(buffer3, W(0)) % W(21))) & !W(3)))) | ((((rb(buffer3, W(40)) & rb(buffer3, W(24))) | ((rb(buffer3, W(40)) | rb(buffer3, W(24))) & W(177))) & W(199)) | ((((rb(buffer4, rb(buffer3, W(0)) % W(21)) & W(1)) + W(176)) | (rb(buffer4, rb(buffer3, W(0)) % W(21)) & !W(3))) & rb(buffer3, W(56))))) & (!rb(buffer3, W(52)))) | rb(buffer3, W(48)))).0 as u8;
    { let idx = (W(33)).0 as usize; let v = (rb(buffer1, W(26))).0 as u8; buffer2[idx] ^= v; }
    { let idx = (W(106)).0 as usize; let v = (rb(buffer3, W(20)) ^ W(133)).0 as u8; buffer1[idx] ^= v; }
    buffer2[(W(30)).0 as usize] = (((rb(buffer3, W(64)) / W(3)) - (W(275) | (rb(buffer3, W(0)) & W(247)))) ^ rb(buffer0, rb(buffer1, W(122)) % W(20))).0 as u8;
    buffer1[(W(22)).0 as usize] = ((rb(buffer2, rb(buffer1, W(90)) % W(35)) & W(95)) | W(68)).0 as u8;
    A = (rb(buffer4, rb(buffer3, W(36)) % W(21)) & W(184)) | (rb(buffer2, rb(buffer3, W(44)) % W(35)) & !W(184));
    { let idx = (W(18)).0 as usize; let v = (((A*A*A) >> W(1))).0 as u8; buffer2[idx] = buffer2[idx].wrapping_add(v); }
    { let idx = (W(5)).0 as usize; let v = (rb(buffer4, rb(buffer1, W(92)) % W(21))).0 as u8; buffer2[idx] = buffer2[idx].wrapping_sub(v); }
    A = (((rb(buffer1, W(41)) & !W(24))|(rb(buffer2, rb(buffer1, W(183)) % W(35)) & W(24))) & (rb(buffer3, W(16)) + W(53))) | (rb(buffer3, W(20)) & rb(buffer2, rb(buffer3, W(20)) % W(35)));
    B = (rb(buffer1, W(17)) & (!rb(buffer3, W(44)))) | (rb(buffer0, rb(buffer1, W(59)) % W(20)) & rb(buffer3, W(44)));
    { let idx = (W(18)).0 as usize; let v = ((A*B)).0 as u8; buffer2[idx] ^= v; }
    A = weird_ror8(rb(buffer1, W(11)), rb(buffer2, rb(buffer1, W(28)) % W(35)) & W(7)) & W(7);
    B = (((rb(buffer0, rb(buffer1, W(93)) % W(20)) & !rb(buffer0, W(14))) | (rb(buffer0, W(14)) & W(150))) & !W(28)) | (rb(buffer1, W(7)) & W(28));
    buffer2[(W(22)).0 as usize] = ((((((B | weird_rol8(rb(buffer2, rb(buffer3, W(0)) % W(35)), A)) & rb(buffer2, W(33))) | (B & weird_rol8(rb(buffer2, rb(buffer3, W(0)) % W(35)), A))) + W(74)) & W(0xff))).0 as u8;
    A = rb(buffer4, (rb(buffer0, rb(buffer1, W(39)) % W(20)) ^ W(217)) % W(21));
    { let idx = (W(15)).0 as usize; let v = (((((rb(buffer3, W(20)) | rb(buffer3, W(0))) & W(214)) | (rb(buffer3, W(20)) & rb(buffer3, W(0)))) & A) | ((((rb(buffer3, W(20)) | rb(buffer3, W(0))) & W(214)) | (rb(buffer3, W(20)) & rb(buffer3, W(0))) | A) & rb(buffer3, W(32)))).0 as u8; buffer0[idx] = buffer0[idx].wrapping_sub(v); }
    B = (((rb(buffer2, rb(buffer1, W(57)) % W(35)) & rb(buffer0, rb(buffer3, W(64)) % W(20))) | ((rb(buffer0, rb(buffer3, W(64)) % W(20)) | rb(buffer2, rb(buffer1, W(57)) % W(35))) & W(95)) | (rb(buffer3, W(64)) & W(45)) | W(82)) & W(32));
    C = ((rb(buffer2, rb(buffer1, W(57)) % W(35)) & rb(buffer0, rb(buffer3, W(64)) % W(20))) | ((rb(buffer2, rb(buffer1, W(57)) % W(35)) | rb(buffer0, rb(buffer3, W(64)) % W(20))) & W(95))) & ((rb(buffer3, W(64)) & W(45)) | W(82));
    D = ((((rb(buffer3, W(0))/W(3)) - (rb(buffer3, W(64))|rb(buffer1, W(22))))) ^ (rb(buffer3, W(28)) + W(62)) ^ ((B|C)));
    T = rb(buffer0, (D & W(0xff)) % W(20));
    buffer3[(W(68)).0 as usize] = ((rb(buffer0, rb(buffer1, W(99)) % W(20)) * rb(buffer0, rb(buffer1, W(99)) % W(20)) * rb(buffer0, rb(buffer1, W(99)) % W(20)) * rb(buffer0, rb(buffer1, W(99)) % W(20))) | rb(buffer2, rb(buffer3, W(64)) % W(35))).0 as u8;
    U = rb(buffer0, rb(buffer1, W(50)) % W(20));
    W_var = rb(buffer2, rb(buffer1, W(138)) % W(35));
    X = rb(buffer4, rb(buffer1, W(39)) % W(21));
    Y = rb(buffer0, rb(buffer1, W(4)) % W(20));
    Z = rb(buffer4, rb(buffer1, W(202)) % W(21));
    V = rb(buffer0, rb(buffer1, W(151)) % W(20));
    S = rb(buffer2, rb(buffer1, W(14)) % W(35));
    R = rb(buffer0, rb(buffer1, W(145)) % W(20));
    A = (rb(buffer2, rb(buffer3, W(68)) % W(35)) & rb(buffer0, rb(buffer1, W(209)) % W(20))) | ((rb(buffer2, rb(buffer3, W(68)) % W(35)) | rb(buffer0, rb(buffer1, W(209)) % W(20))) & W(24));
    B = weird_rol8(rb(buffer4, rb(buffer1, W(127)) % W(21)), rb(buffer2, rb(buffer3, W(68)) % W(35)) & W(7));
    C = (A & rb(buffer0, W(10))) | (B & !rb(buffer0, W(10)));
    D = W(7) ^ (rb(buffer4, rb(buffer2, rb(buffer3, W(36)) % W(35)) % W(21)) << W(1));
    buffer3[(W(72)).0 as usize] = ((C & W(71)) | (D & !W(71))).0 as u8;
    { let idx = (W(2)).0 as usize; let v = ((((rb(buffer0, rb(buffer3, W(20)) % W(20)) << W(1)) & W(159)) | (rb(buffer4, rb(buffer1, W(190)) % W(21)) & !W(159))) & ((((rb(buffer4, rb(buffer3, W(64)) % W(21)) & W(110)) | (rb(buffer0, rb(buffer1, W(25)) % W(20)) & !W(110))) & !W(150)) | (rb(buffer1, W(25)) & W(150)))).0 as u8; buffer2[idx] = buffer2[idx].wrapping_add(v); }
    { let idx = (W(14)).0 as usize; let v = (((rb(buffer2, rb(buffer3, W(20)) % W(35)) & (rb(buffer3, W(72)) ^ rb(buffer2, rb(buffer1, W(100)) % W(35)))) & !W(34)) | (rb(buffer1, W(97)) & W(34))).0 as u8; buffer2[idx] = buffer2[idx].wrapping_sub(v); }
    buffer0[(W(17)).0 as usize] = (W(115)).0 as u8;
    { let idx = (W(23)).0 as usize; let v = (((((((rb(buffer4, rb(buffer1, W(17)) % W(21)) | rb(buffer0, rb(buffer3, W(20)) % W(20))) & rb(buffer3, W(72))) | (rb(buffer4, rb(buffer1, W(17)) % W(21)) & rb(buffer0, rb(buffer3, W(20)) % W(20)))) & (rb(buffer1, W(50))/W(3))) | ((((rb(buffer4, rb(buffer1, W(17)) % W(21)) | rb(buffer0, rb(buffer3, W(20)) % W(20))) & rb(buffer3, W(72))) | (rb(buffer4, rb(buffer1, W(17)) % W(21)) & rb(buffer0, rb(buffer3, W(20)) % W(20))) | (rb(buffer1, W(50)) / W(3))) & W(246))) << W(1))).0 as u8; buffer1[idx] ^= v; }
    buffer0[(W(13)).0 as usize] = (((((((rb(buffer0, rb(buffer3, W(40)) % W(20)) | rb(buffer1, W(10))) & W(82)) | (rb(buffer0, rb(buffer3, W(40)) % W(20)) & rb(buffer1, W(10)))) & W(209)) | ((rb(buffer0, rb(buffer1, W(39)) % W(20)) << W(1)) & W(46))) >> W(1))).0 as u8;
    { let idx = (W(33)).0 as usize; let v = (rb(buffer1, W(113)) & W(9)).0 as u8; buffer2[idx] = buffer2[idx].wrapping_sub(v); }
    { let idx = (W(28)).0 as usize; let v = (((((W(2) | (rb(buffer1, W(110)) & W(222))) >> W(1)) & !W(223)) | (rb(buffer3, W(20)) & W(223)))).0 as u8; buffer2[idx] = buffer2[idx].wrapping_sub(v); }
    J = weird_rol8((V | Z), (U & W(7)));
    A = (rb(buffer2, W(16)) & T) | (W_var & (!rb(buffer2, W(16))));
    B = (rb(buffer1, W(33)) & W(17)) | (X & !W(17));
    E = ((Y | ((A+B) / W(5))) & W(147)) | (Y & ((A+B) / W(5)));
    M = (rb(buffer3, W(40)) & rb(buffer4, ((rb(buffer3, W(8)) + J + E) & W(0xff)) % W(21))) | ((rb(buffer3, W(40)) | rb(buffer4, ((rb(buffer3, W(8)) + J + E) & W(0xff)) % W(21))) & rb(buffer2, W(23)));
    buffer0[(W(15)).0 as usize] = ((((rb(buffer4, rb(buffer3, W(20)) % W(21)) - W(48)) & (!rb(buffer1, W(184)))) | ((rb(buffer4, rb(buffer3, W(20)) % W(21)) - W(48)) & W(189)) | (W(189) & !rb(buffer1, W(184)))) & (M*M*M)).0 as u8;
    { let idx = (W(22)).0 as usize; let v = (rb(buffer1, W(183))).0 as u8; buffer2[idx] = buffer2[idx].wrapping_add(v); }
    buffer3[(W(76)).0 as usize] = ((W(3) * rb(buffer4, rb(buffer1, W(1)) % W(21))) ^ rb(buffer3, W(0))).0 as u8;
    A = rb(buffer2, ((rb(buffer3, W(8)) + (J + E)) & W(0xff)) % W(35));
    F = (((rb(buffer4, rb(buffer1, W(178)) % W(21)) & A) | ((rb(buffer4, rb(buffer1, W(178)) % W(21)) | A) & W(209))) * rb(buffer0, rb(buffer1, W(13)) % W(20))) * (rb(buffer4, rb(buffer1, W(26)) % W(21)) >> W(1));
    G = (F + W(0x733ffff9)) * W(198) - (((F + W(0x733ffff9)) * W(396) + W(212)) & W(212)) + W(85);
    buffer3[(W(80)).0 as usize] = (rb(buffer3, W(36)) + (G ^ W(148)) + ((G ^ W(107)) << W(1)) - W(127)).0 as u8;
    buffer3[(W(84)).0 as usize] = (((rb(buffer2, rb(buffer3, W(64)) % W(35))) & W(245)) | (rb(buffer2, rb(buffer3, W(20)) % W(35)) & W(10))).0 as u8;
    A = rb(buffer0, rb(buffer3, W(68)) % W(20)) | W(81);
    { let idx = (W(18)).0 as usize; let v = (((A*A*A) & !rb(buffer0, W(15))) | ((rb(buffer3, W(80)) / W(15)) & rb(buffer0, W(15)))).0 as u8; buffer2[idx] = buffer2[idx].wrapping_sub(v); }
    buffer3[(W(88)).0 as usize] = (rb(buffer3, W(8)) + J + E - rb(buffer0, rb(buffer1, W(160)) % W(20)) + (rb(buffer4, rb(buffer0, ((rb(buffer3, W(8)) + J + E) & W(255)) % W(20)) % W(21)) / W(3))).0 as u8;
    B = ((R ^ rb(buffer3, W(72))) & !W(198)) | ((S * S) & W(198));
    F = (rb(buffer4, rb(buffer1, W(69)) % W(21)) & rb(buffer1, W(172))) | ((rb(buffer4, rb(buffer1, W(69)) % W(21)) | rb(buffer1, W(172)) ) & ((rb(buffer3, W(12)) - B) + W(77)));
    buffer0[(W(16)).0 as usize] = (W(147) - ((rb(buffer3, W(72)) & ((F & W(251)) | W(1))) | (((F & W(250)) | rb(buffer3, W(72))) & W(198)))).0 as u8;
    C = (rb(buffer4, rb(buffer1, W(168)) % W(21)) & rb(buffer0, rb(buffer1, W(29)) % W(20)) & W(7)) | ((rb(buffer4, rb(buffer1, W(168)) % W(21)) | rb(buffer0, rb(buffer1, W(29)) % W(20))) & W(6));
    F = (rb(buffer4, rb(buffer1, W(155)) % W(21)) & rb(buffer1, W(105))) | ((rb(buffer4, rb(buffer1, W(155)) % W(21)) | rb(buffer1, W(105))) & W(141));
    { let idx = (W(3)).0 as usize; let v = (rb(buffer4, weird_rol32(F, C) % W(21))).0 as u8; buffer0[idx] = buffer0[idx].wrapping_sub(v); }
    buffer1[(W(5)).0 as usize] = (weird_ror8(rb(buffer0, W(12)), ((rb(buffer0, rb(buffer1, W(61)) % W(20)) / W(5)) & W(7))) ^ (((!rb(buffer2, rb(buffer3, W(84)) % W(35))) & W(0xffffffff)) / W(5))).0 as u8;
    { let idx = (W(198)).0 as usize; let v = (rb(buffer1, W(3))).0 as u8; buffer1[idx] = buffer1[idx].wrapping_add(v); }
    A = (W(162) | rb(buffer2, rb(buffer3, W(64)) % W(35)));
    { let idx = (W(164)).0 as usize; let v = (((A*A)/W(5))).0 as u8; buffer1[idx] = buffer1[idx].wrapping_add(v); }
    G = weird_ror8(W(139), (rb(buffer3, W(80)) & W(7)));
    C = ((rb(buffer4, rb(buffer3, W(64)) % W(21)) * rb(buffer4, rb(buffer3, W(64)) % W(21)) * rb(buffer4, rb(buffer3, W(64)) % W(21))) & W(95)) | (rb(buffer0, rb(buffer3, W(40)) % W(20)) & !W(95));
    buffer3[(W(92)).0 as usize] = ((G & W(12)) | (rb(buffer0, rb(buffer3, W(20)) % W(20)) & W(12)) | (G & rb(buffer0, rb(buffer3, W(20)) % W(20))) | C).0 as u8;
    { let idx = (W(12)).0 as usize; let v = (((rb(buffer1, W(103)) & W(32)) | (rb(buffer3, W(92)) & ((rb(buffer1, W(103)) | W(60)))) | W(16))/W(3)).0 as u8; buffer2[idx] = buffer2[idx].wrapping_add(v); }
    buffer3[(W(96)).0 as usize] = (rb(buffer1, W(143))).0 as u8;
    buffer3[(W(100)).0 as usize] = (W(27)).0 as u8;
    buffer3[(W(104)).0 as usize] = ((((rb(buffer3, W(40)) & !rb(buffer2, W(8))) | (rb(buffer1, W(35)) & rb(buffer2, W(8)))) & rb(buffer3, W(64))) ^ W(119)).0 as u8;
    buffer3[(W(108)).0 as usize] = (W(238) & ((((rb(buffer3, W(40)) & !rb(buffer2, W(8))) | (rb(buffer1, W(35)) & rb(buffer2, W(8)))) & rb(buffer3, W(64))) << W(1))).0 as u8;
    buffer3[(W(112)).0 as usize] = ((!rb(buffer3, W(64)) & (rb(buffer3, W(84)) / W(3))) ^ W(49)).0 as u8;
    buffer3[(W(116)).0 as usize] = (W(98) & ((!rb(buffer3, W(64)) & (rb(buffer3, W(84)) / W(3))) << W(1))).0 as u8;
    A = (rb(buffer1, W(35)) & rb(buffer2, W(8))) | (rb(buffer3, W(40)) & !rb(buffer2, W(8)));
    B = (A & rb(buffer3, W(64))) | (((rb(buffer3, W(84)) / W(3)) & !rb(buffer3, W(64))));
    buffer1[(W(143)).0 as usize] = (rb(buffer3, W(96)) - ((B & (W(86) + ((rb(buffer1, W(172)) & W(64)) >> W(1)))) | (((((rb(buffer1, W(172)) & W(65)) >> W(1)) ^ W(86)) | ((!rb(buffer3, W(64)) & (rb(buffer3, W(84)) / W(3))) | (((rb(buffer3, W(40)) & !rb(buffer2, W(8))) | (rb(buffer1, W(35)) & rb(buffer2, W(8)))) & rb(buffer3, W(64))))) & rb(buffer3, W(100))))).0 as u8;
    buffer2[(W(29)).0 as usize] = (W(162)).0 as u8;
    A = ((((rb(buffer4, rb(buffer3, W(88)) % W(21))) & W(160)) | (rb(buffer0, rb(buffer1, W(125)) % W(20)) & W(95))) >> W(1));
    B = rb(buffer2, rb(buffer1, W(149)) % W(35)) ^ (rb(buffer1, W(43)) * rb(buffer1, W(43)));
    { let idx = (W(15)).0 as usize; let v = ((B&A) | ((A|B) & W(115))).0 as u8; buffer0[idx] = buffer0[idx].wrapping_add(v); }
    buffer3[(W(120)).0 as usize] = (rb(buffer3, W(64)) - rb(buffer0, rb(buffer3, W(40)) % W(20))).0 as u8;
    buffer1[(W(95)).0 as usize] = (rb(buffer4, rb(buffer3, W(20)) % W(21))).0 as u8;
    A = weird_ror8(rb(buffer2, rb(buffer3, W(80)) % W(35)), (rb(buffer2, rb(buffer1, W(17)) % W(35)) * rb(buffer2, rb(buffer1, W(17)) % W(35)) * rb(buffer2, rb(buffer1, W(17)) % W(35))) & W(7));
    { let idx = (W(7)).0 as usize; let v = ((A*A)).0 as u8; buffer0[idx] = buffer0[idx].wrapping_sub(v); }
    buffer2[(W(8)).0 as usize] = (rb(buffer2, W(8)) - rb(buffer1, W(184)) + (rb(buffer4, rb(buffer1, W(202)) % W(21)) * rb(buffer4, rb(buffer1, W(202)) % W(21)) * rb(buffer4, rb(buffer1, W(202)) % W(21)))).0 as u8;
    buffer0[(W(16)).0 as usize] = ((rb(buffer2, rb(buffer1, W(102)) % W(35)) << W(1)) & W(132)).0 as u8;
    buffer3[(W(124)).0 as usize] = ((rb(buffer4, rb(buffer3, W(40)) % W(21)) >> W(1)) ^ rb(buffer3, W(68))).0 as u8;
    { let idx = (W(7)).0 as usize; let v = ((rb(buffer0, rb(buffer1, W(191)) % W(20)) - (((rb(buffer4, rb(buffer1, W(80)) % W(21)) << W(1)) & !W(177)) | (rb(buffer4, rb(buffer4, rb(buffer3, W(88)) % W(21)) % W(21)) & W(177))))).0 as u8; buffer0[idx] = buffer0[idx].wrapping_sub(v); }
    buffer0[(W(6)).0 as usize] = (rb(buffer0, rb(buffer1, W(119)) % W(20))).0 as u8;
    A = (rb(buffer4, rb(buffer1, W(190)) % W(21)) & !W(209)) | (rb(buffer1, W(118)) & W(209));
    B = rb(buffer0, rb(buffer3, W(120)) % W(20)) * rb(buffer0, rb(buffer3, W(120)) % W(20));
    buffer0[(W(12)).0 as usize] = ((rb(buffer0, rb(buffer3, W(84)) % W(20)) ^ (rb(buffer2, rb(buffer1, W(71)) % W(35)) + rb(buffer2, rb(buffer1, W(15)) % W(35)))) & ((A & B) | ((A | B) & W(27)))).0 as u8;
    B = (rb(buffer1, W(32)) & rb(buffer2, rb(buffer3, W(88)) % W(35))) | ((rb(buffer1, W(32)) | rb(buffer2, rb(buffer3, W(88)) % W(35))) & W(23));
    D = (((rb(buffer4, rb(buffer1, W(57)) % W(21)) * W(231)) & W(169)) | (B & W(86)));
    F = (((rb(buffer0, rb(buffer1, W(82)) % W(20)) & !W(29)) | (rb(buffer4, rb(buffer3, W(124)) % W(21)) & W(29))) & W(190)) | (rb(buffer4, (D/W(5)) % W(21)) & !W(190));
    H = rb(buffer0, rb(buffer3, W(40)) % W(20)) * rb(buffer0, rb(buffer3, W(40)) % W(20)) * rb(buffer0, rb(buffer3, W(40)) % W(20));
    K = (H & rb(buffer1, W(82))) | (H & W(92)) | (rb(buffer1, W(82)) & W(92));
    buffer3[(W(128)).0 as usize] = (((F & K) | ((F | K) & W(192))) ^ (D/W(5))).0 as u8;
    { let idx = (W(25)).0 as usize; let v = (((rb(buffer0, rb(buffer3, W(120)) % W(20)) << W(1)) * rb(buffer1, W(5))) - (weird_rol8(rb(buffer3, W(76)), (rb(buffer4, rb(buffer3, W(124)) % W(21)) & W(7))) & (rb(buffer3, W(20)) + W(110)))).0 as u8; buffer2[idx] ^= v; }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_playfair_fp_setup_handshake_m1_to_m4() {
        let mut session = PlayFairSession::new();
        for mode in 0u8..=3u8 {
            let mut m1 = [0u8; 16];
            m1[0..4].copy_from_slice(b"FPLY");
            m1[4..8].copy_from_slice(&[0x03, 0x01, 0x01, 0x00]);
            m1[14] = mode;
            let m2 = session.handle_fp_setup(&m1).expect("M2 response");
            assert_eq!(m2.len(), 142);
            assert_eq!(&m2[0..4], b"FPLY");
            assert_eq!(m2[13], mode);
        }

        let mut m3 = [0u8; 164];
        m3[0..12].copy_from_slice(b"FPLY\x03\x01\x03\x00\x00\x00\x00\x94");
        m3[12] = 3;
        for i in 13..164 {
            m3[i] = (i as u8).wrapping_mul(17).wrapping_add(5);
        }
        let m4 = session.handle_fp_setup(&m3).expect("M4 response");
        assert_eq!(m4.len(), 32);
        assert_eq!(&m4[0..12], &FPLY_M4_HEADER);
        assert_eq!(&m4[12..32], &m3[144..164]);
        assert_eq!(session.m3, Some(m3));
    }

    #[test]
    fn test_playfair_decrypt_matches_libairplay_oracle_all_modes() {
        let vectors: &[(u8, u32, [u8; 16])] = &[
        (0u8, 0x9e3779b9u32, [0x78, 0x81, 0xac, 0xd6, 0xfd, 0xbb, 0x29, 0xce, 0x54, 0x55, 0x58, 0xc3, 0x2f, 0xba, 0x81, 0x13]),
        (1u8, 0x3c6ef372u32, [0x16, 0x9a, 0x6f, 0xd7, 0xdd, 0xc2, 0x65, 0xdd, 0x87, 0xe4, 0xf0, 0xc9, 0xe2, 0x78, 0xd7, 0xfd]),
        (2u8, 0xdaa66d2bu32, [0xaf, 0xd3, 0xf2, 0x81, 0x6d, 0xcb, 0x75, 0xcd, 0x3f, 0xff, 0xfd, 0x39, 0xca, 0xea, 0x6a, 0x81]),
        (3u8, 0x78dde6e4u32, [0x0d, 0xe4, 0xe7, 0x96, 0x76, 0xc6, 0x1c, 0x4b, 0x91, 0xf9, 0x80, 0xd0, 0xe8, 0x5d, 0x24, 0xa8]),
        (0u8, 0x1715609du32, [0xfb, 0xd1, 0x04, 0x5e, 0xc2, 0xef, 0x6b, 0x20, 0x90, 0xf2, 0x55, 0x42, 0x26, 0xc7, 0x91, 0x2d]),
        (1u8, 0xb54cda56u32, [0x66, 0xc9, 0x4c, 0x2b, 0x9d, 0x34, 0x7c, 0x67, 0x84, 0xe7, 0x98, 0x91, 0x6c, 0x7e, 0x22, 0x32]),
        (2u8, 0x5384540fu32, [0x9b, 0x7e, 0x55, 0xf9, 0xe1, 0xc1, 0x87, 0x56, 0xd7, 0x04, 0xbd, 0x0e, 0x62, 0xfd, 0x31, 0xe6]),
        (3u8, 0xf1bbcdc8u32, [0x59, 0x14, 0xa3, 0xd1, 0x5b, 0x28, 0xa7, 0x74, 0x51, 0x43, 0x5d, 0x35, 0xc0, 0x14, 0x14, 0x74]),
        (0u8, 0x8ff34781u32, [0x3f, 0xaf, 0x03, 0x1a, 0x98, 0x2a, 0x4d, 0xf2, 0x74, 0x28, 0xb6, 0x87, 0xbf, 0x25, 0x57, 0x00]),
        (1u8, 0x2e2ac13au32, [0xc4, 0xd1, 0x25, 0xc9, 0x5a, 0x3d, 0xd3, 0xf8, 0x7f, 0xf2, 0x1b, 0x6f, 0xbf, 0x95, 0x35, 0xeb]),
        (2u8, 0xcc623af3u32, [0x06, 0xe5, 0xbd, 0x92, 0x77, 0xef, 0x13, 0x24, 0x10, 0x3a, 0x7a, 0x49, 0x74, 0x7d, 0xb5, 0x14]),
        (3u8, 0x6a99b4acu32, [0x51, 0x24, 0x39, 0x77, 0x41, 0xa7, 0xfa, 0xb0, 0x9c, 0xcf, 0xdd, 0x9e, 0x27, 0x18, 0xdd, 0x16]),
        ];

        for &(mode, seed, expected) in vectors {
            let mut m3 = [0u8; 164];
            m3[0..12].copy_from_slice(b"FPLY\x03\x01\x03\x00\x00\x00\x00\x94");
            m3[12] = mode;
            let mut state = seed;
            for b in &mut m3[13..164] {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                *b = ((state >> 16) & 0xff) as u8;
            }
            let mut ek = [0u8; 72];
            for b in &mut ek {
                state = state.wrapping_mul(1664525).wrapping_add(1013904223);
                *b = ((state >> 16) & 0xff) as u8;
            }

            let actual = playfair_decrypt(&m3, &ek);
            assert_eq!(
                actual, expected,
                "FairPlay v3 mismatch for mode={mode}, seed={seed:#010x}"
            );
        }
    }
}
