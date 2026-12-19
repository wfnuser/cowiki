//! Supplement unicode61 for unsegmented Han text. Index adjacent pairs, so a
//! phrase like "营业执照" matches the token sequence "营业 业执 执照" inside
//! a longer sentence. Keep the original Markdown and embedding inputs intact.
use super::RawPageHit;
use rusqlite::{params, Connection};
use std::collections::HashSet;

fn is_han(ch: char) -> bool {
    matches!(ch, '㐀'..='䶿' | '一'..='鿿' | '𠀀'..='𲎯')
}

// Omit grammatical particles and modal verbs only for partial question
// matches. Exact phrases use every character, including these.
fn informative(ch: char) -> bool {
    is_han(ch) && !"的是了在和与吗呢啊我可要能有谁".contains(ch)
}

fn pairs(text: &str) -> String {
    if text.is_ascii() {
        return String::new();
    }
    let mut out = String::new();
    let mut previous = None;
    let mut gap = false;
    for ch in text.chars() {
        if !is_han(ch) {
            previous = None;
            gap = true;
            continue;
        }
        if let Some(prev) = previous {
            if !out.is_empty() {
                // A position between runs prevents false phrases like "营业执、执照".
                out.push_str(if gap { " x " } else { " " });
            }
            out.push(prev);
            out.push(ch);
            gap = false;
        }
        previous = Some(ch);
    }
    out
}

// Install this derived index independently of the page/embedding schema.
// Triggers also track writes by older clients that only know about unicode61.
const INSTALL: &str = "
    DROP TRIGGER IF EXISTS han_insert;
    DROP TRIGGER IF EXISTS han_delete;
    DROP TRIGGER IF EXISTS han_update;
    DROP TABLE IF EXISTS han_pending;
    DROP TABLE IF EXISTS han_fts;
    CREATE VIRTUAL TABLE han_fts USING fts5(
        title, aliases, body, content='', contentless_delete=1
    );
    CREATE TABLE han_pending (id INTEGER PRIMARY KEY);
    INSERT INTO han_pending SELECT id FROM knowledge_units;
    CREATE TRIGGER han_insert AFTER INSERT ON knowledge_units BEGIN
        INSERT INTO han_pending VALUES (new.id);
    END;
    CREATE TRIGGER han_update AFTER UPDATE OF id,page_title,aliases_text,body ON knowledge_units BEGIN
        DELETE FROM han_pending WHERE id=old.id;
        DELETE FROM han_fts WHERE rowid=old.id;
        INSERT INTO han_pending VALUES (new.id);
    END;
    CREATE TRIGGER han_delete AFTER DELETE ON knowledge_units BEGIN
        DELETE FROM han_pending WHERE id=old.id;
        DELETE FROM han_fts WHERE rowid=old.id;
    END;";

pub(super) fn install(db: &Connection) -> Result<(), String> {
    db.execute_batch(INSTALL).map_err(|e| e.to_string())?;
    flush(db)
}

pub(super) fn ensure(db: &mut Connection) -> Result<(), String> {
    let ready = db
        .query_row(
            "SELECT count(*) = 5 FROM sqlite_schema
             WHERE name IN ('han_insert', 'han_delete', 'han_update', 'han_pending', 'han_fts')",
            [],
            |row| row.get::<_, bool>(0),
        )
        .map_err(|e| e.to_string())?;
    if ready && !pending(db)? {
        return Ok(());
    }
    let tx = db.transaction().map_err(|e| e.to_string())?;
    if ready {
        flush(&tx)?;
    } else {
        install(&tx)?;
    }
    tx.commit().map_err(|e| e.to_string())
}

pub(super) fn repair_if_corrupt(db: &mut Connection) -> Result<(), String> {
    if db
        .execute(
            "INSERT INTO han_fts(han_fts) VALUES ('integrity-check')",
            [],
        )
        .is_ok()
    {
        return Ok(());
    }
    let tx = db.transaction().map_err(|e| e.to_string())?;
    install(&tx)?;
    tx.commit().map_err(|e| e.to_string())
}

fn pending(db: &Connection) -> Result<bool, String> {
    db.query_row("SELECT EXISTS(SELECT 1 FROM han_pending)", [], |row| {
        row.get(0)
    })
    .map_err(|e| e.to_string())
}

/// Run in the same transaction as the affected units. Their writers always
/// delete and reinsert changed chunks, including single-page updates.
pub(super) fn flush(db: &Connection) -> Result<(), String> {
    let mut read = db
        .prepare_cached(
            "SELECT u.id,u.page_title,u.aliases_text,u.body
             FROM han_pending p CROSS JOIN knowledge_units u ON u.id = p.id",
        )
        .map_err(|e| e.to_string())?;
    let mut write = db
        .prepare_cached("INSERT INTO han_fts(rowid,title,aliases,body) VALUES (?1,?2,?3,?4)")
        .map_err(|e| e.to_string())?;
    let rows = read
        .query_map([], |row| {
            let project = |col| row.get::<_, String>(col).map(|text| pairs(&text));
            Ok((row.get::<_, i64>(0)?, project(1)?, project(2)?, project(3)?))
        })
        .map_err(|e| e.to_string())?;
    for row in rows {
        let (id, title, aliases, body) = row.map_err(|e| e.to_string())?;
        if !title.is_empty() || !aliases.is_empty() || !body.is_empty() {
            write
                .execute(params![id, title, aliases, body])
                .map_err(|e| e.to_string())?;
        }
    }
    db.prepare_cached("DELETE FROM han_pending")
        .and_then(|mut stmt| stmt.execute([]))
        .map_err(|e| e.to_string())?;
    Ok(())
}

pub(super) struct Query<'a> {
    term: &'a str,
    exact: String,
    question: Option<String>,
}

impl<'a> Query<'a> {
    pub(super) fn new(query: &'a str) -> Option<Self> {
        let term = query
            .trim()
            .trim_matches(['？', '?', '！', '!', '。', '“', '”', '"']);
        if !(2..=64).contains(&term.chars().count()) || !term.chars().all(is_han) {
            return None;
        }
        // Split *before* making pairs: "机票需要哪些材料" must not match
        // an invoice page via the incidental "票需" across a word boundary.
        const QUESTION_WORDS: &[&str] = &[
            "什么时候",
            "为什么",
            "怎么办",
            "什么",
            "怎么",
            "哪些",
            "如何",
            "请问",
            "多少",
            "是否",
            "能否",
            "哪里",
            "几时",
            "多久",
            "哪个",
        ];
        let question = (query.trim_end().ends_with(['？', '?'])
            || term.ends_with(['吗', '呢'])
            || QUESTION_WORDS.iter().any(|word| term.contains(word)))
        .then(|| {
            let mut text = term.to_owned();
            for word in QUESTION_WORDS
                .iter()
                .copied()
                .chain(["需要", "可以", "这个", "一个", "不能"])
            {
                if text.contains(word) {
                    text = text.replace(word, " ");
                }
            }
            text
        });
        Some(Self {
            term,
            question,
            exact: format!("\"{}\"", pairs(term)),
        })
    }

    pub(super) fn pages(
        &self,
        db: &Connection,
        space: &str,
        limit: i64,
    ) -> Result<Vec<RawPageHit>, String> {
        // Collapse multiple sections before applying the page limit. CROSS JOIN
        // keeps MATCH on the outside: one posting-list lookup, not one per unit.
        let mut stmt = db
            .prepare(
                "SELECT u.page_path,u.page_title,instr(u.page_title,?3)>0 AS title_match,
                    u.status,u.trust_tier,u.verified,u.stale_after,u.redirect_to,
                    min(CASE WHEN instr(u.body,?3)>0 THEN
                        substr(u.body,max(1,instr(u.body,?3)-32),128) END)
             FROM han_fts CROSS JOIN knowledge_units u ON u.id = han_fts.rowid
             WHERE han_fts MATCH ?1 AND u.space_id=?2 AND u.status!='retired'
             GROUP BY u.page_path
             ORDER BY title_match DESC,u.page_path LIMIT ?4",
            )
            .map_err(|e| e.to_string())?;
        let rows = stmt
            .query_map(params![self.exact, space, self.term, limit], |row| {
                let title: String = row.get(1)?;
                let snippet = row
                    .get::<_, Option<String>>(8)?
                    .unwrap_or_else(|| title.clone())
                    .replace('\n', " ");
                Ok(RawPageHit {
                    path: row.get(0)?,
                    title,
                    snippet,
                    title_match: row.get(2)?,
                    status: row.get(3)?,
                    trust_tier: row.get(4)?,
                    verified: row.get(5)?,
                    stale_after: row.get(6)?,
                    redirect_to: row.get(7)?,
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    }

    pub(super) fn units(
        &self,
        db: &Connection,
        space: &str,
        scope: Option<&str>,
        skip_retired: bool,
    ) -> Result<Vec<String>, String> {
        let mut stmt = db
            .prepare(
                "SELECT u.unit_id FROM han_fts CROSS JOIN knowledge_units u ON u.id = han_fts.rowid
             WHERE han_fts MATCH ?1 AND u.space_id=?2
               AND (?3 IS NULL OR u.scope IN ('default', ?3))
               AND (NOT ?4 OR u.status != 'retired')
             ORDER BY bm25(han_fts,3.0,2.5,1.0),u.unit_id LIMIT 64",
            )
            .map_err(|e| e.to_string())?;
        let mut find = |expr: &str| {
            stmt.query_map(params![expr, space, scope, skip_retired], |row| {
                row.get::<_, String>(0)
            })
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
        };
        let exact = find(&self.exact)?;
        if !exact.is_empty() || self.term.chars().count() < 4 {
            return Ok(exact);
        }
        let Some(question) = &self.question else {
            return Ok(exact);
        };
        let mut seen = HashSet::new();
        let grams = pairs(question);
        let parts = grams
            .split_whitespace()
            .filter(|pair| *pair != "x" && pair.chars().all(informative) && seen.insert(*pair))
            .take(24)
            .collect::<Vec<_>>();
        if parts.is_empty() {
            return Ok(Vec::new());
        }
        find(&parts.join(" OR "))
    }

    // A local hashed projection can give unrelated strings a positive cosine
    // score. Require some literal support for a vector-only Chinese seed.
    pub(super) fn supported(&self, haystack: &str) -> bool {
        let mut chars = self
            .question
            .as_deref()
            .unwrap_or(self.term)
            .chars()
            .filter(|&c| (self.question.is_none() || informative(c)) && haystack.contains(c));
        chars.next().is_some_and(|first| chars.any(|c| c != first))
    }
}
