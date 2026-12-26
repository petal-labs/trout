use std::hint::black_box;

fn run_sieve(limit: usize) -> i64 {
    let mut is_prime = vec![1u8; limit + 1];
    is_prime[0] = 0;
    is_prime[1] = 0;
    let mut p = 2usize;
    while p * p <= limit {
        if is_prime[p] != 0 {
            let mut m = p * p;
            while m <= limit {
                is_prime[m] = 0;
                m += p;
            }
        }
        p += 1;
    }
    let mut count: i64 = 0;
    let mut last: i64 = 0;
    for i in 2..=limit {
        if is_prime[i] != 0 {
            count += 1;
            last = i as i64;
        }
    }
    count * 10000000 + last
}

fn main() {
    let limit = black_box(2_000_000usize);
    let mut acc: i64 = 0;
    for _ in 0..5 {
        acc += run_sieve(limit);
    }
    println!("{}", acc);
}
