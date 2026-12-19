//! Check only the passages the caller can actually read. This is a literal
//! coverage diagnostic. Relevance, entailment and negation need a reader.
use crate::local_engine::HybridSearchResult;
use serde_json::{json, Value};

pub(super) const MAX_TERMS: usize = 8;
pub(super) const MAX_CHARS: usize = 80;

pub(super) fn parse(arguments: &Value) -> Result<Vec<&str>, String> {
    let value = match (
        arguments.get("evidence_terms"),
        arguments.get("evidenceTerms"),
    ) {
        (None, None) => return Ok(Vec::new()),
        (Some(_), Some(_)) => return Err("Specify 'evidence_terms' only once".into()),
        (Some(value), None) | (None, Some(value)) => value,
    };
    let items = value
        .as_array()
        .filter(|v| (1..=MAX_TERMS).contains(&v.len()))
        .ok_or_else(|| format!("'evidence_terms' must be an array of 1 to {MAX_TERMS} strings"))?;
    let mut terms: Vec<&str> = Vec::with_capacity(items.len());
    for item in items {
        let term = item.as_str()
            .filter(|s| s.chars().count() <= MAX_CHARS)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("Each evidence term must be a non-blank string of at most {MAX_CHARS} characters"))?;
        if terms.iter().any(|t| t.eq_ignore_ascii_case(term)) {
            return Err("'evidence_terms' must contain distinct terms".into());
        }
        terms.push(term);
    }
    Ok(terms)
}

pub(super) fn response(bundle: HybridSearchResult, terms: &[&str]) -> Result<Value, String> {
    let mut result = serde_json::to_value(&bundle).map_err(|e| e.to_string())?;
    if !terms.is_empty() {
        result["evidenceCoverage"] =
            check(terms, bundle.evidence.iter().map(|hit| hit.text.as_str()));
    }
    Ok(result)
}

fn check<'a>(terms: &[&str], passages: impl Iterator<Item = &'a str>) -> Value {
    let needles: Vec<_> = terms.iter().map(|term| term.to_ascii_lowercase()).collect();
    let mut matches = vec![Vec::new(); terms.len()];
    let mut joint = Vec::new();
    let mut any_evidence = false;
    for (index, passage) in passages.enumerate() {
        any_evidence = true;
        let text = passage.to_ascii_lowercase();
        let mut all = true;
        for (term, indices) in needles.iter().zip(&mut matches) {
            if contains_term(&text, term) {
                indices.push(index);
            } else {
                all = false;
            }
        }
        if all {
            joint.push(index);
        }
    }
    let mut missing = Vec::new();
    let mut by_term = Vec::new();
    for (term, indices) in terms.iter().zip(matches) {
        if indices.is_empty() {
            missing.push(term);
        }
        by_term.push(json!({"term": term, "evidenceIndices": indices}));
    }
    let status = if !any_evidence {
        "no_evidence"
    } else if !missing.is_empty() {
        "missing_terms"
    } else if joint.is_empty() {
        "split_across_passages"
    } else {
        "same_passage"
    };
    json!({
        "status": status,
        "terms": by_term,
        "missingTerms": missing,
        "jointEvidenceIndices": joint
    })
}

// Allow substrings in unsegmented Han text. Do not match "API" inside
// "rapid" or "7" inside "17" or "7.5".
fn contains_term(text: &str, term: &str) -> bool {
    fn boundary(bytes: &[u8], pos: usize) -> bool {
        if pos == 0 || pos == bytes.len() {
            return true;
        }
        let word = |ch: u8| ch.is_ascii_alphanumeric() || ch == b'_';
        let left = bytes[pos - 1];
        let right = bytes[pos];
        if word(left) && word(right) {
            return false;
        }
        let numeric_separator = |i: usize| {
            matches!(bytes[i], b'.' | b',')
                && i > 0
                && bytes[i - 1].is_ascii_digit()
                && bytes.get(i + 1).is_some_and(u8::is_ascii_digit)
        };
        !numeric_separator(pos - 1) && !numeric_separator(pos)
    }
    // A rejected partial word may overlap a valid phrase ("renew new new").
    let bytes = text.as_bytes();
    bytes
        .windows(term.len())
        .enumerate()
        .any(|(start, candidate)| {
            candidate == term.as_bytes()
                && boundary(bytes, start)
                && boundary(bytes, start + term.len())
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terms_are_bounded_and_unambiguous() {
        assert!(parse(&json!({})).unwrap().is_empty());
        assert_eq!(
            parse(&json!({"evidenceTerms":[" 会议室 ", "API"]})).unwrap(),
            ["会议室", "API"]
        );
        assert!(parse(&json!({"evidence_terms":["a"],"evidenceTerms":["b"]})).is_err());
        for bad in [
            json!(null),
            json!("api"),
            json!([]),
            json!([42]),
            json!(["  "]),
            json!([" API", "api "]),
            json!(["字".repeat(MAX_CHARS + 1)]),
            json!((0..=MAX_TERMS).map(|i| i.to_string()).collect::<Vec<_>>()),
        ] {
            assert!(parse(&json!({"evidence_terms":bad})).is_err(), "{bad}");
        }
        let limit = json!({"evidence_terms":["字".repeat(MAX_CHARS)]});
        assert_eq!(parse(&limit).unwrap().len(), 1);
    }

    #[test]
    fn check_tracks_terms_in_returned_order_and_keeps_passages_separate() {
        let terms = ["会议室", "饮料"];
        let check_room = |texts: &[&str]| check(&terms, texts.iter().copied());
        let empty = check_room(&[]);
        assert_eq!(empty["status"], "no_evidence");
        assert_eq!(empty["missingTerms"], json!(terms));
        let missing = check_room(&["请预约会议室"]);
        assert_eq!(missing["status"], "missing_terms");
        assert_eq!(missing["missingTerms"], json!(["饮料"]));
        let split = check_room(&["会议室预约", "餐厅有饮料", "会议室租借"]);
        assert_eq!(split["status"], "split_across_passages");
        assert_eq!(split["terms"][0]["evidenceIndices"], json!([0, 2]));
        assert_eq!(split["terms"][1]["evidenceIndices"], json!([1]));
        assert_eq!(split["jointEvidenceIndices"], json!([]));
        // A negative statement also contains the words. Never infer a yes/no answer.
        let together = check_room(&["请预约会议室", "会议室不提供饮料"]);
        assert_eq!(together["status"], "same_passage");
        assert_eq!(together["jointEvidenceIndices"], json!([1]));
    }

    #[test]
    fn matches_literals_without_splitting_identifiers_or_decimal_numbers() {
        assert!(contains_term("renew new new", "new new"));
        let result = check(
            &["API", "7", "v1.5", "7天", "a+b"],
            [
                "rapid api_key 17 7.5 17天 v1.50 aab",
                "调用api，7天内 v1.5 a+b",
            ]
            .into_iter(),
        );
        assert_eq!(result["jointEvidenceIndices"], json!([1]));
        for term in result["terms"].as_array().unwrap() {
            assert_eq!(term["evidenceIndices"], json!([1]));
        }
    }
}
