use super::*;
use std::fs;

fn check(a: &str, b: &str, fields: &[&str]) -> Report {
    let space = tempfile::tempdir().unwrap();
    fs::write(space.path().join("a.md"), a).unwrap();
    fs::write(space.path().join("b.md"), b).unwrap();
    let report = inspect(space.path(), fields.iter().map(|s| s.to_string()).collect()).unwrap();
    assert_eq!(fs::read_to_string(space.path().join("a.md")).unwrap(), a);
    assert_eq!(fs::read_to_string(space.path().join("b.md")).unwrap(), b);
    assert_eq!(fs::read_dir(space.path()).unwrap().count(), 2);
    report
}

fn flagged(report: &Report) -> bool {
    report
        .comparisons
        .iter()
        .any(|c| c.outcome == Outcome::PossibleConflict)
}

fn policy(text: &str) -> String {
    format!("---\ntype: Policy\nverified: true\n---\n\n# Rules\n\n{text}\n")
}

#[test]
fn requires_explicit_equivalence_and_cites_exact_original_lines() {
    let a = policy("退款期限：7 天").replace('\n', "\r\n");
    let b = "# 售后说明\n\n退款时限：14天\n";
    assert!(!flagged(&check(&a, b, &["退款期限"])));
    let report = check(&a, b, &["退款期限", "退款时限"]);
    assert!(flagged(&report));
    let group = &report.comparisons[0];
    assert_eq!(group.kind, "days");
    assert_eq!(group.claims.len(), 2);
    assert_eq!(group.claims[0].citation, "a.md#L8-L8");
    assert_eq!(group.claims[1].citation, "b.md#L3-L3");
    assert_eq!(group.claims[0].value, "7 天");
    assert_eq!(group.claims[1].value, "14天");
}

#[test]
fn compares_only_supported_values_with_compatible_units() {
    for (field, first, second, conflict) in [
        ("退款期限", "7 天", "14天", true),
        ("退款期限", "7 天", "07 days", false),
        ("退款期限", "1 day", "24 hours", false),
        ("折扣上限", "20%", "25％", true),
        ("折扣上限", "20%", "20", false),
        ("费率", "01.500%", "1.5％", false),
        ("费率", "1.50%", "1.51%", true),
        ("费率", "1%", "1.2.3%", false),
        ("保修时长", "1 year", "2 年", true),
        ("保修时长", "1 year", "12 months", false),
        ("截止日期", "2026-02-01", "2026-03-01", true),
        ("截止日期", "2026-02-01", "2026-02-30", false),
        ("访客权限", "允许", "不允许", true),
        ("访客权限", "禁止", "not allowed", false),
        ("Account access", "allowed", "forbidden", true),
        ("Backups", "Enabled", "disabled", true),
        ("Backups", "Enabled", "启用", false),
        ("Retries", "3", "4", true),
        ("Retries", "3", "4 if the network is down", false),
    ] {
        let a = policy(&format!("{field}: {first}"));
        let b = format!("# Notes\n\n{field}: {second}");
        assert_eq!(
            flagged(&check(&a, &b, &[field])),
            conflict,
            "{field} {first} vs {second}"
        );
    }
}

#[test]
fn skips_other_scopes_old_policies_examples_and_unverified_pairs() {
    let a = policy("保留期限：7天");
    for meta in [
        "scope: other",
        "status: retired",
        "status: deprecated",
        "stale_after: '2000-01-01'",
        "redirect_to: a.md",
        "stale_after: not-a-date",
        "scope: test\nscope: default",
    ] {
        let b = format!("---\ntype: Note\n{meta}\n---\n\n# Notes\n\n保留期限：14天");
        assert!(!flagged(&check(&a, &b, &["保留期限"])), "{meta}");
    }
    for body in [
        "```text\n保留期限：14天\n```",
        "`保留期限：14天`",
        "> 保留期限：14天",
        "    保留期限：14天",
        "<!--\n保留期限：14天\n-->",
        "其他保留期限：14天",
    ] {
        assert!(!flagged(&check(&a, body, &["保留期限"])), "{body}");
    }
    assert!(!flagged(&check(
        "保留期限：7天",
        "保留期限：14天",
        &["保留期限"]
    )));
    assert!(!flagged(&check(
        &policy("保留期限：7天\n\n保留期限：14天"),
        "Other",
        &["保留期限"]
    )));
}

#[test]
fn distinguishes_matched_values_from_a_missing_comparison() {
    let a = policy("备份周期：24 小时");
    let single = check(&a, "No comparable fact.", &["备份周期"]);
    assert_eq!(single.comparisons[0].outcome, Outcome::InsufficientEvidence);
    let equal = check(&a, "# Notes\n\n备份周期: 24 hours", &["备份周期"]);
    assert_eq!(equal.comparisons[0].outcome, Outcome::SameValue);
}

#[test]
fn malformed_governance_cannot_fall_back_to_a_verified_default_scope() {
    let reference = policy("保留期限：7天");
    for meta in [
        "scope: [trial]",
        "scope: ' '",
        "status: [retired]",
        "stale_after: [2000-01-01]",
        "redirect_to: [new.md]",
        "redirect_to: https://example.invalid/current",
        "verified: [true]",
        "generated: 1",
        "trust_tier: invalid",
    ] {
        let other = format!("---\ntype: Note\n{meta}\n---\n\n保留期限：14天");
        assert!(
            !flagged(&check(&reference, &other, &["保留期限"])),
            "{meta}"
        );
    }
}

#[test]
fn contradictory_trust_flags_cannot_establish_a_verified_reference() {
    for meta in [
        "verified: true\ngenerated: true",
        "verified: true\ntrust_tier: agent_draft",
        "trust_tier: human_verified\ngenerated: true",
    ] {
        let reference = format!("---\ntype: Policy\n{meta}\n---\n\n保留期限：7天");
        assert!(
            !flagged(&check(&reference, "保留期限：14天", &["保留期限"])),
            "{meta}"
        );
    }
    let human = "---\ntype: Policy\ntrust_tier: human_verified\n---\n\n保留期限：7天";
    assert!(flagged(&check(human, "保留期限：14天", &["保留期限"])));
}
