use std::hint::black_box;

// Minimal zero-dependency JSON parser for the structured NDJSON benchmark payload.
// Parses each JSON object line, extracts "id", "latency_ms", and "ok", and sums them.
fn skip_ws(b: &[u8], mut i: usize) -> usize {
    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\r' | b'\n') {
        i += 1;
    }
    i
}

fn parse_str<'a>(b: &'a [u8], mut i: usize) -> Option<(&'a [u8], usize)> {
    if i >= b.len() || b[i] != b'"' {
        return None;
    }
    i += 1;
    let start = i;
    while i < b.len() {
        if b[i] == b'\\' {
            i += 2;
        } else if b[i] == b'"' {
            return Some((&b[start..i], i + 1));
        } else {
            i += 1;
        }
    }
    None
}

fn parse_i64(b: &[u8], mut i: usize) -> Option<(i64, usize)> {
    let neg = if i < b.len() && b[i] == b'-' {
        i += 1;
        true
    } else {
        false
    };
    let start = i;
    let mut v: i64 = 0;
    while i < b.len() && b[i].is_ascii_digit() {
        v = v * 10 + (b[i] - b'0') as i64;
        i += 1;
    }
    if i == start {
        return None;
    }
    Some((if neg { -v } else { v }, i))
}

fn skip_val(b: &[u8], mut i: usize) -> Option<usize> {
    i = skip_ws(b, i);
    if i >= b.len() {
        return None;
    }
    match b[i] {
        b'"' => parse_str(b, i).map(|(_, next)| next),
        b't' => Some(i + 4),
        b'f' => Some(i + 5),
        b'n' => Some(i + 4),
        b'0'..=b'9' | b'-' => parse_i64(b, i).map(|(_, next)| next),
        _ => None,
    }
}

fn parse_line(b: &[u8]) -> Option<i64> {
    let mut i = skip_ws(b, 0);
    if i >= b.len() || b[i] != b'{' {
        return None;
    }
    i += 1;
    let mut id: i64 = 0;
    let mut latency: i64 = 0;
    let mut ok: i64 = 0;
    loop {
        i = skip_ws(b, i);
        if i < b.len() && b[i] == b'}' {
            break;
        }
        let (key, next) = parse_str(b, i)?;
        i = skip_ws(b, next);
        if i >= b.len() || b[i] != b':' {
            return None;
        }
        i = skip_ws(b, i + 1);
        match key {
            b"id" => {
                let (v, n) = parse_i64(b, i)?;
                id = v;
                i = n;
            }
            b"latency_ms" => {
                let (v, n) = parse_i64(b, i)?;
                latency = v;
                i = n;
            }
            b"ok" => {
                if b[i] == b't' {
                    ok = 1;
                    i += 4;
                } else {
                    ok = 0;
                    i += 5;
                }
            }
            _ => {
                i = skip_val(b, i)?;
            }
        }
        i = skip_ws(b, i);
        if i < b.len() && b[i] == b',' {
            i += 1;
        }
    }
    Some(id + latency * 3 + ok * 7)
}

fn main() {
    let records = black_box(40_000usize);
    let mut lines: Vec<String> = Vec::with_capacity(records);
    for i in 0..records {
        let lat = ((i * 37 + 13) % 500) + 1;
        let ok = if (i % 5) != 0 { "true" } else { "false" };
        let svc = match i % 4 {
            0 => "auth",
            1 => "billing",
            2 => "search",
            _ => "ingest",
        };
        lines.push(format!(
            "{{\"id\":{},\"service\":\"{}\",\"latency_ms\":{},\"ok\":{},\"region\":\"us-west-2\"}}",
            i, svc, lat, ok
        ));
    }
    let mut acc: i64 = 0;
    for line in &lines {
        acc += parse_line(line.as_bytes()).unwrap_or(0);
    }
    println!("{}", acc);
}
