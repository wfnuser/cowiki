//! Read a full page or check the exact lines of a hybrid_search citation.
use crate::local_engine::LocalEngine;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub(super) const MAX_LINES: usize = 200;
const MAX_EXCERPT_BYTES: usize = 32 * 1024;

struct LineRange {
    start: usize,
    end: usize,
}

impl LineRange {
    fn parse(args: &Value) -> Result<Option<Self>, String> {
        // Never turn an invalid excerpt request into an unbounded page read.
        let fields = args.as_object().ok_or("Expected get_page arguments")?;
        if fields.len() == 1 && fields.contains_key("path") {
            return Ok(None);
        }
        for key in fields.keys() {
            if !matches!(
                key.as_str(),
                "path" | "start_line" | "end_line" | "expected_file_sha256"
            ) {
                return Err(format!(
                    "Unknown get_page argument '{key}'. Use start_line and end_line for excerpts."
                ));
            }
        }
        let line = |key: &str| {
            args[key]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|&n| n > 0)
                .ok_or_else(|| {
                    format!(
                        "'{key}' must be a positive integer. Provide both start_line and end_line."
                    )
                })
        };
        let start = line("start_line")?;
        let end = line("end_line")?;
        if end < start || end - start >= MAX_LINES {
            return Err(format!(
                "Request between 1 and {MAX_LINES} consecutive lines in ascending order."
            ));
        }
        Ok(Some(Self { start, end }))
    }

    fn excerpt(&self, body: &str) -> Result<String, String> {
        let mut excerpt = String::new();
        // Keep blank lines, CRLF and a missing final newline exactly as stored.
        for line in body
            .split_inclusive('\n')
            .skip(self.start - 1)
            .take(self.end - self.start + 1)
        {
            if excerpt.len() + line.len() > MAX_EXCERPT_BYTES {
                return Err("Excerpt exceeds 32 KiB. Request fewer lines or use local file tools for a single oversized line.".into());
            }
            excerpt.push_str(line);
        }
        Ok(excerpt)
    }
}

pub(super) fn read(engine: &LocalEngine, slug: &str, args: &Value) -> Result<Value, String> {
    // File names are literal. Trimming a citation path can select another page.
    let path = args["path"]
        .as_str()
        .filter(|value| !value.trim().is_empty())
        .ok_or("'path' must be a non-empty string")?;
    let range = LineRange::parse(args)?;
    let page = engine.get_page_by_path(slug, path)?;
    let Some(range) = range else {
        let metadata = crate::okf::parse_metadata(&page.body);
        let mut value = serde_json::to_value(page).map_err(|e| e.to_string())?;
        value["okfMetadata"] = serde_json::to_value(metadata).map_err(|e| e.to_string())?;
        return Ok(value);
    };

    // Digest, metadata and excerpt all come from the same file read.
    let digest = format!("{:x}", Sha256::digest(page.body.as_bytes()));
    if let Some(value) = args.get("expected_file_sha256") {
        let expected = value
            .as_str()
            .filter(|s| s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit()))
            .ok_or("expected_file_sha256 must be a 64-digit hexadecimal file digest.")?;
        if !digest.eq_ignore_ascii_case(expected) {
            return Err("Page changed. Run hybrid_search again and check the new citation.".into());
        }
    }
    let total = page.body.lines().count();
    if range.end > total {
        return Err(format!(
            "Requested lines exceed the page's {total} lines. Check the citation."
        ));
    }
    let excerpt = range.excerpt(&page.body)?;
    Ok(json!({
        "path": page.meta.path,
        "title": page.meta.title,
        "kind": page.meta.kind,
        "citation": format!("{}#L{}-L{}", page.meta.path, range.start, range.end),
        "startLine": range.start,
        "endLine": range.end,
        "totalLines": total,
        "fileSha256": digest,
        "excerpt": excerpt,
        "okfMetadata": crate::okf::parse_metadata(&page.body),
        "provenance": page.provenance,
    }))
}

#[cfg(test)]
mod tests {
    use super::super::tests::setup;
    use super::*;

    fn page_result(engine: &LocalEngine, slug: &str, arguments: Value) -> Value {
        let response = crate::mcp::handle_request(
            engine,
            slug,
            json!({
                "jsonrpc": "2.0", "id": 14, "method": "tools/call",
                "params": {"name": "get_page", "arguments": arguments}
            }),
        );
        let result = &response["result"];
        let text: Value =
            serde_json::from_str(result["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(text, result["structuredContent"]);
        result.clone()
    }

    #[test]
    fn get_page_returns_exact_lines_and_can_pin_follow_up_reads() {
        let (temp, engine, slug) = setup();
        let path = ".cowiki/sources/访谈.md";
        let source = temp.path().join("space").join(path);
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        let original =
            "---\r\ntype: Source\r\ntitle: 访谈\r\n---\r\n\r\n# 访谈\r\n第一段🙂\r\n最后一段";
        std::fs::write(&source, original).unwrap();
        let full = page_result(&engine, &slug, json!({"path":path}));
        assert_eq!(full["structuredContent"]["body"], original);
        assert!(full["structuredContent"].get("excerpt").is_none());

        let result = page_result(
            &engine,
            &slug,
            json!({"path":path,"start_line":5,"end_line":7}),
        );
        assert_eq!(result["isError"], false, "{result}");
        let part = &result["structuredContent"];
        assert_eq!(part["excerpt"], "\r\n# 访谈\r\n第一段🙂\r\n");
        assert!(part.get("body").is_none());
        assert_eq!(part["citation"], format!("{path}#L5-L7"));
        assert_eq!(part["startLine"], 5);
        assert_eq!(part["endLine"], 7);
        assert_eq!(part["totalLines"], 8);
        assert_eq!(
            part["fileSha256"],
            format!("{:x}", Sha256::digest(original.as_bytes()))
        );
        assert_eq!(
            part["okfMetadata"],
            full["structuredContent"]["okfMetadata"]
        );
        assert_eq!(part["provenance"], full["structuredContent"]["provenance"]);
        let next = json!({"path":path,"start_line":8,"end_line":8,"expected_file_sha256":part["fileSha256"]});
        let last = page_result(&engine, &slug, next.clone());
        assert_eq!(last["structuredContent"]["excerpt"], "最后一段");

        // Changing only a line outside the requested range invalidates this snapshot.
        std::fs::write(&source, original.replace("第一段", "已更改")).unwrap();
        let changed = page_result(&engine, &slug, next);
        assert_eq!(changed["isError"], true);
        assert!(changed["structuredContent"]["error"]
            .as_str()
            .unwrap()
            .contains("changed"));
        assert!(!changed.to_string().contains("最后一段"));
    }

    #[test]
    fn get_page_resolves_a_hybrid_citation_without_returning_the_whole_page() {
        let (temp, engine, slug) = setup();
        let mut body = String::from("---\ntype: Note\ntitle: Handbook\n---\n\n# Handbook\n\n");
        for index in 0..160 {
            let marker = if index == 120 {
                "Targetphrase"
            } else {
                "Unrelated"
            };
            body.push_str(&format!("## Section {index}\n\n{marker} 规则 {index}\n\n"));
        }
        std::fs::write(temp.path().join("space/handbook.md"), &body).unwrap();
        let search = crate::mcp::handle_request(
            &engine,
            &slug,
            json!({
                "jsonrpc":"2.0","id":15,"method":"tools/call",
                "params":{"name":"hybrid_search","arguments":{"query":"Targetphrase","max_hops":0,"use_vector":false}}
            }),
        );
        let hit = &search["result"]["structuredContent"]["evidence"][0];
        let part = page_result(
            &engine,
            &slug,
            json!({"path":hit["pagePath"],"start_line":488,"end_line":491}),
        );
        assert_eq!(
            part["structuredContent"]["citation"], hit["citation"],
            "{hit}"
        );
        assert_eq!(
            part["structuredContent"]["excerpt"],
            "## Section 120\n\nTargetphrase 规则 120\n\n"
        );
        assert!(!part.to_string().contains("Unrelated"));
    }

    #[test]
    fn citation_paths_and_revision_tokens_are_literal() {
        let (temp, engine, slug) = setup();
        let root = temp.path().join("space");
        let name = " sync.md";
        std::fs::write(root.join(name), "# Separate page\nLiteral name.").unwrap();
        let result = page_result(
            &engine,
            &slug,
            json!({"path": name, "start_line": 1, "end_line": 1}),
        );
        let part = &result["structuredContent"];
        assert_eq!(part["citation"], " sync.md#L1-L1");
        assert_eq!(part["excerpt"], "# Separate page\n");
        let full = page_result(&engine, &slug, json!({"path": name}));
        assert_eq!(
            full["structuredContent"]["body"],
            "# Separate page\nLiteral name."
        );
        let digest = part["fileSha256"].as_str().unwrap();
        let check = |expected: String| {
            page_result(
                &engine,
                &slug,
                json!({
                    "path": name, "start_line": 2, "end_line": 2, "expected_file_sha256": expected
                }),
            )
        };
        assert_eq!(check(digest.to_ascii_uppercase())["isError"], false);
        assert_eq!(check(format!(" {digest}"))["isError"], true);
    }

    #[test]
    fn invalid_or_oversized_ranges_never_return_a_full_page() {
        let (temp, engine, slug) = setup();
        let root = temp.path().join("space");
        std::fs::write(root.join("long.md"), "超".repeat(11_000)).unwrap();
        std::fs::write(root.join("empty.md"), "").unwrap();
        std::fs::write(root.join("many.md"), "x\n".repeat(201)).unwrap();
        for arguments in [
            json!({"path":"sync.md","start_lnie":1}),
            json!({"path":"sync.md","start_line":1}),
            json!({"path":"sync.md","end_line":1}),
            json!({"path":"sync.md","start_line":0,"end_line":1}),
            json!({"path":"sync.md","start_line":2,"end_line":1}),
            json!({"path":"sync.md","start_line":"1","end_line":1}),
            json!({"path":"sync.md","start_line":null,"end_line":null}),
            json!({"path":"sync.md","start_line":1,"end_line":u64::MAX}),
            json!({"path":"sync.md","start_line":1,"end_line":1,"expected_file_sha256":"bad"}),
            json!({"path":"sync.md","expected_file_sha256":"bad"}),
            json!({"path":"empty.md","start_line":1,"end_line":1}),
            json!({"path":"long.md","start_line":1,"end_line":1}),
            json!({"path":"many.md","start_line":1,"end_line":201}),
            json!({"path":"many.md","start_line":201,"end_line":202}),
            json!({"path":"../sync.md","start_line":1,"end_line":1}),
        ] {
            let result = page_result(&engine, &slug, arguments.clone());
            assert_eq!(result["isError"], true, "{arguments}");
            assert!(result["structuredContent"]["error"].is_string());
            assert!(result["structuredContent"].get("body").is_none());
        }
        let result = page_result(
            &engine,
            &slug,
            json!({"path":"many.md","start_line":2,"end_line":201}),
        );
        assert_eq!(result["structuredContent"]["excerpt"], "x\n".repeat(200));
    }
}
