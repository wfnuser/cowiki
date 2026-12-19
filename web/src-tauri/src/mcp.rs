use crate::local_engine::LocalEngine;
use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::path::PathBuf;

const PROTOCOL_VERSION: &str = "2025-06-18";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpLaunch {
    pub space_slug: String,
    pub change_id: Option<String>,
    pub metadata_dir: PathBuf,
}

pub(crate) fn scope_args(space_slug: &str, change_id: Option<&str>) -> Vec<String> {
    let mut args = vec!["--space".to_string(), space_slug.to_string()];
    if let Some(id) = change_id {
        args.extend(["--change".to_string(), id.to_string()]);
    }
    args
}

pub fn parse_launch_args<I, S>(arguments: I) -> Result<Option<McpLaunch>, String>
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let arguments = arguments.into_iter().map(Into::into).collect::<Vec<_>>();
    if !arguments.iter().any(|argument| argument == "--mcp") {
        return Ok(None);
    }
    // Accept either process argv (with executable) or the agent launcher's
    // flag list. Consume every argument so a misspelled -change or a stray
    // change ID cannot silently switch a background request to Live.
    let mut args = arguments.into_iter().peekable();
    args.next_if(|arg| !arg.starts_with('-'));
    let mut mode_seen = false;
    let mut space_slug = None;
    let mut change_id = None;
    let mut metadata_dir = None;
    while let Some(flag) = args.next() {
        let slot = match flag.as_str() {
            "--mcp" if !mode_seen => {
                mode_seen = true;
                continue;
            }
            "--space" => &mut space_slug,
            "--change" => &mut change_id,
            "--metadata-dir" => &mut metadata_dir,
            _ => {
                return Err(
                    "Expected --mcp --space <slug> [--change <id>] [--metadata-dir <path>]".into(),
                )
            }
        };
        if slot.is_some() {
            return Err(format!("Duplicate MCP argument {flag}"));
        }
        let value = args
            .next()
            .filter(|value| !value.starts_with("--") && !value.trim().is_empty())
            .ok_or_else(|| format!("Missing value for {flag}"))?;
        *slot = Some(value);
    }
    let space_slug = space_slug
        .ok_or_else(|| "CoWiki MCP mode requires --space <local-space-slug>".to_string())?;
    let metadata_dir = metadata_dir
        .map(|value| Ok(PathBuf::from(value)))
        .unwrap_or_else(crate::platform::metadata_dir)?;
    Ok(Some(McpLaunch {
        space_slug,
        change_id,
        metadata_dir,
    }))
}

pub fn run_from_process_args() -> Result<bool, String> {
    let Some(launch) = parse_launch_args(std::env::args())? else {
        return Ok(false);
    };
    run_stdio(launch)?;
    Ok(true)
}

struct McpSession {
    engine: LocalEngine,
    space_slug: String,
    background: Option<BackgroundBinding>,
}

struct BackgroundBinding {
    registry: LocalEngine,
    change_id: String,
    root: PathBuf,
}

impl McpSession {
    fn open(launch: McpLaunch) -> Result<Self, String> {
        let McpLaunch {
            space_slug,
            change_id,
            metadata_dir,
        } = launch;
        let Some(change_id) = change_id else {
            let engine = LocalEngine::open_mcp_index(&metadata_dir)?;
            engine.find_space(&space_slug)?;
            return Ok(Self {
                engine,
                space_slug,
                background: None,
            });
        };
        let registry = LocalEngine::open_mcp_registry(&metadata_dir)?;
        let space = registry.agent_change_space(&space_slug, &change_id)?;
        let root = space.local_path.clone();
        Ok(Self {
            engine: registry.worktree_index(space)?,
            space_slug,
            background: Some(BackgroundBinding {
                registry,
                change_id,
                root,
            }),
        })
    }

    // A provider can outlive its Change. Never serve cached rows or fall
    // back to the Draft after close, removal or worktree replacement.
    fn check_binding(&self) -> Result<(), String> {
        if let Some(binding) = &self.background {
            let root = binding
                .registry
                .agent_change_worktree(&self.space_slug, &binding.change_id)?;
            if root != binding.root {
                return Err("Agent Change directory changed. Restart the Agent.".to_string());
            }
        }
        Ok(())
    }
}

fn dispatch_request(session: &McpSession, request: Value) -> Value {
    let id = request.get("id").cloned().unwrap_or(Value::Null);
    let method = request
        .get("method")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match method {
        "initialize" => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": {
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {"tools": {"listChanged": false}},
                "serverInfo": {"name": "cowiki-local-knowledge", "version": env!("CARGO_PKG_VERSION")}
            }
        }),
        "ping" => success(id, json!({})),
        "tools/list" => success(id, json!({"tools": tool_definitions()})),
        "tools/call" => handle_tool_call(session, id, request.get("params")),
        method if method.starts_with("notifications/") => Value::Null,
        _ => rpc_error(id, -32601, format!("method not found: {method}")),
    }
}

fn handle_tool_call(session: &McpSession, id: Value, params: Option<&Value>) -> Value {
    if let Err(error) = session.check_binding() {
        return success(id, tool_result(json!({"error": error}), true));
    }
    let engine = &session.engine;
    let space_slug = &session.space_slug;
    let name = params
        .and_then(|value| value.get("name"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let arguments = params
        .and_then(|value| value.get("arguments"))
        .cloned()
        .unwrap_or_else(|| json!({}));

    let result: Result<Value, String> = (|| match name {
        "get_space_context" => get_space_context(session),
        "search_pages" => {
            let query = required_string(&arguments, "query")?;
            let limit = arguments
                .get("limit")
                .and_then(Value::as_u64)
                .unwrap_or(12)
                .min(100) as usize;
            engine
                .search_pages(space_slug, query, limit)
                .map(|results| json!({"results": results}))
        }
        "hybrid_search" => {
            let query = required_string(&arguments, "query")?;
            let options = crate::local_engine::HybridSearchOptions {
                token_budget: arguments
                    .get("token_budget")
                    .or_else(|| arguments.get("tokenBudget"))
                    .and_then(Value::as_u64)
                    .map(|value| value as usize),
                max_hops: arguments
                    .get("max_hops")
                    .or_else(|| arguments.get("maxHops"))
                    .and_then(Value::as_u64)
                    .map(|value| value as usize),
                seed_top_k: arguments
                    .get("seed_top_k")
                    .or_else(|| arguments.get("seedTopK"))
                    .and_then(Value::as_u64)
                    .map(|value| value as usize),
                include_backlinks: arguments
                    .get("include_backlinks")
                    .or_else(|| arguments.get("includeBacklinks"))
                    .and_then(Value::as_bool),
                exclude_retired: arguments
                    .get("exclude_retired")
                    .or_else(|| arguments.get("excludeRetired"))
                    .and_then(Value::as_bool),
                follow_redirects: arguments
                    .get("follow_redirects")
                    .or_else(|| arguments.get("followRedirects"))
                    .and_then(Value::as_bool),
                use_okf_governance: arguments
                    .get("use_okf_governance")
                    .or_else(|| arguments.get("useOkfGovernance"))
                    .and_then(Value::as_bool),
                use_lexical: arguments
                    .get("use_lexical")
                    .or_else(|| arguments.get("useLexical"))
                    .and_then(Value::as_bool),
                use_vector: arguments
                    .get("use_vector")
                    .or_else(|| arguments.get("useVector"))
                    .and_then(Value::as_bool),
                use_graph_expansion: arguments
                    .get("use_graph_expansion")
                    .or_else(|| arguments.get("useGraphExpansion"))
                    .and_then(Value::as_bool),
                scope_filter: arguments
                    .get("scope_filter")
                    .or_else(|| arguments.get("scopeFilter"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
                as_of_date: arguments
                    .get("as_of_date")
                    .or_else(|| arguments.get("asOfDate"))
                    .and_then(Value::as_str)
                    .map(str::to_string),
            };
            engine
                .hybrid_search(space_slug, query, &options)
                .and_then(|bundle| serde_json::to_value(bundle).map_err(|e| e.to_string()))
        }
        "get_page" => {
            let path = required_string(&arguments, "path")?;
            engine.get_page_by_path(space_slug, path).and_then(|page| {
                let okf_metadata = crate::okf::parse_metadata(&page.body);
                let mut value = serde_json::to_value(page).map_err(|e| e.to_string())?;
                if let Some(map) = value.as_object_mut() {
                    map.insert(
                        "okfMetadata".to_string(),
                        serde_json::to_value(okf_metadata).map_err(|e| e.to_string())?,
                    );
                }
                Ok(value)
            })
        }
        "list_backlinks" => {
            let path = required_string(&arguments, "path")?;
            engine
                .list_backlinks(space_slug, path)
                .map(|results| json!({"results": results}))
        }
        "list_broken_links" => engine
            .list_broken_links(space_slug)
            .map(|results| json!({"results": results})),
        "validate_okf" => {
            let as_of = arguments
                .get("as_of")
                .or_else(|| arguments.get("asOf"))
                .and_then(Value::as_str);
            let check_links = arguments
                .get("check_links")
                .or_else(|| arguments.get("checkLinks"))
                .and_then(Value::as_bool)
                .unwrap_or(true);
            engine
                .validate_okf(space_slug, as_of, check_links)
                .and_then(|report| serde_json::to_value(report).map_err(|e| e.to_string()))
        }
        _ => Err(format!("unknown or unavailable read-only tool: {name}")),
    })();

    match result {
        Ok(value) => success(id, tool_result(value, false)),
        Err(error) => success(id, tool_result(json!({"error": error}), true)),
    }
}

fn get_space_context(session: &McpSession) -> Result<Value, String> {
    let engine = &session.engine;
    let space_slug = &session.space_slug;
    let space = engine.find_space(space_slug)?;
    let stats = engine.index_stats(space_slug)?;
    let declared_okf = crate::okf::declared_version(&space.local_path)?
        .unwrap_or_else(|| crate::okf::OKF_VERSION.to_string());
    let root = space.local_path.clone();
    Ok(json!({
        "space": space,
        "root": root,
        "mode": if session.background.is_some() { "background" } else { "live" },
        "changeId": session.background.as_ref().map(|binding| &binding.change_id),
        "okfVersion": declared_okf,
        "supportedOkfVersions": crate::okf::SUPPORTED_OKF_VERSIONS,
        "rootIndex": "index.md",
        "indexedPageCount": stats.indexed_pages,
        "indexStats": stats,
        "markdownIsSourceOfTruth": true,
        "guidance": [
            "Search before answering questions about this Space; use hybrid_search for multi-hop budgeted evidence with line citations.",
            "Start from index.md and follow progressive-disclosure links when exploring.",
            "Read the relevant pages and cite their relative file paths.",
            "Respect OKF v0.3 governance fields (status, stale_after, trust_tier, verified, redirect_to) and demote verified: true to false (trust_tier: agent_draft, generated: true) when an agent edits a human-verified page.",
            "Use standard Markdown links as the portable relationship graph; wikilinks are an extension.",
            "Use validate_okf for read-only conformance, staleness, redirect, and broken-link diagnostics.",
            "The index is derived; Markdown files are the source of truth."
        ]
    }))
}

fn required_string<'a>(arguments: &'a Value, name: &str) -> Result<&'a str, String> {
    arguments
        .get(name)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("'{name}' must be a non-empty string"))
}

fn tool_result(value: Value, is_error: bool) -> Value {
    let text = serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_string());
    json!({
        "content": [{"type": "text", "text": text}],
        "structuredContent": value,
        "isError": is_error
    })
}

fn success(id: Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn rpc_error(id: Value, code: i64, message: String) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

fn tool_definitions() -> Vec<Value> {
    let mut tools = vec![
        json!({
            "name": "get_space_context",
            "description": "Return the current Space, mode, optional changeId and root used for every tool. Check this root against your working directory before citing evidence.",
            "inputSchema": {"type": "object", "properties": {}, "additionalProperties": false}
        }),
        json!({
            "name": "search_pages",
            "description": "Search Markdown pages by title and body text with OKF v0.3 governance filtering and redirect resolution. Returns ranked file evidence and snippets.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "minLength": 1},
                    "limit": {"type": "integer", "minimum": 1, "maximum": 100, "default": 12}
                },
                "required": ["query"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "hybrid_search",
            "description": "Run budgeted section-level BM25 + dense semantic vector RRF retrieval with hub-dampened 1-hop/2-hop link-graph expansion (including #anchor section links), OKF v0.3 governance filtering, redirect resolution, and line-range citations.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {"type": "string", "minLength": 1},
                    "token_budget": {"type": "integer", "minimum": 64, "maximum": 16000, "default": 1200},
                    "max_hops": {"type": "integer", "minimum": 0, "maximum": 2, "default": 2},
                    "seed_top_k": {"type": "integer", "minimum": 1, "maximum": 20, "default": 6},
                    "include_backlinks": {"type": "boolean", "default": true},
                    "exclude_retired": {"type": "boolean", "default": true},
                    "follow_redirects": {"type": "boolean", "default": true},
                    "use_okf_governance": {"type": "boolean", "default": true},
                    "use_lexical": {"type": "boolean", "default": true},
                    "use_vector": {"type": "boolean", "default": true},
                    "use_graph_expansion": {"type": "boolean", "default": true},
                    "scope_filter": {"type": "string"},
                    "as_of_date": {"type": "string"}
                },
                "required": ["query"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "get_page",
            "description": "Read one Markdown page and its parsed OKF v0.3 metadata by its path relative to the Space root.",
            "inputSchema": {
                "type": "object",
                "properties": {"path": {"type": "string", "minLength": 1}},
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "list_backlinks",
            "description": "List pages whose standard Markdown links or wikilinks point to the requested OKF document path.",
            "inputSchema": {
                "type": "object",
                "properties": {"path": {"type": "string", "minLength": 1}},
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "list_broken_links",
            "description": "List unresolved internal Markdown links in the current Space. Results are read-only diagnostics derived from refreshed Markdown files.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "validate_okf",
            "description": "Validate the current Space against OKF v0.3 conformance, staleness, trust-reset, redirect, link and local Source diagnostics (read-only).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "as_of": {"type": "string"},
                    "check_links": {"type": "boolean", "default": true}
                },
                "additionalProperties": false
            }
        }),
    ];
    // Every tool only reads the Space, so clients may run them without asking.
    for tool in &mut tools {
        tool["annotations"] = json!({"readOnlyHint": true, "destructiveHint": false});
    }
    tools
}

pub fn run_stdio(launch: McpLaunch) -> Result<(), String> {
    let session = McpSession::open(launch)?;
    if session.background.is_some() {
        // This subprocess serves exactly one worktree. Its private index
        // starts cold and must never upload unreviewed edits for embedding.
        crate::embeddings::force_local_embedder();
    }
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout().lock();
    for line in stdin.lock().lines() {
        let line = line.map_err(|e| e.to_string())?;
        if line.trim().is_empty() {
            continue;
        }
        let response = match serde_json::from_str::<Value>(&line) {
            Ok(request) => dispatch_request(&session, request),
            Err(error) => rpc_error(Value::Null, -32700, format!("parse error: {error}")),
        };
        if response.is_null() {
            continue;
        }
        serde_json::to_writer(&mut stdout, &response).map_err(|e| e.to_string())?;
        stdout.write_all(b"\n").map_err(|e| e.to_string())?;
        stdout.flush().map_err(|e| e.to_string())?;
    }
    Ok(())
}

/// Exercise Live tool calls against the same engine as the test fixture.
#[cfg(test)]
fn handle_request(engine: &LocalEngine, space_slug: &str, request: Value) -> Value {
    let session = McpSession {
        engine: engine.clone(),
        space_slug: space_slug.to_string(),
        background: None,
    };
    dispatch_request(&session, request)
}

#[cfg(test)]
mod tests {
    use super::{McpLaunch, McpSession};
    use crate::local_engine::LocalEngine;
    use serde_json::{json, Value};

    fn setup() -> (tempfile::TempDir, LocalEngine, String) {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let root = temp.path().join("space");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(
            root.join("local-first.md"),
            "# Local-first\n\nThe network is optional. See [[sync]] and [missing](missing.md).",
        )
        .unwrap();
        std::fs::write(root.join("sync.md"), "# Sync\n\nReplication notes.").unwrap();
        let space = engine.add_space("Space", "space", &root).unwrap();
        (temp, engine, space.slug)
    }

    fn launch(engine: &LocalEngine, slug: &str, change_id: Option<&str>) -> McpLaunch {
        let mut args = vec![
            "--mcp".to_owned(),
            "--metadata-dir".to_owned(),
            engine.metadata_dir().to_string_lossy().into_owned(),
        ];
        args.extend(super::scope_args(slug, change_id));
        super::parse_launch_args(args).unwrap().unwrap()
    }

    fn call(session: &McpSession, name: &str, arguments: Value) -> Value {
        let response = super::dispatch_request(
            session,
            json!({
                "jsonrpc":"2.0", "id":1, "method":"tools/call", "params": { "name":name, "arguments":arguments }
            }),
        );
        response["result"].clone()
    }

    fn read(session: &McpSession, name: &str, arguments: Value) -> Value {
        let result = call(session, name, arguments);
        assert_eq!(result["isError"], false, "{result}");
        result["structuredContent"].clone()
    }

    #[test]
    fn background_tools_follow_worktree_edits_and_leave_the_draft_index_alone() {
        let (temp, desktop, slug) = setup();
        let change = desktop.create_agent_change(&slug, "Research").unwrap();
        let live = McpSession::open(launch(&desktop, &slug, None)).unwrap();
        let background = McpSession::open(launch(&desktop, &slug, Some(&change.id))).unwrap();

        std::fs::write(temp.path().join("space/sync.md"), "# Draft\n\nDraftonly.").unwrap();
        let draft = read(&live, "get_space_context", json!({}));
        let context = read(&background, "get_space_context", json!({}));
        assert_eq!(draft["mode"], "live");
        assert!(draft["changeId"].is_null());
        assert_eq!(context["mode"], "background");
        assert_eq!(context["changeId"], change.id);
        assert_eq!(context["space"]["id"], draft["space"]["id"]);
        assert_eq!(context["root"], json!(change.worktree_path));
        assert_eq!(context["space"]["localPath"], context["root"]);
        assert_ne!(context["root"], draft["root"]);

        // Edit after both indexes are warm, and resolve the fixture's missing link.
        std::fs::write(change.worktree_path.join("missing.md"), "# Found\n").unwrap();
        let body = "---\ntype: Note\nsources: absent.md\n---\n\n# 后台\n\nWorktreeonly. [Read](missing.md)";
        std::fs::write(change.worktree_path.join("sync.md"), body).unwrap();
        let page = json!({"path":"sync.md"});
        assert_eq!(read(&background, "get_page", page.clone())["body"], body);
        assert_eq!(
            read(&live, "get_page", page)["body"],
            "# Draft\n\nDraftonly."
        );
        let hits = read(&background, "search_pages", json!({"query":"Worktreeonly"}));
        assert_eq!(hits["results"][0]["path"], "sync.md");
        let evidence = read(
            &background,
            "hybrid_search",
            json!({"query":"Worktreeonly","max_hops":0}),
        );
        assert_eq!(evidence["evidence"][0]["pagePath"], "sync.md");
        assert!(evidence["evidence"][0]["text"]
            .as_str()
            .unwrap()
            .contains("Worktreeonly"));
        let backlinks = read(&background, "list_backlinks", json!({"path":"missing.md"}));
        assert!(backlinks["results"]
            .as_array()
            .unwrap()
            .iter()
            .any(|hit| hit["path"] == "sync.md"));
        assert_eq!(
            read(&background, "list_broken_links", json!({}))["results"],
            json!([])
        );
        let audit = read(&background, "validate_okf", json!({}));
        assert_eq!(audit["summaryByCode"]["broken_source"], 1);

        // Check the on-disk rows directly before a Live refresh could repair them.
        let db = rusqlite::Connection::open(desktop.metadata_dir().join("local.db")).unwrap();
        let indexed: String = db
            .query_row(
                "SELECT body FROM indexed_pages WHERE path='sync.md'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(indexed.contains("Draftonly"), "{indexed}");
        assert_eq!(desktop.list_spaces().unwrap().len(), 1);
        assert_eq!(
            read(&live, "list_broken_links", json!({}))["results"][0]["target"],
            "missing.md"
        );
    }

    #[test]
    fn invalid_foreign_or_closed_change_never_falls_back_to_draft_or_cached_hits() {
        let (temp, desktop, slug) = setup();
        let change = desktop.create_agent_change(&slug, "Research").unwrap();
        let other = temp.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        desktop.add_space("Other", "other", &other).unwrap();
        let mut foreign = launch(&desktop, &slug, Some(&change.id));
        foreign.space_slug = "other".into();
        assert!(McpSession::open(foreign).is_err());
        assert!(McpSession::open(launch(&desktop, &slug, Some("../other"))).is_err());

        let background = McpSession::open(launch(&desktop, &slug, Some(&change.id))).unwrap();
        let query = json!({"query":"replication"});
        assert_eq!(
            read(&background, "search_pages", query.clone())["results"][0]["path"],
            "sync.md"
        );
        desktop.discard_agent_change(&slug, &change.id).unwrap();
        assert!(McpSession::open(launch(&desktop, &slug, Some(&change.id))).is_err());
        let error = call(&background, "search_pages", query);
        assert_eq!(error["isError"], true);
        assert!(error["structuredContent"]["error"]
            .as_str()
            .unwrap()
            .contains("discarded"));
        assert_eq!(
            call(&background, "get_page", json!({"path":"sync.md"}))["isError"],
            true
        );
    }

    #[test]
    fn background_rechecks_the_managed_branch_on_every_call() {
        let (_temp, desktop, slug) = setup();
        let change = desktop.create_agent_change(&slug, "Research").unwrap();
        let session = McpSession::open(launch(&desktop, &slug, Some(&change.id))).unwrap();
        let tree = git2::Repository::open(&change.worktree_path).unwrap();
        let head = tree.head().unwrap().target().unwrap();
        tree.set_head_detached(head).unwrap();
        assert_eq!(
            call(&session, "get_space_context", json!({}))["isError"],
            true
        );
    }

    #[test]
    fn mcp_startup_leaves_other_registered_branches_alone() {
        let (temp, desktop, slug) = setup();
        let other = temp.path().join("other");
        std::fs::create_dir_all(&other).unwrap();
        desktop.add_space("Other", "other", &other).unwrap();
        let repo = git2::Repository::open(&other).unwrap();
        let commit = repo.head().unwrap().peel_to_commit().unwrap();
        repo.branch("unrelated", &commit, false).unwrap();
        repo.set_head("refs/heads/unrelated").unwrap();
        McpSession::open(launch(&desktop, &slug, None)).unwrap();
        assert_eq!(repo.head().unwrap().shorthand(), Some("unrelated"));
    }

    #[test]
    fn mcp_lists_only_read_only_knowledge_tools() {
        let (_temp, engine, slug) = setup();
        let response = super::handle_request(
            &engine,
            &slug,
            json!({"jsonrpc":"2.0","id":1,"method":"tools/list","params":{}}),
        );
        let names = response["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool["name"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(
            names,
            vec![
                "get_space_context",
                "search_pages",
                "hybrid_search",
                "get_page",
                "list_backlinks",
                "list_broken_links",
                "validate_okf",
            ]
        );
        assert!(!names
            .iter()
            .any(|name| name.contains("put") || name.contains("write")));
    }

    #[test]
    fn mcp_hybrid_search_and_validate_okf_work_end_to_end() {
        let (temp, engine, slug) = setup();
        let root = temp.path().join("space");
        std::fs::write(
            root.join("sync.md"),
            "---\ntype: Note\ntitle: Sync\nstatus: active\nverified: true\n---\n\n# Sync\n\nReplication notes referencing [Deep Policy](policy.md).\n",
        )
        .unwrap();
        std::fs::write(
            root.join("policy.md"),
            "---\ntype: Policy\ntitle: Deep Policy\nstatus: active\n---\n\n# Deep Policy\n\nConflict resolution uses deterministic timestamps.\n",
        )
        .unwrap();
        std::fs::write(
            root.join("stale.md"),
            "---\ntype: Note\ntitle: Stale Draft\nsources: .cowiki/sources/missing.md\ntrust_tier: agent_draft\nverified: true\ngenerated: true\nstale_after: \"2024-01-01\"\n---\n\n# Stale Draft\n\nNeeds re-verification.\n",
        )
        .unwrap();

        let hybrid = super::handle_request(
            &engine,
            &slug,
            json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "tools/call",
                "params": {
                    "name": "hybrid_search",
                    "arguments": {
                        "query": "network optional deterministic timestamps",
                        "token_budget": 500,
                        "max_hops": 2
                    }
                }
            }),
        );
        assert_eq!(hybrid["result"]["isError"], false, "{hybrid}");
        let evidence = hybrid["result"]["structuredContent"]["evidence"]
            .as_array()
            .unwrap();
        assert!(!evidence.is_empty());
        assert!(
            hybrid["result"]["structuredContent"]["tokensUsed"]
                .as_u64()
                .unwrap()
                <= 500
        );
        let paths: Vec<&str> = evidence
            .iter()
            .filter_map(|item| item["pagePath"].as_str())
            .collect();
        assert!(paths.contains(&"local-first.md"));
        assert!(paths.contains(&"sync.md"));

        let audit = super::handle_request(
            &engine,
            &slug,
            json!({
                "jsonrpc": "2.0",
                "id": 11,
                "method": "tools/call",
                "params": {
                    "name": "validate_okf",
                    "arguments": {"as_of": "2026-11-22", "check_links": true}
                }
            }),
        );
        assert_eq!(audit["result"]["isError"], false, "{audit}");
        let structured = &audit["result"]["structuredContent"];
        assert_eq!(structured["valid"], false);
        assert_eq!(structured["summaryByCode"]["trust_reset_violation"], 1);
        assert_eq!(structured["summaryByCode"]["expired_stale_after"], 1);
        assert_eq!(structured["summaryByCode"]["broken_source"], 1);
    }

    #[test]
    fn mcp_search_returns_file_evidence_for_the_llm() {
        let (_temp, engine, slug) = setup();
        let response = super::handle_request(
            &engine,
            &slug,
            json!({
                "jsonrpc":"2.0",
                "id":2,
                "method":"tools/call",
                "params":{"name":"search_pages","arguments":{"query":"network optional","limit":5}}
            }),
        );
        assert_eq!(response["id"], 2);
        assert_eq!(response["result"]["isError"], false);
        let structured = &response["result"]["structuredContent"];
        assert_eq!(structured["results"][0]["path"], "local-first.md");
        assert_eq!(structured["results"][0]["title"], "Local-first");
    }

    #[test]
    fn mcp_reads_pages_and_backlinks_but_rejects_write_tools() {
        let (_temp, engine, slug) = setup();
        let page = super::handle_request(
            &engine,
            &slug,
            json!({
                "jsonrpc":"2.0","id":3,"method":"tools/call",
                "params":{"name":"get_page","arguments":{"path":"sync.md"}}
            }),
        );
        let body = page["result"]["structuredContent"]["body"]
            .as_str()
            .unwrap();
        assert!(body.contains("type: Note"));
        assert!(body.contains("# Sync\n\nReplication notes."));

        let backlinks = super::handle_request(
            &engine,
            &slug,
            json!({
                "jsonrpc":"2.0","id":4,"method":"tools/call",
                "params":{"name":"list_backlinks","arguments":{"path":"sync.md"}}
            }),
        );
        assert_eq!(
            backlinks["result"]["structuredContent"]["results"][0]["path"],
            "local-first.md"
        );

        let write = super::handle_request(
            &engine,
            &slug,
            json!({
                "jsonrpc":"2.0","id":5,"method":"tools/call",
                "params":{"name":"put_page","arguments":{"path":"x.md","body":"bad"}}
            }),
        );
        assert_eq!(write["result"]["isError"], true);
    }

    #[test]
    fn mcp_reports_broken_links_from_refreshed_markdown() {
        let (temp, engine, slug) = setup();
        let response = super::handle_request(
            &engine,
            &slug,
            json!({
                "jsonrpc":"2.0","id":6,"method":"tools/call",
                "params":{"name":"list_broken_links","arguments":{}}
            }),
        );
        assert_eq!(response["result"]["isError"], false);
        let results = response["result"]["structuredContent"]["results"]
            .as_array()
            .unwrap();
        assert_eq!(results.len(), 1);
        assert_eq!(results[0]["source_path"], "local-first.md");
        assert_eq!(results[0]["target"], "missing.md");

        std::fs::write(temp.path().join("space/missing.md"), "# Found\n").unwrap();
        let refreshed = super::handle_request(
            &engine,
            &slug,
            json!({
                "jsonrpc":"2.0","id":7,"method":"tools/call",
                "params":{"name":"list_broken_links","arguments":{}}
            }),
        );
        assert!(refreshed["result"]["structuredContent"]["results"]
            .as_array()
            .unwrap()
            .is_empty());
    }

    #[test]
    fn mcp_uses_okf_repo_paths_and_can_read_reserved_docs_and_sources() {
        let (temp, engine, slug) = setup();
        let root = temp.path().join("space");
        std::fs::create_dir_all(root.join("research")).unwrap();
        std::fs::create_dir_all(root.join(".cowiki/sources")).unwrap();
        std::fs::write(
            root.join("research/note.md"),
            "# Nested Evidence\n\nCapybara.",
        )
        .unwrap();
        std::fs::write(
            root.join(".cowiki/sources/interview.md"),
            "---\ntype: Source\ntitle: Interview\n---\n\nSource evidence about wombats.",
        )
        .unwrap();
        engine.rebuild_search_index(&slug).unwrap();

        let search = super::handle_request(
            &engine,
            &slug,
            json!({
                "jsonrpc":"2.0","id":8,"method":"tools/call",
                "params":{"name":"search_pages","arguments":{"query":"wombats"}}
            }),
        );
        assert_eq!(
            search["result"]["structuredContent"]["results"][0]["path"],
            ".cowiki/sources/interview.md"
        );

        for path in ["index.md", ".cowiki/sources/interview.md"] {
            let page = super::handle_request(
                &engine,
                &slug,
                json!({
                    "jsonrpc":"2.0","id":9,"method":"tools/call",
                    "params":{"name":"get_page","arguments":{"path":path}}
                }),
            );
            assert_eq!(page["result"]["isError"], false, "{page}");
            assert_eq!(page["result"]["structuredContent"]["path"], path);
        }
    }

    #[test]
    fn mcp_mode_requires_a_space_and_accepts_an_explicit_metadata_directory() {
        let parsed = super::parse_launch_args([
            "cowiki",
            "--mcp",
            "--space",
            "research",
            "--metadata-dir",
            "/tmp/cowiki-index",
        ])
        .unwrap()
        .unwrap();
        assert_eq!(parsed.space_slug, "research");
        assert_eq!(parsed.change_id, None);
        for invalid in [
            vec!["-change", "one"],
            vec!["change", "one"],
            vec!["one"],
            vec!["--mcp"],
            vec!["--space", "other"],
            vec!["--change", "one", "two"],
            vec!["--change"],
            vec!["--change=one"],
            vec!["--change", ""],
            vec!["--change", "--metadata-dir", "/tmp/metadata"],
            vec!["--change", "one", "--change", "two"],
        ] {
            let args = ["cowiki", "--mcp", "--space", "research"]
                .into_iter()
                .chain(invalid);
            assert!(super::parse_launch_args(args).is_err());
        }
        assert_eq!(
            parsed.metadata_dir,
            std::path::PathBuf::from("/tmp/cowiki-index")
        );

        assert!(super::parse_launch_args(["cowiki"]).unwrap().is_none());
        assert!(super::parse_launch_args(["cowiki", "--mcp"]).is_err());
    }
}
