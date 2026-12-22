//! Generate terminating, well-typed integer programs with bounded operands.
use trout_runtime::SimRng;

fn expr(rng: &mut SimRng, depth: u8) -> String {
    if depth == 0 {
        return match rng.range_u64(0, 3) {
            0 => "x".into(),
            1 => "i".into(),
            _ => rng.range_u64(0, 17).to_string(),
        };
    }
    let a = expr(rng, depth - 1);
    let b = expr(rng, depth - 1);
    match rng.range_u64(0, 6) {
        0 => format!("({a} + {b})"),
        1 => format!("({a} - {b})"),
        2 => format!("({a} * {b})"),
        3 => format!("({a} % {})", rng.range_u64(1, 17)),
        4 => format!("({a} / {})", rng.range_u64(1, 17)),
        _ => format!("(if {a} < {b} {{ {a} }} else {{ {b} }})"),
    }
}

pub fn program(rng: &mut SimRng) -> String {
    let value = expr(rng, 3);
    let x = rng.range_u64(1, 17);
    let n = rng.range_u64(1, 5);
    format!(
        "fn calc(x:i64,i:i64)->i64 {{ {value} }}
fn main()->i64 ! IO {{
  let mut i = 0
  let mut sum = 0
  while i < {n} {{
    sum += calc({x}, i)
    i += 1
  }}
  println(sum)
  sum % 127
}}\n"
    )
}
