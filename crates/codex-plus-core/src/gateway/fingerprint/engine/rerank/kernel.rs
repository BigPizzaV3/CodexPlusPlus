// Adapted from Ikaleio/dubias (lmfpd v0.4.0, MIT License) — offline reranker only.
//! Fit a class-balanced kernel ridge regression to the shortlisted references.
//! The last group is always the query. It never enters the fit or normalization.
use super::{Features, Matrix, Vector, series};
use std::rc::Rc;

fn dot(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(x, y)| x * y).sum()
}

fn normalized(groups: &[Rc<Features>], block: usize, weights: &[f64]) -> Matrix {
    let rows = groups[0][block].len();
    let width = groups[0][block][0].len();
    let training = &groups[..groups.len() - 1];
    let count = weights.iter().sum::<f64>() * rows as f64;
    let samples = || {
        training
            .iter()
            .zip(weights)
            .flat_map(|(group, &weight)| group[block].iter().map(move |row| (row, weight)))
    };
    let mut mean = vec![0.; width];
    let mut scale = vec![0.; width];
    for (row, weight) in samples() {
        for (m, x) in mean.iter_mut().zip(row) {
            *m += weight * x
        }
    }
    for m in &mut mean {
        *m /= count
    }
    for (row, weight) in samples() {
        for ((s, x), m) in scale.iter_mut().zip(row).zip(&mean) {
            *s += weight * (x - m).powi(2)
        }
    }
    for s in &mut scale {
        let sd = (*s / count).sqrt();
        *s = if sd < 1e-10 { 1. } else { 1. / sd };
    }
    let mut z = vec![0.; width];
    groups
        .iter()
        .map(|g| {
            let mut pooled = vec![0.; width];
            for row in &g[block] {
                for i in 0..width {
                    z[i] = (row[i] - mean[i]) * scale[i]
                }
                let factor = 1. / (dot(&z, &z).sqrt().max(1e-12) * rows as f64);
                for (p, x) in pooled.iter_mut().zip(&z) {
                    *p += x * factor
                }
            }
            pooled
        })
        .collect()
}

fn gram(groups: &[Rc<Features>], weights: &[f64], transitions: bool) -> Matrix {
    let n = groups.len();
    let mut prior = vec![vec![0.; n]; n];
    let mut local = prior.clone();
    // Version 1 used uniform normalization and seven context blocks.
    let uniform = vec![1.; n - 1];
    let (weights, context_blocks) = if transitions {
        (weights, 10)
    } else {
        (uniform.as_slice(), 7)
    };
    for block in 0..10 + context_blocks {
        let (matrix, weight) = match block {
            0..=4 => (&mut prior, 0.6 * [0.48, 0.12, 0.1, 0.1, 0.2][block]),
            10..=14 => (&mut local, 0.2),
            _ => (&mut prior, 0.4 / context_blocks as f64),
        };
        let pooled = normalized(groups, block, weights);
        for i in 0..n {
            for j in 0..=i {
                matrix[i][j] += weight * dot(&pooled[i], &pooled[j])
            }
        }
    }
    for i in 0..n {
        for j in 0..=i {
            let distance = (local[i][i] + local[j][j] - 2. * local[i][j]).max(0.);
            prior[i][j] = 0.75 * prior[i][j] + 0.25 * (-distance).exp();
            prior[j][i] = prior[i][j];
        }
    }
    prior
}

// Cholesky solve with the query on the right. One solve serves every class.
fn solve(a: &mut Matrix, b: &mut Vector) -> Option<()> {
    for i in 0..b.len() {
        for j in 0..=i {
            let v = a[i][j] - dot(&a[i][..j], &a[j][..j]);
            if i == j {
                if v <= 0. {
                    return None;
                }
                a[i][j] = v.sqrt();
            } else {
                a[i][j] = v / a[j][j]
            }
        }
        b[i] = (b[i] - dot(&a[i][..i], &b[..i])) / a[i][i];
    }
    for i in (0..b.len()).rev() {
        b[i] /= a[i][i];
        for j in 0..i {
            b[j] -= a[i][j] * b[i]
        }
    }
    Some(())
}

pub(super) fn adjust(groups: &[Rc<Features>], counts: &[usize], transitions: bool) -> Vector {
    let n = groups.len() - 1;
    let weights: Vector = counts
        .iter()
        .flat_map(|&c| std::iter::repeat_n(1. / c as f64, c))
        .collect();
    let mut k = gram(groups, &weights, transitions);
    let centers = series(n + 1, |i| dot(&k[i][..n], &weights) / counts.len() as f64);
    let grand = dot(&centers[..n], &weights) / counts.len() as f64;
    let s = series(n, |i| weights[i].sqrt());
    for i in 0..n {
        for j in 0..=i {
            k[i][j] = (k[i][j] - centers[i] - centers[j] + grand) * s[i] * s[j]
        }
    }
    let penalty = 0.1 * (0..n).map(|i| k[i][i]).sum::<f64>() / n as f64;
    for (i, row) in k[..n].iter_mut().enumerate() {
        row[i] += penalty
    }
    let mut rhs = series(n, |i| (k[n][i] - centers[n] - centers[i] + grand) * s[i]);
    if solve(&mut k, &mut rhs).is_none() {
        return vec![0.; counts.len()];
    }
    let mut start = 0;
    counts
        .iter()
        .map(|&c| {
            let end = start + c;
            let v = dot(&rhs[start..end], &s[start..end]);
            start = end;
            v
        })
        .collect()
}
