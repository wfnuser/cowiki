mod agent_execution_gate;
mod agent_runtime;
mod cloud_sync;
mod extract;
mod html_assets;
mod link_rewrite;
mod local_engine;
mod mcp;
mod obsidian;
mod personal;
mod platform;
mod quiet_command;
mod task_members;
mod terminal;
mod web_source;

pub use cowiki_knowledge::{embeddings, knowledge_index, okf};

use local_engine::{
    AgentChange, BrokenLink, Checkpoint, CommentMember, FileDiff, HybridSearchOptions,
    HybridSearchResult, IngestFileOutcome, LocalEngine, OkfValidationReport, PageComment,
    PageCommentsResponse, PageFull, PageMeta, SearchResponse, SourceContent, SourceItem, Space,
    SpaceHistory, SubmitResult,
};
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};
use tauri::{Manager, State};

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct DesktopOAuthCredential {
    api_key: String,
    user_name: String,
    user_id: String,
}

#[tauri::command]
async fn start_desktop_oauth(auth_base_url: String) -> Result<DesktopOAuthCredential, String> {
    tauri::async_runtime::spawn_blocking(move || run_loopback_oauth(auth_base_url))
        .await
        .map_err(|error| format!("desktop OAuth task failed: {error}"))?
}

#[tauri::command]
fn choose_local_space_directory() -> Option<String> {
    rfd::FileDialog::new()
        .pick_folder()
        .map(|path| path.to_string_lossy().into_owned())
}

#[tauri::command]
fn choose_source_files() -> Vec<String> {
    let extensions = extract::all_supported_extensions();
    rfd::FileDialog::new()
        .add_filter("Supported sources", &extensions)
        .pick_files()
        .unwrap_or_default()
        .into_iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect()
}

#[tauri::command]
fn local_list_spaces(engine: State<'_, LocalEngine>) -> Result<Vec<Space>, String> {
    engine.list_spaces()
}

#[tauri::command]
fn local_add_space(
    engine: State<'_, LocalEngine>,
    name: String,
    slug: String,
    local_path: String,
    create_directory: bool,
) -> Result<Space, String> {
    let _mutation = engine.lock_mutations()?;
    let selected = PathBuf::from(local_path);
    let folder = if create_directory {
        if name.trim().is_empty() || name.contains(['/', '\\']) || matches!(name.trim(), "." | "..")
        {
            return Err("Space name cannot be used as a folder name".to_string());
        }
        let folder = selected.join(name.trim());
        std::fs::create_dir(&folder)
            .map_err(|error| format!("cannot create Space folder: {error}"))?;
        folder
    } else {
        selected
    };
    engine.add_space(&name, &slug, &folder)
}

#[tauri::command]
fn local_list_pages(
    engine: State<'_, LocalEngine>,
    space_slug: String,
) -> Result<Vec<PageMeta>, String> {
    engine.list_pages(&space_slug)
}

#[tauri::command]
fn local_recent_pages(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    limit: usize,
) -> Result<Vec<local_engine::RecentPage>, String> {
    engine.recent_pages(&space_slug, limit)
}

#[tauri::command]
fn local_get_page(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    page_slug: String,
) -> Result<PageFull, String> {
    engine.get_page(&space_slug, &page_slug)
}

#[tauri::command]
fn local_read_space_config(
    engine: State<'_, LocalEngine>,
    space_slug: String,
) -> Result<Option<serde_json::Value>, String> {
    engine.read_space_config(&space_slug)
}

#[tauri::command]
fn local_write_space_config(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    config: serde_json::Value,
) -> Result<(), String> {
    let _mutation = engine.lock_mutations()?;
    engine.write_space_config(&space_slug, &config)
}

#[tauri::command(async)]
fn local_github_task_members(
    engine: State<'_, LocalEngine>,
    space_slug: String,
) -> Result<task_members::TaskMembers, String> {
    let space = engine.find_space(&space_slug)?;
    task_members::discover(&space.local_path)
}

#[tauri::command(async)]
fn local_list_task_sources(
    engine: State<'_, LocalEngine>,
    space_slug: String,
) -> Result<Vec<personal::TaskSource>, String> {
    engine.task_sources(&space_slug)
}

#[tauri::command(async)]
fn local_list_card_sources(
    engine: State<'_, LocalEngine>,
    space_slug: String,
) -> Result<Vec<personal::TaskSource>, String> {
    engine.card_sources(&space_slug)
}

#[tauri::command]
fn local_read_card_reviews(
    engine: State<'_, LocalEngine>,
    space_slug: String,
) -> Result<Option<serde_json::Value>, String> {
    engine.read_card_reviews(&space_slug)
}

#[tauri::command]
fn local_write_card_reviews(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    state: serde_json::Value,
) -> Result<(), String> {
    engine.write_card_reviews(&space_slug, &state)
}

#[tauri::command(async)]
fn local_read_asset(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    from_path: String,
    target: String,
) -> Result<personal::AssetBytes, String> {
    engine.read_asset(&space_slug, &from_path, &target)
}

#[tauri::command(async)]
fn obsidian_scan_vault(vault_path: String) -> Result<obsidian::VaultReport, String> {
    obsidian::scan_vault(&PathBuf::from(vault_path))
}

#[tauri::command(async)]
fn obsidian_import_vault(
    engine: State<'_, LocalEngine>,
    name: String,
    slug: String,
    source_path: String,
    destination_path: String,
    space_config: serde_json::Value,
    report_markdown: String,
) -> Result<Space, String> {
    let _mutation = engine.lock_mutations()?;
    engine.import_obsidian_vault(
        &name,
        &slug,
        &PathBuf::from(source_path),
        &PathBuf::from(destination_path),
        &space_config,
        &report_markdown,
    )
}

#[tauri::command]
fn local_read_html_asset(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    document_path: String,
    asset_path: String,
) -> Result<Vec<u8>, String> {
    engine.read_html_asset(&space_slug, &document_path, &asset_path)
}

#[tauri::command]
fn local_list_page_comments(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    page_slug: String,
) -> Result<PageCommentsResponse, String> {
    engine.list_page_comments(&space_slug, &page_slug)
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
fn local_create_page_comment(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    page_slug: String,
    user_id: String,
    user_name: String,
    body: String,
    source: Option<String>,
    start_line: Option<i32>,
    end_line: Option<i32>,
    parent_id: Option<String>,
) -> Result<PageComment, String> {
    engine.create_page_comment(
        &space_slug,
        &page_slug,
        &user_id,
        &user_name,
        &body,
        source.as_deref(),
        start_line,
        end_line,
        parent_id.as_deref(),
    )
}

#[tauri::command]
fn local_list_comment_members(
    engine: State<'_, LocalEngine>,
    space_slug: String,
) -> Result<Vec<CommentMember>, String> {
    engine.list_comment_members(&space_slug)
}

#[tauri::command]
fn local_set_page_comment_resolved(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    comment_id: String,
    resolved: bool,
) -> Result<PageComment, String> {
    engine.set_page_comment_resolved(&space_slug, &comment_id, resolved)
}

#[tauri::command]
fn local_delete_page_comment(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    comment_id: String,
    user_id: String,
) -> Result<(), String> {
    engine.delete_page_comment(&space_slug, &comment_id, &user_id)
}

#[tauri::command]
fn local_write_page(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    page_slug: String,
    content: String,
    expected_content: Option<String>,
    create_only: Option<bool>,
) -> Result<(), String> {
    let _mutation = engine.lock_mutations()?;
    engine.write_page_checked(
        &space_slug,
        &page_slug,
        &content,
        expected_content.as_deref(),
        create_only.unwrap_or(false),
    )
}

#[tauri::command]
fn local_create_folder(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    name: String,
    parent: Option<String>,
) -> Result<(), String> {
    let _mutation = engine.lock_mutations()?;
    engine.create_folder(&space_slug, &name, parent.as_deref())
}

#[tauri::command]
fn local_list_sources(
    engine: State<'_, LocalEngine>,
    space_slug: String,
) -> Result<Vec<SourceItem>, String> {
    engine.list_sources(&space_slug)
}

#[tauri::command]
fn local_get_source(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    filename: String,
) -> Result<SourceContent, String> {
    engine.get_source(&space_slug, &filename)
}

#[tauri::command]
async fn local_ingest(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    source_type: String,
    content: String,
    filename: Option<String>,
) -> Result<SourceItem, String> {
    let engine = engine.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _mutation = engine.lock_mutations()?;
        engine.ingest(&space_slug, &source_type, &content, filename.as_deref())
    })
    .await
    .map_err(|error| format!("local source import task failed: {error}"))?
}

#[tauri::command]
async fn local_ingest_files(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    source_paths: Vec<String>,
) -> Result<Vec<IngestFileOutcome>, String> {
    let engine = engine.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _mutation = engine.lock_mutations()?;
        engine.ingest_files(&space_slug, &source_paths)
    })
    .await
    .map_err(|error| format!("local source import task failed: {error}"))?
}

#[tauri::command]
fn local_rename_path(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    from: String,
    to: String,
) -> Result<usize, String> {
    let _mutation = engine.lock_mutations()?;
    engine.rename_path(&space_slug, &from, &to)
}

#[tauri::command]
fn local_delete_path(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    path: String,
) -> Result<(), String> {
    let _mutation = engine.lock_mutations()?;
    engine.delete_path(&space_slug, &path)
}

#[tauri::command]
fn local_search(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    query: String,
    limit: usize,
) -> Result<SearchResponse, String> {
    engine.search(&space_slug, &query, limit)
}

#[tauri::command]
fn local_list_broken_links(
    engine: State<'_, LocalEngine>,
    space_slug: String,
) -> Result<Vec<BrokenLink>, String> {
    engine.list_broken_links(&space_slug)
}

#[tauri::command]
fn local_hybrid_search(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    query: String,
    options: Option<HybridSearchOptions>,
) -> Result<HybridSearchResult, String> {
    engine.hybrid_search(&space_slug, &query, &options.unwrap_or_default())
}

#[tauri::command]
fn local_validate_okf(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    as_of: Option<String>,
    check_links: Option<bool>,
) -> Result<OkfValidationReport, String> {
    engine.validate_okf(&space_slug, as_of.as_deref(), check_links.unwrap_or(true))
}

#[tauri::command]
fn local_submit(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    paths: Vec<String>,
) -> Result<SubmitResult, String> {
    let _mutation = engine.lock_mutations()?;
    engine.submit(&space_slug, &paths)
}

#[tauri::command]
fn local_working_diff(
    engine: State<'_, LocalEngine>,
    space_slug: String,
) -> Result<Vec<FileDiff>, String> {
    let _mutation = engine.lock_mutations()?;
    engine.working_diff(&space_slug)
}

#[tauri::command]
fn local_keep_working_diff(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    expected: Vec<FileDiff>,
) -> Result<SubmitResult, String> {
    let _mutation = engine.lock_mutations()?;
    engine.keep_working_diff(&space_slug, &expected)
}

#[tauri::command]
fn local_history(
    engine: State<'_, LocalEngine>,
    space_slug: String,
) -> Result<SpaceHistory, String> {
    let _mutation = engine.lock_mutations()?;
    engine.history(&space_slug)
}

#[tauri::command]
fn local_create_checkpoint(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    name: Option<String>,
) -> Result<Checkpoint, String> {
    let _mutation = engine.lock_mutations()?;
    engine.create_checkpoint(&space_slug, name.as_deref())
}

/// Called about once a minute; saves a checkpoint once the draft has been
/// quiet for `settle_seconds`.
#[tauri::command(async)]
fn local_auto_checkpoint(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    settle_seconds: u64,
) -> Result<Option<Checkpoint>, String> {
    let _mutation = engine.lock_mutations()?;
    engine.auto_checkpoint(&space_slug, std::time::Duration::from_secs(settle_seconds))
}

/// Personal setting: also controls the checkpoint taken when the app quits.
#[tauri::command]
fn local_set_auto_checkpoint(engine: State<'_, LocalEngine>, enabled: bool) {
    engine.set_auto_checkpoint(enabled);
}

#[tauri::command]
fn local_create_agent_change(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    agent_name: String,
    title: Option<String>,
) -> Result<AgentChange, String> {
    let _mutation = engine.lock_mutations()?;
    engine.create_agent_change_with_identity(
        &space_slug,
        title.as_deref().unwrap_or(&agent_name),
        &agent_name,
    )
}

#[tauri::command]
fn local_list_agent_changes(
    engine: State<'_, LocalEngine>,
    space_slug: String,
) -> Result<Vec<AgentChange>, String> {
    engine.list_agent_changes(&space_slug)
}

#[derive(Clone, Copy)]
enum ChangeClose {
    Merge,
    Discard,
}

/// Merge or discard an Agent Change with every local Agent runtime kept out.
/// Order: native sessions settle (idle provider processes end and are
/// confirmed gone), then the shared start/close gate, then the Draft mutation
/// lock. Agent starts only touch the gate and never wait on the mutation lock.
fn close_agent_change(
    engine: &LocalEngine,
    gate: &agent_execution_gate::AgentExecutionGate,
    agents: &agent_runtime::registry::AgentRuntime,
    space_slug: &str,
    change_id: &str,
    action: ChangeClose,
) -> Result<AgentChange, String> {
    let preparation = agents.prepare_change_close(space_slug, change_id)?;
    let _closing = gate.begin_close(space_slug, change_id)?;
    let _mutation = engine.lock_mutations()?;
    let change = match action {
        ChangeClose::Merge => engine.merge_agent_change(space_slug, change_id)?,
        ChangeClose::Discard => engine.discard_agent_change(space_slug, change_id)?,
    };
    if !matches!(change.status.as_str(), "open" | "needsResolution") {
        preparation.commit(match action {
            ChangeClose::Merge => "merged into the Draft",
            ChangeClose::Discard => "discarded",
        });
    }
    Ok(change)
}

#[tauri::command]
async fn local_merge_agent_change(
    engine: State<'_, LocalEngine>,
    gate: State<'_, agent_execution_gate::AgentExecutionGate>,
    agents: State<'_, agent_runtime::commands::AgentState>,
    space_slug: String,
    change_id: String,
) -> Result<AgentChange, String> {
    let (engine, gate, runtime) = (
        engine.inner().clone(),
        gate.inner().clone(),
        agents.runtime.clone(),
    );
    tauri::async_runtime::spawn_blocking(move || {
        close_agent_change(
            &engine,
            &gate,
            &runtime,
            &space_slug,
            &change_id,
            ChangeClose::Merge,
        )
    })
    .await
    .map_err(|error| format!("merge task failed: {error}"))?
}

#[tauri::command]
async fn local_discard_agent_change(
    engine: State<'_, LocalEngine>,
    gate: State<'_, agent_execution_gate::AgentExecutionGate>,
    agents: State<'_, agent_runtime::commands::AgentState>,
    space_slug: String,
    change_id: String,
) -> Result<AgentChange, String> {
    let (engine, gate, runtime) = (
        engine.inner().clone(),
        gate.inner().clone(),
        agents.runtime.clone(),
    );
    tauri::async_runtime::spawn_blocking(move || {
        close_agent_change(
            &engine,
            &gate,
            &runtime,
            &space_slug,
            &change_id,
            ChangeClose::Discard,
        )
    })
    .await
    .map_err(|error| format!("discard task failed: {error}"))?
}

#[tauri::command]
#[allow(clippy::too_many_arguments)]
async fn cloud_link_space(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    cloud_base_url: String,
    api_key: String,
    cloud_space_id: Option<String>,
    git_url: Option<String>,
    cloud_name: String,
    cloud_slug: String,
    commit_message: Option<String>,
    user_name: String,
    user_id: String,
) -> Result<cloud_sync::CloudSyncResult, String> {
    let engine = engine.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let user_id = uuid::Uuid::parse_str(&user_id)
            .map_err(|_| "signed-in Cloud user id is invalid".to_string())?;
        let _mutation = engine.lock_mutations()?;
        cloud_sync::link_space(
            &engine,
            &space_slug,
            &cloud_base_url,
            &api_key,
            cloud_space_id.as_deref(),
            git_url.as_deref(),
            &cloud_name,
            &cloud_slug,
            commit_message.as_deref(),
            &user_name,
            user_id,
        )
    })
    .await
    .map_err(|error| format!("Cloud link task failed: {error}"))?
}

#[tauri::command]
async fn cloud_get_status(
    engine: State<'_, LocalEngine>,
    space_slug: String,
) -> Result<cloud_sync::CloudSyncResult, String> {
    let engine = engine.inner().clone();
    tauri::async_runtime::spawn_blocking(move || cloud_sync::get_status(&engine, &space_slug))
        .await
        .map_err(|error| format!("Cloud status task failed: {error}"))?
}

#[tauri::command]
async fn cloud_sync_if_clean(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    api_key: String,
) -> Result<cloud_sync::CloudSyncResult, String> {
    let engine = engine.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _mutation = engine.lock_mutations()?;
        cloud_sync::sync_if_clean(&engine, &space_slug, &api_key)
    })
    .await
    .map_err(|error| format!("Cloud sync task failed: {error}"))?
}

#[tauri::command]
async fn cloud_submit(
    engine: State<'_, LocalEngine>,
    space_slug: String,
    api_key: String,
    commit_message: Option<String>,
    pull_request_title: Option<String>,
    pull_request_body: Option<String>,
    user_name: String,
) -> Result<cloud_sync::CloudSyncResult, String> {
    let engine = engine.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _mutation = engine.lock_mutations()?;
        cloud_sync::submit(
            &engine,
            &space_slug,
            &api_key,
            commit_message.as_deref(),
            pull_request_title.as_deref(),
            pull_request_body.as_deref(),
            &user_name,
        )
    })
    .await
    .map_err(|error| format!("Cloud submit task failed: {error}"))?
}

#[tauri::command]
async fn cloud_rebase_continue(
    engine: State<'_, LocalEngine>,
    space_slug: String,
) -> Result<cloud_sync::CloudSyncResult, String> {
    let engine = engine.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _mutation = engine.lock_mutations()?;
        cloud_sync::rebase_continue(&engine, &space_slug)
    })
    .await
    .map_err(|error| format!("Cloud rebase task failed: {error}"))?
}

#[tauri::command]
async fn cloud_rebase_abort(
    engine: State<'_, LocalEngine>,
    space_slug: String,
) -> Result<cloud_sync::CloudSyncResult, String> {
    let engine = engine.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _mutation = engine.lock_mutations()?;
        cloud_sync::rebase_abort(&engine, &space_slug)
    })
    .await
    .map_err(|error| format!("Cloud rebase task failed: {error}"))?
}

#[tauri::command]
async fn open_external_url(url: String) -> Result<(), String> {
    let url = validate_external_url(&url)?.to_string();
    tauri::async_runtime::spawn_blocking(move || open_system_browser(&url))
        .await
        .map_err(|error| format!("browser opener task failed: {error}"))?
}

pub fn run() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![
            start_desktop_oauth,
            open_external_url,
            choose_local_space_directory,
            choose_source_files,
            local_list_spaces,
            local_add_space,
            local_list_pages,
            local_recent_pages,
            local_get_page,
            local_read_html_asset,
            local_read_space_config,
            local_write_space_config,
            local_list_task_sources,
            local_github_task_members,
            local_list_card_sources,
            local_read_card_reviews,
            local_write_card_reviews,
            local_read_asset,
            obsidian_scan_vault,
            obsidian_import_vault,
            local_list_page_comments,
            local_create_page_comment,
            local_list_comment_members,
            local_set_page_comment_resolved,
            local_delete_page_comment,
            local_write_page,
            local_create_folder,
            local_list_sources,
            local_get_source,
            local_ingest,
            local_ingest_files,
            local_rename_path,
            local_delete_path,
            local_search,
            local_hybrid_search,
            local_list_broken_links,
            local_validate_okf,
            local_submit,
            local_working_diff,
            local_keep_working_diff,
            local_history,
            local_create_checkpoint,
            local_auto_checkpoint,
            local_set_auto_checkpoint,
            local_create_agent_change,
            local_list_agent_changes,
            local_merge_agent_change,
            local_discard_agent_change,
            terminal::agent_probe,
            cloud_link_space,
            cloud_get_status,
            cloud_sync_if_clean,
            cloud_submit,
            cloud_rebase_continue,
            cloud_rebase_abort,
            terminal::terminal_create,
            terminal::terminal_write,
            terminal::terminal_resize,
            terminal::terminal_kill,
            agent_runtime::commands::agent_probe_native,
            agent_runtime::commands::agent_login_start,
            agent_runtime::commands::agent_login_cancel,
            agent_runtime::commands::agent_list_sessions,
            agent_runtime::commands::agent_create_session,
            agent_runtime::commands::agent_snapshot,
            agent_runtime::commands::agent_send,
            agent_runtime::commands::agent_stop,
            agent_runtime::commands::agent_resume,
            agent_runtime::commands::agent_set_model,
            agent_runtime::commands::agent_answer_approval,
            agent_runtime::commands::agent_remove_session,
        ])
        .setup(|app| {
            // Keep the small, rebuildable index beside the previous local
            // metadata so repositories opened by older CoWiki builds can be
            // recovered automatically on upgrade.
            let metadata_dir = platform::metadata_dir()
                .map_err(|error| -> Box<dyn std::error::Error> { error.into() })?;
            let cowiki_home = metadata_dir.parent().expect("metadata has a parent");
            let engine = LocalEngine::open(&metadata_dir)
                .map_err(|error| -> Box<dyn std::error::Error> { error.into() })?;
            engine
                .import_legacy_spaces(cowiki_home)
                .map_err(|error| -> Box<dyn std::error::Error> { error.into() })?;
            // Terminals and native sessions share one Change start/close gate.
            let gate = agent_execution_gate::AgentExecutionGate::default();
            let mcp =
                std::env::current_exe()
                    .ok()
                    .map(|command| agent_runtime::provider::McpLaunch {
                        command,
                        args: vec![
                            "--mcp".to_string(),
                            "--metadata-dir".to_string(),
                            engine.metadata_dir().to_string_lossy().into_owned(),
                        ],
                    });
            let runtime = agent_runtime::registry::AgentRuntime::new(
                engine.clone(),
                gate.clone(),
                agent_runtime::store::SessionStore::new(engine.metadata_dir()),
                std::sync::Arc::new(agent_runtime::commands::TauriEmitter(app.handle().clone())),
                std::sync::Arc::new(agent_runtime::LocalLauncher),
                mcp,
            );
            app.manage(agent_runtime::commands::AgentState {
                runtime,
                auth: agent_runtime::auth::AgentAuth::new(std::sync::Arc::new(|url: &str| {
                    open_system_browser(url)
                })),
            });
            app.manage(engine);
            app.manage(terminal::TerminalState::with_gate(gate.clone()));
            app.manage(gate);

            let window_builder =
                tauri::WebviewWindowBuilder::new(app, "main", tauri::WebviewUrl::default())
                    .title("CoWiki")
                    .inner_size(1280.0, 860.0)
                    .min_inner_size(980.0, 680.0)
                    // Tauri's native file-drop handler claims every drag over the
                    // webview, so HTML drag and drop (the Tasks board) never sees
                    // dragover or drop. CoWiki does not use Tauri's drop events.
                    .disable_drag_drop_handler();
            #[cfg(target_os = "macos")]
            let window_builder = window_builder
                .title_bar_style(tauri::TitleBarStyle::Overlay)
                .hidden_title(true);
            let window = window_builder.build()?;
            window.show()?;
            window.set_focus()?;
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building CoWiki desktop client")
        .run(|app, event| {
            // Keep edits made since the last checkpoint when the app quits.
            if let tauri::RunEvent::Exit = event {
                // End every Agent process CoWiki started; running work is
                // recorded as interrupted and never replayed.
                if let Some(agents) = app.try_state::<agent_runtime::commands::AgentState>() {
                    agents.auth.shutdown();
                    agents.runtime.shutdown_all();
                }
                if let Some(engine) = app.try_state::<LocalEngine>() {
                    if let Ok(_mutation) = engine.lock_mutations() {
                        engine.checkpoint_unsaved_drafts();
                    }
                }
            }
        });
}

pub fn run_mcp_if_requested() -> Result<bool, String> {
    mcp::run_from_process_args()
}

/// Reads the request line of the OAuth callback.
///
/// A non-blocking listener hands the same mode to the socket it accepts on
/// Windows, and a browser connects slightly before it sends the request: the
/// first read would fail with WSAEWOULDBLOCK (os error 10035). The callback
/// socket is therefore switched to blocking, with a short timeout.
fn read_callback_target(stream: &mut TcpStream) -> Result<String, String> {
    stream
        .set_nonblocking(false)
        .and_then(|()| stream.set_read_timeout(Some(Duration::from_secs(10))))
        .map_err(|error| error.to_string())?;
    let mut buffer = [0_u8; 8192];
    let read = stream
        .read(&mut buffer)
        .map_err(|error| error.to_string())?;
    let request = String::from_utf8_lossy(&buffer[..read]);
    let target = request
        .lines()
        .next()
        .and_then(|line| line.split_whitespace().nth(1))
        .ok_or_else(|| "invalid OAuth callback".to_string())?;
    Ok(target.to_string())
}

/// The page the browser lands on after GitHub hands the callback back.
///
/// It is a single self-contained HTML document: no assets are requested, it
/// matches the desktop app's dark palette, and it picks English or Chinese
/// from `navigator.language` so the person knows they can close the tab.
fn oauth_result_page(success: bool) -> String {
    let (title, title_zh, body, body_zh, mark, tone) = if success {
        (
            "You're signed in",
            "已登录",
            "CoWiki Cloud is connected. You can close this tab and return to the CoWiki window.",
            "CoWiki Cloud 已连接，可以关闭本页回到 CoWiki 窗口。",
            "✓",
            "#e2590b",
        )
    } else {
        (
            "Sign-in didn't finish",
            "登录未完成",
            "Close this tab and try again from CoWiki.",
            "请关闭本页，回到 CoWiki 重试。",
            "!",
            "#b4451f",
        )
    };
    OAUTH_RESULT_PAGE
        .replace("__TITLE__", title)
        .replace("__TITLE_ZH__", title_zh)
        .replace("__BODY__", body)
        .replace("__BODY_ZH__", body_zh)
        .replace("__MARK__", mark)
        .replace("__TONE__", tone)
}

fn oauth_result_response(success: bool) -> Vec<u8> {
    let page = oauth_result_page(success);
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        page.len(),
        page
    )
    .into_bytes()
}

const OAUTH_RESULT_PAGE: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>CoWiki sign-in</title>
<style>
  :root { color-scheme: light dark; }
  * { box-sizing: border-box; }
  body {
    margin: 0; min-height: 100vh; display: grid; place-items: center;
    background: #141413; color: #f5f2ec;
    font: 16px/1.55 -apple-system, "Segoe UI", "Helvetica Neue", system-ui, sans-serif;
    -webkit-font-smoothing: antialiased;
  }
  main { width: 100%; max-width: 420px; padding: 40px 32px; text-align: center; }
  .mark {
    width: 56px; height: 56px; margin: 0 auto 22px; border-radius: 16px;
    display: grid; place-items: center; background: __TONE__; color: #fff;
    font: 700 26px/1 system-ui, sans-serif;
    box-shadow: 0 8px 24px color-mix(in srgb, __TONE__ 32%, transparent);
  }
  h1 { margin: 0 0 10px; font-size: 21px; font-weight: 650; letter-spacing: -0.01em; }
  p { margin: 0; color: #a8a29a; font-size: 15px; }
  .brand {
    margin-top: 32px; font-size: 11px; font-weight: 600;
    letter-spacing: 0.14em; text-transform: uppercase; color: #6f6a62;
  }
</style>
</head>
<body>
<main>
  <div class="mark" aria-hidden="true">__MARK__</div>
  <h1 id="title">__TITLE__</h1>
  <p id="body">__BODY__</p>
  <div class="brand">CoWiki</div>
</main>
<script>
  if (/^zh/i.test(navigator.language || '')) {
    document.getElementById('title').textContent = '__TITLE_ZH__';
    document.getElementById('body').textContent = '__BODY_ZH__';
  }
</script>
</body>
</html>
"#;

fn run_loopback_oauth(auth_base_url: String) -> Result<DesktopOAuthCredential, String> {
    let listener = TcpListener::bind("127.0.0.1:0")
        .map_err(|error| format!("failed to start local OAuth callback: {error}"))?;
    listener
        .set_nonblocking(true)
        .map_err(|error| error.to_string())?;
    let callback = format!(
        "http://127.0.0.1:{}/auth/callback",
        listener
            .local_addr()
            .map_err(|error| error.to_string())?
            .port()
    );
    let mut login = url::Url::parse(&auth_base_url)
        .map_err(|error| format!("invalid Cloud sign-in URL: {error}"))?;
    login
        .query_pairs_mut()
        .append_pair("client", "desktop")
        .append_pair("callback", &callback);
    open_system_browser(login.as_str())?;

    let deadline = Instant::now() + Duration::from_secs(300);
    loop {
        match listener.accept() {
            Ok((mut stream, _)) => {
                let target = read_callback_target(&mut stream)?;
                if !target.starts_with("/auth/callback") {
                    // A browser may also fetch /favicon.ico; keep waiting for the callback.
                    let _ = stream.write_all(
                        b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                    );
                    continue;
                }
                let callback_url = url::Url::parse(&format!("http://127.0.0.1{target}"))
                    .map_err(|error| error.to_string())?;
                let parameters = callback_url
                    .query_pairs()
                    .into_owned()
                    .collect::<std::collections::HashMap<_, _>>();
                let credential = if let (Some(api_key), Some(user_name), Some(user_id)) = (
                    parameters.get("api_key"),
                    parameters.get("user_name"),
                    parameters.get("user_id"),
                ) {
                    DesktopOAuthCredential {
                        api_key: api_key.clone(),
                        user_name: user_name.clone(),
                        user_id: user_id.clone(),
                    }
                } else {
                    let Some(code) = parameters.get("code") else {
                        let _ = stream.write_all(&oauth_result_response(false));
                        return Err("Cloud sign-in returned no exchange code".to_string());
                    };
                    match exchange_desktop_oauth_code(&auth_base_url, code) {
                        Ok(credential) => credential,
                        Err(error) => {
                            let _ = stream.write_all(&oauth_result_response(false));
                            return Err(error);
                        }
                    }
                };
                let _ = stream.write_all(&oauth_result_response(true));
                return Ok(credential);
            }
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                if Instant::now() >= deadline {
                    return Err("Cloud sign-in timed out".to_string());
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            Err(error) => return Err(error.to_string()),
        }
    }
}

fn exchange_desktop_oauth_code(
    auth_base_url: &str,
    code: &str,
) -> Result<DesktopOAuthCredential, String> {
    let endpoint = url::Url::parse(auth_base_url)
        .map_err(|error| format!("invalid Cloud sign-in URL: {error}"))?
        .join("desktop/exchange")
        .map_err(|error| format!("invalid Cloud exchange URL: {error}"))?;
    let response = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|error| error.to_string())?
        .post(endpoint)
        .json(&serde_json::json!({ "code": code }))
        .send()
        .map_err(|error| format!("Cloud sign-in exchange failed: {error}"))?;
    if !response.status().is_success() {
        return Err(format!(
            "Cloud sign-in exchange was rejected ({})",
            response.status()
        ));
    }
    response
        .json::<DesktopOAuthCredential>()
        .map_err(|error| format!("Cloud sign-in response was invalid: {error}"))
}

#[cfg(not(windows))]
fn open_system_browser(url: &str) -> Result<(), String> {
    let status = if cfg!(target_os = "macos") {
        std::process::Command::new("open").arg(url).status()
    } else {
        std::process::Command::new("xdg-open").arg(url).status()
    }
    .map_err(|error| error.to_string())?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("browser opener exited with {status}"))
    }
}

#[cfg(windows)]
fn open_system_browser(url: &str) -> Result<(), String> {
    use windows_sys::Win32::UI::{Shell::ShellExecuteW, WindowsAndMessaging::SW_SHOWNORMAL};
    // ShellExecute opens the complete URL with the registered browser, including
    // OAuth query parameters and percent escapes, without shell interpretation.
    let url: Vec<u16> = validate_external_url(url)?
        .as_str()
        .encode_utf16()
        .chain(std::iter::once(0))
        .collect();
    let operation: Vec<u16> = "open".encode_utf16().chain(std::iter::once(0)).collect();
    // Both strings are NUL-terminated and stay alive for this synchronous call.
    let result = unsafe {
        ShellExecuteW(
            std::ptr::null_mut(),
            operation.as_ptr(),
            url.as_ptr(),
            std::ptr::null(),
            std::ptr::null(),
            SW_SHOWNORMAL,
        )
    } as isize;
    if result > 32 {
        Ok(())
    } else {
        Err(format!(
            "Windows could not open the browser (code {result})"
        ))
    }
}

fn validate_external_url(url: &str) -> Result<url::Url, String> {
    let parsed = url::Url::parse(url).map_err(|error| format!("invalid external URL: {error}"))?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host().is_none() {
        return Err("external URL must be HTTP(S) and include a host".to_string());
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_browser_urls_accept_only_http_and_https() {
        assert!(validate_external_url("https://cloud.cowiki.app/cloud").is_ok());
        assert!(validate_external_url("http://localhost:8787/cloud").is_ok());
        assert!(validate_external_url("file:///tmp/private").is_err());
        assert!(validate_external_url("javascript:alert(1)").is_err());
    }

    #[test]
    fn oauth_result_pages_are_self_contained() {
        let success = oauth_result_page(true);
        assert!(success.starts_with("<!doctype html>"));
        assert!(success.contains("You're signed in"));
        assert!(success.contains("已登录"));
        assert!(success.contains("CoWiki Cloud is connected"));
        assert!(!success.contains("__"), "every placeholder is filled");

        let failure = oauth_result_page(false);
        assert!(failure.contains("Sign-in didn't finish"));
        assert!(failure.contains("登录未完成"));
        assert!(!failure.contains("__"));
    }

    #[test]
    fn loopback_callback_waits_for_a_request_after_the_browser_connects() {
        use std::io::Write;
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let address = listener.local_addr().unwrap();
        let client = std::thread::spawn(move || {
            let mut stream = std::net::TcpStream::connect(address).unwrap();
            // A browser connects first and writes the request a moment later.
            std::thread::sleep(Duration::from_millis(100));
            stream
                .write_all(b"GET /auth/callback?code=abc HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n")
                .unwrap();
        });
        let deadline = Instant::now() + Duration::from_secs(5);
        let target = loop {
            match listener.accept() {
                Ok((mut stream, _)) => break read_callback_target(&mut stream).unwrap(),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    assert!(Instant::now() < deadline, "the callback never connected");
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("accept failed: {error}"),
            }
        };
        assert_eq!(target, "/auth/callback?code=abc");
        client.join().unwrap();
    }
}
