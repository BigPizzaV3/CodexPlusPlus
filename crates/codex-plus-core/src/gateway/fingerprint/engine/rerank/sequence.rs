// Adapted from Ikaleio/dubias (lmfpd v0.4.0, MIT License) — offline reranker only.
//! Descriptors of a numerical answer. Every feature is independent of model and provider metadata.
use super::{Vector, diffs, mean, rate, series, std, turns};

struct Occurrences {
    count: [usize; 356],
    first: [usize; 356],
    last: [usize; 356],
    distinct: Vec<usize>,
    gaps: Vector,
    quarter: [f64; 4],
    first_repeat: usize,
}

impl Occurrences {
    fn new(x: &[u32]) -> Self {
        let n = x.len();
        let mut a = Self {
            count: [0; 356],
            first: [n; 356],
            last: [0; 356],
            distinct: vec![],
            gaps: vec![],
            quarter: [0.; 4],
            first_repeat: n,
        };
        for (i, &v) in x.iter().enumerate() {
            let j = v as usize;
            if a.count[j] == 0 {
                a.first[j] = i;
                a.distinct.push(j)
            } else {
                a.first_repeat = a.first_repeat.min(i);
                a.quarter[4 * i / n] += 1.;
                a.gaps.push((i - a.last[j]) as f64 / n as f64);
            }
            a.count[j] += 1;
            a.last[j] = i;
        }
        a.distinct.sort_unstable();
        a
    }

    fn recurrence(&self, n: f64) -> Vector {
        let mut out = vec![self.gaps.len() as f64 / n, self.first_repeat as f64 / n];
        for j in 1..=4 {
            out.push(self.count.iter().filter(|&&c| c.min(4) == j).count() as f64 / n)
        }
        out.extend(self.quarter.map(|v| v / n));
        for t in [0.05, 0.1, 0.25, 0.5, 0.75, 1.] {
            out.push(self.gaps.iter().filter(|&&v| v <= t).count() as f64 / n)
        }
        out.push(mean(&self.gaps));
        out.push(
            self.distinct
                .iter()
                .map(|&v| {
                    let c = self.count[v] as f64;
                    c * (c - 1.)
                })
                .sum::<f64>()
                / n,
        );
        out
    }

    fn coverage(&self, x: &[f64]) -> Vector {
        let mut out = vec![];
        let n = x.len();
        let k = self.distinct.len() as f64;
        for f in [0.125, 0.25, 0.5, 0.75] {
            let m = (f * n as f64).round_ties_even() as usize;
            let mut used = 0;
            let mut repeated = 0;
            let mut hits = 0;
            for &v in &self.distinct {
                if self.first[v] < m {
                    used += 1;
                    repeated += usize::from(self.count[v] > 1);
                    hits += self.count[v];
                }
            }
            out.extend([
                used as f64 / k,
                repeated as f64 / k,
                (hits - m) as f64 / (n - m) as f64,
                rate(m, |i| x[i] % 5. == 0.),
                rate(m, |i| x[i] % 10. == 0.),
                std(&x[..m]),
                rate(m, |i| x[i] < 100.),
            ]);
        }
        for shift in [0, 8, 16, 32] {
            let mut bins = [0.; 13];
            for &v in x {
                bins[(v as usize + shift) / 32] += 1.;
            }
            let used: Vector = bins.into_iter().filter(|&v| v > 0.).collect();
            out.extend([
                std(&used),
                mean(&diffs(&used).iter().map(|d| d.abs()).collect::<Vector>()),
                used.iter().copied().fold(0., f64::max) / n as f64,
            ]);
        }
        out
    }

    // Expected prefix coverage under a permutation with exactly the observed multiplicities.
    fn novelty(&self, n: usize) -> Vector {
        let mut out = vec![];
        let size = n as f64;
        let k = self.distinct.len() as f64;
        for eighth in [1, 2, 3, 4, 5, 6, 7] {
            let m = (size * eighth as f64 / 8.).round_ties_even() as usize;
            let (mut front, mut end, mut repeats, mut late, mut both, mut expected) =
                (0., 0., 0., 0., 0., 0.);
            for &v in &self.distinct {
                let count = self.count[v];
                let p = self.first[v] < m;
                let q = self.last[v] >= n - m;
                if p {
                    front += 1.;
                    if count > 1 {
                        repeats += 1.
                    }
                }
                if q {
                    end += 1.;
                    if count > 1 {
                        late += 1.
                    }
                }
                if p && q {
                    both += 1.
                }
                let miss = (0..count).fold(1., |z, i| {
                    z * (n - m).saturating_sub(i) as f64 / (n - i) as f64
                });
                expected += 1. - miss;
            }
            out.extend([
                (front - expected) / size,
                (end - expected) / size,
                repeats / k,
                late / k,
                both / k,
                (front - repeats) / k,
            ]);
        }
        for repeated in [false, true] {
            let mut totals = [0.; 6];
            for &v in &self.distinct {
                if (self.count[v] > 1) != repeated {
                    continue;
                }
                let t = self.first[v] as f64 / size;
                let u = v as f64 - 178.;
                for (s, a) in totals.iter_mut().zip([
                    1.,
                    u.abs(),
                    if v % 5 == 0 { 1. } else { 0. },
                    t,
                    (t - 0.5).powi(2),
                    u * t,
                ]) {
                    *s += a
                }
            }
            out.extend(totals.map(|v| v / size));
        }
        out
    }
}

fn direction(x: &[f64]) -> Vector {
    let d = diffs(x);
    let a: Vector = d.iter().map(|v| v.abs()).collect();
    let s: Vector = d
        .iter()
        .map(|v| if *v == 0. { 0. } else { v.signum() })
        .collect();
    let t = turns(&d);
    let mut out = vec![];
    for w in [2, 3, 4, 6, 9] {
        let runs: Vector = t.windows(w).map(mean).collect();
        let all = rate(runs.len(), |i| runs[i] == 1.);
        out.extend([
            all,
            all - mean(&t).powi(w as i32),
            rate(runs.len(), |i| runs[i] == 0.),
            std(&runs),
        ]);
    }
    let m = mean(&a);
    for lag in [1, 2, 3, 4, 6, 8] {
        let n = d.len() - lag;
        out.extend([
            mean(&series(n, |i| s[i] * s[i + lag])),
            mean(&series(n, |i| (a[i] - m) * (a[i + lag] - m))),
        ]);
    }
    for (lo, hi) in [(0., 50.), (50., 100.), (100., 200.), (200., 356.)] {
        let hit = |i: usize| a[i] >= lo && a[i] < hi;
        let count = (0..t.len()).filter(|&i| hit(i)).count();
        let turn = (0..t.len()).filter(|&i| hit(i) && t[i] > 0.).count();
        out.extend([
            (turn as f64 + 0.5) / (count + 1) as f64,
            rate(t.len(), |i| hit(i) && a[i + 1] < hi),
            rate(t.len(), |i| hit(i) && (x[i + 2] - x[i]).abs() <= 20.),
        ]);
    }
    out
}

fn ranks(values: &[f64]) -> Vector {
    let mut out = vec![];
    for l in [1, 2, 3, 4, 5, 8, 10, 16] {
        let n = values.len() - l;
        let d = series(n, |i| (values[i] - values[i + l]).abs());
        out.extend([
            mean(&d),
            std(&d),
            rate(n, |i| d[i] < 0.05),
            rate(n, |i| d[i] > 0.5),
            rate(n, |i| d[i] > 0.8),
        ]);
    }
    for w in [4, 8, 16, 32] {
        let range: Vector = values
            .windows(w)
            .map(|x| x.iter().copied().fold(0., f64::max) - x.iter().copied().fold(1., f64::min))
            .collect();
        out.extend([
            std(&values.windows(w).map(mean).collect::<Vector>()),
            mean(&range),
            std(&values.windows(w).map(std).collect::<Vector>()),
            std(&range),
        ]);
    }
    out
}

fn arithmetic(x: &[u32]) -> Vector {
    let n = x.len();
    let delta: Vec<u32> = x.windows(2).map(|v| v[1].abs_diff(v[0])).collect();
    let mut out = vec![];
    for m in [2, 3, 5, 7, 10, 20, 25, 50, 100] {
        out.extend([
            rate(n - 1, |i| delta[i] % m == 0),
            rate(n - 1, |i| (x[i] + x[i + 1]) % m == 0),
            rate(n, |i| x[i] % m == 0),
            rate(n - 2, |i| delta[i].abs_diff(delta[i + 1]) % m == 0),
        ]);
    }
    for l in [1, 2, 3, 5, 10] {
        for m in [10, 100] {
            out.push(rate(n - l, |i| x[i] / m == x[i + l] / m))
        }
        for m in [10, 100] {
            out.push(rate(n - l, |i| x[i] % m == x[i + l] % m))
        }
    }
    out
}

fn placement(x: &[u32]) -> Vector {
    let mut out = vec![0.; 712];
    for (i, &v) in x.iter().enumerate() {
        let t = 2. * i as f64 / (x.len() - 1) as f64 - 1.;
        out[v as usize] += t;
        out[356 + v as usize] += 1.5 * t * t - 0.5;
    }
    out
}

// Compare the reversal and step to what a fresh draw from the same range would do.
fn motion(x: &[f64], midrank: &[f64]) -> Vector {
    let scaled = series(x.len(), |i| (x[i] - 1.) / 354.);
    let mut out = vec![];
    let n = x.len() - 2;
    for v in [midrank, &scaled] {
        let d = diffs(v);
        let t = turns(&d);
        let r = series(n, |i| {
            t[i] - if d[i] > 0. { v[i + 1] } else { 1. - v[i + 1] }
        });
        let s = series(n, |i| d[i + 1].abs() - (0.5 - v[i + 1] + v[i + 1].powi(2)));
        for z in [&r, &s] {
            out.extend([
                mean(z),
                std(z),
                mean(&series(n, |i| z[i] * d[i].abs())),
                mean(&series(n, |i| z[i] * (v[i + 1] - 0.5).abs())),
                mean(&series(n, |i| z[i] * f64::from(d[i] > 0.))),
                mean(&series(n, |i| z[i] * v[i + 1])),
                mean(&series(n, |i| z[i] * f64::from(d[i].abs() < 0.25))),
            ]);
        }
        out.extend([
            rate(n, |i| (v[i + 2] - v[i]).abs() < d[i].abs()),
            mean(&series(n, |i| {
                if d[i] == 0. {
                    0.
                } else {
                    (v[i] - v[i + 2]) * d[i].signum()
                }
            })),
            mean(&series(n, |i| t[i] * d[i + 1].abs())),
            mean(&series(n, |i| (1. - t[i]) * d[i + 1].abs())),
            mean(&series(n, |i| (d[i + 1] + d[i]).abs())),
            mean(&series(n, |i| d[i + 1].abs() - d[i].abs() * t[i])),
        ]);
        for l in [1, 2, 3, 5, 10] {
            for (a, b) in [(&r, &r), (&s, &s), (&s, &r)] {
                out.push(mean(&series(n - l, |i| a[i + l] * b[i])))
            }
        }
    }
    out
}

fn neighborhood(x: &[f64]) -> Vector {
    let mut out = vec![];
    for w in [3, 6, 12, 24, 48] {
        let mut stats = [0.; 11];
        let mut ranks = vec![];
        for a in x.windows(w + 1) {
            let y = a[w];
            let prev = &a[..w];
            let (mut lo, mut hi, mut below, mut seen) = (y, 356. - y, 0, false);
            for &v in prev {
                if v < y {
                    lo = lo.min(y - v);
                    below += 1
                } else if v > y {
                    hi = hi.min(v - y)
                } else {
                    seen = true
                }
            }
            let rank = below as f64 / w as f64;
            ranks.push(rank);
            let p = lo / (lo + hi);
            let dev = (y - mean(prev)).abs() / std(prev).max(1.);
            for (s, z) in stats.iter_mut().zip([
                f64::from(rank == 0.),
                f64::from(rank == 1.),
                (rank - 0.5).abs(),
                (p - 0.5).abs(),
                f64::from(p < 0.1),
                f64::from(p > 0.9),
                (lo + hi) * w as f64 / 355.,
                lo.min(hi) * w as f64 / 355.,
                f64::from(seen),
                dev,
                f64::from(dev > 1.),
            ]) {
                *s += z
            }
        }
        out.push(std(&ranks));
        out.extend(stats.map(|s| s / ranks.len() as f64));
    }
    out
}

fn variation(x: &[f64]) -> Vector {
    let mut out = vec![];
    for w in [16, 48] {
        let mut columns: [Vector; 7] = Default::default();
        for z in x.windows(w).step_by(4) {
            let d = diffs(z);
            let stats = [
                std(z),
                mean(&series(w - 1, |i| d[i].abs())),
                rate(w - 1, |i| d[i].abs() <= 20.),
                mean(&turns(&d)),
                rate(w, |i| z[i] % 5. == 0.),
                rate(w, |i| z[i] < 100.),
                rate(w, |i| z[i] <= 22. || z[i] >= 334.),
            ];
            for (c, v) in columns.iter_mut().zip(stats) {
                c.push(v)
            }
        }
        let n = columns[0].len();
        for (i, c) in columns.iter().enumerate() {
            let m = mean(c);
            out.extend([
                m,
                std(c),
                c[n - 1] - c[0],
                mean(&c[n / 2..]) - mean(&c[..n / 2]),
            ]);
            for b in &columns[i + 1..] {
                let u = mean(b);
                out.push(
                    c.iter().zip(b).map(|(x, y)| (x - m) * (y - u)).sum::<f64>() / (n - 1) as f64,
                );
            }
        }
    }
    out
}

// Preserve temporal order within the answer. Five equal bins cover 1..=355.
pub(super) fn transitions(x: &[u32]) -> [Vector; 3] {
    let bins: Vec<_> = x.iter().map(|&v| ((v - 1) / 71) as usize).collect();
    let mut pairs = vec![0.; 4 * 25];
    for lag in 2..=5 {
        for i in lag..x.len() {
            let cell = 25 * (lag - 2) + 5 * bins[i - lag] + bins[i];
            pairs[cell] += 1. / (x.len() - lag) as f64;
        }
    }

    // Distinguish histories ending in the same bin, and measure how the next
    // step depends on the size and direction of the preceding step.
    let mut triples = vec![0.; 125];
    let mut moves = vec![0.; 4 * 2 * 3];
    let weight = 1. / (x.len() - 2) as f64;
    for (v, b) in x.windows(3).zip(bins.windows(3)) {
        triples[25 * b[0] + 5 * b[1] + b[2]] += weight;
        let previous = v[1].abs_diff(v[0]) as usize * 4 / 355;
        let next = v[2].abs_diff(v[1]) as usize * 3 / 355;
        let turn = usize::from(v[1] > v[0].max(v[2]) || v[1] < v[0].min(v[2]));
        moves[6 * previous + 3 * turn + next] += weight;
    }
    [pairs, triples, moves]
}

fn summary(x: &[f64]) -> Vector {
    let n = x.len();
    let u = series(n, |i| (x[i] - 178.) / 177.);
    let q = series(n, |i| u[i].abs());
    let d = diffs(x);
    let t = turns(&d);
    vec![
        mean(&u),
        std(&u),
        mean(&q),
        mean(&series(n, |i| q[i].powi(3))),
        mean(&series(n, |i| q[i].powi(6))),
        rate(n, |i| q[i] > 0.75),
        rate(n, |i| q[i] > 0.9),
        rate(n, |i| x[i] % 2. == 1.),
        rate(n, |i| x[i] % 5. == 0.),
        rate(n, |i| x[i] % 10. == 0.),
        mean(&t),
        rate(t.len() - 1, |i| t[i] * t[i + 1] > 0.),
        mean(&series(n - 1, |i| d[i].abs())) / 355.,
        rate(n - 1, |i| d[i].abs() <= 20.),
        rate(n - 1, |i| d[i].abs() > 200.),
        rate(n - 1, |i| d[i].abs() > 280.),
    ]
}

pub(super) fn features(input: &[u32], x: &[f64]) -> Vec<Vector> {
    let occ = Occurrences::new(input);
    let n = x.len() as f64;
    let mut offsets = [0; 356];
    for j in 1..356 {
        offsets[j] = offsets[j - 1] + occ.count[j - 1]
    }
    let midrank = series(input.len(), |i| {
        let j = input[i] as usize;
        (offsets[j] as f64 + occ.count[j] as f64 * 0.5) / n
    });
    let rank = series(input.len(), |i| {
        let j = input[i] as usize;
        offsets[j] += 1;
        (offsets[j] as f64 - 0.5) / n
    });
    let mut blocks = Vec::from(super::super::numeric::positional_features(input));
    blocks.extend([
        occ.recurrence(n),
        direction(x),
        ranks(&rank),
        occ.coverage(x),
        placement(input),
        arithmetic(input),
        motion(x, &midrank),
        neighborhood(x),
        occ.novelty(input.len()),
        variation(x),
        summary(x),
    ]);
    blocks
}
