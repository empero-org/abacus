//! What a turn did to the workspace through the file tools, kept so the
//! person can see it once the turn ends and take it back.
//!
//! The file tools tell the turn's [`Journal`] about a path before they first
//! change it, and it keeps what was there. When the turn ends, that is
//! compared with what is there now: lines added and removed per file, which a
//! front end shows under the turn, and a checkpoint on disk with both sides of
//! every file, which shows the turn's own diff and undoes it. What commands
//! change (`bash`, `run_python`) is not seen.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use similar::{ChangeTag, TextDiff};

/// Largest file a checkpoint keeps a copy of.
const MAX_FILE: u64 = 16 * 1024 * 1024;
/// Most a turn keeps across all its files.
const MAX_TURN: u64 = 128 * 1024 * 1024;
/// Most files a recursive delete or move keeps one by one.
const MAX_FILES: usize = 2_000;
/// Checkpoints kept per session; the oldest go first.
const KEEP: usize = 50;

/// The field a history message carries a turn's edits in. Such a message is
/// for the transcript; the model never reads it.
pub const MARKER_FIELD: &str = "edits";

/// Where a turn's file changes are recorded while it runs. The default
/// records nothing: a turn whose front end does not show edits pays nothing.
#[derive(Clone, Default)]
pub struct Journal(Arc<Mutex<Option<Recording>>>);

impl std::fmt::Debug for Journal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let files = self.0.lock().unwrap().as_ref().map(|recording| recording.before.len());
        f.debug_struct("Journal").field("files", &files).finish()
    }
}

struct Recording {
    root: PathBuf,
    /// `root`, resolved, for paths the tools hand over resolved.
    canonical: Option<PathBuf>,
    /// What each path held before the turn first changed it, by
    /// workspace-relative path.
    before: BTreeMap<String, Kept>,
    /// Folders that were not there before the turn, which undoing it takes
    /// away again once they are empty.
    folders: BTreeSet<String>,
    kept: u64,
}

/// One side of a file.
#[derive(Clone, Debug, PartialEq)]
enum Kept {
    Missing,
    File(Vec<u8>),
    /// Too large to keep, or not a file: shown, but not undone. Its hash,
    /// when it could be read, says whether it changed.
    Lost(Option<String>),
}

/// What a turn did to one file.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FileChange {
    pub path: String,
    /// `added`, `modified` or `deleted`.
    pub status: String,
    pub added: usize,
    pub removed: usize,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub binary: bool,
}

/// What a turn changed, under the checkpoint that can show and undo it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct TurnEdits {
    pub checkpoint: String,
    pub files: Vec<FileChange>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub undone: bool,
}

impl TurnEdits {
    /// The history message that keeps these edits with the conversation, so a
    /// reopened thread shows them where the turn ended.
    pub fn marker(&self) -> Value {
        json!({"role": "system", "content": "", MARKER_FIELD: self})
    }

    /// The edits `message` keeps, if it is their marker.
    pub fn marked_by(message: &Value) -> Option<Self> {
        if message["role"] != "system" {
            return None;
        }
        serde_json::from_value(message.get(MARKER_FIELD)?.clone()).ok()
    }

    /// The transcript item a front end draws them as.
    pub fn item(&self, id: &str) -> Value {
        json!({
            "id": id,
            "type": "fileEdits",
            "checkpoint": self.checkpoint,
            "files": self.files,
            "undone": self.undone,
        })
    }
}

impl Journal {
    /// A journal that records, for a turn on `root`.
    pub fn recording(root: PathBuf) -> Self {
        let canonical = root.canonicalize().ok();
        Self(Arc::new(Mutex::new(Some(Recording {
            root,
            canonical,
            before: BTreeMap::new(),
            folders: BTreeSet::new(),
            kept: 0,
        }))))
    }

    /// Keep what `path` holds, unless this turn already did: a file tool is
    /// about to change it. A directory keeps each file under it.
    pub fn before(&self, path: &Path) {
        if let Some(recording) = self.0.lock().unwrap().as_mut() {
            recording.keep_tree(path);
        }
    }

    /// Keep both ends of a move: what `source` holds, and what each file of
    /// it will replace under `destination`.
    pub fn before_move(&self, source: &Path, destination: &Path) {
        let mut guard = self.0.lock().unwrap();
        let Some(recording) = guard.as_mut() else { return };
        recording.keep_tree(source);
        if destination.exists() {
            recording.keep_tree(destination);
        }
        if source.is_dir() && !source.is_symlink() {
            for file in files_under(source) {
                if let Ok(rest) = file.strip_prefix(source) {
                    recording.keep(&destination.join(rest));
                }
            }
        } else {
            recording.keep(destination);
        }
    }

    /// Stop recording, and save what the turn changed as a checkpoint under
    /// `dir`, with the `prompt` that asked for it. None when it changed nothing.
    pub fn finish(&self, dir: &Path, prompt: &str) -> Result<Option<TurnEdits>> {
        let Some(recording) = self.0.lock().unwrap().take() else { return Ok(None) };
        let mut files = Vec::new();
        let mut entries = Vec::new();
        for (path, before) in recording.before {
            let now = recording.root.join(&path);
            let after = read_side(&now);
            // A directory now: the files under it are what changed.
            if before == after || (now.is_dir() && !now.is_symlink()) {
                continue;
            }
            let change = change(&path, &before, &after);
            files.push(change.clone());
            entries.push((change, before, after));
        }
        if files.is_empty() {
            return Ok(None);
        }
        let checkpoint = new_id();
        save(dir, &checkpoint, entries, recording.folders.into_iter().collect(), prompt)?;
        prune(dir);
        Ok(Some(TurnEdits { checkpoint, files, undone: false }))
    }
}

impl Recording {
    fn relative(&self, path: &Path) -> Option<String> {
        let rest = path
            .strip_prefix(&self.root)
            .ok()
            .or_else(|| self.canonical.as_ref().and_then(|root| path.strip_prefix(root).ok()))?;
        let rest = rest.to_str()?.replace('\\', "/");
        (!rest.is_empty()).then_some(rest)
    }

    fn keep_tree(&mut self, path: &Path) {
        if path.is_dir() && !path.is_symlink() {
            for file in files_under(path) {
                self.keep(&file);
            }
        } else {
            self.keep(path);
        }
    }

    fn keep(&mut self, path: &Path) {
        let Some(relative) = self.relative(path) else { return };
        if self.before.contains_key(&relative) {
            return;
        }
        let kept = match fs::symlink_metadata(path) {
            Err(_) => {
                let mut folder = path.parent();
                while let Some(missing) = folder.filter(|folder| !folder.exists()) {
                    self.folders.extend(self.relative(missing));
                    folder = missing.parent();
                }
                Kept::Missing
            }
            Ok(meta) if !meta.is_file() => Kept::Lost(None),
            Ok(meta) if meta.len() > MAX_FILE || self.kept + meta.len() > MAX_TURN => Kept::Lost(hash_file(path)),
            Ok(meta) => match fs::read(path) {
                Ok(bytes) => {
                    self.kept += meta.len();
                    Kept::File(bytes)
                }
                Err(_) => Kept::Lost(None),
            },
        };
        self.before.insert(relative, kept);
    }
}

/// The files under `dir`, as many as a turn keeps.
fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut pending = vec![dir.to_path_buf()];
    while let Some(dir) = pending.pop() {
        let Ok(entries) = fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => pending.push(path),
                Ok(_) => files.push(path),
                Err(_) => {}
            }
            if files.len() >= MAX_FILES {
                return files;
            }
        }
    }
    files
}

fn read_side(path: &Path) -> Kept {
    match fs::symlink_metadata(path) {
        Err(_) => Kept::Missing,
        Ok(meta) if !meta.is_file() => Kept::Lost(None),
        Ok(meta) if meta.len() > MAX_FILE => Kept::Lost(hash_file(path)),
        Ok(_) => fs::read(path).map(Kept::File).unwrap_or(Kept::Lost(None)),
    }
}

/// What happened to `path`, from `before` to `after`, which differ.
fn change(path: &str, before: &Kept, after: &Kept) -> FileChange {
    let status = match (before, after) {
        (Kept::Missing, _) => "added",
        (_, Kept::Missing) => "deleted",
        _ => "modified",
    };
    let text = |side: &Kept| match side {
        Kept::Missing => Some(String::new()),
        Kept::File(bytes) => String::from_utf8(bytes.clone()).ok(),
        Kept::Lost(_) => None,
    };
    let (added, removed, binary) = match (text(before), text(after)) {
        (Some(old), Some(new)) => {
            let (added, removed) = count_lines(&old, &new);
            (added, removed, false)
        }
        _ => (0, 0, true),
    };
    FileChange { path: path.to_owned(), status: status.to_owned(), added, removed, binary }
}

fn count_lines(old: &str, new: &str) -> (usize, usize) {
    let diff = TextDiff::from_lines(old, new);
    diff.iter_all_changes().fold((0, 0), |(added, removed), change| match change.tag() {
        ChangeTag::Insert => (added + 1, removed),
        ChangeTag::Delete => (added, removed + 1),
        ChangeTag::Equal => (added, removed),
    })
}

/// Sortable by when it was made, so the oldest go first.
fn new_id() -> String {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    format!("{}-{}", chrono::Utc::now().format("%Y%m%dT%H%M%S%3f"), &suffix[..8])
}

// ---- on disk ----------------------------------------------------------------
//
// `<dir>/<checkpoint>.json` lists each file's two sides; the contents live in
// `<dir>/blobs/<sha256>`, shared between checkpoints.

#[derive(Serialize, Deserialize)]
struct Manifest {
    #[serde(default, skip_serializing_if = "String::is_empty")]
    prompt: String,
    files: Vec<Entry>,
    /// Folders the turn made, by workspace-relative path.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    folders: Vec<String>,
    #[serde(default)]
    undone: bool,
}

#[derive(Serialize, Deserialize)]
struct Entry {
    path: String,
    before: Side,
    after: Side,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    change: Option<FileChange>,
    /// This file alone was put back.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    undone: bool,
}

impl Manifest {
    fn is_undone(&self) -> bool {
        self.undone || self.files.iter().all(|entry| entry.undone)
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum Side {
    Missing,
    /// Kept in `blobs/<hash>`.
    Kept {
        hash: String,
    },
    /// Not kept: its hash alone, which says whether it changed since.
    Hashed {
        hash: String,
    },
    /// Neither kept nor hashed.
    Lost,
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn hash_file(path: &Path) -> Option<String> {
    let mut file = fs::File::open(path).ok()?;
    let mut hasher = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    loop {
        let read = file.read(&mut buffer).ok()?;
        if read == 0 {
            return Some(format!("{:x}", hasher.finalize()));
        }
        hasher.update(&buffer[..read]);
    }
}

fn save(
    dir: &Path,
    checkpoint: &str,
    entries: Vec<(FileChange, Kept, Kept)>,
    folders: Vec<String>,
    prompt: &str,
) -> Result<()> {
    let blobs = dir.join("blobs");
    fs::create_dir_all(&blobs).with_context(|| format!("could not create {}", blobs.display()))?;
    let store = |kept: Kept| -> Result<Side> {
        Ok(match kept {
            Kept::Missing => Side::Missing,
            Kept::File(bytes) => {
                let hash = hash(&bytes);
                let blob = blobs.join(&hash);
                if !blob.exists() {
                    crate::config::atomic_write(&blob, &bytes, true)?;
                }
                Side::Kept { hash }
            }
            Kept::Lost(hash) => hash.map_or(Side::Lost, |hash| Side::Hashed { hash }),
        })
    };
    let mut files = Vec::new();
    for (change, before, after) in entries {
        let (path, before, after) = (change.path.clone(), store(before)?, store(after)?);
        files.push(Entry { path, before, after, change: Some(change), undone: false });
    }
    let prompt = crate::text::clip(&crate::text::squeeze(prompt), 160, "…");
    write_manifest(&dir.join(format!("{checkpoint}.json")), &Manifest { prompt, files, folders, undone: false })
}

fn write_manifest(path: &Path, manifest: &Manifest) -> Result<()> {
    crate::config::atomic_write(path, &serde_json::to_vec_pretty(manifest)?, true)
}

/// Keep the newest checkpoints, and the contents they still use.
fn prune(dir: &Path) {
    let mut manifests = manifests(dir);
    if manifests.len() <= KEEP {
        return;
    }
    manifests.sort();
    let (old, kept) = manifests.split_at(manifests.len() - KEEP);
    for path in old {
        let _ = fs::remove_file(path);
    }
    let mut used = HashSet::new();
    for path in kept {
        let Ok(manifest) = load(path) else { continue };
        for entry in manifest.files {
            for side in [entry.before, entry.after] {
                if let Side::Kept { hash } = side {
                    used.insert(hash);
                }
            }
        }
    }
    let Ok(blobs) = fs::read_dir(dir.join("blobs")) else { return };
    for blob in blobs.flatten() {
        if !used.contains(blob.file_name().to_string_lossy().as_ref()) {
            let _ = fs::remove_file(blob.path());
        }
    }
}

fn manifests(dir: &Path) -> Vec<PathBuf> {
    let Ok(entries) = fs::read_dir(dir) else { return Vec::new() };
    entries
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| path.extension().is_some_and(|ext| ext == "json"))
        .collect()
}

fn manifest_path(dir: &Path, checkpoint: &str) -> Result<PathBuf> {
    if checkpoint.is_empty() || !checkpoint.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        bail!("not a checkpoint: {checkpoint}");
    }
    let path = dir.join(format!("{checkpoint}.json"));
    if !path.exists() {
        bail!("that turn's edits are not kept on this computer");
    }
    Ok(path)
}

fn load(path: &Path) -> Result<Manifest> {
    Ok(serde_json::from_slice(&fs::read(path)?)?)
}

fn blob(dir: &Path, side: &Side) -> Option<Vec<u8>> {
    match side {
        Side::Missing => Some(Vec::new()),
        Side::Kept { hash } => fs::read(dir.join("blobs").join(hash)).ok(),
        Side::Hashed { .. } | Side::Lost => None,
    }
}

/// One side of a file as it was recorded, as far as it was kept.
fn kept(dir: &Path, side: &Side) -> Kept {
    match (side, blob(dir, side)) {
        (Side::Missing, _) => Kept::Missing,
        (_, Some(bytes)) => Kept::File(bytes),
        _ => Kept::Lost(None),
    }
}

/// What the turn under `checkpoint` changed, `only` in one file or in all, as
/// a unified diff with git's headers. A file without text on both sides is
/// named, not shown.
pub fn diff(dir: &Path, checkpoint: &str, only: Option<&str>) -> Result<String> {
    let manifest = load(&manifest_path(dir, checkpoint)?)?;
    let mut out = String::new();
    for entry in manifest.files.into_iter().filter(|entry| only.is_none_or(|only| only == entry.path)) {
        let path = &entry.path;
        out.push_str(&format!("diff --git a/{path} b/{path}\n"));
        let old = blob(dir, &entry.before).and_then(|bytes| String::from_utf8(bytes).ok());
        let new = blob(dir, &entry.after).and_then(|bytes| String::from_utf8(bytes).ok());
        let (Some(old), Some(new)) = (old, new) else {
            out.push_str(&format!("Binary files a/{path} and b/{path} differ\n"));
            continue;
        };
        let from = if entry.before == Side::Missing { "/dev/null".to_owned() } else { format!("a/{path}") };
        let to = if entry.after == Side::Missing { "/dev/null".to_owned() } else { format!("b/{path}") };
        if entry.before == Side::Missing {
            out.push_str("new file mode 100644\n");
        } else if entry.after == Side::Missing {
            out.push_str("deleted file mode 100644\n");
        }
        let diff = TextDiff::from_lines(&old, &new);
        out.push_str(&diff.unified_diff().context_radius(3).header(&from, &to).to_string());
        if !out.ends_with('\n') {
            out.push('\n');
        }
    }
    Ok(out)
}

/// A turn whose edits are kept, as a list of them shows it.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Checkpoint {
    pub id: String,
    /// When the turn ended, as RFC 3339.
    pub at: String,
    /// What the person had asked for, cut to a line.
    pub prompt: String,
    pub files: Vec<FileChange>,
    /// Every file of it is back to how it was before.
    pub undone: bool,
}

/// The session's checkpoints, newest first.
pub fn list(dir: &Path) -> Vec<Checkpoint> {
    let mut paths = manifests(dir);
    paths.sort();
    let read = |path: &PathBuf| {
        let id = path.file_stem()?.to_str()?.to_owned();
        let manifest = load(path).ok()?;
        let undone = manifest.is_undone();
        // A checkpoint from before 0.8.6 did not keep the counts.
        let files = manifest.files.into_iter().map(|entry| match entry.change {
            Some(change) => change,
            None => change(&entry.path, &kept(dir, &entry.before), &kept(dir, &entry.after)),
        });
        Some(Checkpoint { at: made_at(&id), prompt: manifest.prompt, files: files.collect(), undone, id })
    };
    paths.iter().rev().filter_map(read).collect()
}

/// When the checkpoint `id` was made, which its name starts with.
fn made_at(id: &str) -> String {
    let stamp = id.split('-').next().unwrap_or_default();
    chrono::NaiveDateTime::parse_from_str(stamp, "%Y%m%dT%H%M%S%3f")
        .map(|at| at.and_utc().to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default()
}

/// Put back what the turn under `checkpoint` changed in `root`, if nothing
/// changed those files since. Returns the files put back.
pub fn undo(dir: &Path, checkpoint: &str, root: &Path) -> Result<Vec<String>> {
    let path = manifest_path(dir, checkpoint)?;
    let mut manifest = load(&path)?;
    if manifest.is_undone() {
        bail!("that turn's edits were already undone");
    }
    let mut span = Span::default();
    span.take(&mut manifest, None);
    let changed = span.changed_since(root);
    if !changed.is_empty() {
        bail!("changed since that turn: {}", changed.join(", "));
    }
    let restored = span.put_back(dir, root)?;
    write_manifest(&path, &manifest)?;
    Ok(restored)
}

/// What going back to before a turn came to.
#[derive(Debug, PartialEq)]
pub enum Rollback {
    Done {
        /// The files put back.
        files: Vec<String>,
        /// Checkpoints with nothing of theirs left standing.
        undone: Vec<String>,
        /// The checkpoint that holds what was written over, when it was more
        /// than the agent's own edits.
        saved: Option<String>,
    },
    /// Nothing was touched: these files were changed since by something other
    /// than the file tools, and going back would lose that.
    Changed(Vec<String>),
}

/// Go back to before the turn under `checkpoint`: every file it or a later
/// turn changed gets what it held when that turn began, or only `file` does.
/// Files changed since by anything else are named rather than written over,
/// unless `force`, which keeps what they held in a checkpoint of its own.
pub fn rollback(dir: &Path, checkpoint: &str, root: &Path, file: Option<&str>, force: bool) -> Result<Rollback> {
    let first = manifest_path(dir, checkpoint)?;
    let mut paths = manifests(dir);
    paths.sort();
    let mut span = Span::default();
    let mut later = Vec::new();
    for path in paths.into_iter().filter(|path| *path >= first) {
        let mut manifest = load(&path)?;
        if span.take(&mut manifest, file) {
            later.push((path, manifest));
        }
    }
    if span.files.is_empty() {
        match file {
            Some(file) => bail!("no turn since then changed {file}"),
            None => bail!("those edits were already undone"),
        }
    }
    let changed = span.changed_since(root);
    if !changed.is_empty() && !force {
        return Ok(Rollback::Changed(changed));
    }
    let journal = Journal::recording(root.to_path_buf());
    if !changed.is_empty() {
        for path in span.files.keys() {
            journal.before(&root.join(path));
        }
    }
    let files = span.put_back(dir, root)?;
    let mut undone = Vec::new();
    for (path, manifest) in &later {
        write_manifest(path, manifest)?;
        if manifest.is_undone() {
            undone.extend(path.file_stem().and_then(|id| id.to_str()).map(str::to_owned));
        }
    }
    let saved = match changed.is_empty() {
        true => None,
        false => journal.finish(dir, "Rolled back over other changes")?.map(|edits| edits.checkpoint),
    };
    Ok(Rollback::Done { files, undone, saved })
}

/// The files of one or more turns in a row, each with what it held before the
/// first of them and after the last.
#[derive(Default)]
struct Span {
    files: BTreeMap<String, (Side, Side)>,
    folders: BTreeSet<String>,
}

impl Span {
    /// Add what `manifest`'s turn still has standing, `only` one file of it
    /// or all, and mark that as undone. Turns come oldest first. Whether
    /// there was anything.
    fn take(&mut self, manifest: &mut Manifest, only: Option<&str>) -> bool {
        let mut any = false;
        for entry in &mut manifest.files {
            if entry.undone || manifest.undone || only.is_some_and(|only| only != entry.path) {
                continue;
            }
            entry.undone = true;
            any = true;
            self.files
                .entry(entry.path.clone())
                .and_modify(|(_, after)| *after = entry.after.clone())
                .or_insert_with(|| (entry.before.clone(), entry.after.clone()));
        }
        if any {
            self.folders.extend(manifest.folders.iter().cloned());
        }
        any
    }

    /// The files that no longer hold what the last turn left in them.
    fn changed_since(&self, root: &Path) -> Vec<String> {
        let stands = |path: &str, after: &Side| {
            let now = root.join(path);
            match after {
                Side::Missing => !now.exists(),
                Side::Kept { hash } | Side::Hashed { hash } => now.exists() && hash_file(&now).as_ref() == Some(hash),
                Side::Lost => false,
            }
        };
        self.files.iter().filter(|(path, (_, after))| !stands(path, after)).map(|(path, _)| path.clone()).collect()
    }

    /// Give every file what it held before the first turn.
    fn put_back(self, dir: &Path, root: &Path) -> Result<Vec<String>> {
        // All of it is read before any of it is written.
        let mut lost = Vec::new();
        let mut contents = Vec::new();
        for (path, (before, _)) in self.files {
            match blob(dir, &before) {
                Some(bytes) => contents.push((path, (before != Side::Missing).then_some(bytes))),
                None => lost.push(path),
            }
        }
        if !lost.is_empty() {
            bail!("too large to have been kept: {}", lost.join(", "));
        }
        let mut restored = Vec::new();
        for (path, bytes) in contents {
            let now = root.join(&path);
            match bytes {
                None if now.exists() => {
                    fs::remove_file(&now).with_context(|| format!("could not remove {path}"))?;
                }
                None => {}
                Some(bytes) => {
                    if let Some(parent) = now.parent() {
                        fs::create_dir_all(parent)?;
                    }
                    crate::config::atomic_write(&now, &bytes, false)
                        .with_context(|| format!("could not restore {path}"))?;
                }
            }
            restored.push(path);
        }
        // The folders the turns made, deepest first, if nothing else is in them.
        let mut folders: Vec<String> = self.folders.into_iter().collect();
        folders.sort_by_key(|folder| std::cmp::Reverse(folder.matches('/').count()));
        for folder in folders {
            let _ = fs::remove_dir(root.join(folder));
        }
        Ok(restored)
    }
}

/// Say in the conversation's own history that nothing is left of the edits
/// under `checkpoints`.
pub fn mark_undone(messages: &mut [Value], checkpoints: &[String]) {
    for message in messages {
        if let Some(mut edits) = TurnEdits::marked_by(message)
            && checkpoints.contains(&edits.checkpoint)
        {
            edits.undone = true;
            *message = edits.marker();
        }
    }
}

/// How many lines a turn added and removed across its files, as the front
/// ends say it: `3 files +12 −4`.
pub fn tally(files: &[FileChange]) -> String {
    let (added, removed) =
        files.iter().fold((0, 0), |(added, removed), file| (added + file.added, removed + file.removed));
    let plural = if files.len() == 1 { "" } else { "s" };
    format!("{} file{plural} +{added} −{removed}", files.len())
}

/// What the model is told when the person undoes a turn's edits, so it does
/// not go on as if they stood.
pub fn undo_note(files: &[String]) -> String {
    format!(
        "{UNDO_NOTE}{}. Those files are back to how they were before that turn; \
         reread them before relying on what you remember of them.",
        files.join(", ")
    )
}

const UNDO_NOTE: &str = "[The person undid the edits you made in an earlier turn to: ";

/// Whether `text` is an [`undo_note`]: said to the model, not by anyone.
pub fn is_undo_note(text: &str) -> bool {
    text.starts_with(UNDO_NOTE)
}

/// How a transcript shows an [`undo_note`].
pub fn undo_shown(note: &str) -> String {
    let files = note.strip_prefix(UNDO_NOTE).unwrap_or(note);
    format!("Edits undone: {}", files.split(". Those files").next().unwrap_or(files))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn turn(root: &Path, change: impl FnOnce(&Journal)) -> (PathBuf, Option<TurnEdits>) {
        let dir = root.join(".checkpoints");
        let journal = Journal::recording(root.to_path_buf());
        change(&journal);
        let edits = journal.finish(&dir, "Change it").unwrap();
        (dir, edits)
    }

    #[test]
    fn counts_what_a_turn_changed_and_undoes_it() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join("a.txt"), "one\ntwo\nthree\n").unwrap();
        fs::write(root.join("gone.txt"), "x\ny\n").unwrap();
        let (dir, edits) = turn(root, |journal| {
            journal.before(&root.join("a.txt"));
            fs::write(root.join("a.txt"), "one\n2\nthree\nfour\n").unwrap();
            // A second change to the same file keeps the first original.
            journal.before(&root.join("a.txt"));
            journal.before(&root.join("new/b.txt"));
            fs::create_dir_all(root.join("new")).unwrap();
            fs::write(root.join("new/b.txt"), "b\n").unwrap();
            journal.before(&root.join("gone.txt"));
            fs::remove_file(root.join("gone.txt")).unwrap();
        });
        let edits = edits.unwrap();
        let shape: Vec<_> = edits
            .files
            .iter()
            .map(|file| (file.path.as_str(), file.status.as_str(), file.added, file.removed))
            .collect();
        assert_eq!(shape, [("a.txt", "modified", 2, 1), ("gone.txt", "deleted", 0, 2), ("new/b.txt", "added", 1, 0)]);

        let one = diff(&dir, &edits.checkpoint, Some("new/b.txt")).unwrap();
        assert!(one.contains("b/new/b.txt") && !one.contains("a.txt"), "{one}");
        let diff = diff(&dir, &edits.checkpoint, None).unwrap();
        assert!(diff.contains("--- a/a.txt\n+++ b/a.txt\n"), "{diff}");
        assert!(diff.contains("-two\n+2\n"), "{diff}");
        assert!(diff.contains("--- /dev/null\n+++ b/new/b.txt\n"), "{diff}");

        let restored = undo(&dir, &edits.checkpoint, root).unwrap();
        assert_eq!(restored.len(), 3);
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "one\ntwo\nthree\n");
        assert_eq!(fs::read_to_string(root.join("gone.txt")).unwrap(), "x\ny\n");
        assert!(!root.join("new").exists(), "the folder the turn made goes too");
        assert!(undo(&dir, &edits.checkpoint, root).unwrap_err().to_string().contains("already undone"));
    }

    #[test]
    fn refuses_to_undo_over_later_changes() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join("a.txt"), "old\n").unwrap();
        let (dir, edits) = turn(root, |journal| {
            journal.before(&root.join("a.txt"));
            fs::write(root.join("a.txt"), "new\n").unwrap();
        });
        let edits = edits.unwrap();
        fs::write(root.join("a.txt"), "newer\n").unwrap();
        let error = undo(&dir, &edits.checkpoint, root).unwrap_err().to_string();
        assert!(error.contains("changed since that turn: a.txt"), "{error}");
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "newer\n");
    }

    /// Three turns on two files, and each way back through them.
    fn three_turns(root: &Path) -> (PathBuf, Vec<String>) {
        let write = |name: &str, text: &str| fs::write(root.join(name), text).unwrap();
        write("a.txt", "a0\n");
        let mut ids = Vec::new();
        let mut dir = PathBuf::new();
        for (a, b) in [("a1\n", None), ("a2\n", Some("b2\n")), ("a3\n", None)] {
            // Checkpoints are ordered by the millisecond.
            std::thread::sleep(std::time::Duration::from_millis(3));
            let (kept, edits) = turn(root, |journal| {
                journal.before(&root.join("a.txt"));
                write("a.txt", a);
                if let Some(b) = b {
                    journal.before(&root.join("made/b.txt"));
                    fs::create_dir_all(root.join("made")).unwrap();
                    write("made/b.txt", b);
                }
            });
            dir = kept;
            ids.push(edits.unwrap().checkpoint);
        }
        (dir, ids)
    }

    #[test]
    fn rolls_back_to_before_a_turn_and_takes_the_later_ones_along() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let (dir, ids) = three_turns(root);
        let listed = list(&dir);
        assert_eq!(listed.iter().map(|one| one.id.as_str()).collect::<Vec<_>>(), [&*ids[2], &*ids[1], &*ids[0]]);
        assert_eq!((listed[1].prompt.as_str(), tally(&listed[1].files).as_str()), ("Change it", "2 files +2 −1"));
        assert!(listed[0].at.ends_with('Z') && listed[0].at.starts_with("20"), "{}", listed[0].at);

        let went = rollback(&dir, &ids[1], root, None, false).unwrap();
        let files = vec!["a.txt".to_owned(), "made/b.txt".to_owned()];
        assert_eq!(went, Rollback::Done { files, undone: vec![ids[1].clone(), ids[2].clone()], saved: None });
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "a1\n", "as the first turn left it");
        assert!(!root.join("made").exists());
        assert_eq!(list(&dir).iter().map(|one| one.undone).collect::<Vec<_>>(), [true, true, false]);
        assert!(rollback(&dir, &ids[1], root, None, false).is_err(), "there is nothing left of it");

        // What still stands goes back too, past the turns already undone.
        rollback(&dir, &ids[0], root, None, false).unwrap();
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "a0\n");
    }

    #[test]
    fn rolls_back_one_file_and_leaves_the_others() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let (dir, ids) = three_turns(root);
        let went = rollback(&dir, &ids[1], root, Some("a.txt"), false).unwrap();
        // The turn between also made b.txt, which still stands.
        assert_eq!(went, Rollback::Done { files: vec!["a.txt".into()], undone: vec![ids[2].clone()], saved: None });
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "a1\n");
        assert_eq!(fs::read_to_string(root.join("made/b.txt")).unwrap(), "b2\n");
        assert!(rollback(&dir, &ids[1], root, Some("../a.txt"), true).is_err(), "only files a turn changed");
        assert_eq!(undo(&dir, &ids[1], root).unwrap(), ["made/b.txt"], "the rest of that turn");
    }

    #[test]
    fn a_rollback_over_other_changes_asks_first_and_keeps_them() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let (dir, ids) = three_turns(root);
        fs::write(root.join("a.txt"), "mine\n").unwrap();
        let went = rollback(&dir, &ids[0], root, None, false).unwrap();
        assert_eq!(went, Rollback::Changed(vec!["a.txt".into()]));
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "mine\n");
        assert!(root.join("made/b.txt").exists(), "all or nothing");

        let Rollback::Done { saved: Some(saved), .. } = rollback(&dir, &ids[0], root, None, true).unwrap() else {
            panic!("what was written over is kept")
        };
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "a0\n");
        rollback(&dir, &saved, root, None, false).unwrap();
        assert_eq!(fs::read_to_string(root.join("a.txt")).unwrap(), "mine\n");
    }

    #[test]
    fn a_turn_that_changed_nothing_leaves_nothing() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::write(root.join("a.txt"), "same\n").unwrap();
        let (dir, edits) = turn(root, |journal| {
            journal.before(&root.join("a.txt"));
            fs::write(root.join("a.txt"), "same\n").unwrap();
        });
        assert_eq!(edits, None);
        assert!(!dir.exists());
        // And one that records nothing records nothing.
        Journal::default().before(&root.join("a.txt"));
        assert_eq!(Journal::default().finish(&dir, "").unwrap(), None);
    }

    #[test]
    fn a_move_keeps_both_ends_and_a_directory_each_file() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir_all(root.join("src/deep")).unwrap();
        fs::write(root.join("src/a.rs"), "a\n").unwrap();
        fs::write(root.join("src/deep/b.rs"), "b\n").unwrap();
        let (dir, edits) = turn(root, |journal| {
            journal.before_move(&root.join("src"), &root.join("lib"));
            fs::rename(root.join("src"), root.join("lib")).unwrap();
        });
        let edits = edits.unwrap();
        let shape: Vec<_> = edits.files.iter().map(|file| (file.path.as_str(), file.status.as_str())).collect();
        assert_eq!(
            shape,
            [("lib/a.rs", "added"), ("lib/deep/b.rs", "added"), ("src/a.rs", "deleted"), ("src/deep/b.rs", "deleted")]
        );
        undo(&dir, &edits.checkpoint, root).unwrap();
        assert_eq!(fs::read_to_string(root.join("src/deep/b.rs")).unwrap(), "b\n");
        assert!(!root.join("lib").exists());
    }

    #[test]
    fn the_marker_round_trips_and_names_the_edits() {
        let edits = TurnEdits {
            checkpoint: "20261104T120000000-abcd1234".into(),
            files: vec![FileChange {
                path: "a.rs".into(),
                status: "modified".into(),
                added: 3,
                removed: 1,
                binary: false,
            }],
            undone: false,
        };
        let marker = edits.marker();
        assert!(crate::compaction::is_marker(&marker));
        assert_eq!(TurnEdits::marked_by(&marker), Some(edits.clone()));
        assert_eq!(TurnEdits::marked_by(&json!({"role": "user", "content": ""})), None);
        assert_eq!(edits.item("i")["type"], "fileEdits");
        let note = undo_note(&["a.rs".into(), "b.rs".into()]);
        assert!(is_undo_note(&note));
        assert_eq!(undo_shown(&note), "Edits undone: a.rs, b.rs");
        assert!(manifest_path(Path::new("/tmp"), "../x").is_err());
    }
}
