//! Release check: notice a newer version tag and say so, once; and
//! `abacus update`, which installs it.
//!
//! Nothing else tells you a release happened. A background check on startup
//! compares the running version with the newest tag on GitHub and, when it is
//! behind, leaves one line in the transcript. The check never downloads or
//! installs anything — updating stays the user's decision and the user's
//! command, `abacus update`.
//!
//! It is deliberately quiet: a cached result means at most one request a day,
//! a failure is silent (offline, rate-limited, or behind a firewall is not
//! something to nag about), and the whole thing is off when
//! `check_updates = false`.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

/// Public tag list. Tags, not releases: a repository that tags without
/// publishing a release still reports its versions here.
const TAGS_URL: &str = "https://api.github.com/repos/empero-org/abacus/tags";
/// How long a check result is trusted before asking again.
const CACHE_HOURS: i64 = 24;
/// The check must never delay startup.
const TIMEOUT: Duration = Duration::from_secs(5);
/// Only the newest handful of tags matter, and this bounds the response.
const TAGS_PER_PAGE: usize = 20;
/// Redirects to the newest release's page, whose URL ends in its tag.
const RELEASES_URL: &str = "https://github.com/empero-org/abacus/releases/latest";
/// Where the installers live. `abacus update` runs the one a fresh install
/// runs, so an update is exactly a new install of the newest release.
const INSTALLER_HOST: &str = "https://abacus.empero.org";

/// A version that is newer than the one running.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Available {
    pub version: String,
    pub current: String,
}

impl Available {
    /// The one line the user sees.
    pub fn message(&self) -> String {
        self.message_for(running_in_nix_store())
    }

    fn message_for(&self, nix_store: bool) -> String {
        // Kept short enough to sit on one line of the transcript.
        if nix_store {
            format!("Abacus {} is available (you are on {}) — update it with Nix", self.version, self.current)
        } else {
            format!("Abacus {} is available (you are on {}) — run `abacus update`", self.version, self.current)
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Cache {
    /// RFC 3339 timestamp of the last successful check.
    checked_at: Option<String>,
    /// Newest tag seen, whether or not it was newer than the running build.
    latest: Option<String>,
}

impl Cache {
    fn seen(latest: &str, at: chrono::DateTime<chrono::Utc>) -> Self {
        Self { checked_at: Some(at.to_rfc3339()), latest: Some(latest.to_owned()) }
    }

    /// Whether the last check is recent enough to answer from.
    fn fresh(&self) -> bool {
        self.checked_at.as_deref().and_then(|stamp| chrono::DateTime::parse_from_rfc3339(stamp).ok()).is_some_and(
            |stamp| {
                chrono::Utc::now().signed_duration_since(stamp.with_timezone(&chrono::Utc))
                    < chrono::Duration::hours(CACHE_HOURS)
            },
        )
    }
}

/// Check for a newer tag. `Ok(None)` means up to date (or checked recently and
/// found nothing); every failure is an `Err` the caller is expected to drop.
pub async fn check(cache_file: &Path, current: &str) -> Result<Option<Available>> {
    check_against(TAGS_URL, cache_file, current).await
}

/// `check` with the endpoint spelled out, so the fetch-and-pick path can be
/// driven against a local server. A parameter rather than an environment
/// variable: tests run in parallel threads of one process, and a global would
/// race between them.
pub async fn check_against(tags_url: &str, cache_file: &Path, current: &str) -> Result<Option<Available>> {
    let cache: Cache = crate::config::read_json(cache_file);
    let latest = if cache.fresh() {
        // Answer from cache rather than asking again — but still compare, so a
        // rebuild onto an older binary is still reported within the day.
        match cache.latest {
            Some(latest) => latest,
            None => return Ok(None),
        }
    } else {
        let latest = newest_tag(tags_url).await?;
        crate::config::write_json(cache_file, &Cache::seen(&latest, chrono::Utc::now()));
        latest
    };

    Ok(is_newer(&latest, current).then(|| Available { version: latest, current: current.to_owned() }))
}

async fn newest_tag(tags_url: &str) -> Result<String> {
    #[derive(Deserialize)]
    struct Tag {
        name: String,
    }
    let client = reqwest::Client::builder()
        .timeout(TIMEOUT)
        // GitHub rejects requests without one.
        .user_agent(concat!("abacus-agent/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("build http client")?;
    let tags: Vec<Tag> = client
        .get(format!("{tags_url}?per_page={TAGS_PER_PAGE}"))
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .context("fetch tags")?
        .error_for_status()
        .context("tag list")?
        .json()
        .await
        .context("parse tags")?;
    // Tag order is not guaranteed to be semantic, so pick the highest rather
    // than the first.
    tags.iter()
        .filter_map(|tag| parse_version(&tag.name).map(|parsed| (parsed, tag.name.clone())))
        .max_by_key(|(parsed, _)| *parsed)
        .map(|(_, name)| name)
        .context("no version tags")
}

/// `abacus update`: run the official installer for the newest release. It
/// replaces this binary, and updates the desktop app when that is installed
/// (or installs it, with `desktop`). `check` only reports.
pub async fn run(desktop: bool, check: bool) -> Result<()> {
    let current = env!("CARGO_PKG_VERSION");
    let nix_store = running_in_nix_store();
    if check {
        let latest = newest_available().await?;
        if is_newer(&latest, current) {
            let version = latest.trim_start_matches('v');
            if nix_store {
                println!("Abacus {version} is available (you are on {current}). Update it with Nix.");
            } else {
                println!("Abacus {version} is available (you are on {current}). Run `abacus update`.");
            }
        } else {
            println!("Abacus {current} is the newest release.");
        }
        return Ok(());
    }

    if nix_store {
        if desktop {
            bail!(
                "Abacus is installed in the Nix store, which does not manage the desktop app; download the desktop installer from https://github.com/empero-org/abacus-desktop/releases/latest."
            );
        }
        bail!("Abacus is installed in the Nix store; update it with Nix instead.");
    }

    let windows = cfg!(windows);
    let name = if windows { "install.ps1" } else { "install.sh" };
    let script = fetch_installer(&format!("{INSTALLER_HOST}/{name}")).await?;
    let path = std::env::temp_dir().join(format!("abacus-{}-{name}", std::process::id()));
    std::fs::write(&path, script).with_context(|| format!("write {}", path.display()))?;

    let mut command = if windows {
        let mut command = std::process::Command::new("powershell");
        command.args(["-NoProfile", "-ExecutionPolicy", "Bypass", "-File"]).arg(&path);
        command.arg(if desktop { "-Desktop" } else { "-Update" });
        command
    } else {
        let mut command = std::process::Command::new("sh");
        command.arg(&path).arg(if desktop { "--desktop" } else { "--update" });
        command
    };
    // Replace this binary where it is, unless cargo or a build put it there:
    // those stay cargo's, and the release goes where the installer puts it.
    if let Some(directory) = install_dir() {
        command.env("ABACUS_INSTALL_DIR", directory);
    }
    let status = command.status().with_context(|| format!("run the installer ({name})"));
    let _ = std::fs::remove_file(&path);
    let status = status?;
    if !status.success() {
        bail!("the installer did not finish ({status})");
    }
    Ok(())
}

/// The newest version someone can move to. A published release is what
/// `/releases/latest` names; a tag that is newer than that release still
/// counts, because a release workflow can fail after the tag is pushed
/// (v0.8.0's macOS runner was never acquired, so GitHub kept calling v0.7.9
/// latest). Either source alone is enough when the other is down.
async fn newest_available() -> Result<String> {
    let release = latest_release().await;
    let tag = newest_tag(TAGS_URL).await;
    match (release, tag) {
        (Ok(release), Ok(tag)) => Ok(if is_newer(&tag, &release) { tag } else { release }),
        (Ok(release), Err(_)) => Ok(release),
        (Err(_), Ok(tag)) => Ok(tag),
        (Err(release), Err(tag)) => Err(release).context(tag),
    }
}

/// The newest release's tag, from where github.com/…/releases/latest
/// redirects: unlike the API, that has no hourly allowance to run out of.
async fn latest_release() -> Result<String> {
    let client = reqwest::Client::builder()
        .timeout(TIMEOUT)
        .user_agent(concat!("abacus-agent/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("build http client")?;
    let response = client
        .head(RELEASES_URL)
        .send()
        .await
        .context("fetch the latest release")?
        .error_for_status()
        .context("latest release")?;
    tag_from_release_url(response.url().as_str()).context("no release tag in the redirect")
}

fn tag_from_release_url(url: &str) -> Option<String> {
    let (_, tag) = url.rsplit_once("/releases/tag/")?;
    let tag = tag.trim_end_matches('/');
    (!tag.is_empty() && !tag.contains('/')).then(|| tag.to_owned())
}

async fn fetch_installer(url: &str) -> Result<String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .user_agent(concat!("abacus-agent/", env!("CARGO_PKG_VERSION")))
        .build()
        .context("build http client")?;
    client
        .get(url)
        .send()
        .await
        .with_context(|| format!("download {url}"))?
        .error_for_status()
        .with_context(|| format!("download {url}"))?
        .text()
        .await
        .with_context(|| format!("read {url}"))
}

/// The directory of the running binary, after resolving symlinks on Unix.
fn executable_dir() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    // Through a symlink to the real file. Not on Windows, where this gives a
    // `\\?\` path the installer would have to unpick.
    #[cfg(not(windows))]
    let exe = exe.canonicalize().ok()?;
    exe.parent().map(Path::to_path_buf)
}

/// The directory of the running binary, when an update should land there.
fn install_dir() -> Option<PathBuf> {
    let directory = executable_dir()?;
    (!managed_elsewhere(&directory)).then_some(directory)
}

/// A binary cargo installed or built, or one living in the read-only Nix
/// store: `cargo install` owns `~/.cargo/bin`, and a `target/` directory is a
/// build tree.
fn managed_elsewhere(directory: &Path) -> bool {
    directory.ends_with(".cargo/bin")
        || directory.components().any(|component| component.as_os_str() == "target")
        || in_nix_store(directory)
}

/// A binary installed into the read-only Nix store.
pub(crate) fn in_nix_store(directory: &Path) -> bool {
    directory.starts_with("/nix/store")
}

/// Whether the running binary lives in the read-only Nix store.
fn running_in_nix_store() -> bool {
    executable_dir().is_some_and(|directory| in_nix_store(&directory))
}

/// `v1.2.3`, `1.2.3`, `abacus-1.2.3` — anything with three dotted numbers in
/// it. Trailing pre-release text is ignored, and so is a tag without numbers.
fn parse_version(tag: &str) -> Option<(u64, u64, u64)> {
    let digits = tag.trim_start_matches(|c: char| !c.is_ascii_digit());
    let mut parts = digits
        .split(|c: char| !c.is_ascii_digit())
        .filter(|part| !part.is_empty())
        .map(|part| part.parse::<u64>().ok());
    let major = parts.next()??;
    let minor = parts.next().flatten().unwrap_or(0);
    let patch = parts.next().flatten().unwrap_or(0);
    Some((major, minor, patch))
}

fn is_newer(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(candidate), Some(current)) => candidate > current,
        // An unparseable version is not evidence of anything.
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_parse_out_of_the_shapes_tags_come_in() {
        assert_eq!(parse_version("v0.6.0"), Some((0, 6, 0)));
        assert_eq!(parse_version("0.6.0"), Some((0, 6, 0)));
        assert_eq!(parse_version("abacus-1.2.3"), Some((1, 2, 3)));
        assert_eq!(parse_version("v1.2"), Some((1, 2, 0)));
        assert_eq!(parse_version("v2.0.0-rc.1"), Some((2, 0, 0)));
        assert_eq!(parse_version("nightly"), None);
    }

    #[test]
    fn newer_is_compared_numerically_not_lexically() {
        assert!(is_newer("v0.10.0", "0.9.0"), "10 > 9, not \"10\" < \"9\"");
        assert!(is_newer("v1.0.0", "0.6.0"));
        assert!(!is_newer("v0.6.0", "0.6.0"), "the same version is not news");
        assert!(!is_newer("v0.5.0", "0.6.0"), "nor is an older one");
        // A tag nobody can parse never triggers a nag.
        assert!(!is_newer("nightly", "0.6.0"));
        assert!(!is_newer("v9.9.9", "not-a-version"));
    }

    #[test]
    fn a_fresh_cache_answers_without_a_request() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("update.json");
        crate::config::write_json(&file, &Cache::seen("v9.9.9", chrono::Utc::now()));
        // The URL is unreachable in tests; a result proves nothing was fetched.
        let found = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(check(&file, "0.6.0"))
            .unwrap();
        assert_eq!(found.map(|found| found.version).as_deref(), Some("v9.9.9"));
    }

    #[test]
    fn a_stale_cache_is_not_trusted() {
        let checked = chrono::Utc::now() - chrono::Duration::hours(CACHE_HOURS + 1);
        assert!(!Cache::seen("v9.9.9", checked).fresh(), "a day-old check is asked again");
    }

    #[test]
    fn a_newer_tag_beats_an_older_published_release() {
        // A release workflow can fail after the tag exists. The version check
        // must not keep reporting the last successful release as newest.
        let release = "v0.7.9";
        let tag = "v0.8.0";
        let latest = if is_newer(tag, release) { tag } else { release };
        assert_eq!(latest, "v0.8.0");
        assert!(!is_newer(release, tag));
    }

    #[test]
    fn the_release_redirect_names_the_tag() {
        let tag = tag_from_release_url("https://github.com/empero-org/abacus/releases/tag/v0.7.0");
        assert_eq!(tag.as_deref(), Some("v0.7.0"));
        // No release yet: GitHub answers with the releases list instead.
        assert_eq!(tag_from_release_url("https://github.com/empero-org/abacus/releases"), None);
    }

    #[test]
    fn an_update_leaves_cargo_builds_to_cargo() {
        assert!(managed_elsewhere(Path::new("/home/me/.cargo/bin")));
        assert!(managed_elsewhere(Path::new("/home/me/abacus/target/release")));
        assert!(!managed_elsewhere(Path::new("/home/me/.local/bin")));
        assert!(!managed_elsewhere(Path::new("/usr/local/bin")));
    }

    #[test]
    fn nix_store_binaries_are_recognised() {
        let store_bin = Path::new("/nix/store/00000000000000000000000000000000-abacus-0.8.6/bin");
        assert!(in_nix_store(store_bin));
        assert!(managed_elsewhere(store_bin));
        assert!(!in_nix_store(Path::new("/nix/storefront/bin")));
        assert!(!in_nix_store(Path::new("/usr/local/bin")));
    }

    #[test]
    fn the_message_names_both_versions() {
        let available = Available { version: "v0.7.0".into(), current: "0.6.0".into() };
        let standard = available.message_for(false);
        assert!(standard.contains("v0.7.0") && standard.contains("0.6.0") && standard.contains("abacus update"));
        let nix = available.message_for(true);
        assert!(
            nix.contains("v0.7.0") && nix.contains("0.6.0") && nix.contains("Nix") && !nix.contains("abacus update")
        );
    }
}
