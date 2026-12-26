use std::hint::black_box;

fn prefix_dot(n: usize, rounds: i64) -> i64 {
    let mut xs = vec![0i64; n];
    let mut ys = vec![0i64; n];
    let mut ps = vec![0i64; n];

    for i in 0..n {
        let ii = i as i64;
        xs[i] = (ii * 3 + 7) % 97;
        ys[i] = (ii * 5 + 11) % 89;
    }

    let mut acc: i64 = 0;
    for round in 0..rounds {
        let mut running: i64 = round;
        let mut dot: i64 = 0;
        for i in 0..n {
            running += xs[i];
            ps[i] = running;
            dot += xs[i] * ys[i] + round;
        }
        acc += (dot % 1_000_003) + (ps[n - 1] % 1_000_003);
    }
    acc
}

fn main() {
    let n = black_box(1_000_000usize);
    let rounds = black_box(25i64);
    println!("{}", prefix_dot(n, rounds));
}
