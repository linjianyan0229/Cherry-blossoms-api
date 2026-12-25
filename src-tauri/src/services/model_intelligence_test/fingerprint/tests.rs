use super::*;

/// A deterministic, model-like response used by transport tests. Production
/// scoring always uses the published Dubias reference detector.
pub(crate) fn numbers() -> String {
    (1..=320)
        .map(|number| number.to_string())
        .collect::<Vec<_>>()
        .join(", ")
}

#[test]
fn generates_three_independent_dubias_challenges() {
    let challenges = challenges().unwrap();
    assert_eq!(challenges.len(), SAMPLE_COUNT);
    assert!(challenges.iter().all(|challenge| {
        challenge.expected_count >= 292
            && challenge.expected_count <= 332
            && challenge
                .prompt
                .contains(&challenge.expected_count.to_string())
    }));
    assert!(challenges.windows(2).all(|pair| pair[0].id != pair[1].id));
}

#[test]
fn parses_and_summarizes_complete_fixture_round() {
    let challenges = vec![
        Challenge {
            id: "a".into(),
            expected_count: 320,
            prompt: "a".into(),
        },
        Challenge {
            id: "b".into(),
            expected_count: 320,
            prompt: "b".into(),
        },
        Challenge {
            id: "c".into(),
            expected_count: 320,
            prompt: "c".into(),
        },
    ];
    let answers = (0..3)
        .map(|_| {
            Ok(Answer {
                text: numbers(),
                input_tokens: Some(10),
                output_tokens: Some(20),
            })
        })
        .collect();
    let round = score(Scorer::Fixture, &challenges, answers).unwrap();
    assert_eq!(round.fingerprint.decision, Decision::Scored);
    assert_eq!(round.fingerprint.used_samples, 3);
    assert_eq!(round.fingerprint.candidates[0].model, "fixture-model");
    assert_eq!(round.input_tokens, Some(30));
    assert_eq!(round.output_tokens, Some(60));
    assert!(round
        .fingerprint
        .samples
        .iter()
        .all(|sample| sample.accepted));
}

#[test]
fn failed_samples_are_preserved_as_unscorable() {
    let challenges = (0..3)
        .map(|index| Challenge {
            id: index.to_string(),
            expected_count: 320,
            prompt: String::new(),
        })
        .collect::<Vec<_>>();
    let answers = vec![
        Ok(Answer {
            text: numbers(),
            input_tokens: None,
            output_tokens: None,
        }),
        Err("upstream failed".into()),
        Ok(Answer {
            text: "22".into(),
            input_tokens: None,
            output_tokens: None,
        }),
    ];
    let round = score(Scorer::Fixture, &challenges, answers).unwrap();
    assert_eq!(round.fingerprint.decision, Decision::Unscorable);
    assert_eq!(round.fingerprint.used_samples, 1);
    assert_eq!(
        round.fingerprint.samples[1].error.as_deref(),
        Some("upstream failed")
    );
}
