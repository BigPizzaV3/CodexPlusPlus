// Adapted from Ikaleio/dubias (lmfpd v0.4.0, MIT License) — offline local directory decoder only.
//! Reference data decoder for local cache directories (`unified_bank.json` + `shared_detector.bin`).

use std::fs;
use std::path::Path;

use serde::Deserialize;
use serde_json::Value;

use super::codec;
use super::ranker::Ranker;
use super::{Calibration, Error};

const DETECTOR_SCHEMA: &str = "shared-detector-v2";
const BANK: &str = "unified_bank.json";
const DETECTOR: &str = "shared_detector.bin";

pub(super) struct Model {
    pub id: String,
    pub display_name: String,
    pub family: String,
    pub family_name: String,
}

/// The decoded bank and detector, ready for local scoring.
pub(super) struct ReferenceData {
    #[allow(dead_code)]
    pub built_at: String,
    pub models: Vec<Model>,
    pub base_sha256: String,
    pub ranker: Ranker,
    pub rerank: Option<Vec<Vec<u32>>>,
    pub transitions: bool,
    /// The calibration output and its temperature, present only when its binding matches this detector.
    pub calibration: Option<(Calibration, f64)>,
}

#[derive(Deserialize)]
struct Bank {
    #[serde(default)]
    built_at: Option<String>,
    #[serde(default)]
    models: Vec<BankModel>,
}

#[derive(Deserialize)]
struct BankModel {
    id: String,
    display_name: String,
    family: String,
    family_name: String,
    response_count: f64,
}

fn string<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key)?.as_str()
}

fn strings(value: Option<&Value>) -> Option<Vec<&str>> {
    value?.as_array()?.iter().map(Value::as_str).collect()
}

/// The calibration head of `calibrateRanking`, checked once at load instead of on every call.
fn calibration(detector: &Value, model_ids: &[&str]) -> Option<(Calibration, f64)> {
    let head = detector.get("calibration")?;
    let binding = head.get("binding")?;
    let shortlist_tau = if detector["rerank_version"] == 2 { "transition_tau" } else { "rerank_tau" };
    let tau = head.get(if detector.get("rerank").is_some() { shortlist_tau } else { "tau" })?.as_f64()?;
    let valid = string(head, "schema") == Some("shared-confidence-v2")
        && string(head, "method") == Some("ranking-temperature")
        && tau.is_finite()
        && (0.001..=1000.0).contains(&tau)
        && string(binding, "base_sha256").is_some_and(|s| Some(s) == string(detector, "base_sha256"))
        && string(binding, "reference_sha256").is_some_and(|s| Some(s) == string(detector, "source_reference_sha256"))
        && strings(binding.get("model_ids")).is_some_and(|ids| ids == model_ids);
    valid.then(|| {
        let output = Calibration {
            method: "ranking-temperature".into(),
            run: string(head, "calibration_run").unwrap_or_default().into(),
            tau,
            sha256: string(detector, "calibration_sha256").map(Into::into),
        };
        (output, tau)
    })
}

fn decode_data(bank: &[u8], detector: &[u8], bank_name: &str, detector_name: &str) -> Result<ReferenceData, Error> {
    let bank: Bank = serde_json::from_slice(bank).map_err(|_| Error::new(format!("Cannot read {bank_name}.")))?;
    let cannot_read_detector = || Error::new(format!("Cannot read {detector_name}."));
    let decoded = codec::decode(detector).ok_or_else(cannot_read_detector)?;
    let header = &decoded.header;
    let model_ids = strings(header.get("model_ids")).unwrap_or_default();
    let response_counts = header.get("response_counts").and_then(|v| decoded.vec(v)).unwrap_or_default();
    let matches = string(header, "schema") == Some(DETECTOR_SCHEMA)
        && bank.built_at.is_some()
        && bank.built_at.as_deref() == string(header, "bank_built_at")
        && bank.models.len() == model_ids.len()
        && response_counts.len() == model_ids.len()
        && bank.models.iter().zip(&model_ids).zip(&response_counts).all(|((model, id), count)| {
            model.id == *id && model.response_count == *count
        });
    if !matches {
        return Err(Error::new("The reference bank does not match its detector."));
    }
    let ranker = decoded.ranker(model_ids.len()).ok_or_else(cannot_read_detector)?;
    let calibration = calibration(header, &model_ids);
    let rerank = if let Some(value) = header.get("rerank") {
        let rows = value.as_array().filter(|v| v.len() == model_ids.len()).ok_or_else(cannot_read_detector)?;
        let mut groups = Vec::with_capacity(rows.len());
        for row in rows {
            let numbers = decoded.vec(row).ok_or_else(cannot_read_detector)?;
            groups.push(numbers.into_iter().map(|x| x as u32).collect());
        }
        Some(groups)
    } else {
        None
    };
    Ok(ReferenceData {
        built_at: bank.built_at.unwrap_or_default(),
        base_sha256: string(header, "base_sha256").ok_or_else(cannot_read_detector)?.into(),
        models: bank
            .models
            .into_iter()
            .map(|m| Model { id: m.id, display_name: m.display_name, family: m.family, family_name: m.family_name })
            .collect(),
        ranker,
        rerank,
        transitions: header["rerank_version"] == 2,
        calibration,
    })
}

/// 从本地缓存目录读取 `unified_bank.json` 与 `shared_detector.bin`。
pub(super) fn read_dir(dir: &Path) -> Result<ReferenceData, Error> {
    let (bank_path, detector_path) = (dir.join(BANK), dir.join(DETECTOR));
    let read = |path: &Path| fs::read(path).map_err(|_| Error::new(format!("Cannot read {}.", path.display())));
    let bank = read(&bank_path)?;
    let detector = read(&detector_path)?;
    decode_data(&bank, &detector, &bank_path.display().to_string(), &detector_path.display().to_string())
}
