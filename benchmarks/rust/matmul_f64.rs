use std::hint::black_box;

fn matmul(n: usize) -> i64 {
    let total = n * n;
    let mut a = vec![0.0f64; total];
    let mut b = vec![0.0f64; total];
    let mut c = vec![0.0f64; total];

    for i in 0..n {
        let row = i * n;
        for j in 0..n {
            a[row + j] = (((i * 7 + j * 13 + 3) % 97) as f64) * 0.01;
            b[row + j] = (((i * 11 + j * 5 + 1) % 89) as f64) * 0.01;
        }
    }

    // ikj loop order for contiguous row access
    for i in 0..n {
        let i_row = i * n;
        for k in 0..n {
            let aik = a[i_row + k];
            let k_row = k * n;
            for j in 0..n {
                c[i_row + j] += aik * b[k_row + j];
            }
        }
    }

    let mut sum = 0.0f64;
    for i in 0..total {
        sum += c[i];
    }
    (sum * 1000.0) as i64
}

fn main() {
    let n = black_box(256usize);
    let mut acc: i64 = 0;
    for _ in 0..4 {
        acc += matmul(n);
    }
    println!("{}", acc);
}
