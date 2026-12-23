//! Model adapter: turns what a reviewer model returned into a [`Verdict`].
//!
//! This is the judgement layer's boundary, and it holds no authority: nothing
//! here reads or writes a gate result. It is also pure — the caller owns the
//! transport and hands in what came back, so the mapping from a response to a
//! verdict is deterministic and testable.
//!
//! The rule it exists for: **absent judgement is never a pass**. An empty,
//! malformed, cut-off or timed-out response, or no endpoint at all, becomes
//! [`Verdict::Unknown`] with the reason recorded.

use crate::{Finding, Verdict};

/// How much reasoning a model is asked to spend before it answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReasoningEffort {
    Low,
    Medium,
    High,
}

/// Per-request limits for one model.
///
/// Measured: one model needed low reasoning effort to return a verdict in 9s
/// instead of spending 253s and returning nothing. That is a budget artefact,
/// not a capability limit, so the budget is set per model.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ModelBudget {
    pub max_tokens: u32,
    pub reasoning_effort: ReasoningEffort,
}

/// The budget for each model: a default, and overrides keyed by model name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelBudgets {
    default: ModelBudget,
    overrides: Vec<(String, ModelBudget)>,
}

impl ModelBudgets {
    pub fn new(default: ModelBudget) -> Self {
        Self {
            default,
            overrides: Vec::new(),
        }
    }

    /// Sets the budget for `model`, replacing any earlier one.
    pub fn with_model(mut self, model: impl Into<String>, budget: ModelBudget) -> Self {
        let model = model.into();
        self.overrides.retain(|(name, _)| *name != model);
        self.overrides.push((model, budget));
        self
    }

    /// The budget for `model`: its own if one is set, else the default.
    pub fn for_model(&self, model: &str) -> ModelBudget {
        self.overrides
            .iter()
            .find(|(name, _)| name == model)
            .map_or(self.default, |(_, budget)| *budget)
    }
}

/// What came back from asking one model for a review.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelResponse {
    /// No endpoint is configured for the model; nothing was asked.
    NoEndpoint,
    /// The request did not complete in time.
    TimedOut,
    /// The model answered. `content` is `None` when it returned no text.
    Completed {
        finish_reason: Option<String>,
        content: Option<String>,
    },
}

/// A model's judgement: its verdict, and the findings it reported with it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Judgement {
    pub verdict: Verdict,
    pub findings: Vec<Finding>,
}

impl Judgement {
    fn unknown(reason: impl Into<String>) -> Self {
        Self {
            verdict: Verdict::Unknown {
                reason: reason.into(),
            },
            findings: Vec::new(),
        }
    }
}

/// Reads a judgement out of a response. Anything that is not a complete,
/// well-formed answer is `UNKNOWN` with the reason, never a pass and never a
/// fail.
///
/// A complete answer is a JSON object whose `verdict` is `APPROVE`, `CONCERNS`
/// or `REJECT`, with an optional `findings` array of `{"key", "detail"}`. A
/// model cannot return `UNKNOWN` itself; that state is only ever assigned here.
pub fn judgement_from_response(response: &ModelResponse) -> Judgement {
    let (finish_reason, content) = match response {
        ModelResponse::NoEndpoint => return Judgement::unknown("no endpoint"),
        ModelResponse::TimedOut => return Judgement::unknown("timeout"),
        ModelResponse::Completed {
            finish_reason,
            content,
        } => (finish_reason.as_deref(), content.as_deref().unwrap_or("")),
    };
    // A cut-off answer is not an answer, even if what arrived happens to parse.
    if finish_reason == Some("length") {
        return Judgement::unknown("finish=length");
    }
    if content.trim().is_empty() {
        return Judgement::unknown("empty response");
    }
    let value: serde_json::Value = match serde_json::from_str(content.trim()) {
        Ok(value) => value,
        Err(error) => return Judgement::unknown(format!("bad JSON: {error}")),
    };
    let verdict = match value.get("verdict").and_then(|v| v.as_str()) {
        Some("APPROVE") => Verdict::Approve,
        Some("CONCERNS") => Verdict::Concerns,
        Some("REJECT") => Verdict::Reject,
        Some(other) => return Judgement::unknown(format!("unrecognised verdict {other:?}")),
        None => return Judgement::unknown("bad JSON: no \"verdict\" string"),
    };
    let mut findings = Vec::new();
    match value.get("findings") {
        None | Some(serde_json::Value::Null) => {}
        Some(serde_json::Value::Array(items)) => {
            for item in items {
                let key = item.get("key").and_then(|v| v.as_str());
                let detail = item.get("detail").and_then(|v| v.as_str());
                match (key, detail) {
                    (Some(key), Some(detail)) => findings.push(Finding::new(key, detail)),
                    _ => return Judgement::unknown("bad JSON: malformed finding"),
                }
            }
        }
        Some(_) => return Judgement::unknown("bad JSON: \"findings\" is not an array"),
    }
    Judgement { verdict, findings }
}

/// A patch as the reviewer will see it. It can only be built by
/// [`PatchForReview::fit`], so a patch that was cut always carries the notice
/// saying so.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PatchForReview {
    text: String,
    shown_bytes: usize,
    total_bytes: usize,
}

impl PatchForReview {
    /// Keeps at most `max_bytes` of `patch`, cutting on a character boundary.
    /// If anything was cut, a notice with both sizes is appended to the text
    /// the reviewer reads.
    pub fn fit(patch: &str, max_bytes: usize) -> Self {
        let total_bytes = patch.len();
        let mut shown_bytes = total_bytes.min(max_bytes);
        while !patch.is_char_boundary(shown_bytes) {
            shown_bytes -= 1;
        }
        let mut text = patch[..shown_bytes].to_owned();
        if shown_bytes < total_bytes {
            text.push_str(&format!(
                "\n[PATCH TRUNCATED: showing the first {shown_bytes} of {total_bytes} bytes. \
                 The rest was not shown to you; do not approve what you have not seen.]\n"
            ));
        }
        Self {
            text,
            shown_bytes,
            total_bytes,
        }
    }

    /// The text the reviewer reads, notice included.
    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_truncated(&self) -> bool {
        self.shown_bytes < self.total_bytes
    }

    pub fn shown_bytes(&self) -> usize {
        self.shown_bytes
    }

    pub fn total_bytes(&self) -> usize {
        self.total_bytes
    }
}

/// The review prompt. It takes no model, so every reviewer gets the same
/// text: the panel compares models, and a per-model prompt would compare
/// prompts instead.
pub fn review_prompt(task: &str, patch: &PatchForReview) -> String {
    format!(
        "You are reviewing a change. Deterministic checks decide pass/fail; \
         you judge the change itself and cannot override a check.\n\n\
         Task:\n{task}\n\n\
         Patch:\n{patch}\n\n\
         Answer with one JSON object and nothing else:\n\
         {{\"verdict\": \"APPROVE\" | \"CONCERNS\" | \"REJECT\", \
         \"findings\": [{{\"key\": \"<stable-id>\", \"detail\": \"<what is wrong>\"}}]}}\n",
        patch = patch.text(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ModelInstance, Review, ReviewConfig, ReviewPanel};

    fn completed(finish_reason: &str, content: &str) -> ModelResponse {
        ModelResponse::Completed {
            finish_reason: Some(finish_reason.to_owned()),
            content: Some(content.to_owned()),
        }
    }

    fn unknown_reason(response: &ModelResponse) -> String {
        let judgement = judgement_from_response(response);
        assert!(judgement.findings.is_empty());
        match judgement.verdict {
            Verdict::Unknown { reason } => reason,
            other => panic!("expected UNKNOWN, got {other:?}"),
        }
    }

    #[test]
    fn a_well_formed_answer_yields_its_verdict_and_findings() {
        let judgement = judgement_from_response(&completed(
            "stop",
            r#" {"verdict": "CONCERNS", "findings": [{"key": "k1", "detail": "leaks"}]} "#,
        ));
        assert_eq!(judgement.verdict, Verdict::Concerns);
        assert_eq!(judgement.findings, vec![Finding::new("k1", "leaks")]);

        let approve = judgement_from_response(&completed("stop", r#"{"verdict":"APPROVE"}"#));
        assert_eq!(approve.verdict, Verdict::Approve);
        let reject = judgement_from_response(&completed("stop", r#"{"verdict":"REJECT"}"#));
        assert_eq!(reject.verdict, Verdict::Reject);
    }

    #[test]
    fn an_exhausted_token_budget_is_unknown_with_the_finish_reason() {
        let empty = ModelResponse::Completed {
            finish_reason: Some("length".to_owned()),
            content: None,
        };
        assert_eq!(unknown_reason(&empty), "finish=length");
        // Cut off mid-answer: still absent judgement, even though it parses.
        let cut = completed("length", r#"{"verdict":"APPROVE"}"#);
        assert_eq!(unknown_reason(&cut), "finish=length");
    }

    #[test]
    fn an_empty_response_is_unknown() {
        assert_eq!(unknown_reason(&completed("stop", "")), "empty response");
        assert_eq!(unknown_reason(&completed("stop", " \n")), "empty response");
        let none = ModelResponse::Completed {
            finish_reason: None,
            content: None,
        };
        assert_eq!(unknown_reason(&none), "empty response");
    }

    #[test]
    fn a_malformed_response_is_unknown_with_the_reason() {
        for content in [
            "LGTM",
            r#"{"verdict": "APPROVE""#,
            r#"{"findings": []}"#,
            r#"{"verdict": true}"#,
            r#"{"verdict": "APPROVE", "findings": "none"}"#,
            r#"{"verdict": "APPROVE", "findings": [{"key": "k"}]}"#,
        ] {
            let reason = unknown_reason(&completed("stop", content));
            assert!(reason.starts_with("bad JSON"), "{content}: {reason}");
        }
    }

    #[test]
    fn a_verdict_outside_the_three_is_unknown_never_a_pass() {
        for word in ["approve", "LGTM", "PASS", "UNKNOWN"] {
            let content = format!(r#"{{"verdict": "{word}"}}"#);
            let reason = unknown_reason(&completed("stop", &content));
            assert_eq!(reason, format!("unrecognised verdict {word:?}"));
        }
    }

    #[test]
    fn a_timeout_and_a_missing_endpoint_are_unknown() {
        assert_eq!(unknown_reason(&ModelResponse::TimedOut), "timeout");
        assert_eq!(unknown_reason(&ModelResponse::NoEndpoint), "no endpoint");
    }

    #[test]
    fn absent_judgement_stays_visible_in_the_tally_and_blocks_the_merge() {
        let responses = [
            ("model-a", completed("stop", r#"{"verdict":"APPROVE"}"#)),
            ("model-b", completed("length", "")),
            ("model-c", ModelResponse::NoEndpoint),
        ];
        let reviews = responses
            .iter()
            .map(|(model, response)| {
                let judgement = judgement_from_response(response);
                Review {
                    reviewer: ModelInstance::with_family(*model, "prod", Some(*model)),
                    verdict: judgement.verdict,
                    findings: judgement.findings,
                }
            })
            .collect();
        let implementer = ModelInstance::with_family("model-x", "prod", Some("model-x"));
        let panel = ReviewPanel::assemble(&ReviewConfig::default(), implementer, reviews)
            .expect("three independent reviewers");
        assert!(!panel.outcome().is_mergeable());
        let record = panel.pr_record();
        assert!(record.contains("| model-b@prod | UNKNOWN (finish=length) |"));
        assert!(record.contains("| model-c@prod | UNKNOWN (no endpoint) |"));
    }

    #[test]
    fn budget_is_configurable_per_model() {
        let default = ModelBudget {
            max_tokens: 4096,
            reasoning_effort: ReasoningEffort::Medium,
        };
        let low = ModelBudget {
            max_tokens: 16384,
            reasoning_effort: ReasoningEffort::Low,
        };
        let budgets = ModelBudgets::new(default)
            .with_model("model-b", default)
            .with_model("model-b", low);
        assert_eq!(budgets.for_model("model-a"), default);
        assert_eq!(budgets.for_model("model-b"), low);
    }

    #[test]
    fn a_patch_that_fits_is_passed_through_unchanged() {
        let patch = PatchForReview::fit("+one\n", 5);
        assert_eq!(patch.text(), "+one\n");
        assert!(!patch.is_truncated());
    }

    #[test]
    fn a_truncated_patch_tells_the_reviewer_how_much_was_cut() {
        let patch = PatchForReview::fit("+añb\n", 3);
        // The cut falls back to a character boundary: `ñ` is two bytes.
        assert!(patch.is_truncated());
        assert_eq!((patch.shown_bytes(), patch.total_bytes()), (2, 6));
        assert!(patch.text().starts_with("+a\n[PATCH TRUNCATED"));
        assert!(patch.text().contains("the first 2 of 6 bytes"));
        // The notice reaches the reviewer: it is in the prompt itself.
        assert!(review_prompt("task", &patch).contains("[PATCH TRUNCATED"));
    }

    #[test]
    fn the_prompt_carries_the_task_and_patch_and_takes_no_model() {
        let patch = PatchForReview::fit("+one\n", 100);
        let prompt = review_prompt("fix the leak", &patch);
        assert!(prompt.contains("fix the leak"));
        assert!(prompt.contains("+one\n"));
        assert!(!prompt.contains("TRUNCATED"));
        assert_eq!(prompt, review_prompt("fix the leak", &patch));
    }
}
