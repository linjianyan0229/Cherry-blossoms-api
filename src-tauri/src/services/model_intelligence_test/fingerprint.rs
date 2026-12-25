//! Use Dubias for challenge generation and local scoring, and the app's own
//! transport for credentials, proxy configuration, deadlines and cancellation.

#[cfg(not(test))]
use std::sync::Arc;
#[cfg(not(test))]
use std::time::{Duration, Instant};

use lmfpd::{Analysis, Challenge, Decision, Output};
#[cfg(not(test))]
use lmfpd::{Detector, LoadOptions};
use serde::{Deserialize, Serialize};
#[cfg(not(test))]
use tokio::sync::Mutex;

use super::direct::{Answer, ApiClient};
use super::{new_session_id, TestSnapshot};

pub(super) const SAMPLE_COUNT: usize = 3;

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Fingerprint {
    pub decision: Decision,
    pub reference_built_at: String,
    pub used_samples: usize,
    pub candidates: Vec<Candidate>,
    pub samples: Vec<Sample>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Candidate {
    pub model: String,
    pub display_name: String,
    pub score: f64,
    pub probability: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Sample {
    pub expected_count: u64,
    pub parsed_count: usize,
    pub accepted: bool,
    pub error: Option<String>,
}

pub(super) struct Round {
    pub fingerprint: Fingerprint,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
}

#[cfg(not(test))]
type CachedDetector = Option<(Instant, Result<Arc<Detector>, String>)>;
#[cfg(not(test))]
static REFERENCE: Mutex<CachedDetector> = Mutex::const_new(None);

pub(super) enum Scorer {
    #[cfg(not(test))]
    Detector(Arc<Detector>),
    #[cfg(test)]
    Fixture,
}

#[cfg(not(test))]
pub(super) async fn detector() -> Result<Arc<Detector>, String> {
    let mut cached = REFERENCE.lock().await;
    if let Some((checked, result)) = &*cached {
        let ttl = Duration::from_secs(if result.is_ok() { 600 } else { 30 });
        if checked.elapsed() < ttl {
            return result.clone();
        }
    }
    // The SDK downloads and caches only public detector data. No provider
    // configuration, credentials or samples are passed to this loader.
    let result = tokio::task::spawn_blocking(|| Detector::load(&LoadOptions::default()))
        .await
        .map_err(|_| "读取 Dubias 参考数据失败".to_string())
        .and_then(|result| {
            result
                .map(Arc::new)
                .map_err(|_| "无法加载 Dubias 参考数据，请检查网络或稍后重试".to_string())
        });
    *cached = Some((Instant::now(), result.clone()));
    result
}

pub(super) async fn load(_api: &ApiClient) -> Result<Scorer, String> {
    #[cfg(test)]
    return Ok(Scorer::Fixture);
    #[cfg(not(test))]
    detector().await.map(Scorer::Detector)
}

pub(super) fn challenges() -> Result<Vec<Challenge>, String> {
    lmfpd::generate_challenges(SAMPLE_COUNT).map_err(|_| "无法生成 Dubias 检测挑战".to_string())
}

pub(super) async fn run(
    api: &ApiClient,
    snapshot: &TestSnapshot,
    index: usize,
    detector: Scorer,
    challenges: Vec<Challenge>,
    session: &str,
) -> Result<Round, String> {
    let answers = futures::future::join_all(challenges.iter().enumerate().map(
        |(sample, challenge)| async move {
            let session = if sample == 0 {
                session.to_owned()
            } else {
                new_session_id()
            };
            api.test(snapshot, index, &session, &challenge.prompt).await
        },
    ))
    .await;
    tokio::task::spawn_blocking(move || score(detector, &challenges, answers))
        .await
        .map_err(|_| "Dubias 模型指纹评分失败".to_string())?
}

fn score(
    detector: Scorer,
    challenges: &[Challenge],
    answers: Vec<Result<Answer, String>>,
) -> Result<Round, String> {
    let mut outputs = Vec::with_capacity(SAMPLE_COUNT);
    let mut samples = Vec::with_capacity(SAMPLE_COUNT);
    let mut input_tokens = None::<u64>;
    let mut output_tokens = None::<u64>;
    for (challenge, answer) in challenges.iter().zip(answers) {
        let (raw_text, error) = match answer {
            Ok(answer) => {
                if let Some(tokens) = answer.input_tokens {
                    input_tokens = Some(input_tokens.unwrap_or(0).saturating_add(tokens));
                }
                if let Some(tokens) = answer.output_tokens {
                    output_tokens = Some(output_tokens.unwrap_or(0).saturating_add(tokens));
                }
                (answer.text, None)
            }
            Err(error) => (String::new(), Some(error)),
        };
        let numbers = lmfpd::parse_numbers(&raw_text);
        samples.push(Sample {
            expected_count: challenge.expected_count,
            parsed_count: numbers.len(),
            accepted: false,
            error,
        });
        outputs.push(Output {
            text: raw_text,
            expected_count: challenge.expected_count,
        });
    }
    let (reference_built_at, analysis): (String, Analysis) = match detector {
        #[cfg(not(test))]
        Scorer::Detector(detector) => {
            let built_at = detector.built_at().to_owned();
            let analysis = detector
                .analyze(&outputs, false)
                .map_err(|_| "Dubias 无法对本轮样本评分".to_string())?;
            (built_at, analysis)
        }
        #[cfg(test)]
        Scorer::Fixture => {
            let used_outputs = samples
                .iter()
                .filter(|sample| sample.parsed_count >= 80)
                .count();
            let complete = used_outputs == SAMPLE_COUNT;
            let analysis = Analysis {
                decision: if complete {
                    Decision::Scored
                } else {
                    Decision::Unscorable
                },
                prediction: if complete {
                    "fixture-model".into()
                } else {
                    String::new()
                },
                prediction_name: if complete {
                    "Fixture model".into()
                } else {
                    String::new()
                },
                family_prediction: String::new(),
                family_prediction_name: String::new(),
                results: if complete {
                    vec![lmfpd::AnalysisResult {
                        model: "fixture-model".into(),
                        display_name: "Fixture model".into(),
                        family: "fixture".into(),
                        family_name: "Fixture".into(),
                        score: 1.0,
                        probability: Some(1.0),
                    }]
                } else {
                    Vec::new()
                },
                ranking_score: complete.then_some(1.0),
                probability: complete.then_some(1.0),
                probability_status: lmfpd::ProbabilityStatus::Unavailable,
                probability_scope: None,
                calibration: None,
                used_outputs,
                diagnostics: samples
                    .iter()
                    .enumerate()
                    .map(|(index, sample)| lmfpd::Diagnostic {
                        index,
                        parsed_numbers: sample.parsed_count,
                        minimum_numbers: 80,
                        accepted: sample.parsed_count >= 80,
                        raw_out_of_range_count: 0,
                    })
                    .collect(),
                sequence: None,
                method: "test-fixture".into(),
                model_version: lmfpd::ModelVersion {
                    base_sha256: "test-fixture".into(),
                },
                evidence: lmfpd::Evidence {
                    insufficient: true,
                    label: "Test fixture".into(),
                    reason: "Classifier intentionally stubbed in transport tests".into(),
                    threshold: None,
                    method: "test-fixture".into(),
                },
            };
            ("test-fixture".into(), analysis)
        }
    };
    Ok(Round {
        fingerprint: summarize(&reference_built_at, analysis, samples),
        input_tokens,
        output_tokens,
    })
}

fn summarize(
    reference_built_at: &str,
    analysis: Analysis,
    mut samples: Vec<Sample>,
) -> Fingerprint {
    for diagnostic in analysis.diagnostics {
        samples[diagnostic.index].accepted = diagnostic.accepted;
    }
    Fingerprint {
        decision: analysis.decision,
        reference_built_at: reference_built_at.to_owned(),
        used_samples: analysis.used_outputs,
        candidates: analysis
            .results
            .into_iter()
            .take(5)
            .map(|candidate| Candidate {
                model: candidate.model,
                display_name: candidate.display_name,
                score: candidate.score,
                probability: candidate.probability,
            })
            .collect(),
        samples,
    }
}

#[cfg(test)]
pub(super) mod tests;
