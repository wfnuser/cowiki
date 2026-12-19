//! Offline experiment for #169. Compare one explicitly named field across
//! retrieved passages. See README.md for the supported forms and limitations.
use cowiki_knowledge::{embeddings::LocalHashProjectionEmbedder, knowledge_index as index, okf};
use pulldown_cmark::{Event, Parser, Tag};
use rusqlite::{params, Connection};
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

const SPACE: &str = "offline";

#[derive(Debug, Serialize)]
struct Claim {
    citation: String,
    field: String,
    value: String,
    verified: bool,
    #[serde(skip)]
    path: String,
    #[serde(skip)]
    normalized: String,
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Outcome {
    InsufficientEvidence,
    SameValue,
    PossibleConflict,
}

fn compare(claims: &[Claim]) -> Outcome {
    let mut outcome = Outcome::InsufficientEvidence;
    for reference in claims.iter().filter(|claim| claim.verified) {
        for other in claims.iter().filter(|claim| claim.path != reference.path) {
            if other.normalized != reference.normalized {
                return Outcome::PossibleConflict;
            }
            outcome = Outcome::SameValue;
        }
    }
    outcome
}

#[derive(Debug, Serialize)]
struct Comparison {
    scope: String,
    kind: String,
    outcome: Outcome,
    claims: Vec<Claim>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct Report {
    fields: Vec<String>,
    retrieved_passages: usize,
    comparisons: Vec<Comparison>,
}

// Each kind is a separate comparison group. In particular, a threshold
// measured in hours is never compared numerically with a count of days.
fn parse_value(raw: &str) -> Option<(&'static str, String)> {
    let value = raw.to_ascii_lowercase();
    match value.as_str() {
        "允许" | "allowed" => return Some(("permission", "allowed".into())),
        "禁止" | "不允许" | "forbidden" | "not allowed" => {
            return Some(("permission", "forbidden".into()))
        }
        "启用" | "enabled" => return Some(("status", "enabled".into())),
        "禁用" | "disabled" => return Some(("status", "disabled".into())),
        _ if okf::valid_iso_date(raw) => return Some(("date", value)),
        _ => {}
    }
    let end = value
        .bytes()
        .take_while(|b| b.is_ascii_digit() || *b == b'.')
        .count();
    let numeric = &value[..end];
    // Normalize decimal strings exactly. A rounded floating-point comparison
    // could hide changes in small percentages or large limits.
    let (whole, fraction) = match numeric.split_once('.') {
        Some((whole, fraction))
            if !fraction.is_empty() && fraction.bytes().all(|b| b.is_ascii_digit()) =>
        {
            (whole, fraction.trim_end_matches('0'))
        }
        Some(_) => return None,
        None => (numeric, ""),
    };
    let mut number = whole.parse::<u64>().ok()?.to_string();
    if !fraction.is_empty() {
        number.push('.');
        number.push_str(fraction);
    }
    let kind = match value[end..].trim() {
        "" => "count",
        "天" | "day" | "days" => "days",
        "月" | "个月" | "month" | "months" => "months",
        "年" | "year" | "years" => "years",
        "小时" | "hour" | "hours" => "hours",
        "%" | "％" => "percent",
        _ => return None,
    };
    Some((kind, number))
}

// The general-purpose OKF reader tolerates malformed fields by applying
// defaults. A policy comparison must not turn an unreadable scope into
// "default", or an invalid lifecycle marker into an active page.
fn comparable_header(yaml: &str) -> bool {
    let Ok(map) = serde_yaml::from_str::<serde_yaml::Mapping>(yaml) else {
        return false;
    };
    for key in [
        "scope",
        "status",
        "stale_after",
        "redirect_to",
        "trust_tier",
    ] {
        if let Some(value) = map.get(key) {
            let Some(text) = value.as_str().map(str::trim).filter(|s| !s.is_empty()) else {
                return false;
            };
            if key == "trust_tier"
                && !okf::VALID_TRUST_TIERS
                    .iter()
                    .any(|tier| tier.eq_ignore_ascii_case(text))
            {
                return false;
            }
        }
    }
    // Require explicit YAML booleans when these flags are present.
    for key in ["verified", "generated"] {
        if map.get(key).is_some_and(|v| !v.is_bool()) {
            return false;
        }
    }
    let flag = |key: &str| map.get(key).and_then(|v| v.as_bool()) == Some(true);
    let tier = map
        .get("trust_tier")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim();
    let verified = flag("verified") || tier.eq_ignore_ascii_case("human_verified");
    !(verified && (flag("generated") || tier.eq_ignore_ascii_case("agent_draft")))
}

// Parse the original Markdown so a fenced example split across retrieval
// chunks cannot look like a real policy. Only top-level, one-line paragraphs
// fully within the cited unit are eligible.
fn field_lines<'a>(markdown: &'a str, fields: &[String]) -> Vec<(usize, &'a str, &'a str)> {
    let Ok((header, body)) = okf::split_frontmatter(markdown) else {
        return Vec::new();
    };
    if header.is_some_and(|yaml| !comparable_header(yaml)) {
        return Vec::new();
    }
    let mut lines = Vec::new();
    let mut depth = 0;
    let mut line = 1 + markdown[..markdown.len() - body.len()]
        .bytes()
        .filter(|b| *b == b'\n')
        .count();
    let mut offset = 0;
    for (event, range) in Parser::new(body).into_offset_iter() {
        match event {
            Event::Start(Tag::Paragraph) if depth == 0 => {
                depth += 1;
                let text = body[range.clone()].trim();
                if text.contains('\n') {
                    continue;
                }
                let Some((key, value)) = text.split_once([':', '：']) else {
                    continue;
                };
                if fields.iter().any(|f| f.eq_ignore_ascii_case(key.trim())) {
                    line += body[offset..range.start]
                        .bytes()
                        .filter(|b| *b == b'\n')
                        .count();
                    offset = range.start;
                    lines.push((line, key.trim(), value.trim()));
                }
            }
            Event::Start(_) => depth += 1,
            Event::End(_) => depth -= 1,
            _ => {}
        }
    }
    lines
}

fn inspect(root: &Path, fields: Vec<String>) -> Result<Report, String> {
    if !root.is_dir()
        || !(1..=8).contains(&fields.len())
        || fields.iter().any(|field| field.trim().is_empty())
    {
        return Err(
            "Usage: field_conflicts <Space directory> <field> [equivalent field ...] (1–8 names)"
                .into(),
        );
    }
    let mut db = Connection::open_in_memory().map_err(|e| e.to_string())?;
    let embedder = LocalHashProjectionEmbedder::default();
    index::initialize(&mut db)?;
    index::rebuild_space_with_embedder(&mut db, SPACE, root, &embedder)?;
    let mut seen = BTreeSet::new();
    // Group only equivalent units within the same declared scope. Keep a
    // stable source order even when two aliases retrieve the same passage.
    type ClaimsByLocation = BTreeMap<(String, usize), Claim>;
    let mut groups: BTreeMap<(String, String), ClaimsByLocation> = BTreeMap::new();
    // Obtain the scope, line span and source from the same in-memory snapshot
    // as retrieval. No second read from a potentially edited file.
    let mut source = db
        .prepare(
            "SELECT u.scope, u.line_start, u.line_end, p.body
             FROM knowledge_units u JOIN indexed_pages p
               ON p.space_id = u.space_id AND p.path = u.page_path
             WHERE u.space_id = ?1 AND u.unit_id = ?2",
        )
        .map_err(|e| e.to_string())?;
    for field in &fields {
        let hits = index::hybrid_search_with_embedder(
            &db,
            SPACE,
            root,
            field.trim(),
            &Default::default(),
            &embedder,
        )?;
        for hit in hits.evidence {
            if !seen.insert(hit.unit_id.clone())
                || hit.status != "active"
                || hit.is_stale
                || hit
                    .stale_after
                    .as_deref()
                    .is_some_and(|date| !okf::valid_iso_date(date))
                || hit.redirect_to.is_some()
            {
                continue;
            }
            let (scope, start, end, md): (String, usize, usize, String) = source
                .query_row(params![SPACE, hit.unit_id], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })
                .map_err(|e| e.to_string())?;
            for (line, name, value) in field_lines(&md, &fields) {
                if !(start..=end).contains(&line) {
                    continue;
                }
                let Some((kind, normalized)) = parse_value(value) else {
                    continue;
                };
                groups
                    .entry((scope.clone(), kind.into()))
                    .or_default()
                    .insert(
                        (hit.page_path.clone(), line),
                        Claim {
                            citation: format!("{}#L{line}-L{line}", hit.page_path),
                            field: name.into(),
                            value: value.into(),
                            normalized,
                            verified: hit.verified || hit.trust_tier == "human_verified",
                            path: hit.page_path.clone(),
                        },
                    );
            }
        }
    }
    let comparisons = groups
        .into_iter()
        .map(|((scope, kind), group)| {
            let claims = group.into_values().collect::<Vec<_>>();
            Comparison {
                scope,
                kind,
                outcome: compare(&claims),
                claims,
            }
        })
        .collect();
    Ok(Report {
        fields,
        retrieved_passages: seen.len(),
        comparisons,
    })
}

fn main() -> Result<(), String> {
    let mut args = std::env::args().skip(1);
    let root = args.next().unwrap_or_default();
    let report = inspect(
        Path::new(&root),
        args.map(|s| s.trim().to_owned()).collect(),
    )?;
    println!(
        "{}",
        serde_json::to_string_pretty(&report).map_err(|e| e.to_string())?
    );
    Ok(())
}

#[cfg(test)]
mod tests;
