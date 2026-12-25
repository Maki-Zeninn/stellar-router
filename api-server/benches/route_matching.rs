use criterion::{black_box, criterion_group, criterion_main, BenchmarkId, Criterion};

fn normalize_path(path: &str) -> String {
    let mut normalized = String::with_capacity(path.len());
    let mut prev_was_slash = false;
    for ch in path.chars() {
        if ch == '/' {
            if !prev_was_slash {
                normalized.push(ch);
            }
            prev_was_slash = true;
        } else {
            normalized.push(ch);
            prev_was_slash = false;
        }
    }
    if normalized.is_empty() {
        normalized.push('/');
    }
    normalized
}

fn percent_decode_param(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let hi = (bytes[i + 1] as char).to_digit(16);
            let lo = (bytes[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn simple_match(registered: &[&str], path: &str) -> bool {
    let p = normalize_path(path);
    registered.iter().any(|r| *r == p)
}

fn param_match(pattern: &str, path: &str) -> Option<String> {
    // pattern like /files/{name}
    let p = normalize_path(path);
    let mut pat_parts = pattern.trim_matches('/').split('/');
    let mut path_parts = p.trim_matches('/').split('/');
    let mut captured = None;
    loop {
        match (pat_parts.next(), path_parts.next()) {
            (Some(pp), Some(sp)) => {
                if pp.starts_with('{') && pp.ends_with('}') {
                    captured = Some(percent_decode_param(sp));
                } else if pp != sp {
                    return None;
                }
            }
            (None, None) => return captured.or(Some(String::new())),
            _ => return None,
        }
    }
}

fn regex_like_constraint_match(value: &str) -> bool {
    // Simple constraint used for benchmark: [a-z0-9_-]+
    !value.is_empty()
        && value
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_' || b == b'-')
}

fn bench_route_matching(c: &mut Criterion) {
    let routes: Vec<&str> = vec![
        "/health",
        "/ready",
        "/simulate",
        "/routes",
        "/routes/{name}",
        "/ws",
        "/openapi.json",
        "/users",
        "/users/{id}",
        "/files/{name}",
        "/v1/payments/{id}",
        "/v1/accounts/{account}/txs",
    ];

    let mut group = c.benchmark_group("route_matching");
    group.bench_function("simple", |b| {
        b.iter(|| simple_match(black_box(&routes), black_box("/routes")))
    });
    group.bench_function("parameterized", |b| {
        b.iter(|| param_match(black_box("/files/{name}"), black_box("/files/my%20file.txt")))
    });
    group.bench_function("regex_constraint", |b| {
        b.iter(|| {
            let cap = param_match(black_box("/routes/{name}"), black_box("/routes/dex-v1"));
            cap.map(|v| regex_like_constraint_match(&v)).unwrap_or(false)
        })
    });

    // Scale checks help catch performance regressions as route tables grow.
    for n in [10usize, 100, 500] {
        let many: Vec<String> = (0..n).map(|i| format!("/route-{i}")).collect();
        let many_ref: Vec<&str> = many.iter().map(|s| s.as_str()).collect();
        group.bench_with_input(BenchmarkId::new("simple_scale", n), &many_ref, |b, routes| {
            b.iter(|| simple_match(black_box(routes), black_box("/route-499")))
        });
    }
    group.finish();
}

criterion_group!(benches, bench_route_matching);
criterion_main!(benches);
