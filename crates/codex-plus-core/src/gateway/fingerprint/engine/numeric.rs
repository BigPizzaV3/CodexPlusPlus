// Adapted from Ikaleio/dubias (lmfpd v0.4.0, MIT License) — offline scoring only.
//! Numeric feature blocks shared with the portable reranker.
const DIMENSION: usize = 355;
const ALPHA: f64 = 0.5;
const LAGS: [usize; 8] = [1, 2, 3, 5, 8, 13, 21, 34];

fn sum(values: &[f64]) -> f64 {
    values.iter().fold(0.0, |total, value| total + value)
}

fn mean(values: &[f64]) -> f64 {
    sum(values) / values.len() as f64
}

fn count_numbers(numbers: &[u32]) -> Vec<f64> {
    let mut counts = vec![0.0; DIMENSION];
    for &number in numbers {
        counts[number as usize - 1] += 1.0;
    }
    counts
}

pub(crate) fn hellinger_feature(numbers: &[u32]) -> Vec<f64> {
    let counts = count_numbers(numbers);
    let total = sum(&counts) + ALPHA * DIMENSION as f64;
    counts.iter().map(|value| ((value + ALPHA) / total).sqrt()).collect()
}

pub(crate) fn ordered_block_feature(numbers: &[u32]) -> Vec<f64> {
    let mut pieces = Vec::with_capacity(4 * 16 + 10);
    let base = numbers.len() / 4;
    let remainder = numbers.len() % 4;
    let mut start = 0;
    for index in 0..4 {
        let size = base + usize::from(index < remainder);
        let mut bins = [0.5; 16];
        for &value in &numbers[start..start + size] {
            bins[15.min(((f64::from(value) - 1.0) / 355.0 * 16.0).floor() as usize)] += 1.0;
        }
        let total = sum(&bins);
        pieces.extend(bins.iter().map(|value| (value / total).sqrt()));
        start += size;
    }
    let mut last_digits = [0.5; 10];
    for &value in numbers {
        last_digits[(value % 10) as usize] += 1.0;
    }
    let total = sum(&last_digits);
    pieces.extend(last_digits.iter().map(|value| (value / total).sqrt()));
    pieces
}

fn position_kernel(x: &[u32]) -> Vec<f64> {
    let n = x.len() as f64;
    let mut out = vec![0.0; 34 * 3];
    for (position, &value) in x.iter().enumerate() {
        let t = (position as f64 + 0.5) * 2.0 / n - 1.0;
        let basis = [t, 0.5 * (3.0 * t * t - 1.0), 0.5 * (5.0 * t.powi(3) - 3.0 * t)];
        let v = f64::from(value);
        for k in 0..24 {
            let centre = 1.0 + k as f64 * 354.0 / 23.0;
            let d = (v - centre) / 20.0;
            let weight = (-0.5 * (d * d)).exp();
            for (j, b) in basis.iter().enumerate() {
                out[k * 3 + j] += weight * b / n;
            }
        }
        // The digit indicators are one-hot; adding the zero weights would not change any sum.
        let k = 24 + (value % 10) as usize;
        for (j, b) in basis.iter().enumerate() {
            out[k * 3 + j] += b / n;
        }
    }
    out
}

fn centred_transitions(symbols: &[usize], bins: usize, out: &mut Vec<f64>) {
    let mut joint = vec![0.5; bins * bins];
    let total = (symbols.len() - 1) as f64 + 0.5 * (bins * bins) as f64;
    for pair in symbols.windows(2) {
        joint[pair[0] * bins + pair[1]] += 1.0;
    }
    for value in &mut joint {
        *value /= total;
    }
    let rows: Vec<f64> = joint.chunks(bins).map(sum).collect();
    let columns: Vec<f64> = (0..bins).map(|b| (0..bins).fold(0.0, |s, a| s + joint[a * bins + b])).collect();
    out.extend(joint.iter().enumerate().map(|(i, value)| value - rows[i / bins] * columns[i % bins]));
}

fn fraction(length: usize, test: impl Fn(usize) -> bool) -> f64 {
    (0..length).filter(|&i| test(i)).count() as f64 / length as f64
}

fn sign(value: f64) -> i8 {
    if value > 0.0 {
        1
    } else if value < 0.0 {
        -1
    } else {
        0
    }
}

fn sequence_features(numbers: &[u32]) -> Vec<f64> {
    let x: Vec<f64> = numbers.iter().map(|&v| f64::from(v)).collect();
    let n = x.len();
    let m = mean(&x);
    let squares: Vec<f64> = x.iter().map(|v| (v - m) * (v - m)).collect();
    let sd = mean(&squares).sqrt().max(1.0);
    let s: Vec<f64> = x.iter().map(|v| (v - m) / sd).collect();
    let mut out = Vec::new();
    for lag in LAGS {
        let count = n - lag;
        let d: Vec<f64> = (0..count).map(|i| x[i + lag] - x[i]).collect();
        let products: Vec<f64> = (0..count).map(|i| s[i + lag] * s[i]).collect();
        let absolute: Vec<f64> = d.iter().map(|v| v.abs()).collect();
        out.extend([
            mean(&products),
            mean(&absolute) / 355.0,
            fraction(count, |i| d[i] > 0.0),
            fraction(count, |i| d[i] == 0.0),
            fraction(count, |i| d[i].abs() <= 5.0),
            fraction(count, |i| d[i].abs() <= 20.0),
        ]);
    }
    let octets: Vec<usize> = numbers.iter().map(|&v| 7.min((v - 1) as usize * 8 / 355)).collect();
    centred_transitions(&octets, 8, &mut out);
    let digits: Vec<usize> = numbers.iter().map(|&v| (v % 10) as usize).collect();
    centred_transitions(&digits, 10, &mut out);
    let difference: Vec<f64> = (0..n - 1).map(|i| x[i + 1] - x[i]).collect();
    let z_step: Vec<f64> = (0..n - 1).map(|i| (s[i + 1] - s[i]).abs()).collect();
    out.extend([
        fraction(n - 2, |i| sign(difference[i + 1]) == sign(difference[i])),
        fraction(n - 2, |i| difference[i + 1] == difference[i]),
        fraction(n - 1, |i| numbers[i] % 10 == numbers[i + 1] % 10),
        fraction(n - 1, |i| z_step[i] > 1.0),
        fraction(n - 1, |i| z_step[i] > 2.0),
    ]);
    let buckets: Vec<usize> = numbers.iter().map(|&v| 15.min((v - 1) as usize * 16 / 355)).collect();
    for width in [4, 8, 16] {
        let mut total = 0.0;
        for window in buckets.windows(width) {
            let mut seen = 0u16;
            for &bucket in window {
                seen |= 1 << bucket;
            }
            total += seen.count_ones() as f64 / width as f64;
        }
        out.push(total / (n - width + 1) as f64);
    }
    out
}

/// The four blocks of the positional head, in detector order.
pub(crate) fn positional_features(numbers: &[u32]) -> [Vec<f64>; 4] {
    [
        hellinger_feature(numbers),
        ordered_block_feature(numbers),
        position_kernel(numbers),
        sequence_features(numbers),
    ]
}
