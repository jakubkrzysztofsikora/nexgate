//! Rule-based request classification used by complexity-router models.

use crate::config::ComplexityRouter;
use serde_json::Value;

const CODE_KEYWORDS: &[&str] = &[
    "function",
    "class",
    "def",
    "const",
    "let",
    "var",
    "import",
    "export",
    "return",
    "async",
    "await",
    "try",
    "catch",
    "exception",
    "error",
    "debug",
    "api",
    "endpoint",
    "request",
    "response",
    "database",
    "sql",
    "query",
    "schema",
    "algorithm",
    "implement",
    "refactor",
    "optimize",
    "python",
    "javascript",
    "typescript",
    "java",
    "rust",
    "golang",
    "react",
    "vue",
    "angular",
    "node",
    "docker",
    "kubernetes",
    "git",
    "commit",
    "merge",
    "branch",
    "pull request",
];

const REASONING_KEYWORDS: &[&str] = &[
    "step by step",
    "think through",
    "let's think",
    "reason through",
    "analyze this",
    "break down",
    "explain your reasoning",
    "show your work",
    "chain of thought",
    "think carefully",
    "consider all",
    "evaluate",
    "pros and cons",
    "compare and contrast",
    "weigh the options",
    "logical",
    "deduce",
    "infer",
    "conclude",
];

const TECHNICAL_KEYWORDS: &[&str] = &[
    "architecture",
    "distributed",
    "scalable",
    "microservice",
    "machine learning",
    "neural network",
    "deep learning",
    "encryption",
    "authentication",
    "authorization",
    "performance",
    "latency",
    "throughput",
    "benchmark",
    "concurrency",
    "parallel",
    "threading",
    "memory",
    "cpu",
    "gpu",
    "optimization",
    "protocol",
    "tcp",
    "http",
    "grpc",
    "websocket",
    "container",
    "orchestration",
];

const SIMPLE_KEYWORDS: &[&str] = &[
    "what is",
    "what's",
    "define",
    "definition of",
    "who is",
    "who was",
    "when did",
    "when was",
    "where is",
    "where was",
    "how many",
    "how much",
    "yes or no",
    "true or false",
    "simple",
    "brief",
    "short",
    "quick",
    "hello",
    "hi",
    "hey",
    "thanks",
    "thank you",
    "goodbye",
    "bye",
    "okay",
];

const REMINDER_OPEN: &str = "<system-reminder>";
const REMINDER_CLOSE: &str = "</system-reminder>";

const SIMPLE_TOKEN_THRESHOLD: usize = 15;
const COMPLEX_TOKEN_THRESHOLD: usize = 400;

const WEIGHT_TOKEN_COUNT: f64 = 0.10;
const WEIGHT_CODE: f64 = 0.30;
const WEIGHT_REASONING: f64 = 0.25;
const WEIGHT_TECHNICAL: f64 = 0.25;
const WEIGHT_SIMPLE: f64 = 0.05;
const WEIGHT_MULTI_STEP: f64 = 0.03;
const WEIGHT_QUESTIONS: f64 = 0.02;

#[derive(Clone, Debug, PartialEq)]
pub struct Decision {
    pub tier: String,
    pub score: f64,
    pub signals: Vec<String>,
    pub rule_override: bool,
}

const MAX_SESSION_ID_CHARS: usize = 128;
const MAX_CLASSIFY_CHARS: usize = 16_384;

pub fn classify(router: &ComplexityRouter, ask: &str) -> Decision {
    // Keyword scanning is linear in the ask; a 64 MiB body must not turn one
    // routed request into a multi-second scan.
    let ask: String = ask.chars().take(MAX_CLASSIFY_CHARS).collect();
    let ask = ask.as_str();
    let lowered = ask.to_lowercase();
    if let Some(tier) = keyword_rule_tier(router, &lowered) {
        return Decision {
            tier,
            score: 0.0,
            signals: vec!["keyword rule".to_string()],
            rule_override: true,
        };
    }

    let estimated_tokens = ask.chars().count() / 4;
    let token_score = if estimated_tokens < SIMPLE_TOKEN_THRESHOLD {
        -1.0
    } else if estimated_tokens > COMPLEX_TOKEN_THRESHOLD {
        1.0
    } else {
        0.0
    };

    let code_hits = count_matches(&lowered, CODE_KEYWORDS);
    let reasoning_hits = count_matches(&lowered, REASONING_KEYWORDS);
    let mut technical: Vec<&str> = TECHNICAL_KEYWORDS.to_vec();
    technical.extend(router.custom_technical_keywords.iter().map(String::as_str));
    let technical_hits = count_matches(&lowered, &technical);
    let simple_hits = count_matches(&lowered, SIMPLE_KEYWORDS);

    let mut signals = Vec::new();
    if token_score != 0.0 {
        signals.push(format!("tokens ({estimated_tokens})"));
    }
    if code_hits > 0 {
        signals.push(format!("code ({code_hits})"));
    }
    if reasoning_hits > 0 {
        signals.push(format!("reasoning ({reasoning_hits})"));
    }
    if technical_hits > 0 {
        signals.push(format!("technical ({technical_hits})"));
    }
    if simple_hits > 0 {
        signals.push(format!("simple ({simple_hits})"));
    }
    if has_multi_step(&lowered) {
        signals.push("multi-step".to_string());
    }
    let questions = ask.matches('?').count();
    if questions > 3 {
        signals.push(format!("{questions} questions"));
    }

    let score = WEIGHT_TOKEN_COUNT * token_score
        + WEIGHT_CODE * band(code_hits, 1, 2, 0.5, 1.0)
        + WEIGHT_REASONING * band(reasoning_hits, 1, 2, 0.7, 1.0)
        + WEIGHT_TECHNICAL * band(technical_hits, 2, 4, 0.5, 1.0)
        + WEIGHT_SIMPLE * band(simple_hits, 1, 2, -1.0, -1.0)
        + WEIGHT_MULTI_STEP * if has_multi_step(&lowered) { 0.5 } else { 0.0 }
        + WEIGHT_QUESTIONS * if questions > 3 { 0.5 } else { 0.0 };

    let boundaries = router.boundaries;
    let tier = if reasoning_hits >= 2 && score >= boundaries.simple_medium {
        "REASONING"
    } else if score < boundaries.simple_medium {
        "SIMPLE"
    } else if score < boundaries.medium_complex {
        "MEDIUM"
    } else if score < boundaries.complex_reasoning {
        "COMPLEX"
    } else {
        "REASONING"
    };

    Decision {
        tier: tier.to_string(),
        score,
        signals,
        rule_override: false,
    }
}

pub fn candidates(router: &ComplexityRouter, tier: &str) -> Vec<String> {
    let mut pool = router.tiers.get(tier).cloned().unwrap_or_default();
    if pool.is_empty() && router.default_model.is_none() {
        pool = router.tiers.get("MEDIUM").cloned().unwrap_or_default();
    }
    if let Some(default_model) = &router.default_model {
        if !pool.iter().any(|model| model == default_model) {
            pool.push(default_model.clone());
        }
    }
    pool
}

pub fn session_id(payload: &Value) -> Option<String> {
    for key in ["litellm_metadata", "metadata"] {
        if let Some(value) = payload
            .get(key)
            .and_then(|metadata| metadata.get("session_id"))
        {
            match value {
                // A session id becomes a map key; refuse absurd ones instead of
                // letting a caller size the affinity store.
                Value::String(text)
                    if !text.is_empty() && text.chars().count() <= MAX_SESSION_ID_CHARS =>
                {
                    return Some(text.clone())
                }
                Value::Number(number) => return Some(number.to_string()),
                _ => {}
            }
        }
    }
    None
}

pub fn human_ask(payload: &Value) -> Option<String> {
    if let Some(messages) = payload.get("messages").and_then(Value::as_array) {
        for message in messages.iter().rev() {
            if message.get("role").and_then(Value::as_str) != Some("user") {
                continue;
            }
            if let Some(text) = human_text(message.get("content")) {
                return Some(text);
            }
        }
        return None;
    }
    match payload.get("input") {
        Some(Value::String(text)) => {
            let stripped = strip_reminders(text);
            return (!stripped.is_empty()).then_some(stripped);
        }
        Some(Value::Array(items)) => {
            for item in items.iter().rev() {
                let is_user = item.get("role").and_then(Value::as_str) == Some("user")
                    || item.get("type").and_then(Value::as_str) == Some("message");
                if !is_user {
                    continue;
                }
                if let Some(text) = human_text(item.get("content")) {
                    return Some(text);
                }
            }
        }
        _ => {}
    }
    None
}

fn human_text(content: Option<&Value>) -> Option<String> {
    let text = match content? {
        Value::String(text) => text.clone(),
        Value::Array(parts) => parts
            .iter()
            .filter(|part| {
                matches!(
                    part.get("type").and_then(Value::as_str),
                    Some("text") | Some("input_text")
                )
            })
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(" "),
        _ => return None,
    };
    let stripped = strip_reminders(&text);
    (!stripped.is_empty()).then_some(stripped)
}

fn strip_reminders(text: &str) -> String {
    // Every index below comes from `lowered`; slicing `text` with them panics
    // whenever lowercasing changes byte lengths (e.g. U+0130).
    let lowered = text.to_lowercase();
    let mut kept = Vec::new();
    let mut cursor = 0;
    while let Some(start) = lowered[cursor..].find(REMINDER_OPEN) {
        let open = cursor + start;
        let Some(end) = lowered[open..].find(REMINDER_CLOSE) else {
            break;
        };
        let close = open + end + REMINDER_CLOSE.len();
        let segment = lowered[cursor..open].trim();
        if !segment.is_empty() {
            kept.push(segment);
        }
        cursor = close;
    }
    let tail = lowered[cursor..].trim();
    if !tail.is_empty() {
        kept.push(tail);
    }
    kept.join(" ")
}

fn keyword_rule_tier(router: &ComplexityRouter, lowered: &str) -> Option<String> {
    let mut best: Option<&str> = None;
    for rule in &router.keyword_rules {
        if !rule
            .keywords
            .iter()
            .any(|keyword| keyword_matches(lowered, keyword))
        {
            continue;
        }
        let severity = ComplexityRouter::TIERS
            .iter()
            .position(|tier| *tier == rule.tier)?;
        if best.is_none_or(|current| {
            let current_severity = ComplexityRouter::TIERS
                .iter()
                .position(|tier| *tier == current)
                .unwrap_or(0);
            severity > current_severity
        }) {
            best = Some(rule.tier.as_str());
        }
    }
    best.map(str::to_string)
}

fn band(hits: usize, low: usize, high: usize, low_score: f64, high_score: f64) -> f64 {
    if hits >= high {
        high_score
    } else if hits >= low {
        low_score
    } else {
        0.0
    }
}

fn count_matches(lowered: &str, keywords: &[&str]) -> usize {
    keywords
        .iter()
        .filter(|keyword| keyword_matches(lowered, keyword))
        .count()
}

fn keyword_matches(lowered: &str, keyword: &str) -> bool {
    let keyword = keyword.to_lowercase();
    if keyword.is_empty() {
        return false;
    }
    if keyword.contains(' ') || keyword.chars().any(is_cjk) {
        return lowered.contains(&keyword);
    }
    let mut cursor = 0;
    while let Some(offset) = lowered[cursor..].find(&keyword) {
        let start = cursor + offset;
        let end = start + keyword.len();
        let before_ok = lowered[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word(c));
        let after_ok = lowered[end..].chars().next().is_none_or(|c| !is_word(c));
        if before_ok && after_ok {
            return true;
        }
        cursor = start + 1;
    }
    false
}

fn is_word(character: char) -> bool {
    character.is_alphanumeric() || character == '_'
}

fn is_cjk(character: char) -> bool {
    matches!(
        character as u32,
        0x3040..=0x30FF
            | 0x3400..=0x4DBF
            | 0x4E00..=0x9FFF
            | 0xF900..=0xFAFF
            | 0xFF66..=0xFF9F
            | 0x20000..=0x3FFFF
    )
}

fn has_multi_step(lowered: &str) -> bool {
    lowered.lines().any(|line| {
        if let Some(first) = line.find("first") {
            if line[first..].contains("then") {
                return true;
            }
        }
        if let Some(step) = line.find("step") {
            if line[step + 4..]
                .trim_start()
                .chars()
                .next()
                .is_some_and(|c| c.is_ascii_digit())
            {
                return true;
            }
        }
        let bytes = line.as_bytes();
        for window in bytes.windows(3) {
            if window[0].is_ascii_digit() && window[1] == b'.' && window[2].is_ascii_whitespace() {
                return true;
            }
            if window[0].is_ascii_lowercase()
                && window[1] == b')'
                && window[2].is_ascii_whitespace()
            {
                return true;
            }
        }
        false
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::KeywordTierRule;
    use serde_json::json;

    fn router() -> ComplexityRouter {
        let mut router = ComplexityRouter::default();
        router
            .tiers
            .insert("SIMPLE".into(), vec!["cheap".into(), "cheaper".into()]);
        router.tiers.insert("REASONING".into(), vec!["deep".into()]);
        router.default_model = Some("fallback".into());
        router
    }

    #[test]
    fn greeting_is_simple() {
        let decision = classify(&router(), "hi");
        assert_eq!(decision.tier, "SIMPLE");
    }

    #[test]
    fn reasoning_markers_promote_to_reasoning() {
        let decision = classify(
            &router(),
            "Think through the design and step by step explain your reasoning about the database schema",
        );
        assert_eq!(decision.tier, "REASONING");
    }

    #[test]
    fn keyword_rule_overrides_scorer_with_most_severe_tier() {
        let mut configured = router();
        configured.keyword_rules = vec![
            KeywordTierRule {
                keywords: vec!["hi".into()],
                tier: "SIMPLE".into(),
            },
            KeywordTierRule {
                keywords: vec!["refactor".into()],
                tier: "REASONING".into(),
            },
        ];
        let decision = classify(&configured, "hi, please refactor this");
        assert_eq!(decision.tier, "REASONING");
        assert!(decision.rule_override);
    }

    #[test]
    fn word_boundaries_prevent_false_positives() {
        assert!(!keyword_matches("capital gains", "api"));
        assert!(keyword_matches("call the api now", "api"));
    }

    #[test]
    fn reminder_blocks_are_stripped_from_the_ask() {
        let payload = json!({
            "messages": [
                {"role": "user", "content": "first ask"},
                {"role": "user", "content": [
                    {"type": "text", "text": "<system-reminder>noise about kubernetes and distributed systems</system-reminder>"},
                    {"type": "text", "text": "hi"}
                ]}
            ]
        });
        assert_eq!(human_ask(&payload).as_deref(), Some("hi"));
    }

    #[test]
    fn candidates_append_default_model_last() {
        assert_eq!(
            candidates(&router(), "SIMPLE"),
            vec![
                "cheap".to_string(),
                "cheaper".to_string(),
                "fallback".to_string()
            ]
        );
        assert_eq!(
            candidates(&router(), "MEDIUM"),
            vec!["fallback".to_string()]
        );
    }

    #[test]
    fn responses_input_surface_is_supported() {
        let payload = json!({"input": [{"role": "user", "content": "hello there"}]});
        assert_eq!(human_ask(&payload).as_deref(), Some("hello there"));
    }

    #[test]
    fn session_id_reads_both_metadata_keys() {
        assert_eq!(
            session_id(&json!({"metadata": {"session_id": "abc"}})),
            Some("abc".to_string())
        );
        assert_eq!(
            session_id(&json!({"litellm_metadata": {"session_id": 7}})),
            Some("7".to_string())
        );
        assert_eq!(session_id(&json!({})), None);
    }

    #[test]
    fn session_id_rejects_oversized_ids() {
        let oversized = "x".repeat(MAX_SESSION_ID_CHARS + 1);
        assert_eq!(
            session_id(&json!({"metadata": {"session_id": oversized}})),
            None
        );
        let allowed = "x".repeat(MAX_SESSION_ID_CHARS);
        assert_eq!(
            session_id(&json!({"metadata": {"session_id": allowed.clone()}})),
            Some(allowed)
        );
    }

    #[test]
    fn reminder_stripping_survives_case_changing_byte_lengths() {
        let payload = json!({
            "messages": [{
                "role": "user",
                "content": "İstanbul <system-reminder>noise</system-reminder> tail"
            }]
        });
        let ask = human_ask(&payload).unwrap_or_default();
        assert!(!ask.contains("noise"));
        assert!(ask.contains("tail"));
    }
}
