use std::hint::black_box;

fn run_sort(n: usize, seed: u64) -> i64 {
    let mut xs = vec![0i64; n];
    let mut state: u64 = 0x9E37_79B9_7F4A_7C15 ^ seed;
    for i in 0..n {
        state ^= state >> 12;
        state ^= state << 25;
        state ^= state >> 27;
        let out = state.wrapping_mul(0x2545_F491_4F6C_DD1D);
        xs[i] = (out & 0x00ff_ffff) as i64;
    }
    xs.sort_unstable();
    let mut sorted: i64 = 1;
    for i in 1..n {
        if xs[i - 1] > xs[i] {
            sorted = 0;
        }
    }
    sorted + xs[0] + xs[n / 2] + xs[n - 1]
}

fn main() {
    let n = black_box(500_000usize);
    let mut acc: i64 = 0;
    for r in 0..3u64 {
        acc += run_sort(n, r + 1);
    }
    println!("{}", acc);
}
