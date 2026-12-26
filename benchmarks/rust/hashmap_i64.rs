use std::collections::HashMap;
use std::hint::black_box;

fn run_hashmap(n: usize) -> i64 {
    let mut m: HashMap<i64, i64> = HashMap::with_capacity(n * 2);
    let mut state: u64 = 0x1234_5678_9abc_def0;
    for i in 0..n {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let k = (state.wrapping_mul(0x2545_F491_4F6C_DD1D) % 200_000) as i64;
        m.insert(k, (i as i64) * 3 + 1);
    }
    let mut acc: i64 = 0;
    for q in 0..200_000i64 {
        if let Some(&v) = m.get(&q) {
            acc += v;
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
