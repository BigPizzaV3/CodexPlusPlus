// Adapted from Ikaleio/dubias (lmfpd v0.4.0, MIT License) — offline reranker only.
//! Shortlist scoring for a complete group of three answers.
mod context;
mod kernel;
mod sequence;

type Vector = Vec<f64>;
type Matrix = Vec<Vector>;
type Features = Vec<Matrix>;

fn mean(a: &[f64]) -> f64 {
    a.iter().sum::<f64>() / a.len().max(1) as f64
}
fn std(a: &[f64]) -> f64 {
    let m = mean(a);
    (a.iter().map(|x| (x - m).powi(2)).sum::<f64>() / a.len().max(1) as f64).sqrt()
}
fn series(n: usize, f: impl FnMut(usize) -> f64) -> Vector {
    (0..n).map(f).collect()
}
fn rate(n: usize, mut f: impl FnMut(usize) -> bool) -> f64 {
    (0..n).filter(|&i| f(i)).count() as f64 / n.max(1) as f64
}
fn diffs(x: &[f64]) -> Vector {
    x.windows(2).map(|w| w[1] - w[0]).collect()
}
fn turns(d: &[f64]) -> Vector {
    d.windows(2).map(|w| f64::from(w[0] * w[1] < 0.)).collect()
}

fn features(xs: [&[u32]; 3]) -> Features {
    let mut blocks = vec![vec![]; 20];
    let mut summaries = vec![];
    for x in xs {
        let values: Vector = x.iter().map(|&u| u as f64).collect();
        summaries.push(context::describe(&values));
        for (block, values) in blocks.iter_mut().zip(sequence::features(x, &values)) {
            block.push(values)
        }
        for (block, values) in blocks[17..].iter_mut().zip(sequence::transitions(x)) {
            block.push(values)
        }
    }
    for (a, b) in [(0, 1), (0, 2), (1, 2)] {
        blocks[15].push(context::overlap(xs[a], xs[b]));
    }
    blocks[16].push(series(summaries[0].len(), |i| {
        std(&[summaries[0][i], summaries[1][i], summaries[2][i]])
    }));
    blocks
}

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

thread_local! {
    static REFERENCES:RefCell<HashMap<Vec<u32>,Rc<Features>>>=RefCell::new(HashMap::new());
}

fn answer<'a>(words: &mut &'a [u32]) -> Option<&'a [u32]> {
    let (&n, rest) = words.split_first()?;
    let (x, rest) = rest.split_at_checked(n as usize)?;
    if n < 80 || x.iter().any(|v| !(1..=355).contains(v)) {
        return None;
    }
    *words = rest;
    Some(x)
}

// Length-prefixed answers in groups of three. Cache only reference descriptors,
// keyed by the exact numbers, so different detectors and folds may share a thread.
fn group(words: &mut &[u32], reference: bool) -> Option<Rc<Features>> {
    let start = *words;
    let xs = [answer(words)?, answer(words)?, answer(words)?];
    if !reference {
        return Some(Rc::new(features(xs)));
    }
    let key = &start[..start.len() - words.len()];
    Some(REFERENCES.with_borrow_mut(|cache| {
        if let Some(hit) = cache.get(key) {
            return hit.clone();
        }
        if cache.len() >= 1536 {
            cache.clear()
        }
        let value = Rc::new(features(xs));
        cache.insert(key.to_vec(), value.clone());
        value
    }))
}

/// Input contains the shortlist size, each candidate's group count followed by its
/// reference triples, and finally one query triple. Output follows shortlist order.
pub(crate) fn score(mut words: &[u32], transitions: bool) -> Option<Vector> {
    let (&size, rest) = words.split_first()?;
    if !(2..=4).contains(&size) {
        return None;
    }
    words = rest;
    let mut groups = vec![];
    let mut counts = vec![];
    for _ in 0..size {
        let (&count, rest) = words.split_first()?;
        if count == 0 || groups.len() + count as usize > 1024 {
            return None;
        }
        words = rest;
        counts.push(count as usize);
        for _ in 0..count {
            groups.push(group(&mut words, true)?)
        }
    }
    groups.push(group(&mut words, false)?);
    if !words.is_empty() {
        return None;
    }
    Some(kernel::adjust(&groups, &counts, transitions))
}
