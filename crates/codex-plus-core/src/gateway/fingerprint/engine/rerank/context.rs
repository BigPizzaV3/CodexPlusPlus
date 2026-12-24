// Adapted from Ikaleio/dubias (lmfpd v0.4.0, MIT License) — offline reranker only.
//! Statistics compared across the three answers of a challenge group.
use super::{Vector, diffs, mean, rate, series, std, turns};

fn shape(x: &[f64]) -> Vector {
    let mut seen = [false; 356];
    let n = x.len();
    let d = diffs(x);
    let a = series(n - 1, |i| d[i].abs());
    let t = turns(&d);
    vec![
        mean(x),
        std(x),
        rate(n, |i| x[i] <= 22.),
        rate(n, |i| x[i] >= 334.),
        rate(n, |i| x[i] < 100.),
        rate(n, |i| x[i] % 2. == 1.),
        rate(n, |i| x[i] % 10. == 0.),
        rate(n, |i| x[i] % 10. == 5.),
        rate(n, |i| std::mem::replace(&mut seen[x[i] as usize], true)),
        mean(&a),
        std(&a),
        rate(n - 1, |i| a[i] <= 20.),
        rate(n - 1, |i| a[i] >= 200.),
        rate(n - 1, |i| a[i] >= 280.),
        mean(&t),
        rate(t.len() - 1, |i| t[i] * t[i + 1] > 0.),
        rate(n - 1, |i| a[i] % 10. == 0.),
        rate(n - 1, |i| a[i] % 2. == 0.),
    ]
}

pub(super) fn describe(x: &[f64]) -> Vector {
    let mut out = shape(x);
    let n = x.len();
    let mut sorted = x.to_vec();
    sorted.sort_unstable_by(f64::total_cmp);
    for q in [
        0.01, 0.025, 0.05, 0.10, 0.25, 0.50, 0.75, 0.90, 0.95, 0.975, 0.99,
    ] {
        let p = (n - 1) as f64 * q;
        let a = sorted[p.floor() as usize];
        out.push(a + p.fract() * (sorted[p.ceil() as usize] - a))
    }
    for k in [5., 10., 20., 40., 80.] {
        out.extend([rate(n, |i| x[i] <= k), rate(n, |i| x[i] > 355. - k)]);
    }
    out.extend([
        std(x),
        mean(&series(n, |i| (x[i] - 178.).abs())),
        mean(&series(n, |i| (x[i] - 178.).powi(4))),
    ]);
    for k in [2, 4, 8, 16, 32] {
        let mut nearest = vec![];
        let mut means = vec![];
        let (mut smallest, mut largest, mut spread) = (0., 0., 0.);
        let mut window = [0.; 33];
        for z in x.windows(k + 1) {
            nearest.push(z[..k].iter().map(|v| (v - z[k]).abs()).fold(50., f64::min));
            means.push(mean(z));
            spread += std(z);
            let w = &mut window[..=k];
            w.copy_from_slice(z);
            w.sort_unstable_by(f64::total_cmp);
            let mut lo: f64 = 355.;
            let mut hi: f64 = 0.;
            for p in w.windows(2) {
                lo = lo.min(p[1] - p[0]);
                hi = hi.max(p[1] - p[0]);
            }
            smallest += lo;
            largest += hi;
        }
        let m = (n - k) as f64;
        out.extend([
            mean(&nearest),
            std(&nearest),
            rate(n - k, |i| nearest[i] <= 2.),
            rate(n - k, |i| nearest[i] <= 10.),
            rate(n - k, |i| nearest[i] <= 20.),
            smallest / m,
            largest / m,
            spread / m,
            std(&means),
        ]);
    }
    let cut = |i: usize| i * (n / 4) + i.min(n % 4);
    let [a, b, c] = if n >= 163 {
        [32, 96, n - 64]
    } else {
        [cut(1), cut(2), cut(3)]
    };
    for (left, right) in [(&x[..a], &x[c..]), (&x[a..b], &x[b..c])] {
        out.extend(shape(left).iter().zip(shape(right)).map(|(l, r)| l - r));
    }
    out
}

pub(super) fn overlap(a: &[u32], b: &[u32]) -> Vector {
    let mut out = vec![];
    for k in [16, 48, 96, 160, 999] {
        let u = &a[..a.len().min(k)];
        let v = &b[..b.len().min(k)];
        let n = u.len().min(v.len());
        let mut f = [0; 356];
        let mut g = [0; 356];
        for &x in u {
            f[x as usize] += 1
        }
        for &x in v {
            g[x as usize] += 1
        }
        let (mut prod, mut shared, mut both, mut either) = (0, 0, 0, 0);
        for (x, y) in f.into_iter().zip(g) {
            prod += x * y;
            shared += x.min(y);
            both += usize::from(x > 0 && y > 0);
            either += usize::from(x + y > 0);
        }
        out.extend([
            rate(n, |i| u[i] == v[i]),
            rate(n, |i| u[i].abs_diff(v[i]) <= 20),
            prod as f64 / (u.len() * v.len()) as f64,
            shared as f64 / n as f64,
            both as f64 / either as f64,
        ]);
    }
    out
}
