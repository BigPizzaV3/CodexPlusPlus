//! 纯离线模型数字指纹引擎（零外部 HTTP / TLS / regex / getrandom 依赖）。
//!
//! 改编自 `Ikaleio/dubias`（`lmfpd` v0.4.0，MIT License）：
//! 仅保留本地挑战生成、参考库解码与离线打分算法，不引入任何网络请求客户端。

mod analysis;
mod challenge;
mod codec;
mod data;
mod error;
mod features;
mod numeric;
mod ranker;
mod rerank;

use std::path::Path;

use serde::{Deserialize, Serialize};

pub(super) use challenge::generate_challenges;
pub(super) use error::Error;
pub(super) use features::parse_numbers;

/// 一轮模型回复及其挑战要求的数量。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Output {
    pub text: String,
    pub expected_count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Challenge {
    #[allow(dead_code)]
    pub id: String,
    pub expected_count: u64,
    pub prompt: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Decision {
    Scored,
    Partial,
    Unscorable,
    NotModel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ProbabilityStatus {
    Unavailable,
    ReferenceCalibrated,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct AnalysisResult {
    pub model: String,
    pub display_name: String,
    pub family: String,
    pub family_name: String,
    pub score: f64,
    pub probability: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Calibration {
    pub method: String,
    pub run: String,
    pub tau: f64,
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Diagnostic {
    pub index: usize,
    pub parsed_numbers: usize,
    pub minimum_numbers: u64,
    pub accepted: bool,
    pub raw_out_of_range_count: usize,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Sequence {
    pub autocorrelation: f64,
    pub small_step_share: f64,
    pub model_like: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct ModelVersion {
    pub base_sha256: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Evidence {
    pub insufficient: bool,
    pub label: String,
    pub reason: String,
    pub threshold: Option<f64>,
    pub method: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(super) struct Analysis {
    pub decision: Decision,
    pub prediction: String,
    pub prediction_name: String,
    pub family_prediction: String,
    pub family_prediction_name: String,
    pub results: Vec<AnalysisResult>,
    pub ranking_score: Option<f64>,
    pub probability: Option<f64>,
    pub probability_status: ProbabilityStatus,
    pub probability_scope: Option<String>,
    pub calibration: Option<Calibration>,
    pub used_outputs: usize,
    pub diagnostics: Vec<Diagnostic>,
    pub sequence: Option<Sequence>,
    pub method: String,
    pub model_version: ModelVersion,
    pub evidence: Evidence,
}

/// 已解码的离线指纹检测器。
pub(super) struct Detector {
    data: data::ReferenceData,
}

impl Detector {
    /// 仅从本地目录加载 `unified_bank.json` 与 `shared_detector.bin`。
    pub(super) fn load_dir(dir: &Path) -> Result<Self, Error> {
        let data = data::read_dir(dir)?;
        Ok(Self { data })
    }

    /// 对采样输出执行纯本地离线打分。
    pub(super) fn analyze(&self, outputs: &[Output], strict: bool) -> Result<Analysis, Error> {
        analysis::analyze_outputs(outputs, &self.data, strict)
    }
}
