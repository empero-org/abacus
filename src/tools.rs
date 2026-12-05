use crate::schema::{boolean, integer, opt, req, string, strings, tool};
use std::{
    fs::{self, File},
    io::Write,
    path::{Component, Path, PathBuf},
    process::Stdio,
    time::Duration,
};

use anyhow::{Context, Result, anyhow, bail};
use globset::{Glob, GlobSet, GlobSetBuilder};
use ignore::WalkBuilder;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use similar::TextDiff;
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt},
    process::Command,
    time::timeout,
};

const MAX_OUTPUT: usize = 30_000;

/// How many files one `read_file` call may read.
const MAX_READ_PATHS: usize = 20;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Deserialize)]
struct EditFileArgs {
    path: String,
    old_text: Option<String>,
    new_text: Option<String>,
    #[serde(default)]
    edits: Vec<EditOperation>,
}

#[derive(Deserialize)]
struct EditOperation {
    old_text: String,
    new_text: String,
}

/// Apply each edit in order; every `old_text` must match exactly once.
fn apply_edits(mut content: String, edits: &[EditOperation]) -> Result<String> {
    for (index, edit) in edits.iter().enumerate() {
        if edit.old_text.is_empty() {
            bail!("edit {} has empty old_text", index + 1);
        }
        let count = content.matches(&edit.old_text).count();
        if count != 1 {
            bail!("edit {} old_text must match exactly once; found {count} matches", index + 1);
        }
        content = content.replacen(&edit.old_text, &edit.new_text, 1);
    }
    Ok(content)
}

#[derive(Deserialize)]
struct PathContent {
    path: String,
    content: String,
}

#[derive(Deserialize)]
struct DeleteArgs {
    path: String,
    #[serde(default)]
    recursive: bool,
}

/// Remove whatever is at `path`: a file, a symlink, or a whole directory.
fn remove(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path)?;
    if metadata.is_dir() && !metadata.file_type().is_symlink() {
        fs::remove_dir_all(path)?;
    } else {
        fs::remove_file(path)?;
    }
    Ok(())
}

/// What a tool hands back to the model: its output, or the failure to react to.
pub fn reply(result: Result<String>) -> String {
    result.unwrap_or_else(|error| format!("Error: {error:#}"))
}

/// A call's arguments, for a tool that is handed them as JSON. A call to a
/// tool that takes nothing may come with no arguments at all rather than
/// `{}`: some models send that, and it means the same.
pub fn call_arguments(arguments: &str) -> serde_json::Result<Value> {
    if arguments.trim().is_empty() { Ok(json!({})) } else { serde_json::from_str(arguments) }
}

/// `output`, or `note` when there was none.
fn or_note(output: String, note: &str) -> String {
    if output.trim().is_empty() { note.to_owned() } else { output }
}

impl EditFileArgs {
    fn into_operations(self) -> Result<(String, Vec<EditOperation>)> {
        let mut operations = self.edits;
        match (self.old_text, self.new_text) {
            (Some(old_text), Some(new_text)) => operations.insert(0, EditOperation { old_text, new_text }),
            (None, None) => {}
            _ => bail!("old_text and new_text must be provided together"),
        }
        if operations.is_empty() {
            bail!("at least one edit is required");
        }
        Ok((self.path, operations))
    }
}

impl ToolCall {
    pub fn summary(&self) -> String {
        let args: Value = serde_json::from_str(&self.arguments).unwrap_or(Value::Null);
        // A reopened older session still names its calls the old way.
        match current_name(&self.name).unwrap_or(&self.name) {
            "bash" => args["command"].as_str().unwrap_or("shell command").to_owned(),
            // The first line that says something; the code itself is in the approval.
            "run_python" => args["code"]
                .as_str()
                .and_then(|code| code.lines().map(str::trim).find(|line| !line.is_empty()))
                .map(|line| crate::text::clip(line, 80, "…"))
                .unwrap_or_else(|| "Python".to_owned()),
            "edit_file" | "write_file" | "delete_file" => args["path"].as_str().unwrap_or("unknown path").to_owned(),
            "read_file" => match read_targets(&args).as_slice() {
                [one] => one.clone(),
                [] => "unknown path".to_owned(),
                several => format!("{} files", several.len()),
            },
            "move_file" => format!(
                "{} → {}",
                args["source"].as_str().unwrap_or("source"),
                args["destination"].as_str().unwrap_or("destination")
            ),
            "apply_patch" => "workspace patch".to_owned(),
            "web_search" => args["query"].as_str().unwrap_or("web search").to_owned(),
            "fetch" => args["url"].as_str().unwrap_or("web page").to_owned(),
            "grep" => {
                format!("{} in {}", args["query"].as_str().unwrap_or("pattern"), args["path"].as_str().unwrap_or("."))
            }
            // A listing reads as one: "Found files in src".
            "glob" => match (args["pattern"].as_str(), args["path"].as_str()) {
                (Some(pattern), _) => pattern.to_owned(),
                (None, None | Some(".")) => "files".to_owned(),
                (None, Some(path)) => format!("files in {path}"),
            },
            "git_diff" => match (args["base"].as_str(), args["head"].as_str()) {
                (Some(base), Some(head)) => format!("{base}..{head}"),
                (Some(base), None) => format!("since {base}"),
                _ => "working tree changes".to_owned(),
            },
            "git_status" => "repository status".to_owned(),
            "git_log" => "recent commits".to_owned(),
            "git_commit" => {
                let message = args["message"].as_str().unwrap_or("");
                let preview: String = message.chars().take(60).collect();
                format!("commit: {preview}")
            }
            // `present_files` is the desktop's: the files it shows the person.
            "present_files" => format!("{} file(s)", args["paths"].as_array().map(Vec::len).unwrap_or(0)),
            // The workers by name, not the whole request with its prompts.
            "spawn_subagents" => {
                let names: Vec<&str> =
                    args["tasks"].as_array().into_iter().flatten().filter_map(|task| task["name"].as_str()).collect();
                if names.is_empty() { "subagents".to_owned() } else { names.join(", ") }
            }
            "send_message" => args["to"].as_str().unwrap_or("subagent").to_owned(),
            "timer" => {
                let after =
                    args["seconds"].as_u64().map(crate::timers::span).unwrap_or_else(|| args["seconds"].to_string());
                format!("{after}: {}", args["note"].as_str().unwrap_or_default())
            }
            "timer_cancel" => match args["id"].as_u64() {
                Some(id) => format!("timer #{id}"),
                None => "all timers".to_owned(),
            },
            // The desktop's browser tools: what was visited, clicked or typed.
            name if name.starts_with("browser_") => ["url", "element", "text", "key", "direction"]
                .iter()
                .find_map(|key| {
                    args[key].as_str().map(str::to_owned).or_else(|| args[key].as_u64().map(|n| n.to_string()))
                })
                .or_else(|| args["ref"].as_u64().map(|r| format!("element {r}")))
                .unwrap_or_default(),
            _ => self.arguments.clone(),
        }
    }

    /// What the call is for, in the model's words, when it said: a front end
    /// shows it in place of a command or pattern that reads poorly.
    pub fn description(&self) -> Option<String> {
        let args: Value = serde_json::from_str(&self.arguments).ok()?;
        let description = crate::text::squeeze(args["description"].as_str()?);
        (!description.is_empty()).then(|| crate::text::clip(&description, 120, "…"))
    }

    pub fn needs_approval(&self) -> bool {
        matches!(
            self.name.as_str(),
            "edit_file"
                | "write_file"
                | "apply_patch"
                | "delete_file"
                | "move_file"
                | "bash"
                | "run_python"
                | "git_commit"
                // Skill authoring writes a file into the workspace or the user
                // home. Listing it here is what puts it in front of AUTO's
                // reviewer and keeps it from a read-only worker: a mutating
                // tool in neither list would run unchecked.
                | "skill_create"
                | "skill_update"
        )
    }
}

#[derive(Debug, Clone)]
pub struct ToolExecutor {
    root: PathBuf,
    output_limit: usize,
    web: crate::web::WebConfig,
    /// Canonical paths outside the workspace that the safety layer has cleared
    /// for reading. Shared with the caller, which fills it in before dispatch.
    outside_reads: OutsideReads,
    /// Told about each file before a tool first changes it, so the turn's
    /// edits can be shown and undone.
    journal: crate::checkpoint::Journal,
    /// What `bash` runs its commands through.
    shell: Shell,
}

/// Shared set of approved out-of-workspace read paths.
pub type OutsideReads = std::sync::Arc<std::sync::RwLock<std::collections::HashSet<PathBuf>>>;

impl ToolExecutor {
    pub fn new(root: PathBuf) -> Self {
        Self::with_output_limit(root, MAX_OUTPUT)
    }

    pub fn with_output_limit(root: PathBuf, output_limit: usize) -> Self {
        Self {
            root,
            output_limit: output_limit.clamp(2_000, 200_000),
            web: crate::web::WebConfig::default(),
            outside_reads: OutsideReads::default(),
            journal: Default::default(),
            shell: Shell::default(),
        }
    }

    /// Run `bash` commands through `shell`.
    pub fn with_shell(mut self, shell: Shell) -> Self {
        self.shell = shell;
        self
    }

    /// Record what the file tools change in `journal`.
    pub fn with_journal(mut self, journal: crate::checkpoint::Journal) -> Self {
        self.journal = journal;
        self
    }

    /// Share the approved-read set with the caller, which decides what goes in
    /// it before a tool runs.
    pub fn with_outside_reads(mut self, approved: OutsideReads) -> Self {
        self.outside_reads = approved;
        self
    }

    /// Attach the resolved web configuration, for `web_search` and `fetch`.
    pub fn with_web(mut self, web: crate::web::WebConfig) -> Self {
        self.web = web;
        self
    }

    pub async fn execute(&self, call: &ToolCall) -> String {
        let result = match call.name.as_str() {
            "read_file" => self.read_file(&call.arguments),
            "grep" => self.grep(&call.arguments),
            "glob" => self.glob(&call.arguments),
            "web_search" => self.web_search(&call.arguments).await,
            "fetch" => self.fetch(&call.arguments).await,
            "edit_file" => self.edit_file(&call.arguments),
            "write_file" => self.write_file(&call.arguments),
            "apply_patch" => self.apply_patch(&call.arguments).await,
            "delete_file" => self.delete_file(&call.arguments),
            "move_file" => self.move_file(&call.arguments),
            "git_diff" => self.git_diff(&call.arguments).await,
            "git_status" => self.git_status().await,
            "git_log" => self.git_log(&call.arguments).await,
            "git_commit" => self.git_commit(&call.arguments).await,
            "bash" => self.run_command(&call.arguments).await,
            "run_python" => self.run_python(&call.arguments).await,
            other => Err(anyhow!("unknown tool: {other}")),
        };

        reply(result.map(|output| truncate(output, self.output_limit)))
    }

    pub fn approval_details(&self, call: &ToolCall) -> String {
        let result = match call.name.as_str() {
            "edit_file" => self.preview_edit(&call.arguments),
            "write_file" => self.preview_write(&call.arguments),
            "apply_patch" => self.preview_patch(&call.arguments),
            "delete_file" => self.preview_delete(&call.arguments),
            "git_commit" => self.preview_git_commit(&call.arguments),
            "move_file" => Ok(format!("Move {}", call.summary())),
            "bash" => Ok(format!("$ {}", call.summary())),
            "run_python" => Ok(serde_json::from_str::<Value>(&call.arguments)
                .ok()
                .and_then(|args| args["code"].as_str().map(str::to_owned))
                .unwrap_or_else(|| call.summary())),
            _ => Ok(call.summary()),
        };
        truncate(result.unwrap_or_else(|error| format!("Could not prepare preview: {error:#}")), 12_000)
    }

    /// One file bare, or several — `path` and `paths` together — each under
    /// a header, so a look at a handful of files costs one call.
    fn read_file(&self, arguments: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct Args {
            #[serde(default = "default_offset")]
            offset: usize,
            #[serde(default = "default_limit")]
            limit: usize,
        }

        let args: Args = parse_args(arguments)?;
        let targets = read_targets(&serde_json::from_str(arguments)?);
        match targets.as_slice() {
            [] => bail!("pass path, or paths to read several files"),
            [one] => self.read_file_range(one, args.offset, args.limit),
            several if several.len() > MAX_READ_PATHS => {
                bail!("read_file reads at most {MAX_READ_PATHS} files at once, not {}", several.len())
            }
            several => Ok(several
                .iter()
                .map(|raw| format!("===== {raw} =====\n{}", reply(self.read_file_range(raw, args.offset, args.limit))))
                .collect::<Vec<_>>()
                .join("\n\n")),
        }
    }

    fn read_file_range(&self, raw_path: &str, offset: usize, limit: usize) -> Result<String> {
        let path = self.resolve_for_read(raw_path)?;
        guard_secret_read(&path, &self.outside_reads)?;
        if path.metadata()?.len() > 10_000_000 {
            bail!("file is larger than the 10 MB read limit");
        }
        let content = fs::read_to_string(&path).with_context(|| format!("could not read {raw_path} as UTF-8 text"))?;
        let offset = offset.max(1);
        let limit = limit.clamp(1, 2_000);
        let lines: Vec<_> = content.lines().collect();

        if offset > lines.len().max(1) {
            bail!("offset {offset} is beyond the end of the file ({} lines)", lines.len());
        }

        let selected = lines
            .iter()
            .enumerate()
            .skip(offset - 1)
            .take(limit)
            .map(|(index, line)| format!("{:>5} | {line}", index + 1))
            .collect::<Vec<_>>()
            .join("\n");
        let remaining = lines.len().saturating_sub(offset - 1 + limit);
        if remaining > 0 { Ok(format!("{selected}\n\n… {remaining} more lines")) } else { Ok(selected) }
    }

    fn grep(&self, arguments: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct Args {
            query: String,
            #[serde(default = "dot")]
            path: String,
            #[serde(default)]
            glob: Vec<String>,
            #[serde(default = "default_true")]
            case_sensitive: bool,
            #[serde(default = "default_search_limit")]
            max_results: usize,
            #[serde(default)]
            context: usize,
        }

        let args: Args = parse_args(arguments)?;
        let expression = if args.case_sensitive { args.query.clone() } else { format!("(?i:{})", args.query) };
        let regex = Regex::new(&expression).context("invalid regular expression")?;
        let globs = build_globs(&args.glob)?;
        let base = self.resolve_for_read(&args.path)?;
        let context = args.context.clamp(0, 10);
        let max_results = args.max_results.clamp(1, 2_000);
        // Collect per-file hits first so the files with the most matches render
        // first, while bounding both walk work (stop once we have 4x max_results
        // hits) and memory (store only matched lines plus context, never whole files).
        let collect_limit = max_results.saturating_mul(4).min(4_000);
        struct FileHits {
            relative: String,
            total_hits: usize,
            hits: Vec<usize>,
            lines: Vec<(usize, String)>,
        }
        let mut files: Vec<FileHits> = Vec::new();
        let mut collected_hits = 0usize;

        for entry in walk(&base, None) {
            if !entry.file_type().is_some_and(|kind| kind.is_file()) {
                continue;
            }
            let relative = entry.path().strip_prefix(&self.root).unwrap_or(entry.path());
            if let Some(globs) = &globs
                && !globs.is_match(relative)
            {
                continue;
            }
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.len() > 1_000_000 || guard_secret(entry.path()).is_err() {
                continue;
            }
            let Ok(content) = fs::read_to_string(entry.path()) else {
                continue;
            };
            let lines: Vec<&str> = content.lines().collect();
            let all_hits: Vec<usize> =
                lines.iter().enumerate().filter(|(_, line)| regex.is_match(line)).map(|(index, _)| index).collect();
            if all_hits.is_empty() {
                continue;
            }
            let total_hits = all_hits.len();
            let kept_hits: Vec<usize> = all_hits.into_iter().take(max_results).collect();
            let snippets = if context == 0 {
                kept_hits.iter().map(|&index| (index, lines[index].to_owned())).collect()
            } else {
                let mut collected = Vec::new();
                for (start, end) in merge_windows(&kept_hits, context, lines.len()) {
                    for (offset, line) in lines[start..=end].iter().enumerate() {
                        collected.push((start + offset, (*line).to_owned()));
                    }
                }
                collected
            };
            files.push(FileHits {
                relative: relative.display().to_string(),
                total_hits,
                hits: kept_hits,
                lines: snippets,
            });
            collected_hits += total_hits;
            if collected_hits >= collect_limit {
                break;
            }
        }

        // Most hits first; path ascending breaks ties deterministically.
        files.sort_by(|a, b| b.total_hits.cmp(&a.total_hits).then_with(|| a.relative.cmp(&b.relative)));

        let mut matches = Vec::new();
        let mut match_count = 0usize;
        for file in &files {
            let remaining = max_results.saturating_sub(match_count);
            if remaining == 0 {
                break;
            }
            let take = file.hits.len().min(remaining);
            let hits = &file.hits[..take];
            let max_line = file.lines.last().map_or(0, |(idx, _)| *idx + 1);
            matches.push(format!(
                "{} ({} match{})",
                file.relative,
                file.total_hits,
                if file.total_hits == 1 { "" } else { "es" }
            ));
            if context == 0 {
                for &index in hits {
                    if let Some(text) = lookup_snippet(&file.lines, index) {
                        matches.push(format!("{}:{}: {text}", file.relative, index + 1));
                    }
                }
            } else {
                for (window_no, (start, end)) in merge_windows(hits, context, max_line).into_iter().enumerate() {
                    if window_no > 0 {
                        matches.push("--".to_owned());
                    }
                    for index in start..=end {
                        if let Some(text) = lookup_snippet(&file.lines, index) {
                            let marker = if hits.contains(&index) { ':' } else { '-' };
                            matches.push(format!("{}:{}{} {text}", file.relative, index + 1, marker));
                        }
                    }
                }
            }
            match_count += take;
            if match_count >= max_results {
                matches.push(format!("… output capped at {max_results} matches"));
                return Ok(matches.join("\n"));
            }
        }

        Ok(or_note(matches.join("\n"), "No matches."))
    }

    /// Paths matching a glob, or with no pattern, everything under `path` a
    /// few levels down: a directory listing.
    fn glob(&self, arguments: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct Args {
            pattern: Option<String>,
            #[serde(default = "dot")]
            path: String,
            depth: Option<usize>,
            #[serde(default = "default_glob_limit")]
            max_results: usize,
        }

        let args: Args = parse_args(arguments)?;
        let matcher = match &args.pattern {
            Some(pattern) => Some(Glob::new(pattern).context("invalid glob pattern")?.compile_matcher()),
            None => None,
        };
        let base = self.resolve_for_read(&args.path)?;
        // A listing stays shallow unless asked; a pattern says how deep it means.
        let depth = match (&matcher, args.depth) {
            (_, Some(depth)) => Some(depth.clamp(1, 8)),
            (None, None) => Some(default_depth()),
            (Some(_), None) => None,
        };
        let max_results = args.max_results.clamp(1, 5_000);
        let mut results = Vec::new();
        for entry in walk(&base, depth) {
            let relative = entry.path().strip_prefix(&self.root).unwrap_or(entry.path());
            let wanted = match &matcher {
                Some(matcher) => matcher.is_match(relative),
                // The directory being listed is not one of its own entries.
                None => entry.depth() > 0,
            };
            if wanted {
                let suffix = if entry.file_type().is_some_and(|kind| kind.is_dir()) { "/" } else { "" };
                let normalized = relative.to_string_lossy().replace('\\', "/");
                results.push(format!("{normalized}{suffix}"));
                if results.len() >= max_results {
                    results.push(format!("… output capped at {max_results} paths"));
                    break;
                }
            }
        }
        let empty = if matcher.is_some() { "No matching paths." } else { "(empty directory)" };
        Ok(or_note(results.join("\n"), empty))
    }

    async fn web_search(&self, arguments: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct Args {
            query: String,
            max_results: Option<usize>,
            /// What the caller wants answered. With it, the top results are
            /// opened and read rather than merely listed.
            extract: Option<String>,
        }
        if let Some(reason) = self.web.search_unavailable() {
            bail!("{reason}");
        }
        let args: Args = parse_args(arguments)?;
        self.web.search_and_extract(&args.query, args.max_results.unwrap_or(5), args.extract.as_deref()).await
    }

    async fn fetch(&self, arguments: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct Args {
            url: String,
            max_chars: Option<usize>,
            /// What the caller wants from the page. With it, the page is read
            /// by the auxiliary model and only the answer comes back.
            extract: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        self.web.read_page(&args.url, args.max_chars.unwrap_or(0), args.extract.as_deref()).await
    }

    fn edit_file(&self, arguments: &str) -> Result<String> {
        let args: EditFileArgs = parse_args(arguments)?;
        let (raw_path, operations) = args.into_operations()?;
        let path = self.resolve_existing(&raw_path)?;
        guard_secret(&path)?;
        let content = fs::read_to_string(&path).with_context(|| format!("could not read {raw_path} as UTF-8 text"))?;
        let content = apply_edits(content, &operations)?;
        self.journal.before(&path);
        write_text_atomic(&path, &content).with_context(|| format!("could not write {raw_path}"))?;
        Ok(format!("Applied {} edit(s) to {raw_path}.", operations.len()))
    }

    /// Resolve a path that is about to be written, creating its parents.
    fn writable(&self, raw: &str) -> Result<PathBuf> {
        let path = self.resolve_for_write(raw)?;
        guard_secret(&path)?;
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent).with_context(|| format!("could not create parent directory for {raw}"))?;
        }
        Ok(path)
    }

    /// Check that every path may be touched by a git command.
    fn guard_paths(&self, paths: &[String]) -> Result<()> {
        paths.iter().try_for_each(|raw| guard_secret(&self.resolve_for_write(raw)?))
    }

    fn write_file(&self, arguments: &str) -> Result<String> {
        let args: PathContent = parse_args(arguments)?;
        let path = self.writable(&args.path)?;
        self.journal.before(&path);
        write_text_atomic(&path, &args.content).with_context(|| format!("could not write {}", args.path))?;
        Ok(format!("Wrote {}.", args.path))
    }

    async fn apply_patch(&self, arguments: &str) -> Result<String> {
        let patch = self.preview_patch(arguments)?;
        run_git_apply(&self.root, &patch, true).await?;
        for path in patch_paths(&patch) {
            self.journal.before(&self.root.join(path));
        }
        run_git_apply(&self.root, &patch, false).await?;
        Ok("Applied patch successfully.".to_owned())
    }

    fn delete_file(&self, arguments: &str) -> Result<String> {
        let args: DeleteArgs = parse_args(arguments)?;
        let path = self.resolve_mutation_existing(&args.path)?;
        if path == self.root {
            bail!("cannot delete the workspace root");
        }
        if path.is_dir() && !fs::symlink_metadata(&path)?.is_symlink() && !args.recursive {
            bail!("directory deletion requires recursive=true");
        }
        self.journal.before(&path);
        remove(&path)?;
        Ok(format!("Deleted {}.", args.path))
    }

    fn move_file(&self, arguments: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct Args {
            source: String,
            destination: String,
            #[serde(default)]
            overwrite: bool,
        }
        let args: Args = parse_args(arguments)?;
        let source = self.resolve_mutation_existing(&args.source)?;
        let destination = self.resolve_mutation_for_write(&args.destination)?;
        if source == self.root {
            bail!("cannot move the workspace root");
        }
        if destination.exists() && !args.overwrite {
            bail!("destination already exists; set overwrite=true to replace it");
        }
        self.journal.before_move(&source, &destination);
        if destination.exists() {
            remove(&destination)?;
        }
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(&source, &destination)
            .with_context(|| format!("could not move {} to {}", args.source, args.destination))?;
        Ok(format!("Moved {} to {}.", args.source, args.destination))
    }

    fn preview_edit(&self, arguments: &str) -> Result<String> {
        let args: EditFileArgs = parse_args(arguments)?;
        let (raw_path, operations) = args.into_operations()?;
        let path = self.resolve_existing(&raw_path)?;
        guard_secret(&path)?;
        let content = fs::read_to_string(&path)?;
        Ok(unified_diff(&raw_path, &content, &apply_edits(content.clone(), &operations)?))
    }

    fn preview_write(&self, arguments: &str) -> Result<String> {
        let args: PathContent = parse_args(arguments)?;
        let path = self.resolve_for_write(&args.path)?;
        guard_secret(&path)?;
        let old = if path.exists() { fs::read_to_string(path)? } else { String::new() };
        Ok(unified_diff(&args.path, &old, &args.content))
    }

    /// The patch itself, once every path it names has been checked.
    fn preview_patch(&self, arguments: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct Args {
            patch: String,
        }
        let args: Args = parse_args(arguments)?;
        validate_patch(&self.root, &args.patch)?;
        Ok(args.patch)
    }

    fn preview_delete(&self, arguments: &str) -> Result<String> {
        let args: DeleteArgs = parse_args(arguments)?;
        let path = self.resolve_mutation_existing(&args.path)?;
        let metadata = fs::symlink_metadata(&path)?;
        if metadata.file_type().is_symlink() {
            return Ok(format!("Delete symlink {}", args.path));
        }
        if metadata.is_file()
            && metadata.len() <= 1_000_000
            && let Ok(content) = fs::read_to_string(&path)
        {
            return Ok(unified_diff(&args.path, &content, ""));
        }
        if path.is_dir() && !args.recursive {
            bail!("directory deletion requires recursive=true");
        }
        Ok(format!("Delete {}{}", args.path, if path.is_dir() { " recursively" } else { "" }))
    }

    /// The arguments of a commit, checked: a message, and paths safe to stage.
    fn commit_args(&self, arguments: &str) -> Result<(String, Vec<String>)> {
        #[derive(Deserialize)]
        struct Args {
            message: String,
            #[serde(default)]
            paths: Vec<String>,
        }
        let args: Args = parse_args(arguments)?;
        let message = args.message.trim();
        if message.is_empty() {
            bail!("commit message cannot be empty");
        }
        if message.chars().count() > 2_000 {
            bail!("commit message exceeds 2,000 characters");
        }
        if args.paths.len() > 100 {
            bail!("git_commit accepts at most 100 paths");
        }
        self.guard_paths(&args.paths)?;
        Ok((message.to_owned(), args.paths))
    }

    fn preview_git_commit(&self, arguments: &str) -> Result<String> {
        let (message, paths) = self.commit_args(arguments)?;
        let paths = if paths.is_empty() { "staged changes".to_owned() } else { paths.join(" ") };
        Ok(format!("git commit -m {message:?} -- {paths}"))
    }

    /// Run git in the workspace and return what it printed, or fail with what
    /// it complained about.
    async fn git<S: AsRef<std::ffi::OsStr>>(&self, args: &[S]) -> Result<String> {
        // The subcommand, past any `-c key=value` configuration.
        let name = args
            .iter()
            .filter_map(|arg| arg.as_ref().to_str())
            .find(|arg| *arg != "-c" && !arg.contains('='))
            .unwrap_or("command");
        let output = timeout(Duration::from_secs(30), Command::new("git").args(args).current_dir(&self.root).output())
            .await
            .map_err(|_| anyhow!("git {name} timed out"))??;
        if !output.status.success() {
            bail!("git {name} failed: {}", String::from_utf8_lossy(&output.stderr));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }

    async fn git_diff(&self, arguments: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct Args {
            #[serde(default)]
            staged: bool,
            path: Option<String>,
            base: Option<String>,
            head: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        if args.head.is_some() && args.base.is_none() {
            bail!("head requires base; pass both revisions to diff a range");
        }
        if let Some(path) = &args.path {
            let resolved = self.resolve_for_write(path)?;
            guard_secret(&resolved)?;
        }
        let base = args.base.as_deref().map(validate_ref).transpose()?;
        let head = args.head.as_deref().map(validate_ref).transpose()?;
        let mut command = vec!["diff".to_owned()];
        // --cached is only meaningful against the index; a two-revision range
        // compares committed trees directly, so it ignores the staging area.
        if args.staged && head.is_none() {
            command.push("--cached".to_owned());
        }
        command.push("--no-ext-diff".to_owned());
        command.extend(base.into_iter().chain(head));
        command.push("--".to_owned());
        command.extend(args.path);
        Ok(or_note(self.git(&command).await?, "No diff."))
    }

    async fn git_status(&self) -> Result<String> {
        let status = self.git(&["status", "--short", "--branch", "--untracked-files=all"]).await?;
        Ok(or_note(status, "Working tree clean."))
    }

    async fn git_log(&self, arguments: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct Args {
            #[serde(default = "default_log_limit")]
            max_count: usize,
            path: Option<String>,
        }
        let args: Args = parse_args(arguments)?;
        if let Some(path) = &args.path {
            let resolved = self.resolve_for_write(path)?;
            guard_secret(&resolved)?;
        }
        let count = format!("--max-count={}", args.max_count.clamp(1, 50));
        let mut command = vec!["log", "--oneline", "--decorate", &count];
        if let Some(path) = &args.path {
            command.extend(["--", path]);
        }
        match self.git(&command).await {
            Ok(log) => Ok(or_note(log, "No commits.")),
            Err(error) if error.to_string().contains("does not have any commits") => Ok("No commits.".to_owned()),
            Err(error) => Err(error),
        }
    }

    async fn git_commit(&self, arguments: &str) -> Result<String> {
        let (message, paths) = self.commit_args(arguments)?;
        if !paths.is_empty() {
            let mut add = vec!["add", "--"];
            add.extend(paths.iter().map(String::as_str));
            self.git(&add).await?;
        }
        match self.git(&["commit", "-m", &message, "--"]).await {
            Ok(stdout) => Ok(format!("Committed.\n{stdout}")),
            Err(error) if error.to_string().contains("nothing to commit") => {
                bail!("nothing to commit")
            }
            Err(error) => Err(error),
        }
    }

    /// Run Python the model wrote, as a script in the workspace: a chat's
    /// calculator, data tool and plotter. It runs the way `bash` runs
    /// a command, with its timeout and output limits.
    async fn run_python(&self, arguments: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct Args {
            code: String,
            #[serde(default = "default_timeout")]
            timeout_seconds: u64,
        }

        let args: Args = parse_args(arguments)?;
        if args.code.trim().is_empty() {
            bail!("code cannot be empty");
        }
        let script = std::env::temp_dir().join(format!("abacus-python-{}.py", uuid::Uuid::new_v4()));
        fs::write(&script, &args.code).context("could not write the script")?;
        let python = if cfg!(windows) { "python" } else { "python3" };
        let command = json!({
            "command": format!("{python} \"{}\"", script.display()),
            "timeout_seconds": args.timeout_seconds,
        });
        let result = self.run_command(&command.to_string()).await;
        let _ = fs::remove_file(&script);
        result
    }

    async fn run_command(&self, arguments: &str) -> Result<String> {
        #[derive(Deserialize)]
        struct Args {
            command: String,
            #[serde(default = "default_timeout")]
            timeout_seconds: u64,
        }

        let args: Args = parse_args(arguments)?;
        if args.command.trim().is_empty() {
            bail!("command cannot be empty");
        }

        let mut command = Command::new(self.shell.program());
        command.args(self.shell.flags()).arg(&args.command);

        command
            .current_dir(&self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        // Tools must never own the user's terminal. ssh and friends write
        // password prompts straight to /dev/tty and read keystrokes from it:
        // in raw mode that both corrupts the transcript and steals typing.
        // Detaching into a new session removes the controlling terminal, so
        // those writes fail (visibly, in captured stderr) instead of landing
        // in the UI. The env knobs make the usual prompters fail cleanly too.
        command.envs([
            ("GIT_TERMINAL_PROMPT", "0"),
            ("SSH_ASKPASS_REQUIRE", "force"),
            ("SSH_ASKPASS", "/bin/false"),
            ("DISPLAY", "none"),
            ("DEBIAN_FRONTEND", "noninteractive"),
        ]);
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            // SAFETY: pre_exec runs between fork and exec in the child only;
            // setsid is async-signal-safe and the closure touches nothing else.
            let std_command = command.as_std_mut();
            unsafe {
                std_command.pre_exec(|| {
                    // setsid: leave the terminal's session so no controlling TTY is
                    // inherited. Same extern pattern as cron.rs.
                    unsafe extern "C" {
                        fn setsid() -> i32;
                    }
                    if setsid() < 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
        }

        // A command that visibly sleeps needs at least that long: the model
        // writes `sleep 180 && retry` in good faith and the default 120s
        // timeout used to kill it mid-wait. The declared sleep total (plus
        // grace for the work around it) raises the floor, capped at 10 minutes.
        let requested = args.timeout_seconds.clamp(1, 600);
        let sleep_floor = declared_sleep_seconds(&args.command).map(|seconds| (seconds + 30).min(600)).unwrap_or(0);
        let duration = Duration::from_secs(requested.max(sleep_floor));
        let mut child = command.spawn().context("could not start command")?;
        let mut group = ProcessGroup(child.id());
        let stdout = child.stdout.take().context("could not capture stdout")?;
        let stderr = child.stderr.take().context("could not capture stderr")?;
        let per_stream_limit = self.output_limit.max(2_000) / 2;
        let stdout_task = tokio::spawn(read_capped(stdout, per_stream_limit));
        let stderr_task = tokio::spawn(read_capped(stderr, per_stream_limit));
        let status = match timeout(duration, child.wait()).await {
            Ok(status) => {
                // Finished on its own: anything it left running in the
                // background was its own business, as before.
                group.disarm();
                status?
            }
            Err(_) => {
                let _ = child.kill().await;
                stdout_task.abort();
                stderr_task.abort();
                bail!("command timed out after {} seconds", duration.as_secs());
            }
        };
        let stdout = finish_reader(stdout_task).await?;
        let stderr = finish_reader(stderr_task).await?;
        let code = status.code().map_or("signal".to_owned(), |code| code.to_string());
        let stdout = String::from_utf8_lossy(&stdout);
        let stderr = String::from_utf8_lossy(&stderr);
        let hint = windows_cmd_hint(self.shell, &args.command, status.success());
        Ok(format!("exit: {code}\nstdout:\n{stdout}\nstderr:\n{stderr}{hint}"))
    }
}

/// When `cmd.exe` fails on a command with common Unix quoting traps (`'...'`,
/// `$(...)`, heredocs `<<`, or `;` chaining), append a 1-line recovery hint so
/// the model fixes it on the next try instead of looping on quoting retries.
pub(crate) fn windows_cmd_hint(shell: Shell, command: &str, succeeded: bool) -> &'static str {
    if succeeded || shell != Shell::Cmd {
        return "";
    }
    if command.contains('\'') || command.contains("$(") || command.contains("<<") {
        return "\nhint: cmd.exe treats single quotes literally and does not support $(...) or heredocs — use double quotes \"...\" and && chaining, or prefer read_file/edit_file/glob/grep.";
    }
    ""
}

/// A command's process group, killed whole if the command is abandoned before
/// it finishes: an interrupted turn, a stopped subagent, a timeout. The command
/// runs in its own session (setsid above), so its pid is also its group id.
/// `kill_on_drop` alone only reaches the shell, and what the shell started
/// (`sleep 45`, a build) would keep running with nobody waiting on it.
struct ProcessGroup(Option<u32>);

impl ProcessGroup {
    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for ProcessGroup {
    fn drop(&mut self) {
        #[cfg(unix)]
        if let Some(id) = self.0.and_then(|id| i32::try_from(id).ok()) {
            unsafe extern "C" {
                fn kill(pid: i32, signal: i32) -> i32;
            }
            const SIGKILL: i32 = 9;
            // SAFETY: kill(2) only sends a signal; a negative pid addresses the
            // group this command leads, and nothing else.
            unsafe {
                kill(-id, SIGKILL);
            }
        }
    }
}

impl ToolExecutor {
    /// Resolve a path for *reading*. Unlike the write resolvers this may leave
    /// the workspace, but only for a path the safety layer has already
    /// approved. Banning outside reads outright did not stop the agent seeing
    /// those files — it had a shell — it just taught it to reach them the
    /// expensive way, through an interpreter.
    fn resolve_for_read(&self, raw: &str) -> Result<PathBuf> {
        let path = Path::new(raw);
        let joined = if path.is_absolute() { path.to_path_buf() } else { self.root.join(path) };
        let canonical = joined.canonicalize().with_context(|| format!("path does not exist: {raw}"))?;
        if canonical.starts_with(&self.root) {
            return Ok(canonical);
        }
        if self.outside_reads.read().is_ok_and(|approved| approved.contains(&canonical)) {
            return Ok(canonical);
        }
        bail!("path is outside the workspace and was not approved for reading: {}", canonical.display())
    }

    fn resolve_existing(&self, raw: &str) -> Result<PathBuf> {
        let joined = workspace_join(&self.root, raw)?;
        let canonical = joined.canonicalize().with_context(|| format!("path does not exist: {raw}"))?;
        ensure_inside(&self.root, &canonical)?;
        Ok(canonical)
    }

    fn resolve_for_write(&self, raw: &str) -> Result<PathBuf> {
        let joined = workspace_join(&self.root, raw)?;
        if joined.exists() {
            return self.resolve_existing(raw);
        }

        let mut ancestor = joined.parent();
        while let Some(path) = ancestor {
            if path.exists() {
                let canonical = path.canonicalize()?;
                ensure_inside(&self.root, &canonical)?;
                return Ok(joined);
            }
            ancestor = path.parent();
        }
        bail!("could not resolve parent directory for {raw}")
    }

    fn resolve_mutation_existing(&self, raw: &str) -> Result<PathBuf> {
        let joined = workspace_join(&self.root, raw)?;
        let canonical = self.resolve_existing(raw)?;
        guard_secret(&joined)?;
        guard_secret(&canonical)?;
        Ok(joined)
    }

    fn resolve_mutation_for_write(&self, raw: &str) -> Result<PathBuf> {
        let joined = workspace_join(&self.root, raw)?;
        if fs::symlink_metadata(&joined).is_ok() {
            self.resolve_mutation_existing(raw)
        } else {
            let path = self.resolve_for_write(raw)?;
            guard_secret(&path)?;
            Ok(path)
        }
    }
}

/// `run_python`, offered in a chat (see [`crate::agent::CHAT_TOOLS`]).
pub fn python_tool_spec() -> Value {
    tool(
        "run_python",
        "Run a Python 3 script and get what it prints. Use it for calculations, data work, and anything better computed than guessed. Each call is a fresh process; files it writes stay in the chat's folder.",
        [
            req("code", string("The whole script; print what you want to see")),
            opt(
                "description",
                string(
                    "Say what this is for in a few plain words, starting with an -ing verb ('Computing the loan payments')",
                ),
            ),
            opt("timeout_seconds", integer("Timeout, defaults to 120 and caps at 600")),
        ],
    )
}

/// What `bash` runs commands through. Named `bash` everywhere, because that is
/// the name models reach for; where the shell is something else the
/// description says so plainly, so a model on Windows does not write bash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shell {
    Bash,
    /// A Unix without bash, such as a bare Alpine image.
    Sh,
    Cmd,
    PowerShell,
}

impl Default for Shell {
    /// This machine's, with Windows on cmd until the setting says otherwise.
    fn default() -> Self {
        Self::resolve(crate::config::WindowsShell::default())
    }
}

impl Shell {
    /// The shell for this machine: bash where there is one, else sh; on
    /// Windows, whichever the `windows_shell` setting picks.
    pub fn resolve(windows: crate::config::WindowsShell) -> Self {
        if cfg!(windows) {
            return match windows {
                crate::config::WindowsShell::Cmd => Self::Cmd,
                crate::config::WindowsShell::Powershell => Self::PowerShell,
            };
        }
        static HAS_BASH: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        let has_bash = *HAS_BASH.get_or_init(|| {
            std::env::var_os("PATH")
                .is_some_and(|path| std::env::split_paths(&path).any(|dir| dir.join("bash").is_file()))
        });
        if has_bash { Self::Bash } else { Self::Sh }
    }

    fn program(self) -> &'static str {
        match self {
            Self::Bash => "bash",
            Self::Sh => "sh",
            Self::Cmd => "cmd",
            Self::PowerShell => "powershell",
        }
    }

    /// Everything before the command itself. A login shell, as before, so a
    /// PATH set in the profile holds; PowerShell skips its profile, which is
    /// slow and prints.
    fn flags(self) -> &'static [&'static str] {
        match self {
            Self::Bash | Self::Sh => &["-lc"],
            Self::Cmd => &["/C"],
            Self::PowerShell => &["-NoLogo", "-NoProfile", "-NonInteractive", "-Command"],
        }
    }

    fn description(self) -> &'static str {
        match self {
            Self::Bash => "Run a bash command in the workspace folder.",
            Self::Sh => {
                "Run a shell command in the workspace folder. Commands run through sh, not bash, because bash is not \
                 installed here: write POSIX shell."
            }
            Self::Cmd => {
                "Run a command in the workspace folder on this Windows machine. Commands run through cmd.exe \
                 (`cmd /C`), not bash: use Windows commands (dir, type, findstr, where), chain with `&&` (not `;`), \
                 and always use double quotes `\"...\"` rather than single quotes `'...'` (cmd.exe treats single \
                 quotes as literal characters). Avoid multi-line scripts or heredocs; prefer read_file/edit_file/glob/grep \
                 for file inspection and edits."
            }
            Self::PowerShell => {
                "Run a command in the workspace folder on this Windows machine. Commands run through Windows \
                 PowerShell (`powershell -Command`), not bash: write PowerShell (Get-ChildItem, Get-Content, \
                 Select-String), not Unix commands."
            }
        }
    }
}

/// `bash`, described for the shell it will actually run in.
pub fn shell_tool_spec(shell: Shell) -> Value {
    tool(
        "bash",
        shell.description(),
        [
            req("command", string("The command to run")),
            opt(
                "description",
                string(
                    "Say what this is for in a few plain words, starting with an -ing verb: the person reads it in place of the command ('Running the unit tests', 'Checking which branch this is')",
                ),
            ),
            opt(
                "timeout_seconds",
                integer(
                    "Timeout, defaults to 120 and caps at 600; a declared `sleep` in the command raises the floor automatically",
                ),
            ),
        ],
    )
}

/// Tools that were renamed or folded into another, and the tool that answers
/// for each now. A session from before still holds calls by the old name, and
/// a model reading it tends to make them again; each takes the same arguments.
pub fn current_name(name: &str) -> Option<&'static str> {
    Some(match name {
        "run_command" => "bash",
        "read_page" => "fetch",
        "read_files" => "read_file",
        "list_files" => "glob",
        _ => return None,
    })
}

pub fn tool_specs() -> Vec<Value> {
    vec![
        tool(
            "grep",
            "Fast gitignore-aware regex search across workspace text files. Use this before opening files.",
            [
                req("query", string("Rust-compatible regular expression")),
                opt(
                    "description",
                    string(
                        "Say what this is for in a few plain words, starting with an -ing verb: the person reads it in place of the pattern ('Finding every caller of stock_report')",
                    ),
                ),
                opt("path", string("Workspace-relative path; defaults to .")),
                opt("glob", strings("Optional include globs such as **/*.rs")),
                opt("case_sensitive", boolean("Defaults to true")),
                opt("max_results", integer("Defaults to 200, maximum 2000")),
                opt("context", integer("Lines of context around each match, 0-10; defaults to 0")),
            ],
        ),
        tool(
            "glob",
            "Find files and directories by gitignore-aware glob pattern, or leave out the pattern to list a directory.",
            [
                opt("pattern", string("Glob such as src/**/*.rs; omit to list everything under path")),
                opt(
                    "description",
                    string(
                        "Say what this is for in a few plain words, starting with an -ing verb: the person reads it in place of the glob ('Listing the migrations')",
                    ),
                ),
                opt("path", string("Workspace-relative search root; defaults to .")),
                opt(
                    "depth",
                    integer("Maximum directory depth, 1-8; defaults to 3 without a pattern, unlimited with one"),
                ),
                opt("max_results", integer("Defaults to 500")),
            ],
        ),
        tool(
            "read_file",
            "Read UTF-8 text files with line numbers. To look at several files, pass them all in paths: one call instead of many.",
            [
                opt("path", string("Workspace-relative file path")),
                opt(
                    "paths",
                    json!({"type": "array", "items": {"type": "string"}, "description": "Several workspace-relative file paths, up to 20", "maxItems": MAX_READ_PATHS}),
                ),
                opt("offset", integer("First line, one-based")),
                opt("limit", integer("Maximum lines per file, defaults to 400")),
            ],
        ),
        tool(
            "edit_file",
            "Replace one exact text occurrence in an existing file.",
            [
                req("path", string("Workspace-relative file path")),
                opt("old_text", string("Exact text that occurs once")),
                opt("new_text", string("Replacement text")),
                opt(
                    "edits",
                    json!({"type": "array", "description": "Optional ordered batch of exact replacements", "items": {"type": "object", "properties": {"old_text": {"type": "string"}, "new_text": {"type": "string"}}, "required": ["old_text", "new_text"]}}),
                ),
            ],
        ),
        tool(
            "write_file",
            "Create or completely replace a UTF-8 text file.",
            [req("path", string("Workspace-relative file path")), req("content", string("Complete file content"))],
        ),
        tool(
            "apply_patch",
            "Apply a unified diff to one or more workspace files. Prefer this for precise multi-file changes.",
            [req("patch", string("Complete unified diff, including ---/+++ file headers and @@ hunks"))],
        ),
        tool(
            "delete_file",
            "Delete a workspace file or, with recursive=true, a directory.",
            [
                req("path", string("Workspace-relative path")),
                opt("recursive", boolean("Required when deleting a directory")),
            ],
        ),
        tool(
            "move_file",
            "Move or rename a file or directory inside the workspace.",
            [
                req("source", string("Existing workspace-relative path")),
                req("destination", string("New workspace-relative path")),
                opt("overwrite", boolean("Replace an existing destination; defaults to false")),
            ],
        ),
        tool(
            "git_diff",
            "Show a repository diff without modifying anything. Defaults to the working tree against HEAD; pass base/head to diff a commit or revision range.",
            [
                opt("staged", boolean("Show staged changes (against the index, or against base when set)")),
                opt("path", string("Optional workspace-relative path filter")),
                opt("base", string("Optional revision to diff from, such as HEAD~1, a commit sha, or a branch")),
                opt(
                    "head",
                    string(
                        "Optional revision to diff to; requires base. base+head shows what changed between two revisions",
                    ),
                ),
            ],
        ),
        tool("git_status", "Show branch state plus staged, unstaged, and untracked files.", []),
        tool(
            "git_log",
            "Show recent commits, optionally restricted to a workspace path.",
            [
                opt("max_count", integer("Number of commits, defaults to 10 and caps at 50")),
                opt("path", string("Optional workspace-relative path filter")),
            ],
        ),
        tool(
            "git_commit",
            "Stage optional workspace paths and create a git commit. Never pushes. Approval-gated.",
            [
                req("message", string("Commit message, 1-2000 characters")),
                opt(
                    "paths",
                    json!({"type": "array", "items": {"type": "string"}, "description": "Optional workspace-relative paths to stage before committing; omit to commit already-staged changes", "maxItems": 100}),
                ),
            ],
        ),
        shell_tool_spec(Shell::default()),
        // ask_user is exposed alongside the regular tool specs but has special
        // dispatch in the TUI: it pops a modal asking the user a multi-choice
        // or free-text question, returning the answer as the tool output.
        tool(
            "ask_user",
            "Ask the user a question when a decision, clarification, or sign-off is needed before continuing. Provide 2-4 mutually exclusive options; the user can pick one or type a custom answer. Use sparingly — only when the answer genuinely blocks progress or a major preference is at stake.",
            [
                req("question", string("The question to ask the user; shown at the top of the prompt.")),
                opt("header", string("Short topic label shown on the modal border (e.g. \"Test framework\").")),
                req(
                    "options",
                    json!({"type": "array", "items": {"type": "object", "properties": {"label": {"type": "string", "description": "1-5 word choice label shown to the user."}, "description": {"type": "string", "description": "One sentence explaining the option."}, "preview": {"type": "string", "description": "Optional longer preview of what the option implies."}}, "required": ["label"]}, "minItems": 2, "maxItems": 4}),
                ),
                opt("multi_select", boolean("Allow picking multiple options (default false).")),
            ],
        ),
    ]
}

/// The files a `read_file` call names: `path`, then each of `paths`, blanks
/// dropped. The safety layer clears the same list before the call runs.
pub fn read_targets(args: &Value) -> Vec<String> {
    std::iter::once(&args["path"])
        .chain(args["paths"].as_array().into_iter().flatten())
        .filter_map(Value::as_str)
        .filter(|path| !path.trim().is_empty())
        .map(str::to_owned)
        .collect()
}

fn workspace_join(root: &Path, raw: &str) -> Result<PathBuf> {
    let path = Path::new(raw);
    if path.is_absolute() {
        bail!("absolute paths are not allowed: {raw}");
    }
    if path.components().any(|part| matches!(part, Component::ParentDir | Component::RootDir | Component::Prefix(_))) {
        bail!("parent path traversal is not allowed: {raw}");
    }
    Ok(root.join(path))
}

fn ensure_inside(root: &Path, path: &Path) -> Result<()> {
    if !path.starts_with(root) {
        bail!("path escapes the workspace: {}", path.display());
    }
    Ok(())
}

/// Prune version-control metadata directories from a workspace walk. We keep
/// other hidden files (so `.github`, dotfiles, etc. remain searchable), but a
/// `.git` directory holds thousands of loose objects and is never worth reading
/// — descending into it made `grep`/`glob`/`list_files` take tens of seconds.
/// Everything under `base` that git would not ignore, hidden files included.
fn walk(base: &Path, depth: Option<usize>) -> impl Iterator<Item = ignore::DirEntry> {
    WalkBuilder::new(base)
        .max_depth(depth)
        .hidden(false)
        .git_ignore(true)
        .git_global(false)
        .filter_entry(skip_vcs_dir)
        .build()
        .filter_map(Result::ok)
}

fn skip_vcs_dir(entry: &ignore::DirEntry) -> bool {
    if entry.depth() == 0 {
        return true;
    }
    !matches!(entry.file_name().to_str(), Some(".git" | ".hg" | ".svn" | ".jj"))
}

/// The read-side guard. Templates pass, production files never do, and a real
/// `.env` passes only once the safety layer has cleared it. Writes keep the
/// strict `guard_secret` below — loosening reads is about answering config
/// questions, not about editing anyone's credentials.
fn guard_secret_read(path: &Path, approved: &OutsideReads) -> Result<()> {
    match crate::safety::env_file_verdict(path) {
        crate::safety::Verdict::Allow => Ok(()),
        crate::safety::Verdict::Deny => {
            bail!("access to production environment files is blocked")
        }
        crate::safety::Verdict::Unclear => {
            if approved.read().is_ok_and(|approved| approved.contains(path)) {
                Ok(())
            } else {
                bail!("access to this environment file was not approved")
            }
        }
    }
}

fn guard_secret(path: &Path) -> Result<()> {
    for component in path.components() {
        let name = component.as_os_str().to_string_lossy().to_ascii_lowercase();
        if (name == ".env" || name.starts_with(".env.")) && name != ".env.example" {
            bail!("access to secret environment files is blocked");
        }
    }
    Ok(())
}

fn write_text_atomic(path: &Path, content: &str) -> Result<()> {
    let parent = path.parent().context("file has no parent directory")?;
    let nonce = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default().as_nanos();
    let temp = parent.join(format!(".abacus-write-{}-{nonce}.tmp", std::process::id()));
    let mut file = File::create(&temp)?;
    if let Ok(metadata) = path.metadata() {
        file.set_permissions(metadata.permissions())?;
    }
    file.write_all(content.as_bytes())?;
    file.sync_all()?;
    drop(file);

    #[cfg(windows)]
    if path.exists() {
        fs::remove_file(path)?;
    }
    if let Err(error) = fs::rename(&temp, path) {
        let _ = fs::remove_file(&temp);
        return Err(error.into());
    }
    #[cfg(unix)]
    File::open(parent)?.sync_all()?;
    Ok(())
}

async fn read_capped<R: AsyncRead + Unpin>(mut reader: R, limit: usize) -> Result<Vec<u8>> {
    let mut kept = Vec::with_capacity(limit.min(16_384));
    let mut buffer = [0_u8; 8_192];
    let mut truncated = false;
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        let remaining = limit.saturating_sub(kept.len());
        if remaining > 0 {
            kept.extend_from_slice(&buffer[..read.min(remaining)]);
        }
        if read > remaining {
            truncated = true;
        }
    }
    if truncated {
        kept.extend_from_slice(b"\n... output truncated while command continued\n");
    }
    Ok(kept)
}

async fn finish_reader(mut task: tokio::task::JoinHandle<Result<Vec<u8>>>) -> Result<Vec<u8>> {
    match timeout(Duration::from_secs(2), &mut task).await {
        Ok(result) => result?,
        Err(_) => {
            task.abort();
            Ok(b"... output pipe remained open after command exit\n".to_vec())
        }
    }
}

fn parse_args<T: for<'de> Deserialize<'de>>(arguments: &str) -> Result<T> {
    serde_json::from_str(arguments).context("invalid tool arguments")
}

/// What [`truncate`] leaves where it cut.
pub(crate) const OUTPUT_TRUNCATED: &str = "\n… output truncated";

fn truncate(value: String, max: usize) -> String {
    crate::text::clip_bytes(&value, max, OUTPUT_TRUNCATED)
}

fn unified_diff(path: &str, old: &str, new: &str) -> String {
    if old == new {
        return "No changes.".to_owned();
    }
    TextDiff::from_lines(old, new)
        .unified_diff()
        .context_radius(3)
        .header(&format!("a/{path}"), &format!("b/{path}"))
        .to_string()
}

fn validate_patch(root: &Path, patch: &str) -> Result<()> {
    if patch.trim().is_empty() {
        bail!("patch cannot be empty");
    }
    if patch.len() > 2_000_000 {
        bail!("patch exceeds the 2 MB limit");
    }

    let mut paths = 0;
    for relative in patch_paths(patch) {
        if relative.starts_with('"') {
            bail!("quoted patch paths are not supported; use workspace-relative UTF-8 paths");
        }
        let joined = workspace_join(root, relative)?;
        guard_secret(&joined)?;
        if joined.exists() {
            ensure_inside(root, &joined.canonicalize()?)?;
        } else {
            let mut ancestor = joined.parent();
            let mut checked = false;
            while let Some(path) = ancestor {
                if path.exists() {
                    ensure_inside(root, &path.canonicalize()?)?;
                    checked = true;
                    break;
                }
                ancestor = path.parent();
            }
            if !checked {
                bail!("could not resolve patch path {relative}");
            }
        }
        paths += 1;
    }
    if paths == 0 {
        bail!("patch has no workspace file headers");
    }
    Ok(())
}

/// The workspace-relative paths a patch's file headers name.
fn patch_paths(patch: &str) -> Vec<&str> {
    patch
        .lines()
        .filter_map(|line| line.strip_prefix("--- ").or_else(|| line.strip_prefix("+++ ")))
        .map(|raw| raw.split('\t').next().unwrap_or(raw).trim())
        .filter(|raw| *raw != "/dev/null")
        .map(|raw| raw.strip_prefix("a/").or_else(|| raw.strip_prefix("b/")).unwrap_or(raw))
        .collect()
}

async fn run_git_apply(root: &Path, patch: &str, check: bool) -> Result<()> {
    let mut command = Command::new("git");
    // Disable autocrlf so a `\n` patch applies byte-for-byte regardless of the
    // host git config (Windows defaults to core.autocrlf=true, which otherwise
    // rewrites line endings and breaks the apply).
    command.args(["-c", "core.autocrlf=false", "apply", "--whitespace=nowarn"]);
    if check {
        command.arg("--check");
    }
    command
        .arg("-")
        .current_dir(root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child = command.spawn().context("could not start git apply")?;
    child.stdin.take().context("could not open git apply stdin")?.write_all(patch.as_bytes()).await?;
    let output = timeout(Duration::from_secs(30), child.wait_with_output())
        .await
        .map_err(|_| anyhow!("git apply timed out"))??;
    if !output.status.success() {
        bail!("git apply failed: {}", String::from_utf8_lossy(&output.stderr));
    }
    Ok(())
}

fn build_globs(patterns: &[String]) -> Result<Option<GlobSet>> {
    if patterns.is_empty() {
        return Ok(None);
    }
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        builder.add(Glob::new(pattern).with_context(|| format!("invalid glob: {pattern}"))?);
    }
    Ok(Some(builder.build()?))
}

fn default_offset() -> usize {
    1
}
fn default_limit() -> usize {
    400
}
fn default_depth() -> usize {
    3
}
fn default_timeout() -> u64 {
    120
}

/// Total seconds of `sleep` a shell command declares, or `None` when it has
/// none. Reads `sleep 30`, `sleep 2m`, `sleep 90s` — the forms both `sleep(1)`
/// variants accept — anywhere in the command line.
fn declared_sleep_seconds(command: &str) -> Option<u64> {
    let mut total = 0_u64;
    let mut found = false;
    let mut words = command.split_whitespace().peekable();
    while let Some(word) = words.next() {
        // `(sleep 90)`, `x; sleep 5` — shell punctuation sticks to the word.
        if word.trim_start_matches(['(', ';', '&', '|', '{']) != "sleep" {
            continue;
        }
        let Some(argument) = words.peek() else {
            continue;
        };
        let argument = argument.trim_end_matches([';', ')', '&', '|']);
        let (digits, unit) = match argument.chars().last() {
            Some('s') => (&argument[..argument.len() - 1], 1),
            Some('m') => (&argument[..argument.len() - 1], 60),
            Some('h') => (&argument[..argument.len() - 1], 3600),
            _ => (argument, 1),
        };
        if let Ok(value) = digits.parse::<f64>()
            && value.is_finite()
            && value >= 0.0
        {
            total = total.saturating_add((value * unit as f64).ceil() as u64);
            found = true;
        }
    }
    found.then_some(total)
}
fn default_true() -> bool {
    true
}
fn default_search_limit() -> usize {
    200
}
fn default_glob_limit() -> usize {
    500
}
fn default_log_limit() -> usize {
    10
}
fn dot() -> String {
    ".".to_owned()
}

fn merge_windows(hits: &[usize], context: usize, line_count: usize) -> Vec<(usize, usize)> {
    let mut windows: Vec<(usize, usize)> = Vec::new();
    for &index in hits {
        let start = index.saturating_sub(context);
        let end = (index + context).min(line_count.saturating_sub(1));
        match windows.last_mut() {
            Some((_, tail)) if *tail + 1 >= start => *tail = (*tail).max(end),
            _ => windows.push((start, end)),
        }
    }
    windows
}

fn lookup_snippet(lines: &[(usize, String)], index: usize) -> Option<&str> {
    lines.binary_search_by_key(&index, |(idx, _)| *idx).ok().map(|pos| lines[pos].1.as_str())
}

fn validate_ref(value: &str) -> Result<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        bail!("revision cannot be empty");
    }
    if trimmed.len() > 200
        || trimmed.starts_with('-')
        || trimmed.contains("..")
        || trimmed.contains(':')
        || trimmed.chars().any(|c| c.is_whitespace())
    {
        bail!("invalid revision {trimmed:?}");
    }
    Ok(trimmed.to_owned())
}

#[cfg(test)]
mod tests {

    #[test]
    fn subagent_calls_are_summarised_by_worker_name() {
        let call = |name: &str, arguments: &str| {
            super::ToolCall { id: "1".into(), name: name.into(), arguments: arguments.into() }.summary()
        };
        assert_eq!(
            call(
                "spawn_subagents",
                r#"{"tasks":[{"name":"Readme survey","prompt":"long"},{"name":"FizzBuzz audit","prompt":"long"}]}"#
            ),
            "Readme survey, FizzBuzz audit"
        );
        assert_eq!(call("send_message", r#"{"to":"Readme survey","message":"and the tests?"}"#), "Readme survey");
        assert_eq!(call("browser_navigate", r#"{"url":"https://example.com"}"#), "https://example.com");
        assert_eq!(call("browser_click", r#"{"ref":7,"element":"Sign in button"}"#), "Sign in button");
        assert_eq!(call("browser_click", r#"{"ref":7}"#), "element 7");
        assert_eq!(call("browser_read_page", "{}"), "");
    }

    /// What a call is for reads in place of its command or pattern, when the
    /// model said, and those tools offer the field.
    #[test]
    fn a_call_says_what_it_is_for_when_the_model_did() {
        let call = |arguments: &str| {
            super::ToolCall { id: "1".into(), name: "bash".into(), arguments: arguments.into() }.description()
        };
        assert_eq!(
            call(r#"{"command":"cargo test","description":"  Running the\n unit tests "}"#).as_deref(),
            Some("Running the unit tests")
        );
        assert_eq!(call(r#"{"command":"cargo test","description":"  "}"#), None);
        assert_eq!(call(r#"{"command":"cargo test"}"#), None);
        let long = call(&format!(r#"{{"command":"x","description":"{}"}}"#, "a".repeat(300))).unwrap();
        assert_eq!((long.chars().count(), long.ends_with('…')), (121, true), "clipped to 120, then the ellipsis");
        let described: Vec<String> = super::tool_specs()
            .iter()
            .filter(|spec| spec["function"]["parameters"]["properties"].get("description").is_some())
            .filter_map(|spec| spec["function"]["name"].as_str().map(str::to_owned))
            .collect();
        assert_eq!(described, ["grep", "glob", "bash"]);
    }

    #[test]
    fn declared_sleep_raises_the_command_timeout_floor() {
        assert_eq!(declared_sleep_seconds("sleep 180 && cargo test"), Some(180));
        assert_eq!(declared_sleep_seconds("sleep 2m; echo done"), Some(120));
        assert_eq!(declared_sleep_seconds("sleep 30s && sleep 45"), Some(75), "multiple sleeps sum");
        assert_eq!(declared_sleep_seconds("(sleep 90) & wait"), Some(90));
        assert_eq!(declared_sleep_seconds("cargo test"), None);
        assert_eq!(declared_sleep_seconds("echo sleep"), None);
    }
    use super::*;

    fn tool_call(name: &str, arguments: impl Into<String>) -> ToolCall {
        ToolCall { id: "1".into(), name: name.into(), arguments: arguments.into() }
    }
    use std::process::Command as StdCommand;
    use tempfile::tempdir;

    /// A chat's Python runs in the chat's folder and answers with what it
    /// printed; the script it ran is not left behind.
    #[cfg(unix)]
    #[tokio::test]
    async fn python_runs_in_the_workspace_and_answers_with_its_output() {
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        let tools = ToolExecutor::new(root.clone());
        let code = "import os\nopen('out.txt', 'w').write('kept')\nprint(sum(range(10)), os.getcwd())";
        let call = tool_call("run_python", serde_json::json!({"code": code}).to_string());
        let output = tools.execute(&call).await;
        assert!(output.contains("45") && output.contains(&*root.to_string_lossy()), "{output}");
        assert_eq!(fs::read_to_string(root.join("out.txt")).unwrap(), "kept");
        assert_eq!(call.summary(), "import os");
        assert!(call.needs_approval(), "Python is reviewed like a command");
        assert!(tools.execute(&tool_call("run_python", r#"{"code":"  "}"#)).await.starts_with("Error"));
    }

    #[tokio::test]
    async fn grep_skips_the_git_directory() {
        // Regression: walking `.git` (thousands of loose objects) made grep take
        // tens of seconds. A `.git` subtree must be pruned; real files still hit.
        let dir = tempdir().unwrap();
        let root = dir.path().canonicalize().unwrap();
        fs::create_dir(root.join(".git")).unwrap();
        fs::write(root.join(".git").join("config"), "needle inside git\n").unwrap();
        fs::write(root.join("real.txt"), "needle in real file\n").unwrap();
        let tools = ToolExecutor::new(root);
        let call = tool_call("grep", r#"{"query":"needle"}"#);
        let output = tools.execute(&call).await;
        assert!(output.contains("real.txt"), "should match real files");
        assert!(!output.contains(".git"), "must not descend into .git: {output}");
    }

    #[tokio::test]
    async fn reads_outside_the_workspace_need_approval_first() {
        let outer = tempdir().unwrap();
        let workspace = outer.path().join("project");
        fs::create_dir(&workspace).unwrap();
        let secret = outer.path().join("notes.txt");
        fs::write(&secret, "outside content").unwrap();
        let workspace = workspace.canonicalize().unwrap();

        let approved = OutsideReads::default();
        let tools = ToolExecutor::new(workspace).with_outside_reads(approved.clone());
        let call = tool_call("read_file", json!({"path": secret}).to_string());

        // Nothing approved yet: the read is refused, and says why.
        let refused = tools.execute(&call).await;
        assert!(refused.contains("outside the workspace"), "unapproved: {refused}");
        assert!(!refused.contains("outside content"), "no content leaked");

        // The safety layer clears it, and the same call now works — this is
        // the seam that stops the model shelling out to read the file instead.
        approved.write().unwrap().insert(secret.canonicalize().unwrap());
        let allowed = tools.execute(&call).await;
        assert!(allowed.contains("outside content"), "approved: {allowed}");
    }

    /// Approval covers reading only: an approved path is still not writable.
    #[tokio::test]
    async fn approval_does_not_extend_to_writing() {
        let outer = tempdir().unwrap();
        let workspace = outer.path().join("project");
        fs::create_dir(&workspace).unwrap();
        let target = outer.path().join("notes.txt");
        fs::write(&target, "original").unwrap();
        let workspace = workspace.canonicalize().unwrap();

        let approved = OutsideReads::default();
        approved.write().unwrap().insert(target.canonicalize().unwrap());
        let tools = ToolExecutor::new(workspace).with_outside_reads(approved);
        let call = tool_call("write_file", format!(r#"{{"path":"{}","content":"overwritten"}}"#, target.display()));
        let result = tools.execute(&call).await;
        assert!(
            result.to_lowercase().contains("absolute")
                || result.to_lowercase().contains("outside")
                || result.to_lowercase().contains("escape"),
            "writes stay confined: {result}"
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "original");
    }

    #[tokio::test]
    async fn env_templates_are_readable_and_real_ones_need_clearing() {
        let dir = tempdir().unwrap();
        // Every one of these was refused by the old rule, which allowed only
        // the exact name `.env.example` — the strictness testers hit.
        for name in [".env.example", ".env.sample", ".env.template", ".env.dist", ".env.defaults"] {
            fs::write(dir.path().join(name), format!("TOKEN= # {name}")).unwrap();
        }
        fs::write(dir.path().join(".env"), "TOKEN=live-value").unwrap();
        fs::write(dir.path().join(".env.production"), "TOKEN=prod-value").unwrap();

        let approved = OutsideReads::default();
        let tools = ToolExecutor::new(dir.path().canonicalize().unwrap()).with_outside_reads(approved.clone());
        let read = |path: &str| tool_call("read_file", format!(r#"{{"path":"{path}"}}"#));

        for name in [".env.example", ".env.sample", ".env.template", ".env.dist", ".env.defaults"] {
            let output = tools.execute(&read(name)).await;
            assert!(output.contains("TOKEN="), "{name} should read: {output}");
        }

        // A real one is not banned outright — it waits to be cleared.
        let pending = tools.execute(&read(".env")).await;
        assert!(pending.contains("not approved"), "{pending}");
        assert!(!pending.contains("live-value"), "no contents leaked");
        approved.write().unwrap().insert(dir.path().canonicalize().unwrap().join(".env"));
        assert!(tools.execute(&read(".env")).await.contains("live-value"));

        // Production is the one case still refused whatever anyone decides.
        let production = tools.execute(&read(".env.production")).await;
        assert!(production.contains("production"), "{production}");
        assert!(!production.contains("prod-value"), "no contents leaked");
    }

    #[tokio::test]
    async fn exact_edit_rejects_ambiguous_replacement() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("file.txt"), "same\nsame\n").unwrap();
        let tools = ToolExecutor::new(dir.path().canonicalize().unwrap());
        let call = tool_call("edit_file", r#"{"path":"file.txt","old_text":"same","new_text":"new"}"#);
        assert!(tools.execute(&call).await.contains("found 2 matches"));
    }

    #[tokio::test]
    async fn grep_filters_by_glob() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("main.rs"), "needle\n").unwrap();
        fs::write(dir.path().join("notes.txt"), "needle\n").unwrap();
        let tools = ToolExecutor::new(dir.path().canonicalize().unwrap());
        let call = tool_call("grep", r#"{"query":"needle","glob":["**/*.rs","*.rs"]}"#);
        let output = tools.execute(&call).await;
        assert!(output.contains("main.rs:1"));
        assert!(!output.contains("notes.txt"));
    }

    #[tokio::test]
    async fn grep_emits_context_lines_around_matches() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("main.rs"), "one\ntwo\nneedle\nfour\nfive\nsix\nseven\neight\nneedle\nten\n")
            .unwrap();
        let tools = ToolExecutor::new(dir.path().canonicalize().unwrap());
        let call = tool_call("grep", r#"{"query":"needle","context":1}"#);
        let output = tools.execute(&call).await;
        // Match lines use the ":" marker, context lines use "-".
        assert!(output.contains("main.rs:3: needle"));
        assert!(output.contains("main.rs:2- two"));
        assert!(output.contains("main.rs:4- four"));
        assert!(output.contains("main.rs:9: needle"));
        assert!(output.contains("main.rs:10- ten"));
        // Disjoint groups are separated by "--"; adjacent windows would have merged.
        assert!(output.contains("--"));
    }

    #[tokio::test]
    async fn grep_ranks_files_with_most_matches_first() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("cold.rs"), "needle\n").unwrap();
        fs::write(dir.path().join("hot.rs"), "needle one\nneedle two\nneedle three\n").unwrap();
        let tools = ToolExecutor::new(dir.path().canonicalize().unwrap());
        let call = tool_call("grep", r#"{"query":"needle"}"#);
        let output = tools.execute(&call).await;
        let hot = output.find("hot.rs").expect("hot file listed");
        let cold = output.find("cold.rs").expect("cold file listed");
        assert!(hot < cold, "most-hit file renders first: {output}");
        assert!(output.contains("hot.rs (3 matches)"), "{output}");
        assert!(output.contains("cold.rs (1 match)"), "{output}");
    }

    #[tokio::test]
    async fn grep_caps_output_and_preserves_truncated_context() {
        let dir = tempdir().unwrap();
        let mut lines = Vec::new();
        for i in 1..=20 {
            lines.push(format!("before_{i}"));
            lines.push(format!("needle_{i}"));
            lines.push(format!("after_{i}"));
        }
        fs::write(dir.path().join("many.rs"), lines.join("\n")).unwrap();
        let tools = ToolExecutor::new(dir.path().canonicalize().unwrap());
        let call = tool_call("grep", r#"{"query":"needle_","max_results":2,"context":1}"#);
        let output = tools.execute(&call).await;
        assert!(output.contains("many.rs (20 matches)"), "{output}");
        assert!(output.contains("needle_1"), "{output}");
        assert!(output.contains("needle_2"), "{output}");
        assert!(!output.contains("needle_3"), "{output}");
        assert!(output.contains("… output capped at 2 matches"), "{output}");
    }

    #[tokio::test]
    async fn grep_stops_walk_once_collection_budget_is_reached() {
        let dir = tempdir().unwrap();
        for i in 0..15 {
            fs::write(dir.path().join(format!("f{i:02}.rs")), "needle a\nneedle b\n").unwrap();
        }
        let tools = ToolExecutor::new(dir.path().canonicalize().unwrap());
        let call = tool_call("grep", r#"{"query":"needle","max_results":2}"#);
        let output = tools.execute(&call).await;
        assert!(output.contains("… output capped at 2 matches"), "{output}");
        // Only 2 match lines emitted (1 file header + 2 match lines + 1 cap footer).
        assert_eq!(output.lines().filter(|l| l.contains(": needle ")).count(), 2, "{output}");
    }

    #[test]
    fn edit_approval_contains_unified_diff() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("file.txt"), "old\n").unwrap();
        let tools = ToolExecutor::new(dir.path().canonicalize().unwrap());
        let call = tool_call("edit_file", r#"{"path":"file.txt","old_text":"old","new_text":"new"}"#);
        let preview = tools.approval_details(&call);
        assert!(preview.contains("-old"));
        assert!(preview.contains("+new"));
    }

    /// Without a pattern, glob is the directory listing `list_files` was:
    /// shallow by default, the listed directory not among its own entries.
    #[tokio::test]
    async fn glob_without_a_pattern_lists_a_directory() {
        let dir = tempdir().unwrap();
        fs::create_dir_all(dir.path().join("src/a/b/c")).unwrap();
        fs::write(dir.path().join("src/main.rs"), "").unwrap();
        fs::write(dir.path().join("src/a/b/c/deep.rs"), "").unwrap();
        let tools = ToolExecutor::new(dir.path().canonicalize().unwrap());

        let call = tool_call("glob", r#"{"path":"src"}"#);
        assert_eq!(call.summary(), "files in src");
        assert_eq!(tool_call("glob", "{}").summary(), "files");
        assert_eq!(tool_call("glob", r#"{"pattern":"**/*.rs"}"#).summary(), "**/*.rs");
        let listed = tools.execute(&call).await;
        let lines: Vec<&str> = listed.lines().collect();
        assert!(lines.contains(&"src/main.rs") && lines.contains(&"src/a/b/c/"), "{listed}");
        assert!(!lines.contains(&"src/"), "the directory itself is not an entry: {listed}");
        assert!(!listed.contains("deep.rs"), "three levels by default: {listed}");

        let deeper = tools.execute(&tool_call("glob", r#"{"path":"src","depth":4}"#)).await;
        assert!(deeper.contains("src/a/b/c/deep.rs"), "{deeper}");
        let matched = tools.execute(&tool_call("glob", r#"{"pattern":"**/*.rs"}"#)).await;
        assert!(matched.contains("src/a/b/c/deep.rs"), "a pattern searches all the way down: {matched}");

        fs::create_dir(dir.path().join("empty")).unwrap();
        assert_eq!(tools.execute(&tool_call("glob", r#"{"path":"empty"}"#)).await, "(empty directory)");
    }

    #[tokio::test]
    async fn command_reader_discards_output_after_limit() {
        let input = vec![b'x'; 10_000];
        let output = read_capped(input.as_slice(), 128).await.unwrap();
        assert!(output.len() < 256);
        assert!(String::from_utf8_lossy(&output).contains("truncated"));
    }

    #[tokio::test]
    async fn applies_reviewable_multiline_patch() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("value.txt"), "one\ntwo\n").unwrap();
        let tools = ToolExecutor::new(dir.path().canonicalize().unwrap());
        let patch = unified_diff("value.txt", "one\ntwo\n", "one\nchanged\nthree\n");
        let call = tool_call("apply_patch", serde_json::to_string(&json!({"patch": patch})).unwrap());
        let preview = tools.approval_details(&call);
        assert!(preview.contains("+changed"));
        assert_eq!(tools.execute(&call).await, "Applied patch successfully.");
        assert_eq!(fs::read_to_string(dir.path().join("value.txt")).unwrap(), "one\nchanged\nthree\n");
    }

    #[tokio::test]
    async fn patch_rejects_traversal_and_secret_paths() {
        let dir = tempdir().unwrap();
        let tools = ToolExecutor::new(dir.path().canonicalize().unwrap());
        for patch in [
            "--- a/../outside\n+++ b/../outside\n@@ -0,0 +1 @@\n+x\n",
            "--- /dev/null\n+++ b/.env\n@@ -0,0 +1 @@\n+TOKEN=x\n",
        ] {
            let call = tool_call("apply_patch", serde_json::to_string(&json!({"patch": patch})).unwrap());
            assert!(tools.execute(&call).await.starts_with("Error:"));
        }
        assert!(!dir.path().join("../outside").exists());
        assert!(!dir.path().join(".env").exists());
    }

    #[tokio::test]
    async fn git_diff_and_log_block_dotenv_path_filter() {
        let dir = tempdir().unwrap();
        init_repo(dir.path());
        fs::write(dir.path().join(".env"), "TOKEN=secret\n").unwrap();
        StdCommand::new("git").args(["add", ".env"]).current_dir(dir.path()).status().unwrap();
        StdCommand::new("git").args(["commit", "-m", "baseline"]).current_dir(dir.path()).status().unwrap();
        fs::write(dir.path().join(".env"), "TOKEN=leaked\n").unwrap();

        let tools = ToolExecutor::new(dir.path().canonicalize().unwrap());
        let output = tools.execute(&tool_call("git_diff", r#"{"path":".env"}"#)).await;
        assert!(output.contains("Error:"), "git_diff must guard .env: {output}");
        assert!(!output.contains("leaked"));

        let output = tools.execute(&tool_call("git_log", r#"{"path":".env"}"#)).await;
        assert!(output.contains("Error:"), "git_log must guard .env: {output}");

        fs::write(dir.path().join("file.txt"), "hi\n").unwrap();
        assert!(!tools.execute(&tool_call("git_diff", r#"{"path":"file.txt"}"#)).await.starts_with("Error:"));
    }

    #[tokio::test]
    async fn delete_and_move_are_confined_and_previewed() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("old.txt"), "remove me\n").unwrap();
        let tools = ToolExecutor::new(dir.path().canonicalize().unwrap());
        let delete = tool_call("delete_file", r#"{"path":"old.txt"}"#);
        assert!(tools.approval_details(&delete).contains("-remove me"));

        let outside = tool_call("move_file", r#"{"source":"old.txt","destination":"../escaped.txt"}"#);
        assert!(tools.execute(&outside).await.contains("parent path traversal"));
        assert!(dir.path().join("old.txt").exists());
    }

    #[tokio::test]
    async fn git_status_and_log_include_repository_state() {
        let dir = tempdir().unwrap();
        assert!(StdCommand::new("git").args(["init", "--quiet"]).current_dir(dir.path()).status().unwrap().success());
        fs::write(dir.path().join("untracked.txt"), "hello\n").unwrap();
        let tools = ToolExecutor::new(dir.path().canonicalize().unwrap());
        let status = tool_call("git_status", "{}");
        let log = tool_call("git_log", "{}");
        assert!(tools.execute(&status).await.contains("untracked.txt"));
        assert!(tools.execute(&log).await.contains("No commits."));
    }

    #[tokio::test]
    async fn read_file_batches_several_files_with_headers() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("a.txt"), "alpha\n").unwrap();
        fs::write(dir.path().join("b.txt"), "beta\n").unwrap();
        let tools = ToolExecutor::new(dir.path().canonicalize().unwrap());

        let one = tools.execute(&tool_call("read_file", r#"{"paths":["a.txt"]}"#)).await;
        assert_eq!(one, "    1 | alpha", "one file reads bare, however it is named");
        let none = tools.execute(&tool_call("read_file", "{}")).await;
        assert!(none.starts_with("Error:"), "{none}");

        let call = tool_call("read_file", r#"{"path":"a.txt","paths":["b.txt","missing.txt"]}"#);
        assert_eq!(call.summary(), "3 files");
        let output = tools.execute(&call).await;
        assert!(output.contains("===== a.txt ====="));
        assert!(output.contains("alpha"));
        assert!(output.contains("===== b.txt ====="));
        assert!(output.contains("beta"));
        assert!(output.contains("===== missing.txt ====="));
        assert!(output.contains("Error:"));
    }

    #[tokio::test]
    async fn git_commit_stages_paths_and_creates_a_commit() {
        let dir = tempdir().unwrap();
        assert!(StdCommand::new("git").args(["init", "--quiet"]).current_dir(dir.path()).status().unwrap().success());
        StdCommand::new("git")
            .args(["config", "user.email", "agent@abacus.test"])
            .current_dir(dir.path())
            .status()
            .unwrap();
        StdCommand::new("git").args(["config", "user.name", "Abacus"]).current_dir(dir.path()).status().unwrap();
        fs::write(dir.path().join("file.txt"), "first\n").unwrap();
        let tools = ToolExecutor::new(dir.path().canonicalize().unwrap());
        let call = tool_call("git_commit", r#"{"message":"initial","paths":["file.txt"]}"#);
        assert!(tools.execute(&call).await.starts_with("Committed."));
        let log = tool_call("git_log", "{}");
        assert!(tools.execute(&log).await.contains("initial"));
    }

    fn init_repo(dir: &std::path::Path) {
        StdCommand::new("git").args(["init", "--quiet"]).current_dir(dir).status().unwrap();
        StdCommand::new("git").args(["config", "user.email", "agent@abacus.test"]).current_dir(dir).status().unwrap();
        StdCommand::new("git").args(["config", "user.name", "Abacus"]).current_dir(dir).status().unwrap();
    }

    #[tokio::test]
    async fn git_diff_shows_a_commit_range() {
        let dir = tempdir().unwrap();
        init_repo(dir.path());
        let tools = ToolExecutor::new(dir.path().canonicalize().unwrap());
        fs::write(dir.path().join("file.txt"), "first\n").unwrap();
        tools.execute(&tool_call("git_commit", r#"{"message":"one","paths":["file.txt"]}"#)).await;
        fs::write(dir.path().join("file.txt"), "first\nsecond\n").unwrap();
        tools.execute(&tool_call("git_commit", r#"{"message":"two","paths":["file.txt"]}"#)).await;
        // A clean working tree: the default diff is empty, but the range diff
        // between the two commits must surface the added line.
        let working = tools.execute(&tool_call("git_diff", "{}")).await;
        assert_eq!(working, "No diff.");
        let range = tools.execute(&tool_call("git_diff", r#"{"base":"HEAD~1","head":"HEAD"}"#)).await;
        assert!(range.contains("+second"), "range diff was: {range}");
        assert!(!range.contains("Error:"));
        // head without base is rejected.
        let invalid = tools.execute(&tool_call("git_diff", r#"{"head":"HEAD"}"#)).await;
        assert!(invalid.starts_with("Error:"));
    }

    /// Dropping a command that has not finished (an interrupted turn, a
    /// stopped subagent) kills what it started, not just its shell.
    #[cfg(unix)]
    #[tokio::test]
    async fn an_abandoned_command_takes_its_children_with_it() {
        let dir = tempdir().unwrap();
        let tools = ToolExecutor::new(dir.path().canonicalize().unwrap());
        let pidfile = dir.path().join("pid");
        let command = format!("sleep 30 & echo $! > {}; wait", pidfile.display());
        let call = tool_call("bash", serde_json::json!({ "command": command }).to_string());
        let pid = {
            let run = tools.execute(&call);
            tokio::pin!(run);
            // Wait until the login shell has actually started `sleep` and written
            // its PID before abandoning the command, so heavy CI load never races
            // shell startup against a fixed timeout.
            tokio::select! {
                output = &mut run => panic!("command finished before being abandoned: {output}"),
                pid = async {
                    for _ in 0..200 {
                        if let Ok(text) = fs::read_to_string(&pidfile) {
                            let trimmed = text.trim();
                            if !trimmed.is_empty() && trimmed.chars().all(|c| c.is_ascii_digit()) {
                                return trimmed.to_owned();
                            }
                        }
                        tokio::time::sleep(Duration::from_millis(50)).await;
                    }
                    panic!("timed out waiting for {} to be written", pidfile.display());
                } => pid,
            }
        };
        let alive = || StdCommand::new("kill").args(["-0", &pid]).status().is_ok_and(|status| status.success());
        for _ in 0..40 {
            if !alive() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        panic!("the background sleep {pid} outlived its abandoned command");
    }

    #[test]
    fn git_commit_rejects_empty_message_without_git() {
        let dir = tempdir().unwrap();
        let tools = ToolExecutor::new(dir.path().canonicalize().unwrap());
        let call = tool_call("git_commit", r#"{"message":"   "}"#);
        assert!(tools.approval_details(&call).contains("commit message cannot be empty"));
    }

    /// One name everywhere, and a description that says where the command
    /// runs: the workspace folder, and through which shell.
    #[test]
    fn bash_says_which_shell_runs_its_commands() {
        for (shell, says) in [
            (Shell::Bash, "bash command"),
            (Shell::Sh, "through sh"),
            (Shell::Cmd, "cmd.exe"),
            (Shell::PowerShell, "Windows PowerShell"),
        ] {
            let spec = shell_tool_spec(shell);
            assert_eq!(spec["function"]["name"], "bash");
            let description = spec["function"]["description"].as_str().unwrap();
            assert!(description.contains(says) && description.contains("workspace folder"), "{description}");
        }
        assert_eq!(Shell::Cmd.flags(), ["/C"]);
        assert_eq!(Shell::PowerShell.flags().last(), Some(&"-Command"));
        if !cfg!(windows) {
            assert!(matches!(Shell::default(), Shell::Bash | Shell::Sh), "the Windows setting is ignored elsewhere");
        }
    }

    #[test]
    fn retired_names_map_to_the_tool_that_answers_now() {
        assert_eq!(current_name("run_command"), Some("bash"));
        assert_eq!(current_name("read_page"), Some("fetch"));
        assert_eq!(current_name("read_files"), Some("read_file"));
        assert_eq!(current_name("list_files"), Some("glob"));
        assert_eq!(current_name("bash"), None);
        let old = ToolCall { id: "1".into(), name: "run_command".into(), arguments: r#"{"command":"ls"}"#.into() };
        assert_eq!(old.summary(), "ls", "a reopened older session still shows its commands");
    }

    #[test]
    fn tool_specs_are_unique_and_cover_mutations() {
        let specs = tool_specs();
        let names = specs.iter().filter_map(|spec| spec["function"]["name"].as_str()).collect::<Vec<_>>();
        let unique = names.iter().copied().collect::<std::collections::HashSet<_>>();
        assert_eq!(names.len(), unique.len());
        for name in ["apply_patch", "delete_file", "move_file", "git_status", "git_log", "git_commit", "read_file"] {
            assert!(unique.contains(name), "missing {name}");
        }
        // Folded into the others: plain git through bash, which AUTO
        // reviews, and write_file, which makes parent directories itself.
        // read_files and list_files live on in read_file and glob; tool_search
        // had nothing to find that was not already in the request.
        for name in [
            "append_file", "create_directory", "git_restore", "git_checkout", "git_show", "git_blame", "read_files",
            "list_files", "tool_search",
        ] {
            assert!(!unique.contains(name), "{name} was removed");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn delete_removes_symlink_without_deleting_its_target() {
        use std::os::unix::fs::symlink;

        let dir = tempdir().unwrap();
        fs::write(dir.path().join("target.txt"), "keep\n").unwrap();
        symlink("target.txt", dir.path().join("link.txt")).unwrap();
        let tools = ToolExecutor::new(dir.path().canonicalize().unwrap());
        let call = tool_call("delete_file", r#"{"path":"link.txt"}"#);
        assert!(tools.approval_details(&call).contains("symlink"));
        assert_eq!(tools.execute(&call).await, "Deleted link.txt.");
        assert!(!dir.path().join("link.txt").exists());
        assert_eq!(fs::read_to_string(dir.path().join("target.txt")).unwrap(), "keep\n");
    }
}
