//! Optional, read-only discovery. Never accept a repository or credentials from
//! the WebView. A Space may have an arbitrary, untrusted git configuration.
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

#[derive(serde::Serialize)]
pub struct TaskMembers {
    viewer: String,
    members: Vec<String>,
}

fn github_repo(url: &str) -> Option<&str> {
    let path = url
        .strip_prefix("git@github.com:")
        .or_else(|| url.strip_prefix("https://github.com/"))
        .or_else(|| url.strip_prefix("ssh://git@github.com/"))?
        .trim_end_matches('/');
    let path = path.strip_suffix(".git").unwrap_or(path);
    let (owner, repo) = path.split_once('/')?;
    for part in [owner, repo] {
        if matches!(part, "" | "." | "..")
            || !part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        {
            return None;
        }
    }
    Some(path)
}

pub fn discover(root: &Path) -> Result<TaskMembers, String> {
    let repo = git2::Repository::open(root).map_err(|_| "origin")?;
    let remote = repo.find_remote("origin").map_err(|_| "origin")?;
    let name = remote.url().and_then(github_repo).ok_or("origin")?;
    let gh = crate::terminal::resolve_named_executable("gh").ok_or("cli")?;
    let read = |args: &[&str]| -> Result<String, String> {
        let mut cmd = crate::quiet_command::quiet(&gh);
        cmd.args(["api", "--hostname", "github.com", "--method", "GET"])
            .args(args)
            .env("GH_PROMPT_DISABLED", "1")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        let output = crate::terminal::run_command_with_timeout(
            cmd,
            Duration::from_secs(15),
            "timeout".into(),
        )
        .map_err(|_| "github")?;
        if !output.status.success() {
            return Err("github".into());
        }
        String::from_utf8(output.stdout).map_err(|_| "github".into())
    };
    let viewer = read(&["user", "--jq", ".login"])?.trim().to_string();
    let members = read(&[
        &format!("repos/{name}/collaborators?per_page=100"),
        "--paginate",
        "--jq",
        ".[].login",
    ])?
    .lines()
    .map(str::to_string)
    .collect();
    Ok(TaskMembers { viewer, members })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_only_github_dot_com_repository_origins() {
        for url in [
            "git@github.com:team/notes.git",
            "ssh://git@github.com/team/notes.git",
            "https://github.com/team/notes/",
        ] {
            assert_eq!(github_repo(url), Some("team/notes"));
        }
        for url in [
            "https://github.com.example/team/notes",
            "https://example.org/team/notes",
            "https://github.com/../other",
            "git@github.com:team/notes?x",
            "git@github.com:team/notes/contents",
            "https://github.com/a/b%2Fc",
            "https://github.com//notes",
            "https://token@github.com/team/notes.git",
        ] {
            assert_eq!(github_repo(url), None);
        }
    }
}
