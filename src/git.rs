use std::collections::{HashMap, HashSet};
#[cfg(unix)]
use std::ffi::OsStr;
use std::ffi::OsString;
use std::io::ErrorKind;
#[cfg(unix)]
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Mutex, OnceLock, PoisonError};

#[cfg(unix)]
use crate::session;
use crate::{AppResult, Error};

pub enum MergeReport {
    UpToDate,
    Pulled(u32),
    NoRemote,
}

pub enum FastForwardResult {
    Merged(MergeReport),
    Diverged,
}

pub enum StashPopOutcome {
    Clean,
    Conflict,
}

pub enum FetchOutcome {
    Ok,
    Failed(String),
}

#[derive(Debug)]
pub enum RebaseOutcome {
    Clean,
    Aborted,
}

pub fn current_branch(dir: Option<&Path>) -> AppResult<Option<String>> {
    let output = run_in(dir, &["branch", "--show-current"])?;
    let name = output.trim().to_string();
    Ok(if name.is_empty() { None } else { Some(name) })
}

/// The remote a clone names its source.
pub(crate) const DEFAULT_REMOTE: &str = "origin";

/// Resolves the remote name to use for fetch, merge, and default-branch
/// detection. Prefers `branch.<current>.remote`, then the sole configured
/// remote, falling back to `origin`, as git resolves them in `dir`.
#[must_use]
pub fn current_remote(dir: Option<&Path>, current: Option<&str>) -> String {
    if let Some(name) = current.and_then(|branch| tracked_remote(dir, branch)) {
        return name;
    }

    if let Ok(output) = run_in(dir, &["remote"]) {
        let mut remotes = output.lines().filter(|l| !l.is_empty());
        if let Some(only) = remotes.next()
            && remotes.next().is_none()
        {
            return only.to_string();
        }
    }

    DEFAULT_REMOTE.to_string()
}

/// The remote `branch.<branch>.remote` names, if any.
#[must_use]
pub fn tracked_remote(dir: Option<&Path>, branch: &str) -> Option<String> {
    let output = run_in(
        dir,
        &["config", "--get", &format!("branch.{branch}.remote")],
    )
    .ok()?;
    let name = output.lines().next()?.trim();
    // `.` means the upstream is a local branch: there is no remote to fetch from.
    (!name.is_empty() && name != ".").then(|| name.to_string())
}

pub fn local_branches() -> AppResult<Vec<String>> {
    let output = run(&["branch", "--format=%(refname:strip=2)"])?;
    let branches = output.lines().map(String::from).collect();
    Ok(branches)
}

/// The explicitly configured upstream of a local branch, where it is published
/// under the same name. A branch tracking `origin/main` as its base is not the
/// upstream removal candidate for a local branch named `feature`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UpstreamRef {
    pub remote: String,
    pub branch: String,
}

/// A live upstream ref, including the server tip a leased deletion must still
/// find when it runs.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RemoteBranch {
    pub remote: String,
    pub branch: String,
    pub tip: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum UpstreamInspection {
    Absent(UpstreamRef),
    Default(UpstreamRef),
    DefaultUnknown(UpstreamRef),
    Removable(RemoteBranch),
}

/// The same-named, explicitly configured upstream of `branch`. No fallback
/// remote is guessed: a fetch default is not authority to delete a shared ref.
pub fn same_named_upstream(branch: &str) -> AppResult<Option<UpstreamRef>> {
    let config_output = read_upstream_config()?;
    let Some(upstream) = configured_upstreams(&config_output).remove(branch) else {
        return Ok(None);
    };
    Ok(
        (upstream.merge.strip_prefix("refs/heads/") == Some(branch)).then(|| UpstreamRef {
            remote: upstream.remote.to_string(),
            branch: branch.to_string(),
        }),
    )
}

/// Reads an upstream from the server rather than trusting a possibly stale
/// remote-tracking ref. The same call obtains the server's default branch so it
/// can never be offered for deletion.
pub fn inspect_upstream(upstream: &UpstreamRef) -> AppResult<UpstreamInspection> {
    let refname = format!("refs/heads/{}", upstream.branch);
    let output = run(&[
        "ls-remote",
        "--symref",
        "--",
        &upstream.remote,
        "HEAD",
        &refname,
    ])?;
    let mut default = None;
    let mut tip = None;
    for line in output.lines() {
        if let Some(rest) = line.strip_prefix("ref: ")
            && let Some((target, "HEAD")) = rest.split_once('\t')
        {
            default = Some(target);
        } else if let Some((oid, found)) = line.split_once('\t')
            && found == refname
        {
            tip = Some(oid);
        }
    }

    let Some(tip) = tip else {
        return Ok(UpstreamInspection::Absent(upstream.clone()));
    };
    match default {
        Some(default) if default == refname => Ok(UpstreamInspection::Default(upstream.clone())),
        Some(_) => Ok(UpstreamInspection::Removable(RemoteBranch {
            remote: upstream.remote.clone(),
            branch: upstream.branch.clone(),
            tip: tip.to_string(),
        })),
        None => Ok(UpstreamInspection::DefaultUnknown(upstream.clone())),
    }
}

pub fn remote_only_branches(local: &[String], remote: &str) -> AppResult<Vec<String>> {
    let prefix = format!("refs/remotes/{remote}/");
    let strip = format!("{remote}/");
    let output = run(&["for-each-ref", "--format=%(refname:short)", &prefix])?;
    let locals: HashSet<&str> = local.iter().map(String::as_str).collect();
    let branches = output
        .lines()
        .filter(|r| !r.ends_with("/HEAD"))
        .filter_map(|r| r.strip_prefix(&strip))
        .filter(|name| !locals.contains(name))
        .map(String::from)
        .collect();
    Ok(branches)
}

pub fn has_tracked_changes() -> AppResult<bool> {
    let output = run(&["status", "--porcelain", "--untracked-files=no"])?;
    Ok(!output.is_empty())
}

pub fn stash_push() -> AppResult<()> {
    run(&["stash", "push", "--quiet", "-m", "perch: auto-stash"])?;
    Ok(())
}

pub fn stash_pop() -> AppResult<StashPopOutcome> {
    let output = git_cmd(None).args(["stash", "pop"]).output()?;
    if output.status.success() {
        return Ok(StashPopOutcome::Clean);
    }

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stdout.contains("CONFLICT") || stderr.contains("CONFLICT") {
        return Ok(StashPopOutcome::Conflict);
    }

    let stdout_trimmed = stdout.trim();
    let detail = if stdout_trimmed.is_empty() {
        stderr.trim()
    } else {
        stdout_trimmed
    };
    Err(Error::Git {
        command: "stash pop".to_string(),
        message: detail.to_string(),
    })
}

/// Checks `branch` out, creating it from `preferred` or another remote by
/// [`remote_holding`] when it isn't local.
pub fn checkout(branch: &str, preferred: &str) -> AppResult<()> {
    ensure_branch_name(branch)?;
    let start = remote_start_point(branch, preferred)?;
    let args: Vec<&str> = match &start {
        Some(start) => vec!["checkout", "--quiet", "--track", "-b", branch, start],
        None => vec!["checkout", "--quiet", branch],
    };
    let output = git_cmd(None).args(&args).output()?;
    if output.status.success() {
        return Ok(());
    }

    let stderr = String::from_utf8_lossy(&output.stderr);

    // The branch is held by a worktree whose directory is gone. Clear the dead
    // registration and retry; a live worktree survives prune, so this is a
    // no-op there and the original error still surfaces.
    if is_stale_worktree_error(&stderr) {
        let _ = worktree_prune();
        run(&args)?;
        return Ok(());
    }

    if !stderr.contains("Submodule") || !stderr.contains("could not be updated") {
        return Err(Error::Git {
            command: "checkout".to_string(),
            message: stderr.trim().to_string(),
        });
    }

    // Submodule checkout failed — likely missing objects. Fetch inside
    // each submodule and retry once.
    let _ = git_cmd(None)
        .args(["submodule", "foreach", "--recursive", "git", "fetch"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    run(&args)?;
    Ok(())
}

/// Chosen here rather than left to git, which refuses a name on several
/// remotes and follows `checkout.defaultRemote` past `preferred`.
fn remote_start_point(branch: &str, preferred: &str) -> AppResult<Option<String>> {
    if is_local_branch(branch)? {
        return Ok(None);
    }
    Ok(remote_holding(branch, preferred)?.map(|remote| remote_ref(&remote, branch)))
}

pub fn is_local_branch(branch: &str) -> AppResult<bool> {
    ref_present(&format!("refs/heads/{branch}"))
}

/// Refuses a name `git check-ref-format --branch` rejects, such as one led by `-`.
fn ensure_branch_name(branch: &str) -> AppResult<()> {
    let valid = git_cmd(None)
        .args(["check-ref-format", "--branch", branch])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?
        .success();
    if valid {
        return Ok(());
    }
    Err(Error::InvalidBranchName(branch.to_string()))
}

#[must_use]
pub fn remote_ref(remote: &str, branch: &str) -> String {
    format!("refs/remotes/{remote}/{branch}")
}

/// `preferred` where it has `branch`, else the one remote that does; several,
/// or a ref that can't be read, are refused rather than guessed past.
pub fn remote_holding(branch: &str, preferred: &str) -> AppResult<Option<String>> {
    let mut holding = remotes_holding(branch)?;
    if holding.iter().any(|remote| remote == preferred) {
        return Ok(Some(preferred.to_string()));
    }
    if holding.len() > 1 {
        return Err(Error::AmbiguousRemote {
            branch: branch.to_string(),
            preferred: preferred.to_string(),
            remotes: holding,
        });
    }
    Ok(holding.pop())
}

/// The remotes with a ref for `branch`, sorted.
pub fn remotes_holding(branch: &str) -> AppResult<Vec<String>> {
    let mut holding = Vec::new();
    for remote in run(&["remote"])?.lines() {
        if ref_present(&remote_ref(remote, branch))? {
            holding.push(remote.to_string());
        }
    }
    holding.sort();
    Ok(holding)
}

/// Whether `refname` names a ref exactly; unlike [`resolve`], revision syntax
/// such as `main~1` matches nothing. A ref that is there but broken is an error.
fn ref_present(refname: &str) -> AppResult<bool> {
    let output = git_cmd(None)
        .args(["show-ref", "--verify", "--quiet", refname])
        .output()?;
    match output.status.code() {
        Some(0) => Ok(true),
        // `show-ref` answers 1 for a malformed ref too, which `rev-parse` tells apart.
        Some(1) => match ref_state(None, refname) {
            RefState::Unreadable(message) => Err(Error::Git {
                command: "rev-parse".to_string(),
                message,
            }),
            RefState::At(_) | RefState::Missing => Ok(false),
        },
        _ => Err(Error::Git {
            command: "show-ref".to_string(),
            message: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        }),
    }
}

// SIGINT exits without unwinding, so the handler must also be able to drop the preview.
static PREVIEW_DIR: Mutex<Option<PreviewState>> = Mutex::new(None);

struct PreviewState {
    dir: tempfile::TempDir,
    inherit_history: bool,
}

const HISTORY_FILES: [(&str, &str); 2] = [
    ("GIT_GRAFT_FILE", "info/grafts"),
    ("GIT_SHALLOW_FILE", "shallow"),
];

pub(crate) fn discard_preview() {
    *PREVIEW_DIR.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

pub(crate) struct Preview(PathBuf);

impl Preview {
    pub(crate) fn path(&self) -> &Path {
        &self.0
    }

    // The sweep runs in the caller, but branch deletion judges history from main.
    pub(crate) fn use_main_history(&self, main: &Path, common: &Path) -> AppResult<()> {
        let git_dir = self.path().join(".git");
        std::fs::copy(git_dir.join("config.init"), git_dir.join("config"))?;
        copy_preview_config(&git_dir, Some(main))?;
        if INHERITED_REPOSITORY.get().is_none() || inherited_repository(main).is_some() {
            return Ok(());
        }
        for (variable, name) in HISTORY_FILES {
            if std::env::var_os(variable).is_none() {
                continue;
            }
            let target = git_dir.join(name);
            if target.try_exists()? {
                std::fs::remove_file(&target)?;
            }
            copy_history_file(&common.join(name), &target)?;
        }
        if let Some(preview) = PREVIEW_DIR
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .as_mut()
        {
            preview.inherit_history = false;
        }
        Ok(())
    }
}

fn copy_history_file(source: &Path, target: &Path) -> AppResult<()> {
    match source.metadata() {
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error.into()),
        Ok(metadata) if !metadata.is_file() => return Ok(()),
        Ok(_) => {}
    }
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::copy(source, target)?;
    Ok(())
}

impl Drop for Preview {
    fn drop(&mut self) {
        discard_preview();
    }
}

pub(crate) fn preview_repository(main: &Path) -> AppResult<Preview> {
    use std::fmt::Write;
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()?;
    let preview = Preview(temp.path().to_path_buf());
    *PREVIEW_DIR.lock().unwrap_or_else(PoisonError::into_inner) = Some(PreviewState {
        dir: temp,
        inherit_history: true,
    });
    let dir = Some(preview.path());
    let format = run(&["rev-parse", "--show-object-format"])?;
    output_text(
        "init",
        git_cmd(dir)
            .env("GIT_DEFAULT_REF_FORMAT", "files")
            .args([
                "init",
                "--quiet",
                "--template=",
                &format!("--object-format={}", format.trim()),
            ])
            .output()?,
    )?;
    let git_dir = preview.path().join(".git");
    let objects = run(&[
        "rev-parse",
        "--path-format=absolute",
        "--git-path",
        "objects",
    ])?;
    let mut objects = format!("\"{}\"\n", quoted(objects.trim_end_matches('\n')));
    if std::env::var_os("GIT_ALTERNATE_OBJECT_DIRECTORIES").is_some() {
        // Git resolves relative and quoted alternate paths in the original repository.
        let stores = output_text(
            "count-objects",
            git_cmd(None)
                .env("LC_ALL", "C")
                .args(["count-objects", "-v"])
                .output()?,
        )?;
        for path in stores
            .lines()
            .filter_map(|line| line.strip_prefix("alternate: "))
        {
            let _ = writeln!(objects, "{path}");
        }
    }
    std::fs::write(git_dir.join("objects/info/alternates"), objects)?;
    let common = common_dir()?;
    for (variable, name) in HISTORY_FILES {
        let source = match std::env::var_os(variable) {
            None => common.join(name),
            Some(path) if path.is_empty() => continue,
            Some(path) if Path::new(&path).is_absolute() => PathBuf::from(path),
            Some(path) => repository_root()?.join(path),
        };
        copy_history_file(&source, &git_dir.join(name))?;
    }
    let refs = run(&[
        "for-each-ref",
        "--format=%(refname) %(objectname) %(symref)",
    ])?;
    run_in(dir, &["config", "core.hooksPath", "/dev/null"])?;
    // Packed refs can differ only by case even on a case-insensitive volume.
    let mut packed = String::new();
    for line in refs.lines() {
        let Some((name, rest)) = line.split_once(' ') else {
            continue;
        };
        let Some((oid, target)) = rest.split_once(' ') else {
            continue;
        };
        if target.is_empty() {
            let _ = writeln!(packed, "{oid} {name}");
        } else {
            run_in(dir, &["symbolic-ref", name, target])?;
        }
    }
    std::fs::write(git_dir.join("packed-refs"), packed)?;
    // for-each-ref omits dangling remote HEADs that still name a local anchor.
    for remote in run(&["remote"])?.lines() {
        let name = remote_ref(remote, "HEAD");
        let prefix = format!("{name} ");
        if !refs.lines().any(|line| line.starts_with(&prefix))
            && let Ok(target) = run(&["symbolic-ref", &name])
        {
            run_in(dir, &["symbolic-ref", &name, target.trim()])?;
        }
    }
    if let Some(head) = resolve(Some(main), "HEAD") {
        run_in(dir, &["update-ref", "--no-deref", "HEAD", &head])?;
    } else if let Ok(unborn) = run_in(Some(main), &["symbolic-ref", "HEAD"]) {
        run_in(dir, &["symbolic-ref", "HEAD", unborn.trim()])?;
    }
    std::fs::copy(git_dir.join("config"), git_dir.join("config.init"))?;
    copy_preview_config(&git_dir, None)?;
    Ok(preview)
}

fn quoted(value: &str) -> String {
    value
        .replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
}

// Resolve includes in the original checkout and keep sensitive values off the command line.
fn copy_preview_config(git_dir: &Path, source: Option<&Path>) -> AppResult<()> {
    use std::io::Write;

    let config = run_in(source, &["config", "--null", "--list", "--show-scope"])?;
    let mut file = std::fs::OpenOptions::new()
        .append(true)
        .open(git_dir.join("config"))?;
    let mut fields = config.split_terminator('\0');
    while let (Some(scope), Some(entry)) = (fields.next(), fields.next()) {
        let key = config_key(entry);
        if !matches!(scope, "global" | "local" | "system" | "worktree")
            || key.starts_with("include.")
            || key.starts_with("includeif.")
            || matches!(
                key,
                "core.bare" | "core.hookspath" | "core.worktree" | "extensions.refstorage"
            )
        {
            continue;
        }
        let Some((section, name)) = key.rsplit_once('.') else {
            continue;
        };
        if let Some((section, subsection)) = section.split_once('.') {
            writeln!(file, "[{section} \"{}\"]", quoted(subsection))?;
        } else {
            writeln!(file, "[{section}]")?;
        }
        match config_value(entry) {
            Some(value) => writeln!(file, "{name} = \"{}\"", quoted(value))?,
            None => writeln!(file, "{name}")?,
        }
    }
    Ok(())
}

fn prune_fetch(
    preview: Option<&Path>,
    remote: &str,
    root: &Path,
    config: &[String],
) -> FetchOutcome {
    // A pruning fetch can delete local branches before we check perch.keep.
    if config.is_empty() {
        return FetchOutcome::Failed("could not verify fetch refspecs".into());
    }
    let group = format!("remotes.{remote}");
    if remote.starts_with('-')
        || config
            .iter()
            .any(|entry| config_key(entry).eq_ignore_ascii_case(&group))
    {
        return FetchOutcome::Failed("prune requires a single remote".into());
    }
    let key = format!("remote.{remote}.fetch");
    for entry in config.iter().filter(|entry| config_key(entry) == key) {
        let Some((_, dest)) = config_value(entry).and_then(|spec| spec.split_once(':')) else {
            continue;
        };
        if dest.is_empty() || dest.starts_with("tags/") || dest.starts_with("remotes/") {
            continue;
        }
        let prefix = dest
            .split_once('*')
            .map_or(dest, |(prefix, _)| prefix)
            .to_ascii_lowercase();
        if !dest.starts_with("refs/")
            || prefix.starts_with("refs/heads/")
            || "refs/heads/".starts_with(&prefix)
        {
            return FetchOutcome::Failed(format!("{key} could update local branches"));
        }
    }
    let mut command = git_cmd(preview);
    // Automatic maintenance can prune missing registrations before we inspect their indexes.
    command.args([
        "-c",
        "fetch.recurseSubmodules=false",
        "-c",
        "gc.auto=0",
        "-c",
        "maintenance.auto=false",
    ]);
    if let Some(dir) = preview {
        command
            .arg("-C")
            .arg(root)
            .arg("--git-dir")
            .arg(dir.join(".git"))
            .args(["-c", "core.hooksPath=/dev/null"]);
    }
    fetch_with(command, remote)
}

#[must_use]
pub fn fetch(dir: Option<&Path>, remote: &str) -> FetchOutcome {
    fetch_with(git_cmd(dir), remote)
}

/// Retry once when a concurrent fetch of the same remote won the ref lock.
fn fetch_with(mut command: Command, remote: &str) -> FetchOutcome {
    command.env("LC_ALL", "C").args(fetch_args(remote));
    match fetch_once(&mut command) {
        FetchOutcome::Failed(detail) if is_lost_ref_lock_error(&detail) => fetch_once(&mut command),
        outcome => outcome,
    }
}

fn fetch_once(command: &mut Command) -> FetchOutcome {
    let output = match command.output() {
        Ok(output) => output,
        Err(e) => return FetchOutcome::Failed(e.to_string()),
    };
    if output.status.success() {
        return FetchOutcome::Ok;
    }
    FetchOutcome::Failed(String::from_utf8_lossy(&output.stderr).trim().to_string())
}

/// Whether git refused a ref update because the ref moved after the fetch read
/// it. A stale `.lock` file fails as "cannot lock ref" too, but with "File
/// exists", and a retry would only fail the same way.
fn is_lost_ref_lock_error(stderr: &str) -> bool {
    stderr
        .lines()
        .any(|line| line.contains("cannot lock ref") && line.contains("but expected"))
}

/// Starts `git fetch` without waiting for it, for a caller with something to
/// do meanwhile. The child leads its own session, so it has no terminal to
/// prompt on, and [`without_prompts`] stops it asking anywhere else. A fetch
/// that needs a person fails fast into the foreground retry, which has the
/// user's askpass and helpers back. Its output goes nowhere: only whether it
/// succeeded is ever read.
pub fn fetch_in_background(remote: &str) -> std::io::Result<Child> {
    let mut command = git_cmd(None);
    without_prompts(&mut command)
        .args(fetch_args(remote))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(unix)]
    session::detach(&mut command);
    command.spawn()
}

/// Has a git command fail rather than ask a person for credentials, short of
/// taking its terminal, which its caller does: closing stdin alone leaves ssh
/// free to read a passphrase from `/dev/tty`.
/// `GIT_TERMINAL_PROMPT=0` has git fail at once rather than prompt. Askpass
/// programs are switched off too, since
/// they prompt without a terminal: an empty `GIT_ASKPASS` stands in for both
/// `core.askPass` and `SSH_ASKPASS` on git's side. On ssh's, an empty
/// `SSH_ASKPASS` names no program to run, which holds for an OpenSSH too old
/// to know `SSH_ASKPASS_REQUIRE` and for a `core.sshCommand` of the user's
/// own; left unset instead, OpenSSH would fall back to its default askpass.
/// `SSH_ASKPASS_REQUIRE=never` says the same to an OpenSSH that does know it.
/// Credential helpers can prompt with no terminal too, in a window of their
/// own, and `credential.interactive=false` asks them not to — Git Credential
/// Manager among those that listen. A helper that ignores it is the user's to
/// answer for: running no helpers at all would also lose the keychain ones.
/// Auth that needs no person, an agent or a keychain helper, still works. It
/// must come before the subcommand, since `-c` is an option to git itself.
fn without_prompts(command: &mut Command) -> &mut Command {
    command
        .args(["-c", "credential.interactive=false"])
        .env("GIT_ASKPASS", "")
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("SSH_ASKPASS", "")
        .env("SSH_ASKPASS_REQUIRE", "never")
}

fn fetch_args(remote: &str) -> [&str; 4] {
    ["fetch", "--quiet", "--prune", remote]
}

/// The repository's common directory, shared by all its worktrees.
pub fn common_dir() -> AppResult<PathBuf> {
    let output = git_cmd(None)
        .args(["rev-parse", "--path-format=absolute", "--git-common-dir"])
        .output()?;
    if !output.status.success() {
        return Err(Error::Git {
            command: "rev-parse --git-common-dir".to_string(),
            message: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    Ok(PathBuf::from(
        String::from_utf8_lossy(&output.stdout).trim(),
    ))
}

/// The mode git records a submodule's commit under in its superproject's tree.
const GITLINK_MODE: &str = "160000";

/// The one of [`RECURSION_KEYS`] git also reads from `.gitmodules`.
const FETCH_RECURSION_KEY: &str = "fetch.recursesubmodules";

/// The keys that set whether a fetch recurses into submodules at all. Git
/// reads both into one setting, so whichever it reads last wins.
const RECURSION_KEYS: [&str; 2] = [FETCH_RECURSION_KEY, "submodule.recurse"];

/// Whether the last of `entries` to set any of `keys` switches recursion into
/// submodules off. Takes [`config_entries`]: each a key, lowercased by git,
/// then a newline and the value where it has one. A key with no value is true,
/// and `on-demand` is no boolean at all.
fn recursion_switched_off(entries: &[String], keys: &[&str]) -> bool {
    let Some(value) = last_config_entry(entries, keys).and_then(config_value) else {
        return false;
    };
    matches!(
        value.to_ascii_lowercase().as_str(),
        "" | "0" | "false" | "no" | "off"
    )
}

/// Fetches, into each submodule populated in the worktree at `dir`, the commit
/// `rev` records for it, where that submodule's repository lacks it.
///
/// Worktrees share remote-tracking refs but not submodule repositories, and
/// git's on-demand recursion follows only the refs its own fetch moved. Once
/// another fetch has moved them, a fetch here recurses into nothing.
#[must_use]
pub fn fetch_missing_submodule_commits(dir: Option<&Path>, rev: &str) -> FetchOutcome {
    let declared = listed_config(dir, &["--blob", &format!("{rev}:.gitmodules")]);
    // `.gitmodules` comes from the remote, so a name or path that could reach
    // outside the repository is dropped, as git drops it.
    let submodules: Vec<(&str, &str)> = declared
        .iter()
        .filter_map(|entry| {
            let (key, path) = entry.split_once('\n')?;
            let name = key.strip_prefix("submodule.")?.strip_suffix(".path")?;
            Some((name, path))
        })
        .filter(|(name, path)| stays_inside(name) && stays_inside(path))
        .collect();
    if submodules.is_empty() {
        return FetchOutcome::Ok;
    }
    let Ok(toplevel) = run_in(dir, &["rev-parse", "--show-toplevel"]) else {
        return FetchOutcome::Ok;
    };
    let toplevel = PathBuf::from(toplevel.trim_end_matches('\n'));
    let config = config_entries(dir);
    if recursion_switched_off_in_checkout(dir, &toplevel, &config) {
        return FetchOutcome::Ok;
    }
    let gitlinks = gitlinks(dir, rev, submodules.iter().map(|(_, path)| *path));
    // Read last, config overrides `.gitmodules`, as it does for `git fetch`.
    let declared_then_config = [declared.as_slice(), config.as_slice()].concat();

    let mut failures = Vec::new();
    for (name, path) in submodules {
        let key = format!("submodule.{name}.fetchrecursesubmodules");
        if recursion_switched_off(&declared_then_config, &[&key]) {
            continue;
        }
        let Some(commit) = gitlinks.get(path) else {
            continue;
        };
        let url = format!("submodule.{name}.url");
        let initialised = config.iter().any(|entry| config_key(entry) == url);
        let Some(repository) = submodule_repository(dir, &toplevel, name, path, initialised) else {
            continue;
        };
        if let FetchOutcome::Failed(detail) = fetch_submodule_commit(&repository, commit) {
            failures.push(format!("submodule {path}: {detail}"));
        }
    }
    if failures.is_empty() {
        FetchOutcome::Ok
    } else {
        FetchOutcome::Failed(failures.join("\n"))
    }
}

/// Whether `relative`, a submodule's name or path, stays inside the directory it
/// is joined to: not empty, not absolute, and with no `..` component.
fn stays_inside(relative: &str) -> bool {
    !relative.is_empty()
        && !relative.starts_with('/')
        && relative
            .split(['/', '\\'])
            .all(|component| component != "..")
}

/// Whether recursion is switched off for the worktree at `dir`: by `config`,
/// or, where it sets neither key, by its checked-out `.gitmodules`.
fn recursion_switched_off_in_checkout(
    dir: Option<&Path>,
    toplevel: &Path,
    config: &[String],
) -> bool {
    if last_config_entry(config, &RECURSION_KEYS).is_some() {
        return recursion_switched_off(config, &RECURSION_KEYS);
    }
    let checked_out = toplevel.join(".gitmodules");
    let file = checked_out.to_string_lossy();
    // Git falls back to the index's copy where the checkout leaves it out.
    let source = if checked_out.exists() {
        ["--file", &file]
    } else {
        ["--blob", ":.gitmodules"]
    };
    let gitmodules = listed_config(dir, &source);
    recursion_switched_off(&gitmodules, &[FETCH_RECURSION_KEY])
}

/// The commit `rev` records at each top-relative path in `paths` that is a gitlink.
fn gitlinks<'a>(
    dir: Option<&Path>,
    rev: &str,
    paths: impl Iterator<Item = &'a str>,
) -> HashMap<String, String> {
    let Some(output) = git_cmd(dir)
        .args([
            "--literal-pathspecs",
            "ls-tree",
            "--full-tree",
            "-z",
            rev,
            "--",
        ])
        .args(paths)
        .output()
        .ok()
        .filter(|output| output.status.success())
    else {
        return HashMap::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .filter_map(|entry| {
            let (info, path) = entry.split_once('\t')?;
            let recorded = info.strip_prefix(GITLINK_MODE)?.strip_prefix(" commit ")?;
            Some((path.to_string(), recorded.to_string()))
        })
        .collect()
}

/// Where the submodule `name` keeps its repository in the worktree at `dir`:
/// wherever its checkout at `path` says, or, with nothing checked out there,
/// as one the target commit moves, under `modules/<name>`. That one is skipped
/// unless `initialised`, since `submodule deinit` keeps it.
fn submodule_repository(
    dir: Option<&Path>,
    toplevel: &Path,
    name: &str,
    path: &str,
    initialised: bool,
) -> Option<PathBuf> {
    let checkout = toplevel.join(path);
    if checkout.join(".git").exists() {
        // A symlinked directory on the way could lead anywhere.
        let inside = checkout
            .canonicalize()
            .ok()?
            .starts_with(toplevel.canonicalize().ok()?);
        return inside.then_some(checkout);
    }
    if !initialised {
        return None;
    }
    let kept = run_in(
        dir,
        &[
            "rev-parse",
            "--path-format=absolute",
            "--git-path",
            &format!("modules/{name}"),
        ],
    )
    .ok()?;
    let kept = PathBuf::from(kept.trim_end_matches('\n'))
        .canonicalize()
        .ok()?;
    // Any other directory there would have git find the superproject instead.
    (absolute_git_dir(&kept)? == kept).then_some(kept)
}

pub(crate) fn absolute_git_dir(dir: &Path) -> Option<PathBuf> {
    let found = run_in(Some(dir), &["rev-parse", "--absolute-git-dir"]).ok()?;
    Path::new(found.trim_end_matches('\n')).canonicalize().ok()
}

/// Fetches `commit` into the submodule repository at `repository` unless it is
/// there already, by SHA where the refspec fetch, failed or not, left it out.
fn fetch_submodule_commit(repository: &Path, commit: &str) -> FetchOutcome {
    let object = format!("{commit}^{{commit}}");
    let has_commit = || run_in(Some(repository), &["cat-file", "-e", &object]).is_ok();
    if has_commit() {
        return FetchOutcome::Ok;
    }
    let refspec_fetch = run_in(Some(repository), &["fetch", "--quiet"]);
    if has_commit() {
        return FetchOutcome::Ok;
    }
    let branch = current_branch(Some(repository)).ok().flatten();
    let remote = current_remote(Some(repository), branch.as_deref());
    let Err(by_sha) = run_in(Some(repository), &["fetch", "--quiet", &remote, commit]) else {
        return FetchOutcome::Ok;
    };
    let by_sha = by_sha.to_string();
    // Both errors, where they differ: either can be the one that explains it.
    FetchOutcome::Failed(match refspec_fetch {
        Err(refspec) if refspec.to_string() != by_sha => format!("{refspec}\n{by_sha}"),
        _ => by_sha,
    })
}

/// The key of a [`config_entries`] entry.
fn config_key(entry: &str) -> &str {
    entry.split_once('\n').map_or(entry, |(key, _)| key)
}

/// The value of a [`config_entries`] entry, `None` for a key set without one.
fn config_value(entry: &str) -> Option<&str> {
    entry.split_once('\n').map(|(_, value)| value)
}

/// The last of `entries` that sets any of `keys`, which is the one git obeys.
fn last_config_entry<'a>(entries: &'a [String], keys: &[&str]) -> Option<&'a str> {
    entries
        .iter()
        .rfind(|entry| keys.contains(&config_key(entry)))
        .map(String::as_str)
}

/// The URL `remote` fetches from, as resolved in `dir`. The same remote name
/// can point elsewhere from another worktree, through `extensions.worktreeConfig`
/// or an `includeIf`, so where a fetch runs is part of what it fetches. `None`
/// where the remote has no URL there.
#[must_use]
pub fn remote_url(dir: Option<&Path>, remote: &str) -> Option<String> {
    let output = git_cmd(dir)
        .args(["remote", "get-url", remote])
        .output()
        .ok()?;
    let url = String::from_utf8(checked_stdout("remote", output).ok()?).ok()?;
    url.strip_suffix('\n').map(str::to_owned)
}

/// The `scheme://` URLs git fetches itself, or through the helpers it ships.
/// Git matches these case-sensitively; any other scheme goes to a
/// `git-remote-<scheme>` found on `PATH`.
const BUILT_IN_SCHEMES: [&str; 9] = [
    "file", "ftp", "ftps", "git", "git+ssh", "http", "https", "ssh", "ssh+git",
];

/// Whether `url` names the same repository whichever directory git fetches it
/// from, by git's own reading of a URL. A URL in one of the
/// [`BUILT_IN_SCHEMES`], an absolute path and scp-style `host:path` do. A
/// relative path does not, since git resolves it against the directory it runs
/// in. Nor can a URL for any other helper be trusted to, whether written
/// `<transport>::<address>` or `<scheme>://<address>`: the helper, `ext::`
/// included, is free to read the address as a path relative to where it runs.
pub(crate) fn names_one_repository(url: &str) -> bool {
    // A leading run of scheme characters, as git reads a transport name.
    let scheme = url
        .find(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.')))
        .unwrap_or(url.len());
    let rest = &url[scheme..];
    if scheme > 0 && rest.starts_with("::") {
        return false;
    }
    if rest.starts_with("://") {
        return BUILT_IN_SCHEMES.contains(&&url[..scheme]);
    }
    if url.starts_with('/') {
        return true;
    }
    // A `:` before any `/` makes it scp-style, and anything else local.
    match (url.find(':'), url.find('/')) {
        (Some(colon), slash) => slash.is_none_or(|slash| colon < slash),
        (None, _) => false,
    }
}

/// Every config entry in force in `dir`, in the order git reads them. The
/// order is kept because it carries precedence: a scalar setting takes its
/// last value, so the same entries listed in another order can mean something
/// different.
///
/// Entries come back NUL-separated, which keeps a value containing a newline
/// whole — line-separated output would split it into two entries that no
/// longer say what the config does.
#[must_use]
pub fn config_entries(dir: Option<&Path>) -> Vec<String> {
    listed_config(dir, &[])
}

/// [`config_entries`] from `source`, such as a `--blob`, rather than from the
/// config in force. Empty where git cannot read it.
fn listed_config(dir: Option<&Path>, source: &[&str]) -> Vec<String> {
    let Some(output) = git_cmd(dir)
        .arg("config")
        .args(source)
        .args(["--null", "--list"])
        .output()
        .ok()
        .filter(|output| output.status.success())
    else {
        return Vec::new();
    };
    String::from_utf8_lossy(&output.stdout)
        .split('\0')
        .map(str::to_string)
        .collect()
}

/// Rebase the current branch onto `onto` (e.g. `origin/main`). Git's stdout
/// and stderr stream directly to the terminal so users see progress and
/// conflict markers in real time. On failure the rebase is aborted, leaving
/// the working tree clean.
pub fn rebase(onto: &str) -> AppResult<RebaseOutcome> {
    let status = git_cmd(None)
        .args(["-c", "advice.skippedCherryPicks=false", "rebase", onto])
        .status()?;
    if status.success() {
        return Ok(RebaseOutcome::Clean);
    }
    let _ = git_cmd(None)
        .args(["rebase", "--abort"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    Ok(RebaseOutcome::Aborted)
}

pub fn fast_forward_merge(
    dir: Option<&Path>,
    branch: &str,
    remote: &str,
) -> AppResult<FastForwardResult> {
    let remote_ref = format!("{remote}/{branch}");

    let has_remote = git_cmd(dir)
        .args(["rev-parse", "--verify", &remote_ref])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()?
        .success();

    if !has_remote {
        return Ok(FastForwardResult::Merged(MergeReport::NoRemote));
    }

    let before = rev_parse(dir, "HEAD")?;

    // Capture stderr so git's diverging hint and "fatal: Not possible to
    // fast-forward" don't leak — we surface a tailored message instead.
    let output = git_cmd(dir)
        .args([
            "-c",
            "advice.diverging=false",
            "merge",
            "--ff-only",
            &remote_ref,
            "--quiet",
        ])
        .output()?;

    if !output.status.success() {
        return Ok(FastForwardResult::Diverged);
    }

    let after = rev_parse(dir, "HEAD")?;

    if before == after {
        return Ok(FastForwardResult::Merged(MergeReport::UpToDate));
    }

    let output = run_in(dir, &["rev-list", "--count", &format!("{before}..{after}")])?;
    let count: u32 = output.trim().parse()?;
    Ok(FastForwardResult::Merged(MergeReport::Pulled(count)))
}

/// True if `<remote>/<branch>` exists as a remote-tracking ref.
#[must_use]
pub fn remote_branch_exists(remote: &str, branch: &str) -> bool {
    ref_present(&remote_ref(remote, branch)).unwrap_or(false)
}

/// `(ahead, behind)` for `HEAD` relative to `<remote>/<branch>`: how many
/// commits are local-only (a hard reset would discard them) and how many the
/// remote has that aren't local. A rebase or amend gives commits new SHAs, so
/// rewritten-but-equivalent work still counts as ahead.
pub fn ahead_behind_remote(remote: &str, branch: &str) -> AppResult<(u32, u32)> {
    let range = format!("{remote}/{branch}...HEAD");
    let output = run(&["rev-list", "--left-right", "--count", &range])?;
    // `--left-right --count` prints "<left>\t<right>": left is reachable from
    // the remote only (behind), right from HEAD only (ahead).
    let mut counts = output.split_whitespace();
    let behind = counts.next().unwrap_or("0").parse()?;
    let ahead = counts.next().unwrap_or("0").parse()?;
    Ok((ahead, behind))
}

/// Hard-reset the current branch and working tree to `<remote>/<branch>`,
/// discarding local commits and tracked changes. Untracked files are left
/// alone, matching plain `git reset --hard`.
pub fn reset_hard(remote: &str, branch: &str) -> AppResult<()> {
    let remote_ref = format!("{remote}/{branch}");
    run(&["reset", "--hard", &remote_ref])?;
    Ok(())
}

/// What the staleness clauses measure against: the default branch's short name
/// and the commit it points at.
struct Anchor<'a> {
    branch: &'a str,
    tip: &'a str,
}

/// One `refs/heads/` entry: where the branch points and what it tracks.
struct BranchRef<'a> {
    tip: &'a str,
    /// The branch this one tracks, as named *on the remote*
    /// (`refs/heads/main`), empty when untracked. Git resolves this itself, so
    /// it holds for remote names that contain a `/`.
    upstream_branch: &'a str,
    upstream_remote: &'a str,
    /// Git's `upstream:track` summary: `ahead 2, behind 1`, `gone`, or empty.
    track: &'a str,
}

impl BranchRef<'_> {
    /// The upstream was configured but no longer exists on the remote.
    fn gone(&self) -> bool {
        self.track == "gone"
    }

    /// True when this tracks the remote branch called `name` — on any remote,
    /// since a branch published to a second remote is no less published.
    fn tracks(&self, name: &str) -> bool {
        self.upstream_branch.strip_prefix("refs/heads/") == Some(name)
    }

    /// For a branch already known to be reachable from the anchor, the ref
    /// evidence that qualifies it as stale.
    fn ground_on(&self, anchor: &Anchor<'_>) -> Option<Ground> {
        // Cut from the anchor, as `wt` creates them. Commits it holds that the
        // published anchor doesn't are taken for work of its own, and being
        // merged into the local anchor for where that work went. A branch cut
        // from an anchor that was itself ahead inherits the same count without
        // having earned it; nothing in the refs separates the two, and
        // `stale_branches` documents that as a known cost.
        if self.tracks(anchor.branch) {
            return (parse_track(self.track).0 > 0).then_some(Ground::TracksAnchorAhead);
        }
        // Published under a name of its own: whether the anchor holds its work
        // is a question about two remote branches, which no local ref answers.
        if !self.upstream_branch.is_empty() {
            return None;
        }
        // Tracks nothing, and the anchor has moved past it.
        (self.tip != anchor.tip).then_some(Ground::UntrackedTipInAnchor)
    }
}

fn read_branch_refs(dir: Option<&Path>, pattern: &str) -> AppResult<String> {
    run_in(
        dir,
        &[
            "for-each-ref",
            "--format=%(refname:strip=2)%09%(objectname)%09%(upstream:remoteref)%09\
         %(upstream:track,nobracket)%09%(upstream:remotename)",
            pattern,
        ],
    )
}

fn branch_refs(refs_output: &str) -> HashMap<&str, BranchRef<'_>> {
    refs_output
        .lines()
        .filter_map(|line| {
            let mut parts = line.split('\t');
            let name = parts.next()?;
            let tip = parts.next()?;
            let upstream_branch = parts.next()?;
            let track = parts.next().unwrap_or("");
            Some((
                name,
                BranchRef {
                    tip,
                    upstream_branch,
                    upstream_remote: parts.next().unwrap_or(""),
                    track,
                },
            ))
        })
        .collect()
}

/// The ref that staleness is judged against — the default branch, not whatever
/// branch the current worktree happens to be on.
///
/// The local copy comes first: it is what you merge into, so work merged
/// locally but not yet pushed still counts. Its remote counterpart stands in
/// where there is no local copy. When neither resolves there is nothing to
/// judge "merged" against, and callers stand the merged rule down rather than
/// falling back to `HEAD`.
fn merged_anchor(dir: Option<&Path>, remote: &str) -> Option<(String, String)> {
    let (default, refs) = anchor_refs(dir, remote)?;
    refs.into_iter()
        .find(|anchor_ref| rev_parse(dir, anchor_ref).is_ok())
        .map(|anchor_ref| (anchor_ref, default))
}

/// The default branch, with its local ref and then its remote counterpart.
fn anchor_refs(dir: Option<&Path>, remote: &str) -> Option<(String, [String; 2])> {
    let default = default_branch(dir, remote)?;
    let refs = [
        format!("refs/heads/{default}"),
        format!("refs/remotes/{remote}/{default}"),
    ];
    Some((default, refs))
}

/// Which ref fact put a branch on the cleanup prompt. The facts cannot overlap:
/// a deleted upstream is read first, and a branch whose upstream is gone is
/// never tested against the anchor.
///
/// A ground says why a branch is offered, never what deleting it would destroy,
/// so it is rendered as a word and never as a `Marker` — see [ADR
/// 0004](../docs/adr/0004-a-ground-is-not-a-marker.md).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Ground {
    /// The upstream it tracked was deleted from the remote.
    Gone,
    /// It tracks the anchor's counterpart and is ahead of it.
    TracksAnchorAhead,
    /// It tracks nothing and its tip is reachable from, but not equal to, the
    /// anchor's tip.
    UntrackedTipInAnchor,
}

/// A stale branch and the ground it is stale on.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StaleBranch {
    pub ground: Ground,
    pub name: String,
}

/// The rule half of [`stale_branches`], split out so it can be tested against
/// fixed git output. `merged` is the anchor's `--merged` list; `None` for the
/// anchor stands the merged rule down, leaving only deleted upstreams.
fn stale_from(
    refs: &HashMap<&str, BranchRef<'_>>,
    unfetched: &HashSet<&str>,
    merged: &str,
    anchor: Option<&Anchor<'_>>,
) -> Vec<StaleBranch> {
    let mut stale: Vec<StaleBranch> = refs
        .iter()
        .filter(|(_, r)| r.gone())
        .map(|(name, _)| StaleBranch {
            ground: Ground::Gone,
            name: (*name).to_string(),
        })
        .collect();

    if let Some(anchor) = anchor {
        stale.extend(merged.lines().filter_map(|name| {
            // Published under a name of its own, though git cannot see where.
            if unfetched.contains(name) {
                return None;
            }
            let ground = refs
                .get(name)
                .filter(|branch| !branch.gone())?
                .ground_on(anchor)?;
            Some(StaleBranch {
                ground,
                name: name.to_string(),
            })
        }));
    }

    stale
}

/// Branches whose refs qualify them for the cleanup prompt.
///
/// Merged-ness alone doesn't settle it. Every branch reachable from the anchor
/// has its tip as its own merge-base with it, so a branch freshly cut from the
/// anchor is topologically indistinguishable from one whose commits were
/// fast-forwarded onto it — and, if it was cut from a merged topic, from one
/// whose commits arrived by merge commit too. Topology is therefore no evidence
/// at all here; only what a branch *tracks* is. Three ref facts qualify a
/// branch:
///
/// - its configured upstream was deleted;
/// - it tracks the anchor's counterpart and is *ahead* of it;
/// - it tracks nothing and its tip is reachable from, but not equal to, the
///   anchor's tip.
///
/// A branch cut from the anchor and never committed to satisfies neither anchor
/// ground, as long as the anchor it was cut from was level with what it tracks.
///
/// Where a branch is published under a name of its own, neither anchor ground
/// applies.
/// Whether the anchor holds its work is a question about two remote branches,
/// and no local ref answers it. Such a branch waits for its upstream to be
/// deleted, as a rebased or squashed one does — neither is an ancestor of the
/// anchor in any way this rule can read.
///
/// Both anchor grounds read a proxy, and both are wrong at the edges. They go
/// quiet where the branch comes to look untouched — an untracked one once the
/// anchor moves past it, a `wt` one once the anchor reaches its own upstream —
/// and they misfire where an untouched branch comes to look worked on: cut
/// from an anchor that was already behind, or already ahead. In each pair the
/// two branches carry identical refs, so the proxy is the whole of the
/// evidence.
/// [ADR 0002](../docs/adr/0002-staleness-is-anchored-to-the-default-branch.md)
/// records why that is accepted rather than guessed at.
pub fn stale_branches(remote: &str) -> AppResult<Vec<StaleBranch>> {
    Ok(sweep(None, remote, None, None)?.stale)
}

// Holding the directory open prevents inode reuse while the picker is open.
pub(crate) struct Directory {
    pub path: PathBuf,
    handle: std::fs::File,
}

impl Directory {
    pub(crate) fn open(path: PathBuf) -> std::io::Result<Self> {
        let handle = std::fs::File::open(&path)?;
        Ok(Self { path, handle })
    }

    pub(crate) fn unchanged(&self) -> bool {
        use std::os::unix::fs::MetadataExt;

        self.path.canonicalize().is_ok_and(|path| path == self.path)
            && matches!((self.handle.metadata(), self.path.metadata()), (Ok(before), Ok(now))
            if before.dev() == now.dev() && before.ino() == now.ino())
    }
}

pub(crate) struct Prune {
    config: Vec<String>,
    pub fetch: FetchOutcome,
    pub main: Option<PathBuf>,
    protected: [Directory; 2],
    pub registrations: HashMap<PathBuf, Directory>,
    pub remote: String,
    url: Option<String>,
    pub worktrees: Vec<Worktree>,
}

fn repository_root() -> AppResult<PathBuf> {
    let root = run(&["rev-parse", "--show-toplevel"])
        .or_else(|_| run(&["rev-parse", "--absolute-git-dir"]))?;
    Ok(PathBuf::from(root.strip_suffix('\n').unwrap_or(&root)))
}

impl Prune {
    pub(crate) fn start(preview: Option<&Path>, shell: &Path, cwd: &Path) -> AppResult<Self> {
        let protected = [
            Directory::open(shell.to_owned())?,
            Directory::open(cwd.to_owned())?,
        ];
        let remote = current_remote(None, current_branch(None)?.as_deref());
        let root = repository_root()?;
        let config = config_entries(None);
        let url = fetch_url(None, &root, &remote);
        let fetch = prune_fetch(preview, &remote, &root, &config);
        let worktrees = worktree_list()?;
        let main = worktrees
            .first()
            .filter(|main| main.path != root)
            .map(|main| main.path.clone());
        Ok(Self {
            config,
            fetch,
            main,
            protected,
            registrations: HashMap::new(),
            remote,
            url,
            worktrees,
        })
    }

    pub(crate) fn directories_unchanged(&self) -> bool {
        self.protected.iter().all(Directory::unchanged)
    }

    // Shared tracking refs only describe the server and refspecs that populated them.
    pub(crate) fn covers(&self, wt: &Worktree, admin: &Path) -> bool {
        let Some(name) = wt.branch.as_deref() else {
            return true;
        };
        if self.config.is_empty() {
            return false;
        }
        let config = config_entries(Some(admin));
        let tracked = config
            .iter()
            .any(|entry| branch_config_key(config_key(entry)) == Some((name, "remote")));
        let fetch = format!("remote.{}.fetch", self.remote);
        let tracking = |entry: &&String| {
            let key = config_key(entry);
            (tracked && key == fetch)
                || matches!(branch_config_key(key), Some((branch, "remote" | "merge")) if branch == name)
        };
        let main = self.main.as_deref().map(|dir| config_entries(Some(dir)));
        for other in main.iter().chain([&config]) {
            if other.is_empty()
                || other.iter().any(|entry| {
                    config_key(entry) == "perch.keep" && config_value(entry) == Some(name)
                })
                || !other
                    .iter()
                    .filter(tracking)
                    .eq(self.config.iter().filter(tracking))
            {
                return false;
            }
        }
        !tracked
            || (self.url.is_some() && self.url == fetch_url(Some(admin), &wt.path, &self.remote))
    }
}

fn fetch_url(dir: Option<&Path>, root: &Path, remote: &str) -> Option<String> {
    let url = remote_url(dir, remote)?;
    if Path::new(&url).is_absolute() || !names_one_repository(&url) {
        return root
            .join(url)
            .canonicalize()
            .ok()?
            .to_str()
            .map(String::from);
    }
    Some(url)
}

pub(crate) struct Sweep {
    anchor: Option<String>,
    protected: HashSet<String>,
    stale: Vec<StaleBranch>,
}

impl Sweep {
    pub(crate) fn qualifies(&self, dir: Option<&Path>, wt: &Worktree) -> bool {
        match &wt.branch {
            Some(name) => {
                !self.protected.contains(name)
                    && (wt.prunable || self.stale.binary_search_by(|b| b.name.cmp(name)).is_ok())
            }
            None => self
                .anchor
                .as_deref()
                .is_some_and(|anchor| wt.reached_by(dir, anchor)),
        }
    }
}

fn excludes_upstream(refspec: &str, upstream: &str) -> bool {
    let Some(pattern) = refspec.strip_prefix('^') else {
        return false;
    };
    match pattern.split_once('*') {
        Some((prefix, suffix)) => upstream
            .strip_prefix(prefix)
            .is_some_and(|rest| rest.ends_with(suffix)),
        None => upstream == pattern,
    }
}

pub(crate) fn sweep(
    dir: Option<&Path>,
    remote: &str,
    only: Option<&str>,
    fetch: Option<&FetchOutcome>,
) -> AppResult<Sweep> {
    let mut protected = kept_branches(dir, remote);
    protected.extend(current_branch(None)?);

    let pattern = format!("refs/heads/{}", only.unwrap_or_default());
    let refs_output = read_branch_refs(dir, &pattern)?;
    let config_output = read_upstream_config()?;
    let refs = branch_refs(&refs_output);
    let unfetched: HashSet<&str> = unfetched_upstreams(&refs, &config_output)
        .into_keys()
        .collect();

    let resolved = merged_anchor(dir, remote);
    let (merged, anchor_tip) = match &resolved {
        Some((anchor_ref, _)) => (
            run_in(
                dir,
                &[
                    "for-each-ref",
                    "--format=%(refname:strip=2)",
                    "--merged",
                    anchor_ref,
                    &pattern,
                ],
            )?,
            rev_parse(dir, anchor_ref)?,
        ),
        None => (String::new(), String::new()),
    };
    let anchor = resolved.as_ref().map(|(_, branch)| Anchor {
        branch,
        tip: &anchor_tip,
    });

    let mut branches = stale_from(&refs, &unfetched, &merged, anchor.as_ref());

    branches.retain(|b| !protected.contains(&b.name));
    if let Some(fetch) = fetch {
        let refspecs = config_values(&format!("remote.{remote}.fetch"));
        protected.extend(unfetched.into_iter().map(str::to_owned));
        for (name, branch) in refs {
            let published = if branch.gone() {
                branch.upstream_remote != remote
                    || !matches!(fetch, FetchOutcome::Ok)
                    || refspecs
                        .iter()
                        .any(|spec| excludes_upstream(spec, branch.upstream_branch))
            } else {
                !branch.upstream_branch.is_empty()
                    && !anchor.as_ref().is_some_and(|a| branch.tracks(a.branch))
            };
            if published {
                protected.insert(name.to_owned());
            }
        }
    }
    branches.sort_by(|a, b| a.name.cmp(&b.name));
    branches.dedup_by(|a, b| a.name == b.name);
    Ok(Sweep {
        anchor: resolved.map(|_| anchor_tip),
        protected,
        stale: branches,
    })
}

/// The shell command configured as `perch.hook.<event>`, or `None` when it's
/// unset or blank. Read straight from git config like `perch.keep`, so a global
/// hook and a per-repo override layer the way git says they do — `--get` yields
/// the last value, and last wins.
#[must_use]
pub fn hook_command(event: &str) -> Option<String> {
    let key = format!("perch.hook.{event}");
    let output = run(&["config", "--get", &key]).ok()?;
    let command = output.trim();
    if command.is_empty() {
        None
    } else {
        Some(command.to_string())
    }
}

/// Every value of the multi-valued config `key`, empty when it's unset.
#[must_use]
pub(crate) fn config_values(key: &str) -> Vec<String> {
    run(&["config", "--null", "--get-all", key])
        .map_or_default(|o| o.split_terminator('\0').map(String::from).collect())
}

#[must_use]
pub(crate) fn default_branch(dir: Option<&Path>, remote: &str) -> Option<String> {
    let head_ref = format!("refs/remotes/{remote}/HEAD");
    let prefix = format!("refs/remotes/{remote}/");
    let output = run_in(dir, &["symbolic-ref", &head_ref]).ok()?;
    output.trim().strip_prefix(&prefix).map(str::to_string)
}

fn kept_branches(dir: Option<&Path>, remote: &str) -> HashSet<String> {
    let mut kept: HashSet<String> = config_values("perch.keep").into_iter().collect();
    if let Some(default) = default_branch(dir, remote) {
        kept.insert(default);
    }
    kept
}

/// Detached worktrees have `branch: None`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Worktree {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub head: Option<String>,
    pub is_main: bool,
    pub locked: bool,
    /// Registered but its directory is gone (`git worktree prune` clears it).
    /// Such an entry still blocks checkout/add of its branch, but cannot be
    /// entered.
    pub prunable: bool,
}

impl Worktree {
    fn reached_by(&self, dir: Option<&Path>, anchor: &str) -> bool {
        self.head
            .as_ref()
            .is_some_and(|head| run_in(dir, &["merge-base", "--is-ancestor", head, anchor]).is_ok())
    }

    pub(crate) fn still_qualifies(&self, remote: &str, fetch: &FetchOutcome) -> AppResult<bool> {
        if let Some(branch) = &self.branch {
            return Ok(sweep(None, remote, Some(branch), Some(fetch))?.qualifies(None, self));
        }
        let Some((anchor, _)) = merged_anchor(None, remote) else {
            return Ok(false);
        };
        Ok(self.reached_by(None, &anchor))
    }

    pub(crate) fn still_registered(&self, admin: &Directory) -> AppResult<bool> {
        let worktrees = worktree_list()?;
        let common = common_dir()?.canonicalize()?;
        Ok(worktrees.contains(self)
            && admin.unchanged()
            && self.prune_registration(&common, &worktrees).as_ref() == Some(&admin.path))
    }

    // A registration can outlive its checkout and the path can become a different repository.
    pub(crate) fn prune_registration(&self, common: &Path, worktrees: &[Self]) -> Option<PathBuf> {
        if self.is_main || self.locked {
            return None;
        }
        let root = self.path.canonicalize().ok();
        let inside = worktrees.iter().filter(|other| {
            other.path.starts_with(&self.path)
                || root.as_ref().is_some_and(|root| {
                    other
                        .path
                        .canonicalize()
                        .is_ok_and(|path| path.starts_with(root))
                })
        });
        if inside.take(2).count() != 1 {
            return None;
        }
        let admin = self.registration(common)?;
        let in_progress = [
            "BISECT_START",
            "CHERRY_PICK_HEAD",
            "MERGE_HEAD",
            "REVERT_HEAD",
            "rebase-apply",
            "rebase-merge",
            "sequencer",
        ]
        .iter()
        .any(|name| admin.join(name).try_exists().unwrap_or(true));
        if in_progress {
            return None;
        }
        let private_refs = run_in(
            Some(&admin),
            &[
                "--git-dir=.",
                "for-each-ref",
                "--count=1",
                "--format=%(refname)",
                "refs/bisect",
                "refs/rewritten",
                "refs/worktree",
            ],
        )
        .ok()?;
        private_refs.is_empty().then_some(admin)
    }

    fn registration(&self, common: &Path) -> Option<PathBuf> {
        let registrations = common.join("worktrees");
        let gitfile = self.path.join(".git");
        if self.prunable {
            if !matches!(self.path.symlink_metadata(), Err(e) if e.kind() == ErrorKind::NotFound) {
                return None;
            }
            return std::fs::read_dir(registrations)
                .ok()?
                .flatten()
                .map(|entry| entry.path())
                .find(|admin| self.registered_at(admin));
        }
        if !gitfile.symlink_metadata().ok()?.is_file() {
            return None;
        }
        let resolved = run(&[
            "rev-parse",
            "--resolve-git-dir",
            path_to_str(&gitfile).ok()?,
        ])
        .ok()?;
        let admin = PathBuf::from(resolved.trim_end_matches('\n'))
            .canonicalize()
            .ok()?;
        (admin.parent()? == registrations && self.registered_at(&admin)).then_some(admin)
    }

    fn registered_at(&self, admin: &Path) -> bool {
        let Some(registered) = registered_path(admin) else {
            return false;
        };
        let gitfile = self.path.join(".git");
        if self.prunable {
            return registered == gitfile;
        }
        gitfile.canonicalize().is_ok_and(|path| path == registered)
    }
}

fn registered_path(admin: &Path) -> Option<PathBuf> {
    let gitfile = std::fs::read_to_string(admin.join("gitdir")).ok()?;
    let path = gitfile.trim_end_matches('\n');
    let mut base = admin;
    let mut relative = Path::new(path);
    while let Ok(rest) = relative.strip_prefix("..") {
        base = base.parent()?;
        relative = rest;
    }
    let path = base.join(relative);
    Some(path.canonicalize().unwrap_or(path))
}

/// Lists all worktrees for the current repo. Per `git worktree list
/// --porcelain`, the first record is the main worktree.
pub fn worktree_list() -> AppResult<Vec<Worktree>> {
    worktree_list_in(None)
}

/// [`worktree_list`], asked from `dir` rather than the process cwd — which
/// matters where the cwd may have just been removed, or may belong to another
/// repository entirely.
pub fn worktree_list_in(dir: Option<&Path>) -> AppResult<Vec<Worktree>> {
    let output = git_cmd(dir)
        .args(["worktree", "list", "--porcelain", "-z"])
        .output()?;
    let output =
        String::from_utf8(checked_stdout("worktree list", output)?).map_err(|_| Error::Git {
            command: "worktree list".into(),
            message: "worktree listing contains invalid UTF-8".into(),
        })?;
    let mut worktrees: Vec<Worktree> = Vec::new();
    // Each porcelain record starts with a `worktree <path>` line; the attributes
    // that follow apply to it until the next such line. Build the record in place
    // and push it when the next one begins (or the output ends).
    let mut current: Option<Worktree> = None;

    for line in output.split('\0') {
        if let Some(p) = line.strip_prefix("worktree ") {
            worktrees.extend(current.take());
            current = Some(Worktree {
                path: PathBuf::from(p),
                branch: None,
                head: None,
                is_main: worktrees.is_empty(),
                locked: false,
                prunable: false,
            });
        } else if let Some(wt) = current.as_mut() {
            if let Some(head) = line.strip_prefix("HEAD ") {
                wt.head = Some(head.to_string());
            } else if line == "locked" || line.starts_with("locked ") {
                wt.locked = true;
            } else if let Some(b) = line.strip_prefix("branch refs/heads/") {
                wt.branch = Some(b.to_string());
            } else if line == "prunable" || line.starts_with("prunable ") {
                wt.prunable = true;
            }
        }
    }
    worktrees.extend(current);
    Ok(worktrees)
}

// Both status and unforced worktree removal trust assume-unchanged and skip-worktree.
pub(crate) fn index_hides_files(path: &Path) -> bool {
    hidden_entries(path, Some(path))
}

fn hidden_entries(dir: &Path, checkout: Option<&Path>) -> bool {
    let mut command = git_cmd(Some(dir));
    if checkout.is_none() {
        command.arg("--git-dir=.");
    }
    let Ok(output) = command.args(["ls-files", "-v", "-z"]).output() else {
        return true;
    };
    !output.status.success() || output.stdout.split(|b| *b == 0).any(|entry| {
        if let Some(name) = entry.strip_prefix(b"S ") {
            let (Some(path), Ok(name)) = (checkout, std::str::from_utf8(name)) else {
                return true;
            };
            return !matches!(path.join(name).symlink_metadata(), Err(e) if e.kind() == ErrorKind::NotFound);
        }
        entry.first().is_some_and(u8::is_ascii_lowercase)
    })
}

pub(crate) fn index_dirty(admin: &Path) -> bool {
    !git_cmd(Some(admin))
        .args([
            "--git-dir=.",
            "diff-index",
            "--cached",
            "--quiet",
            "HEAD",
            "--",
        ])
        .output()
        .is_ok_and(|output| output.status.success())
        || hidden_entries(admin, None)
}

/// True if the worktree at `path` has uncommitted changes (tracked edits or
/// untracked, non-ignored files). A missing/unreadable path reports clean.
#[must_use]
pub fn worktree_dirty(path: &Path) -> bool {
    worktree_dirtiness(path).unwrap_or(false)
}

/// A fresh dirtiness reading, or `None` when Git could not inspect the
/// worktree. Callers taking a destructive fast path must distinguish that from
/// clean so Git's own guard remains in charge of unreadable state.
#[must_use]
pub fn worktree_dirtiness(path: &Path) -> Option<bool> {
    git_cmd(Some(path))
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args(["status", "--porcelain", "--untracked-files=normal"])
        .output()
        .ok()
        .filter(|output| output.status.success())
        .map(|output| !output.stdout.is_empty())
}

/// Whether the worktree contains an initialized submodule, by the same two
/// tests as the guard that makes Git refuse to remove it even when clean: a
/// `modules` directory in its admin directory, which keeps submodule
/// repositories after `submodule deinit` or `git rm` emptied their checkouts,
/// or a populated gitlink. Gitlinks are read from the index rather than
/// `.gitmodules`, which may legitimately omit one Git can remove. `None` means
/// Git or the filesystem could not inspect it.
#[must_use]
pub fn worktree_has_initialized_submodules(path: &Path) -> Option<bool> {
    let modules = git_cmd(Some(path))
        .args(["rev-parse", "--git-path", "modules"])
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    let modules = String::from_utf8(modules.stdout).ok()?;
    match std::fs::metadata(path.join(modules.trim_end_matches('\n'))) {
        Ok(metadata) if metadata.is_dir() => return Some(true),
        Ok(_) => {}
        Err(error) if error.kind() == ErrorKind::NotFound => {}
        Err(_) => return None,
    }

    let output = git_cmd(Some(path))
        .args(["ls-files", "--stage", "-z"])
        .output()
        .ok()
        .filter(|output| output.status.success())?;

    for entry in output.stdout.split(|byte| *byte == b'\0') {
        let Some(rest) = entry
            .strip_prefix(GITLINK_MODE.as_bytes())
            .and_then(|rest| rest.strip_prefix(b" "))
        else {
            continue;
        };
        let tab = rest.iter().position(|byte| *byte == b'\t')?;
        #[cfg(unix)]
        let relative = PathBuf::from(OsStr::from_bytes(&rest[tab + 1..]));
        #[cfg(not(unix))]
        let relative = PathBuf::from(std::str::from_utf8(&rest[tab + 1..]).ok()?);
        match std::fs::symlink_metadata(path.join(relative).join(".git")) {
            Ok(_) => return Some(true),
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }

    Some(false)
}

/// Maps each local branch to its (ahead, behind) commit counts versus its
/// upstream. Built from a single `for-each-ref` over the shared `refs/heads`,
/// so it costs one git call regardless of how many worktrees exist. Branches
/// with no upstream (or a `[gone]` one) are absent from the map.
#[must_use]
pub fn ahead_behind_map() -> HashMap<String, (u32, u32)> {
    let Ok(output) = run(&[
        "for-each-ref",
        "--format=%(refname:short)%09%(upstream:track,nobracket)",
        "refs/heads/",
    ]) else {
        return HashMap::new();
    };

    output
        .lines()
        .filter_map(|line| {
            let (name, track) = line.split_once('\t')?;
            let (ahead, behind) = parse_track(track);
            (ahead != 0 || behind != 0).then(|| (name.to_string(), (ahead, behind)))
        })
        .collect()
}

/// Parses git's `upstream:track,nobracket` field, e.g. `ahead 2, behind 1`.
fn parse_track(track: &str) -> (u32, u32) {
    let (mut ahead, mut behind) = (0, 0);
    for part in track.split(',') {
        let part = part.trim();
        if let Some(n) = part.strip_prefix("ahead ") {
            ahead = n.parse().unwrap_or(0);
        } else if let Some(n) = part.strip_prefix("behind ") {
            behind = n.parse().unwrap_or(0);
        }
    }
    (ahead, behind)
}

/// Branches currently checked out in any worktree (including the main one).
/// These cannot be deleted with `git branch -D`.
pub fn worktree_branches() -> AppResult<HashSet<String>> {
    Ok(worktree_list()?
        .into_iter()
        .filter_map(|w| w.branch)
        .collect())
}

/// A branch `git branch -d` would refuse to delete, and why there is or isn't a
/// commit count to show for it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unmerged {
    /// Ahead of a live upstream by this many commits.
    Ahead(u32),
    /// No upstream (or a `[gone]` one), so there is nothing to count against.
    NoUpstream,
    /// An upstream is configured, but no fetch refspec maps it to a local ref,
    /// so git sees none and `-d` judges the branch against HEAD.
    Unfetched,
}

/// Every `branch.<name>.remote` and `.merge` entry, NUL-separated. A repo with
/// none makes `--get-regexp` exit 1 silently, and it reads as empty.
fn read_upstream_config() -> AppResult<String> {
    match run(&[
        "config",
        "-z",
        "--get-regexp",
        r"^branch\..*\.(remote|merge)$",
    ]) {
        Err(Error::Git { message, .. }) if message.is_empty() => Ok(String::new()),
        result => result,
    }
}

/// A branch's upstream on a server, as config names it.
struct ConfiguredUpstream<'a> {
    /// As named on the remote: `refs/heads/feature`.
    merge: &'a str,
    remote: &'a str,
}

/// Each branch's configured upstream on a server, keyed by name, whether or
/// not a fetch refspec maps it. A remote of `.` is the repo itself, which has
/// nothing on a server to ask. Of several values, git takes the last `remote`
/// and the first `merge`.
fn configured_upstreams(config_output: &str) -> HashMap<&str, ConfiguredUpstream<'_>> {
    let mut remotes = HashMap::new();
    let mut merges = HashMap::new();
    for entry in config_output.split('\0') {
        let Some((key, value)) = entry.split_once('\n') else {
            continue;
        };
        let Some((branch, field)) = branch_config_key(key) else {
            continue;
        };
        match field {
            "merge" => {
                merges.entry(branch).or_insert(value);
            }
            "remote" => {
                remotes.insert(branch, value);
            }
            _ => {}
        }
    }
    remotes
        .into_iter()
        .filter(|(_, remote)| !remote.is_empty() && *remote != ".")
        .filter_map(|(branch, remote)| {
            let merge = merges
                .get(branch)
                .filter(|m| m.starts_with("refs/heads/"))?;
            Some((branch, ConfiguredUpstream { merge, remote }))
        })
        .collect()
}

/// The branches whose configured upstream git cannot see, keyed by name.
fn unfetched_upstreams<'a>(
    refs: &HashMap<&str, BranchRef<'_>>,
    config_output: &'a str,
) -> HashMap<&'a str, UnfetchedUpstream> {
    configured_upstreams(config_output)
        .into_iter()
        .filter_map(|(branch, configured)| {
            let r = refs.get(branch).filter(|r| r.upstream_branch.is_empty())?;
            let unfetched = UnfetchedUpstream {
                branch_tip: r.tip.to_string(),
                merge: configured.merge.to_string(),
                remote: configured.remote.to_string(),
            };
            Some((branch, unfetched))
        })
        .collect()
}

/// Branches that `git branch -d` would refuse. Callers use this both to mark
/// rows and to decide when a force-delete is licensed, so it must mirror `-d`'s
/// rule exactly: *"the branch must be fully merged in its upstream branch, or
/// in HEAD if no upstream was set"*. The two are alternatives, not a pair —
/// where an upstream exists it alone decides, and a branch merged into HEAD but
/// ahead of its upstream is still refused.
///
/// `dir` supplies the HEAD half, and must be the worktree whose HEAD will be
/// current when the delete runs. `--merged` is relative to HEAD, and every
/// branch is merged into itself, so asking from inside the worktree being
/// removed would report its own branch as merged and skip the warning it exists
/// to give.
pub fn unmerged_branches(dir: Option<&Path>) -> AppResult<Refusals> {
    let merged_output = run_in(dir, &["branch", "--format=%(refname:strip=2)", "--merged"])?;
    let refs_output = read_branch_refs(dir, "refs/heads/")?;
    let config_output = read_upstream_config().unwrap_or_default();
    let refs = branch_refs(&refs_output);
    let unfetched = unfetched_upstreams(&refs, &config_output);
    Ok(unmerged_from(&merged_output, &refs, &unfetched))
}

/// The branches `git branch -d` would refuse, with the upstream of each one
/// refused as [`Unmerged::Unfetched`].
#[derive(Debug, Default)]
pub struct Refusals {
    pub unfetched: HashMap<String, UnfetchedUpstream>,
    pub unmerged: HashMap<String, Unmerged>,
}

/// An [`Unmerged::Unfetched`] branch's upstream as config names it, and where
/// the local branch stands.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct UnfetchedUpstream {
    pub branch_tip: String,
    /// The upstream as named on the remote: `refs/heads/feature`.
    pub merge: String,
    pub remote: String,
}

/// The rule half of [`unmerged_branches`], split out so it can be tested
/// against fixed git output.
fn unmerged_from(
    merged_output: &str,
    refs: &HashMap<&str, BranchRef<'_>>,
    unfetched: &HashMap<&str, UnfetchedUpstream>,
) -> Refusals {
    let merged: HashSet<&str> = merged_output.lines().collect();
    let mut refusals = Refusals::default();

    for (&name, r) in refs {
        // A `[gone]` upstream reports no ahead count, so it must be treated
        // as absent rather than as "zero ahead, therefore merged".
        let unmerged = if !r.upstream_branch.is_empty() && !r.gone() {
            match parse_track(r.track) {
                (0, _) => continue,
                (ahead, _) => Unmerged::Ahead(ahead),
            }
        } else if merged.contains(name) {
            continue;
        } else if let Some(upstream) = unfetched.get(name) {
            refusals
                .unfetched
                .insert(name.to_string(), upstream.clone());
            Unmerged::Unfetched
        } else {
            Unmerged::NoUpstream
        };
        refusals.unmerged.insert(name.to_string(), unmerged);
    }
    refusals
}

/// What was established when a branch was proven *Equivalent*: where the branch
/// stood, and the anchor it was proven against. A *License* covers what was
/// proven and nothing more, so both are re-checked before the force-delete — a
/// proof survives neither the branch moving nor the anchor being rewound out
/// from under it. See [ADR
/// 0005](../docs/adr/0005-proof-of-equivalence-is-a-license.md).
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Proof {
    /// What the proof was made against, kept so it can be read again.
    pub against: ProofRef,
    pub against_tip: String,
    pub tip: String,
}

/// Where a [`Proof`] was made: the anchor, or an unfetched upstream.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ProofRef {
    Local(String),
    /// A branch as the server at `url` holds it.
    Server {
        refname: String,
        url: String,
    },
}

/// Branches whose whole diff against the anchor is already in the anchor — as
/// their own commits, or squash-merged, rebase-merged or cherry-picked — each
/// with the [`Proof`] established for it.
///
/// Equivalence is positive evidence and only ever subtracts, so ask it only of
/// branches a warning would otherwise be drawn over — unmerged ones. Anything
/// that cannot be established at all leaves the branch treated as holding
/// unique work.
///
/// The anchor's local copy is asked first, then its remote counterpart: a forge
/// merge lands on the remote, so a local copy left unpulled has never seen it.
///
/// A preview supplies its own refs and objects but uses the main checkout's attributes.
#[must_use]
pub fn equivalent_branches(
    dir: Option<&Path>,
    main: Option<&Path>,
    remote: &str,
    candidates: &[&str],
) -> HashMap<String, Proof> {
    if candidates.is_empty() {
        return HashMap::new();
    }
    let Some((_, refs)) = anchor_refs(dir, remote) else {
        return HashMap::new();
    };
    let anchors: Vec<(String, String)> = refs
        .into_iter()
        .filter_map(|anchor_ref| Some((resolve(dir, &anchor_ref)?, anchor_ref)))
        .collect();
    candidates
        .iter()
        .filter_map(|name| {
            let own_ref = format!("refs/heads/{name}");
            let tip = resolve(dir, &own_ref)?;
            // A branch is no anchor for itself: every tip reaches its own.
            let mut usable: Vec<_> = anchors
                .iter()
                .filter(|(_, anchor_ref)| *anchor_ref != own_ref)
                .collect();
            usable.dedup_by(|a, b| a.0 == b.0);
            // Every question below is asked of the *resolved* anchor, never the
            // ref name: a ref that moved mid-probe and moved back would
            // otherwise be proven against one commit and re-checked against
            // another. The name is kept only for that later re-check.
            let (anchor_tip, anchor_ref) = usable
                .into_iter()
                .find(|(anchor_tip, _)| equivalent_to(dir, main, anchor_tip, &tip))?;
            let proof = Proof {
                against: ProofRef::Local(anchor_ref.clone()),
                against_tip: anchor_tip.clone(),
                tip,
            };
            Some(((*name).to_string(), proof))
        })
        .collect()
}

/// Unfetched branches whose upstream the server holds at the branch's own tip:
/// what `-d` would accept were the upstream fetched. A remote that cannot be
/// reached proves nothing, and nor does a URL that resolves per directory,
/// since it is asked from `dir`.
#[must_use]
pub fn server_proven_branches(
    dir: Option<&Path>,
    candidates: &[(&str, &UnfetchedUpstream)],
) -> HashMap<String, Proof> {
    let mut by_remote: HashMap<&str, Vec<(&str, &UnfetchedUpstream)>> = HashMap::new();
    for &(name, upstream) in candidates {
        by_remote
            .entry(&upstream.remote)
            .or_default()
            .push((name, upstream));
    }

    let mut proven = HashMap::new();
    for (remote, branches) in by_remote {
        let Some(url) = upstream_url(dir, remote) else {
            continue;
        };
        let refnames: Vec<&str> = branches.iter().map(|(_, u)| u.merge.as_str()).collect();
        let Ok(server) = server_tips(dir, &url, &refnames) else {
            continue;
        };
        for (name, upstream) in branches {
            if server.get(&upstream.merge) != Some(&upstream.branch_tip) {
                continue;
            }
            let proof = Proof {
                against: ProofRef::Server {
                    refname: upstream.merge.clone(),
                    url: url.clone(),
                },
                against_tip: upstream.branch_tip.clone(),
                tip: upstream.branch_tip.clone(),
            };
            proven.insert(name.to_string(), proof);
        }
    }
    proven
}

/// Whether the server `remote` names has `branch`, asked without fetching.
pub(crate) fn server_has_branch(remote: &str, branch: &str) -> AppResult<bool> {
    let refname = format!("refs/heads/{branch}");
    Ok(server_tips(None, remote, &[&refname])?.contains_key(&refname))
}

/// Where each of `refnames` stands on the server `remote` names, by remote
/// name or URL. A ref the server lacks is absent from the map. Nobody is asked for credentials, so a remote that
/// needs them fails instead.
fn server_tips(
    dir: Option<&Path>,
    remote: &str,
    refnames: &[&str],
) -> AppResult<HashMap<String, String>> {
    let mut command = git_cmd(dir);
    without_prompts(&mut command)
        .args(["ls-remote", "--heads", "--", remote])
        .args(refnames);
    #[cfg(unix)]
    let output = session::output_detached(&mut command)?;
    #[cfg(not(unix))]
    let output = command.output()?;
    let output = output_text("ls-remote", output)?;
    // ls-remote matches patterns by their tail, so `refs/heads/x` also finds
    // `refs/heads/y/refs/heads/x`.
    Ok(output
        .lines()
        .filter_map(|line| line.split_once('\t'))
        .filter(|(_, found)| refnames.contains(found))
        .map(|(oid, found)| (found.to_string(), oid.to_string()))
        .collect())
}

/// The URL `remote` names as configured, before `insteadOf`, read where its
/// `branch.<name>` config was, and only where `ls-remote` from `dir` rewrites
/// it to the one server git contacts from here, and that server is the same
/// repository from any directory.
fn upstream_url(dir: Option<&Path>, remote: &str) -> Option<String> {
    let key = format!("remote.{remote}.url");
    let url = match run(&["config", "--get-all", &key]) {
        Ok(urls) => configured_url(&urls)?.to_string(),
        Err(_) => remote.to_string(),
    };
    let contacted = |dir, remote: &str| {
        run_in(dir, &["ls-remote", "--get-url", "--", remote])
            .ok()
            .map(|url| url.trim().to_string())
    };
    let here = contacted(None, remote)?;
    if contacted(dir, &url)? != here || !names_one_repository(&here) {
        return None;
    }
    Some(url)
}

/// The URL git fetches from among a remote's `url` values: the first after the
/// last empty one, which clears those before it.
fn configured_url(urls: &str) -> Option<&str> {
    urls.lines().rev().take_while(|url| !url.is_empty()).last()
}

pub(crate) fn proof_ref_tip(dir: Option<&Path>, against: &ProofRef) -> Option<String> {
    match against {
        ProofRef::Local(refname) => resolve(dir, refname),
        ProofRef::Server { refname, url } => {
            server_tips(dir, url, &[refname]).ok()?.remove(refname)
        }
    }
}

/// Whether everything `tip` adds over its merge-base with the anchor is already
/// in the anchor. Any one route proves it, because a branch's work can land in
/// more shapes than one test sees:
///
/// - The anchor already reaches the tip, so the branch's own commits landed — a
///   merge commit or a fast-forward. An untouched branch cut from the anchor
///   passes too, and rightly: it has no commit to lose.
/// - [`patch_landed`] asks whether the anchor already carries the branch's patch.
///   It survives the anchor moving on over the same files, and is the only route
///   that answers a squash merge — but it reads the branch's diff as *one* patch,
///   so a rebase-merge that replayed several commits individually defeats it.
/// - [`content_present`] asks whether the files the branch touched now read
///   identically in the anchor. That is blind to how the work got there, so a
///   rebase-merge or a scattered cherry-pick answers it, but any later edit to
///   the same files does too and it falls back to the patch route.
/// - [`merge_adds_nothing`] asks whether merging the tip would leave the anchor
///   as it is. That answers a rebase-merge or a squash the anchor has since
///   edited around, which the others miss.
///
/// `anchor` is a resolved commit, not a ref name, so every question is asked of
/// the same anchor the [`Proof`] will record. Every step is a question, so a git
/// that refuses one answers "not equivalent" and says nothing about it.
fn equivalent_to(dir: Option<&Path>, main: Option<&Path>, anchor: &str, tip: &str) -> bool {
    if run_in(dir, &["merge-base", "--is-ancestor", tip, anchor]).is_ok() {
        return true;
    }
    let Some(base) = run_in(dir, &["merge-base", anchor, tip])
        .ok()
        .map(|b| b.trim().to_string())
    else {
        return false;
    };
    patch_landed(dir, main, anchor, tip, &base)
        || touched_paths(dir, &base, tip).is_some_and(|touched| {
            content_present(dir, anchor, tip, &touched)
                || merge_adds_nothing(dir, main, anchor, tip, &base, &touched)
        })
}

// Use main's identity and attributes while keeping preview objects in the temporary repository.
fn run_probe(dir: Option<&Path>, main: Option<&Path>, args: &[&str]) -> Option<String> {
    let mut command = git_cmd(main);
    if dir != main {
        command.env("GIT_OBJECT_DIRECTORY", dir?.join(".git/objects"));
    }
    output_text(args.first()?, command.args(args).output().ok()?).ok()
}

/// Whether the anchor already carries the branch's patch.
///
/// Git compares content by patch id, but only between commits — so the branch's
/// whole diff is synthesised as one commit with `commit-tree`, parented on the
/// merge-base, and handed to `git cherry`, which prints `-` for a commit whose
/// patch is already upstream and `+` for one that isn't. The synthesised commit
/// is dangling and unreachable; gc reaps it. An empty diff has no patch id to
/// match, so this route proves nothing of a branch whose commits net to no
/// change.
///
/// `cherry` is not the whole answer, because the patch ids it compares are
/// normalised: they ignore whitespace, so a branch differing from what landed by
/// whitespace alone would pass. That is fine for `git rebase`, which drops such a
/// commit but leaves the branch to be recovered from; it is not fine for a
/// force-delete. So `cherry` is used to *find* the commit that carries the patch
/// — asking it the other way round names it — and the two are then compared
/// verbatim, whitespace and all.
fn patch_landed(
    dir: Option<&Path>,
    main: Option<&Path>,
    anchor: &str,
    tip: &str,
    base: &str,
) -> bool {
    let landed = || {
        let probe = run_probe(
            dir,
            main,
            &[
                "commit-tree",
                &format!("{tip}^{{tree}}"),
                "-p",
                base,
                "-m",
                "perch: equivalence probe",
            ],
        )?;
        let probe = probe.trim();
        if !run_probe(dir, main, &["cherry", anchor, probe])?
            .lines()
            .next()?
            .starts_with('-')
        {
            return None;
        }
        // Asked this way round, `-` marks the anchor-side commits whose patch the
        // probe already carries: the landing commits themselves.
        let matches = run_probe(dir, main, &["cherry", probe, anchor])?;
        let wanted = verbatim_patch_id(dir, main, "diff", &[base, tip])?;
        let exact = matches
            .lines()
            .filter_map(|l| l.strip_prefix("- "))
            .any(|sha| verbatim_patch_id(dir, main, "show", &[sha]).is_some_and(|id| id == wanted));
        Some(exact)
    };
    landed().unwrap_or(false)
}

/// The patch id of the diff `command` produces over `rest`, computed *verbatim*
/// — the whitespace-sensitive reading, unlike the normalised ids `git cherry`
/// compares. `git patch-id` reads a diff on stdin and answers `<patch-id>
/// <commit-id>`; only the first field is a fact about the content.
///
/// The diff is asked for in [`UNSHRINKABLE`] terms like every other the proof
/// reads: a textconv driver that renders two files alike would otherwise make an
/// exact comparison agree about content that differs, which is the whole thing
/// this comparison exists to catch.
fn verbatim_patch_id(
    dir: Option<&Path>,
    main: Option<&Path>,
    command: &str,
    rest: &[&str],
) -> Option<String> {
    let mut args = vec![command];
    args.extend(UNSHRINKABLE);
    args.extend(rest);
    let diff = run_probe(dir, main, &args)?;
    let output = run_with_stdin(dir, &["patch-id", "--verbatim"], diff.as_bytes()).ok()?;
    output.split_whitespace().next().map(str::to_string)
}

/// Diff options that stop repository configuration from shrinking a comparison
/// the proof depends on. Each one has a config that would otherwise hide a real
/// difference — `diff.ignoreSubmodules` a changed gitlink, a `textconv` driver
/// or `diff.external` two files that render alike — and a proof read from a
/// shrunken diff is a branch deleted for work the anchor never took.
const UNSHRINKABLE: [&str; 3] = ["--ignore-submodules=none", "--no-textconv", "--no-ext-diff"];

/// Every path the branch touched since the merge-base, or `None` where that
/// can't be read faithfully. A branch that touched nothing proves nothing — the
/// whole-tree comparison a missing pathspec would run is exactly the "trivially
/// equivalent" answer ADR 0005 refuses, so an empty list is a `None` too.
fn touched_paths(dir: Option<&Path>, base: &str, tip: &str) -> Option<Vec<String>> {
    // `-z` because git otherwise quotes paths that need it, and a quoted path is
    // not the path. `--no-renames` because a rename is reported as its
    // destination alone, which would drop the source — a deletion the branch
    // performed — out of the comparison, and prove a branch whose deletion never
    // landed. The rest is [`UNSHRINKABLE`]'s business.
    let mut listing_args = vec!["diff"];
    listing_args.extend(UNSHRINKABLE);
    listing_args.extend(["--name-only", "--no-renames", "-z", base, tip]);
    let listing = run_in(dir, &listing_args).ok()?;
    // A path perch cannot read is a path it cannot compare: `run_in` decodes
    // lossily, and a mangled path matches nothing as a pathspec — which `git
    // diff --quiet` reports as no difference, proving the branch on an empty
    // comparison. Refuse the whole answer rather than a silent subset.
    if listing.contains('\u{fffd}') {
        return None;
    }
    let touched: Vec<String> = listing
        .split('\0')
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect();
    (!touched.is_empty()).then_some(touched)
}

/// Whether every path the branch touched now reads byte-identically in the
/// anchor.
fn content_present(dir: Option<&Path>, anchor: &str, tip: &str, touched: &[String]) -> bool {
    // `--literal-pathspecs` because these are filenames, not patterns, and `--`
    // does not disable pathspec magic: a file literally named `:(exclude)x`
    // would otherwise cancel the comparison of `x` and prove the branch on what
    // was left.
    let mut args = vec!["--literal-pathspecs", "diff"];
    args.extend(UNSHRINKABLE);
    args.extend(["--quiet", tip, anchor, "--"]);
    args.extend(touched.iter().map(String::as_str));
    // A difference exits 1, which `run_in` reports as an error — and a branch
    // whose files read differently is exactly the branch this cannot prove.
    run_in(dir, &args).is_ok()
}

/// Whether merging `tip` into the anchor would leave the anchor's tree exactly
/// as it is. A merge driver could get there by discarding the branch's side, so
/// one that may run on any touched path proves nothing; ADR 0005 has the limits.
fn merge_adds_nothing(
    dir: Option<&Path>,
    main: Option<&Path>,
    anchor: &str,
    tip: &str,
    base: &str,
    touched: &[String],
) -> bool {
    let adds_nothing = || {
        let config = config_entries(main);
        // A repository's config is never empty, so this is a failed read.
        if config.is_empty() {
            return None;
        }
        // Any configured driver may discard, and it shadows a built-in of its name.
        let custom_drivers: HashSet<&str> = config
            .iter()
            .filter_map(|entry| config_key(entry).strip_prefix("merge.")?.rsplit_once('.'))
            .map(|(name, _)| name)
            .collect();
        let may_discard = |driver: &str| driver == "union" || custom_drivers.contains(driver);
        // `merge.default` applies to every path the attributes leave unspecified.
        if last_config_entry(&config, &["merge.default"])
            .is_some_and(|entry| config_value(entry).is_none_or(may_discard))
        {
            return None;
        }
        // The merge reads no attributes from the index, so neither may this.
        let no_index = PathBuf::from(
            run_in(main, &["rev-parse", "--absolute-git-dir"])
                .ok()?
                .trim(),
        )
        .join("perch-no-index");
        // A file there would be read as the index.
        if no_index.exists() {
            return None;
        }
        let attrs = output_text(
            "check-attr",
            git_cmd(main)
                .args(["check-attr", "-z", "merge", "--"])
                .args(touched)
                .env("GIT_INDEX_FILE", &no_index)
                .output()
                .ok()?,
        )
        .ok()?;
        // `-z` output is `<path> NUL merge NUL <value> NUL` per path.
        if attrs.split('\0').skip(2).step_by(3).any(may_discard) {
            return None;
        }
        // ADR 0005 has why each of these is pinned.
        let merge_base = format!("--merge-base={base}");
        let merged = run_probe(
            dir,
            main,
            &[
                "-c",
                "merge.renames=false",
                "-c",
                "merge.renormalize=false",
                "merge-tree",
                "--write-tree",
                &merge_base,
                anchor,
                tip,
            ],
        )?;
        let anchor_tree = resolve(dir, &format!("{anchor}^{{tree}}"))?;
        Some(merged.lines().next()? == anchor_tree)
    };
    adds_nothing().unwrap_or(false)
}

/// What `refname` points at, or `None` where it doesn't resolve. A ref that is
/// absent and a ref that could not be read answer alike here; where the
/// difference matters, ask [`ref_state`] instead.
#[must_use]
pub(crate) fn resolve(dir: Option<&Path>, refname: &str) -> Option<String> {
    rev_parse(dir, refname).ok()
}

/// What a ref lookup established: where the ref points, that it is not there, or
/// that the question went unanswered. The last is not the middle — reporting a
/// branch gone on the strength of a failed read is how a user is told to
/// recreate something that already exists.
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum RefState {
    At(String),
    Missing,
    Unreadable(String),
}

/// `rev-parse --verify --quiet` separates the three, but not by exit code alone:
/// it exits 0 with the object id, and 1 both for a ref that isn't there *and*
/// for one that is there but broken — the second warning about it on stderr, the
/// first saying nothing at all. So silence is what distinguishes them. Only the
/// presence of output is read and never its wording, which would be a fact about
/// the user's locale rather than about the ref.
fn ref_state(dir: Option<&Path>, refname: &str) -> RefState {
    let Ok(output) = git_cmd(dir)
        .args(["rev-parse", "--verify", "--quiet", refname])
        .output()
    else {
        return RefState::Unreadable("git could not be run".to_string());
    };
    let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let unreadable = || {
        RefState::Unreadable(if stderr.is_empty() {
            format!("git rev-parse exited {:?}", output.status.code())
        } else {
            stderr.clone()
        })
    };
    match output.status.code() {
        Some(0) => {
            let oid = String::from_utf8_lossy(&output.stdout).trim().to_string();
            if oid.is_empty() {
                unreadable()
            } else {
                RefState::At(oid)
            }
        }
        Some(1) if stderr.is_empty() => RefState::Missing,
        _ => unreadable(),
    }
}

#[must_use]
pub fn worktree_for_branch(worktrees: &[Worktree], branch: &str) -> Option<Worktree> {
    worktrees
        .iter()
        .find(|w| w.branch.as_deref() == Some(branch))
        .cloned()
}

/// Add a worktree at `path` for `branch`, created from `start` (e.g.
/// `refs/remotes/origin/main`) unless `branch` is already local.
pub fn worktree_add(path: &Path, branch: &str, start: Option<&str>) -> AppResult<()> {
    ensure_branch_name(branch)?;
    let path_str = path_to_str(path)?;
    let build_args = || -> AppResult<Vec<String>> {
        let start = match start {
            Some(_) if is_local_branch(branch)? => None,
            start => start,
        };
        // `--track` rather than relying on git's default: `branch.autoSetupMerge`
        // can be off, and the upstream a new branch carries is what tells
        // `stale_branches` it was branched off the anchor rather than merged
        // into it.
        let mut args = vec!["worktree".to_string(), "add".to_string()];
        match start {
            Some(start) => {
                args.extend(["--track", "-b", branch, path_str, start].map(String::from));
            }
            None => args.extend([path_str, branch].map(String::from)),
        }
        Ok(args)
    };

    let output = git_cmd(None).args(build_args()?).output()?;
    if output.status.success() {
        return Ok(());
    }

    // A worktree whose directory was deleted by hand stays registered and
    // blocks re-adding ("missing but already registered"). Clear the dead
    // registrations and try once more.
    let stderr = String::from_utf8_lossy(&output.stderr);
    if is_stale_worktree_error(&stderr) {
        let _ = worktree_prune();
        // Built again: the refused attempt may have created the branch, which a
        // second `-b` would then refuse.
        let retry = git_cmd(None).args(build_args()?).output()?;
        if retry.status.success() {
            return Ok(());
        }
        return Err(Error::Git {
            command: "worktree add".to_string(),
            message: String::from_utf8_lossy(&retry.stderr).trim().to_string(),
        });
    }

    Err(Error::Git {
        command: "worktree add".to_string(),
        message: stderr.trim().to_string(),
    })
}

/// Remove worktree registrations whose working directories no longer exist.
pub fn worktree_prune() -> AppResult<()> {
    run(&["worktree", "prune"])?;
    Ok(())
}

/// True when git refused because a branch/path is held by a worktree whose
/// directory is gone — a `git worktree prune` clears the stale registration.
fn is_stale_worktree_error(stderr: &str) -> bool {
    stderr.contains("already registered") || stderr.contains("used by worktree")
}

#[derive(Debug, Clone)]
pub enum WorktreeRemoveOutcome {
    Removed,
    Failed(String),
}

/// Whether a destructive operation goes past its guard: git's own, via
/// `--force`, and in removal perch's confirmations too.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Forcing {
    Forced,
    Unforced,
}

impl From<bool> for Forcing {
    fn from(force: bool) -> Self {
        if force { Self::Forced } else { Self::Unforced }
    }
}

/// Remove the worktree at `path`. When forced, uncommitted and untracked changes
/// in it are discarded; unforced, git refuses a dirty tree. A *locked* worktree
/// survives either way (git wants `--force --force`) and is reported as a
/// failure rather than escalated.
pub fn worktree_remove(path: &Path, forcing: Forcing) -> AppResult<WorktreeRemoveOutcome> {
    let path_str = path_to_str(path)?;
    let mut args = vec![
        "-c",
        "status.showUntrackedFiles=normal",
        "worktree",
        "remove",
    ];
    if forcing == Forcing::Forced {
        args.push("--force");
    }
    args.push(path_str);
    let output = git_cmd(None).args(&args).output()?;
    if output.status.success() {
        return Ok(WorktreeRemoveOutcome::Removed);
    }

    // A repository-wide prune would also clear registrations the user kept.
    if !path.exists() {
        let still_registered = worktree_list()?.iter().any(|w| w.path == path);
        if !still_registered {
            return Ok(WorktreeRemoveOutcome::Removed);
        }
    }

    Ok(WorktreeRemoveOutcome::Failed(
        String::from_utf8_lossy(&output.stderr).trim().to_string(),
    ))
}

fn path_to_str(path: &Path) -> AppResult<&str> {
    path.to_str().ok_or_else(|| Error::Git {
        command: "worktree".to_string(),
        message: format!("non-utf8 path: {}", path.display()),
    })
}

/// Delete `branch` only while it still points at `expected`, discarding the
/// commits it holds. `None` means it had moved, and nothing was deleted.
///
/// This is the delete a *Proof* licenses, and it is one command because the
/// proof covers one commit: checking the tip and then running `branch -D` would
/// leave a window in which the branch could grow a commit nobody proved and lose
/// it unwarned. `update-ref` compares and deletes in a single operation, closing
/// it. It leaves the branch's config behind where `branch -D` wouldn't, so that
/// is cleared afterwards — a branch that is gone must not leave an upstream
/// setting for a later branch of the same name to inherit.
pub fn delete_branch_at(
    dir: Option<&Path>,
    branch: &str,
    expected: &str,
) -> AppResult<Option<BranchDeleteOutcome>> {
    let refname = format!("refs/heads/{branch}");
    // `update-ref` is plumbing and will happily delete a branch some worktree
    // still has checked out, which `branch -D` refuses — leaving that worktree
    // pointing at a ref that no longer exists. A held branch normally reaches
    // this only after its worktree has gone, but one that appeared since the row
    // was drawn is exactly the "became risky after the warning" case ADR 0001
    // hands to git's own guard, so the guard is kept here by hand. Asked before
    // the delete it is only a check-then-act, so it is asked again after and the
    // ref put back where it was if a worktree won the race: `update-ref` is one
    // operation but two of them are not, and the branch a worktree checked out
    // is the branch it must still find there.
    if held_by_worktree(dir, branch)? {
        return Ok(Some(refused_as_held(branch)));
    }
    let output = git_cmd(dir)
        .args(["update-ref", "-d", &refname, expected])
        .output()?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        // Git words the mismatch several ways across versions, so the tip is
        // re-read rather than the message parsed: still there and unmoved means
        // a real failure, anything else means the proof no longer covers it.
        return Ok(match resolve(dir, &refname) {
            Some(tip) if tip == expected => {
                Some(BranchDeleteOutcome::Failed(stderr.trim().to_string()))
            }
            _ => None,
        });
    }
    // Past the delete, nothing may leave by `?`: the branch is already gone, and
    // an error that travels takes with it the fact that it went. A holder found
    // *or* a holder that couldn't be looked for both mean the same thing here —
    // put it back — and only the restore itself failing is worth an outcome of
    // its own, since that is the one state nobody can repair from the message
    // alone.
    let held = held_by_worktree(dir, branch);
    if matches!(held, Ok(false)) {
        return Ok(Some(clear_branch_config(dir, branch)));
    }
    // The empty old-value pins "and only if it does not exist yet", so a ref
    // recreated in the gap is not clobbered by putting this one back.
    let holder = match held {
        // A holder was seen; that a holder exists is a fact worth reporting.
        Ok(_) => Holder::Seen,
        // Only the question failed, so nothing may be said about an answer.
        Err(_) => Holder::Unknown,
    };
    Ok(Some(
        match run_in(dir, &["update-ref", &refname, expected, ""]) {
            Ok(_) => match held {
                Ok(_) => refused_as_held(branch),
                Err(e) => BranchDeleteOutcome::Failed(format!(
                    "couldn't tell whether a worktree holds it: {e}"
                )),
            },
            // A refused restore is not the same as a missing branch: the empty
            // old-value also refuses where the ref exists again, which is a
            // repository needing nothing rather than one needing repair. So the
            // ref is read before anything is claimed about it — and read in a
            // way that can say "I don't know", since telling someone to recreate
            // a branch that may be standing there is its own kind of wrong.
            Err(e) => match ref_state(dir, &refname) {
                RefState::At(now) => BranchDeleteOutcome::DeletedThenRecreated {
                    tip: expected.to_string(),
                    now,
                },
                RefState::Missing => BranchDeleteOutcome::DeletedNotRestored {
                    tip: expected.to_string(),
                    detail: e.to_string(),
                    holder,
                },
                RefState::Unreadable(why) => BranchDeleteOutcome::DeletedStateUnknown {
                    tip: expected.to_string(),
                    detail: format!("{e}; and reading it back failed too: {why}"),
                    holder,
                },
            },
        },
    ))
}

/// Whether any worktree has `branch` checked out, asked from the same `dir` the
/// delete runs in — the process cwd may be a worktree this very run has removed,
/// and a question asked from a directory that is gone answers nothing. An error
/// is not an answer either, so it travels rather than reading as "nobody holds
/// it": the whole point of the question is to refuse where it cannot be settled.
fn held_by_worktree(dir: Option<&Path>, branch: &str) -> AppResult<bool> {
    Ok(worktree_list_in(dir)?
        .into_iter()
        .any(|w| w.branch.as_deref() == Some(branch)))
}

fn refused_as_held(branch: &str) -> BranchDeleteOutcome {
    BranchDeleteOutcome::Failed(format!(
        "cannot delete branch '{branch}': it is checked out in a worktree"
    ))
}

/// Clears the config a deleted branch leaves behind, which `branch -D` would
/// have taken with it. A branch that is gone must not leave an upstream setting
/// for a later branch of the same name to inherit.
///
/// Each key is unset by its exact name rather than the section dropped whole:
/// `--remove-section branch.<name>` cannot parse every name git allows — it
/// fails outright on `topic]x` — and would leave the keys it choked on behind.
/// Nothing to remove is the ordinary case and not a failure.
///
/// What survives is read back rather than inferred from exit codes: `--list`
/// repeats a multi-valued key, and the `--unset-all` that clears the first
/// mention then fails on the second having nothing left to do — an accurate
/// report can only come from looking again. Whatever is still there is named,
/// since the branch has gone and the leftovers are now the user's to clear.
fn clear_branch_config(dir: Option<&Path>, branch: &str) -> BranchDeleteOutcome {
    let keys = |listing: String| -> Vec<String> {
        listing
            .split('\0')
            .filter(|key| branch_config_key(key).is_some_and(|(owner, _)| owner == branch))
            .map(String::from)
            .collect()
    };
    let mut to_clear = match local_config_keys(dir) {
        Ok(listing) => keys(listing),
        // Config that can't even be read can't be cleared, and saying the branch
        // went cleanly would be a claim about something never looked at — but
        // nor is any key known to have survived, so this is neither.
        Err(e) => return BranchDeleteOutcome::DeletedConfigUnverified(e.to_string()),
    };
    to_clear.dedup();
    for key in &to_clear {
        let _ = run_in(dir, &["config", "--local", "--unset-all", key]);
    }
    let left = match local_config_keys(dir) {
        Ok(listing) => keys(listing),
        Err(e) => return BranchDeleteOutcome::DeletedConfigUnverified(e.to_string()),
    };
    if left.is_empty() {
        return BranchDeleteOutcome::Deleted;
    }
    BranchDeleteOutcome::DeletedLeavingConfig(left.join(", "))
}

fn local_config_keys(dir: Option<&Path>) -> AppResult<String> {
    run_in(dir, &["config", "--local", "--list", "--name-only", "-z"])
}

/// The branch and field of a `branch.<name>.<field>` config key, or `None` for
/// any other key. Git splits a config name at its *first* and *last* dot, so the
/// branch in the middle keeps whatever dots it has: `branch.release/1.2.remote`
/// belongs to `release/1.2` and not to `release/1`, and matching on a prefix
/// would have one branch's deletion clear the other's upstream.
fn branch_config_key(key: &str) -> Option<(&str, &str)> {
    let (branch, field) = key.strip_prefix("branch.")?.rsplit_once('.')?;
    (!branch.is_empty()).then_some((branch, field))
}

/// Delete a branch with `git branch -D`, discarding unmerged commits. Only for
/// branches whose risk was shown to the user first — see [`unmerged_branches`] —
/// or for an explicit `--force`. A branch licensed by *proof* instead goes
/// through [`delete_branch_at`], which is pinned to what was proven.
///
/// `dir` must be the worktree whose HEAD the risk was judged from, so that the
/// markers shown and the deletion performed agree about what is merged.
pub fn force_delete_branch(dir: Option<&Path>, branch: &str) -> AppResult<BranchDeleteOutcome> {
    let output = git_cmd(dir)
        .args(["branch", "-D", "--quiet", "--", branch])
        .output()?;
    if output.status.success() {
        return Ok(BranchDeleteOutcome::Deleted);
    }
    Ok(BranchDeleteOutcome::Failed(
        String::from_utf8_lossy(&output.stderr).trim().to_string(),
    ))
}

/// What became of a branch. The three `Deleted*` cases all mean the branch went
/// — they differ in what happened *after* that, and are kept apart because a
/// line reading "could not delete" over a branch that was in fact deleted tells
/// the user the opposite of the repository's state.
#[derive(Debug, Clone)]
pub enum BranchDeleteOutcome {
    Deleted,
    /// Deleted, but whether its config went with it could not be established —
    /// git's reason, since no key was ever read to name.
    DeletedConfigUnverified(String),
    /// Deleted, but config of its own outlived it — the keys, so the user can
    /// clear what `perch` couldn't.
    DeletedLeavingConfig(String),
    /// Deleted at `tip`, and confirmed gone after putting it back failed. The
    /// one outcome describing a repository that needs repair — `holder` says
    /// whether a worktree was actually seen holding the branch, since the
    /// restore is attempted where that question is what failed too.
    DeletedNotRestored {
        tip: String,
        detail: String,
        holder: Holder,
    },
    /// Deleted at `tip`, and whether it is there now could not be established:
    /// putting it back failed, and so did reading it afterwards. Distinct from
    /// [`Self::DeletedNotRestored`] because nothing may be recommended over a
    /// ref nobody could look at — `holder` survives all the same, being a fact
    /// established before any of that went wrong.
    DeletedStateUnknown {
        tip: String,
        detail: String,
        holder: Holder,
    },
    /// Deleted at `tip`, and standing again at `now` by another hand: the
    /// restore was refused because there was nothing left to restore into.
    /// Nothing to repair — the branch of that name is simply no longer the one
    /// that was proven.
    DeletedThenRecreated {
        tip: String,
        now: String,
    },
    /// Kept because it has commits not merged into its upstream or HEAD.
    NotMerged,
    Failed(String),
}

/// What became of a selected upstream deletion. The lease-specific outcome is
/// distinct from a server refusal because retrying the latter unchanged may make
/// sense, while a moved ref must be inspected before anything tries again.
#[derive(Debug, Clone, Eq, PartialEq)]
pub enum RemoteBranchDeleteOutcome {
    Deleted,
    AlreadyAbsent,
    Moved { expected: String, now: String },
    Failed(String),
}

/// Deletes `upstream` only while the server still has the tip shown to the user.
/// A failed push is followed by one live read so a lease refusal and an already
/// completed deletion are not reported as a generic transport failure.
pub fn delete_remote_branch(upstream: &RemoteBranch) -> AppResult<RemoteBranchDeleteOutcome> {
    let refname = format!("refs/heads/{}", upstream.branch);
    let lease = format!("--force-with-lease={refname}:{}", upstream.tip);
    let delete = format!(":{refname}");
    let output = git_cmd(None)
        .args(["push", "--quiet", &lease, "--", &upstream.remote, &delete])
        .output()?;
    if output.status.success() {
        return Ok(RemoteBranchDeleteOutcome::Deleted);
    }

    let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
    let Ok(mut server) = server_tips(None, &upstream.remote, &[&refname]) else {
        return Ok(RemoteBranchDeleteOutcome::Failed(detail));
    };
    Ok(match server.remove(&refname) {
        None => RemoteBranchDeleteOutcome::AlreadyAbsent,
        Some(now) if now != upstream.tip => RemoteBranchDeleteOutcome::Moved {
            expected: upstream.tip.clone(),
            now,
        },
        Some(_) => RemoteBranchDeleteOutcome::Failed(detail),
    })
}

/// Whether a worktree was seen holding a branch, or only failed to be ruled out.
/// The two read alike in what they cause — the branch goes back either way — and
/// differently in what may be said about them.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Holder {
    Seen,
    Unknown,
}

/// Delete `branch` only if git considers it fully merged (`git branch -d`).
/// Unlike [`force_delete_branch`] this never force-deletes, so unmerged work is
/// preserved rather than silently discarded.
///
/// `-d` judges merged-ness against the HEAD it runs under, so `dir` must be the
/// worktree the caller measured risk from — see [`unmerged_branches`].
pub fn delete_branch_if_merged(dir: Option<&Path>, branch: &str) -> AppResult<BranchDeleteOutcome> {
    let output = git_cmd(dir)
        .args(["branch", "-d", "--quiet", "--", branch])
        .output()?;
    if output.status.success() {
        return Ok(BranchDeleteOutcome::Deleted);
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if stderr.contains("not fully merged") {
        return Ok(BranchDeleteOutcome::NotMerged);
    }
    Ok(BranchDeleteOutcome::Failed(stderr.trim().to_string()))
}

fn rev_parse(dir: Option<&Path>, refname: &str) -> AppResult<String> {
    let output = run_in(dir, &["rev-parse", refname])?;
    Ok(output.trim().to_string())
}

/// Git's `local_repo_env`, less the config it passes on to a submodule and
/// the `GIT_CONFIG` [`git_cmd`] always clears.
const REPOSITORY_VARIABLES: [&str; 12] = [
    "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    "GIT_COMMON_DIR",
    "GIT_DIR",
    "GIT_GRAFT_FILE",
    "GIT_IMPLICIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_NO_REPLACE_OBJECTS",
    "GIT_OBJECT_DIRECTORY",
    "GIT_PREFIX",
    "GIT_REPLACE_REF_BASE",
    "GIT_SHALLOW_FILE",
    "GIT_WORK_TREE",
];

/// The [`REPOSITORY_VARIABLES`] git resolves from the cwd, not the work-tree top.
const CWD_RELATIVE_VARIABLES: [&str; 2] = ["GIT_DIR", "GIT_WORK_TREE"];

/// Where the inherited [`REPOSITORY_VARIABLES`] lead from the directory perch
/// runs in, after any `-C`, as git resolves them.
static INHERITED_REPOSITORY: OnceLock<InheritedRepository> = OnceLock::new();

struct InheritedRepository {
    /// The [`CWD_RELATIVE_VARIABLES`] inherited, made absolute.
    overrides: Vec<(&'static str, OsString)>,
    /// The inherited repository's git dir and toplevel, canonicalised.
    roots: Vec<PathBuf>,
}

/// Records [`INHERITED_REPOSITORY`] once `-C` has been applied and before
/// anything else moves the cwd.
pub fn record_inherited_repository() {
    if !REPOSITORY_VARIABLES
        .iter()
        .any(|name| std::env::var_os(name).is_some())
    {
        return;
    }
    let Ok(cwd) = std::env::current_dir() else {
        return;
    };
    // Without a work tree, `--show-toplevel` fails after the git dir is printed.
    let Ok(output) = git_cmd(None)
        .args(["rev-parse", "--absolute-git-dir", "--show-toplevel"])
        .output()
    else {
        return;
    };
    let roots = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(|line| Path::new(line).canonicalize().ok())
        .collect();
    let overrides = CWD_RELATIVE_VARIABLES
        .into_iter()
        .filter_map(|name| {
            let value = std::env::var_os(name).filter(|value| !value.is_empty())?;
            Some((name, cwd.join(value).into_os_string()))
        })
        .collect();
    let _ = INHERITED_REPOSITORY.set(InheritedRepository { overrides, roots });
}

fn inherited_repository(dir: &Path) -> Option<&'static InheritedRepository> {
    INHERITED_REPOSITORY.get().filter(|inherited| {
        dir.canonicalize()
            .is_ok_and(|canonical| inherited.roots.contains(&canonical))
    })
}

/// A `git` command rooted in `dir`, clearing inherited repository variables unless they lead there.
/// `GIT_CONFIG` always goes: only `git config` reads it (ADR 0016).
pub(crate) fn git_cmd(dir: Option<&Path>) -> Command {
    let mut cmd = Command::new("git");
    cmd.env_remove("GIT_CONFIG");
    let Some(dir) = dir else {
        return cmd;
    };
    cmd.arg("-C").arg(dir);
    let preview = PREVIEW_DIR
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .as_ref()
        .filter(|preview| preview.dir.path() == dir)
        .map(|preview| preview.inherit_history);
    if preview.is_some() {
        // The preview already has the includes resolved for the original checkout.
        cmd.env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1");
    }
    if let Some(inherited) = inherited_repository(dir) {
        cmd.envs(
            inherited
                .overrides
                .iter()
                .map(|(name, value)| (name, value)),
        );
        return cmd;
    }
    for name in REPOSITORY_VARIABLES {
        if preview == Some(true)
            && matches!(name, "GIT_NO_REPLACE_OBJECTS" | "GIT_REPLACE_REF_BASE")
        {
            continue;
        }
        cmd.env_remove(name);
    }
    cmd
}

fn run(args: &[&str]) -> AppResult<String> {
    run_in(None, args)
}

/// Runs a git command that reads its input on stdin, which is how the plumbing
/// that takes a diff — `patch-id` — is driven. The input is written from memory
/// rather than piped from another process, so a git that exits early can't wedge
/// this on a full pipe.
fn run_with_stdin(dir: Option<&Path>, args: &[&str], input: &[u8]) -> AppResult<String> {
    use std::io::Write;

    let mut child = git_cmd(dir)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // Dropping the handle closes stdin, which is what tells git the diff ended.
    if let Some(mut stdin) = child.stdin.take() {
        stdin.write_all(input)?;
    }
    let output = child.wait_with_output()?;
    if !output.status.success() {
        return Err(Error::Git {
            command: args.first().copied().unwrap_or("<unknown>").to_string(),
            message: String::from_utf8_lossy(&output.stderr).trim().to_string(),
        });
    }
    Ok(String::from_utf8_lossy_owned(output.stdout))
}

fn run_in(dir: Option<&Path>, args: &[&str]) -> AppResult<String> {
    let output = git_cmd(dir).args(args).output()?;
    output_text(args.first().copied().unwrap_or("<unknown>"), output)
}

fn output_text(command: &str, output: Output) -> AppResult<String> {
    checked_stdout(command, output).map(String::from_utf8_lossy_owned)
}

fn checked_stdout(command: &str, output: Output) -> AppResult<Vec<u8>> {
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        return Err(Error::Git {
            command: command.to_string(),
            message: stderr.trim().to_string(),
        });
    }
    Ok(output.stdout)
}

#[cfg(test)]
mod tests {
    use super::{
        Anchor, Ground, RECURSION_KEYS, StaleBranch, Unmerged, branch_refs, is_lost_ref_lock_error,
        names_one_repository, parse_track, recursion_switched_off, stale_from, stays_inside,
        unmerged_from,
    };
    use std::collections::{HashMap, HashSet};

    #[test]
    fn only_a_ref_that_moved_under_the_fetch_is_a_lost_lock() {
        for (stderr, lost) in [
            (
                "error: cannot lock ref 'refs/remotes/origin/main': is at 674caa9 but expected \
                 0e5d0b6",
                true,
            ),
            (
                "error: cannot lock ref 'refs/remotes/origin/main': Unable to create \
                 '.git/refs/remotes/origin/main.lock': File exists.",
                false,
            ),
            (
                "fatal: '/nonexistent/nowhere' does not appear to be a git repository",
                false,
            ),
        ] {
            assert_eq!(is_lost_ref_lock_error(stderr), lost, "{stderr}");
        }
    }

    /// Git reads both keys into one setting, so a later `submodule.recurse`
    /// overrides an earlier `fetch.recurseSubmodules`, and the reverse.
    #[test]
    fn the_last_recursion_setting_decides() {
        for (entries, off) in [
            (&["core.bare\nfalse"][..], false),
            (
                &[
                    "fetch.recursesubmodules\non-demand",
                    "submodule.recurse\nfalse",
                ],
                true,
            ),
            (
                &["fetch.recursesubmodules\ntrue", "submodule.recurse\nfalse"],
                true,
            ),
            (
                &[
                    "submodule.recurse\nfalse",
                    "fetch.recursesubmodules\non-demand",
                    "core.bare\nfalse",
                ],
                false,
            ),
            (&["submodule.recurse\nNo"], true),
            (&["submodule.recurse"], false),
        ] {
            let entries: Vec<String> = entries.iter().map(ToString::to_string).collect();
            assert_eq!(
                recursion_switched_off(&entries, &RECURSION_KEYS),
                off,
                "{entries:?}"
            );
        }
    }

    #[test]
    fn a_submodule_name_or_path_must_stay_inside() {
        for (relative, inside) in [
            ("", false),
            ("..", false),
            ("../../victim/.git", false),
            ("/abs", false),
            ("libs/..\\x", false),
            ("libs/sub", true),
            ("sub", true),
            ("sub..name", true),
        ] {
            assert_eq!(stays_inside(relative), inside, "{relative}");
        }
    }

    /// One `for-each-ref` line per row: name, tip, upstream branch, track.
    fn head_refs(rows: &[(&str, &str, &str, &str)]) -> String {
        rows.iter()
            .map(|(name, tip, upstream, track)| format!("{name}\t{tip}\t{upstream}\t{track}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    /// Run the `-d` mirror. Tips play no part in it, so rows name only the
    /// branch, its upstream, and its track summary.
    fn unmerged(merged: &str, rows: &[(&str, &str, &str)]) -> HashMap<String, Unmerged> {
        let rows: Vec<_> = rows
            .iter()
            .map(|(name, upstream, track)| (*name, "tip", *upstream, *track))
            .collect();
        let refs_output = head_refs(&rows);
        unmerged_from(merged, &branch_refs(&refs_output), &HashMap::new()).unmerged
    }

    #[test]
    fn unmerged_follows_what_git_branch_d_would_refuse() {
        for (merged, (name, upstream, track), want) in [
            // `-d` accepts merged-into-HEAD *or* merged-into-upstream, but they
            // are alternatives: where an upstream exists it alone decides.
            (
                "main\nfeature",
                ("feature", "refs/heads/feature", "ahead 2"),
                Some(Unmerged::Ahead(2)),
            ),
            ("main", ("feature", "refs/heads/feature", ""), None),
            // HEAD decides only where no upstream was set.
            ("main\nscratch", ("scratch", "", ""), None),
            (
                "main",
                ("feature", "refs/heads/feature", "ahead 3, behind 1"),
                Some(Unmerged::Ahead(3)),
            ),
            // No upstream means nothing to be ahead of, yet `-d` still refuses.
            ("main", ("scratch", "", ""), Some(Unmerged::NoUpstream)),
            // A `[gone]` upstream reports no ahead count, which must not be
            // read as "zero ahead, therefore merged".
            (
                "main",
                ("orphan", "refs/heads/orphan", "gone"),
                Some(Unmerged::NoUpstream),
            ),
        ] {
            let got = unmerged(merged, &[(name, upstream, track)]);
            assert_eq!(got.get(name), want.as_ref(), "{name} {track:?}");
        }
    }

    /// Run the rule against an anchor named `main`, keeping only the names —
    /// which clause fired is [`grounds`]' concern. Its own branch is left out of
    /// `merged` throughout: [`stale_branches`] filters it as kept, so it isn't
    /// this half's concern.
    fn stale(refs_output: &str, merged: &str, anchor_tip: &str) -> Vec<String> {
        let mut got: Vec<String> = grounds(refs_output, merged, anchor_tip)
            .into_iter()
            .map(|b| b.name)
            .collect();
        got.sort();
        got
    }

    /// As [`stale`], but keeping the ground each branch is stale on.
    fn grounds(refs_output: &str, merged: &str, anchor_tip: &str) -> Vec<StaleBranch> {
        let refs = branch_refs(refs_output);
        let anchor = Anchor {
            branch: "main",
            tip: anchor_tip,
        };
        let mut got = stale_from(&refs, &HashSet::new(), merged, Some(&anchor));
        got.sort_by(|a, b| a.name.cmp(&b.name));
        got
    }

    /// Each fact that qualifies a branch is carried to the row independently.
    #[test]
    fn each_staleness_fact_reports_its_own_ground() {
        let refs_output = head_refs(&[
            ("main", "aaa", "refs/heads/main", ""),
            ("abandoned", "bbb", "refs/heads/abandoned", "gone"),
            ("ahead", "ccc", "refs/heads/main", "ahead 1"),
            ("untracked", "ddd", "", ""),
        ]);
        let got = grounds(&refs_output, "ahead\nuntracked", "aaa");
        assert_eq!(
            got,
            vec![
                StaleBranch {
                    ground: Ground::Gone,
                    name: "abandoned".to_string(),
                },
                StaleBranch {
                    ground: Ground::TracksAnchorAhead,
                    name: "ahead".to_string(),
                },
                StaleBranch {
                    ground: Ground::UntrackedTipInAnchor,
                    name: "untracked".to_string(),
                },
            ]
        );
    }

    /// A branch whose upstream is gone is never tested against the anchor, so
    /// it cannot appear twice or under the wrong ground — even when the
    /// anchor's `--merged` list names it.
    #[test]
    fn a_gone_branch_listed_as_merged_is_reported_once_as_gone() {
        let refs_output = head_refs(&[
            ("main", "aaa", "refs/heads/main", ""),
            ("abandoned", "bbb", "refs/heads/abandoned", "gone"),
        ]);
        let got = grounds(&refs_output, "abandoned", "aaa");
        assert_eq!(
            got,
            vec![StaleBranch {
                ground: Ground::Gone,
                name: "abandoned".to_string(),
            }]
        );
    }

    /// The reported bug: a branch cut from the anchor and never committed to
    /// tracks the *anchor's* counterpart, not its own, so it is not stale —
    /// whether or not the anchor has since moved past it.
    #[test]
    fn branch_cut_from_the_anchor_is_not_stale() {
        let refs_output = head_refs(&[
            ("main", "aaa", "refs/heads/main", ""),
            ("feature", "bbb", "refs/heads/main", "behind 1"),
        ]);
        let got = stale(&refs_output, "feature", "aaa");
        assert!(
            got.is_empty(),
            "a freshly cut branch is not stale, got: {got:?}"
        );
    }

    /// A `wt` branch tracks the anchor's counterpart, so being ahead of it is
    /// what marks the commits as its own — and being in `--merged` is where
    /// they went. These refs carry both readings at once, which is the point:
    /// a branch the anchor fast-forwarded over, and — accepted misfire 2 of
    /// ADR 0002 — an empty branch cut from an anchor that was already ahead,
    /// inheriting a count it never earned. Nothing distinguishes them, so the
    /// rule offers both.
    #[test]
    fn branch_ahead_of_the_anchors_counterpart_is_stale_once_merged() {
        let refs_output = head_refs(&[
            ("main", "bbb", "refs/heads/main", "ahead 1"),
            ("feature", "bbb", "refs/heads/main", "ahead 1"),
        ]);
        let got = stale(&refs_output, "feature", "bbb");
        assert_eq!(got, vec!["feature".to_string()]);
    }

    /// A branch that published its own counterpart is never judged by its tip:
    /// one whose commits the anchor fast-forwarded over is identical to one
    /// pushed without any. Offering it would delete branches nobody finished.
    #[test]
    fn published_branch_sharing_the_anchors_tip_is_not_stale() {
        let refs_output = head_refs(&[
            ("main", "bbb", "refs/heads/main", ""),
            ("feature", "bbb", "refs/heads/feature", ""),
        ]);
        let got = stale(&refs_output, "feature", "bbb");
        assert!(
            got.is_empty(),
            "an empty published branch must not be offered, got: {got:?}"
        );
    }

    /// Tracks nothing and the anchor has moved past it: merged locally, then
    /// left behind.
    #[test]
    fn untracked_branch_behind_the_anchor_is_stale() {
        let refs_output = head_refs(&[
            ("main", "ccc", "refs/heads/main", ""),
            ("scratch", "bbb", "", ""),
        ]);
        let got = stale(&refs_output, "scratch", "ccc");
        assert_eq!(got, vec!["scratch".to_string()]);
    }

    /// A branch published under its own name is left alone however its commits
    /// sit relative to the anchor: whatever the shape, an empty branch pushed at
    /// a merged topic's tip presents the same one.
    #[test]
    fn published_branch_is_not_stale() {
        let refs_output = head_refs(&[
            ("main", "ccc", "refs/heads/main", ""),
            ("feature", "bbb", "refs/heads/feature", ""),
        ]);
        let got = stale(&refs_output, "feature", "ccc");
        assert!(
            got.is_empty(),
            "a live upstream of its own settles nothing, got: {got:?}"
        );
    }

    /// The anchor having moved past it says nothing about a `wt` branch — an
    /// empty one cut from a merged topic sits behind the anchor exactly as one
    /// whose work the anchor absorbed does. Only the ahead count separates them.
    #[test]
    fn anchor_tracking_branch_behind_the_anchor_is_not_stale() {
        let refs_output = head_refs(&[
            ("main", "ccc", "refs/heads/main", ""),
            ("feature", "bbb", "refs/heads/main", ""),
        ]);
        let got = stale(&refs_output, "feature", "ccc");
        assert!(
            got.is_empty(),
            "a zero ahead count settles nothing, got: {got:?}"
        );
    }

    /// A deleted upstream speaks for itself, without appearing in `--merged`.
    #[test]
    fn gone_upstream_is_stale_without_being_merged() {
        let refs_output = head_refs(&[
            ("main", "aaa", "refs/heads/main", ""),
            ("merged-work", "bbb", "", ""),
            ("abandoned", "ccc", "refs/heads/abandoned", "gone"),
        ]);
        let got = stale(&refs_output, "", "aaa");
        assert_eq!(
            got,
            vec!["abandoned".to_string()],
            "a deleted upstream needs no merged listing"
        );
    }

    /// An upstream git cannot see is told apart from none at all, though `-d`
    /// refuses both alike.
    #[test]
    fn an_unfetched_upstream_is_unmerged_as_unfetched() {
        use super::{UnfetchedUpstream, unfetched_upstreams};
        let refs_output = head_refs(&[("pushed", "tip", "", ""), ("scratch", "tip", "", "")]);
        let refs = branch_refs(&refs_output);
        let config = "branch.pushed.remote\norigin\0branch.pushed.merge\nrefs/heads/pushed\0";
        let got = unmerged_from("main", &refs, &unfetched_upstreams(&refs, config));
        assert_eq!(got.unmerged.get("pushed"), Some(&Unmerged::Unfetched));
        assert_eq!(got.unmerged.get("scratch"), Some(&Unmerged::NoUpstream));
        assert_eq!(
            got.unfetched.get("pushed"),
            Some(&UnfetchedUpstream {
                branch_tip: "tip".to_string(),
                merge: "refs/heads/pushed".to_string(),
                remote: "origin".to_string(),
            })
        );
    }

    /// Only an upstream git resolves to nothing is unfetched: one it sees, even
    /// `[gone]`, and one tracking the repo itself have no server copy to ask.
    /// Of several values, git takes the last `remote` and the first `merge`.
    #[test]
    fn only_a_remote_upstream_git_cannot_see_is_unfetched() {
        use super::{UnfetchedUpstream, unfetched_upstreams};
        let refs_output = head_refs(&[
            ("fetched", "tip", "refs/heads/fetched", ""),
            ("gone", "tip", "refs/heads/gone", "gone"),
            ("local", "tip", "", ""),
            ("release/1.2", "tip", "", ""),
        ]);
        let refs = branch_refs(&refs_output);
        let config = [
            "branch.fetched.remote\norigin",
            "branch.fetched.merge\nrefs/heads/fetched",
            "branch.gone.remote\norigin",
            "branch.gone.merge\nrefs/heads/gone",
            "branch.local.remote\n.",
            "branch.local.merge\nrefs/heads/main",
            "branch.release/1.2.remote\nold",
            "branch.release/1.2.remote\nupstream",
            "branch.release/1.2.merge\nrefs/heads/release/1.2",
            "branch.release/1.2.merge\nrefs/heads/other",
        ]
        .join("\0");
        let got = unfetched_upstreams(&refs, &config);
        assert_eq!(
            got,
            HashMap::from([(
                "release/1.2",
                UnfetchedUpstream {
                    branch_tip: "tip".to_string(),
                    merge: "refs/heads/release/1.2".to_string(),
                    remote: "upstream".to_string(),
                },
            )])
        );
    }

    /// Git splits a config name at its first and last dot, so a branch whose
    /// name contains one owns the whole middle — and a branch whose name is a
    /// prefix of another's owns none of it.
    #[test]
    fn a_config_key_belongs_to_the_branch_between_the_outer_dots() {
        use super::branch_config_key;
        assert_eq!(
            branch_config_key("branch.feature.remote"),
            Some(("feature", "remote"))
        );
        assert_eq!(
            branch_config_key("branch.release/1.2.remote"),
            Some(("release/1.2", "remote"))
        );
        assert_eq!(
            branch_config_key("branch.topic]x.merge"),
            Some(("topic]x", "merge"))
        );
        assert_eq!(branch_config_key("remote.origin.url"), None);
        assert_eq!(branch_config_key("branch.autosetupmerge"), None);
    }

    #[test]
    fn an_empty_url_clears_the_ones_before_it() {
        use super::configured_url;
        assert_eq!(configured_url("a\nb\n"), Some("a"));
        assert_eq!(configured_url("a\n\nb\nc\n"), Some("b"));
        assert_eq!(configured_url("a\n\n"), None);
    }

    #[test]
    fn parse_track_reads_gits_ahead_and_behind_counts() {
        for (track, counts) in [
            ("ahead 3, behind 1", (3, 1)),
            ("behind 2", (0, 2)),
            ("", (0, 0)),
            ("gone", (0, 0)),
        ] {
            assert_eq!(parse_track(track), counts, "{track:?}");
        }
    }

    #[test]
    fn a_url_names_one_repository_unless_git_resolves_it_where_it_runs() {
        for (url, names_one) in [
            ("/srv/repo.git", true),
            ("ssh://example.com/repo.git", true),
            ("git@example.com:repo.git", true),
            ("../origin.git", false),
            ("ext::git %s ../origin.git", false),
            ("relative://../origin.git", false),
        ] {
            assert_eq!(names_one_repository(url), names_one, "{url}");
        }
    }
}
