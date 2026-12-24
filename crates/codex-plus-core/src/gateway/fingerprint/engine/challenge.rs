// Adapted from Ikaleio/dubias (lmfpd v0.4.0, MIT License) — offline challenge generation.
//! Challenge prompts (`shared/challenge-browser.js`), from the embedded `templates.json`.

use std::sync::LazyLock;

use serde::Deserialize;

use super::{Challenge, Error};

#[derive(Deserialize)]
struct Language {
    space: String,
    openings: Vec<String>,
    actions: Vec<String>,
    request: String,
    rules: String,
    endings: Vec<String>,
    separators: Vec<String>,
    start: String,
}

#[derive(Deserialize)]
struct Templates {
    languages: Vec<Language>,
}

static TEMPLATES: LazyLock<Vec<Language>> = LazyLock::new(|| {
    serde_json::from_str::<Templates>(include_str!("templates.json"))
        .expect("templates.json is valid")
        .languages
});

/// 从 OS CSPRNG（复用 `uuid::Uuid::new_v4()` 字节，无额外依赖）取一个无偏随机下标。
fn random_index(length: usize) -> Result<usize, Error> {
    if length == 0 {
        return Err(Error::new("Random source received an empty slice."));
    }
    let length = length as u64;
    let limit = (1u64 << 32) / length * length;
    loop {
        let bytes = uuid::Uuid::new_v4();
        let raw = bytes.as_bytes();
        let value = u64::from(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]));
        if value < limit {
            return Ok((value % length) as usize);
        }
    }
}

fn choose<T>(values: &[T]) -> Result<&T, Error> {
    Ok(&values[random_index(values.len())?])
}

/// 生成 1..=3 条互不重复期望长度（292..=332）的随机整数挑战。
pub(in super::super) fn generate_challenges(count: usize) -> Result<Vec<Challenge>, Error> {
    if !(1..=3).contains(&count) {
        return Err(Error::new("count must be an integer from 1 to 3."));
    }
    let mut available: Vec<u64> = (292..=332).collect();
    let mut lengths = Vec::with_capacity(count);
    while lengths.len() < count {
        lengths.push(available.remove(random_index(available.len())?));
    }
    lengths
        .into_iter()
        .enumerate()
        .map(|(index, length)| {
            let language = choose(&TEMPLATES)?;
            let request = language
                .request
                .replacen("{action}", choose(&language.actions)?, 1)
                .replacen("{count}", &length.to_string(), 1);
            let prompt = [
                choose(&language.openings)?.as_str(),
                &request,
                &language.rules,
                choose(&language.endings)?.as_str(),
                choose(&language.separators)?.as_str(),
                &language.start,
            ]
            .join(&language.space);
            Ok(Challenge {
                id: format!("probe-{}-{}", index + 1, uuid::Uuid::new_v4()),
                expected_count: length,
                prompt,
            })
        })
        .collect()
}
