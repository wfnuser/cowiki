//! The staged wiki every worker edits, with the M1 index for queries and the
//! M2 governance checks for edits.
//!
//! `base` is the snapshot the request started from and is never written.
//! `work` holds staged edits. Both are indexed with the same embedder, and
//! semantic checks look up evidence only in `base`, so an edit can never
//! serve as its own evidence.
use cowiki_knowledge::embeddings::LocalHashProjectionEmbedder;
use cowiki_knowledge::governance::{
    audit_space, digest, eligible_concept, interpret, introduced, protocol, ConflictDetector,
    EvidenceLookup, GovernanceAuditReport, GovernanceInput, RuleConflictDetector, Severity,
    SnapshotIndex,
};
use cowiki_knowledge::knowledge_index::{self as index, HybridSearchOptions};
use cowiki_knowledge::okf;
use rusqlite::Connection;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

const BASE: &str = "base";
const WORK: &str = "work";

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Finding {
    pub code: String,
    pub severity: Severity,
    pub path: String,
    pub line: Option<usize>,
    pub message: String,
    pub evidence: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct SearchItem {
    pub citation: String,
    pub page: String,
    pub heading: String,
    pub status: String,
    pub trust_tier: String,
    /// True when the passage comes from an edit staged in this run rather
    /// than from the starting snapshot.
    pub staged_edit: bool,
    pub text: String,
}

#[derive(Debug)]
pub enum WriteError {
    /// The page moved on since the caller read it.
    Conflict {
        current: String,
    },
    Rejected(String),
}

pub struct StagedWiki {
    base: TempDir,
    work: TempDir,
    db: Connection,
    embedder: LocalHashProjectionEmbedder,
    base_pages: BTreeMap<String, String>,
    /// Structural findings that already existed before any edit.
    base_audit: GovernanceAuditReport,
    as_of: String,
}

/// Short revision id for a page body.
pub fn revision(text: &str) -> String {
    digest(text)[..12].to_string()
}

fn page_paths(root: &Path) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for entry in walkdir::WalkDir::new(root)
        .into_iter()
        .filter_entry(|e| e.depth() == 0 || !e.file_name().to_string_lossy().starts_with('.'))
    {
        let entry = entry.map_err(|e| e.to_string())?;
        if entry.file_type().is_file() && entry.path().extension().is_some_and(|x| x == "md") {
            let rel = entry
                .path()
                .strip_prefix(root)
                .map_err(|e| e.to_string())?
                .to_string_lossy()
                .replace('\\', "/");
            out.push(rel);
        }
    }
    out.sort();
    Ok(out)
}

impl StagedWiki {
    pub fn from_dir(root: &Path, as_of: &str) -> Result<Self, String> {
        let mut pages = BTreeMap::new();
        for rel in page_paths(root)? {
            let text = fs::read_to_string(root.join(&rel)).map_err(|e| format!("{rel}: {e}"))?;
            pages.insert(rel, text);
        }
        Self::from_pages(pages, as_of)
    }

    pub fn from_pages(pages: BTreeMap<String, String>, as_of: &str) -> Result<Self, String> {
        if !okf::valid_iso_date(as_of) {
            return Err(format!("as_of must be an ISO date, got {as_of:?}"));
        }
        let base = TempDir::new().map_err(|e| e.to_string())?;
        let work = TempDir::new().map_err(|e| e.to_string())?;
        for (rel, text) in &pages {
            for root in [base.path(), work.path()] {
                let path = root.join(rel);
                if let Some(parent) = path.parent() {
                    fs::create_dir_all(parent).map_err(|e| e.to_string())?;
                }
                fs::write(&path, text).map_err(|e| e.to_string())?;
            }
        }
        let embedder = LocalHashProjectionEmbedder::default();
        let mut db = Connection::open_in_memory().map_err(|e| e.to_string())?;
        index::initialize(&mut db)?;
        index::rebuild_space_with_embedder(&mut db, BASE, base.path(), &embedder)?;
        index::rebuild_space_with_embedder(&mut db, WORK, work.path(), &embedder)?;
        let base_audit = audit_space(base.path(), &db, BASE, as_of)?;
        Ok(Self {
            base,
            work,
            db,
            embedder,
            base_pages: pages,
            base_audit,
            as_of: as_of.to_string(),
        })
    }

    pub fn as_of(&self) -> &str {
        &self.as_of
    }

    pub fn work_root(&self) -> &Path {
        self.work.path()
    }

    /// Every page with its title, in path order.
    pub fn list_pages(&self) -> Result<Vec<(String, String)>, String> {
        page_paths(self.work.path())?
            .into_iter()
            .map(|rel| {
                let text =
                    fs::read_to_string(self.work.path().join(&rel)).map_err(|e| e.to_string())?;
                let title = okf::display_metadata(&text)
                    .0
                    .unwrap_or_else(|| rel.trim_end_matches(".md").to_string());
                Ok((rel, title))
            })
            .collect()
    }

    fn resolve(&self, rel: &str) -> Result<(String, PathBuf), String> {
        okf::safe_resolve_under_space(self.work.path(), rel)
    }

    /// Current text and revision, or `None` for a page that does not exist.
    pub fn read(&self, rel: &str) -> Result<Option<(String, String)>, String> {
        let (_, path) = self.resolve(rel)?;
        match fs::read_to_string(&path) {
            Ok(text) => {
                let rev = revision(&text);
                Ok(Some((text, rev)))
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e.to_string()),
        }
    }

    pub fn base_text(&self, rel: &str) -> Option<&str> {
        self.base_pages.get(rel).map(String::as_str)
    }

    /// Optimistic write: `expected` must be the revision the caller read, or
    /// `None` when creating a page. Returns the new revision.
    pub fn write(
        &mut self,
        rel: &str,
        text: &str,
        expected: Option<&str>,
    ) -> Result<String, WriteError> {
        if !eligible_concept(rel) {
            return Err(WriteError::Rejected(format!(
                "{rel} is not a concept page path"
            )));
        }
        let (normalized, path) = self.resolve(rel).map_err(WriteError::Rejected)?;
        let current = self.read(&normalized).map_err(WriteError::Rejected)?;
        match (&current, expected) {
            (Some((_, rev)), Some(want)) if rev == want => {}
            (None, None) => {}
            (Some((_, rev)), _) => {
                return Err(WriteError::Conflict {
                    current: rev.clone(),
                })
            }
            (None, Some(_)) => {
                return Err(WriteError::Conflict {
                    current: "absent".into(),
                })
            }
        }
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).map_err(|e| WriteError::Rejected(e.to_string()))?;
        }
        fs::write(&path, text).map_err(|e| WriteError::Rejected(e.to_string()))?;
        index::index_paths_with_embedder(
            &mut self.db,
            WORK,
            self.work.path(),
            &[PathBuf::from(&normalized)],
            &self.embedder,
        )
        .map_err(WriteError::Rejected)?;
        Ok(revision(text))
    }

    /// M1 query over the staged wiki.
    pub fn search(&self, query: &str, token_budget: usize) -> Result<Vec<SearchItem>, String> {
        let options = HybridSearchOptions {
            token_budget: Some(token_budget),
            as_of_date: Some(self.as_of.clone()),
            ..Default::default()
        };
        let result = index::hybrid_search_with_embedder(
            &self.db,
            WORK,
            self.work.path(),
            query,
            &options,
            &self.embedder,
        )?;
        let changed: BTreeSet<String> = self.changed_pages()?.into_iter().collect();
        Ok(result
            .evidence
            .into_iter()
            .map(|e| SearchItem {
                staged_edit: changed.contains(&e.page_path),
                citation: e.citation,
                page: e.page_path,
                heading: e.heading_path,
                status: e.status,
                trust_tier: e.trust_tier,
                text: e.text,
            })
            .collect())
    }

    /// Pages that link to `rel`.
    pub fn backlinks(&self, rel: &str) -> Result<Vec<String>, String> {
        Ok(index::backlinks(&self.db, WORK, self.work.path(), rel)?
            .into_iter()
            .map(|hit| hit.path)
            .collect())
    }

    /// Pages whose staged text differs from the starting snapshot.
    pub fn changed_pages(&self) -> Result<Vec<String>, String> {
        let mut changed = Vec::new();
        for rel in page_paths(self.work.path())? {
            let text =
                fs::read_to_string(self.work.path().join(&rel)).map_err(|e| e.to_string())?;
            if self.base_pages.get(&rel) != Some(&text) {
                changed.push(rel);
            }
        }
        Ok(changed)
    }

    /// M2 governance check of the staged edits on `paths`: structural issues
    /// the edits introduced (pre-existing ones are not the editor's), plus the
    /// rule conflict check of each changed page against the starting snapshot.
    pub fn check(&self, paths: &[String]) -> Result<Vec<Finding>, String> {
        let audit = audit_space(self.work.path(), &self.db, WORK, &self.as_of)?;
        let mut findings: Vec<Finding> = paths
            .iter()
            .flat_map(|rel| introduced(&self.base_audit, &audit, rel))
            .map(|i| Finding {
                code: i.code,
                severity: i.severity,
                path: i.location.path.clone(),
                line: Some(i.location.first),
                message: i.message,
                evidence: i.evidence.map(|e| e.to_string()),
            })
            .collect();
        let lookup = SnapshotIndex {
            connection: &self.db,
            space_id: BASE,
            root: self.base.path(),
            embedder: &self.embedder,
        };
        let changed: BTreeSet<String> = self.changed_pages()?.into_iter().collect();
        for rel in paths {
            if !changed.contains(rel) || !eligible_concept(rel) {
                continue;
            }
            let Some((candidate, _)) = self.read(rel)? else {
                continue;
            };
            let input = GovernanceInput {
                path: rel.clone(),
                request: "Review this staged edit.".into(),
                base: self.base_text(rel).unwrap_or_default().to_string(),
                candidate,
                history: Vec::new(),
            };
            let packet = protocol::pack(lookup.locate(input, &self.as_of)?);
            let verdicts = RuleConflictDetector.classify(&packet)?;
            for issue in interpret(&packet, &verdicts)? {
                let finding = Finding {
                    code: issue.code,
                    severity: issue.severity,
                    path: issue.location.path.clone(),
                    line: Some(issue.location.first),
                    message: issue.message,
                    evidence: issue.evidence.map(|e| e.to_string()),
                };
                if !findings.contains(&finding) {
                    findings.push(finding);
                }
            }
        }
        findings.sort_by(|a, b| (a.severity, &a.path, a.line).cmp(&(b.severity, &b.path, b.line)));
        Ok(findings)
    }

    /// Changed pages and their staged text.
    pub fn staged(&self) -> Result<BTreeMap<String, String>, String> {
        self.changed_pages()?
            .into_iter()
            .map(|rel| {
                let text =
                    fs::read_to_string(self.work.path().join(&rel)).map_err(|e| e.to_string())?;
                Ok((rel, text))
            })
            .collect()
    }

    /// Every staged page, changed or not.
    pub fn all_pages(&self) -> Result<BTreeMap<String, String>, String> {
        page_paths(self.work.path())?
            .into_iter()
            .map(|rel| {
                let text =
                    fs::read_to_string(self.work.path().join(&rel)).map_err(|e| e.to_string())?;
                Ok((rel, text))
            })
            .collect()
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn sample() -> BTreeMap<String, String> {
        let page = |title: &str, verified: bool, body: &str| {
            format!(
                "---\ntype: guide\ntitle: \"{title}\"\nstatus: active\ntrust_tier: {}\nverified: {verified}\nscope: tool\nversion: \"2.0\"\n---\n\n# {title}\n\n{body}\n",
                if verified { "human_verified" } else { "editorial" }
            )
        };
        BTreeMap::from([
            (
                "release-2.0.md".to_string(),
                page(
                    "Release 2.0",
                    true,
                    "The default timeout is 30 seconds. The retry flag was added in 2.0.",
                ),
            ),
            (
                "timeouts.md".to_string(),
                page("Timeouts", false, "The default timeout is 10 seconds."),
            ),
            (
                "examples.md".to_string(),
                page("Examples", false, "See [Timeouts](timeouts.md) for limits."),
            ),
        ])
    }

    #[test]
    fn writes_need_the_revision_that_was_read() {
        let mut wiki = StagedWiki::from_pages(sample(), "2026-11-29").unwrap();
        let (text, rev) = wiki.read("timeouts.md").unwrap().unwrap();
        let edited = text.replace("10 seconds", "30 seconds");
        let new_rev = wiki.write("timeouts.md", &edited, Some(&rev)).unwrap();
        assert!(matches!(
            wiki.write("timeouts.md", &text, Some(&rev)),
            Err(WriteError::Conflict { current }) if current == new_rev
        ));
        assert!(matches!(
            wiki.write("../outside.md", "x", None),
            Err(WriteError::Rejected(_))
        ));
        assert_eq!(wiki.changed_pages().unwrap(), vec!["timeouts.md"]);
        assert_eq!(wiki.base_text("timeouts.md"), Some(text.as_str()));
    }

    #[test]
    fn search_marks_staged_edits() {
        let mut wiki = StagedWiki::from_pages(sample(), "2026-11-29").unwrap();
        let (text, rev) = wiki.read("timeouts.md").unwrap().unwrap();
        wiki.write(
            "timeouts.md",
            &text.replace("10 seconds", "45 seconds"),
            Some(&rev),
        )
        .unwrap();
        let hits = wiki.search("default timeout seconds", 800).unwrap();
        let staged = hits.iter().find(|h| h.page == "timeouts.md").unwrap();
        assert!(staged.staged_edit);
        assert!(staged.text.contains("45 seconds"));
        assert!(hits
            .iter()
            .any(|h| h.page == "release-2.0.md" && !h.staged_edit));
        assert_eq!(wiki.backlinks("timeouts.md").unwrap(), vec!["examples.md"]);
    }

    #[test]
    fn m2_flags_a_staged_contradiction_and_a_broken_link() {
        let mut wiki = StagedWiki::from_pages(sample(), "2026-11-29").unwrap();
        let (text, rev) = wiki.read("examples.md").unwrap().unwrap();
        let edited = text.replace(
            "See [Timeouts](timeouts.md) for limits.",
            "The default timeout is 60 seconds. See [Limits](limits.md).",
        );
        wiki.write("examples.md", &edited, Some(&rev)).unwrap();
        let findings = wiki.check(&["examples.md".to_string()]).unwrap();
        let codes: Vec<&str> = findings.iter().map(|f| f.code.as_str()).collect();
        assert!(codes.contains(&"broken_link"), "{findings:#?}");
        assert!(codes.contains(&"contradicts_verified"), "{findings:#?}");
        assert!(wiki.check(&["timeouts.md".to_string()]).unwrap().is_empty());
    }
}
