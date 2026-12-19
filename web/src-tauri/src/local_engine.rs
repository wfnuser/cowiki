use git2::build::CheckoutBuilder;
use git2::{
    IndexEntry, IndexTime, Oid, Repository, RepositoryInitOptions, Signature, StatusOptions,
};
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use similar::{ChangeTag, TextDiff};
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::io::Read;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use uuid::Uuid;

use crate::knowledge_index::{self, SearchHit};
use crate::okf::{self, DocumentKind};
use crate::web_source::{self, WebSourceSnapshot};

mod agent_changes;
#[cfg(test)]
mod benchmarks;
mod comments;

/// Stable error code for a page or asset that does not exist. Messaging is
/// localized by the OS, so the UI matches this code instead of parsing it.
pub const NOT_FOUND_ERROR: &str = "cowiki:not_found";
pub use crate::knowledge_index::{BrokenLink, HybridSearchOptions, HybridSearchResult, IndexStats};
pub use crate::okf::OkfValidationReport;
pub use agent_changes::AgentChange;
pub use comments::{CommentMember, PageComment, PageCommentsResponse};

#[derive(Default)]
struct SourceMetadata<'a> {
    content_hash: Option<&'a str>,
    web_snapshot: Option<&'a WebSourceSnapshot>,
    extraction: Option<&'a crate::extract::ExtractionReport>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Space {
    pub id: String,
    pub name: String,
    pub slug: String,
    pub visibility: String,
    pub role: String,
    pub local_path: PathBuf,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SubmitResult {
    pub committed: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CloudLink {
    pub cloud_space_id: String,
    pub base_url: String,
    pub git_url: String,
    pub user_id: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct PortableCloudLink {
    server: String,
    space_id: String,
    git_url: String,
    user_ref: String,
}

fn portable_cloud_link_path(root: &Path) -> PathBuf {
    root.join(".cowiki").join("cloud.json")
}

fn read_portable_cloud_link(root: &Path) -> Result<Option<CloudLink>, String> {
    let filename = portable_cloud_link_path(root);
    let body = match std::fs::read_to_string(&filename) {
        Ok(body) => body,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(format!("cannot read '{}': {error}", filename.display())),
    };
    let portable: PortableCloudLink = serde_json::from_str(&body)
        .map_err(|error| format!("invalid '{}': {error}", filename.display()))?;
    portable_cloud_link(portable).map(Some)
}

fn portable_cloud_link(portable: PortableCloudLink) -> Result<CloudLink, String> {
    let server = url::Url::parse(&portable.server)
        .map_err(|_| "Cloud link server must be a valid URL".to_string())?;
    if !matches!(server.scheme(), "http" | "https")
        || server.username() != ""
        || server.password().is_some()
        || server.path() != "/"
        || server.query().is_some()
        || server.fragment().is_some()
    {
        return Err("Cloud link server must be a root HTTP(S) origin".into());
    }
    Uuid::parse_str(&portable.space_id)
        .map_err(|_| "Cloud link Space id must be a UUID".to_string())?;
    let git_url = url::Url::parse(&portable.git_url)
        .map_err(|_| "Cloud link Git URL must be valid".to_string())?;
    if !matches!(git_url.scheme(), "http" | "https")
        || git_url.username() != ""
        || git_url.password().is_some()
    {
        return Err("Cloud link Git URL must use HTTP(S) without credentials".into());
    }
    let user_id = portable
        .user_ref
        .strip_prefix("user/")
        .ok_or_else(|| "Cloud link user ref must start with 'user/'".to_string())?;
    Uuid::parse_str(user_id).map_err(|_| "Cloud link user ref must contain a UUID".to_string())?;
    Ok(CloudLink {
        cloud_space_id: portable.space_id,
        base_url: server.origin().ascii_serialization(),
        git_url: portable.git_url,
        user_id: user_id.to_string(),
    })
}

fn write_portable_cloud_link(root: &Path, link: &CloudLink) -> Result<(), String> {
    let portable = PortableCloudLink {
        server: link.base_url.clone(),
        space_id: link.cloud_space_id.clone(),
        git_url: link.git_url.clone(),
        user_ref: format!("user/{}", link.user_id),
    };
    portable_cloud_link(portable.clone())?;
    let filename = portable_cloud_link_path(root);
    let parent = filename
        .parent()
        .ok_or_else(|| "Cloud link path has no parent".to_string())?;
    std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    let body = serde_json::to_string_pretty(&portable).map_err(|error| error.to_string())?;
    std::fs::write(&filename, format!("{body}\n")).map_err(|error| error.to_string())?;
    ignore_portable_cloud_link(root)
}

fn ignore_portable_cloud_link(root: &Path) -> Result<(), String> {
    let repository = Repository::open(root).map_err(|error| error.to_string())?;
    let filename = repository.path().join("info").join("exclude");
    if let Some(parent) = filename.parent() {
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
    }
    let existing = match std::fs::read_to_string(&filename) {
        Ok(value) => value,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(error) => return Err(error.to_string()),
    };
    let rule = ".cowiki/cloud.json";
    if !existing.lines().any(|line| line == rule) {
        let separator = if existing.is_empty() || existing.ends_with('\n') {
            ""
        } else {
            "\n"
        };
        std::fs::write(&filename, format!("{existing}{separator}{rule}\n"))
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// A page with the time its file last changed on this device.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct RecentPage {
    pub path: String,
    pub title: String,
    pub modified_at: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Checkpoint {
    pub id: String,
    pub name: String,
    pub created_at: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct DraftStatus {
    pub changed_files: usize,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct SpaceHistory {
    pub current_draft: DraftStatus,
    pub checkpoints: Vec<Checkpoint>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PageMeta {
    pub slug: String,
    pub path: String,
    pub title: String,
    pub summary: String,
    pub branch: String,
    pub kind: String,
    pub children: Vec<PageMeta>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct PageFull {
    #[serde(flatten)]
    pub meta: PageMeta,
    pub body: String,
    pub edited_by: Option<String>,
    pub edited_at: Option<i64>,
    pub provenance: Option<PageProvenance>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PageProvenance {
    pub commit: Option<CommitProvenance>,
    pub agents: Vec<AgentProvenance>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct CommitProvenance {
    pub oid: String,
    pub summary: String,
    pub author: String,
    pub committed_at: i64,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct AgentProvenance {
    pub name: String,
    pub change_id: String,
    pub task: String,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SourceItem {
    pub filename: String,
    pub title: String,
}

/// One file's result from a batch `ingest_files` call. A batch import keeps
/// going past a single bad file (an unsupported format, a locked file)
/// rather than failing everything the user selected because of one file.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct IngestFileOutcome {
    pub source_path: String,
    pub source: Option<SourceItem>,
    pub error: Option<String>,
    pub extraction: Option<crate::extract::ExtractionReport>,
}

#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SourceContent {
    pub filename: String,
    pub title: String,
    pub content: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SemanticHit {
    pub slug: String,
    pub title: String,
    pub summary: String,
    pub similarity: f64,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct SearchResponse {
    pub keyword: Vec<SearchHit>,
    pub semantic: Vec<SemanticHit>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiffLine {
    pub kind: String,
    pub old_line: Option<usize>,
    pub new_line: Option<usize>,
    pub text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DiffHunk {
    pub header: String,
    pub lines: Vec<DiffLine>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct FileDiff {
    pub path: String,
    pub old_content: Option<String>,
    pub new_content: Option<String>,
    pub is_binary: bool,
    pub old_binary_hash: Option<String>,
    pub new_binary_hash: Option<String>,
    pub hunks: Vec<DiffHunk>,
    pub additions: usize,
    pub deletions: usize,
}

#[derive(Clone)]
pub struct LocalEngine {
    db: Arc<Mutex<Connection>>,
    metadata_dir: PathBuf,
    search_index_checked: Arc<Mutex<bool>>,
    backlinks_checked: Arc<Mutex<HashSet<String>>>,
    // Product-owned Draft writers serialize here. External filesystem writers
    // cannot join this protocol, so merge still performs its final no-follow
    // content CAS immediately before each replacement.
    mutation_lock: Arc<Mutex<()>>,
    /// Per-Space draft fingerprints for automatic checkpoints (memory only).
    auto_checkpoints: Arc<Mutex<HashMap<String, AutoCheckpointState>>>,
    auto_checkpoint_enabled: Arc<AtomicBool>,
    /// Raw-byte snapshot cache: worktree root -> relative path -> written blob
    /// plus the stat fingerprint it was read from. Unchanged files reuse their
    /// blob instead of being read and hashed on every refresh (memory only).
    snapshot_cache: SnapshotCache,
}

/// One cached raw-byte blob for a worktree file, keyed by its stat fingerprint.
#[derive(Debug, Clone, Copy)]
pub(super) struct CachedSnapshotFile {
    blob: Oid,
    size: u64,
    modified: Option<std::time::SystemTime>,
    /// When the bytes were read. A file written within a timestamp tick of
    /// this moment is treated as racy and re-read (same-tick edits can keep
    /// both size and mtime).
    recorded_at: std::time::SystemTime,
}

pub(super) type SnapshotCache = Arc<Mutex<HashMap<PathBuf, HashMap<PathBuf, CachedSnapshotFile>>>>;

/// What the automatic checkpoint last saw in a Space's draft.
#[derive(Debug, Clone, Copy)]
struct AutoCheckpointState {
    seen: u64,
    since: Instant,
    saved: Option<u64>,
}

pub const AUTO_CHECKPOINT_LABEL: &str = "Auto checkpoint";
pub const QUIT_CHECKPOINT_LABEL: &str = "Checkpoint on quit";

impl LocalEngine {
    pub fn open(metadata_dir: &Path) -> Result<Self, String> {
        std::fs::create_dir_all(metadata_dir).map_err(|e| e.to_string())?;
        let mut connection =
            Connection::open(metadata_dir.join("local.db")).map_err(|e| e.to_string())?;
        connection
            .execute_batch(
                "PRAGMA foreign_keys = ON;
                CREATE TABLE IF NOT EXISTS spaces (
                    id TEXT PRIMARY KEY,
                    name TEXT NOT NULL,
                    slug TEXT NOT NULL UNIQUE,
                    local_path TEXT NOT NULL UNIQUE,
                    created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
                );
                CREATE TABLE IF NOT EXISTS cloud_links (
                    local_space_id TEXT PRIMARY KEY REFERENCES spaces(id) ON DELETE CASCADE,
                    cloud_space_id TEXT NOT NULL,
                    base_url TEXT NOT NULL,
                    git_url TEXT NOT NULL,
                    user_id TEXT NOT NULL,
                    linked_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
                    updated_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
                );",
            )
            .map_err(|e| e.to_string())?;
        comments::initialize(&connection)?;
        knowledge_index::initialize(&mut connection)?;
        let engine = Self {
            db: Arc::new(Mutex::new(connection)),
            metadata_dir: metadata_dir.to_path_buf(),
            search_index_checked: Arc::new(Mutex::new(false)),
            backlinks_checked: Arc::new(Mutex::new(HashSet::new())),
            mutation_lock: Arc::new(Mutex::new(())),
            auto_checkpoints: Arc::new(Mutex::new(HashMap::new())),
            auto_checkpoint_enabled: Arc::new(AtomicBool::new(true)),
            snapshot_cache: Arc::new(Mutex::new(HashMap::new())),
        };
        engine.prepare_registered_spaces()?;
        Ok(engine)
    }

    pub(crate) fn lock_mutations(&self) -> Result<MutexGuard<'_, ()>, String> {
        self.mutation_lock
            .lock()
            .map_err(|_| "local mutation lock is unavailable".to_string())
    }

    pub fn list_spaces(&self) -> Result<Vec<Space>, String> {
        let db = self
            .db
            .lock()
            .map_err(|_| "local database lock poisoned".to_string())?;
        let mut statement = db
            .prepare("SELECT id, name, slug, local_path FROM spaces ORDER BY created_at, name")
            .map_err(|e| e.to_string())?;
        let rows = statement
            .query_map([], |row| {
                Ok(Space {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    slug: row.get(2)?,
                    visibility: "private".to_string(),
                    role: "owner".to_string(),
                    local_path: PathBuf::from(row.get::<_, String>(3)?),
                })
            })
            .map_err(|e| e.to_string())?;
        rows.collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())
    }

    /// Import repositories created by the previous embedded local runtime.
    /// This is intentionally idempotent so every startup can safely repair a
    /// missing local index without changing the Markdown/Git repositories.
    pub fn import_legacy_spaces(&self, cowiki_home: &Path) -> Result<usize, String> {
        if !cowiki_home.is_dir() {
            return Ok(0);
        }
        let mut imported = 0;
        for entry in std::fs::read_dir(cowiki_home).map_err(|e| e.to_string())? {
            let entry = match entry {
                Ok(entry) => entry,
                Err(error) => {
                    eprintln!("CoWiki skipped an unreadable legacy Space entry: {error}");
                    continue;
                }
            };
            let legacy_path = entry.path();
            match self.import_legacy_space(&legacy_path) {
                Ok(true) => imported += 1,
                Ok(false) => {}
                Err(error) => eprintln!(
                    "CoWiki skipped legacy Space '{}': {error}",
                    legacy_path.display()
                ),
            }
        }
        Ok(imported)
    }

    fn import_legacy_space(&self, legacy_path: &Path) -> Result<bool, String> {
        let repo = legacy_path.join("repo");
        if !repo.join(".git").exists() {
            return Ok(false);
        }
        let repo = repo.canonicalize().map_err(|e| e.to_string())?;
        if self.space_by_path(&repo)?.is_some() {
            return Ok(false);
        }

        let slug = legacy_path
            .file_name()
            .ok_or_else(|| "legacy Space directory has no name".to_string())?
            .to_string_lossy()
            .to_string();
        let git = Repository::open(&repo).map_err(|error| error.to_string())?;
        ensure_local_main(&git)?;
        prepare_okf_repository(&git, &repo)?;
        let name = if slug.starts_with("personal-") {
            "My Space".to_string()
        } else if slug.starts_with("general-") {
            "General".to_string()
        } else {
            slug.replace(['-', '_'], " ")
        };
        let space = self.insert_space(&name, &slug, &repo)?;
        if let Err(error) = self.rebuild_search_index(&space.slug) {
            eprintln!(
                "CoWiki imported legacy Space '{}' without its search index: {error}",
                space.slug
            );
        }
        Ok(true)
    }

    pub fn add_space(&self, name: &str, slug: &str, folder: &Path) -> Result<Space, String> {
        validate_slug(slug)?;
        if !folder.is_dir() {
            return Err("selected Space must be an existing directory".to_string());
        }
        let local_path = folder.canonicalize().map_err(|e| e.to_string())?;
        if let Some(existing) = self.space_by_path(&local_path)? {
            return Ok(existing);
        }
        let repo = match Repository::open(&local_path) {
            Ok(repo) => repo,
            Err(_) => {
                let mut options = RepositoryInitOptions::new();
                options.initial_head("main");
                Repository::init_opts(&local_path, &options).map_err(git_repository_error)?
            }
        };
        if portable_cloud_link_path(&local_path).is_file() {
            ignore_portable_cloud_link(&local_path)?;
        }
        ensure_local_main(&repo)?;
        prepare_okf_repository(&repo, &local_path)?;

        let space = self.insert_space(name, slug, &local_path)?;
        self.rebuild_search_index(&space.slug)?;
        Ok(space)
    }

    fn insert_space(&self, name: &str, slug: &str, local_path: &Path) -> Result<Space, String> {
        let space = Space {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.trim().to_string(),
            slug: slug.to_string(),
            visibility: "private".to_string(),
            role: "owner".to_string(),
            local_path: local_path.to_path_buf(),
        };
        let db = self
            .db
            .lock()
            .map_err(|_| "local database lock poisoned".to_string())?;
        db.execute(
            "INSERT INTO spaces (id, name, slug, local_path) VALUES (?1, ?2, ?3, ?4)",
            params![
                space.id,
                space.name,
                space.slug,
                space.local_path.to_string_lossy().as_ref()
            ],
        )
        .map_err(|e| format!("cannot add local Space: {e}"))?;
        Ok(space)
    }

    fn space_by_path(&self, path: &Path) -> Result<Option<Space>, String> {
        Ok(self
            .list_spaces()?
            .into_iter()
            .find(|space| space.local_path == path))
    }

    /// CoWiki's private metadata directory (never inside a Space).
    pub fn metadata_dir(&self) -> &Path {
        &self.metadata_dir
    }

    pub fn find_space(&self, slug: &str) -> Result<Space, String> {
        self.list_spaces()?
            .into_iter()
            .find(|space| space.slug == slug)
            .ok_or_else(|| format!("Space '{slug}' is not registered on this device"))
    }

    pub(crate) fn cloud_link(&self, space_slug: &str) -> Result<Option<CloudLink>, String> {
        let space = self.find_space(space_slug)?;
        if let Some(link) = read_portable_cloud_link(&space.local_path)? {
            self.save_cloud_link_record(&space.id, &link)?;
            return Ok(Some(link));
        }
        let link = self.cloud_link_record(&space.id)?;
        if let Some(link) = link.as_ref() {
            write_portable_cloud_link(&space.local_path, link)?;
        }
        Ok(link)
    }

    fn cloud_link_record(&self, local_space_id: &str) -> Result<Option<CloudLink>, String> {
        let db = self
            .db
            .lock()
            .map_err(|_| "local database lock poisoned".to_string())?;
        match db.query_row(
            "SELECT cloud_space_id, base_url, git_url, user_id
             FROM cloud_links WHERE local_space_id = ?1",
            [local_space_id],
            |row| {
                Ok(CloudLink {
                    cloud_space_id: row.get(0)?,
                    base_url: row.get(1)?,
                    git_url: row.get(2)?,
                    user_id: row.get(3)?,
                })
            },
        ) {
            Ok(link) => Ok(Some(link)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }

    pub(crate) fn save_cloud_link(&self, space_slug: &str, link: &CloudLink) -> Result<(), String> {
        let space = self.find_space(space_slug)?;
        write_portable_cloud_link(&space.local_path, link)?;
        self.save_cloud_link_record(&space.id, link)
    }

    fn save_cloud_link_record(&self, local_space_id: &str, link: &CloudLink) -> Result<(), String> {
        let db = self
            .db
            .lock()
            .map_err(|_| "local database lock poisoned".to_string())?;
        db.execute(
            "INSERT INTO cloud_links
                (local_space_id, cloud_space_id, base_url, git_url, user_id)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(local_space_id) DO UPDATE SET
                cloud_space_id = excluded.cloud_space_id,
                base_url = excluded.base_url,
                git_url = excluded.git_url,
                user_id = excluded.user_id,
                updated_at = CURRENT_TIMESTAMP",
            params![
                local_space_id,
                link.cloud_space_id,
                link.base_url,
                link.git_url,
                link.user_id
            ],
        )
        .map_err(|error| error.to_string())?;
        Ok(())
    }

    #[cfg(test)]
    pub fn write_page(
        &self,
        space_slug: &str,
        page_slug: &str,
        content: &str,
    ) -> Result<(), String> {
        self.write_page_checked(space_slug, page_slug, content, None, false)
    }

    pub fn write_page_checked(
        &self,
        space_slug: &str,
        page_slug: &str,
        content: &str,
        expected_content: Option<&str>,
        create_only: bool,
    ) -> Result<(), String> {
        let space = self.find_space(space_slug)?;
        okf::ensure_supported_for_write(&space.local_path)?;
        let relative = okf::concept_relative_path(page_slug)?;
        let path = checked_space_path(&space.local_path, &relative)?;
        if let Some(expected) = expected_content {
            let current = std::fs::read_to_string(&path)
                .map_err(|error| format!("cannot verify the current page: {error}"))?;
            if current != expected {
                return Err(
                    "This page changed outside CoWiki. Your text is still open; review the latest file before saving again."
                        .to_string(),
                );
            }
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
        let temporary =
            path.with_extension(format!("md.cowiki-{}.tmp", uuid::Uuid::new_v4().simple()));
        let fallback_title = relative.file_stem().unwrap_or_default().to_string_lossy();
        let normalized = okf::normalize_concept_document(content, &fallback_title)?;
        std::fs::write(&temporary, normalized).map_err(|e| e.to_string())?;
        if create_only {
            // `exists` followed by `rename` is a TOCTOU overwrite on macOS.
            // A hard link publishes the completed temp file atomically and
            // fails if an Agent created the target after the editor noticed
            // the deletion. Both paths live in the same directory/filesystem.
            if let Err(error) = std::fs::hard_link(&temporary, &path) {
                let _ = std::fs::remove_file(&temporary);
                return if error.kind() == std::io::ErrorKind::AlreadyExists {
                    Err("a page with this name already exists".to_string())
                } else {
                    Err(error.to_string())
                };
            }
            std::fs::remove_file(&temporary).map_err(|e| e.to_string())?;
        } else {
            std::fs::rename(&temporary, &path).map_err(|e| e.to_string())?;
        }
        // Only the written page and the folder listings above it can change.
        okf::refresh_indexes_for(&space.local_path, &relative)?;
        let mut changed = vec![relative.clone()];
        let mut directory = relative.clone();
        while directory.pop() {
            changed.push(directory.join("index.md"));
            if directory.as_os_str().is_empty() {
                break;
            }
        }
        let mut db = self
            .db
            .lock()
            .map_err(|_| "local database lock poisoned".to_string())?;
        knowledge_index::index_paths(&mut db, &space.id, &space.local_path, &changed)
    }

    pub fn read_space_config(&self, space_slug: &str) -> Result<Option<serde_json::Value>, String> {
        let space = self.find_space(space_slug)?;
        crate::personal::read_space_config(&space.local_path)
    }

    pub fn write_space_config(
        &self,
        space_slug: &str,
        config: &serde_json::Value,
    ) -> Result<(), String> {
        let space = self.find_space(space_slug)?;
        crate::personal::write_space_config(&space.local_path, config)
    }

    pub fn task_sources(
        &self,
        space_slug: &str,
    ) -> Result<Vec<crate::personal::TaskSource>, String> {
        let space = self.find_space(space_slug)?;
        crate::personal::task_sources(&space.local_path)
    }

    pub fn card_sources(
        &self,
        space_slug: &str,
    ) -> Result<Vec<crate::personal::TaskSource>, String> {
        let space = self.find_space(space_slug)?;
        crate::personal::card_sources(&space.local_path)
    }

    pub fn read_card_reviews(&self, space_slug: &str) -> Result<Option<serde_json::Value>, String> {
        let space = self.find_space(space_slug)?;
        crate::personal::read_review_state(&self.metadata_dir, &space.id)
    }

    pub fn write_card_reviews(
        &self,
        space_slug: &str,
        state: &serde_json::Value,
    ) -> Result<(), String> {
        let space = self.find_space(space_slug)?;
        crate::personal::write_review_state(&self.metadata_dir, &space.id, state)
    }

    pub fn read_asset(
        &self,
        space_slug: &str,
        from_path: &str,
        target: &str,
    ) -> Result<crate::personal::AssetBytes, String> {
        let space = self.find_space(space_slug)?;
        crate::personal::read_asset(&space.local_path, from_path, target)
    }

    /// Copy an Obsidian vault into `destination`, seed its Space settings and
    /// import report, then register the copy as a Space. The vault itself is
    /// only read.
    pub fn import_obsidian_vault(
        &self,
        name: &str,
        slug: &str,
        source: &Path,
        destination: &Path,
        space_config: &serde_json::Value,
        report_markdown: &str,
    ) -> Result<Space, String> {
        validate_slug(slug)?;
        if self.list_spaces()?.iter().any(|space| space.slug == slug) {
            return Err(format!("a Space named '{slug}' already exists"));
        }
        // Everything is checked before anything in the folder is written.
        let resume = crate::obsidian::finished_copy_of(source, destination)?;
        if resume {
            let folder = destination.canonicalize().map_err(|e| e.to_string())?;
            if let Some(existing) = self.space_by_path(&folder)? {
                return Err(format!(
                    "this vault is already imported as the Space \"{}\" in {}; open it, or choose another folder for a fresh copy",
                    existing.name,
                    folder.display()
                ));
            }
        } else {
            crate::obsidian::copy_vault(source, destination)?;
        }
        crate::obsidian::exclude_large_files_from_git(destination)?;
        // When resuming, the copy may already hold settings and a report; keep them.
        let keep_config = resume
            && destination
                .join(crate::personal::SPACE_CONFIG_PATH)
                .exists();
        if space_config.is_object() && !keep_config {
            crate::personal::write_space_config(destination, space_config)?;
        }
        let report = destination.join("CoWiki Import Report.md");
        let keep_report = resume && report.exists();
        if !report_markdown.trim().is_empty() && !keep_report {
            std::fs::write(&report, report_markdown).map_err(|error| error.to_string())?;
        }
        // Record the untouched copy first, so the later OKF normalization is a
        // separate, reviewable commit instead of thousands of loose drafts.
        commit_imported_copy(destination, name)?;
        self.register_imported_copy(name, slug, destination)
    }

    /// Like `add_space`, but for a fresh import copy. The vault it came from
    /// is the backup, so OKF normalization runs in place without the
    /// full-tree snapshot that protects folders opened in place (that
    /// snapshot would also put every large attachment into Git).
    fn register_imported_copy(
        &self,
        name: &str,
        slug: &str,
        folder: &Path,
    ) -> Result<Space, String> {
        let local_path = folder.canonicalize().map_err(|e| e.to_string())?;
        if let Some(existing) = self.space_by_path(&local_path)? {
            return Ok(existing);
        }
        let repo = Repository::open(&local_path)
            .map_err(|error| format!("cannot open the imported copy: {error}"))?;
        ensure_local_main(&repo)?;
        if okf::needs_migration(&local_path)? {
            okf::ensure_bundle(&local_path).map_err(|error| {
                format!("cannot prepare the imported copy: {error}. Import again to retry.")
            })?;
            commit_okf_migration(&repo)?;
        }
        let space = self.insert_space(name, slug, &local_path)?;
        self.rebuild_search_index(&space.slug)?;
        Ok(space)
    }

    pub fn create_folder(
        &self,
        space_slug: &str,
        name: &str,
        parent: Option<&str>,
    ) -> Result<(), String> {
        let space = self.find_space(space_slug)?;
        okf::ensure_supported_for_write(&space.local_path)?;
        let clean_name = safe_component(name, "folder name")?;
        let parent_path = match parent {
            Some(parent) => ui_path(&space.local_path, parent)?,
            None => space.local_path.clone(),
        };
        let folder = parent_path.join(clean_name);
        ensure_inside(&space.local_path, &folder)?;
        std::fs::create_dir(&folder).map_err(|error| format!("cannot create folder: {error}"))?;
        std::fs::write(folder.join("index.md"), okf::folder_index(clean_name))
            .map_err(|error| error.to_string())?;
        okf::refresh_progressive_indexes(&space.local_path)?;
        self.rebuild_search_index(space_slug)
    }

    pub fn ingest(
        &self,
        space_slug: &str,
        source_type: &str,
        content: &str,
        filename: Option<&str>,
    ) -> Result<SourceItem, String> {
        let space = self.find_space(space_slug)?;
        okf::ensure_supported_for_write(&space.local_path)?;
        if source_type == "url" {
            let snapshot = web_source::fetch_markdown_snapshot(content)?;
            let content_hash = sha256_bytes(snapshot.markdown.as_bytes());
            let requested = filename.unwrap_or(&snapshot.title);
            let source = self.write_source_document(
                &space,
                requested,
                &snapshot.title,
                &snapshot.markdown,
                SourceMetadata {
                    content_hash: Some(&content_hash),
                    web_snapshot: Some(&snapshot),
                    ..Default::default()
                },
            )?;
            self.refresh_source_views(&space)?;
            return Ok(source);
        }
        let fallback = "source".to_string();
        let requested = filename.unwrap_or(&fallback);
        let title = requested.trim();
        let source = self.write_source_document(
            &space,
            requested,
            title,
            content.trim(),
            SourceMetadata::default(),
        )?;
        self.refresh_source_views(&space)?;
        Ok(source)
    }

    /// Import files from disk, extracting text from any binary format
    /// `extract::read_source_file` recognizes. Keeps going past a single
    /// file's failure — an unsupported format or an unreadable file in a
    /// multi-select should not block the rest of the batch.
    #[cfg(test)]
    pub fn ingest_files(
        &self,
        space_slug: &str,
        source_paths: &[String],
    ) -> Result<Vec<IngestFileOutcome>, String> {
        self.ingest_files_with_options(space_slug, source_paths, false)
    }

    pub fn ingest_files_with_options(
        &self,
        space_slug: &str,
        source_paths: &[String],
        allow_local_tools: bool,
    ) -> Result<Vec<IngestFileOutcome>, String> {
        let space = self.find_space(space_slug)?;
        okf::ensure_supported_for_write(&space.local_path)?;
        let outcomes = source_paths
            .iter()
            .map(|source_path| {
                let extracted =
                    crate::extract::read_source_file(Path::new(source_path), allow_local_tools);
                let mut report = extracted.report;
                let result = if report.status == crate::extract::QualityStatus::Fail {
                    Err(report.diagnostics.join(" "))
                } else {
                    self.ingest_one_file(
                        &space,
                        source_path,
                        &extracted.markdown,
                        &extracted.content_hash,
                        &report,
                    )
                };
                match result {
                    Ok(source) => IngestFileOutcome {
                        source_path: source_path.clone(),
                        source: Some(source),
                        error: None,
                        extraction: Some(report),
                    },
                    Err(error) => {
                        report.status = crate::extract::QualityStatus::Fail;
                        IngestFileOutcome {
                            source_path: source_path.clone(),
                            source: None,
                            error: Some(error),
                            extraction: Some(report),
                        }
                    }
                }
            })
            .collect::<Vec<_>>();
        if outcomes.iter().any(|outcome| outcome.source.is_some()) {
            self.refresh_source_views(&space)?;
        }
        Ok(outcomes)
    }

    fn ingest_one_file(
        &self,
        space: &Space,
        source_path: &str,
        text: &str,
        content_hash: &str,
        report: &crate::extract::ExtractionReport,
    ) -> Result<SourceItem, String> {
        let path = Path::new(source_path);
        let original_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .ok_or_else(|| format!("'{source_path}' has no usable file name"))?;
        let title = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or(original_name);
        self.write_source_document(
            space,
            original_name,
            title,
            text,
            SourceMetadata {
                content_hash: Some(content_hash),
                extraction: Some(report),
                ..Default::default()
            },
        )
    }

    /// Shared write path for pasted text, captured web pages and extracted files.
    ///
    /// A file re-imported under its original name is common (re-syncing a
    /// folder, clicking Import twice by accident). When both the original
    /// bytes and extracted Markdown match the stored hashes, return the existing
    /// Source without writing so human or Agent annotations survive. A name
    /// collision with genuinely different content gets a hash-derived (not
    /// random) suffix, so re-importing *that* file is still idempotent instead
    /// of spawning a new copy every time. Web Sources also retain their origin
    /// URL as part of their identity. Pasted text has no content hash and keeps
    /// the original never-clobber behavior, even when pastes share a title.
    fn write_source_document(
        &self,
        space: &Space,
        requested_filename: &str,
        title: &str,
        body_text: &str,
        metadata: SourceMetadata<'_>,
    ) -> Result<SourceItem, String> {
        let SourceMetadata {
            content_hash,
            web_snapshot,
            extraction,
        } = metadata;
        let extraction_hash = extraction.map(|_| sha256_bytes(body_text.trim().as_bytes()));
        let relative = okf::source_storage_path(requested_filename)?;
        let mut candidate = checked_space_path(&space.local_path, &relative)?;
        let source_url = web_snapshot.map(|snapshot| snapshot.source_url.as_str());
        if candidate.exists() {
            if content_hash.is_some_and(|hash| {
                source_hash_matches(&candidate, hash, source_url, extraction_hash.as_deref())
            }) {
                return source_item_for_path(space, &candidate);
            }

            let stem = candidate
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            if let Some(hash) = content_hash {
                // Older imports used only the original content hash for collisions.
                // Check those paths before selecting a URL- or extraction-specific name.
                if source_url.is_some() || extraction_hash.is_some() {
                    for suffix_len in [8, 16, 32, hash.len()] {
                        let suffix = hash.get(..suffix_len).unwrap_or(hash);
                        let legacy = candidate.with_file_name(format!("{stem}-{suffix}.md"));
                        if source_hash_matches(
                            &legacy,
                            hash,
                            source_url,
                            extraction_hash.as_deref(),
                        ) {
                            return source_item_for_path(space, &legacy);
                        }
                    }
                }
                let collision_hash = extraction_hash
                    .as_ref()
                    .map(|extracted| sha256_bytes(format!("{hash}:{extracted}").as_bytes()))
                    .or_else(|| {
                        source_url.map(|url| sha256_bytes(format!("{hash}:{url}").as_bytes()))
                    })
                    .unwrap_or_else(|| hash.to_string());
                let mut found = None;
                for suffix_len in [8, 16, 32, hash.len()] {
                    let suffix = collision_hash.get(..suffix_len).unwrap_or(&collision_hash);
                    let next = candidate.with_file_name(format!("{stem}-{suffix}.md"));
                    if !next.exists() {
                        found = Some(next);
                        break;
                    }
                    if source_hash_matches(&next, hash, source_url, extraction_hash.as_deref()) {
                        return source_item_for_path(space, &next);
                    }
                }
                candidate = found.unwrap_or_else(|| loop {
                    let suffix = &uuid::Uuid::new_v4().simple().to_string()[..8];
                    let next = candidate.with_file_name(format!("{stem}-{hash}-{suffix}.md"));
                    if !next.exists() {
                        break next;
                    }
                });
            } else {
                candidate = loop {
                    let id = uuid::Uuid::new_v4().simple().to_string();
                    let next = candidate.with_file_name(format!("{stem}-{}.md", &id[..8]));
                    if !next.exists() {
                        break next;
                    }
                };
            }
        }
        ensure_inside(&space.local_path, &candidate)?;
        if let Some(parent) = candidate.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }

        let mut frontmatter = format!("title: {}\ntype: Source\n", yaml_string(title));
        if let Some(snapshot) = web_snapshot {
            frontmatter.push_str(&format!(
                "source_url: {}\ncaptured_at: {}\nextractor: {}\n",
                yaml_string(&snapshot.source_url),
                yaml_string(&snapshot.captured_at),
                yaml_string(web_source::EXTRACTOR_NAME),
            ));
            if let Some(hash) = content_hash {
                frontmatter.push_str(&format!("content_hash: {}\n", yaml_string(hash)));
            }
        } else if let Some(hash) = content_hash {
            frontmatter.push_str(&format!("source_hash: {}\n", yaml_string(hash)));
        }
        if let Some(hash) = extraction_hash {
            frontmatter.push_str(&format!("source_extraction_hash: {}\n", yaml_string(&hash)));
        }
        if let Some(report) = extraction {
            // JSON is valid YAML and keeps diagnostics safely inside one frontmatter value.
            let metadata = serde_json::to_string(report).map_err(|error| error.to_string())?;
            frontmatter.push_str(&format!("cowiki_extraction: {metadata}\n"));
        }
        let body = format!("---\n{frontmatter}---\n\n{}\n", body_text.trim());
        std::fs::write(&candidate, body).map_err(|error| error.to_string())?;
        source_item_for_path(space, &candidate)
    }

    fn refresh_source_views(&self, space: &Space) -> Result<(), String> {
        okf::refresh_progressive_indexes(&space.local_path)?;
        let mut db = self
            .db
            .lock()
            .map_err(|_| "local database lock poisoned".to_string())?;
        knowledge_index::refresh_space(&mut db, &space.id, &space.local_path)
    }

    /// Rename or move a page or folder and update links to it (and relative
    /// links inside it) in other pages. Returns how many pages were updated.
    pub fn rename_path(&self, space_slug: &str, from: &str, to: &str) -> Result<usize, String> {
        let space = self.find_space(space_slug)?;
        okf::ensure_supported_for_write(&space.local_path)?;
        let from = ui_path(&space.local_path, from)?;
        let to = ui_path(&space.local_path, to)?;
        ensure_inside(&space.local_path, &from)?;
        ensure_inside(&space.local_path, &to)?;
        if from.is_file()
            && (DocumentKind::from_path(&from) != DocumentKind::Concept
                || DocumentKind::from_path(&to) != DocumentKind::Concept)
        {
            return Err("index.md and log.md are reserved by OKF".to_string());
        }
        if !from.exists() {
            return Err("the item to rename no longer exists".to_string());
        }
        if to.exists() {
            return Err("an item with that name already exists".to_string());
        }
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        }
        let before = knowledge_index::FileIndex::scan(&space.local_path)?;
        std::fs::rename(&from, &to).map_err(|error| format!("cannot rename item: {error}"))?;
        let relative = |path: &Path| {
            path.strip_prefix(&space.local_path)
                .unwrap_or(path)
                .components()
                .map(|component| component.as_os_str().to_string_lossy())
                .collect::<Vec<_>>()
                .join("/")
        };
        if to.is_file() {
            retitle_renamed_page(&from, &to)?;
        }
        let after = knowledge_index::FileIndex::scan(&space.local_path)?;
        let pages = after
            .files()
            .iter()
            // Folder listings are regenerated below.
            .filter(|path| {
                !path.starts_with(".cowiki/")
                    && !matches!(path.rsplit('/').next(), Some("index.md" | "log.md"))
            })
            .cloned()
            .collect::<Vec<_>>();
        let updated = crate::link_rewrite::update_links_after_move(
            &space.local_path,
            &relative(&from),
            &relative(&to),
            &before,
            &after,
            &pages,
        )?;
        okf::refresh_progressive_indexes(&space.local_path)?;
        self.rebuild_search_index(space_slug)?;
        Ok(updated.len())
    }

    pub fn delete_path(&self, space_slug: &str, value: &str) -> Result<(), String> {
        let space = self.find_space(space_slug)?;
        okf::ensure_supported_for_write(&space.local_path)?;
        let path = ui_path(&space.local_path, value)?;
        ensure_inside(&space.local_path, &path)?;
        if path == space.local_path {
            return Err("cannot delete the Space root".to_string());
        }
        if path.is_dir() {
            std::fs::remove_dir_all(&path)
                .map_err(|error| format!("cannot delete folder: {error}"))?;
        } else if path.is_file() {
            std::fs::remove_file(&path).map_err(|error| format!("cannot delete file: {error}"))?;
        } else {
            return Err("the item to delete no longer exists".to_string());
        }
        okf::refresh_progressive_indexes(&space.local_path)?;
        self.rebuild_search_index(space_slug)
    }

    pub fn list_pages(&self, space_slug: &str) -> Result<Vec<PageMeta>, String> {
        let space = self.find_space(space_slug)?;
        read_page_tree(&space.local_path, &space.local_path)
    }

    /// Pages whose files changed most recently, newest first.
    pub fn recent_pages(&self, space_slug: &str, limit: usize) -> Result<Vec<RecentPage>, String> {
        let space = self.find_space(space_slug)?;
        let mut pages = Vec::new();
        collect_recent_pages(
            &space.local_path,
            &read_page_tree(&space.local_path, &space.local_path)?,
            &mut pages,
        );
        pages.sort_by(|a, b| {
            b.modified_at
                .cmp(&a.modified_at)
                .then_with(|| a.path.cmp(&b.path))
        });
        pages.truncate(limit.clamp(1, 50));
        Ok(pages)
    }

    pub fn read_html_asset(
        &self,
        space_slug: &str,
        document_path: &str,
        asset_path: &str,
    ) -> Result<Vec<u8>, String> {
        let space = self.find_space(space_slug)?;
        crate::html_assets::read_asset(&space.local_path, document_path, asset_path)
    }

    pub fn get_page(&self, space_slug: &str, slug: &str) -> Result<PageFull, String> {
        let space = self.find_space(space_slug)?;
        let relative = if crate::html_assets::is_html(Path::new(slug)) {
            ui_path(&space.local_path, slug)?;
            PathBuf::from(slug)
        } else {
            okf::concept_relative_path(slug)?
        };
        let path = checked_space_path(&space.local_path, &relative)?;
        let body = if crate::html_assets::is_html(&path) {
            String::from_utf8(crate::html_assets::read_limited(&path)?)
                .map_err(|e| e.to_string())?
        } else {
            std::fs::read_to_string(&path).map_err(|error| match error.kind() {
                std::io::ErrorKind::NotFound => NOT_FOUND_ERROR.to_string(),
                _ => error.to_string(),
            })?
        };
        let title = if crate::html_assets::is_html(&path) {
            path.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string()
        } else {
            markdown_title(&body).unwrap_or_else(|| {
                path.file_stem()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string()
            })
        };
        let provenance = page_provenance(
            &Repository::open(&space.local_path).map_err(|e| e.to_string())?,
            &relative,
        )?;
        Ok(PageFull {
            meta: PageMeta {
                slug: slug.to_string(),
                path: normalize_path(&relative),
                title,
                summary: String::new(),
                branch: "local".to_string(),
                kind: "page".to_string(),
                children: vec![],
            },
            body,
            edited_by: None,
            edited_at: None,
            provenance,
        })
    }

    pub fn list_sources(&self, space_slug: &str) -> Result<Vec<SourceItem>, String> {
        let space = self.find_space(space_slug)?;
        let root = space.local_path.join(okf::RAW_SOURCES_DIR);
        if !root.is_dir() {
            return Ok(vec![]);
        }
        let mut sources = Vec::new();
        for entry in walkdir::WalkDir::new(&root)
            .into_iter()
            .filter_map(Result::ok)
        {
            if entry.file_type().is_file()
                && entry
                    .path()
                    .extension()
                    .is_some_and(|extension| extension.eq_ignore_ascii_case("md"))
            {
                let filename = entry
                    .path()
                    .strip_prefix(&root)
                    .map(normalize_path)
                    .unwrap_or_default();
                sources.push(SourceItem {
                    title: source_display_title(entry.path(), &filename),
                    filename,
                });
            }
        }
        Ok(sources)
    }

    pub fn get_source(&self, space_slug: &str, filename: &str) -> Result<SourceContent, String> {
        let space = self.find_space(space_slug)?;
        let relative = safe_source_relative_path(filename)?;
        let path = checked_space_path(
            &space.local_path,
            &Path::new(okf::RAW_SOURCES_DIR).join(relative),
        )?;
        let content = std::fs::read_to_string(path).map_err(|e| e.to_string())?;
        Ok(SourceContent {
            filename: filename.to_string(),
            title: okf::display_metadata(&content)
                .0
                .unwrap_or_else(|| filename.to_string()),
            content,
        })
    }

    pub fn rebuild_search_index(&self, space_slug: &str) -> Result<(), String> {
        let space = self.find_space(space_slug)?;
        let mut db = self
            .db
            .lock()
            .map_err(|_| "local database lock poisoned".to_string())?;
        knowledge_index::rebuild_space(&mut db, &space.id, &space.local_path)
    }

    /// Preserve OKF preparation/migration on startup without populating the
    /// disposable search index for every registered Space.
    fn prepare_registered_spaces(&self) -> Result<(), String> {
        for space in self.list_spaces()? {
            if space.local_path.is_dir() {
                match Repository::open(&space.local_path) {
                    Ok(repo) => {
                        if let Err(error) = ensure_local_main(&repo)
                            .and_then(|_| prepare_okf_repository(&repo, &space.local_path))
                        {
                            eprintln!(
                                "CoWiki skipped startup migration for Space '{}': {error}",
                                space.slug
                            );
                        }
                    }
                    Err(error) => {
                        eprintln!(
                            "CoWiki could not open the Git repository for Space '{}': {error}",
                            space.slug
                        );
                    }
                }
            }
        }
        Ok(())
    }

    fn refresh_search_index(&self, db: &mut Connection, space: &Space) -> Result<(), String> {
        let mut checked = self
            .search_index_checked
            .lock()
            .map_err(|_| "search index health lock poisoned".to_string())?;
        if !*checked {
            knowledge_index::repair_if_corrupt(db)?;
            *checked = true;
        }
        knowledge_index::refresh_space(db, &space.id, &space.local_path)
    }

    fn prepare_backlinks(&self, db: &mut Connection, space_id: &str) -> Result<(), String> {
        let mut checked = self
            .backlinks_checked
            .lock()
            .map_err(|_| "backlink index health lock poisoned".to_string())?;
        if !checked.contains(space_id) {
            knowledge_index::rebuild_links(db, space_id)?;
            checked.insert(space_id.to_string());
        }
        Ok(())
    }

    pub fn search_pages(
        &self,
        space_slug: &str,
        query: &str,
        limit: usize,
    ) -> Result<Vec<SearchHit>, String> {
        let space = self.find_space(space_slug)?;
        let mut db = self
            .db
            .lock()
            .map_err(|_| "local database lock poisoned".to_string())?;
        self.refresh_search_index(&mut db, &space)?;
        knowledge_index::search(&db, &space.id, query, limit)
    }

    pub fn search(
        &self,
        space_slug: &str,
        query: &str,
        limit: usize,
    ) -> Result<SearchResponse, String> {
        let space = self.find_space(space_slug)?;
        if query.trim().is_empty() {
            return Ok(SearchResponse {
                keyword: Vec::new(),
                semantic: Vec::new(),
            });
        }
        let mut db = self
            .db
            .lock()
            .map_err(|_| "local database lock poisoned".to_string())?;
        self.refresh_search_index(&mut db, &space)?;
        let keyword: Vec<SearchHit> = knowledge_index::search(&db, &space.id, query, limit)?
            .into_iter()
            .filter_map(|hit| ui_search_hit(&space.local_path, hit))
            .collect();

        let keyword_slugs: HashSet<String> = keyword.iter().map(|hit| hit.slug.clone()).collect();
        let semantic_limit = limit.clamp(1, 8);
        self.prepare_backlinks(&mut db, &space.id)?;
        let hybrid = knowledge_index::hybrid_search(
            &db,
            &space.id,
            &space.local_path,
            query,
            &HybridSearchOptions {
                token_budget: Some(1200),
                max_hops: Some(2),
                seed_top_k: Some(6),
                include_backlinks: Some(true),
                exclude_retired: Some(true),
                follow_redirects: Some(true),
                use_okf_governance: Some(true),
                use_lexical: Some(true),
                use_vector: Some(true),
                use_graph_expansion: Some(true),
                ..Default::default()
            },
        )?;

        let mut seen_semantic = HashSet::new();
        let mut semantic = Vec::new();
        for item in hybrid.evidence {
            let Some(slug) = ui_concept_slug(&item.page_path) else {
                continue;
            };
            if keyword_slugs.contains(&slug) || !seen_semantic.insert(slug.clone()) {
                continue;
            }
            let summary = format_semantic_summary(&item);
            let source = match item.retrieval_channel.as_str() {
                "graph_1hop" | "graph_2hop" | "graph_anchor" => "graph".to_string(),
                "vector" => "vector".to_string(),
                _ => "hybrid".to_string(),
            };
            semantic.push(SemanticHit {
                slug,
                title: item.page_title,
                summary,
                similarity: item.score,
                source,
            });
            if semantic.len() >= semantic_limit {
                break;
            }
        }

        Ok(SearchResponse { keyword, semantic })
    }

    pub fn list_backlinks(
        &self,
        space_slug: &str,
        target_path: &str,
    ) -> Result<Vec<SearchHit>, String> {
        let space = self.find_space(space_slug)?;
        let mut db = self
            .db
            .lock()
            .map_err(|_| "local database lock poisoned".to_string())?;
        self.refresh_search_index(&mut db, &space)?;
        self.prepare_backlinks(&mut db, &space.id)?;
        knowledge_index::backlinks(&db, &space.id, &space.local_path, target_path)
    }

    pub fn list_broken_links(&self, space_slug: &str) -> Result<Vec<BrokenLink>, String> {
        let space = self.find_space(space_slug)?;
        let mut db = self
            .db
            .lock()
            .map_err(|_| "local database lock poisoned".to_string())?;
        self.refresh_search_index(&mut db, &space)?;
        self.prepare_backlinks(&mut db, &space.id)?;
        knowledge_index::broken_links(&db, &space.id, &space.local_path)
    }

    pub fn hybrid_search(
        &self,
        space_slug: &str,
        query: &str,
        options: &HybridSearchOptions,
    ) -> Result<HybridSearchResult, String> {
        let space = self.find_space(space_slug)?;
        let mut db = self
            .db
            .lock()
            .map_err(|_| "local database lock poisoned".to_string())?;
        self.refresh_search_index(&mut db, &space)?;
        self.prepare_backlinks(&mut db, &space.id)?;
        knowledge_index::hybrid_search(&db, &space.id, &space.local_path, query, options)
    }

    pub fn validate_okf(
        &self,
        space_slug: &str,
        as_of: Option<&str>,
        check_links: bool,
    ) -> Result<OkfValidationReport, String> {
        let space = self.find_space(space_slug)?;
        okf::validate_bundle(&space.local_path, as_of, check_links)
    }

    #[cfg(test)]
    pub fn indexed_page_count(&self, space_slug: &str) -> Result<usize, String> {
        let space = self.find_space(space_slug)?;
        let mut db = self
            .db
            .lock()
            .map_err(|_| "local database lock poisoned".to_string())?;
        self.refresh_search_index(&mut db, &space)?;
        knowledge_index::page_count(&db, &space.id)
    }

    pub fn index_stats(&self, space_slug: &str) -> Result<IndexStats, String> {
        let space = self.find_space(space_slug)?;
        let mut db = self
            .db
            .lock()
            .map_err(|_| "local database lock poisoned".to_string())?;
        self.refresh_search_index(&mut db, &space)?;
        self.prepare_backlinks(&mut db, &space.id)?;
        knowledge_index::index_stats(&db, &space.id)
    }

    pub fn get_page_by_path(
        &self,
        space_slug: &str,
        relative_path: &str,
    ) -> Result<PageFull, String> {
        let space = self.find_space(space_slug)?;
        let relative = safe_knowledge_relative_path(relative_path)?;
        let path = checked_space_path(&space.local_path, relative)?;
        let body = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
        let title = markdown_title(&body).unwrap_or_else(|| {
            path.file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string()
        });
        let normalized = normalize_path(relative);
        let slug = normalized
            .strip_suffix(".md")
            .unwrap_or(&normalized)
            .to_string();
        let kind = match DocumentKind::from_path(relative) {
            DocumentKind::Index => "index",
            DocumentKind::Log => "log",
            DocumentKind::Concept if normalized.starts_with(".cowiki/sources/") => "source",
            _ => "page",
        };
        let provenance = page_provenance(
            &Repository::open(&space.local_path).map_err(|e| e.to_string())?,
            relative,
        )?;
        Ok(PageFull {
            meta: PageMeta {
                slug,
                path: normalized,
                title,
                summary: String::new(),
                branch: "local".to_string(),
                kind: kind.to_string(),
                children: Vec::new(),
            },
            body,
            edited_by: None,
            edited_at: None,
            provenance,
        })
    }

    #[cfg(test)]
    pub fn commit_count(&self, space_slug: &str) -> Result<usize, String> {
        let repo = self.repo(space_slug)?;
        let mut walk = repo.revwalk().map_err(|e| e.to_string())?;
        if walk.push_head().is_err() {
            return Ok(0);
        }
        Ok(walk.filter_map(Result::ok).count())
    }

    #[cfg(test)]
    pub fn has_uncommitted_changes(&self, space_slug: &str) -> Result<bool, String> {
        let repo = self.repo(space_slug)?;
        let mut options = StatusOptions::new();
        options.include_untracked(true).recurse_untracked_dirs(true);
        let has_changes = !repo
            .statuses(Some(&mut options))
            .map_err(|e| e.to_string())?
            .is_empty();
        Ok(has_changes)
    }

    pub fn history(&self, space_slug: &str) -> Result<SpaceHistory, String> {
        let repo = self.repo(space_slug)?;
        let changed_files = draft_changed_files(&repo)?;
        let mut checkpoints = Vec::new();
        let mut current = checkpoint_tip(&repo)?;

        while let Some(oid) = current {
            if repo.find_reference(&checkpoint_reference(oid)).is_err() {
                break;
            }
            let commit = repo.find_commit(oid).map_err(|error| error.to_string())?;
            checkpoints.push(Checkpoint {
                id: oid.to_string(),
                name: commit.summary().unwrap_or("Checkpoint").to_string(),
                created_at: commit.time().seconds(),
            });
            current = if commit.parent_count() == 0 {
                None
            } else {
                Some(commit.parent_id(0).map_err(|error| error.to_string())?)
            };
        }

        Ok(SpaceHistory {
            current_draft: DraftStatus { changed_files },
            checkpoints,
        })
    }

    pub fn create_checkpoint(
        &self,
        space_slug: &str,
        name: Option<&str>,
    ) -> Result<Checkpoint, String> {
        let repo = self.repo(space_slug)?;
        let tree_id = draft_tree(&repo)?;
        let tree = repo.find_tree(tree_id).map_err(|error| error.to_string())?;
        let parent_oid = checkpoint_tip(&repo)?.or_else(|| {
            repo.head()
                .ok()
                .and_then(|head| head.peel_to_commit().ok())
                .map(|commit| commit.id())
        });
        let parent = parent_oid
            .map(|oid| repo.find_commit(oid).map_err(|error| error.to_string()))
            .transpose()?;
        let parents = parent.iter().collect::<Vec<_>>();
        let signature = Signature::now("CoWiki Checkpoint", "checkpoint@cowiki.app")
            .map_err(|error| error.to_string())?;
        let label = name
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("Checkpoint {}", signature.when().seconds()));
        let oid = repo
            .commit(None, &signature, &signature, &label, &tree, &parents)
            .map_err(|error| error.to_string())?;
        let immutable_ref = checkpoint_reference(oid);
        repo.reference(&immutable_ref, oid, false, "Create CoWiki checkpoint")
            .map_err(|error| error.to_string())?;
        if let Err(error) = repo.reference(
            CHECKPOINT_TIP_REF,
            oid,
            true,
            "Advance CoWiki checkpoint history",
        ) {
            if let Ok(mut reference) = repo.find_reference(&immutable_ref) {
                let _ = reference.delete();
            }
            return Err(error.to_string());
        }

        Ok(Checkpoint {
            id: oid.to_string(),
            name: label,
            created_at: signature.when().seconds(),
        })
    }

    pub fn set_auto_checkpoint(&self, enabled: bool) {
        self.auto_checkpoint_enabled
            .store(enabled, Ordering::Relaxed);
    }

    /// Save a checkpoint once the draft has stopped changing for `settle`.
    /// Call it periodically; it only checks file status until then.
    pub fn auto_checkpoint(
        &self,
        space_slug: &str,
        settle: Duration,
    ) -> Result<Option<Checkpoint>, String> {
        self.auto_checkpoint_at(space_slug, settle, Instant::now())
    }

    pub(crate) fn auto_checkpoint_at(
        &self,
        space_slug: &str,
        settle: Duration,
        now: Instant,
    ) -> Result<Option<Checkpoint>, String> {
        if !self.auto_checkpoint_enabled.load(Ordering::Relaxed) {
            return Ok(None);
        }
        let repo = self.repo(space_slug)?;
        let fingerprint = draft_fingerprint(&repo)?;
        {
            let mut states = self
                .auto_checkpoints
                .lock()
                .map_err(|_| "automatic checkpoint state is unavailable".to_string())?;
            let Some(fingerprint) = fingerprint else {
                states.remove(space_slug);
                return Ok(None);
            };
            let state = states
                .entry(space_slug.to_string())
                .or_insert(AutoCheckpointState {
                    seen: fingerprint,
                    since: now,
                    saved: None,
                });
            if state.seen != fingerprint {
                state.seen = fingerprint;
                state.since = now;
                return Ok(None);
            }
            if state.saved == Some(fingerprint) || now.duration_since(state.since) < settle {
                return Ok(None);
            }
            state.saved = Some(fingerprint);
        }
        if draft_matches_latest_checkpoint(&repo)? {
            return Ok(None);
        }
        self.create_checkpoint(space_slug, Some(AUTO_CHECKPOINT_LABEL))
            .map(Some)
    }

    /// Checkpoint every Space whose draft differs from its latest
    /// checkpoint; used when the app quits. Failures are skipped.
    pub fn checkpoint_unsaved_drafts(&self) -> Vec<String> {
        if !self.auto_checkpoint_enabled.load(Ordering::Relaxed) {
            return Vec::new();
        }
        let Ok(spaces) = self.list_spaces() else {
            return Vec::new();
        };
        let mut saved = Vec::new();
        for space in spaces {
            let Ok(repo) = self.repo(&space.slug) else {
                continue;
            };
            let unsaved = matches!(draft_fingerprint(&repo), Ok(Some(_)))
                && matches!(draft_matches_latest_checkpoint(&repo), Ok(false));
            if unsaved
                && self
                    .create_checkpoint(&space.slug, Some(QUIT_CHECKPOINT_LABEL))
                    .is_ok()
            {
                saved.push(space.slug);
            }
        }
        saved
    }

    pub fn submit(&self, space_slug: &str, paths: &[String]) -> Result<SubmitResult, String> {
        self.submit_with_message(
            space_slug,
            paths,
            "Update local Space",
            "CoWiki Local",
            "local@cowiki.app",
        )
    }

    pub(crate) fn submit_with_message(
        &self,
        space_slug: &str,
        paths: &[String],
        message: &str,
        author_name: &str,
        author_email: &str,
    ) -> Result<SubmitResult, String> {
        let message = message.trim();
        if message.is_empty() {
            return Err("Commit message is required for a Cloud submission".to_string());
        }
        let repo = self.repo(space_slug)?;
        let root = repo
            .workdir()
            .ok_or_else(|| "local Space repository has no working directory".to_string())?;
        okf::ensure_supported_for_write(root)?;
        let backup = create_migration_backup(&repo, root)?;
        if let Err(error) = okf::ensure_bundle(root) {
            rollback_migration(&repo, root, &backup)?;
            return Err(error);
        }
        let mut index = repo.index().map_err(|e| e.to_string())?;
        if let Ok(head) = repo.head().and_then(|head| head.peel_to_commit()) {
            let tree = head.tree().map_err(|error| error.to_string())?;
            index.read_tree(&tree).map_err(|error| error.to_string())?;
        } else {
            index.clear().map_err(|error| error.to_string())?;
        }
        for value in paths {
            let path = safe_repo_path(value)?;
            if repo.workdir().is_some_and(|root| root.join(path).is_file()) {
                index.add_path(path).map_err(|error| error.to_string())?;
            } else {
                let _ = index.remove_path(path);
            }
        }
        stage_all_okf_changes(&repo, &mut index)?;
        index.write().map_err(|e| e.to_string())?;
        let tree_id = index.write_tree().map_err(|e| e.to_string())?;

        let parent = repo.head().ok().and_then(|head| head.peel_to_commit().ok());
        if parent
            .as_ref()
            .is_some_and(|commit| commit.tree_id() == tree_id)
        {
            delete_migration_backup(&repo, &backup.reference)?;
            return Ok(SubmitResult { committed: false });
        }

        let tree = repo.find_tree(tree_id).map_err(|e| e.to_string())?;
        let signature = Signature::now(author_name.trim(), author_email.trim())
            .map_err(|e| format!("invalid commit identity: {e}"))?;
        let parents: Vec<&git2::Commit<'_>> = parent.iter().collect();
        let agent_contributions =
            agent_changes::pending_merged_agent_contributions(&repo, parent.as_ref(), &tree)?;
        let commit_message = commit_message_with_agent_trailers(message, &agent_contributions);
        let commit_oid = match repo.commit(
            Some("HEAD"),
            &signature,
            &signature,
            &commit_message,
            &tree,
            &parents,
        ) {
            Ok(oid) => oid,
            Err(error) => {
                rollback_migration(&repo, root, &backup)?;
                return Err(error.to_string());
            }
        };
        agent_changes::mark_agent_contributions_committed(&repo, commit_oid, &agent_contributions);
        delete_migration_backup(&repo, &backup.reference)?;
        Ok(SubmitResult { committed: true })
    }

    pub fn keep_working_diff(
        &self,
        space_slug: &str,
        expected: &[FileDiff],
    ) -> Result<SubmitResult, String> {
        let repo = self.repo(space_slug)?;
        let root = repo
            .workdir()
            .ok_or_else(|| "local Space repository has no working directory".to_string())?;
        okf::ensure_supported_for_write(root)?;
        let current = self.working_diff(space_slug)?;
        if current != expected {
            return Err(
                "Local files changed after this Review opened. Refresh Reviews before keeping changes."
                    .to_string(),
            );
        }
        let mut index = repo.index().map_err(|error| error.to_string())?;
        reset_index_to_head(&repo, &mut index)?;
        for diff in expected {
            let path = safe_repo_path(&diff.path)?;
            if diff.is_binary {
                if diff.new_binary_hash.is_some() {
                    index.add_path(path).map_err(|error| error.to_string())?;
                } else {
                    let _ = index.remove_path(path);
                }
                continue;
            }
            if let Some(content) = &diff.new_content {
                let entry = IndexEntry {
                    ctime: IndexTime::new(0, 0),
                    mtime: IndexTime::new(0, 0),
                    dev: 0,
                    ino: 0,
                    mode: 0o100644,
                    uid: 0,
                    gid: 0,
                    file_size: 0,
                    id: Oid::zero(),
                    flags: 0,
                    flags_extended: 0,
                    path: diff.path.as_bytes().to_vec(),
                };
                index
                    .add_frombuffer(&entry, content.as_bytes())
                    .map_err(|error| error.to_string())?;
            } else {
                let _ = index.remove_path(path);
            }
        }
        stage_deterministic_okf_artifacts(&repo, &mut index)?;
        commit_index(&repo, &mut index)
    }

    pub fn working_diff(&self, space_slug: &str) -> Result<Vec<FileDiff>, String> {
        let space = self.find_space(space_slug)?;
        let repo = Repository::open(&space.local_path).map_err(|error| error.to_string())?;
        if okf::ensure_supported_for_write(&space.local_path).is_ok() {
            // This runs whenever a Space is opened. The full backup hashes
            // every byte (ignored attachments included) and leaves them in
            // .git, so take it only when the content actually needs migrating.
            if okf::needs_content_migration(&space.local_path)? {
                let backup = create_migration_backup(&repo, &space.local_path)?;
                if let Err(error) = okf::ensure_bundle(&space.local_path) {
                    rollback_migration(&repo, &space.local_path, &backup)?;
                    return Err(error);
                }
                delete_migration_backup(&repo, &backup.reference)?;
            } else {
                // A stale listing (including a new folder) is not a migration:
                // restore only the indexes this refresh touches if it fails.
                okf::refresh_review_indexes(&space.local_path)?;
            }
        }
        let mut options = StatusOptions::new();
        options
            .include_untracked(true)
            .recurse_untracked_dirs(true)
            .include_ignored(false);
        let statuses = repo
            .statuses(Some(&mut options))
            .map_err(|error| error.to_string())?;
        let mut result = Vec::new();
        for entry in statuses.iter() {
            let Some(relative) = entry.path() else {
                continue;
            };
            if safe_repo_path(relative).is_err() {
                continue;
            }
            let old_bytes = head_bytes(&repo, relative)?;
            let new_path = space.local_path.join(relative);
            let new_bytes = if new_path.is_file() {
                std::fs::read(&new_path).ok()
            } else {
                None
            };
            if old_bytes.is_none() && new_bytes.is_none() {
                continue;
            }
            result.push(file_diff_from_bytes(relative, old_bytes, new_bytes));
        }
        result.sort_by(|left, right| left.path.cmp(&right.path));
        Ok(result)
    }

    fn repo(&self, space_slug: &str) -> Result<Repository, String> {
        let space = self.find_space(space_slug)?;
        Repository::open(&space.local_path).map_err(|e| e.to_string())
    }
}

const CHECKPOINT_TIP_REF: &str = "refs/cowiki/checkpoints/latest";

fn checkpoint_reference(oid: Oid) -> String {
    format!("refs/cowiki/checkpoints/{oid}")
}

fn checkpoint_tip(repo: &Repository) -> Result<Option<Oid>, String> {
    match repo.find_reference(CHECKPOINT_TIP_REF) {
        Ok(reference) => reference
            .target()
            .map(Some)
            .ok_or_else(|| "CoWiki checkpoint history points to a symbolic ref".to_string()),
        Err(error) if error.code() == git2::ErrorCode::NotFound => Ok(None),
        Err(error) => Err(error.to_string()),
    }
}

fn draft_statuses(repo: &Repository) -> Result<Vec<String>, String> {
    let mut options = StatusOptions::new();
    options
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .include_ignored(false);
    let statuses = repo
        .statuses(Some(&mut options))
        .map_err(|error| error.to_string())?;
    Ok(statuses
        .iter()
        .filter_map(|entry| entry.path().map(str::to_string))
        .filter(|relative| safe_repo_path(relative).is_ok())
        .collect())
}

/// The tree a checkpoint of the current draft would record.
fn draft_tree(repo: &Repository) -> Result<Oid, String> {
    let root = repo
        .workdir()
        .ok_or_else(|| "local Space repository has no working directory".to_string())?;
    let mut snapshot = repo.index().map_err(|error| error.to_string())?;
    reset_index_to_head(repo, &mut snapshot)?;
    for relative in draft_statuses(repo)? {
        let path = Path::new(&relative);
        if root.join(path).symlink_metadata().is_ok() {
            snapshot.add_path(path).map_err(|error| error.to_string())?;
        } else {
            let _ = snapshot.remove_path(path);
        }
    }
    snapshot.write_tree().map_err(|error| error.to_string())
}

/// Whether the draft is exactly what the latest checkpoint (or, without
/// one, the last commit) already records.
fn draft_matches_latest_checkpoint(repo: &Repository) -> Result<bool, String> {
    let baseline = checkpoint_tip(repo)?.or_else(|| {
        repo.head()
            .ok()
            .and_then(|head| head.peel_to_commit().ok())
            .map(|commit| commit.id())
    });
    let Some(baseline) = baseline else {
        return Ok(false);
    };
    let tree = repo
        .find_commit(baseline)
        .map_err(|error| error.to_string())?
        .tree_id();
    Ok(draft_tree(repo)? == tree)
}

/// A cheap fingerprint of the draft (changed paths with their sizes and
/// modification times), or None when nothing differs from the last commit.
fn draft_fingerprint(repo: &Repository) -> Result<Option<u64>, String> {
    let root = repo
        .workdir()
        .ok_or_else(|| "local Space repository has no working directory".to_string())?;
    let paths = draft_statuses(repo)?;
    if paths.is_empty() {
        return Ok(None);
    }
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for relative in &paths {
        relative.hash(&mut hasher);
        match root.join(relative).symlink_metadata() {
            Ok(metadata) => {
                metadata.len().hash(&mut hasher);
                metadata
                    .modified()
                    .ok()
                    .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
                    .map(|elapsed| elapsed.as_nanos())
                    .hash(&mut hasher);
            }
            Err(_) => "deleted".hash(&mut hasher),
        }
    }
    Ok(Some(hasher.finish()))
}

/// Files whose content differs from the latest checkpoint (or the last
/// commit). Only paths Git reports as changed, plus paths that differ between
/// the checkpoint and the last commit, are hashed; unchanged files, such as
/// large attachments, are never read.
fn draft_changed_files(repo: &Repository) -> Result<usize, String> {
    let root = repo
        .workdir()
        .ok_or_else(|| "local Space repository has no working directory".to_string())?;
    let head_tree = repo.head().ok().and_then(|head| head.peel_to_tree().ok());
    let baseline_tree = match checkpoint_tip(repo)? {
        Some(oid) => Some(
            repo.find_commit(oid)
                .and_then(|commit| commit.tree())
                .map_err(|error| error.to_string())?,
        ),
        None => head_tree.clone(),
    };
    let mut candidates: std::collections::BTreeSet<String> =
        draft_statuses(repo)?.into_iter().collect();
    if let (Some(head), Some(baseline)) = (head_tree.as_ref(), baseline_tree.as_ref()) {
        if head.id() != baseline.id() {
            let diff = repo
                .diff_tree_to_tree(Some(head), Some(baseline), None)
                .map_err(|error| error.to_string())?;
            for delta in diff.deltas() {
                for file in [delta.old_file(), delta.new_file()] {
                    if let Some(path) = file.path() {
                        candidates.insert(path.to_string_lossy().into_owned());
                    }
                }
            }
        }
    }
    let mut changed = 0;
    for relative in candidates {
        let recorded = baseline_tree
            .as_ref()
            .and_then(|tree| tree.get_path(Path::new(&relative)).ok())
            .map(|entry| entry.id());
        let path = root.join(&relative);
        let current = if path.is_file() {
            Some(Oid::hash_file(git2::ObjectType::Blob, &path).map_err(|error| error.to_string())?)
        } else {
            None
        };
        if recorded != current {
            changed += 1;
        }
    }
    Ok(changed)
}

fn reset_index_to_head(repo: &Repository, index: &mut git2::Index) -> Result<(), String> {
    if let Ok(head) = repo.head().and_then(|head| head.peel_to_commit()) {
        let tree = head.tree().map_err(|error| error.to_string())?;
        index.read_tree(&tree).map_err(|error| error.to_string())
    } else {
        index.clear().map_err(|error| error.to_string())
    }
}

fn commit_index(repo: &Repository, index: &mut git2::Index) -> Result<SubmitResult, String> {
    index.write().map_err(|error| error.to_string())?;
    let tree_id = index.write_tree().map_err(|error| error.to_string())?;
    let parent = repo.head().ok().and_then(|head| head.peel_to_commit().ok());
    if parent
        .as_ref()
        .is_some_and(|commit| commit.tree_id() == tree_id)
    {
        return Ok(SubmitResult { committed: false });
    }
    let tree = repo.find_tree(tree_id).map_err(|error| error.to_string())?;
    let signature =
        Signature::now("CoWiki Local", "local@cowiki.app").map_err(|error| error.to_string())?;
    let parents: Vec<&git2::Commit<'_>> = parent.iter().collect();
    let contributions =
        agent_changes::pending_merged_agent_contributions(repo, parent.as_ref(), &tree)?;
    let message = commit_message_with_agent_trailers("Update local Space", &contributions);
    let commit_oid = repo
        .commit(
            Some("HEAD"),
            &signature,
            &signature,
            &message,
            &tree,
            &parents,
        )
        .map_err(|error| error.to_string())?;
    agent_changes::mark_agent_contributions_committed(repo, commit_oid, &contributions);
    Ok(SubmitResult { committed: true })
}

fn stage_all_okf_changes(repo: &Repository, index: &mut git2::Index) -> Result<(), String> {
    let root = repo
        .workdir()
        .ok_or_else(|| "local Space repository has no working directory".to_string())?;
    let mut options = StatusOptions::new();
    options.include_untracked(true).recurse_untracked_dirs(true);
    for status in repo
        .statuses(Some(&mut options))
        .map_err(|error| error.to_string())?
        .iter()
    {
        let Some(relative) = status.path() else {
            continue;
        };
        let markdown = DocumentKind::from_path(Path::new(relative)) != DocumentKind::Other;
        let controlled_artifact = relative.starts_with(".cowiki/legacy/");
        if (!markdown || safe_repo_path(relative).is_err()) && !controlled_artifact {
            continue;
        }
        let path = Path::new(relative);
        if root.join(path).is_file() {
            index.add_path(path).map_err(|error| error.to_string())?;
        } else {
            let _ = index.remove_path(path);
        }
    }
    Ok(())
}

fn stage_deterministic_okf_artifacts(
    repo: &Repository,
    index: &mut git2::Index,
) -> Result<(), String> {
    let root = repo
        .workdir()
        .ok_or_else(|| "local Space repository has no working directory".to_string())?;
    let mut options = StatusOptions::new();
    options.include_untracked(true).recurse_untracked_dirs(true);
    for status in repo
        .statuses(Some(&mut options))
        .map_err(|error| error.to_string())?
        .iter()
    {
        let Some(relative) = status.path() else {
            continue;
        };
        if DocumentKind::from_path(Path::new(relative)) != DocumentKind::Index {
            continue;
        }
        let path = Path::new(relative);
        if root.join(path).is_file() {
            index.add_path(path).map_err(|error| error.to_string())?;
        } else {
            let _ = index.remove_path(path);
        }
    }
    for entry in walkdir::WalkDir::new(root.join(".cowiki/legacy"))
        .into_iter()
        .filter_map(Result::ok)
        .filter(|entry| entry.file_type().is_file())
    {
        let relative = entry
            .path()
            .strip_prefix(root)
            .map_err(|error| error.to_string())?;
        index
            .add_path(relative)
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn ui_concept_slug(path: &str) -> Option<String> {
    let without_extension = path.strip_suffix(".md").unwrap_or(path);
    if without_extension == "index"
        || without_extension == "log"
        || without_extension.ends_with("/index")
        || without_extension.ends_with("/log")
        || without_extension.starts_with(".cowiki/sources/")
    {
        return None;
    }
    Some(without_extension.to_string())
}

fn format_semantic_summary(item: &knowledge_index::HybridEvidenceItem) -> String {
    let body_line = item
        .text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .collect::<Vec<_>>()
        .join(" ");
    let excerpt: String = body_line.chars().take(140).collect();
    if item.section_heading.is_empty() || item.section_heading == item.page_title {
        excerpt
    } else if excerpt.is_empty() {
        item.section_heading.clone()
    } else {
        format!("{} — {}", item.section_heading, excerpt)
    }
}

fn ui_search_hit(_root: &Path, mut hit: SearchHit) -> Option<SearchHit> {
    hit.slug = ui_concept_slug(&hit.path)?;
    Some(hit)
}

fn safe_repo_path(value: &str) -> Result<&Path, String> {
    let path = Path::new(value);
    if path.as_os_str().is_empty()
        || path
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
    {
        return Err("invalid reviewed path".to_string());
    }
    let parts = path
        .components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>();
    let controlled_source = parts.first().is_some_and(|part| part == ".cowiki")
        && parts.get(1).is_some_and(|part| part == "sources")
        && parts.len() > 2
        && parts[2..].iter().all(|part| !part.starts_with('.'));
    if parts.iter().any(|part| part.starts_with('.')) && !controlled_source {
        return Err("invalid reviewed path".to_string());
    }
    Ok(path)
}

/// Commit every file of a freshly imported copy as one "Import" commit. A
/// retried import that already has history gets a follow-up commit only when
/// files changed.
fn commit_imported_copy(root: &Path, name: &str) -> Result<(), String> {
    let repo = match Repository::open(root) {
        Ok(repo) => repo,
        Err(_) => {
            let mut options = RepositoryInitOptions::new();
            options.initial_head("main");
            Repository::init_opts(root, &options).map_err(git_repository_error)?
        }
    };
    let mut index = repo.index().map_err(|error| error.to_string())?;
    index
        .add_all(["*"].iter(), git2::IndexAddOption::DEFAULT, None)
        .map_err(|error| error.to_string())?;
    index
        .update_all(["*"].iter(), None)
        .map_err(|error| error.to_string())?;
    index.write().map_err(|error| error.to_string())?;
    let tree_id = index.write_tree().map_err(|error| error.to_string())?;
    let parent = repo.head().ok().and_then(|head| head.peel_to_commit().ok());
    if parent
        .as_ref()
        .is_some_and(|commit| commit.tree_id() == tree_id)
    {
        return Ok(());
    }
    let tree = repo.find_tree(tree_id).map_err(|error| error.to_string())?;
    let signature =
        Signature::now("CoWiki Local", "local@cowiki.app").map_err(|error| error.to_string())?;
    let parents = parent.iter().collect::<Vec<_>>();
    repo.commit(
        Some("HEAD"),
        &signature,
        &signature,
        &format!("Import Obsidian vault \"{}\"", name.trim()),
        &tree,
        &parents,
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

fn commit_initial_okf_indexes(repo: &Repository, root: &Path) -> Result<(), String> {
    if repo.head().is_ok() {
        return Ok(());
    }
    let mut index = repo.index().map_err(|error| error.to_string())?;
    for entry in walkdir::WalkDir::new(root)
        .into_iter()
        .filter_entry(|entry| {
            entry.path() == root
                || !entry
                    .path()
                    .strip_prefix(root)
                    .unwrap_or(entry.path())
                    .components()
                    .any(|component| component.as_os_str().to_string_lossy().starts_with('.'))
        })
        .filter_map(Result::ok)
    {
        if entry.file_type().is_file() && entry.file_name() == "index.md" {
            let relative = entry
                .path()
                .strip_prefix(root)
                .map_err(|error| error.to_string())?;
            index
                .add_path(relative)
                .map_err(|error| error.to_string())?;
        }
    }
    index.write().map_err(|error| error.to_string())?;
    let tree_id = index.write_tree().map_err(|error| error.to_string())?;
    let tree = repo.find_tree(tree_id).map_err(|error| error.to_string())?;
    let signature =
        Signature::now("CoWiki Local", "local@cowiki.app").map_err(|error| error.to_string())?;
    repo.commit(
        Some("HEAD"),
        &signature,
        &signature,
        "Initialize OKF Space",
        &tree,
        &[],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

fn ensure_local_main(repo: &Repository) -> Result<(), String> {
    let current_branch = repo
        .head()
        .ok()
        .filter(|head| head.is_branch())
        .and_then(|head| head.shorthand().map(str::to_string));
    if current_branch.as_deref() == Some("main") {
        return Ok(());
    }

    let has_commit = repo.head().ok().and_then(|head| head.peel_to_commit().ok());
    if has_commit.is_some() && !repository_worktree_is_clean(repo)? {
        return Err(
            "This imported repository is not on main and has uncommitted files. Commit or discard them before CoWiki switches the editable Draft to main."
                .to_string(),
        );
    }

    if repo.find_branch("main", git2::BranchType::Local).is_err() {
        if let Some(commit) = has_commit.as_ref() {
            repo.branch("main", commit, false)
                .map_err(|error| format!("cannot create local main branch: {error}"))?;
        } else {
            repo.set_head("refs/heads/main")
                .map_err(|error| format!("cannot initialize local main branch: {error}"))?;
            return Ok(());
        }
    }

    repo.set_head("refs/heads/main")
        .map_err(|error| format!("cannot switch the local Draft to main: {error}"))?;
    repo.checkout_head(Some(CheckoutBuilder::new().safe()))
        .map_err(|error| format!("cannot check out local main branch: {error}"))?;
    Ok(())
}

fn repository_worktree_is_clean(repo: &Repository) -> Result<bool, String> {
    let mut options = StatusOptions::new();
    options
        .include_untracked(true)
        .recurse_untracked_dirs(true)
        .include_ignored(false);
    Ok(repo
        .statuses(Some(&mut options))
        .map_err(|error| error.to_string())?
        .is_empty())
}

fn prepare_okf_repository(repo: &Repository, root: &Path) -> Result<(), String> {
    if !okf::needs_migration(root)? {
        return Ok(());
    }
    let has_head = repo.head().is_ok();
    if has_head {
        let mut options = StatusOptions::new();
        options.include_untracked(true).recurse_untracked_dirs(true);
        if !repo
            .statuses(Some(&mut options))
            .map_err(|error| error.to_string())?
            .is_empty()
        {
            if okf::needs_content_migration(root)? {
                return Err(
                    "Cannot upgrade this Space to OKF while it has uncommitted files. Commit or discard the local draft, then open it again."
                        .to_string(),
                );
            }
            return Ok(());
        }
    }
    // A temporary Git tree snapshots every working-tree byte, including ignored
    // and non-UTF-8 files. HEAD alone cannot restore those after a failed move.
    let backup = create_migration_backup(repo, root)?;
    if let Err(error) = okf::ensure_bundle(root) {
        rollback_migration(repo, root, &backup)?;
        return Err(error);
    }
    if !has_head {
        return match commit_initial_okf_indexes(repo, root) {
            Ok(()) => delete_migration_backup(repo, &backup.reference),
            Err(error) => {
                rollback_migration(repo, root, &backup)?;
                Err(error)
            }
        };
    }
    if let Err(error) = commit_okf_migration(repo) {
        rollback_migration(repo, root, &backup)?;
        return Err(error);
    }
    delete_migration_backup(repo, &backup.reference)
}

struct MigrationBackup {
    reference: String,
    original_index: Option<Vec<u8>>,
    directories: Vec<PathBuf>,
}

// Temporary snapshots represent filesystem bytes, independent of a user's Git
// clean/smudge or core.autocrlf settings. The caller never writes this index.
fn add_worktree_bytes_to_index(
    repo: &Repository,
    index: &mut git2::Index,
    root: &Path,
    relative: &Path,
) -> Result<(), String> {
    index
        .add_path(relative)
        .map_err(|error| error.to_string())?;
    let mut entry = index
        .get_path(relative, 0)
        .ok_or("snapshot entry is missing")?;
    if entry.mode & 0o170000 == 0o100000 {
        let path = checked_space_path(root, relative)?;
        let mut options = std::fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.custom_flags(0x00200000); // FILE_FLAG_OPEN_REPARSE_POINT
        }
        let mut file = options.open(path).map_err(|error| error.to_string())?;
        let metadata = file.metadata().map_err(|error| error.to_string())?;
        if !metadata.is_file() || metadata.file_type().is_symlink() {
            return Err("snapshot path is not a regular file".to_string());
        }
        // No hint path: libgit2 otherwise applies clean filters even to its
        // create-from-disk API when the file happens to be in the worktree.
        let mut writer = repo.blob_writer(None).map_err(|error| error.to_string())?;
        std::io::copy(&mut file, &mut writer).map_err(|error| error.to_string())?;
        entry.id = writer.commit().map_err(|error| error.to_string())?;
        index.add(&entry).map_err(|error| error.to_string())?;
    }
    Ok(())
}

fn create_migration_backup(repo: &Repository, root: &Path) -> Result<MigrationBackup, String> {
    let original_index = std::fs::read(repo.path().join("index")).ok();
    // libgit2 caches the index per repository handle. Keep the scratch index
    // off the caller's handle, or later status queries report ignored backup
    // files as staged even though the on-disk index was never written.
    let snapshot_repo = Repository::open(root).map_err(|error| error.to_string())?;
    let mut index = snapshot_repo.index().map_err(|error| error.to_string())?;
    index.clear().map_err(|error| error.to_string())?;
    let mut directories = Vec::new();
    for entry in walkdir::WalkDir::new(root)
        .into_iter()
        .filter_entry(|entry| {
            entry.path() == root
                || entry
                    .path()
                    .strip_prefix(root)
                    .ok()
                    .and_then(|relative| relative.components().next())
                    .is_some_and(|component| component.as_os_str() != ".git")
        })
        .filter_map(Result::ok)
    {
        let relative = entry
            .path()
            .strip_prefix(root)
            .map_err(|error| error.to_string())?;
        if relative.as_os_str().is_empty() {
            continue;
        }
        if entry.file_type().is_dir() {
            directories.push(relative.to_path_buf());
        } else if entry.file_type().is_file() || entry.file_type().is_symlink() {
            add_worktree_bytes_to_index(repo, &mut index, root, relative)?;
        }
    }
    let tree_id = index.write_tree().map_err(|error| error.to_string())?;
    let tree = repo.find_tree(tree_id).map_err(|error| error.to_string())?;
    let signature =
        Signature::now("CoWiki Migration", "migration@cowiki.app").map_err(|e| e.to_string())?;
    let reference = format!(
        "refs/cowiki/migration-backup/{}",
        uuid::Uuid::new_v4().simple()
    );
    repo.commit(
        Some(&reference),
        &signature,
        &signature,
        "Temporary pre-OKF migration snapshot",
        &tree,
        &[],
    )
    .map_err(|error| error.to_string())?;
    Ok(MigrationBackup {
        reference,
        original_index,
        directories,
    })
}

fn rollback_migration(
    repo: &Repository,
    root: &Path,
    backup: &MigrationBackup,
) -> Result<(), String> {
    let commit = repo
        .find_reference(&backup.reference)
        .and_then(|reference| reference.peel_to_commit())
        .map_err(|error| error.to_string())?;
    repo.checkout_tree(
        commit.as_object(),
        Some(
            CheckoutBuilder::new()
                .force()
                .remove_untracked(true)
                .remove_ignored(true)
                .disable_filters(true),
        ),
    )
    .map_err(|error| error.to_string())?;
    for directory in &backup.directories {
        std::fs::create_dir_all(root.join(directory)).map_err(|error| error.to_string())?;
    }
    let index_path = repo.path().join("index");
    match &backup.original_index {
        Some(bytes) => std::fs::write(index_path, bytes).map_err(|error| error.to_string())?,
        None if index_path.exists() => {
            std::fs::remove_file(index_path).map_err(|error| error.to_string())?
        }
        None => {}
    }
    delete_migration_backup(repo, &backup.reference)
}

fn delete_migration_backup(repo: &Repository, reference: &str) -> Result<(), String> {
    let mut reference = repo
        .find_reference(reference)
        .map_err(|error| error.to_string())?;
    reference.delete().map_err(|error| error.to_string())
}

fn commit_okf_migration(repo: &Repository) -> Result<(), String> {
    let mut index = repo.index().map_err(|error| error.to_string())?;
    reset_index_to_head(repo, &mut index)?;
    let root = repo
        .workdir()
        .ok_or_else(|| "local Space repository has no working directory".to_string())?;
    let mut options = StatusOptions::new();
    options.include_untracked(true).recurse_untracked_dirs(true);
    for status in repo
        .statuses(Some(&mut options))
        .map_err(|error| error.to_string())?
        .iter()
    {
        let Some(relative) = status.path() else {
            continue;
        };
        let path = Path::new(relative);
        if root.join(path).is_file() {
            index.add_path(path).map_err(|error| error.to_string())?;
        } else {
            let _ = index.remove_path(path);
        }
    }
    index.write().map_err(|error| error.to_string())?;
    let tree_id = index.write_tree().map_err(|error| error.to_string())?;
    let parent = repo
        .head()
        .and_then(|head| head.peel_to_commit())
        .map_err(|error| error.to_string())?;
    if parent.tree_id() == tree_id {
        return Ok(());
    }
    let tree = repo.find_tree(tree_id).map_err(|error| error.to_string())?;
    let signature =
        Signature::now("CoWiki Migration", "migration@cowiki.app").map_err(|e| e.to_string())?;
    let commit_message = format!("Migrate Space to OKF v{}", okf::OKF_VERSION);
    repo.commit(
        Some("HEAD"),
        &signature,
        &signature,
        &commit_message,
        &tree,
        &[&parent],
    )
    .map_err(|error| error.to_string())?;
    Ok(())
}

fn head_bytes(repo: &Repository, relative: &str) -> Result<Option<Vec<u8>>, String> {
    let Ok(head) = repo.head() else {
        return Ok(None);
    };
    let commit = head.peel_to_commit().map_err(|error| error.to_string())?;
    let tree = commit.tree().map_err(|error| error.to_string())?;
    let Ok(entry) = tree.get_path(Path::new(relative)) else {
        return Ok(None);
    };
    let blob = repo
        .find_blob(entry.id())
        .map_err(|error| error.to_string())?;
    Ok(Some(blob.content().to_vec()))
}

fn file_diff_from_bytes(
    path: &str,
    old_bytes: Option<Vec<u8>>,
    new_bytes: Option<Vec<u8>>,
) -> FileDiff {
    let old_content = old_bytes
        .as_deref()
        .map(std::str::from_utf8)
        .transpose()
        .ok()
        .flatten()
        .map(ToOwned::to_owned);
    let new_content = new_bytes
        .as_deref()
        .map(std::str::from_utf8)
        .transpose()
        .ok()
        .flatten()
        .map(ToOwned::to_owned);
    let is_binary = old_bytes.as_deref().is_some_and(is_binary_content)
        || new_bytes.as_deref().is_some_and(is_binary_content);
    if !is_binary {
        return text_file_diff(path, old_content, new_content);
    }
    FileDiff {
        path: path.to_string(),
        old_content: None,
        new_content: None,
        is_binary: true,
        old_binary_hash: old_bytes.as_deref().map(sha256_bytes),
        new_binary_hash: new_bytes.as_deref().map(sha256_bytes),
        hunks: vec![DiffHunk {
            header: "Binary file changed".to_string(),
            lines: vec![DiffLine {
                kind: "ctx".to_string(),
                old_line: None,
                new_line: None,
                text: "Binary file changed (contents cannot be displayed).".to_string(),
            }],
        }],
        additions: 0,
        deletions: 0,
    }
}

fn sha256_bytes(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn is_binary_content(bytes: &[u8]) -> bool {
    bytes.contains(&0) || std::str::from_utf8(bytes).is_err()
}

fn text_file_diff(
    path: &str,
    old_content: Option<String>,
    new_content: Option<String>,
) -> FileDiff {
    let old = old_content.as_deref().unwrap_or("");
    let new = new_content.as_deref().unwrap_or("");
    let diff = TextDiff::from_lines(old, new);
    let mut old_line = 1usize;
    let mut new_line = 1usize;
    let mut additions = 0usize;
    let mut deletions = 0usize;
    let mut lines = Vec::new();
    for change in diff.iter_all_changes() {
        let text = change.value().trim_end_matches(['\r', '\n']).to_string();
        match change.tag() {
            ChangeTag::Equal => {
                lines.push(DiffLine {
                    kind: "ctx".into(),
                    old_line: Some(old_line),
                    new_line: Some(new_line),
                    text,
                });
                old_line += 1;
                new_line += 1;
            }
            ChangeTag::Delete => {
                lines.push(DiffLine {
                    kind: "del".into(),
                    old_line: Some(old_line),
                    new_line: None,
                    text,
                });
                old_line += 1;
                deletions += 1;
            }
            ChangeTag::Insert => {
                lines.push(DiffLine {
                    kind: "add".into(),
                    old_line: None,
                    new_line: Some(new_line),
                    text,
                });
                new_line += 1;
                additions += 1;
            }
        }
    }
    FileDiff {
        path: path.to_string(),
        old_content,
        new_content,
        is_binary: false,
        old_binary_hash: None,
        new_binary_hash: None,
        hunks: vec![DiffHunk {
            header: format!(
                "@@ -1,{} +1,{} @@",
                old_line.saturating_sub(1),
                new_line.saturating_sub(1)
            ),
            lines,
        }],
        additions,
        deletions,
    }
}

/// libgit2 on Windows rejects paths longer than MAX_PATH. Tell the person what
/// to do instead of surfacing the raw `class=Filesystem` error.
fn git_repository_error(error: git2::Error) -> String {
    let text = error.to_string();
    if text.contains("path too long") {
        return "The Space folder path is too long for the embedded Git library. \
                Windows keeps Git paths under 260 characters; move the Space to a shorter path \
                and try again."
            .to_string();
    }
    format!("cannot initialize local Git repository: {text}")
}

fn validate_slug(value: &str) -> Result<(), String> {
    if value.is_empty()
        || !value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err("slug may contain only letters, numbers, '-' and '_'".to_string());
    }
    Ok(())
}

fn ui_path(root: &Path, value: &str) -> Result<PathBuf, String> {
    let relative = Path::new(value);
    if relative.as_os_str().is_empty()
        || relative.components().any(|component| {
            !matches!(component, Component::Normal(_))
                || component.as_os_str().to_string_lossy().starts_with('.')
        })
    {
        return Err("invalid local content path".to_string());
    }
    checked_space_path(root, relative)
}

fn checked_space_path(root: &Path, relative: &Path) -> Result<PathBuf, String> {
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(component) = component else {
            return Err("path may not escape the Space".to_string());
        };
        current.push(component);
        match std::fs::symlink_metadata(&current) {
            Ok(metadata) if metadata.file_type().is_symlink() => {
                return Err("symbolic links are not allowed inside a Space".to_string());
            }
            Ok(_) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.to_string()),
        }
    }
    ensure_inside(root, &current)?;
    Ok(current)
}

fn ensure_inside(root: &Path, path: &Path) -> Result<(), String> {
    if path.starts_with(root) {
        Ok(())
    } else {
        Err("path escapes the Space root".to_string())
    }
}

fn safe_component<'a>(value: &'a str, label: &str) -> Result<&'a str, String> {
    let trimmed = value.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('.')
        || matches!(trimmed, "." | "..")
        || trimmed.contains(['/', '\\'])
    {
        return Err(format!("invalid {label}"));
    }
    Ok(trimmed)
}

fn yaml_string(value: &str) -> String {
    format!(
        "\"{}\"",
        value
            .replace('\\', "\\\\")
            .replace('"', "\\\"")
            .replace('\n', " ")
    )
}

fn source_hash_matches(
    path: &Path,
    expected_hash: &str,
    expected_url: Option<&str>,
    extraction_hash: Option<&str>,
) -> bool {
    std::fs::read_to_string(path).ok().is_some_and(|existing| {
        (frontmatter_field(&existing, "source_hash")
            .or_else(|| frontmatter_field(&existing, "content_hash")))
        .as_deref()
            == Some(expected_hash)
            && frontmatter_field(&existing, "source_url").as_deref() == expected_url
            && extraction_hash.is_none_or(|hash| {
                match frontmatter_field(&existing, "source_extraction_hash") {
                    Some(stored) => stored == hash,
                    // Pre-report Sources have only the original file hash.
                    // Reuse them only when their Markdown still matches exactly.
                    None => okf::split_frontmatter(&existing).is_ok_and(|(header, body)| {
                        header.is_some() && sha256_bytes(body.trim().as_bytes()) == hash
                    }),
                }
            })
    })
}

fn source_item_for_path(space: &Space, path: &Path) -> Result<SourceItem, String> {
    let filename = path
        .strip_prefix(space.local_path.join(okf::RAW_SOURCES_DIR))
        .map(normalize_path)
        .map_err(|error| error.to_string())?;
    Ok(SourceItem {
        title: source_display_title(path, &filename),
        filename,
    })
}

fn source_display_title(path: &Path, fallback: &str) -> String {
    const METADATA_PREVIEW_BYTES: u64 = 64 * 1024;
    let mut preview = Vec::new();
    let content = std::fs::File::open(path)
        .and_then(|file| file.take(METADATA_PREVIEW_BYTES).read_to_end(&mut preview))
        .ok()
        .map(|_| String::from_utf8_lossy(&preview).into_owned())
        .unwrap_or_default();
    okf::display_metadata(&content)
        .0
        .unwrap_or_else(|| fallback.to_string())
}

fn collect_recent_pages(root: &Path, tree: &[PageMeta], out: &mut Vec<RecentPage>) {
    for page in tree {
        if page.kind == "folder" {
            collect_recent_pages(root, &page.children, out);
            continue;
        }
        let modified = std::fs::metadata(root.join(&page.path))
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok());
        if let Some(modified) = modified {
            out.push(RecentPage {
                path: page.path.clone(),
                title: page.title.clone(),
                modified_at: modified.as_secs() as i64,
            });
        }
    }
}

fn read_page_tree(root: &Path, current: &Path) -> Result<Vec<PageMeta>, String> {
    if !current.is_dir() {
        return Ok(vec![]);
    }
    let mut result = Vec::new();
    for entry in std::fs::read_dir(current).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let path = entry.path();
        let file_type = entry.file_type().map_err(|error| error.to_string())?;
        if file_type.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.starts_with('.') {
            continue;
        }
        let relative = path.strip_prefix(root).map_err(|e| e.to_string())?;
        if file_type.is_dir() {
            let slug = normalize_path(relative);
            let index = std::fs::read_to_string(path.join("index.md")).unwrap_or_default();
            let (index_title, summary) = okf::display_metadata(&index);
            result.push(PageMeta {
                slug: slug.clone(),
                path: slug.clone(),
                title: index_title.unwrap_or(name),
                summary: summary.unwrap_or_default(),
                branch: "local".into(),
                kind: "folder".into(),
                children: read_page_tree(root, &path)?,
            });
        } else if crate::html_assets::is_html(&path) {
            let relative = normalize_path(relative);
            result.push(PageMeta {
                slug: relative.clone(),
                path: relative,
                title: name,
                summary: String::new(),
                branch: "local".into(),
                kind: "page".into(),
                children: vec![],
            });
        } else if DocumentKind::from_path(&path) == DocumentKind::Concept {
            let body = std::fs::read_to_string(&path).unwrap_or_default();
            let slug = normalize_path(&relative.with_extension(""));
            let (title, summary) = okf::display_metadata(&body);
            result.push(PageMeta {
                slug: slug.clone(),
                path: format!("{slug}.md"),
                title: title.unwrap_or_else(|| {
                    path.file_stem()
                        .unwrap_or_default()
                        .to_string_lossy()
                        .to_string()
                }),
                summary: summary.unwrap_or_default(),
                branch: "local".into(),
                kind: "page".into(),
                children: vec![],
            });
        }
    }
    result.sort_by(|a, b| {
        a.kind
            .cmp(&b.kind)
            .then_with(|| a.title.to_lowercase().cmp(&b.title.to_lowercase()))
    });
    Ok(result)
}

fn safe_source_relative_path(value: &str) -> Result<&Path, String> {
    let path = Path::new(value);
    if path.as_os_str().is_empty()
        || path
            .extension()
            .is_none_or(|extension| !extension.eq_ignore_ascii_case("md"))
        || path.components().any(|component| {
            !matches!(component, Component::Normal(_))
                || component.as_os_str().to_string_lossy().starts_with('.')
        })
    {
        return Err("invalid Source path".to_string());
    }
    Ok(path)
}

fn safe_knowledge_relative_path(value: &str) -> Result<&Path, String> {
    let path = Path::new(value);
    if path.as_os_str().is_empty()
        || path
            .extension()
            .is_none_or(|extension| !extension.eq_ignore_ascii_case("md"))
        || path
            .components()
            .any(|component| !matches!(component, Component::Normal(_)))
    {
        return Err("invalid Markdown path".to_string());
    }
    if path
        .components()
        .any(|component| component.as_os_str().to_string_lossy().starts_with('.'))
        && !value.starts_with(".cowiki/sources/")
    {
        return Err("invalid Markdown path".to_string());
    }
    if value.starts_with(".cowiki/sources/") {
        safe_source_relative_path(value.trim_start_matches(".cowiki/sources/"))?;
    }
    Ok(path)
}

fn normalize_path(path: &Path) -> String {
    path.components()
        .map(|component| component.as_os_str().to_string_lossy())
        .collect::<Vec<_>>()
        .join("/")
}

fn page_provenance(repo: &Repository, relative: &Path) -> Result<Option<PageProvenance>, String> {
    let Some(commit) = last_commit_for_path(repo, relative)? else {
        return Ok(None);
    };
    let message = commit.message().unwrap_or_default();
    let author = commit.author().name().unwrap_or("Unknown").to_string();
    Ok(Some(PageProvenance {
        commit: Some(CommitProvenance {
            oid: commit.id().to_string(),
            summary: commit.summary().unwrap_or("Update Space").to_string(),
            author,
            committed_at: commit.time().seconds(),
        }),
        agents: agent_provenance_from_message(message),
    }))
}

fn last_commit_for_path<'repo>(
    repo: &'repo Repository,
    relative: &Path,
) -> Result<Option<git2::Commit<'repo>>, String> {
    let mut walk = repo.revwalk().map_err(|error| error.to_string())?;
    if walk.push_head().is_err() {
        return Ok(None);
    }
    walk.set_sorting(git2::Sort::TOPOLOGICAL | git2::Sort::TIME)
        .map_err(|error| error.to_string())?;
    for oid in walk {
        let commit = repo
            .find_commit(oid.map_err(|error| error.to_string())?)
            .map_err(|error| error.to_string())?;
        let current = tree_blob_oid(&commit.tree().map_err(|error| error.to_string())?, relative);
        if current.is_none() {
            continue;
        }
        let previous = if commit.parent_count() == 0 {
            None
        } else {
            let parent = commit.parent(0).map_err(|error| error.to_string())?;
            tree_blob_oid(&parent.tree().map_err(|error| error.to_string())?, relative)
        };
        if current != previous {
            return Ok(Some(commit));
        }
    }
    Ok(None)
}

fn tree_blob_oid(tree: &git2::Tree<'_>, relative: &Path) -> Option<Oid> {
    tree.get_path(relative)
        .ok()
        .filter(|entry| entry.kind() == Some(git2::ObjectType::Blob))
        .map(|entry| entry.id())
}

fn commit_message_with_agent_trailers(message: &str, agents: &[AgentProvenance]) -> String {
    if agents.is_empty() {
        return message.to_string();
    }
    let mut result = message.trim_end().to_string();
    result.push_str("\n\n");
    for agent in agents {
        result.push_str(&format!(
            "CoWiki-Agent: {}\nCoWiki-Agent-Change: {}\nCoWiki-Agent-Task: {}\n",
            trailer_value(&agent.name),
            trailer_value(&agent.change_id),
            trailer_value(&agent.task),
        ));
    }
    result
}

fn agent_provenance_from_message(message: &str) -> Vec<AgentProvenance> {
    let lines = message.lines().collect::<Vec<_>>();
    let mut result = Vec::new();
    let mut index = 0;
    while index < lines.len() {
        let Some(name) = lines[index].strip_prefix("CoWiki-Agent: ") else {
            index += 1;
            continue;
        };
        let change_id = lines
            .get(index + 1)
            .and_then(|line| line.strip_prefix("CoWiki-Agent-Change: "));
        let task = lines
            .get(index + 2)
            .and_then(|line| line.strip_prefix("CoWiki-Agent-Task: "));
        if let (Some(change_id), Some(task)) = (change_id, task) {
            result.push(AgentProvenance {
                name: name.to_string(),
                change_id: change_id.to_string(),
                task: task.to_string(),
            });
            index += 3;
        } else {
            index += 1;
        }
    }
    result
}

fn trailer_value(value: &str) -> String {
    value
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .chars()
        .take(160)
        .collect()
}

/// Reads one flat `key: value` frontmatter field, unquoting it the same
/// way `markdown_title` unquotes `title`. Only used to compare a Source
/// document's recorded `source_hash` against a re-import's — not a
/// general YAML reader.
fn frontmatter_field(body: &str, key: &str) -> Option<String> {
    let prefix = format!("{key}:");
    let mut in_frontmatter = false;
    for (index, line) in body.lines().enumerate() {
        if index == 0 && line.trim() == "---" {
            in_frontmatter = true;
            continue;
        }
        if !in_frontmatter {
            break;
        }
        if line.trim() == "---" {
            break;
        }
        if let Some(value) = line.strip_prefix(&prefix) {
            return Some(value.trim().trim_matches(['\"', '\'']).to_string());
        }
    }
    None
}

/// A page's `title` property usually mirrors its file name (Obsidian has no
/// separate title; imports and new pages copy the name). When it still does,
/// renaming the file renames the title too, so the tree shows the new name.
fn retitle_renamed_page(from: &Path, to: &Path) -> Result<(), String> {
    let stem = |path: &Path| {
        path.file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string()
    };
    let (old_name, new_name) = (stem(from), stem(to));
    if old_name == new_name {
        return Ok(());
    }
    let Ok(body) = std::fs::read_to_string(to) else {
        return Ok(());
    };
    let Some(rest) = body.strip_prefix("---\n") else {
        return Ok(());
    };
    let Some(end) = rest.find("\n---") else {
        return Ok(());
    };
    let mut changed = false;
    let frontmatter = rest[..end]
        .lines()
        .map(|line| match line.strip_prefix("title:") {
            Some(value) if value.trim().trim_matches(['"', '\'']) == old_name => {
                changed = true;
                format!("title: {}", yaml_string(&new_name))
            }
            _ => line.to_string(),
        })
        .collect::<Vec<_>>()
        .join("\n");
    if !changed {
        return Ok(());
    }
    let updated = format!("---\n{frontmatter}{}", &rest[end..]);
    std::fs::write(to, updated).map_err(|error| error.to_string())
}

pub(crate) fn markdown_title(body: &str) -> Option<String> {
    let mut in_frontmatter = false;
    for (index, line) in body.lines().enumerate() {
        if index == 0 && line.trim() == "---" {
            in_frontmatter = true;
            continue;
        }
        if in_frontmatter && line.trim() == "---" {
            in_frontmatter = false;
            continue;
        }
        if in_frontmatter {
            if let Some(value) = line.strip_prefix("title:") {
                return Some(value.trim().trim_matches(['\"', '\'']).to_string());
            }
        } else if let Some(value) = line.trim().strip_prefix("# ") {
            return Some(value.trim().to_string());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    #[test]
    fn html_files_are_visible_and_read_without_markdown_conversion() {
        let temp = tempfile::tempdir().unwrap();
        let engine = super::LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("space");
        std::fs::create_dir_all(folder.join("paper/assets")).unwrap();
        let original = "<!doctype html><title>Paper</title><h1>HTML paper</h1>";
        std::fs::write(folder.join("paper/index.html"), original).unwrap();
        engine.add_space("Demo", "demo", &folder).unwrap();
        let tree = engine.list_pages("demo").unwrap();
        let paper = tree.iter().find(|p| p.path == "paper").unwrap();
        assert!(paper.children.iter().any(|p| p.path == "paper/index.html"));
        let page = engine.get_page("demo", "paper/index.html").unwrap();
        assert_eq!(page.body, original);
        assert_eq!(page.meta.path, "paper/index.html");
        assert_eq!(
            std::fs::read_to_string(folder.join("paper/index.html")).unwrap(),
            original
        );
        assert!(engine.get_page("demo", "../index.html").is_err());
    }

    #[test]
    fn recent_pages_list_the_newest_files_first_inside_folders() {
        let temp = tempfile::tempdir().unwrap();
        let engine = super::LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("space");
        std::fs::create_dir_all(folder.join("notes")).unwrap();
        std::fs::write(folder.join("Old.md"), "# Old\n").unwrap();
        std::fs::write(folder.join("notes/New.md"), "# New\n").unwrap();
        engine.add_space("Demo", "demo", &folder).unwrap();
        let old = std::fs::File::options()
            .write(true)
            .open(folder.join("Old.md"))
            .unwrap();
        old.set_modified(std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000))
            .unwrap();

        let recent = engine.recent_pages("demo", 10).unwrap();
        let paths: Vec<_> = recent.iter().map(|page| page.path.as_str()).collect();
        assert_eq!(paths.first(), Some(&"notes/New.md"));
        assert!(paths.contains(&"Old.md"));
        assert!(recent.iter().all(|page| page.modified_at > 0));
        assert_eq!(engine.recent_pages("demo", 1).unwrap().len(), 1);
    }
    use super::{CloudLink, LocalEngine, NOT_FOUND_ERROR};
    use git2::Repository;
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::path::Path;
    use std::sync::{mpsc, Arc, Barrier};
    use std::thread;
    use std::time::Duration;

    #[test]
    fn unicode_space_paths_survive_review_background_merge_and_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let metadata = temp.path().join("用户资料 & metadata");
        let folder = temp.path().join("知识库 & Space (1)");
        std::fs::create_dir_all(&folder).unwrap();
        let engine = LocalEngine::open(&metadata).unwrap();
        let space = engine
            .add_space("知识库", "unicode-space", &folder)
            .unwrap();
        engine
            .write_page(
                &space.slug,
                "中文笔记",
                "# 中文笔记\n\nPortable evidence.\n",
            )
            .unwrap();
        engine
            .rename_path(&space.slug, "中文笔记.md", "分类/中文 笔记.md")
            .unwrap();
        assert_eq!(
            engine.search_pages(&space.slug, "portable", 10).unwrap()[0].path,
            "分类/中文 笔记.md"
        );
        engine.submit(&space.slug, &[]).unwrap();
        let change = engine.create_agent_change(&space.slug, "Codex").unwrap();
        std::fs::write(
            change.worktree_path.join("分类/中文 笔记.md"),
            "# 中文笔记\n\nMerged evidence.\n",
        )
        .unwrap();
        engine.list_agent_changes(&space.slug).unwrap();
        engine.merge_agent_change(&space.slug, &change.id).unwrap();
        assert!(std::fs::read_to_string(folder.join("分类/中文 笔记.md"))
            .unwrap()
            .contains("Merged evidence"));
        drop(engine);
        let reopened = LocalEngine::open(&metadata).unwrap();
        assert_eq!(
            reopened.find_space(&space.slug).unwrap().local_path,
            folder.canonicalize().unwrap()
        );
        assert_eq!(
            reopened.search_pages(&space.slug, "merged", 10).unwrap()[0].path,
            "分类/中文 笔记.md"
        );
        reopened
            .delete_path(&space.slug, "分类/中文 笔记.md")
            .unwrap();
        assert!(!folder.join("分类/中文 笔记.md").exists());
    }

    #[test]
    fn missing_pages_report_the_stable_not_found_code() {
        let temp = tempfile::tempdir().unwrap();
        let metadata = temp.path().join("metadata");
        let folder = temp.path().join("space");
        std::fs::create_dir_all(&folder).unwrap();
        let engine = LocalEngine::open(&metadata).unwrap();
        let space = engine.add_space("Space", "space", &folder).unwrap();
        assert_eq!(
            engine.get_page(&space.slug, "missing").unwrap_err(),
            NOT_FOUND_ERROR
        );
    }

    #[cfg(windows)]
    #[test]
    fn windows_drive_and_unc_paths_cannot_be_used_as_relative_content_paths() {
        let temp = tempfile::tempdir().unwrap();
        for path in [
            r"C:\outside.md",
            r"C:outside.md",
            r"\\server\share\outside.md",
            r"..\outside.md",
            r"\outside.md",
        ] {
            assert!(super::ui_path(temp.path(), path).is_err(), "{path}");
            assert!(super::safe_repo_path(path).is_err(), "{path}");
        }
        assert_eq!(
            super::normalize_path(std::path::Path::new(r"分类\中文 笔记.md")),
            "分类/中文 笔记.md"
        );
    }

    #[cfg(windows)]
    #[test]
    fn long_space_paths_report_a_clear_windows_limit() {
        let temp = tempfile::tempdir().unwrap();
        let mut folder = temp.path().to_path_buf();
        for index in 0..15 {
            folder = folder.join(format!("segment-{index:02}-padding"));
        }
        std::fs::create_dir_all(&folder).unwrap();
        assert!(
            folder.as_os_str().len() > 260,
            "the fixture must exceed MAX_PATH: {}",
            folder.display()
        );
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let error = engine
            .add_space("长路径", "long-path", &folder)
            .expect_err("libgit2 rejects paths past MAX_PATH on Windows");
        assert!(
            error.contains("too long") && error.contains("shorter path"),
            "the limit must be explained to the person: {error}"
        );
    }

    #[test]
    fn fresh_local_engine_waits_for_a_folder() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(temp.path()).unwrap();

        assert!(engine.list_spaces().unwrap().is_empty());
    }

    #[test]
    fn imported_space_reads_the_shared_cloud_link_file() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("shared-space");
        std::fs::create_dir_all(folder.join(".cowiki")).unwrap();
        let user_id = uuid::Uuid::new_v4();
        let space_id = uuid::Uuid::new_v4();
        std::fs::write(
            folder.join(".cowiki/cloud.json"),
            format!(
                "{{\n  \"server\": \"https://cloud.cowiki.app\",\n  \"spaceId\": \"{space_id}\",\n  \"gitUrl\": \"https://cloud.cowiki.app/git/{space_id}\",\n  \"userRef\": \"user/{user_id}\"\n}}\n"
            ),
        )
        .unwrap();
        engine
            .add_space("Shared Space", "shared-space", &folder)
            .unwrap();

        let link = engine.cloud_link("shared-space").unwrap().unwrap();

        assert_eq!(link.cloud_space_id, space_id.to_string());
        assert_eq!(link.base_url, "https://cloud.cowiki.app");
        assert_eq!(link.user_id, user_id.to_string());
    }

    #[test]
    fn desktop_cloud_link_writes_the_portable_link_file() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("desktop-space");
        std::fs::create_dir_all(&folder).unwrap();
        engine
            .add_space("Desktop Space", "desktop-space", &folder)
            .unwrap();
        let user_id = uuid::Uuid::new_v4();
        let space_id = uuid::Uuid::new_v4();
        let link = CloudLink {
            cloud_space_id: space_id.to_string(),
            base_url: "https://cloud.cowiki.app".into(),
            git_url: format!("https://cloud.cowiki.app/git/{space_id}"),
            user_id: user_id.to_string(),
        };

        engine.save_cloud_link("desktop-space", &link).unwrap();

        let payload: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(folder.join(".cowiki/cloud.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(payload["server"], "https://cloud.cowiki.app");
        assert_eq!(payload["spaceId"], space_id.to_string());
        assert_eq!(payload["userRef"], format!("user/{user_id}"));
        let exclude = std::fs::read_to_string(folder.join(".git/info/exclude")).unwrap();
        assert!(exclude.lines().any(|line| line == ".cowiki/cloud.json"));
    }

    #[test]
    fn new_space_uses_main_as_its_editable_branch() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("new-space");
        std::fs::create_dir_all(&folder).unwrap();

        engine.add_space("New Space", "new-space", &folder).unwrap();

        let repo = Repository::open(&folder).unwrap();
        assert_eq!(repo.head().unwrap().shorthand(), Some("main"));
    }

    #[test]
    fn clean_existing_branch_becomes_main_without_changing_existing_remotes() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("imported");
        std::fs::create_dir_all(&folder).unwrap();
        let mut options = git2::RepositoryInitOptions::new();
        options.initial_head("topic");
        let repo = Repository::init_opts(&folder, &options).unwrap();
        std::fs::write(
            folder.join("index.md"),
            "---\nokf_version: \"0.1\"\n---\n\n# Imported\n",
        )
        .unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(std::path::Path::new("index.md")).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let signature = git2::Signature::now("author", "author@example.com").unwrap();
        repo.commit(Some("HEAD"), &signature, &signature, "initial", &tree, &[])
            .unwrap();
        repo.remote("origin", "https://example.com/team/imported.git")
            .unwrap();
        drop(tree);
        drop(repo);

        engine.add_space("Imported", "imported", &folder).unwrap();

        let repo = Repository::open(&folder).unwrap();
        assert_eq!(repo.head().unwrap().shorthand(), Some("main"));
        assert!(repo.find_branch("topic", git2::BranchType::Local).is_ok());
        assert_eq!(
            repo.find_remote("origin").unwrap().url(),
            Some("https://example.com/team/imported.git")
        );
    }

    #[test]
    fn dirty_existing_non_main_branch_is_rejected_without_mutation() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("dirty-import");
        std::fs::create_dir_all(&folder).unwrap();
        let mut options = git2::RepositoryInitOptions::new();
        options.initial_head("topic");
        let repo = Repository::init_opts(&folder, &options).unwrap();
        std::fs::write(
            folder.join("index.md"),
            "---\nokf_version: \"0.1\"\n---\n\n# Imported\n",
        )
        .unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(std::path::Path::new("index.md")).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let signature = git2::Signature::now("author", "author@example.com").unwrap();
        let original = repo
            .commit(Some("HEAD"), &signature, &signature, "initial", &tree, &[])
            .unwrap();
        drop(tree);
        drop(repo);
        std::fs::write(folder.join("draft.md"), "# Unsaved\n").unwrap();

        let error = engine
            .add_space("Dirty", "dirty-import", &folder)
            .unwrap_err();
        assert!(error.contains("main"));
        let repo = Repository::open(&folder).unwrap();
        assert_eq!(repo.head().unwrap().shorthand(), Some("topic"));
        assert_eq!(repo.head().unwrap().target(), Some(original));
        assert!(repo.find_branch("main", git2::BranchType::Local).is_err());
        assert_eq!(
            std::fs::read_to_string(folder.join("draft.md")).unwrap(),
            "# Unsaved\n"
        );
    }

    #[test]
    fn cloned_engines_share_a_live_mutation_lock_that_releases_cleanly() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(temp.path()).unwrap();
        let held = engine.lock_mutations().unwrap();
        let contender = engine.clone();
        let barrier = Arc::new(Barrier::new(2));
        let worker_barrier = barrier.clone();
        let (acquired_tx, acquired_rx) = mpsc::channel();
        let worker = std::thread::spawn(move || {
            worker_barrier.wait();
            let _guard = contender.lock_mutations().unwrap();
            acquired_tx.send(()).unwrap();
        });

        barrier.wait();
        assert!(acquired_rx.recv_timeout(Duration::from_millis(50)).is_err());
        drop(held);
        acquired_rx.recv_timeout(Duration::from_secs(1)).unwrap();
        worker.join().unwrap();
    }

    #[test]
    fn startup_isolates_a_registered_dirty_legacy_space_without_mutating_it() {
        let temp = tempfile::tempdir().unwrap();
        let metadata = temp.path().join("metadata");
        let folder = temp.path().join("legacy");
        std::fs::create_dir_all(&folder).unwrap();
        let engine = LocalEngine::open(&metadata).unwrap();
        let space = engine.add_space("Legacy", "legacy", &folder).unwrap();
        std::fs::write(
            folder.join("dirty.md"),
            "# Dirty legacy page\n\nSearchable startup evidence.\n",
        )
        .unwrap();
        let healthy_folder = temp.path().join("healthy");
        std::fs::create_dir_all(&healthy_folder).unwrap();
        let healthy = engine
            .add_space("Healthy", "healthy", &healthy_folder)
            .unwrap();
        engine
            .write_page(
                &healthy.slug,
                "ready",
                "---\ntype: Note\n---\n\nHealthy startup evidence.\n",
            )
            .unwrap();
        drop(engine);

        let repo = git2::Repository::open(&folder).unwrap();
        let head_before = repo.head().unwrap().target().unwrap();
        let bytes_before = std::fs::read(folder.join("dirty.md")).unwrap();
        let statuses_before = repo
            .statuses(None)
            .unwrap()
            .iter()
            .filter_map(|entry| {
                entry
                    .path()
                    .map(|path| (path.to_string(), entry.status().bits()))
            })
            .collect::<Vec<_>>();
        drop(repo);

        let reopened =
            LocalEngine::open(&metadata).expect("one dirty Space must not abort startup");
        let spaces = reopened.list_spaces().unwrap();
        assert_eq!(spaces.len(), 2);
        assert!(spaces.contains(&space));
        assert!(spaces.contains(&healthy));
        let hits = reopened
            .search_pages(&space.slug, "startup evidence", 10)
            .unwrap();
        assert!(hits.iter().any(|hit| hit.path == "dirty.md"));
        assert!(reopened
            .search_pages(&healthy.slug, "healthy startup", 10)
            .unwrap()
            .iter()
            .any(|hit| hit.path == "ready.md"));

        let repo = git2::Repository::open(&folder).unwrap();
        assert_eq!(repo.head().unwrap().target().unwrap(), head_before);
        assert_eq!(
            std::fs::read(folder.join("dirty.md")).unwrap(),
            bytes_before
        );
        let statuses_after = repo
            .statuses(None)
            .unwrap()
            .iter()
            .filter_map(|entry| {
                entry
                    .path()
                    .map(|path| (path.to_string(), entry.status().bits()))
            })
            .collect::<Vec<_>>();
        assert_eq!(statuses_after, statuses_before);
    }

    #[test]
    fn reopening_does_not_rebuild_a_healthy_search_index() {
        let temp = tempfile::tempdir().unwrap();
        let metadata = temp.path().join("metadata");
        let folder = temp.path().join("knowledge");
        std::fs::create_dir_all(&folder).unwrap();
        let engine = LocalEngine::open(&metadata).unwrap();
        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();
        engine
            .write_page(
                &space.slug,
                "stable",
                "---\ntype: Note\n---\n\nHealthy search evidence.\n",
            )
            .unwrap();
        drop(engine);

        let database = rusqlite::Connection::open(metadata.join("local.db")).unwrap();
        database
            .execute_batch(
                "CREATE TABLE index_deletions (path TEXT NOT NULL);
                 CREATE TRIGGER audit_index_deletions
                 AFTER DELETE ON indexed_pages BEGIN
                     INSERT INTO index_deletions(path) VALUES (old.path);
                 END;",
            )
            .unwrap();
        drop(database);

        let reopened = LocalEngine::open(&metadata).unwrap();
        let database = reopened.db.lock().unwrap();
        let deletions = database
            .query_row("SELECT COUNT(*) FROM index_deletions", [], |row| {
                row.get::<_, usize>(0)
            })
            .unwrap();
        drop(database);

        assert_eq!(deletions, 0, "startup must not rebuild an unchanged index");
        assert_eq!(
            reopened
                .search_pages(&space.slug, "healthy search", 10)
                .unwrap()[0]
                .path,
            "stable.md"
        );
    }

    #[test]
    fn search_lazily_repairs_missing_full_text_index_state() {
        let temp = tempfile::tempdir().unwrap();
        let metadata = temp.path().join("metadata");
        let folder = temp.path().join("knowledge");
        std::fs::create_dir_all(&folder).unwrap();
        let engine = LocalEngine::open(&metadata).unwrap();
        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();
        engine
            .write_page(
                &space.slug,
                "repairable",
                "---\ntype: Note\n---\n\nDisposable index evidence.\n",
            )
            .unwrap();
        assert_eq!(
            engine
                .search_pages(&space.slug, "disposable index", 10)
                .unwrap()
                .len(),
            1
        );
        let expected_page_count = engine.indexed_page_count(&space.slug).unwrap();
        drop(engine);

        let database = rusqlite::Connection::open(metadata.join("local.db")).unwrap();
        database
            .execute_batch("DROP TABLE indexed_pages_fts;")
            .unwrap();
        drop(database);

        let reopened = LocalEngine::open(&metadata).unwrap();
        assert_eq!(
            reopened.indexed_page_count(&space.slug).unwrap(),
            expected_page_count
        );
        let hits = reopened
            .search_pages(&space.slug, "disposable index", 10)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "repairable.md");
    }

    #[test]
    fn search_lazily_repairs_corrupt_full_text_index_state() {
        let temp = tempfile::tempdir().unwrap();
        let metadata = temp.path().join("metadata");
        let folder = temp.path().join("knowledge");
        std::fs::create_dir_all(&folder).unwrap();
        let engine = LocalEngine::open(&metadata).unwrap();
        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();
        engine
            .write_page(
                &space.slug,
                "recoverable",
                "---\ntype: Note\n---\n\nCorrupt cache evidence.\n",
            )
            .unwrap();
        drop(engine);

        let database = rusqlite::Connection::open(metadata.join("local.db")).unwrap();
        database
            .execute(
                "INSERT INTO indexed_pages_fts(indexed_pages_fts) VALUES ('delete-all')",
                [],
            )
            .unwrap();
        drop(database);

        let reopened = LocalEngine::open(&metadata).unwrap();
        let indexed_rows = reopened
            .db
            .lock()
            .unwrap()
            .query_row("SELECT COUNT(*) FROM indexed_pages", [], |row| {
                row.get::<_, usize>(0)
            })
            .unwrap();
        assert!(
            indexed_rows > 0,
            "startup must defer the full-text integrity scan until index access"
        );
        let hits = reopened
            .search_pages(&space.slug, "corrupt cache", 10)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "recoverable.md");
    }

    #[test]
    fn backlinks_lazily_repair_corrupt_link_index_state() {
        let temp = tempfile::tempdir().unwrap();
        let metadata = temp.path().join("metadata");
        let folder = temp.path().join("knowledge");
        std::fs::create_dir_all(&folder).unwrap();
        let engine = LocalEngine::open(&metadata).unwrap();
        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();
        engine
            .write_page(&space.slug, "target", "---\ntype: Note\n---\n\nTarget.\n")
            .unwrap();
        engine
            .write_page(
                &space.slug,
                "source",
                "---\ntype: Note\n---\n\nSee [[target]].\n",
            )
            .unwrap();
        assert_eq!(
            engine
                .list_backlinks(&space.slug, "target.md")
                .unwrap()
                .len(),
            1
        );
        drop(engine);

        let database = rusqlite::Connection::open(metadata.join("local.db")).unwrap();
        database.execute("DELETE FROM page_links", []).unwrap();
        drop(database);

        let reopened = LocalEngine::open(&metadata).unwrap();
        let links = reopened.list_backlinks(&space.slug, "target.md").unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].path, "source.md");
    }

    #[test]
    fn broken_links_lazily_repair_deleted_link_index_state() {
        let temp = tempfile::tempdir().unwrap();
        let metadata = temp.path().join("metadata");
        let folder = temp.path().join("knowledge");
        std::fs::create_dir_all(&folder).unwrap();
        let engine = LocalEngine::open(&metadata).unwrap();
        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();
        engine
            .write_page(
                &space.slug,
                "source",
                "---\ntype: Note\n---\n\nSee [missing](missing.md).\n",
            )
            .unwrap();
        assert_eq!(engine.list_broken_links(&space.slug).unwrap().len(), 1);
        drop(engine);

        let database = rusqlite::Connection::open(metadata.join("local.db")).unwrap();
        database.execute("DELETE FROM page_links", []).unwrap();
        drop(database);

        let reopened = LocalEngine::open(&metadata).unwrap();
        let broken = reopened.list_broken_links(&space.slug).unwrap();
        assert_eq!(broken.len(), 1);
        assert_eq!(broken[0].source_path, "source.md");
        assert_eq!(broken[0].target, "missing.md");
    }

    #[test]
    fn local_page_methods_use_full_concept_ids_without_a_directory_selector() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(temp.path()).unwrap();
        let folder = temp.path().join("Full Concept IDs");
        std::fs::create_dir(&folder).unwrap();
        let space = engine
            .add_space("Full Concept IDs", "full-concept-ids", &folder)
            .unwrap();

        engine
            .write_page(
                &space.slug,
                "notes/first",
                "---\ntype: Note\n---\n\nLocal draft",
            )
            .unwrap();

        assert_eq!(engine.list_pages(&space.slug).unwrap().len(), 1);
        assert_eq!(
            engine
                .get_page(&space.slug, "notes/first")
                .unwrap()
                .meta
                .path,
            "notes/first.md"
        );
    }

    #[test]
    fn save_stays_uncommitted_until_submit() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(temp.path()).unwrap();
        let folder = temp.path().join("Research Notes");
        std::fs::create_dir(&folder).unwrap();
        let space = engine
            .add_space("Research Notes", "research-notes", &folder)
            .unwrap();
        assert_eq!(space.local_path, folder.canonicalize().unwrap());
        let initial_commits = engine.commit_count(&space.slug).unwrap();

        engine
            .write_page(
                &space.slug,
                "notes/first",
                "---\ntitle: \"First\"\n---\n\nLocal draft",
            )
            .unwrap();

        assert_eq!(engine.commit_count(&space.slug).unwrap(), initial_commits);
        assert!(engine.has_uncommitted_changes(&space.slug).unwrap());

        let result = engine
            .submit(&space.slug, &["notes/first.md".to_string()])
            .unwrap();
        assert!(result.committed);
        assert_eq!(
            engine.commit_count(&space.slug).unwrap(),
            initial_commits + 1
        );
        assert!(!engine.has_uncommitted_changes(&space.slug).unwrap());

        engine
            .rename_path(&space.slug, "notes/first.md", "notes/renamed.md")
            .unwrap();
        engine
            .submit(&space.slug, &["notes/renamed.md".to_string()])
            .unwrap();
        let repo = git2::Repository::open(&folder).unwrap();
        let tree = repo.head().unwrap().peel_to_tree().unwrap();
        assert!(tree
            .get_path(std::path::Path::new("notes/first.md"))
            .is_err());
        assert!(tree
            .get_path(std::path::Path::new("notes/renamed.md"))
            .is_ok());
        drop(tree);
        drop(repo);

        engine.delete_path(&space.slug, "notes/renamed.md").unwrap();
        engine.submit(&space.slug, &[]).unwrap();
        let repo = git2::Repository::open(&folder).unwrap();
        let tree = repo.head().unwrap().peel_to_tree().unwrap();
        assert!(tree
            .get_path(std::path::Path::new("notes/renamed.md"))
            .is_err());
        assert!(!engine.has_uncommitted_changes(&space.slug).unwrap());
    }

    #[test]
    fn checkpoint_snapshots_the_current_draft_without_moving_head() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        let repo = git2::Repository::open(&folder).unwrap();
        let head_before = repo.head().unwrap().target().unwrap();
        let branch_before = repo.head().unwrap().name().unwrap().to_string();
        drop(repo);

        engine
            .write_page(&space.slug, "draft", "# Draft\n\nFirst checkpoint\n")
            .unwrap();
        let saved_draft = engine.history(&space.slug).unwrap();
        assert_eq!(saved_draft.current_draft.changed_files, 2);
        assert!(saved_draft.checkpoints.is_empty());
        let index_before = std::fs::read(folder.join(".git/index")).unwrap();
        let checkpoint = engine
            .create_checkpoint(&space.slug, Some("Checkpoint 2026-07-15 23:45"))
            .unwrap();

        let repo = git2::Repository::open(&folder).unwrap();
        assert_eq!(repo.head().unwrap().target().unwrap(), head_before);
        assert_eq!(repo.head().unwrap().name().unwrap(), branch_before);
        assert_eq!(
            std::fs::read(folder.join(".git/index")).unwrap(),
            index_before
        );
        assert!(engine.has_uncommitted_changes(&space.slug).unwrap());
        let snapshot = repo
            .find_commit(git2::Oid::from_str(&checkpoint.id).unwrap())
            .unwrap()
            .tree()
            .unwrap();
        let blob = repo
            .find_blob(
                snapshot
                    .get_path(std::path::Path::new("draft.md"))
                    .unwrap()
                    .id(),
            )
            .unwrap();
        assert!(std::str::from_utf8(blob.content())
            .unwrap()
            .contains("First checkpoint"));
        assert_eq!(checkpoint.name, "Checkpoint 2026-07-15 23:45");

        let history = engine.history(&space.slug).unwrap();
        assert_eq!(history.current_draft.changed_files, 0);
        assert_eq!(history.checkpoints, vec![checkpoint]);
        assert_eq!(
            std::fs::read(folder.join(".git/index")).unwrap(),
            index_before
        );
        assert!(repo
            .find_reference(&format!(
                "refs/cowiki/checkpoints/{}",
                history.checkpoints[0].id
            ))
            .is_ok());
    }

    #[test]
    fn later_checkpoints_capture_the_exact_draft_and_list_newest_first() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();

        engine
            .write_page(&space.slug, "temporary", "# Temporary\n")
            .unwrap();
        let first = engine
            .create_checkpoint(&space.slug, Some("First checkpoint"))
            .unwrap();
        engine.delete_path(&space.slug, "temporary.md").unwrap();
        assert_eq!(
            engine
                .history(&space.slug)
                .unwrap()
                .current_draft
                .changed_files,
            2
        );
        let second = engine
            .create_checkpoint(&space.slug, Some("Second checkpoint"))
            .unwrap();

        let history = engine.history(&space.slug).unwrap();
        assert_eq!(
            history
                .checkpoints
                .iter()
                .map(|checkpoint| checkpoint.name.as_str())
                .collect::<Vec<_>>(),
            vec!["Second checkpoint", "First checkpoint"]
        );
        assert_eq!(history.current_draft.changed_files, 0);

        let repo = git2::Repository::open(&folder).unwrap();
        let first_commit = repo
            .find_commit(git2::Oid::from_str(&first.id).unwrap())
            .unwrap();
        let second_commit = repo
            .find_commit(git2::Oid::from_str(&second.id).unwrap())
            .unwrap();
        assert_eq!(second_commit.parent_id(0).unwrap(), first_commit.id());
        assert!(first_commit
            .tree()
            .unwrap()
            .get_path(std::path::Path::new("temporary.md"))
            .is_ok());
        assert!(second_commit
            .tree()
            .unwrap()
            .get_path(std::path::Path::new("temporary.md"))
            .is_err());
    }

    #[test]
    fn draft_changes_are_measured_from_the_latest_checkpoint() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        engine
            .write_page(&space.slug, "draft", "# Draft\n\nFirst version\n")
            .unwrap();

        engine
            .create_checkpoint(&space.slug, Some("First checkpoint"))
            .unwrap();
        assert_eq!(
            engine
                .history(&space.slug)
                .unwrap()
                .current_draft
                .changed_files,
            0
        );

        std::fs::write(folder.join("draft.md"), "# Draft\n\nSecond version\n").unwrap();
        assert_eq!(
            engine
                .history(&space.slug)
                .unwrap()
                .current_draft
                .changed_files,
            1
        );

        engine
            .create_checkpoint(&space.slug, Some("Second checkpoint"))
            .unwrap();
        let history = engine.history(&space.slug).unwrap();
        assert_eq!(history.current_draft.changed_files, 0);
        assert_eq!(history.checkpoints.len(), 2);
    }

    #[test]
    fn imports_previously_opened_legacy_repositories_once() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let legacy = temp.path().join("cowiki");
        let repo = legacy.join("personal-device").join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git2::Repository::init(&repo).unwrap();

        assert_eq!(engine.import_legacy_spaces(&legacy).unwrap(), 1);
        assert_eq!(engine.import_legacy_spaces(&legacy).unwrap(), 0);
        let spaces = engine.list_spaces().unwrap();
        assert_eq!(spaces.len(), 1);
        assert_eq!(spaces[0].name, "My Space");
        assert_eq!(spaces[0].local_path, repo.canonicalize().unwrap());
    }

    #[test]
    fn legacy_discovery_skips_a_dirty_repo_and_imports_a_healthy_repo_without_mutation() {
        fn commit_legacy_page(folder: &std::path::Path, content: &str) -> git2::Repository {
            std::fs::create_dir_all(folder).unwrap();
            std::fs::write(folder.join("legacy.md"), content).unwrap();
            let repo = git2::Repository::init(folder).unwrap();
            let mut index = repo.index().unwrap();
            index.add_path(std::path::Path::new("legacy.md")).unwrap();
            index.write().unwrap();
            let tree_id = index.write_tree().unwrap();
            let tree = repo.find_tree(tree_id).unwrap();
            let signature = git2::Signature::now("legacy", "legacy@example.com").unwrap();
            repo.commit(Some("HEAD"), &signature, &signature, "legacy", &tree, &[])
                .unwrap();
            drop(tree);
            repo
        }

        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let legacy = temp.path().join("cowiki");
        let dirty_folder = legacy.join("dirty-device").join("repo");
        let dirty_repo = commit_legacy_page(&dirty_folder, "# Committed\n");
        std::fs::write(dirty_folder.join("legacy.md"), "# Unsaved local draft\n").unwrap();
        let dirty_head_before = dirty_repo.head().unwrap().target().unwrap();
        let dirty_bytes_before = std::fs::read(dirty_folder.join("legacy.md")).unwrap();
        let dirty_index_before = std::fs::read(dirty_repo.path().join("index")).unwrap();
        let dirty_status_before = dirty_repo
            .statuses(None)
            .unwrap()
            .iter()
            .filter_map(|entry| {
                entry
                    .path()
                    .map(|path| (path.to_string(), entry.status().bits()))
            })
            .collect::<Vec<_>>();
        drop(dirty_repo);

        let healthy_folder = legacy.join("healthy-device").join("repo");
        drop(commit_legacy_page(
            &healthy_folder,
            "# Healthy legacy page\n\nImport evidence.\n",
        ));

        assert_eq!(engine.import_legacy_spaces(&legacy).unwrap(), 1);
        let spaces = engine.list_spaces().unwrap();
        assert_eq!(spaces.len(), 1);
        assert_eq!(spaces[0].slug, "healthy-device");
        assert_eq!(spaces[0].local_path, healthy_folder.canonicalize().unwrap());
        assert!(engine
            .search_pages("healthy-device", "import evidence", 10)
            .unwrap()
            .iter()
            .any(|hit| hit.path == "legacy.md"));

        let dirty_repo = git2::Repository::open(&dirty_folder).unwrap();
        assert_eq!(
            dirty_repo.head().unwrap().target().unwrap(),
            dirty_head_before
        );
        assert_eq!(
            std::fs::read(dirty_folder.join("legacy.md")).unwrap(),
            dirty_bytes_before
        );
        assert_eq!(
            std::fs::read(dirty_repo.path().join("index")).unwrap(),
            dirty_index_before
        );
        let dirty_status_after = dirty_repo
            .statuses(None)
            .unwrap()
            .iter()
            .filter_map(|entry| {
                entry
                    .path()
                    .map(|path| (path.to_string(), entry.status().bits()))
            })
            .collect::<Vec<_>>();
        assert_eq!(dirty_status_after, dirty_status_before);
        assert!(!dirty_folder.join("index.md").exists());
    }

    #[test]
    fn local_file_operations_stay_inside_the_registered_space() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();

        engine.create_folder(&space.slug, "Projects", None).unwrap();
        engine
            .write_page(&space.slug, "Projects/brief", "# Brief\n")
            .unwrap();
        engine
            .rename_path(&space.slug, "Projects/brief.md", "Projects/plan.md")
            .unwrap();
        assert!(folder.join("Projects/plan.md").is_file());
        assert!(!folder.join("Projects/brief.md").exists());
        assert!(engine
            .rename_path(&space.slug, "Projects/plan.md", "Projects/log.md")
            .is_err());
        assert!(engine
            .rename_path(&space.slug, "Projects/plan.md", "Projects/index.md")
            .is_err());

        engine.delete_path(&space.slug, "Projects").unwrap();
        assert!(!folder.join("Projects").exists());
        assert!(engine
            .create_folder(&space.slug, "../escape", Some("wiki"))
            .is_err());
        assert!(engine.delete_path(&space.slug, "../outside").is_err());
    }

    #[test]
    fn okf_space_lists_arbitrary_root_hierarchy_and_hides_reserved_documents() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("knowledge");
        std::fs::create_dir_all(folder.join("research")).unwrap();
        std::fs::create_dir_all(folder.join("wiki")).unwrap();
        std::fs::create_dir_all(folder.join("entities")).unwrap();
        std::fs::write(
            folder.join("index.md"),
            "---\nokf_version: \"0.1\"\n---\n\n# Knowledge\n",
        )
        .unwrap();
        std::fs::write(
            folder.join("log.md"),
            "# Directory Update Log\n\n## 2026-07-14\n* Imported.\n",
        )
        .unwrap();
        std::fs::write(folder.join("research/index.md"), "# Research Library\n").unwrap();
        std::fs::write(
            folder.join("research/paper.md"),
            "---\ntype: Note\ntitle: Paper\n---\n",
        )
        .unwrap();
        std::fs::write(folder.join("wiki/legacy.md"), "---\ntype: Note\n---\n").unwrap();
        std::fs::write(
            folder.join("entities/person.md"),
            "---\ntype: Person\n---\n",
        )
        .unwrap();
        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();

        let sections = engine.list_pages(&space.slug).unwrap();
        let children = &sections;
        assert!(children.iter().any(|item| item.kind == "folder"
            && item.slug == "research"
            && item.title == "Research Library"));
        assert!(children
            .iter()
            .any(|item| item.kind == "folder" && item.slug == "wiki"));
        assert!(children
            .iter()
            .any(|item| item.kind == "folder" && item.slug == "entities"));
        assert!(!children
            .iter()
            .any(|item| matches!(item.slug.as_str(), "index" | "log")));
    }

    #[test]
    fn okf_reserves_index_and_log_and_folder_creation_writes_an_index() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("knowledge");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();

        let root_index = std::fs::read_to_string(folder.join("index.md")).unwrap();
        assert!(root_index.contains("okf_version"));
        assert!(engine
            .write_page(&space.slug, "index", "# Not a concept")
            .is_err());
        assert!(engine
            .write_page(&space.slug, "log", "# Not a concept")
            .is_err());

        engine.create_folder(&space.slug, "Projects", None).unwrap();
        let folder_index = std::fs::read_to_string(folder.join("Projects/index.md")).unwrap();
        assert!(folder_index.starts_with("# Projects\n"));
        assert!(folder_index.contains("cowiki:generated-index"));
    }

    #[test]
    fn opening_a_space_normalizes_only_invalid_okf_documents_losslessly() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("knowledge");
        std::fs::create_dir_all(folder.join("research")).unwrap();
        let conforming = "---\ntype: Custom\nunknown: keep-me\n---\n\nExact bytes.\n";
        std::fs::write(folder.join("stable.md"), conforming).unwrap();
        std::fs::write(folder.join("draft.md"), "# Draft without frontmatter\n").unwrap();
        std::fs::write(
            folder.join("research/index.md"),
            "---\ntitle: Research Library\nsummary: Curated.\n---\n",
        )
        .unwrap();
        std::fs::write(folder.join("log.md"), "Legacy log without OKF groups.\n").unwrap();

        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();
        assert_eq!(
            std::fs::read_to_string(folder.join("stable.md")).unwrap(),
            conforming
        );
        let draft = std::fs::read_to_string(folder.join("draft.md")).unwrap();
        assert!(draft.contains("type: Note"));
        assert!(draft.contains("# Draft without frontmatter"));
        let nested = std::fs::read_to_string(folder.join("research/index.md")).unwrap();
        assert!(!nested.starts_with("---"));
        assert!(nested.contains("# Research Library"));
        assert!(nested.contains("Curated."));
        let log = std::fs::read_to_string(folder.join("log.md")).unwrap();
        assert!(log.starts_with("# Directory Update Log"));
        assert!(folder.join(".cowiki/legacy/log.md.legacy").is_file());

        let before = std::fs::read_to_string(folder.join("index.md")).unwrap();
        engine.rebuild_search_index(&space.slug).unwrap();
        crate::okf::ensure_bundle(&folder).unwrap();
        assert_eq!(
            std::fs::read_to_string(folder.join("index.md")).unwrap(),
            before
        );
    }

    #[test]
    fn legacy_sources_move_to_the_controlled_okf_namespace_and_remain_reviewable() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("knowledge");
        std::fs::create_dir_all(folder.join("sources/nested")).unwrap();
        std::fs::write(folder.join("sources/.gitkeep"), "").unwrap();
        std::fs::write(folder.join("sources/raw.md"), "Legacy source body.\n").unwrap();
        std::fs::write(
            folder.join("sources/nested/index.md"),
            "Legacy reserved source body.\n",
        )
        .unwrap();
        std::fs::write(folder.join("sources/nested/report.pdf"), [0xff, 0x00, 0xfe]).unwrap();
        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();

        assert!(!folder.join("sources").exists());
        let source = std::fs::read_to_string(folder.join(".cowiki/sources/raw.md")).unwrap();
        assert!(source.contains("type: Source"));
        assert!(source.contains("Legacy source body."));
        let migrated = engine.list_sources(&space.slug).unwrap();
        assert_eq!(migrated.len(), 3);
        assert!(!migrated.iter().any(|item| {
            engine
                .get_source(&space.slug, &item.filename)
                .is_ok_and(|source| source.content.contains("title: .gitkeep"))
        }));
        let migrated_bodies = migrated
            .iter()
            .map(|item| {
                engine
                    .get_source(&space.slug, &item.filename)
                    .unwrap()
                    .content
            })
            .collect::<Vec<_>>();
        assert!(migrated_bodies
            .iter()
            .any(|body| body.contains("title: nested/index.md")));
        assert!(migrated_bodies
            .iter()
            .any(|body| body.contains("title: nested/report.pdf")
                && body.contains("original non-UTF-8 Source bytes")));
        assert_eq!(
            std::fs::read(folder.join(".cowiki/legacy/source-binaries/nested/report.md.legacy"))
                .unwrap(),
            [0xff, 0x00, 0xfe]
        );
        let diffs = engine.working_diff(&space.slug).unwrap();
        assert!(diffs
            .iter()
            .any(|diff| diff.path == ".cowiki/sources/raw.md"));
    }

    #[test]
    fn clean_existing_git_space_gets_one_explicit_idempotent_migration_commit() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("knowledge");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("legacy.md"), "# Legacy\n").unwrap();
        let repo = git2::Repository::init(&folder).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(std::path::Path::new("legacy.md")).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let signature = git2::Signature::now("legacy", "legacy@example.com").unwrap();
        repo.commit(Some("HEAD"), &signature, &signature, "legacy", &tree, &[])
            .unwrap();
        drop(tree);
        drop(repo);

        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();
        assert_eq!(engine.commit_count(&space.slug).unwrap(), 2);
        assert!(!engine.has_uncommitted_changes(&space.slug).unwrap());
        assert!(folder.join("index.md").is_file());

        crate::okf::ensure_bundle(&folder).unwrap();
        assert!(!engine.has_uncommitted_changes(&space.slug).unwrap());
        assert_eq!(engine.commit_count(&space.slug).unwrap(), 2);
    }

    #[test]
    fn dirty_existing_git_space_is_not_partially_migrated() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("knowledge");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("legacy.md"), "# Committed\n").unwrap();
        let repo = git2::Repository::init(&folder).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(std::path::Path::new("legacy.md")).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let signature = git2::Signature::now("legacy", "legacy@example.com").unwrap();
        repo.commit(Some("HEAD"), &signature, &signature, "legacy", &tree, &[])
            .unwrap();
        drop(tree);
        drop(repo);
        std::fs::write(folder.join("legacy.md"), "# Unsaved local draft\n").unwrap();

        let error = engine
            .add_space("Knowledge", "knowledge", &folder)
            .unwrap_err();
        assert!(error.contains("uncommitted"));
        assert!(!folder.join("index.md").exists());
        assert_eq!(
            std::fs::read_to_string(folder.join("legacy.md")).unwrap(),
            "# Unsaved local draft\n"
        );
    }

    #[test]
    fn dirty_conforming_bundles_open_without_optional_indexes_or_version() {
        fn commit_all(folder: &std::path::Path, paths: &[&str]) {
            let mut options = git2::RepositoryInitOptions::new();
            options.initial_head("main");
            let repo = git2::Repository::init_opts(folder, &options).unwrap();
            let mut index = repo.index().unwrap();
            for path in paths {
                index.add_path(std::path::Path::new(path)).unwrap();
            }
            index.write().unwrap();
            let tree_id = index.write_tree().unwrap();
            let tree = repo.find_tree(tree_id).unwrap();
            let signature = git2::Signature::now("author", "author@example.com").unwrap();
            repo.commit(Some("HEAD"), &signature, &signature, "initial", &tree, &[])
                .unwrap();
        }

        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let missing = temp.path().join("missing-index");
        std::fs::create_dir_all(&missing).unwrap();
        std::fs::write(
            missing.join("note.md"),
            "---\ntype: Note\n---\n\nCommitted.\n",
        )
        .unwrap();
        commit_all(&missing, &["note.md"]);
        std::fs::write(missing.join("note.md"), "---\ntype: Note\n---\n\nDirty.\n").unwrap();
        let first = engine.add_space("Missing", "missing", &missing).unwrap();
        assert!(!missing.join("index.md").exists());
        assert!(engine.has_uncommitted_changes(&first.slug).unwrap());

        let versionless = temp.path().join("versionless");
        std::fs::create_dir_all(&versionless).unwrap();
        let versionless_index = "# Versionless root\n";
        std::fs::write(versionless.join("index.md"), versionless_index).unwrap();
        std::fs::write(
            versionless.join("note.md"),
            "---\ntype: Note\n---\n\nCommitted.\n",
        )
        .unwrap();
        commit_all(&versionless, &["index.md", "note.md"]);
        std::fs::write(
            versionless.join("note.md"),
            "---\ntype: Note\n---\n\nDirty.\n",
        )
        .unwrap();
        let second = engine
            .add_space("Versionless", "versionless", &versionless)
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(versionless.join("index.md")).unwrap(),
            versionless_index
        );
        assert!(engine.has_uncommitted_changes(&second.slug).unwrap());
    }

    #[test]
    fn failed_clean_migration_restores_head_worktree_and_index() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("knowledge");
        std::fs::create_dir_all(&folder).unwrap();
        let malformed = "---\nokf_version: \"0.1\"\n---\n\n# Knowledge\n\n<!-- cowiki:generated-index:start -->\n";
        std::fs::write(folder.join("index.md"), malformed).unwrap();
        std::fs::write(
            folder.join("stable.md"),
            "---\ntype: Note\ntitle: Stable\n---\n",
        )
        .unwrap();
        std::fs::write(folder.join(".gitignore"), "sources/\n").unwrap();
        std::fs::create_dir_all(folder.join("sources")).unwrap();
        std::fs::write(folder.join("sources/raw.md"), [0xff, 0x00, 0xfe]).unwrap();
        let repo = git2::Repository::init(&folder).unwrap();
        repo.config()
            .unwrap()
            .set_bool("core.autocrlf", true)
            .unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(std::path::Path::new(".gitignore")).unwrap();
        index.add_path(std::path::Path::new("index.md")).unwrap();
        index.add_path(std::path::Path::new("stable.md")).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let signature = git2::Signature::now("legacy", "legacy@example.com").unwrap();
        let head = repo
            .commit(Some("HEAD"), &signature, &signature, "legacy", &tree, &[])
            .unwrap();
        drop(tree);
        drop(repo);

        assert!(engine.add_space("Knowledge", "knowledge", &folder).is_err());
        let repo = git2::Repository::open(&folder).unwrap();
        assert_eq!(repo.head().unwrap().target().unwrap(), head);
        let statuses = repo.statuses(None).unwrap();
        assert!(statuses.iter().all(|status| status.status().is_ignored()));
        assert_eq!(
            std::fs::read_to_string(folder.join("index.md")).unwrap(),
            malformed
        );
        assert_eq!(
            std::fs::read(folder.join("sources/raw.md")).unwrap(),
            [0xff, 0x00, 0xfe]
        );
        assert!(!folder.join(".cowiki").exists());
    }

    #[test]
    fn failed_unborn_migration_restores_every_local_file_and_directory() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("knowledge");
        std::fs::create_dir_all(folder.join("sources/empty")).unwrap();
        std::fs::write(folder.join("sources/raw.md"), "Original source\n").unwrap();
        let malformed = "---\nokf_version: \"0.1\"\n---\n\n# Knowledge\n\n<!-- cowiki:generated-index:start -->\n";
        std::fs::write(folder.join("index.md"), malformed).unwrap();

        git2::Repository::init(&folder)
            .unwrap()
            .config()
            .unwrap()
            .set_bool("core.autocrlf", true)
            .unwrap();
        assert!(engine.add_space("Knowledge", "knowledge", &folder).is_err());
        assert_eq!(
            std::fs::read_to_string(folder.join("sources/raw.md")).unwrap(),
            "Original source\n"
        );
        assert!(folder.join("sources/empty").is_dir());
        assert!(!folder.join(".cowiki").exists());
        assert_eq!(
            std::fs::read_to_string(folder.join("index.md")).unwrap(),
            malformed
        );
        let repo = git2::Repository::open(&folder).unwrap();
        assert!(repo.head().is_err());
        assert!(repo
            .references_glob("refs/cowiki/migration-backup/*")
            .unwrap()
            .next()
            .is_none());
    }

    #[test]
    fn linked_git_worktree_can_be_migrated_without_indexing_its_git_file() {
        let temp = tempfile::tempdir().unwrap();
        let main = temp.path().join("main");
        let linked = temp.path().join("linked");
        std::fs::create_dir_all(&main).unwrap();
        std::fs::write(main.join("legacy.md"), "# Legacy\n").unwrap();
        let repo = git2::Repository::init(&main).unwrap();
        let mut index = repo.index().unwrap();
        index.add_path(std::path::Path::new("legacy.md")).unwrap();
        index.write().unwrap();
        let tree_id = index.write_tree().unwrap();
        let tree = repo.find_tree(tree_id).unwrap();
        let signature = git2::Signature::now("legacy", "legacy@example.com").unwrap();
        repo.commit(Some("HEAD"), &signature, &signature, "legacy", &tree, &[])
            .unwrap();
        drop(tree);
        repo.worktree("linked", &linked, None).unwrap();
        drop(repo);
        assert!(linked.join(".git").is_file());

        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let space = engine.add_space("Linked", "linked", &linked).unwrap();
        assert!(linked.join("index.md").is_file());
        assert_eq!(engine.commit_count(&space.slug).unwrap(), 2);
    }

    #[test]
    fn checked_save_never_overwrites_external_agent_edits() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        engine
            .write_page(&space.slug, "shared", "# Shared\n\nHuman base")
            .unwrap();

        std::fs::write(folder.join("shared.md"), "# Shared\n\nAgent result").unwrap();
        let error = engine
            .write_page_checked(
                &space.slug,
                "shared",
                "# Shared\n\nHuman newer edit",
                Some("# Shared\n\nHuman base"),
                false,
            )
            .unwrap_err();
        assert!(error.contains("changed outside CoWiki"));
        assert_eq!(
            std::fs::read_to_string(folder.join("shared.md")).unwrap(),
            "# Shared\n\nAgent result"
        );
    }

    #[test]
    fn create_only_page_write_refuses_to_replace_an_existing_page() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        engine
            .write_page(&space.slug, "same", "# Original")
            .unwrap();

        assert!(engine
            .write_page_checked(&space.slug, "same", "# Replacement", None, true)
            .is_err());
        let preserved = std::fs::read_to_string(folder.join("same.md")).unwrap();
        assert!(preserved.contains("# Original"));
        assert!(!preserved.contains("Replacement"));
    }

    #[test]
    fn working_diff_refreshes_an_external_draft_without_storing_ignored_attachments() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        let repo = Repository::open(&folder).unwrap();
        std::fs::write(repo.path().join("info/exclude"), "*.bin\n").unwrap();

        // Deterministic high-entropy bytes, like an already compressed attachment.
        let mut state = 42_u32;
        let mut attachment = Vec::new();
        for _ in 0..1_048_576 {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            attachment.extend_from_slice(&state.to_le_bytes());
        }
        std::fs::write(folder.join("recording.bin"), &attachment).unwrap();
        let blob = git2::Oid::hash_object(git2::ObjectType::Blob, &attachment).unwrap();
        let odb = repo.odb().unwrap();
        assert!(!odb.exists(blob));
        let draft = "---\ntype: Note\n---\n\n# External draft\n";
        std::fs::create_dir(folder.join("outside")).unwrap();
        std::fs::write(folder.join("outside/draft.md"), draft).unwrap();
        assert!(repo
            .status_should_ignore(std::path::Path::new("recording.bin"))
            .unwrap());
        let object_bytes = || -> u64 {
            walkdir::WalkDir::new(repo.path().join("objects"))
                .into_iter()
                .map(Result::unwrap)
                .filter(|entry| entry.file_type().is_file())
                .map(|entry| entry.metadata().unwrap().len())
                .sum()
        };
        let before = object_bytes();
        let mut displayed_ignored = false;
        for _ in 0..2 {
            let start = std::time::Instant::now();
            let diffs = engine.working_diff(&space.slug).unwrap();
            eprintln!(
                "review {:?}, object growth {} bytes, ignored blob {}",
                start.elapsed(),
                object_bytes() - before,
                odb.exists(blob)
            );
            assert!(diffs.iter().any(|diff| diff.path == "outside/draft.md"
                && diff.new_content.as_deref() == Some(draft)));
            assert!(diffs.iter().any(|diff| diff.path == "outside/index.md"
                && diff.new_content.as_deref().unwrap().contains("draft.md")));
            displayed_ignored |= diffs.iter().any(|diff| diff.path == "recording.bin");
        }
        assert!(
            !odb.exists(blob),
            "draft review wrote the ignored attachment into Git"
        );
        assert!(!displayed_ignored);
        assert_eq!(object_bytes(), before);
    }

    #[test]
    fn failed_review_index_refresh_preserves_existing_and_missing_listings() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        let root_index =
            "---\nokf_version: '0.1'\n---\n\n# Notes\n<!-- cowiki:generated-index:start -->\n";
        std::fs::write(folder.join("index.md"), root_index).unwrap();
        std::fs::create_dir_all(folder.join("existing/new")).unwrap();
        let existing = "# Existing listing with my edits\n";
        std::fs::write(folder.join("existing/index.md"), existing).unwrap();
        let draft = "---\ntype: Note\n---\n\nDraft.\n";
        std::fs::write(folder.join("existing/new/draft.md"), draft).unwrap();
        let index = std::fs::read(folder.join(".git/index")).unwrap();

        let error = engine.working_diff(&space.slug).unwrap_err();
        assert!(error.contains("no closing marker"));
        assert_eq!(
            std::fs::read_to_string(folder.join("index.md")).unwrap(),
            root_index
        );
        assert_eq!(
            std::fs::read_to_string(folder.join("existing/index.md")).unwrap(),
            existing
        );
        assert!(!folder.join("existing/new/index.md").exists());
        assert_eq!(
            std::fs::read_to_string(folder.join("existing/new/draft.md")).unwrap(),
            draft
        );
        assert_eq!(std::fs::read(folder.join(".git/index")).unwrap(), index);
    }

    #[test]
    fn review_of_a_legacy_draft_keeps_backup_files_out_of_the_diff() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        let repo = Repository::open(&folder).unwrap();
        std::fs::write(repo.path().join("info/exclude"), "private.bin\n").unwrap();
        std::fs::write(folder.join("private.bin"), [0xfe, 0xff]).unwrap();
        std::fs::write(folder.join("legacy.md"), "# Legacy\n").unwrap();

        let diffs = engine.working_diff(&space.slug).unwrap();
        assert!(diffs.iter().any(|diff| diff.path == "legacy.md"
            && diff.new_content.as_deref().unwrap().contains("type: Note")));
        assert!(!diffs.iter().any(|diff| diff.path == "private.bin"));
    }

    #[test]
    fn working_diff_exposes_local_changes_for_review() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        engine
            .write_page(&space.slug, "draft", "# Draft\n\nAgent proposal\n")
            .unwrap();

        let diffs = engine.working_diff(&space.slug).unwrap();
        let draft = diffs.iter().find(|diff| diff.path == "draft.md").unwrap();
        assert!(draft.old_content.is_none());
        assert!(draft
            .new_content
            .as_deref()
            .unwrap()
            .contains("Agent proposal"));
        assert!(draft.additions > 0);
        assert!(diffs.iter().any(|diff| diff.path == "index.md"));

        engine
            .submit(&space.slug, &["draft.md".to_string()])
            .unwrap();
        assert!(engine.working_diff(&space.slug).unwrap().is_empty());
    }

    #[test]
    fn background_agent_change_is_isolated_and_lists_its_diff() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        Repository::open(&folder)
            .unwrap()
            .config()
            .unwrap()
            .set_bool("core.autocrlf", true)
            .unwrap();
        let crlf = "---\r\ntype: Note\r\n---\r\n\r\nKeep CRLF.\r\n";
        std::fs::write(folder.join("crlf.md"), crlf).unwrap();
        engine
            .submit(&space.slug, &["crlf.md".to_string()])
            .unwrap();
        assert_eq!(
            std::fs::read_to_string(folder.join("crlf.md")).unwrap(),
            crlf
        );
        std::fs::write(folder.join("draft.md"), "# Draft at dispatch\n").unwrap();
        let index_before = std::fs::read(folder.join(".git/index")).unwrap();

        let change = engine.create_agent_change(&space.slug, "Codex").unwrap();
        let repo = Repository::open(&folder).unwrap();
        assert!(repo
            .find_reference(&format!("refs/heads/agent/{}", change.id))
            .is_ok());
        assert!(repo
            .find_reference(&format!("refs/heads/cowiki/agent/{}", change.id))
            .is_err());
        drop(repo);
        assert_eq!(
            std::fs::read(folder.join(".git/index")).unwrap(),
            index_before
        );
        assert_eq!(
            std::fs::read_to_string(change.worktree_path.join("draft.md")).unwrap(),
            "# Draft at dispatch\n"
        );
        assert_eq!(
            std::fs::read_to_string(change.worktree_path.join("crlf.md")).unwrap(),
            crlf
        );
        std::fs::write(
            change.worktree_path.join("agent.md"),
            "# Background result\n",
        )
        .unwrap();

        assert!(!folder.join("agent.md").exists());
        let changes = engine.list_agent_changes(&space.slug).unwrap();
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].id, change.id);
        assert_eq!(changes[0].status, "open");
        let diff = changes[0]
            .diffs
            .iter()
            .find(|diff| diff.path == "agent.md")
            .unwrap();
        assert!(diff.old_content.is_none());
        assert_eq!(diff.new_content.as_deref(), Some("# Background result\n"));
    }

    #[test]
    fn merged_agent_identity_and_commit_are_portable_page_provenance() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        let change = engine
            .create_agent_change_with_identity(&space.slug, "Organize interview", "Codex")
            .unwrap();
        std::fs::write(
            change.worktree_path.join("interview.md"),
            "---\ntype: Note\nsources:\n  - .cowiki/sources/interview.md\n---\n\n# Interview\n",
        )
        .unwrap();

        engine.merge_agent_change(&space.slug, &change.id).unwrap();
        engine.submit(&space.slug, &[]).unwrap();

        let page = engine.get_page(&space.slug, "interview").unwrap();
        let provenance = page.provenance.expect("page provenance");
        let commit = provenance.commit.expect("last page commit");
        assert_eq!(commit.oid.len(), 40);
        assert_eq!(commit.summary, "Update local Space");
        assert_eq!(provenance.agents.len(), 1);
        assert_eq!(provenance.agents[0].name, "Codex");
        assert_eq!(provenance.agents[0].change_id, change.id);
        assert_eq!(provenance.agents[0].task, "Organize interview");

        let repo = Repository::open(&folder).unwrap();
        let message = repo
            .head()
            .unwrap()
            .peel_to_commit()
            .unwrap()
            .message()
            .unwrap()
            .to_string();
        assert!(message.contains("CoWiki-Agent: Codex"));
        assert!(message.contains(&format!("CoWiki-Agent-Change: {}", change.id)));
        assert!(message.contains("CoWiki-Agent-Task: Organize interview"));
        drop(repo);

        let clone_path = temp.path().join("clone");
        Repository::clone(folder.to_str().unwrap(), &clone_path).unwrap();
        let clone_engine = LocalEngine::open(&temp.path().join("clone-metadata")).unwrap();
        let cloned_space = clone_engine
            .add_space("Cloned Notes", "cloned-notes", &clone_path)
            .unwrap();
        let cloned = clone_engine
            .get_page(&cloned_space.slug, "interview")
            .unwrap()
            .provenance
            .unwrap();
        assert_eq!(cloned.commit.unwrap().oid, commit.oid);
        assert_eq!(cloned.agents[0].name, "Codex");
        assert_eq!(cloned.agents[0].task, "Organize interview");
    }

    #[test]
    fn keeping_reviewed_agent_change_preserves_agent_provenance() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        let change = engine
            .create_agent_change_with_identity(&space.slug, "Compile notes", "Claude")
            .unwrap();
        std::fs::write(
            change.worktree_path.join("compiled.md"),
            "---\ntype: Note\n---\n\n# Compiled\n",
        )
        .unwrap();

        engine.merge_agent_change(&space.slug, &change.id).unwrap();
        let reviewed = engine.working_diff(&space.slug).unwrap();
        engine.keep_working_diff(&space.slug, &reviewed).unwrap();

        let provenance = engine
            .get_page(&space.slug, "compiled")
            .unwrap()
            .provenance
            .expect("page provenance");
        assert_eq!(provenance.agents.len(), 1);
        assert_eq!(provenance.agents[0].name, "Claude");
        assert_eq!(provenance.agents[0].change_id, change.id);
        assert_eq!(provenance.agents[0].task, "Compile notes");
    }

    #[test]
    fn binary_draft_and_agent_deltas_remain_visible_and_merge_raw_bytes() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        let baseline = [0_u8, 159, 146, 150];
        std::fs::write(folder.join("asset.bin"), baseline).unwrap();
        engine
            .submit(&space.slug, &["asset.bin".to_string()])
            .unwrap();

        let human_bytes = [0_u8, 255, 1, 2, 3];
        std::fs::write(folder.join("asset.bin"), human_bytes).unwrap();
        let draft = engine.working_diff(&space.slug).unwrap();
        let binary_draft = draft.iter().find(|diff| diff.path == "asset.bin").unwrap();
        assert!(binary_draft.is_binary);
        assert!(binary_draft.old_binary_hash.is_some());
        assert!(binary_draft.new_binary_hash.is_some());
        assert!(binary_draft.hunks[0].lines[0].text.contains("Binary file"));
        engine.keep_working_diff(&space.slug, &draft).unwrap();
        assert!(engine.working_diff(&space.slug).unwrap().is_empty());

        let change = engine.create_agent_change(&space.slug, "Codex").unwrap();
        let agent_bytes = [255_u8, 0, 42, 11];
        std::fs::write(change.worktree_path.join("asset.bin"), agent_bytes).unwrap();
        let added_bytes = [254_u8, 253, 0, 1];
        std::fs::write(change.worktree_path.join("new.bin"), added_bytes).unwrap();
        let listed = engine.list_agent_changes(&space.slug).unwrap();
        let modified = listed[0]
            .diffs
            .iter()
            .find(|diff| diff.path == "asset.bin")
            .unwrap();
        let added = listed[0]
            .diffs
            .iter()
            .find(|diff| diff.path == "new.bin")
            .unwrap();
        assert!(modified.is_binary);
        assert!(modified.old_binary_hash.is_some());
        assert!(modified.new_binary_hash.is_some());
        assert!(added.is_binary);
        assert!(added.old_binary_hash.is_none());
        assert!(added.new_binary_hash.is_some());

        let merged = engine.merge_agent_change(&space.slug, &change.id).unwrap();
        assert_eq!(merged.status, "merged");
        assert_eq!(
            std::fs::read(folder.join("asset.bin")).unwrap(),
            agent_bytes
        );
        assert_eq!(std::fs::read(folder.join("new.bin")).unwrap(), added_bytes);
    }

    #[cfg(unix)]
    #[test]
    fn ignored_symlink_parent_cannot_escape_draft_during_merge() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        let change = engine.create_agent_change(&space.slug, "Codex").unwrap();
        std::fs::create_dir_all(change.worktree_path.join("redirect")).unwrap();
        std::fs::write(
            change.worktree_path.join("redirect/escaped.md"),
            "# Must stay inside\n",
        )
        .unwrap();
        engine.list_agent_changes(&space.slug).unwrap();

        std::fs::write(folder.join(".git/info/exclude"), "redirect/\n").unwrap();
        symlink(&outside, folder.join("redirect")).unwrap();
        let error = engine
            .merge_agent_change(&space.slug, &change.id)
            .unwrap_err();
        assert!(error.to_lowercase().contains("symbolic link"));
        assert!(!outside.join("escaped.md").exists());
        assert!(folder.join("redirect").is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn ignored_symlink_target_cannot_be_replaced_during_merge() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        let outside = temp.path().join("outside.md");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(&outside, "# Outside\n").unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        let change = engine.create_agent_change(&space.slug, "Codex").unwrap();
        std::fs::write(change.worktree_path.join("escaped.md"), "# Agent result\n").unwrap();
        engine.list_agent_changes(&space.slug).unwrap();

        std::fs::write(folder.join(".git/info/exclude"), "escaped.md\n").unwrap();
        symlink(&outside, folder.join("escaped.md")).unwrap();
        let error = engine
            .merge_agent_change(&space.slug, &change.id)
            .unwrap_err();
        assert!(error.to_lowercase().contains("symbolic link"));
        assert_eq!(std::fs::read_to_string(outside).unwrap(), "# Outside\n");
    }

    #[cfg(unix)]
    #[test]
    fn managed_agent_worktree_rejects_symlink_replacement() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        let change = engine.create_agent_change(&space.slug, "Codex").unwrap();
        std::fs::remove_dir_all(&change.worktree_path).unwrap();
        symlink(&outside, &change.worktree_path).unwrap();

        let error = engine
            .agent_change_worktree(&space.slug, &change.id)
            .unwrap_err();
        assert!(error.to_lowercase().contains("symbolic link"));
    }

    #[test]
    fn clean_agent_merge_preserves_human_draft_and_head() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        std::fs::write(folder.join("human.md"), "# Human baseline\n").unwrap();
        std::fs::write(folder.join("agent.md"), "# Agent baseline\n").unwrap();
        engine.submit(&space.slug, &[]).unwrap();
        let change = engine.create_agent_change(&space.slug, "Codex").unwrap();
        let head_before = git2::Repository::open(&folder)
            .unwrap()
            .head()
            .unwrap()
            .target()
            .unwrap();

        std::fs::write(folder.join("human.md"), "# Human latest Draft\n").unwrap();
        let index_repo = git2::Repository::open(&folder).unwrap();
        let mut user_index = index_repo.index().unwrap();
        user_index
            .add_path(std::path::Path::new("human.md"))
            .unwrap();
        user_index.write().unwrap();
        drop(user_index);
        drop(index_repo);
        let index_before = std::fs::read(folder.join(".git/index")).unwrap();
        std::fs::write(
            change.worktree_path.join("agent.md"),
            "# Background Agent result\n",
        )
        .unwrap();

        let merged = engine.merge_agent_change(&space.slug, &change.id).unwrap();
        assert_eq!(merged.status, "merged");
        assert_eq!(
            std::fs::read_to_string(folder.join("human.md")).unwrap(),
            "# Human latest Draft\n"
        );
        assert_eq!(
            std::fs::read_to_string(folder.join("agent.md")).unwrap(),
            "# Background Agent result\n"
        );
        let repo = git2::Repository::open(&folder).unwrap();
        assert_eq!(repo.head().unwrap().target().unwrap(), head_before);
        assert_eq!(
            std::fs::read(folder.join(".git/index")).unwrap(),
            index_before
        );
        drop(repo);
        let draft = engine.working_diff(&space.slug).unwrap();
        assert!(draft.iter().any(|diff| diff.path == "human.md"));
        assert!(draft.iter().any(|diff| diff.path == "agent.md"));
        assert!(!change.worktree_path.exists());
        let repo = Repository::open(&folder).unwrap();
        assert!(!repo
            .path()
            .join("worktrees")
            .join(format!("cowiki-agent-{}", change.id))
            .exists());
        let closed = engine.list_agent_changes(&space.slug).unwrap();
        assert_eq!(closed[0].status, "merged");
        assert!(closed[0].diffs.iter().any(|diff| diff.path == "agent.md"));
        assert!(engine
            .agent_change_worktree(&space.slug, &change.id)
            .is_err());
    }

    #[test]
    fn conflicting_agent_merge_leaves_draft_bytes_unchanged() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        std::fs::write(folder.join("shared.md"), "# Shared baseline\n").unwrap();
        engine.submit(&space.slug, &[]).unwrap();
        let change = engine
            .create_agent_change(&space.slug, "Claude Code")
            .unwrap();

        std::fs::write(folder.join("shared.md"), "# Human latest Draft\n").unwrap();
        std::fs::write(
            change.worktree_path.join("shared.md"),
            "# Background Agent result\n",
        )
        .unwrap();
        let draft_before = std::fs::read(folder.join("shared.md")).unwrap();

        let conflict = engine.merge_agent_change(&space.slug, &change.id).unwrap();
        assert_eq!(conflict.status, "needsResolution");
        assert_eq!(
            std::fs::read(folder.join("shared.md")).unwrap(),
            draft_before
        );
        let listed = engine.list_agent_changes(&space.slug).unwrap();
        assert_eq!(listed[0].status, "needsResolution");
    }

    #[test]
    fn discarding_agent_change_does_not_modify_draft() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        std::fs::write(folder.join("shared.md"), "# Baseline\n").unwrap();
        engine.submit(&space.slug, &[]).unwrap();
        let change = engine
            .create_agent_change(&space.slug, "Gemini CLI")
            .unwrap();
        std::fs::write(folder.join("shared.md"), "# Human Draft\n").unwrap();
        std::fs::write(change.worktree_path.join("shared.md"), "# Agent result\n").unwrap();
        let draft_before = std::fs::read(folder.join("shared.md")).unwrap();
        let head_before = git2::Repository::open(&folder)
            .unwrap()
            .head()
            .unwrap()
            .target()
            .unwrap();

        let discarded = engine
            .discard_agent_change(&space.slug, &change.id)
            .unwrap();
        assert_eq!(discarded.status, "discarded");
        assert_eq!(
            std::fs::read(folder.join("shared.md")).unwrap(),
            draft_before
        );
        assert_eq!(
            git2::Repository::open(&folder)
                .unwrap()
                .head()
                .unwrap()
                .target()
                .unwrap(),
            head_before
        );
        assert!(!change.worktree_path.exists());
        let repo = Repository::open(&folder).unwrap();
        assert!(!repo
            .path()
            .join("worktrees")
            .join(format!("cowiki-agent-{}", change.id))
            .exists());
        let closed = engine.list_agent_changes(&space.slug).unwrap();
        assert_eq!(closed[0].status, "discarded");
        assert!(closed[0].diffs.iter().any(|diff| diff.path == "shared.md"));
        assert!(engine
            .agent_change_worktree(&space.slug, &change.id)
            .is_err());
    }

    #[test]
    fn concurrent_draft_change_before_write_is_not_overwritten() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        std::fs::write(folder.join("shared.md"), "# Baseline\n").unwrap();
        engine.submit(&space.slug, &[]).unwrap();
        let change = engine.create_agent_change(&space.slug, "Codex").unwrap();
        std::fs::write(change.worktree_path.join("shared.md"), "# Agent result\n").unwrap();
        let concurrent = b"# Concurrent human change\n".to_vec();

        let error = engine
            .merge_agent_change_with_pre_write_hook(&space.slug, &change.id, |_| {
                std::fs::write(folder.join("shared.md"), &concurrent)
                    .map_err(|error| error.to_string())
            })
            .unwrap_err();
        assert!(error.contains("changed while"));
        assert_eq!(std::fs::read(folder.join("shared.md")).unwrap(), concurrent);
        assert_eq!(
            engine.list_agent_changes(&space.slug).unwrap()[0].status,
            "open"
        );
    }

    #[test]
    fn merged_change_succeeds_when_cleanup_fails_and_list_retries_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        let change = engine.create_agent_change(&space.slug, "Codex").unwrap();
        std::fs::write(change.worktree_path.join("agent.md"), "# Agent result\n").unwrap();

        let merged = engine
            .merge_agent_change_with_cleanup_hook(&space.slug, &change.id, || {
                Err("injected cleanup failure".to_string())
            })
            .unwrap();
        assert_eq!(merged.status, "merged");
        assert!(merged.diffs.iter().any(|diff| diff.path == "agent.md"));
        assert!(change.worktree_path.exists());
        assert_eq!(
            std::fs::read_to_string(folder.join("agent.md")).unwrap(),
            "# Agent result\n"
        );

        let listed = engine.list_agent_changes(&space.slug).unwrap();
        assert_eq!(listed[0].status, "merged");
        assert!(listed[0].diffs.iter().any(|diff| diff.path == "agent.md"));
        assert!(!change.worktree_path.exists());
        assert!(engine
            .agent_change_worktree(&space.slug, &change.id)
            .is_err());
    }

    #[test]
    fn discarded_change_succeeds_when_cleanup_fails_and_list_retries_cleanup() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        let change = engine.create_agent_change(&space.slug, "Codex").unwrap();
        std::fs::write(change.worktree_path.join("agent.md"), "# Discard me\n").unwrap();

        let discarded = engine
            .discard_agent_change_with_cleanup_hook(&space.slug, &change.id, || {
                Err("injected cleanup failure".to_string())
            })
            .unwrap();
        assert_eq!(discarded.status, "discarded");
        assert!(discarded.diffs.iter().any(|diff| diff.path == "agent.md"));
        assert!(change.worktree_path.exists());
        assert!(!folder.join("agent.md").exists());

        let listed = engine.list_agent_changes(&space.slug).unwrap();
        assert_eq!(listed[0].status, "discarded");
        assert!(listed[0].diffs.iter().any(|diff| diff.path == "agent.md"));
        assert!(!change.worktree_path.exists());
        assert!(engine
            .agent_change_worktree(&space.slug, &change.id)
            .is_err());
    }

    #[test]
    fn submit_normalizes_external_agent_edits_and_refreshes_reserved_documents() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        std::fs::write(
            folder.join("agent.md"),
            "# Agent draft without frontmatter\n",
        )
        .unwrap();
        std::fs::write(folder.join("log.md"), "invalid agent log\n").unwrap();

        engine.submit(&space.slug, &[]).unwrap();

        let concept = std::fs::read_to_string(folder.join("agent.md")).unwrap();
        let log = std::fs::read_to_string(folder.join("log.md")).unwrap();
        let index = std::fs::read_to_string(folder.join("index.md")).unwrap();
        assert!(concept.contains("type: Note"));
        assert!(log.starts_with("# Directory Update Log"));
        assert!(index.contains("agent.md"));
        assert!(folder.join(".cowiki/legacy/log.md.legacy").is_file());
        assert!(!engine.has_uncommitted_changes(&space.slug).unwrap());
        let repo = git2::Repository::open(&folder).unwrap();
        let tree = repo.head().unwrap().peel_to_tree().unwrap();
        assert!(tree
            .get_path(std::path::Path::new(".cowiki/legacy/log.md.legacy"))
            .is_ok());
    }

    #[test]
    fn keep_rejects_changes_that_arrived_after_review_opened() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        std::fs::write(folder.join("proposal.md"), "# First\n").unwrap();
        let initial_commits = engine.commit_count(&space.slug).unwrap();
        let reviewed = engine.working_diff(&space.slug).unwrap();

        std::fs::write(folder.join("proposal.md"), "# Changed after review\n").unwrap();
        let error = engine
            .keep_working_diff(&space.slug, &reviewed)
            .unwrap_err();
        assert!(error.contains("changed after this Review opened"));
        assert_eq!(engine.commit_count(&space.slug).unwrap(), initial_commits);
    }

    #[test]
    fn review_prepares_external_agent_pages_before_keep_without_false_conflicts() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        std::fs::write(
            folder.join("agent.md"),
            "---\ntype: Note\n---\n\nConforming external page.\n",
        )
        .unwrap();

        let reviewed = engine.working_diff(&space.slug).unwrap();
        assert!(reviewed.iter().any(|diff| diff.path == "agent.md"));
        assert!(reviewed.iter().any(|diff| diff.path == "index.md"));
        assert!(
            engine
                .keep_working_diff(&space.slug, &reviewed)
                .unwrap()
                .committed
        );
        assert!(engine.working_diff(&space.slug).unwrap().is_empty());

        std::fs::write(folder.join("malformed.md"), "# Missing frontmatter\n").unwrap();
        let normalized_review = engine.working_diff(&space.slug).unwrap();
        let malformed = normalized_review
            .iter()
            .find(|diff| diff.path == "malformed.md")
            .unwrap();
        assert!(malformed
            .new_content
            .as_deref()
            .unwrap()
            .contains("type: Note"));
        assert!(
            engine
                .keep_working_diff(&space.slug, &normalized_review)
                .unwrap()
                .committed
        );
        assert!(engine.working_diff(&space.slug).unwrap().is_empty());
    }

    #[test]
    fn ui_search_maps_root_pages_to_wiki_and_hides_sources() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(folder.join(".cowiki/sources")).unwrap();
        std::fs::write(folder.join("guide.md"), "# Offline Guide\n").unwrap();
        std::fs::write(
            folder.join(".cowiki/sources/raw.md"),
            "---\ntype: Source\ntitle: Raw\n---\n\n# Offline Raw Source\n",
        )
        .unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();

        let response = engine.search(&space.slug, "offline", 10).unwrap();
        assert_eq!(response.keyword.len(), 1);
        assert_eq!(response.keyword[0].path, "guide.md");
        assert_eq!(response.keyword[0].slug, "guide");
    }

    #[test]
    fn local_ingest_writes_an_okf_source_and_indexes_it() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("knowledge");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();

        let item = engine
            .ingest(
                &space.slug,
                "text",
                "A local-first database keeps working offline.",
                Some("Research Note"),
            )
            .unwrap();
        assert_eq!(item.title, "Research Note");
        assert!(item.filename.starts_with("_encoded/"));
        assert!(item.filename.ends_with(".md"));
        let source = engine.get_source(&space.slug, &item.filename).unwrap();
        assert_eq!(source.title, "Research Note");
        let body =
            std::fs::read_to_string(folder.join(".cowiki/sources").join(&item.filename)).unwrap();
        assert!(body.contains("type: Source"));
        assert!(body.contains("keeps working offline"));
        assert_eq!(
            engine
                .search_pages(&space.slug, "working offline", 10)
                .unwrap()
                .len(),
            1
        );
        assert!(engine
            .working_diff(&space.slug)
            .unwrap()
            .iter()
            .any(|diff| diff.path == format!(".cowiki/sources/{}", item.filename)));
        assert!(engine.submit(&space.slug, &[]).unwrap().committed);
        assert!(!engine.has_uncommitted_changes(&space.slug).unwrap());
    }

    #[test]
    fn web_sources_with_identical_text_keep_distinct_origin_urls() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("knowledge");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();
        let mut snapshot = crate::web_source::WebSourceSnapshot {
            title: "Same title".into(),
            source_url: "https://one.example/article".into(),
            captured_at: "2026-09-12T00:00:00Z".into(),
            markdown: "# Same text".into(),
        };
        let hash = super::sha256_bytes(snapshot.markdown.as_bytes());
        let first = engine
            .write_source_document(
                &space,
                &snapshot.title,
                &snapshot.title,
                &snapshot.markdown,
                super::SourceMetadata {
                    content_hash: Some(&hash),
                    web_snapshot: Some(&snapshot),
                    ..Default::default()
                },
            )
            .unwrap();
        snapshot.source_url = "https://two.example/article".into();
        let second = engine
            .write_source_document(
                &space,
                &snapshot.title,
                &snapshot.title,
                &snapshot.markdown,
                super::SourceMetadata {
                    content_hash: Some(&hash),
                    web_snapshot: Some(&snapshot),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_ne!(
            first.filename, second.filename,
            "different origins must not reuse another source's provenance"
        );
        assert!(engine
            .get_source(&space.slug, &second.filename)
            .unwrap()
            .content
            .contains("https://two.example/article"));
        let repeated = engine
            .write_source_document(
                &space,
                &snapshot.title,
                &snapshot.title,
                &snapshot.markdown,
                super::SourceMetadata {
                    content_hash: Some(&hash),
                    web_snapshot: Some(&snapshot),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(second.filename, repeated.filename);
    }

    #[test]
    fn web_reimports_preserve_origins_annotations_and_legacy_collision_paths() {
        let temp = tempfile::tempdir().unwrap();
        let metadata = temp.path().join("metadata");
        let engine = LocalEngine::open(&metadata).unwrap();
        let folder = temp.path().join("Space 中文");
        std::fs::create_dir(&folder).unwrap();
        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();
        let mut snapshot = crate::web_source::WebSourceSnapshot {
            title: "Shared".into(),
            source_url: String::new(),
            captured_at: "2026-09-13T00:00:00Z".into(),
            markdown: "Identical readable source text".into(),
        };
        let hash = super::sha256_bytes(snapshot.markdown.as_bytes());
        let mut sources = Vec::new();
        for index in 0..7 {
            snapshot.source_url = format!("https://example.com/article/{index}");
            let source = engine
                .write_source_document(
                    &space,
                    "Shared.txt",
                    "Shared",
                    &snapshot.markdown,
                    super::SourceMetadata {
                        content_hash: Some(&hash),
                        web_snapshot: Some(&snapshot),
                        ..Default::default()
                    },
                )
                .unwrap();
            let mut path = folder.join(".cowiki/sources").join(&source.filename);
            if index == 1 {
                // Existing URL imports used a content-hash suffix without the URL.
                let original = crate::okf::source_storage_path("Shared.txt").unwrap();
                let stem = original.file_stem().unwrap().to_string_lossy();
                let legacy = path.with_file_name(format!("{stem}-{}.md", &hash[..8]));
                if path != legacy {
                    std::fs::rename(&path, &legacy).unwrap();
                }
                path = legacy;
            }
            let annotated = std::fs::read_to_string(&path).unwrap().replacen(
                "type: Source\n",
                "type: Source\ncustom_owner: reviewer\n",
                1,
            ) + "\nHuman annotation.\n";
            std::fs::write(&path, &annotated).unwrap();
            sources.push((snapshot.source_url.clone(), path, annotated));
        }
        // Equal file and web content hashes must not reuse each other's provenance.
        let input = temp.path().join("Shared.txt");
        std::fs::write(&input, &snapshot.markdown).unwrap();
        let paths = [input.to_string_lossy().into_owned()];
        let imported = engine.ingest_files(&space.slug, &paths).unwrap();
        let file = imported[0].source.as_ref().unwrap();
        let document = engine
            .get_source(&space.slug, &file.filename)
            .unwrap()
            .content;
        assert!(document.contains("cowiki_extraction:"));
        assert!(document.contains("source_hash:"));
        assert!(!document.contains("source_url:"));
        assert_eq!(
            engine.ingest_files(&space.slug, &paths).unwrap()[0]
                .source
                .as_ref()
                .unwrap()
                .filename,
            file.filename
        );
        drop(engine);

        let reopened = LocalEngine::open(&metadata).unwrap();
        for (url, path, annotated) in sources {
            snapshot.source_url = url;
            let repeated = reopened
                .write_source_document(
                    &space,
                    "Shared.txt",
                    "Shared",
                    &snapshot.markdown,
                    super::SourceMetadata {
                        content_hash: Some(&hash),
                        web_snapshot: Some(&snapshot),
                        ..Default::default()
                    },
                )
                .unwrap();
            assert_eq!(folder.join(".cowiki/sources").join(repeated.filename), path);
            assert_eq!(std::fs::read_to_string(path).unwrap(), annotated);
        }
        assert_eq!(reopened.list_sources(&space.slug).unwrap().len(), 8);
    }

    #[test]
    #[ignore = "requires installed Poppler and Tesseract"]
    fn mixed_pdf_ingest_preserves_complete_recovery_after_restart() {
        let temp = tempfile::tempdir().unwrap();
        let metadata = temp.path().join("metadata");
        let engine = LocalEngine::open(&metadata).unwrap();
        let folder = temp.path().join("Space 中文");
        std::fs::create_dir(&folder).unwrap();
        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();
        let input = temp.path().join("Mixed 中文.pdf");
        std::fs::write(
            &input,
            include_bytes!("../tests/fixtures/mixed-text-scan.pdf"),
        )
        .unwrap();
        let paths = [input.to_string_lossy().into_owned()];
        let failed = engine
            .ingest_files_with_options(&space.slug, &paths, false)
            .unwrap();
        assert!(failed[0].source.is_none());
        assert!(engine.list_sources(&space.slug).unwrap().is_empty());
        let recovered = engine
            .ingest_files_with_options(&space.slug, &paths, true)
            .unwrap();
        let report = recovered[0].extraction.as_ref().unwrap();
        assert_eq!(report.status, crate::extract::QualityStatus::Fallback);
        assert_eq!(
            (report.expected_units, report.extracted_units),
            (Some(2), Some(2))
        );
        let source = recovered[0].source.as_ref().unwrap();
        let path = folder.join(".cowiki/sources").join(&source.filename);
        let annotated = std::fs::read_to_string(&path).unwrap() + "\nHuman annotation.\n";
        std::fs::write(&path, &annotated).unwrap();
        drop(engine);
        let reopened = LocalEngine::open(&metadata).unwrap();
        let repeated = reopened
            .ingest_files_with_options(&space.slug, &paths, true)
            .unwrap();
        assert_eq!(
            repeated[0].source.as_ref().unwrap().filename,
            source.filename
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), annotated);
        assert!(annotated.contains("DIGITAL PAGE EVIDENCE"));
        assert!(annotated.contains("SCANNED PAGE EVIDENCE"));
        assert!(annotated.contains("cowiki_extraction:"));
        assert_eq!(reopened.list_sources(&space.slug).unwrap().len(), 1);
    }

    #[test]
    fn url_ingest_captures_a_markdown_snapshot_with_provenance() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let html = r#"<!doctype html>
<html>
  <head><title>CoWiki &amp; Local AI</title></head>
  <body>
    <nav>Site navigation</nav>
    <main>
      <h1>Knowledge stays yours</h1>
      <p>Agents can build on <a href="/principles">portable knowledge</a>.</p>
    </main>
    <script>window.secret = "must not be stored";</script>
  </body>
</html>"#;
        let html_bytes = html.as_bytes().to_vec();
        let server = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 2048];
            let _ = stream.read(&mut request).unwrap();
            write!(
                stream,
                "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                html_bytes.len()
            )
            .unwrap();
            stream.write_all(&html_bytes).unwrap();
        });

        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("knowledge");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();
        let source_url = format!("http://{address}/article");

        let item = engine
            .ingest(&space.slug, "url", &source_url, None)
            .unwrap();
        assert_eq!(item.title, "CoWiki & Local AI");
        server.join().unwrap();
        let source = engine.get_source(&space.slug, &item.filename).unwrap();
        assert!(source
            .content
            .contains(&format!("source_url: \"{source_url}\"")));
        assert!(source.content.contains("captured_at:"));
        assert!(source
            .content
            .contains("extractor: \"cowiki-html-to-markdown-v1\""));
        assert!(source.content.contains("content_hash:"));
        assert!(source.content.contains("# Knowledge stays yours"));
        assert!(source.content.contains(&format!(
            "[portable knowledge](http://{address}/principles)"
        )));
        assert!(!source.content.contains("Site navigation"));
        assert!(!source.content.contains("must not be stored"));
        assert!(!folder.join(".cowiki/sources").join("article.html").exists());
    }

    #[test]
    fn ingest_quality_metadata_survives_restart_and_failed_text_is_not_written() {
        let temp = tempfile::tempdir().unwrap();
        let metadata = temp.path().join("metadata");
        let engine = LocalEngine::open(&metadata).unwrap();
        let folder = temp.path().join("knowledge");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();
        let good = temp.path().join("good.txt");
        let bad = temp.path().join("bad.txt");
        std::fs::write(&good, "Readable text with one damaged glyph \u{fffd}.").unwrap();
        std::fs::write(&bad, "\u{fffd}\u{e000}").unwrap();
        let outcomes = engine
            .ingest_files(
                &space.slug,
                &[
                    good.to_string_lossy().into_owned(),
                    bad.to_string_lossy().into_owned(),
                ],
            )
            .unwrap();
        assert_eq!(
            outcomes[0].extraction.as_ref().unwrap().status,
            crate::extract::QualityStatus::Warn
        );
        assert_eq!(
            outcomes[1].extraction.as_ref().unwrap().status,
            crate::extract::QualityStatus::Fail
        );
        assert!(outcomes[1].source.is_none());
        let item = outcomes[0].source.as_ref().unwrap();
        let stored =
            std::fs::read_to_string(folder.join(".cowiki/sources").join(&item.filename)).unwrap();
        assert!(stored.contains("cowiki_extraction:"));
        assert!(stored.contains("\"status\":\"warn\""));
        assert!(stored.contains("source_hash:"));
        drop(engine);
        let reopened = LocalEngine::open(&metadata).unwrap();
        assert_eq!(reopened.list_sources(&space.slug).unwrap().len(), 1);
        assert!(reopened
            .get_source(&space.slug, &item.filename)
            .unwrap()
            .content
            .contains("Readable text"));
    }

    #[test]
    fn reimporting_same_content_reuses_source_and_different_content_stays_separate() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("knowledge");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();

        let source_path = temp.path().join("report.txt");
        std::fs::write(&source_path, "First draft of the report.").unwrap();
        let first = engine
            .ingest_files(&space.slug, &[source_path.to_string_lossy().into_owned()])
            .unwrap();
        assert_eq!(first.len(), 1);
        let first = first[0].source.clone().unwrap();

        // Re-importing the identical file (e.g. a re-synced folder, or the
        // user clicking Import twice) should land on the exact same path,
        // not spawn a second copy.
        let repeat = engine
            .ingest_files(&space.slug, &[source_path.to_string_lossy().into_owned()])
            .unwrap();
        assert_eq!(repeat[0].source.as_ref().unwrap().filename, first.filename);
        assert_eq!(
            engine.list_sources(&space.slug).unwrap().len(),
            1,
            "identical re-import must not create a second Source document"
        );

        // A different file that happens to share the original's name
        // should not silently overwrite it, but re-importing *that* file
        // again should still be idempotent (same suffix every time).
        std::fs::write(&source_path, "Genuinely different content, same filename.").unwrap();
        let collision_a = engine
            .ingest_files(&space.slug, &[source_path.to_string_lossy().into_owned()])
            .unwrap();
        let collision_a = collision_a[0].source.clone().unwrap();
        assert_ne!(collision_a.filename, first.filename);

        let collision_b = engine
            .ingest_files(&space.slug, &[source_path.to_string_lossy().into_owned()])
            .unwrap();
        assert_eq!(
            collision_b[0].source.as_ref().unwrap().filename,
            collision_a.filename,
            "re-importing the same colliding file must converge on the same suffixed path"
        );
        assert_eq!(engine.list_sources(&space.slug).unwrap().len(), 2);
    }

    #[test]
    fn reimporting_identical_file_does_not_overwrite_source_edits() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("knowledge");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();

        let source_path = temp.path().join("report.txt");
        std::fs::write(&source_path, "Original report text.").unwrap();
        let first = engine
            .ingest_files(&space.slug, &[source_path.to_string_lossy().into_owned()])
            .unwrap();
        let source = first[0].source.as_ref().unwrap();
        let stored_path = folder.join(".cowiki/sources").join(&source.filename);
        let mut annotated = std::fs::read_to_string(&stored_path).unwrap();
        annotated.push_str("\nHuman annotation that must survive re-import.\n");
        std::fs::write(&stored_path, &annotated).unwrap();

        engine
            .ingest_files(&space.slug, &[source_path.to_string_lossy().into_owned()])
            .unwrap();

        assert_eq!(std::fs::read_to_string(stored_path).unwrap(), annotated);
    }

    #[test]
    fn reimporting_a_colliding_file_does_not_overwrite_source_edits() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("knowledge");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();

        let source_path = temp.path().join("report.txt");
        std::fs::write(&source_path, "First report.").unwrap();
        engine
            .ingest_files(&space.slug, &[source_path.to_string_lossy().into_owned()])
            .unwrap();

        std::fs::write(&source_path, "Second report with the same file name.").unwrap();
        let collision = engine
            .ingest_files(&space.slug, &[source_path.to_string_lossy().into_owned()])
            .unwrap();
        let collision = collision[0].source.as_ref().unwrap();
        let stored_path = folder.join(".cowiki/sources").join(&collision.filename);
        let mut annotated = std::fs::read_to_string(&stored_path).unwrap();
        annotated.push_str("\nAnnotation on the colliding Source.\n");
        std::fs::write(&stored_path, &annotated).unwrap();

        engine
            .ingest_files(&space.slug, &[source_path.to_string_lossy().into_owned()])
            .unwrap();

        assert_eq!(std::fs::read_to_string(stored_path).unwrap(), annotated);
    }

    #[test]
    fn legacy_file_sources_are_reused_only_when_extracted_text_matches() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("space");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();
        let dir = folder.join(".cowiki/sources");
        std::fs::create_dir_all(&dir).unwrap();
        let path = temp.path().join("notes.md");
        let paths = [path.to_string_lossy().into_owned()];
        for (text, collides) in [("First", false), ("Second", true)] {
            let hash = super::sha256_bytes(text.as_bytes());
            let name = if collides {
                format!("notes-{}.md", &hash[..8])
            } else {
                "notes.md".into()
            };
            let legacy = format!(
                "---\ntype: Source\nsource_hash: \"{hash}\"\nowner: editor\n---\n\n{text}\n"
            );
            std::fs::write(dir.join(&name), &legacy).unwrap();
            std::fs::write(&path, text).unwrap();
            let result = engine.ingest_files(&space.slug, &paths).unwrap();
            assert_eq!(result[0].source.as_ref().unwrap().filename, name);
            assert_eq!(std::fs::read_to_string(dir.join(&name)).unwrap(), legacy);
        }
        let first = dir.join("notes.md");
        let annotated = format!(
            "{}\nEditor notes\n",
            std::fs::read_to_string(&first).unwrap()
        );
        std::fs::write(&first, &annotated).unwrap();
        std::fs::write(&path, "First").unwrap();
        let result = engine.ingest_files(&space.slug, &paths).unwrap();
        assert_ne!(result[0].source.as_ref().unwrap().filename, "notes.md");
        assert_eq!(std::fs::read_to_string(first).unwrap(), annotated);
    }

    #[test]
    fn improved_extraction_preserves_old_annotations_and_reimports_idempotently() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("knowledge");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();
        let report = crate::extract::ExtractionReport::new("docx");
        let hash = "a".repeat(64);
        let old = engine
            .write_source_document(
                &space,
                "notes.docx",
                "Notes",
                "Partial text",
                super::SourceMetadata {
                    content_hash: Some(&hash),
                    extraction: Some(&report),
                    ..Default::default()
                },
            )
            .unwrap();
        let old_path = folder.join(".cowiki/sources").join(&old.filename);
        let annotated = format!(
            "{}\nPreserve this annotation.\n",
            std::fs::read_to_string(&old_path).unwrap()
        );
        std::fs::write(&old_path, &annotated).unwrap();
        let recovered = engine
            .write_source_document(
                &space,
                "notes.docx",
                "Notes",
                "Complete recovered text",
                super::SourceMetadata {
                    content_hash: Some(&hash),
                    extraction: Some(&report),
                    ..Default::default()
                },
            )
            .unwrap();
        let repeated = engine
            .write_source_document(
                &space,
                "notes.docx",
                "Notes",
                "Complete recovered text",
                super::SourceMetadata {
                    content_hash: Some(&hash),
                    extraction: Some(&report),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_ne!(old.filename, recovered.filename);
        assert_eq!(recovered.filename, repeated.filename);
        assert_eq!(std::fs::read_to_string(&old_path).unwrap(), annotated);
    }

    #[test]
    fn source_hashing_streams_the_complete_file() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("source.txt");
        std::fs::write(&path, "abc").unwrap();

        assert_eq!(
            crate::extract::read_source_file(&path, false).content_hash,
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn ingest_files_reports_per_file_errors_without_failing_the_batch() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("knowledge");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();

        let good = temp.path().join("notes.txt");
        std::fs::write(&good, "Readable notes.").unwrap();
        let unsupported = temp.path().join("archive.rar");
        std::fs::write(&unsupported, b"legacy binary format").unwrap();

        let outcomes = engine
            .ingest_files(
                &space.slug,
                &[
                    good.to_string_lossy().into_owned(),
                    unsupported.to_string_lossy().into_owned(),
                ],
            )
            .unwrap();

        assert_eq!(outcomes.len(), 2);
        assert!(outcomes[0].source.is_some() && outcomes[0].error.is_none());
        assert!(outcomes[1].source.is_none());
        assert!(outcomes[1]
            .error
            .as_deref()
            .unwrap()
            .contains("not a supported source format"));
        assert_eq!(engine.list_sources(&space.slug).unwrap().len(), 1);
    }

    #[test]
    fn source_storage_is_collision_safe_for_reserved_and_non_markdown_names() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("knowledge");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();

        let markdown = engine
            .ingest(&space.slug, "text", "Markdown", Some("foo.md"))
            .unwrap();
        let plain = engine
            .ingest(&space.slug, "text", "Plain", Some("foo"))
            .unwrap();
        let reserved = engine
            .ingest(&space.slug, "text", "Reserved", Some("index.md"))
            .unwrap();
        let duplicate = engine
            .ingest(&space.slug, "text", "Duplicate", Some("foo.md"))
            .unwrap();

        assert_eq!(markdown.filename, "foo.md");
        assert!(plain.filename.starts_with("_encoded/"));
        assert!(reserved.filename.starts_with("_encoded/"));
        assert_ne!(plain.filename, reserved.filename);
        assert_ne!(markdown.filename, duplicate.filename);
        for item in [markdown, plain, reserved, duplicate] {
            let source = engine.get_source(&space.slug, &item.filename).unwrap();
            assert!(source.content.contains("type: Source"));
        }
    }

    #[test]
    fn search_index_is_rebuilt_from_markdown_and_ignores_dot_files() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("knowledge");
        std::fs::create_dir_all(folder.join("concepts")).unwrap();
        std::fs::create_dir_all(folder.join(".private")).unwrap();
        std::fs::write(
            folder.join("concepts/local-first.md"),
            "---\ntitle: Local-first software\n---\n\nThe network is optional.",
        )
        .unwrap();
        std::fs::write(
            folder.join(".private/secret.md"),
            "---\ntitle: Secret roadmap\n---\n\nNever index this.",
        )
        .unwrap();
        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();

        let hits = engine
            .search_pages(&space.slug, "network optional", 10)
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "concepts/local-first.md");
        assert_eq!(hits[0].title, "Local-first software");
        assert!(hits[0].snippet.contains("network"));
        assert!(!hits[0].title_match);
        assert!(engine
            .search_pages(&space.slug, "secret", 10)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn title_matches_rank_before_body_matches_and_saved_pages_update_incrementally() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(folder.join("body.md"), "# Other\n\nOrchid handbook").unwrap();
        std::fs::write(folder.join("title.md"), "# Orchid\n\nA flower").unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();

        let before = engine.search_pages(&space.slug, "orchid", 10).unwrap();
        assert_eq!(before[0].path, "title.md");
        assert!(before[0].title_match);

        engine
            .write_page(&space.slug, "new-page", "# New Page\n\nOrchid field notes")
            .unwrap();
        let after = engine.search_pages(&space.slug, "field notes", 10).unwrap();
        assert_eq!(after[0].path, "new-page.md");
    }

    #[test]
    fn backlinks_are_derived_from_wikilinks_and_rebuilt_after_external_edits() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("wiki");
        std::fs::create_dir_all(folder.join("people")).unwrap();
        std::fs::write(folder.join("alice.md"), "# Alice").unwrap();
        std::fs::write(
            folder.join("people/project.md"),
            "# Project\n\nOwner: [[alice|Alice]]. Also [[alice#Background]].",
        )
        .unwrap();
        let space = engine.add_space("Wiki", "wiki", &folder).unwrap();

        let links = engine.list_backlinks(&space.slug, "alice.md").unwrap();
        assert_eq!(links.len(), 1);
        assert_eq!(links[0].path, "people/project.md");

        std::fs::write(
            folder.join("people/project.md"),
            "# Project\n\nNo links now.",
        )
        .unwrap();
        engine.rebuild_search_index(&space.slug).unwrap();
        assert!(engine
            .list_backlinks(&space.slug, "alice.md")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn backlinks_resolve_standard_markdown_links_with_case_sensitive_full_paths() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("knowledge");
        std::fs::create_dir_all(folder.join("notes/deep")).unwrap();
        std::fs::write(folder.join("Target.md"), "# Uppercase Target\n").unwrap();
        std::fs::write(folder.join("My Doc.md"), "# Encoded target\n").unwrap();
        std::fs::write(folder.join("Fake.md"), "# Must not receive a backlink\n").unwrap();
        std::fs::write(folder.join("notes/Target.md"), "# Nested Target\n").unwrap();
        std::fs::write(
            folder.join("notes/deep/source.md"),
            "# Source\n\n[Root][root], [nested](../Target.md), and [encoded](../../My%20Doc.md).\n\n[root]: ../../Target.md#details\n\n`[not a link](../../Fake.md)`\n\n```md\n[fake](../../Fake.md)\n```\n",
        )
        .unwrap();
        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();

        let root_links = engine.list_backlinks(&space.slug, "Target.md").unwrap();
        assert_eq!(root_links.len(), 1);
        assert_eq!(root_links[0].path, "notes/deep/source.md");
        let nested_links = engine
            .list_backlinks(&space.slug, "notes/Target.md")
            .unwrap();
        assert_eq!(nested_links.len(), 1);
        assert_eq!(
            engine
                .list_backlinks(&space.slug, "My Doc.md")
                .unwrap()
                .len(),
            1
        );
        assert!(engine
            .list_backlinks(&space.slug, "Fake.md")
            .unwrap()
            .is_empty());
        assert!(engine
            .list_backlinks(&space.slug, "target.md")
            .unwrap()
            .is_empty());
    }

    #[test]
    fn broken_links_validate_exact_paths_and_ignore_non_document_syntax() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("knowledge");
        std::fs::create_dir_all(folder.join("notes/deep")).unwrap();
        std::fs::create_dir_all(folder.join("assets")).unwrap();
        std::fs::write(folder.join("Target.md"), "# Exact target\n").unwrap();
        std::fs::write(folder.join("My Doc.md"), "# Encoded target\n").unwrap();
        std::fs::write(folder.join("x.md"), "# Markdown target\n").unwrap();
        std::fs::write(folder.join("attachment.pdf"), b"attachment").unwrap();
        std::fs::write(
            folder.join("notes/deep/source.md"),
            "# Source\n\n[exact](../../Target.md), [encoded](../../My%20Doc.md), \
             [wrong case](../../target.md), [missing](../../missing.md#details), \
             [attachment](../../attachment.pdf), [attachment wrong case](../../Attachment.pdf), \
             [directory](../../assets/), [extensionless](../../x), \
             and [raw source](../../.cowiki/sources/paper.pdf).\n\n\
             [external](https://example.com/missing.md) \
             [protocol relative](//example.com/missing.md) \
             [email](mailto:docs@example.com) [anchor](#local) \
             [hidden state](../../.cowiki/cache/session.md) \
             [hidden source runtime](../../.cowiki/sources/.runtime/missing.json).\n\n\
             [[Target]], [[Target.md]], and [[Missing Wiki|missing]].\n\n\
             `[[inline-code]]`\n\n```md\n[[fenced-wiki]]\n[fenced](../../fenced.md)\n```\n",
        )
        .unwrap();
        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();

        std::fs::create_dir_all(folder.join(".cowiki/sources")).unwrap();
        std::fs::write(folder.join(".cowiki/sources/paper.pdf"), b"paper").unwrap();
        std::fs::write(
            folder.join(".cowiki/sources/raw.md"),
            "# Hidden source\n\n[[hidden-missing]]\n",
        )
        .unwrap();
        std::fs::create_dir_all(folder.join(".cowiki/sources/.runtime")).unwrap();
        std::fs::write(
            folder.join(".cowiki/sources/.runtime/hidden.md"),
            "# Hidden runtime\n\nruntime-only-sentinel\n",
        )
        .unwrap();
        std::fs::write(
            folder.join("index.md"),
            "# Knowledge\n\n[[reserved-missing]]\n",
        )
        .unwrap();

        assert!(engine
            .search_pages(&space.slug, "runtime-only-sentinel", 10)
            .unwrap()
            .is_empty());
        let broken = engine.list_broken_links(&space.slug).unwrap();
        assert_eq!(
            broken
                .iter()
                .map(|link| (
                    link.source_path.as_str(),
                    link.source_title.as_str(),
                    link.target.as_str(),
                ))
                .collect::<Vec<_>>(),
            vec![
                ("notes/deep/source.md", "Source", "Attachment.pdf"),
                ("notes/deep/source.md", "Source", "Missing Wiki.md"),
                ("notes/deep/source.md", "Source", "missing.md"),
                ("notes/deep/source.md", "Source", "target.md"),
                ("notes/deep/source.md", "Source", "x"),
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn broken_links_count_symlinks_without_following_them_outside_the_space() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("knowledge");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        std::fs::write(outside.join("paper.pdf"), b"paper").unwrap();
        std::fs::write(outside.join("secret.md"), "# Secret\n").unwrap();
        symlink(outside.join("paper.pdf"), folder.join("linked.pdf")).unwrap();
        symlink(&outside, folder.join("linked-directory")).unwrap();
        std::fs::write(
            folder.join("source.md"),
            "# Source\n\n[linked file](linked.pdf)\n\n[escaped child](linked-directory/secret.md)\n",
        )
        .unwrap();
        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();

        let broken = engine.list_broken_links(&space.slug).unwrap();
        assert_eq!(
            broken
                .iter()
                .map(|link| link.target.as_str())
                .collect::<Vec<_>>(),
            vec!["linked-directory/secret.md"]
        );
    }

    #[test]
    fn broken_links_refresh_after_external_editor_changes() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("agent-space");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("source.md"),
            "# Source\n\n[Future](future.md)\n",
        )
        .unwrap();
        let space = engine.add_space("Agent", "agent", &folder).unwrap();

        assert_eq!(engine.list_broken_links(&space.slug).unwrap().len(), 1);

        std::fs::write(folder.join("future.md"), "# Future\n").unwrap();
        assert!(engine.list_broken_links(&space.slug).unwrap().is_empty());

        std::fs::write(folder.join("source.md"), "# Source\n\n[Later](later.md)\n").unwrap();
        let refreshed = engine.list_broken_links(&space.slug).unwrap();
        assert_eq!(refreshed.len(), 1);
        assert_eq!(refreshed[0].target, "later.md");
    }

    #[test]
    fn search_refreshes_files_changed_or_deleted_directly_by_an_agent() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("agent-space");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Agent", "agent", &folder).unwrap();

        std::fs::write(
            folder.join("agent-note.md"),
            "# Agent note\n\nA newly discovered capybara fact.",
        )
        .unwrap();

        let hits = engine.search_pages(&space.slug, "capybara", 5).unwrap();
        assert_eq!(hits[0].path, "agent-note.md");

        std::fs::write(
            folder.join("agent-note.md"),
            "# Agent note\n\nA revised quokka fact.",
        )
        .unwrap();
        assert!(engine
            .search_pages(&space.slug, "capybara", 5)
            .unwrap()
            .is_empty());
        assert_eq!(
            engine.search_pages(&space.slug, "quokka", 5).unwrap()[0].path,
            "agent-note.md"
        );

        std::fs::remove_file(folder.join("agent-note.md")).unwrap();
        assert!(engine
            .search_pages(&space.slug, "quokka", 5)
            .unwrap()
            .is_empty());
    }

    #[test]
    fn an_invalid_utf8_markdown_file_does_not_block_the_space() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("mixed-files");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("valid.md"),
            "# Valid\n\nSearchable platypus note.",
        )
        .unwrap();
        std::fs::write(folder.join("invalid.md"), [0xff, 0xfe, 0xfd]).unwrap();

        let space = engine.add_space("Mixed", "mixed", &folder).unwrap();
        let hits = engine.search_pages(&space.slug, "platypus", 5).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].path, "valid.md");
        let replacement = std::fs::read_to_string(folder.join("invalid.md")).unwrap();
        assert!(replacement.contains("type: Note"));
        assert!(replacement.contains("original non-UTF-8 bytes"));
        assert_eq!(
            std::fs::read(folder.join(".cowiki/legacy/invalid.md.legacy")).unwrap(),
            [0xff, 0xfe, 0xfd]
        );
    }

    #[cfg(unix)]
    #[test]
    fn symbolic_links_never_escape_the_selected_space() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("knowledge");
        let outside = temp.path().join("outside");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::create_dir_all(&outside).unwrap();
        let secret = "---\ntype: Note\n---\n\nSecret outside.\n";
        std::fs::write(outside.join("secret.md"), secret).unwrap();
        let space = engine.add_space("Knowledge", "knowledge", &folder).unwrap();
        symlink(&outside, folder.join("notes")).unwrap();
        symlink(outside.join("secret.md"), folder.join("linked.md")).unwrap();

        let tree = engine.list_pages(&space.slug).unwrap();
        assert!(!tree
            .iter()
            .any(|page| page.slug == "notes" || page.slug == "linked"));
        assert!(engine.get_page(&space.slug, "notes/secret").is_err());
        assert!(engine
            .write_page(&space.slug, "notes/secret", "changed")
            .is_err());
        assert!(engine
            .rename_path(&space.slug, "notes/secret.md", "moved.md")
            .is_err());
        assert!(engine.delete_path(&space.slug, "notes/secret.md").is_err());
        assert_eq!(
            std::fs::read_to_string(outside.join("secret.md")).unwrap(),
            secret
        );

        symlink(&outside, folder.join(".cowiki")).unwrap();
        assert!(engine
            .ingest(&space.slug, "text", "must stay inside", Some("source.md"))
            .is_err());
        assert!(!outside.join("sources/source.md").exists());
    }

    #[test]
    fn future_okf_bundles_are_read_only_and_never_silently_downgraded() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("future");
        std::fs::create_dir_all(&folder).unwrap();
        let index = "---\nokf_version: \"0.4\"\n---\n\n# Future\n";
        let page = "---\ntype: Future\n---\n\nUnchanged.\n";
        std::fs::write(folder.join("index.md"), index).unwrap();
        std::fs::write(folder.join("page.md"), page).unwrap();
        let space = engine.add_space("Future", "future", &folder).unwrap();

        assert!(engine
            .write_page(&space.slug, "page", "---\ntype: Future\n---\nchanged")
            .is_err());
        assert!(engine
            .rename_path(&space.slug, "page.md", "renamed.md")
            .is_err());
        assert!(engine
            .ingest(&space.slug, "text", "source", Some("source.md"))
            .is_err());
        assert!(engine.create_folder(&space.slug, "New", None).is_err());
        assert!(engine.delete_path(&space.slug, "page.md").is_err());
        assert_eq!(
            std::fs::read_to_string(folder.join("index.md")).unwrap(),
            index
        );
        assert_eq!(
            std::fs::read_to_string(folder.join("page.md")).unwrap(),
            page
        );
    }

    #[test]
    fn automatic_checkpoints_wait_for_the_draft_to_settle() {
        use super::{AUTO_CHECKPOINT_LABEL, QUIT_CHECKPOINT_LABEL};
        use std::time::{Duration, Instant};

        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        let settle = Duration::from_secs(300);
        let start = Instant::now();
        let at = |seconds: u64| start + Duration::from_secs(seconds);
        let checkpoints = || engine.history(&space.slug).unwrap().checkpoints;
        let existing = checkpoints().len();

        // Nothing changed: nothing to save.
        assert!(engine
            .auto_checkpoint_at(&space.slug, settle, at(0))
            .unwrap()
            .is_none());
        engine
            .write_page(&space.slug, "idea", "# Idea\n\nFirst\n")
            .unwrap();
        assert!(engine
            .auto_checkpoint_at(&space.slug, settle, at(10))
            .unwrap()
            .is_none());
        // Still editing: each change restarts the wait.
        assert!(engine
            .auto_checkpoint_at(&space.slug, settle, at(200))
            .unwrap()
            .is_none());
        std::thread::sleep(Duration::from_millis(20));
        engine
            .write_page(&space.slug, "idea", "# Idea\n\nSecond\n")
            .unwrap();
        assert!(engine
            .auto_checkpoint_at(&space.slug, settle, at(320))
            .unwrap()
            .is_none());
        assert!(engine
            .auto_checkpoint_at(&space.slug, settle, at(500))
            .unwrap()
            .is_none());
        // Five quiet minutes after the last change: one checkpoint.
        let saved = engine
            .auto_checkpoint_at(&space.slug, settle, at(620))
            .unwrap()
            .expect("checkpoint after the draft settled");
        assert_eq!(saved.name, AUTO_CHECKPOINT_LABEL);
        assert_eq!(checkpoints().len(), existing + 1);
        assert_eq!(
            engine
                .history(&space.slug)
                .unwrap()
                .current_draft
                .changed_files,
            0
        );
        // No new changes: no duplicate, even much later or after a restart.
        assert!(engine
            .auto_checkpoint_at(&space.slug, settle, at(2000))
            .unwrap()
            .is_none());
        let restarted = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        assert!(restarted
            .auto_checkpoint_at(&space.slug, settle, at(0))
            .unwrap()
            .is_none());
        assert!(restarted
            .auto_checkpoint_at(&space.slug, settle, at(400))
            .unwrap()
            .is_none());
        assert!(restarted.checkpoint_unsaved_drafts().is_empty());
        assert_eq!(checkpoints().len(), existing + 1);

        // Quitting saves whatever has not settled yet, unless turned off.
        engine
            .write_page(&space.slug, "idea", "# Idea\n\nThird\n")
            .unwrap();
        engine.set_auto_checkpoint(false);
        assert!(engine.checkpoint_unsaved_drafts().is_empty());
        assert!(engine
            .auto_checkpoint_at(&space.slug, Duration::ZERO, at(3000))
            .unwrap()
            .is_none());
        engine.set_auto_checkpoint(true);
        assert_eq!(engine.checkpoint_unsaved_drafts(), vec![space.slug.clone()]);
        assert_eq!(checkpoints()[0].name, QUIT_CHECKPOINT_LABEL);
        assert_eq!(checkpoints().len(), existing + 2);
    }

    #[test]
    fn importing_a_vault_again_never_copies_over_the_imported_space() {
        let vault = tempfile::tempdir().unwrap();
        std::fs::write(vault.path().join("Note.md"), "# Note\n\nOriginal\n").unwrap();
        let work = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&work.path().join("metadata")).unwrap();
        let config = serde_json::json!({});
        let destination = work.path().join("Vault (CoWiki)");
        engine
            .import_obsidian_vault("Vault", "vault", vault.path(), &destination, &config, "")
            .unwrap();
        std::fs::write(destination.join("Note.md"), "# Note\n\nEdited in CoWiki\n").unwrap();

        // Same vault, same folder, new Space name: refused before any write.
        let error = engine
            .import_obsidian_vault(
                "Vault 2",
                "vault-2",
                vault.path(),
                &destination,
                &config,
                "",
            )
            .unwrap_err();
        assert!(error.contains("already imported"), "{error}");
        assert!(std::fs::read_to_string(destination.join("Note.md"))
            .unwrap()
            .contains("Edited in CoWiki"));
        assert_eq!(engine.list_spaces().unwrap().len(), 1);

        // A finished copy that never became a Space resumes without copying again.
        let second = work.path().join("Second");
        crate::obsidian::copy_vault(vault.path(), &second).unwrap();
        std::fs::write(second.join("Note.md"), "# Note\n\nKept\n").unwrap();
        let space = engine
            .import_obsidian_vault(
                "Second",
                "second",
                vault.path(),
                &second,
                &config,
                "# Report\n",
            )
            .unwrap();
        assert_eq!(space.slug, "second");
        assert!(std::fs::read_to_string(second.join("Note.md"))
            .unwrap()
            .contains("Kept"));
    }

    #[test]
    fn obsidian_name_links_resolve_for_backlinks_diagnostics_and_renames() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("vault");
        std::fs::create_dir_all(folder.join("Resources/Papers")).unwrap();
        std::fs::create_dir_all(folder.join("Projects/assets")).unwrap();
        std::fs::write(
            folder.join("Resources/Papers/Attention.md"),
            "# Attention\n",
        )
        .unwrap();
        std::fs::write(
            folder.join("Projects/assets/figure.png"),
            [0x89, b'P', b'N', b'G'],
        )
        .unwrap();
        std::fs::write(
            folder.join("Projects/Plan.md"),
            "# Plan\n\nRead [[attention|the paper]] and [[Attention#Results]].\n\n![[figure.png]] [[Nowhere]]\n",
        )
        .unwrap();
        let space = engine.add_space("Vault", "vault", &folder).unwrap();

        let backlinks = engine
            .list_backlinks(&space.slug, "Resources/Papers/Attention.md")
            .unwrap();
        assert_eq!(
            backlinks
                .iter()
                .map(|hit| hit.path.as_str())
                .collect::<Vec<_>>(),
            vec!["Projects/Plan.md"]
        );
        let broken = engine.list_broken_links(&space.slug).unwrap();
        assert_eq!(
            broken
                .iter()
                .map(|link| link.target.as_str())
                .collect::<Vec<_>>(),
            vec!["Nowhere.md"]
        );

        let updated = engine
            .rename_path(
                &space.slug,
                "Resources/Papers/Attention.md",
                "Resources/Papers/Attention Is All You Need.md",
            )
            .unwrap();
        assert_eq!(updated, 1);
        let renamed =
            std::fs::read_to_string(folder.join("Resources/Papers/Attention Is All You Need.md"))
                .unwrap();
        assert!(
            renamed.contains("title: \"Attention Is All You Need\""),
            "{renamed}"
        );
        let plan = std::fs::read_to_string(folder.join("Projects/Plan.md")).unwrap();
        assert!(plan.contains(
            "[[Attention Is All You Need|the paper]] and [[Attention Is All You Need#Results]]"
        ));
        assert_eq!(
            engine
                .list_backlinks(&space.slug, "Resources/Papers/Attention Is All You Need.md")
                .unwrap()
                .len(),
            1
        );
    }

    /// Regression run against a real Obsidian vault. It imports a copy and
    /// exercises listing, search, tasks, attachments and saving; the vault is
    /// only read. Run with:
    /// `COWIKI_REAL_VAULT=/path/to/vault cargo test --lib real_obsidian_vault -- --ignored --nocapture`
    fn git_object_bytes(root: &std::path::Path) -> u64 {
        walkdir::WalkDir::new(root.join(".git/objects"))
            .into_iter()
            .filter_map(Result::ok)
            .filter_map(|entry| entry.metadata().ok())
            .filter(|metadata| metadata.is_file())
            .map(|metadata| metadata.len())
            .sum()
    }

    #[test]
    #[ignore = "needs COWIKI_REAL_VAULT"]
    fn real_obsidian_vault_round_trip() {
        use std::time::Instant;
        let Ok(vault) = std::env::var("COWIKI_REAL_VAULT") else {
            eprintln!("COWIKI_REAL_VAULT is not set; skipping");
            return;
        };
        let vault = std::path::PathBuf::from(vault);
        let fingerprint = |root: &std::path::Path| {
            let mut files = 0usize;
            let mut bytes = 0u64;
            let mut newest = std::time::SystemTime::UNIX_EPOCH;
            let mut stack = vec![root.to_path_buf()];
            while let Some(dir) = stack.pop() {
                for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                    let meta = entry.metadata().unwrap();
                    if meta.is_dir() {
                        stack.push(entry.path());
                    } else {
                        files += 1;
                        bytes += meta.len();
                        newest = newest.max(meta.modified().unwrap());
                    }
                }
            }
            (files, bytes, newest)
        };
        let before = fingerprint(&vault);

        let work = std::env::var("COWIKI_REAL_VAULT_WORKDIR")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::env::temp_dir().join("cowiki-real-vault"));
        let _ = std::fs::remove_dir_all(&work);
        std::fs::create_dir_all(&work).unwrap();
        let engine = LocalEngine::open(&work.join("metadata")).unwrap();

        let started = Instant::now();
        let report = crate::obsidian::scan_vault(&vault).unwrap();
        eprintln!(
            "scan: {:?} — {} notes, {} attachments, {} wikilinks ({} unresolved), {} tasks, {} duplicate names",
            started.elapsed(),
            report.markdown_files,
            report.attachment_files,
            report.wikilinks,
            report.unresolved_links,
            report.task_lines,
            report.duplicate_name_count
        );

        let started = Instant::now();
        let destination = work.join("vault-copy");
        let space = engine
            .import_obsidian_vault(
                "Real vault",
                "real-vault",
                &vault,
                &destination,
                &serde_json::json!({ "features": { "modules": { "journal": true, "tasks": true } } }),
                "---\ntype: Note\ntitle: \"CoWiki Import Report\"\n---\n\n# Report\n",
            )
            .unwrap();
        eprintln!(
            "import (copy + commit + OKF + index): {:?}",
            started.elapsed()
        );
        let git_bytes: u64 = walkdir::WalkDir::new(destination.join(".git"))
            .into_iter()
            .filter_map(Result::ok)
            .filter_map(|entry| entry.metadata().ok())
            .filter(|metadata| metadata.is_file())
            .map(|metadata| metadata.len())
            .sum();
        eprintln!(
            "git history: {} MB ({} large files, {} MB, kept out)",
            git_bytes / 1_048_576,
            report.large_files,
            report.large_file_bytes / 1_048_576
        );
        let repo = Repository::open(&destination).unwrap();
        let mut status = git2::StatusOptions::new();
        status.include_untracked(true).recurse_untracked_dirs(true);
        assert!(
            repo.statuses(Some(&mut status)).unwrap().is_empty(),
            "an imported copy starts with no drafts"
        );

        let started = Instant::now();
        let tree = engine.list_pages(&space.slug).unwrap();
        eprintln!(
            "list_pages: {:?} ({} top-level entries)",
            started.elapsed(),
            tree.len()
        );

        let started = Instant::now();
        let hits = engine.search(&space.slug, "agent", 20).unwrap();
        eprintln!(
            "search: {:?} ({} hits)",
            started.elapsed(),
            hits.keyword.len()
        );
        assert!(!hits.keyword.is_empty());

        let started = Instant::now();
        let sources = engine.task_sources(&space.slug).unwrap();
        eprintln!(
            "task_sources: {:?} ({} files with tasks)",
            started.elapsed(),
            sources.len()
        );

        // Find a note that embeds an image and load that image.
        let image_embed = |text: &str| -> Option<String> {
            text.split("![[").skip(1).find_map(|rest| {
                let target = rest.split([']', '|', '#']).next()?.trim();
                let lower = target.to_lowercase();
                [".png", ".jpg", ".jpeg", ".gif", ".webp", ".svg"]
                    .iter()
                    .any(|extension| lower.ends_with(extension))
                    .then(|| target.to_string())
            })
        };
        let mut checked_asset = false;
        for path in &report.markdown_paths {
            let Ok(text) = std::fs::read_to_string(destination.join(path)) else {
                continue;
            };
            if let Some(target) = image_embed(&text) {
                let started = Instant::now();
                let asset = engine.read_asset(&space.slug, path, &target).unwrap();
                eprintln!(
                    "read_asset: {:?} ({} from {path}, {} bytes)",
                    started.elapsed(),
                    asset.path,
                    asset.bytes.len()
                );
                checked_asset = true;
                break;
            }
        }
        assert!(checked_asset || report.embeds == 0);

        // Save an existing page twice the way the editor does.
        let page_path = report
            .markdown_paths
            .iter()
            .find(|path| path.contains('/'))
            .unwrap()
            .clone();
        let concept = page_path.trim_end_matches(".md").to_string();
        let current = std::fs::read_to_string(destination.join(&page_path)).unwrap();
        for round in 0..2 {
            let started = Instant::now();
            let body = std::fs::read_to_string(destination.join(&page_path)).unwrap();
            let edited = format!("{body}\n- [ ] regression edit {round}\n");
            engine
                .write_page_checked(&space.slug, &concept, &edited, Some(&body), false)
                .unwrap();
            eprintln!("save {round}: {:?} ({page_path})", started.elapsed());
        }
        assert_ne!(
            std::fs::read_to_string(destination.join(&page_path)).unwrap(),
            current
        );
        assert!(engine
            .search(&space.slug, "regression edit", 5)
            .unwrap()
            .keyword
            .iter()
            .any(|hit| hit.path.ends_with(&page_path)));

        // Costs paid on every page view, every minute, or when History opens.
        let started = Instant::now();
        engine.get_page(&space.slug, &concept).unwrap();
        eprintln!("open page: {:?}", started.elapsed());
        let started = Instant::now();
        let backlinks = engine
            .list_backlinks(&space.slug, &page_path)
            .unwrap()
            .len();
        eprintln!(
            "backlinks of one page: {:?} ({backlinks})",
            started.elapsed()
        );
        let started = Instant::now();
        engine.list_backlinks(&space.slug, &page_path).unwrap();
        eprintln!("backlinks again: {:?}", started.elapsed());
        let objects_before = git_object_bytes(&destination);
        let started = Instant::now();
        let diffs = engine.working_diff(&space.slug).unwrap().len();
        eprintln!(
            "working diff (opening the Space): {:?} ({diffs} files)",
            started.elapsed()
        );
        let started = Instant::now();
        engine.working_diff(&space.slug).unwrap();
        eprintln!("working diff again: {:?}", started.elapsed());
        assert!(
            git_object_bytes(&destination) < objects_before + 50 * 1_048_576,
            "opening a Space must not copy attachments into .git"
        );
        let started = Instant::now();
        let search_again = engine
            .search(&space.slug, "agent", 20)
            .unwrap()
            .keyword
            .len();
        eprintln!(
            "search again: {:?} ({search_again} hits)",
            started.elapsed()
        );
        let started = Instant::now();
        let cards = engine.card_sources(&space.slug).unwrap().len();
        eprintln!("card_sources: {:?} ({cards} files)", started.elapsed());
        let started = Instant::now();
        let draft = engine
            .history(&space.slug)
            .unwrap()
            .current_draft
            .changed_files;
        eprintln!(
            "history (draft size): {:?} ({draft} files)",
            started.elapsed()
        );
        let settle = std::time::Duration::from_secs(300);
        let base = Instant::now();
        let started = Instant::now();
        assert!(engine
            .auto_checkpoint_at(&space.slug, settle, base)
            .unwrap()
            .is_none());
        eprintln!("auto checkpoint check: {:?}", started.elapsed());
        let started = Instant::now();
        let saved = engine
            .auto_checkpoint_at(&space.slug, settle, base + settle)
            .unwrap();
        assert!(saved.is_some(), "the settled draft is checkpointed");
        eprintln!("auto checkpoint save: {:?}", started.elapsed());
        let started = Instant::now();
        assert!(engine
            .auto_checkpoint_at(&space.slug, settle, base + settle * 3)
            .unwrap()
            .is_none());
        eprintln!("auto checkpoint check after save: {:?}", started.elapsed());

        // An edit made outside CoWiki (Obsidian, an Agent, git) is picked up.
        let outside = destination.join(&page_path);
        let mut text = std::fs::read_to_string(&outside).unwrap();
        text.push_str("\nexternal-edit-sentinel\n");
        std::fs::write(&outside, text).unwrap();
        assert!(!engine
            .search(&space.slug, "external-edit-sentinel", 5)
            .unwrap()
            .keyword
            .is_empty());

        // Name-style links resolve: only links Obsidian also cannot resolve
        // are reported as broken.
        let started = Instant::now();
        let broken = engine.list_broken_links(&space.slug).unwrap();
        eprintln!(
            "broken links: {} (scan found {} unresolved) in {:?}",
            broken.len(),
            report.unresolved_links,
            started.elapsed()
        );
        for link in broken.iter().take(5) {
            eprintln!("  {} -> {}", link.source_path, link.target);
        }
        std::fs::write(
            work.join("broken-links.txt"),
            broken
                .iter()
                .map(|link| format!("{}\t{}\n", link.source_path, link.target))
                .collect::<String>(),
        )
        .unwrap();

        // Rename the most linked-to page and check every link follows it.
        let target = report
            .markdown_paths
            .iter()
            .filter(|path| !path.ends_with("index.md") && path.contains('/'))
            .map(|path| {
                let count = engine.list_backlinks(&space.slug, path).unwrap().len();
                (count, path.clone())
            })
            .max()
            .unwrap();
        eprintln!("most linked page: {} ({} backlinks)", target.1, target.0);
        let renamed = format!(
            "{}/{} (renamed).md",
            target.1.rsplit_once('/').unwrap().0,
            target.1.rsplit('/').next().unwrap().trim_end_matches(".md")
        );
        let started = Instant::now();
        let updated = engine
            .rename_path(&space.slug, &target.1, &renamed)
            .unwrap();
        eprintln!("rename: {:?}, {updated} pages updated", started.elapsed());
        assert_eq!(
            engine.list_backlinks(&space.slug, &renamed).unwrap().len(),
            target.0
        );
        assert_eq!(
            engine.list_broken_links(&space.slug).unwrap().len(),
            broken.len()
        );

        // Restart: a fresh engine on the same metadata finds the Space and its index.
        drop(engine);
        let reopened = LocalEngine::open(&work.join("metadata")).unwrap();
        assert!(reopened
            .list_spaces()
            .unwrap()
            .iter()
            .any(|space| space.slug == "real-vault"));
        assert!(!reopened
            .search("real-vault", "external-edit-sentinel", 5)
            .unwrap()
            .keyword
            .is_empty());

        assert_eq!(
            fingerprint(&vault),
            before,
            "the original vault must not change"
        );
    }

    #[test]
    fn merging_agent_change_applies_okf_v03_trust_reset_on_human_verified_pages() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("policy.md"),
            "---\ntype: Policy\ntitle: Security Policy\nverified: true\ntrust_tier: human_verified\ngenerated: false\nowner: security\n---\n\n# Security Policy\n\nOriginal human-verified guidance.\n",
        )
        .unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();

        let change = engine
            .create_agent_change_with_identity(&space.slug, "Update security policy", "Codex")
            .unwrap();
        std::fs::write(
            change.worktree_path.join("policy.md"),
            "---\ntype: Policy\ntitle: Security Policy\nverified: true\ntrust_tier: human_verified\ngenerated: false\nowner: security\n---\n\n# Security Policy\n\nAgent-revised guidance.\n",
        )
        .unwrap();

        engine.merge_agent_change(&space.slug, &change.id).unwrap();

        let merged_body = std::fs::read_to_string(folder.join("policy.md")).unwrap();
        let meta = crate::okf::parse_metadata(&merged_body);
        assert!(
            !meta.verified,
            "agent edit must demote verified: true -> false"
        );
        assert_eq!(meta.trust_tier, "agent_draft");
        assert!(meta.generated);
        assert!(merged_body.contains("owner: security"));
        assert!(merged_body.contains("Agent-revised guidance."));
    }

    #[test]
    fn engine_hybrid_search_and_validate_okf_work_across_multi_hop_space() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("kb");
        std::fs::create_dir_all(&folder).unwrap();
        std::fs::write(
            folder.join("service.md"),
            "---\ntype: Architecture\ntitle: Billing Service\nstatus: active\nverified: true\n---\n\n# Billing Service\n\nCharges run through [Ledger Pipeline](ledger.md).\n",
        )
        .unwrap();
        std::fs::write(
            folder.join("ledger.md"),
            "---\ntype: Architecture\ntitle: Ledger Pipeline\nstatus: active\n---\n\n# Ledger Pipeline\n\nIdempotency keys expire after 24 hours per [[Retention Policy]].\n",
        )
        .unwrap();
        std::fs::write(
            folder.join("Retention Policy.md"),
            "---\ntype: Policy\ntitle: Retention Policy\nstatus: active\nverified: true\nstale_after: \"2030-01-01\"\n---\n\n# Retention Policy\n\nAudit records remain immutable for seven years.\n",
        )
        .unwrap();
        let space = engine.add_space("KB", "kb", &folder).unwrap();

        let report = engine
            .validate_okf(&space.slug, Some("2026-11-22"), true)
            .unwrap();
        assert!(report.valid, "expected valid bundle: {report:?}");
        assert_eq!(report.okf_version.as_deref(), Some("0.3"));

        let bundle = engine
            .hybrid_search(
                &space.slug,
                "How long does Billing Service retain audit records?",
                &super::HybridSearchOptions {
                    token_budget: Some(500),
                    max_hops: Some(2),
                    ..Default::default()
                },
            )
            .unwrap();
        assert_eq!(bundle.status, "ok");
        assert!(bundle.tokens_used <= 500);
        let paths: Vec<&str> = bundle
            .evidence
            .iter()
            .map(|item| item.page_path.as_str())
            .collect();
        assert!(paths.contains(&"service.md"));
        assert!(paths.contains(&"ledger.md"));
        assert!(paths.contains(&"Retention Policy.md"));

        // Desktop Cmd+K search returns direct keyword hits plus graph/vector
        // related pages in `semantic` in a single round-trip, never leaking
        // reserved docs or `.cowiki/sources/`.
        let desktop_search = engine.search(&space.slug, "Billing Service", 10).unwrap();
        assert_eq!(desktop_search.keyword.len(), 1);
        assert_eq!(desktop_search.keyword[0].slug, "service");
        let semantic_slugs: Vec<&str> = desktop_search
            .semantic
            .iter()
            .map(|hit| hit.slug.as_str())
            .collect();
        assert!(
            semantic_slugs.contains(&"ledger"),
            "expected linked page 'ledger' in desktop semantic hits, got: {desktop_search:?}"
        );

        let stats = engine.index_stats(&space.slug).unwrap();
        assert_eq!(stats.schema_version, 4);
        assert!(stats.indexed_pages >= 3);
        assert!(stats.knowledge_units >= 3);
        assert!(stats.cached_embeddings >= 3);
        assert!(stats.page_links >= 2);
    }

    fn agent_change_blob(repo: &Repository, refname: &str, path: &str) -> (git2::Oid, Vec<u8>) {
        let commit = repo
            .find_reference(refname)
            .unwrap()
            .peel_to_commit()
            .unwrap();
        let tree = commit.tree().unwrap();
        let entry = tree.get_path(Path::new(path)).unwrap();
        let blob = repo.find_blob(entry.id()).unwrap();
        (entry.id(), blob.content().to_vec())
    }

    #[test]
    fn agent_change_refresh_preserves_raw_crlf_bytes_even_when_head_is_normalized() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        let repo = Repository::open(&folder).unwrap();
        repo.config()
            .unwrap()
            .set_bool("core.autocrlf", true)
            .unwrap();
        let crlf = "---\r\ntype: Note\r\n---\r\n\r\nKeep CRLF.\r\n";
        std::fs::write(folder.join("crlf.md"), crlf).unwrap();
        engine
            .submit(&space.slug, &["crlf.md".to_string()])
            .unwrap();
        // Simulate a HEAD blob normalized to LF while the worktree keeps CRLF:
        // Git reports that file clean under core.autocrlf, so the snapshot must
        // still keep the filesystem bytes. Reusing the HEAD blob would lose them.
        let head = repo.head().unwrap().peel_to_commit().unwrap();
        let head_tree = head.tree().unwrap();
        let normalized = repo.blob(b"---\ntype: Note\n---\n\nKeep CRLF.\n").unwrap();
        let mut builder = repo.treebuilder(Some(&head_tree)).unwrap();
        builder.insert("crlf.md", normalized, 0o100644).unwrap();
        let tree = repo.find_tree(builder.write().unwrap()).unwrap();
        let signature = git2::Signature::now("Test", "test@example.com").unwrap();
        repo.commit(
            Some("HEAD"),
            &signature,
            &signature,
            "normalize",
            &tree,
            &[&head],
        )
        .unwrap();

        let change = engine.create_agent_change(&space.slug, "Codex").unwrap();
        let base = format!("refs/cowiki/agent-bases/{}", change.id);
        let branch = format!("refs/heads/agent/{}", change.id);
        let (base_id, base_bytes) = agent_change_blob(&repo, &base, "crlf.md");
        assert_eq!(base_bytes, crlf.as_bytes());
        for _ in 0..3 {
            engine.list_agent_changes(&space.slug).unwrap();
        }
        let (result_id, result_bytes) = agent_change_blob(&repo, &branch, "crlf.md");
        assert_eq!(result_bytes, crlf.as_bytes());
        assert_eq!(
            result_id, base_id,
            "an untouched page keeps its raw snapshot blob across refreshes"
        );
    }

    #[test]
    fn agent_change_refresh_updates_only_changed_pages() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        let untouched = "# Untouched\n\nStill here.\n";
        let before = "# Page\n\nOriginal text.\n";
        let after = "# Page\n\nModified text.\n";
        std::fs::write(folder.join("untouched.md"), untouched).unwrap();
        std::fs::write(folder.join("page.md"), before).unwrap();
        engine
            .submit(
                &space.slug,
                &["untouched.md".to_string(), "page.md".to_string()],
            )
            .unwrap();
        let change = engine.create_agent_change(&space.slug, "Codex").unwrap();
        // The worktree keeps the exact raw bytes the snapshot captured; submit
        // may have added generated frontmatter, so read the expected bytes here.
        let untouched_raw = std::fs::read(change.worktree_path.join("untouched.md")).unwrap();
        engine.list_agent_changes(&space.slug).unwrap();
        let base = format!("refs/cowiki/agent-bases/{}", change.id);
        let branch = format!("refs/heads/agent/{}", change.id);
        let (untouched_id, base_untouched) =
            agent_change_blob(&repo_for(&folder), &base, "untouched.md");
        assert_eq!(base_untouched, untouched_raw);
        let (old_page_id, _) = agent_change_blob(&repo_for(&folder), &branch, "page.md");

        // Give the filesystem a different timestamp before the same-segment edit.
        std::thread::sleep(Duration::from_millis(30));
        std::fs::write(change.worktree_path.join("page.md"), after).unwrap();
        engine.list_agent_changes(&space.slug).unwrap();

        let repo = repo_for(&folder);
        let (new_untouched_id, untouched_bytes) = agent_change_blob(&repo, &branch, "untouched.md");
        let (new_page_id, page_bytes) = agent_change_blob(&repo, &branch, "page.md");
        assert_eq!(new_untouched_id, untouched_id);
        assert_eq!(untouched_bytes, untouched_raw);
        assert_eq!(page_bytes, after.as_bytes());
        assert_ne!(new_page_id, old_page_id);
    }

    fn repo_for(folder: &std::path::Path) -> Repository {
        Repository::open(folder).unwrap()
    }

    #[test]
    #[ignore = "manual performance check: 1,000-page Agent Change refresh"]
    fn snapshot_refresh_reuses_unchanged_blobs_for_a_large_space() {
        let temp = tempfile::tempdir().unwrap();
        let engine = LocalEngine::open(&temp.path().join("metadata")).unwrap();
        let folder = temp.path().join("notes");
        std::fs::create_dir_all(&folder).unwrap();
        let space = engine.add_space("Notes", "notes", &folder).unwrap();
        let mut paths = Vec::new();
        for index in 0..1000 {
            let path = format!("page-{index:04}.md");
            std::fs::write(
                folder.join(&path),
                format!("# Page {index}\n\nBody {index}.\n"),
            )
            .unwrap();
            paths.push(path);
        }
        engine.submit(&space.slug, &paths).unwrap();
        let change = engine.create_agent_change(&space.slug, "Codex").unwrap();
        engine.list_agent_changes(&space.slug).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        std::fs::write(
            change.worktree_path.join("page-0000.md"),
            "# Page 0\n\nEdited.\n",
        )
        .unwrap();
        let mut times = Vec::new();
        for _ in 0..11 {
            let start = std::time::Instant::now();
            engine.list_agent_changes(&space.slug).unwrap();
            times.push(start.elapsed());
        }
        times.sort();
        eprintln!(
            "snapshot refresh median: {:?} (min {:?}, max {:?})",
            times[times.len() / 2],
            times[0],
            times[times.len() - 1]
        );
    }
}
