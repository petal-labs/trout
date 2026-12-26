use std::hint::black_box;

fn make_buffer(len: usize) -> Vec<u8> {
    let mut buf = vec![0u8; len];
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15;
    for i in 0..len {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let out = state.wrapping_mul(0x2545_F491_4F6C_DD1D);
        buf[i] = (out >> 56) as u8;
    }
    buf
}

fn fnv1a64(data: &[u8], seed: u64) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325u64 ^ seed;
    let prime: u64 = 0x0000_0100_0000_01b3;
    for &b in data {
        h = (h ^ (b as u64)).wrapping_mul(prime);
    }
    h
}

fn main() {
    let len = black_box(4 * 1024 * 1024usize);
    let buf = make_buffer(len);
    let mut acc: u64 = 0;
    for r in 0..16u64 {
        acc ^= fnv1a64(&buf, r);
    }
    // Print signed i64 view masked to 63 bits so all languages print identical positive decimal
    println!("{}", (acc & 0x7fff_ffff_ffff_ffff) as i64);
}
