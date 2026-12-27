use std::collections::HashMap;
use std::hint::black_box;

#[inline(always)]
fn next(s: &mut u64) -> u64 {
    *s ^= *s >> 12;
    *s ^= *s << 25;
    *s ^= *s >> 27;
    s.wrapping_mul(0x2545_F491_4F6C_DD1D)
}

fn run_hashmap(n: usize) -> i64 {
    let mut m: HashMap<i64, i64> = HashMap::with_capacity(n * 2);
    let mut a: u64 = 0x9E37_79B9_7F4A_7C15;
    for i in 0..n {
        let x = next(&mut a);
        m.insert((x >> 1) as i64, (i as i64) * 3 + 1);
    }
    let mut replay: u64 = 0x9E37_79B9_7F4A_7C15;
    let mut miss: u64 = 0xD1B5_4A32_D192_ED03;
    let mut acc: i64 = 0;
    for q in 0..200_000i64 {
        let x = if q % 2 == 0 { next(&mut replay) } else { next(&mut miss) };
        match m.get(&((x >> 1) as i64)) {
            Some(&v) => acc += v,
            None => acc += 1,
        }
    }
    acc
}

fn main() {
    let n = black_box(100_000usize);
    let mut total: i64 = 0;
    for _ in 0..3 {
        total += run_hashmap(n);
    }
    println!("{}", total);
}
