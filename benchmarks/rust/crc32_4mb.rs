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

fn build_table() -> [u32; 256] {
    let mut t = [0u32; 256];
    for i in 0..256u32 {
        let mut c = i;
        for _ in 0..8 {
            if (c & 1) != 0 {
                c = 0xEDB8_8320 ^ (c >> 1);
            } else {
                c >>= 1;
            }
        }
        t[i as usize] = c;
    }
    t
}

fn crc32_ieee(data: &[u8], table: &[u32; 256]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc = table[((crc ^ (b as u32)) & 0xFF) as usize] ^ (crc >> 8);
    }
    !crc
}

fn main() {
    let len = black_box(4 * 1024 * 1024usize);
    let mut buf = make_buffer(len);
    let table = build_table();
    let mut acc: i64 = 0;
    for r in 0..8u8 {
        buf[0] = r;
        acc += crc32_ieee(&buf, &table) as i64;
    }
    println!("{}", acc);
}
