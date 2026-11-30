// Copyright © 2026 Michael Shields
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

#[cfg(not(unix))]
compile_error!("freshl targets POSIX file metadata and only builds on Unix.");

use std::collections::{HashMap, VecDeque};
use std::ffi::OsString;
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::SystemTime;

/// `(dev, ino)` — uniquely identifies a filesystem object across mounts.
/// Used by `list_recursive` to break self-referential cycles formed by
/// directory symlinks pointing back into their own ancestor chain.
type Inode = (u64, u64);

pub mod args;
pub mod case;
pub mod collect;
pub mod entry;
pub mod error;
pub mod format;
pub mod git;
pub mod owner;
pub mod sort;

use args::{Action, ListOptions, parse};
use case::{DetectorCache, ProbeDetector};
use entry::{Entry, EntryKind};
use error::Error;
use format::palette::Palette;
use format::{Row, build_row, compute_widths, render_row};
use git::{PorcelainCode, Snapshot, SnapshotCache};
use owner::{OwnerCache, SystemDirectory};

struct Caches {
    owners: OwnerCache<SystemDirectory>,
    sensitivity: DetectorCache<ProbeDetector>,
    snapshots: SnapshotCache,
    palette: Palette,
    dim: anstyle::Style,
    /// Captured once per invocation so every row's mtime is dimmed against the
    /// same reference point — no skew if a long listing crosses a minute/hour
    /// boundary mid-render.
    now: SystemTime,
    /// Process umask captured at startup, used to decide which file/dir
    /// permissions are "boring" and should be dimmed.
    umask: u32,
}

impl Caches {
    fn new() -> Self {
        Self {
            owners: OwnerCache::new(SystemDirectory),
            sensitivity: DetectorCache::new(ProbeDetector),
            snapshots: SnapshotCache::new(),
            palette: Palette::from_env(),
            dim: format::dim_style::from_env(),
            now: SystemTime::now(),
            umask: read_umask(),
        }
    }
}

/// POSIX `umask(2)` only has a set-and-return form, so read the current value
/// by setting it to a known mask and immediately restoring. Safe for freshl
/// because this runs once at startup before any thread is spawned that could
/// race a concurrent `open(2)`.
#[cfg_attr(
    target_os = "linux",
    expect(
        clippy::useless_conversion,
        reason = "`RawMode` is u32 on Linux but u16 on macOS/BSD; `.into()` widens uniformly across platforms"
    )
)]
fn read_umask() -> u32 {
    use rustix::fs::Mode;
    use rustix::process::umask;
    let prev = umask(Mode::from_bits_truncate(0o022));
    let _ = umask(prev);
    prev.bits().into()
}

pub fn run<I>(raw: I, stdout: &mut dyn Write, stderr: &mut dyn Write) -> ExitCode
where
    I: IntoIterator<Item = OsString>,
{
    match dispatch(raw, stdout, stderr) {
        Ok(code) => code,
        Err(err) => {
            let _ = writeln!(stderr, "{err}");
            err.exit_code()
        }
    }
}

fn dispatch<I>(raw: I, stdout: &mut dyn Write, stderr: &mut dyn Write) -> Result<ExitCode, Error>
where
    I: IntoIterator<Item = OsString>,
{
    let action = parse(raw).map_err(|e| Error::Usage(e.message))?;
    match action {
        Action::Help => write_stdout(stdout, args::HELP.as_bytes()).map(|()| ExitCode::SUCCESS),
        Action::Version => write_stdout(stdout, format!("{}\n", args::VERSION).as_bytes())
            .map(|()| ExitCode::SUCCESS),
        Action::List { paths, options } => list(stdout, stderr, &paths, options),
    }
}

fn write_stdout(stdout: &mut dyn Write, bytes: &[u8]) -> Result<(), Error> {
    stdout.write_all(bytes).map_err(stdout_io)
}

fn list(
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    paths: &[PathBuf],
    options: ListOptions,
) -> Result<ExitCode, Error> {
    let fallback = [PathBuf::from(".")];
    let targets: &[PathBuf] = if paths.is_empty() { &fallback } else { paths };
    // Under -R every directory gets a label so each block is identifiable in
    // the depth-first stream; otherwise only multi-target listings label.
    let label_dirs = options.recursive || targets.len() > 1;
    let mut had_error = false;
    let mut caches = Caches::new();

    // Split into a batch of files and a list of directories. Files render
    // together so column widths span all file arguments (matching `ls -l
    // file1 file2 …`); each directory then renders as its own block with
    // its own widths. With -d, directories are not expanded — they all go
    // into the files batch so they render as plain rows alongside any file
    // arguments.
    let mut files: Vec<Entry> = Vec::new();
    let mut dirs: Vec<Entry> = Vec::new();
    for target in targets {
        match collect::entry_for_path(target) {
            Ok(mut entry) => {
                // Display the user-supplied path so a `freshl /etc/passwd`
                // row reads `… /etc/passwd`, not just `passwd`, and so the
                // dir labels under -R / multi-target match what was typed.
                entry.name = target.as_os_str().to_os_string();
                if entry.kind == EntryKind::Directory && !options.directory {
                    dirs.push(entry);
                } else {
                    files.push(entry);
                }
            }
            Err(source) => {
                let _ = writeln!(
                    stderr,
                    "{}",
                    Error::Io {
                        path: target.clone(),
                        source,
                    }
                );
                had_error = true;
            }
        }
    }
    // Apply the requested sort key to top-level CLI args within each split.
    // No filesystem to probe for top-level args (they can span filesystems);
    // Sensitive is the natural default and only matters for the natural-name
    // tie-breaker.
    sort::sort_with(
        &mut files,
        case::Sensitivity::Sensitive,
        options.sort_key,
        options.reverse,
    );
    sort::sort_with(
        &mut dirs,
        case::Sensitivity::Sensitive,
        options.sort_key,
        options.reverse,
    );

    let mut have_output = !files.is_empty();
    if have_output {
        render_files(stdout, &files, &mut caches)?;
    }
    for dir_entry in &dirs {
        if have_output {
            writeln!(stdout).map_err(stdout_io)?;
        }
        let target = &dir_entry.path;
        let result = if options.recursive {
            list_recursive(stdout, stderr, target, options, &mut caches)
        } else {
            list_directory(stdout, stderr, target, label_dirs, options, &mut caches)
        };
        match result {
            Ok(target_had_error) => {
                had_error |= target_had_error;
                have_output = true;
            }
            Err(e @ Error::StdoutIo(_)) => return Err(e),
            Err(e) => {
                let _ = writeln!(stderr, "{e}");
                had_error = true;
            }
        }
    }
    Ok(if had_error {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    })
}

fn list_directory(
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    target: &Path,
    show_label: bool,
    options: ListOptions,
    caches: &mut Caches,
) -> Result<bool, Error> {
    let listing = collect::collect_directory(target).map_err(|source| Error::Io {
        path: target.to_path_buf(),
        source,
    })?;
    if show_label {
        write_path_with_suffix(stdout, target, b":\n")?;
    }
    let mut entries = listing.entries;
    let sense = {
        let names: Vec<&std::ffi::OsStr> = entries.iter().map(|e| e.name.as_os_str()).collect();
        caches.sensitivity.sensitivity(target, &names)
    };
    sort::sort_with(&mut entries, sense, options.sort_key, options.reverse);
    let snapshot = caches.snapshots.for_target(target);
    let git_base = snapshot.and_then(|_| std::fs::canonicalize(target).ok());
    render_entries(
        stdout,
        &entries,
        &mut caches.owners,
        &caches.palette,
        snapshot,
        git_base.as_deref(),
        caches.now,
        caches.umask,
        caches.dim,
        listing.owner_uid,
    )?;
    Ok(report_listing_errors(stderr, &listing.errors))
}

fn report_listing_errors(stderr: &mut dyn Write, errors: &[(PathBuf, io::Error)]) -> bool {
    for (path, source) in errors {
        let _ = writeln!(
            stderr,
            "{}",
            Error::Io {
                path: path.clone(),
                source: io::Error::new(source.kind(), source.to_string()),
            }
        );
    }
    !errors.is_empty()
}

/// Walk `root` depth-first, rendering each directory as its own labeled
/// block. Subdirectory descent is gated on the unrestricted level: hidden
/// (dot-prefix) and gitignored directories are skipped by default and
/// progressively un-skipped at `-u` (gitignored) and `-uu` (hidden too).
///
/// Symlinks-to-directories are reclassified as `Directory` by
/// `entry_for_path` and descended into like real dirs. A per-path
/// ancestor-inode set keeps a symlink that resolves back into its own
/// ancestor chain from forming an infinite loop; non-ancestor revisits
/// (two siblings linking to the same target) are still listed, matching
/// `ls -LR`.
fn list_recursive(
    stdout: &mut dyn Write,
    stderr: &mut dyn Write,
    root: &Path,
    mut options: ListOptions,
    caches: &mut Caches,
) -> Result<bool, Error> {
    let mut stack: VecDeque<(PathBuf, Vec<Inode>)> = VecDeque::new();
    // Best-effort: a stat failure here would also fail `collect_directory`
    // below, where the error is already reported with full context.
    let root_ancestors = std::fs::metadata(root)
        .ok()
        .map(|m| vec![(m.dev(), m.ino())])
        .unwrap_or_default();
    stack.push_back((root.to_path_buf(), root_ancestors));
    let mut had_error = false;
    let mut first = true;
    while let Some((target, ancestors)) = stack.pop_front() {
        let listing = match collect::collect_directory(&target) {
            Ok(listing) => listing,
            Err(source) => {
                // If the root itself fails, surface the error to the caller
                // exactly like the non-recursive `list_directory` does — that
                // way the outer `list` loop can keep `have_output` correct
                // and not emit a blank-line separator for an empty block.
                if first {
                    return Err(Error::Io {
                        path: target,
                        source,
                    });
                }
                let _ = writeln!(
                    stderr,
                    "{}",
                    Error::Io {
                        path: target.clone(),
                        source,
                    }
                );
                had_error = true;
                continue;
            }
        };
        // Separator goes between *rendered* blocks; failed targets above
        // don't count, so we don't leave an orphan blank line behind them.
        if !first {
            writeln!(stdout).map_err(stdout_io)?;
        }
        write_path_with_suffix(stdout, &target, b":\n")?;
        let mut entries = listing.entries;
        let sense = {
            let names: Vec<&std::ffi::OsStr> = entries.iter().map(|e| e.name.as_os_str()).collect();
            caches.sensitivity.sensitivity(&target, &names)
        };
        sort::sort_with(&mut entries, sense, options.sort_key, options.reverse);
        let snapshot = caches.snapshots.for_target(&target);
        // Canonicalise the listed directory once: every entry shares it as a
        // parent, and a symlinked target (`freshl b/` where `b -> a`) must key
        // git status by the real path. Resolving here keeps each per-row git
        // lookup a lexical strip rather than a `canonicalize` syscall.
        let git_base = snapshot.and_then(|_| std::fs::canonicalize(&target).ok());
        if first
            && let Some(root_path) = git_base.as_deref()
            && snapshot.is_some_and(|s| s.is_ignored_with_kind(root_path, true))
        {
            options.unrestricted = options.unrestricted.max(1);
        }
        first = false;
        let mut to_push: Vec<(PathBuf, Vec<Inode>)> = Vec::new();
        for entry in &entries {
            if entry.kind != EntryKind::Directory {
                continue;
            }
            let git_path = entry_git_path(git_base.as_deref(), entry);
            if !should_descend(entry, &git_path, snapshot, options) {
                continue;
            }
            let key = (entry.dev, entry.ino);
            if ancestors.contains(&key) {
                continue;
            }
            let mut child_ancestors = ancestors.clone();
            child_ancestors.push(key);
            to_push.push((entry.path.clone(), child_ancestors));
        }
        render_entries(
            stdout,
            &entries,
            &mut caches.owners,
            &caches.palette,
            snapshot,
            git_base.as_deref(),
            caches.now,
            caches.umask,
            caches.dim,
            listing.owner_uid,
        )?;
        had_error |= report_listing_errors(stderr, &listing.errors);
        // Push in reverse so the first sorted subdir pops next: depth-first
        // in the order rendered, matching GNU `ls -R`.
        for child in to_push.into_iter().rev() {
            stack.push_front(child);
        }
    }
    Ok(had_error)
}

fn should_descend(
    entry: &Entry,
    git_path: &Path,
    snapshot: Option<&Snapshot>,
    options: ListOptions,
) -> bool {
    let is_hidden = entry.name.as_bytes().first() == Some(&b'.');
    if is_hidden && options.unrestricted < 2 {
        return false;
    }
    // Pass `is_real_dir(entry)`, not a hard `true` — a symlink-to-directory
    // (which `collect` reclassifies as kind=Directory) is a *file* from
    // git's perspective, so trailing-slash exclude rules like `vendor/`
    // must not match it.
    if options.unrestricted < 1
        && snapshot.is_some_and(|s| s.is_ignored_with_kind(git_path, is_real_dir(entry)))
    {
        return false;
    }
    true
}

/// `true` only for a real directory inode — symlinks-to-directories are
/// reclassified as `Directory` by `entry_for_path`, but git treats them as
/// files for ignore matching (see gitignore(5): "Symbolic links to
/// directories are not considered directories for the purpose of matching").
fn is_real_dir(entry: &Entry) -> bool {
    entry.kind == EntryKind::Directory && entry.follow_chain.is_empty()
}

#[expect(
    clippy::too_many_arguments,
    reason = "owners (mut) and palette/snapshot (shared) must stay split — snapshot is a live borrow of caches.snapshots held across this call — alongside per-block context (now, umask, dir owner)"
)]
fn render_entries(
    stdout: &mut dyn Write,
    entries: &[Entry],
    owners: &mut OwnerCache<SystemDirectory>,
    palette: &Palette,
    snapshot: Option<&Snapshot>,
    git_base: Option<&Path>,
    now: SystemTime,
    umask: u32,
    dim: anstyle::Style,
    dir_owner_uid: Option<u32>,
) -> Result<(), Error> {
    let mut rows: Vec<Row> = entries
        .iter()
        .map(|e| build_row(e, owners, palette, now, umask, dir_owner_uid, dim))
        .collect();
    for (row, entry) in rows.iter_mut().zip(entries.iter()) {
        let git_path = entry_git_path(git_base, entry);
        enrich_row(row, entry, &git_path, palette, snapshot, dim);
    }
    let git_width = if snapshot.is_some() {
        format::git_col::WIDTH
    } else {
        0
    };
    write_rows(stdout, &rows, git_width, dim)
}

fn render_files(
    stdout: &mut dyn Write,
    entries: &[Entry],
    caches: &mut Caches,
) -> Result<(), Error> {
    // Each file argument may live in a different repository (or none); look
    // up its snapshot one entry at a time so we don't hold multiple cache
    // borrows at once, then render everything with shared widths.
    let mut rows: Vec<Row> = Vec::with_capacity(entries.len());
    let mut any_git = false;
    let now = caches.now;
    let umask = caches.umask;
    let dim = caches.dim;
    // Each argument may sit in a different directory, so its owner is dimmed
    // against the owner of its containing directory. Cache by directory so a
    // glob of same-directory arguments costs one stat, not one per file.
    let mut dir_owners: HashMap<PathBuf, Option<u32>> = HashMap::new();
    for entry in entries {
        let dir_owner_uid = *dir_owners
            .entry(containing_dir(&entry.path))
            .or_insert_with_key(|dir| std::fs::metadata(dir).ok().map(|m| m.uid()));
        let mut row = build_row(
            entry,
            &mut caches.owners,
            &caches.palette,
            now,
            umask,
            dir_owner_uid,
            dim,
        );
        let snap = caches.snapshots.for_target(&entry.path);
        if snap.is_some() {
            any_git = true;
        }
        // Top-level args don't share a parent (each may live in a different
        // directory) and carry the user-typed path in `entry.path`, so resolve
        // each one directly — unlike directory contents, which key off a
        // once-canonicalised base via `entry_git_path`.
        let resolved = git_key(&entry.path);
        let git_path = resolved.as_deref().unwrap_or(entry.path.as_path());
        enrich_row(&mut row, entry, git_path, &caches.palette, snap, dim);
        rows.push(row);
    }
    let git_width = if any_git { format::git_col::WIDTH } else { 0 };
    write_rows(stdout, &rows, git_width, dim)
}

/// The directory that contains `path`, for owner-column dimming.
///
/// When the trailing component is a real name — a file or a named directory —
/// the container is the lexical parent, and a bare name (empty parent) lives in
/// the current directory. When it is `.`, `..`, `/`, or a trailing `.`/`..` —
/// which have no usable lexical parent — append `..` and let the kernel resolve
/// the real container when the path is stat'd. Lexical `Path::parent` would
/// wrongly yield `.` for `.` (so `.` would always match its own owner and dim)
/// or the path itself.
fn containing_dir(path: &Path) -> PathBuf {
    use std::path::Component;
    if let Some(Component::Normal(_)) = path.components().next_back() {
        match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        }
    } else {
        path.join("..")
    }
}

/// The path used to key an entry's git status. Listing follows a symlinked
/// directory for display (`freshl b/` where `b -> a` shows `b/file`), so the
/// git lookup must key descendants by the target path (`a/file`). `git_base`
/// is the listed directory canonicalised once; joining the leaf onto it
/// resolves a symlinked ancestor while leaving a leaf that is itself a symlink
/// to its own status. Without a base (no snapshot, or canonicalisation failed)
/// fall back to the literal path.
fn entry_git_path(git_base: Option<&Path>, entry: &Entry) -> PathBuf {
    git_base.map_or_else(|| entry.path.clone(), |base| base.join(&entry.name))
}

/// Resolve a top-level path argument to the form used for git-status keying.
/// A trailing slash dereferences the leaf (`freshl -d b/` reports a symlinked
/// directory's target status, like `ls -ld b/`); otherwise the parent is
/// canonicalised and the leaf re-attached, so a symlinked ancestor resolves to
/// its target while a leaf that is itself a symlink keeps its own status.
/// `None` when the path can't be resolved, leaving the caller the literal path.
fn git_key(path: &Path) -> Option<PathBuf> {
    if path.as_os_str().as_bytes().last() == Some(&b'/') {
        return std::fs::canonicalize(path).ok();
    }
    let (parent, name) = (path.parent()?, path.file_name()?);
    let base = if parent.as_os_str().is_empty() {
        Path::new(".")
    } else {
        parent
    };
    Some(std::fs::canonicalize(base).ok()?.join(name))
}

fn enrich_row(
    row: &mut Row,
    entry: &Entry,
    git_path: &Path,
    palette: &Palette,
    snapshot: Option<&Snapshot>,
    dim: anstyle::Style,
) {
    let code = snapshot.map(|s| s.display_code_for(git_path, is_real_dir(entry)));
    if let Some(c) = code {
        row.git = Some(format::git_col::render(c));
    }
    // `build_row` already rendered the name (including the broken-link arrow and
    // dimmed columns, which it derives from the entry's kind). Only the
    // git-derived "ignored" dimming is unknown until now, so re-render for that.
    if code == Some(PorcelainCode::IGNORED) {
        row.name = format::name::format_name(palette, entry, true, dim);
    }
}

fn write_rows(
    stdout: &mut dyn Write,
    rows: &[Row],
    git_width: usize,
    dim: anstyle::Style,
) -> Result<(), Error> {
    let widths = compute_widths(rows);
    for row in rows {
        let line = render_row(row, widths, git_width, dim);
        stdout.write_all(&line).map_err(stdout_io)?;
        stdout.write_all(b"\n").map_err(stdout_io)?;
    }
    Ok(())
}

// Write the path's raw OS bytes followed by `suffix`. Filenames on Unix are
// arbitrary byte sequences; using `Display` (which goes through
// `to_string_lossy`) would replace invalid UTF-8 with U+FFFD and break
// pipelines. TTY-aware quoting/escaping of control characters in names is a
// separate concern from byte-fidelity and is not part of this chunk.
fn write_path_with_suffix(stdout: &mut dyn Write, path: &Path, suffix: &[u8]) -> Result<(), Error> {
    stdout
        .write_all(path.as_os_str().as_bytes())
        .map_err(stdout_io)?;
    stdout.write_all(suffix).map_err(stdout_io)
}

const fn stdout_io(source: std::io::Error) -> Error {
    Error::StdoutIo(source)
}

#[cfg(test)]
mod tests {
    use super::run;
    use std::ffi::OsString;
    use std::fs;
    use std::io::{self, Write};
    use tempfile::tempdir;

    fn os(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    fn code_repr(code: std::process::ExitCode) -> String {
        format!("{code:?}")
    }

    /// Run `git -C <dir> <args>` against a throwaway repo, asserting success.
    ///
    /// `make coverage` (the lefthook pre-commit gate) runs these tests *inside a
    /// git hook*, where git exports `GIT_DIR` / `GIT_INDEX_FILE` / … pointing at
    /// the outer freshl repo. Inherited, they hijack the throwaway repo driven
    /// via `-C` — even `git init` then writes to the outer `.git`. Clear them so
    /// each invocation discovers its repo via `-C` alone, hook or no hook.
    fn run_git(dir: &std::path::Path, args: &[&str]) {
        let mut cmd = std::process::Command::new("git");
        cmd.arg("-C")
            .arg(dir)
            .args(args)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("HOME", dir);
        for var in [
            "GIT_DIR",
            "GIT_INDEX_FILE",
            "GIT_WORK_TREE",
            "GIT_COMMON_DIR",
            "GIT_PREFIX",
            "GIT_OBJECT_DIRECTORY",
            "GIT_NAMESPACE",
            "GIT_CEILING_DIRECTORIES",
            "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        ] {
            cmd.env_remove(var);
        }
        let status = cmd.status().unwrap();
        assert!(status.success(), "git {args:?} failed");
    }

    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("nope"))
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct FailOnNewline {
        seen: usize,
        fail_after: usize,
    }

    impl FailOnNewline {
        const fn new(fail_after: usize) -> Self {
            Self {
                seen: 0,
                fail_after,
            }
        }
    }

    impl Write for FailOnNewline {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            for b in buf {
                if *b == b'\n' {
                    self.seen += 1;
                    if self.seen > self.fail_after {
                        return Err(io::Error::other("nope"));
                    }
                }
            }
            Ok(buf.len())
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn failing_writer_flush_is_a_noop() {
        FailingWriter.flush().unwrap();
    }

    #[test]
    #[expect(
        clippy::unused_io_amount,
        reason = "exercises the Write impl's Ok/Err discrimination, not stream byte counts"
    )]
    fn fail_on_newline_writer_eventually_errors() {
        let mut w = FailOnNewline::new(1);
        w.write(b"first\n").unwrap();
        w.write(b"second\n").unwrap_err();
        w.flush().unwrap();
    }

    #[test]
    fn help_writes_to_stdout_and_returns_success() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(os(&["--help"]), &mut out, &mut err);
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::SUCCESS));
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("Usage: freshl"));
        assert_eq!(err, b"");
    }

    #[test]
    fn version_writes_to_stdout() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(os(&["--version"]), &mut out, &mut err);
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::SUCCESS));
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("{}\n", crate::args::VERSION)
        );
        assert_eq!(err, b"");
    }

    #[test]
    fn unknown_flag_writes_to_stderr_and_returns_two() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(os(&["--bogus"]), &mut out, &mut err);
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::from(2)));
        assert_eq!(out, b"");
    }

    #[test]
    fn listing_no_args_lists_current_directory() {
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(os(&[]), &mut out, &mut err);
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::SUCCESS));
    }

    #[test]
    fn listing_directory_arg_prints_rows() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("file"), b"hi").unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(os(&[dir.path().to_str().unwrap()]), &mut out, &mut err);
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::SUCCESS));
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("file"));
        // Match kind+mode bytes only; the row may include surrounding ANSI escapes.
        assert!(text.contains(" 644"));
    }

    #[test]
    fn listing_file_arg_prints_one_row_with_full_path() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("only");
        fs::write(&file, b"hi").unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(os(&[file.to_str().unwrap()]), &mut out, &mut err);
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::SUCCESS));
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.lines().count(), 1);
        assert!(text.contains(file.to_str().unwrap()));
    }

    #[test]
    fn listing_multiple_paths_emits_labels_and_separator() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        fs::write(a.join("inside"), b"x").unwrap();
        fs::write(b.join("other"), b"y").unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            os(&[a.to_str().unwrap(), b.to_str().unwrap()]),
            &mut out,
            &mut err,
        );
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::SUCCESS));
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains(':'));
        assert!(text.contains("inside"));
        assert!(text.contains("other"));
    }

    #[test]
    fn listing_nonexistent_path_returns_one() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("ghost");
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(os(&[missing.to_str().unwrap()]), &mut out, &mut err);
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::from(1)));
        let stderr_text = String::from_utf8(err).unwrap();
        assert!(stderr_text.contains("ghost"));
    }

    #[test]
    fn listing_unreadable_directory_returns_one() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let locked = dir.path().join("locked");
        fs::create_dir(&locked).unwrap();
        let mut perms = fs::metadata(&locked).unwrap().permissions();
        perms.set_mode(0o000);
        fs::set_permissions(&locked, perms).unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(os(&[locked.to_str().unwrap()]), &mut out, &mut err);

        let mut perms = fs::metadata(&locked).unwrap().permissions();
        perms.set_mode(0o755);
        fs::set_permissions(&locked, perms).unwrap();

        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::from(1)));
    }

    #[test]
    fn listing_reports_per_child_stat_failures_and_returns_one() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let inner = dir.path().join("inner");
        fs::create_dir(&inner).unwrap();
        fs::write(inner.join("a"), b"hi").unwrap();
        let mut p = fs::metadata(&inner).unwrap().permissions();
        p.set_mode(0o400);
        fs::set_permissions(&inner, p).unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(os(&[inner.to_str().unwrap()]), &mut out, &mut err);

        let mut p = fs::metadata(&inner).unwrap().permissions();
        p.set_mode(0o755);
        fs::set_permissions(&inner, p).unwrap();

        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::from(1)));
        let stderr_text = String::from_utf8(err).unwrap();
        assert!(stderr_text.contains('a'));
    }

    #[test]
    fn broken_symlink_renders_with_red_target_indicator() {
        let dir = tempdir().unwrap();
        let link = dir.path().join("dangling");
        std::os::unix::fs::symlink(dir.path().join("nope"), &link).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(os(&[dir.path().to_str().unwrap()]), &mut out, &mut err);
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::SUCCESS));
        // The target painted red embeds the AnsiColor::Red SGR sequence.
        assert!(out.windows(2).any(|w| w == b"31"));
    }

    #[test]
    fn relative_broken_symlink_resolves_relative_to_parent() {
        let dir = tempdir().unwrap();
        let link = dir.path().join("rellink");
        std::os::unix::fs::symlink("does-not-exist", &link).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(os(&[dir.path().to_str().unwrap()]), &mut out, &mut err);
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::SUCCESS));
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("rellink"));
        assert!(text.contains("does-not-exist"));
    }

    #[test]
    fn is_real_dir_distinguishes_directory_from_symlink_to_dir() {
        use super::is_real_dir;
        use crate::entry::{Entry, EntryKind};
        use std::ffi::OsString;
        use std::path::PathBuf;
        use std::time::SystemTime;
        let mut e = Entry {
            name: OsString::from("d"),
            path: PathBuf::from("d"),
            kind: EntryKind::Directory,
            mode: 0,
            nlink: 0,
            uid: 0,
            gid: 0,
            size: 0,
            rdev: 0,
            mtime: SystemTime::UNIX_EPOCH,
            dev: 0,
            ino: 0,
            follow_chain: Vec::new(),
        };
        // A real directory has no follow chain.
        assert!(is_real_dir(&e));
        // A symlink-to-directory is reclassified to `Directory` but carries a
        // follow chain; gitignore(5) matches it as a file, not a directory, so
        // it must not count as a "real" dir.
        e.follow_chain = vec![PathBuf::from("target")];
        assert!(!is_real_dir(&e));
    }

    #[test]
    fn git_key_resolves_symlinked_ancestor_and_trailing_slash() {
        use super::git_key;
        use std::path::{Path, PathBuf};
        let dir = tempdir().unwrap();
        let root = fs::canonicalize(dir.path()).unwrap();
        fs::create_dir(root.join("a")).unwrap();
        fs::write(root.join("a/file"), b"x").unwrap();
        std::os::unix::fs::symlink("a", root.join("b")).unwrap(); // b -> a

        // A symlinked ancestor resolves to the target path: `b/file` → `a/file`.
        assert_eq!(git_key(&root.join("b/file")).unwrap(), root.join("a/file"));
        // Without a trailing slash a leaf symlink keeps its own identity.
        assert_eq!(git_key(&root.join("b")).unwrap(), root.join("b"));
        // A trailing slash dereferences the leaf to its target directory.
        let b_slash = PathBuf::from(format!("{}/b/", root.to_str().unwrap()));
        assert_eq!(git_key(&b_slash).unwrap(), root.join("a"));
        // A bare name has an empty parent → resolved against the cwd.
        assert!(git_key(Path::new("solo")).unwrap().ends_with("solo"));
        // A path with no leaf name (`freshl ..`) can't be re-keyed → None.
        assert!(git_key(Path::new("..")).is_none());
        assert!(git_key(Path::new("")).is_none());
        // An unresolvable parent yields None, leaving the caller the literal path.
        assert!(git_key(&root.join("missing/file")).is_none());
    }

    #[test]
    fn containing_dir_resolves_parent_including_dot_and_root() {
        use super::containing_dir;
        use std::path::{Path, PathBuf};
        // A real trailing component: the lexical parent is the real container.
        assert_eq!(
            containing_dir(Path::new("/etc/passwd")),
            PathBuf::from("/etc")
        );
        assert_eq!(containing_dir(Path::new("a/b")), PathBuf::from("a"));
        // A bare relative name has no parent component; it lives in the cwd.
        assert_eq!(containing_dir(Path::new("bar.txt")), PathBuf::from("."));
        // `.`, `..`, `/` have no usable lexical parent, so we append `..` and
        // let the kernel resolve the real container: `stat("./..")` is the
        // parent of the cwd, not the cwd itself.
        assert_eq!(containing_dir(Path::new(".")), PathBuf::from("./.."));
        assert_eq!(containing_dir(Path::new("..")), PathBuf::from("../.."));
        assert_eq!(containing_dir(Path::new("/")), PathBuf::from("/.."));
    }

    #[test]
    fn listing_continues_past_missing_paths() {
        let dir = tempdir().unwrap();
        let good = dir.path().join("good");
        fs::create_dir(&good).unwrap();
        fs::write(good.join("inside"), b"x").unwrap();
        let missing = dir.path().join("missing");

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            os(&[missing.to_str().unwrap(), good.to_str().unwrap()]),
            &mut out,
            &mut err,
        );
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::from(1)));
        let stderr_text = String::from_utf8(err).unwrap();
        assert!(stderr_text.contains("missing"));
        let stdout_text = String::from_utf8(out).unwrap();
        assert!(stdout_text.contains("inside"));
    }

    #[test]
    fn stdout_write_failure_surfaces_io_error() {
        let mut out = FailingWriter;
        let mut err = Vec::new();
        let code = run(os(&["--help"]), &mut out, &mut err);
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::from(1)));
        let text = String::from_utf8(err).unwrap();
        assert!(text.contains("<stdout>"));
    }

    #[test]
    fn list_dir_write_failure_surfaces_io_error() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("x"), b"hi").unwrap();
        let mut out = FailingWriter;
        let mut err = Vec::new();
        let code = run(os(&[dir.path().to_str().unwrap()]), &mut out, &mut err);
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::from(1)));
    }

    #[test]
    fn list_file_write_failure_surfaces_io_error() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("solo");
        fs::write(&file, b"hi").unwrap();
        let mut out = FailingWriter;
        let mut err = Vec::new();
        let code = run(os(&[file.to_str().unwrap()]), &mut out, &mut err);
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::from(1)));
    }

    #[test]
    fn list_label_write_failure_surfaces_io_error() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        let mut out = FailingWriter;
        let mut err = Vec::new();
        let code = run(
            os(&[a.to_str().unwrap(), b.to_str().unwrap()]),
            &mut out,
            &mut err,
        );
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::from(1)));
    }

    #[test]
    fn list_row_trailing_newline_write_failure_surfaces_io_error() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("only"), b"hi").unwrap();
        let mut out = FailOnNewline::new(0);
        let mut err = Vec::new();
        let code = run(os(&[dir.path().to_str().unwrap()]), &mut out, &mut err);
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::from(1)));
    }

    #[test]
    fn list_separator_write_failure_surfaces_io_error() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        let mut out = FailOnNewline::new(1);
        let mut err = Vec::new();
        let code = run(
            os(&[a.to_str().unwrap(), b.to_str().unwrap()]),
            &mut out,
            &mut err,
        );
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::from(1)));
    }

    #[test]
    fn recursive_label_write_failure_surfaces_io_error() {
        // Exercises the `?` on write_path_with_suffix in list_recursive.
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("only"), b"hi").unwrap();
        let mut out = FailingWriter;
        let mut err = Vec::new();
        let code = run(
            os(&["-R", dir.path().to_str().unwrap()]),
            &mut out,
            &mut err,
        );
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::from(1)));
    }

    #[test]
    fn recursive_render_failure_surfaces_io_error() {
        // The label write succeeds (one newline budget) but the first row
        // newline trips FailOnNewline, exercising the `?` on render_entries
        // inside list_recursive — the non-recursive path has its own test.
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("only"), b"hi").unwrap();
        let mut out = FailOnNewline::new(1);
        let mut err = Vec::new();
        let code = run(
            os(&["-R", dir.path().to_str().unwrap()]),
            &mut out,
            &mut err,
        );
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::from(1)));
    }

    #[test]
    fn recursive_separator_write_failure_surfaces_io_error() {
        // First iteration writes label + 1 row (2 newlines). Second iteration
        // hits the inter-block separator writeln (3rd newline) and fails,
        // exercising the `?` on the separator inside list_recursive.
        let dir = tempdir().unwrap();
        fs::create_dir(dir.path().join("sub")).unwrap();
        let mut out = FailOnNewline::new(2);
        let mut err = Vec::new();
        let code = run(
            os(&["-R", dir.path().to_str().unwrap()]),
            &mut out,
            &mut err,
        );
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::from(1)));
    }

    #[test]
    fn recursive_unreadable_root_surfaces_io_error() {
        // Exercises the `first` branch in list_recursive that returns Err
        // when the root itself fails to read on the first iteration.
        use std::os::unix::fs::PermissionsExt;
        // Restore perms on drop so an assert panic doesn't leak a 0o000
        // directory that tempdir's cleanup can't remove.
        struct Restore(std::path::PathBuf);
        impl Drop for Restore {
            fn drop(&mut self) {
                use std::os::unix::fs::PermissionsExt;
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
            }
        }
        let dir = tempdir().unwrap();
        let locked = dir.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let _restore = Restore(locked.clone());
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(os(&["-R", locked.to_str().unwrap()]), &mut out, &mut err);
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::from(1)));
    }

    #[test]
    fn recursive_lists_nested_directories_depth_first_with_labels() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a");
        let b = a.join("b");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        fs::write(a.join("leaf"), b"x").unwrap();
        fs::write(b.join("deep"), b"y").unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            os(&["-R", dir.path().to_str().unwrap()]),
            &mut out,
            &mut err,
        );
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::SUCCESS));
        let text = String::from_utf8(out).unwrap();
        let root_label = format!("{}:", dir.path().display());
        let a_label = format!("{}:", a.display());
        let b_label = format!("{}:", b.display());
        let root_at = text.find(&root_label).expect("root label present");
        let a_at = text.find(&a_label).expect("a label present");
        let b_at = text.find(&b_label).expect("b label present");
        assert!(root_at < a_at, "root must precede a:\n{text}");
        assert!(a_at < b_at, "a must precede b (depth first):\n{text}");
        assert!(text.contains("leaf"));
        assert!(text.contains("deep"));
    }

    #[test]
    fn recursive_skips_hidden_directory_by_default_but_lists_it() {
        let dir = tempdir().unwrap();
        let hidden = dir.path().join(".secret");
        fs::create_dir(&hidden).unwrap();
        fs::write(hidden.join("inside"), b"x").unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            os(&["-R", dir.path().to_str().unwrap()]),
            &mut out,
            &mut err,
        );
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::SUCCESS));
        let text = String::from_utf8(out).unwrap();
        // The hidden directory row is listed (always-hidden rule), but its
        // contents are NOT recursed into.
        assert!(text.contains(".secret"));
        assert!(!text.contains("inside"), "should not recurse: {text}");
    }

    #[test]
    fn double_unrestricted_recurses_into_hidden_directories() {
        let dir = tempdir().unwrap();
        let hidden = dir.path().join(".secret");
        fs::create_dir(&hidden).unwrap();
        fs::write(hidden.join("inside"), b"x").unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            os(&["-Ruu", dir.path().to_str().unwrap()]),
            &mut out,
            &mut err,
        );
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::SUCCESS));
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("inside"));
    }

    #[test]
    fn recursive_reports_subdirectory_error_and_continues() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let good = dir.path().join("good");
        let locked = dir.path().join("locked");
        fs::create_dir(&good).unwrap();
        fs::create_dir(&locked).unwrap();
        fs::write(good.join("inside"), b"x").unwrap();
        let mut p = fs::metadata(&locked).unwrap().permissions();
        p.set_mode(0o000);
        fs::set_permissions(&locked, p).unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            os(&["-R", dir.path().to_str().unwrap()]),
            &mut out,
            &mut err,
        );

        let mut p = fs::metadata(&locked).unwrap().permissions();
        p.set_mode(0o755);
        fs::set_permissions(&locked, p).unwrap();

        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::from(1)));
        let err_text = String::from_utf8(err).unwrap();
        assert!(err_text.contains("locked"));
        let out_text = String::from_utf8(out).unwrap();
        assert!(
            out_text.contains("inside"),
            "sibling content still rendered: {out_text}"
        );
    }

    #[test]
    fn recursive_skips_gitignored_directory_by_default() {
        let dir = tempdir().unwrap();
        // Set up a tiny repo with an ignored subdirectory.
        for args in [
            vec!["init", "-q", "-b", "main"],
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "t"],
        ] {
            run_git(dir.path(), &args);
        }
        let ignored = dir.path().join("ignored_dir");
        fs::create_dir(&ignored).unwrap();
        fs::write(ignored.join("buried"), b"x").unwrap();
        fs::write(dir.path().join(".gitignore"), b"ignored_dir/\n").unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            os(&["-R", dir.path().to_str().unwrap()]),
            &mut out,
            &mut err,
        );
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::SUCCESS));
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("ignored_dir"), "row still listed: {text}");
        assert!(
            !text.contains("buried"),
            "must not recurse into ignored: {text}"
        );

        // With -Ru we should descend into the gitignored directory.
        let mut out2 = Vec::new();
        let mut err2 = Vec::new();
        let code2 = run(
            os(&["-Ru", dir.path().to_str().unwrap()]),
            &mut out2,
            &mut err2,
        );
        assert_eq!(code_repr(code2), code_repr(std::process::ExitCode::SUCCESS));
        let text2 = String::from_utf8(out2).unwrap();
        assert!(text2.contains("buried"), "-Ru must recurse: {text2}");
    }

    #[test]
    fn recursive_gitignore_filtering_is_independent_for_each_starting_directory() {
        let dir = tempdir().unwrap();
        run_git(dir.path(), &["init", "-q", "-b", "main"]);
        fs::write(
            dir.path().join(".gitignore"),
            b"/a_ignored/\n/z_normal/cache/\n",
        )
        .unwrap();
        let ignored = dir.path().join("a_ignored");
        let normal = dir.path().join("z_normal");
        fs::create_dir_all(ignored.join("sub")).unwrap();
        fs::write(ignored.join("sub/ignored_leaf"), b"x").unwrap();
        fs::create_dir_all(normal.join("cache")).unwrap();
        fs::write(normal.join("cache/cached_leaf"), b"x").unwrap();
        fs::create_dir_all(normal.join("visible")).unwrap();
        fs::write(normal.join("visible/normal_leaf"), b"x").unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            os(&["-R", ignored.to_str().unwrap(), normal.to_str().unwrap()]),
            &mut out,
            &mut err,
        );
        let text = String::from_utf8(out).unwrap();
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::SUCCESS));
        assert!(err.is_empty(), "{err:?}");
        assert!(text.contains("ignored_leaf"), "{text}");
        assert!(text.contains("normal_leaf"), "{text}");
        assert!(!text.contains("cached_leaf"), "{text}");
    }

    #[test]
    fn recursive_reverse_keeps_dfs_between_blocks() {
        let dir = tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        fs::create_dir(&a).unwrap();
        fs::create_dir(&b).unwrap();
        fs::write(a.join("inner"), b"x").unwrap();
        fs::write(b.join("inner"), b"y").unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            os(&["-Rr", dir.path().to_str().unwrap()]),
            &mut out,
            &mut err,
        );
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::SUCCESS));
        let text = String::from_utf8(out).unwrap();
        let a_label = format!("{}:", a.display());
        let b_label = format!("{}:", b.display());
        let a_at = text.find(&a_label).unwrap();
        let b_at = text.find(&b_label).unwrap();
        // Within the root block, -r reverses → b row precedes a row → b: block
        // is visited first when we pop the DFS stack.
        assert!(b_at < a_at, "reverse should put b: before a:\n{text}");
    }

    #[test]
    fn sort_by_size_puts_largest_at_bottom() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("small"), b"x").unwrap();
        fs::write(dir.path().join("big"), vec![b'x'; 5_000]).unwrap();
        fs::write(dir.path().join("mid"), vec![b'x'; 500]).unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            os(&["-S", dir.path().to_str().unwrap()]),
            &mut out,
            &mut err,
        );
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::SUCCESS));
        let text = String::from_utf8(out).unwrap();
        let small_at = text.find("small").unwrap();
        let mid_at = text.find("mid").unwrap();
        let big_at = text.find("big").unwrap();
        assert!(small_at < mid_at && mid_at < big_at, "order:\n{text}");
    }

    #[test]
    fn recursive_per_child_stat_failure_is_reported_and_continues() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempdir().unwrap();
        let inner = dir.path().join("inner");
        fs::create_dir(&inner).unwrap();
        fs::write(inner.join("child"), b"hi").unwrap();
        // r-- on the directory itself: readdir returns names, but `lstat` of
        // each child fails because of the missing +x bit. That feeds the
        // `listing.errors` accumulation in list_recursive.
        let mut p = fs::metadata(&inner).unwrap().permissions();
        p.set_mode(0o400);
        fs::set_permissions(&inner, p).unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            os(&["-R", dir.path().to_str().unwrap()]),
            &mut out,
            &mut err,
        );

        let mut p = fs::metadata(&inner).unwrap().permissions();
        p.set_mode(0o755);
        fs::set_permissions(&inner, p).unwrap();

        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::from(1)));
        let err_text = String::from_utf8(err).unwrap();
        assert!(
            err_text.contains("child"),
            "error mentions child: {err_text}"
        );
    }

    #[test]
    fn file_arg_inside_git_repo_shows_git_column() {
        let dir = tempdir().unwrap();
        for cmd_args in [
            vec!["init", "-q", "-b", "main"],
            vec!["config", "user.email", "t@example.com"],
            vec!["config", "user.name", "t"],
        ] {
            run_git(dir.path(), &cmd_args);
        }
        let file = dir.path().join("tracked");
        fs::write(&file, b"hi").unwrap();
        run_git(dir.path(), &["add", "tracked"]);

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(os(&[file.to_str().unwrap()]), &mut out, &mut err);
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::SUCCESS));
        let text = String::from_utf8(out).unwrap();
        // Staged addition gets `+`; covers the `any_git = true` branch in
        // render_files.
        assert!(
            text.contains('+'),
            "expected git column for staged add: {text}"
        );
    }

    #[test]
    fn renders_target_kind_for_symlink_to_file() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("target");
        fs::write(&target, b"contents").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(os(&[link.to_str().unwrap()]), &mut out, &mut err);
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::SUCCESS));
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains(link.to_str().unwrap()));
        assert!(
            text.contains('→'),
            "symlink should render with forward arrow: {text}"
        );
    }

    #[test]
    fn renders_chain_forward_to_target_name() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("AGENTS.md"), b"x").unwrap();
        std::os::unix::fs::symlink("AGENTS.md", dir.path().join("CLAUDE.md")).unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(os(&[dir.path().to_str().unwrap()]), &mut out, &mut err);
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::SUCCESS));
        let text = String::from_utf8(out).unwrap();
        // Each segment carries its own ANSI style with explicit resets, so
        // the name/arrow/target are sandwiched between control sequences
        // rather than forming a contiguous substring. Find the symlink
        // row's CLAUDE.md and confirm an arrow + AGENTS.md follow it.
        assert!(text.contains('→'), "no arrow: {text}");
        let arrow = text.find('→').unwrap();
        let (pre, post) = text.split_at(arrow);
        assert!(
            pre.contains("CLAUDE.md"),
            "link name must precede arrow: {text}"
        );
        assert!(
            post.contains("AGENTS.md"),
            "target must follow arrow: {text}"
        );
    }

    #[test]
    fn expands_symlink_to_directory_arg() {
        let dir = tempdir().unwrap();
        let target = dir.path().join("real");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("inside"), b"x").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(os(&[link.to_str().unwrap()]), &mut out, &mut err);
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::SUCCESS));
        let text = String::from_utf8(out).unwrap();
        assert!(text.contains("inside"), "expanded contents: {text}");
    }

    #[test]
    fn falls_back_on_broken_symlink() {
        let dir = tempdir().unwrap();
        let link = dir.path().join("dangling");
        std::os::unix::fs::symlink(dir.path().join("nope"), &link).unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(os(&[dir.path().to_str().unwrap()]), &mut out, &mut err);
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::SUCCESS));
        let text = String::from_utf8_lossy(&out);
        assert!(text.contains("dangling"));
        assert!(text.contains('→'), "broken link still shows arrow: {text}");
    }

    #[test]
    fn recursive_descends_into_linked_directory() {
        let dir = tempdir().unwrap();
        let real = dir.path().join("real");
        fs::create_dir(&real).unwrap();
        fs::write(real.join("inside"), b"x").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            os(&["-R", dir.path().to_str().unwrap()]),
            &mut out,
            &mut err,
        );
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::SUCCESS));
        let text = String::from_utf8(out).unwrap();
        let link_label = format!("{}:", link.display());
        assert!(
            text.contains(&link_label),
            "symlink dir should be descended into: {text}"
        );
    }

    #[test]
    fn recursive_breaks_self_referential_symlink_cycle() {
        let dir = tempdir().unwrap();
        let inner = dir.path().join("inner");
        fs::create_dir(&inner).unwrap();
        let cycle = inner.join("loop");
        std::os::unix::fs::symlink(&inner, &cycle).unwrap();

        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            os(&["-R", dir.path().to_str().unwrap()]),
            &mut out,
            &mut err,
        );
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::SUCCESS));
        let text = String::from_utf8(out).unwrap();
        // The cycle link is listed once (under inner:) but its own block
        // (which would re-render inner's contents) must not appear.
        let loop_label = format!("{}:", cycle.display());
        assert!(
            !text.contains(&loop_label),
            "self-loop must not produce its own block: {text}"
        );
    }

    #[test]
    fn directory_flag_lists_directory_itself_not_contents() {
        let dir = tempdir().unwrap();
        fs::write(dir.path().join("inside"), b"x").unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            os(&["-d", dir.path().to_str().unwrap()]),
            &mut out,
            &mut err,
        );
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::SUCCESS));
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.lines().count(), 1, "expected one row: {text}");
        assert!(text.contains(dir.path().to_str().unwrap()));
        assert!(!text.contains("inside"), "should not list contents: {text}");
    }

    #[test]
    fn directory_flag_with_recursive_does_not_recurse() {
        let dir = tempdir().unwrap();
        let sub = dir.path().join("sub");
        fs::create_dir(&sub).unwrap();
        fs::write(sub.join("deep"), b"x").unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            os(&["-dR", dir.path().to_str().unwrap()]),
            &mut out,
            &mut err,
        );
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::SUCCESS));
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.lines().count(), 1, "expected one row: {text}");
        assert!(!text.contains("deep"), "must not recurse with -d: {text}");
        assert!(!text.contains("sub"), "must not list children: {text}");
    }

    #[test]
    fn directory_flag_mixes_files_and_dirs_in_one_block() {
        let dir = tempdir().unwrap();
        let sub = dir.path().join("sub");
        let file = dir.path().join("file");
        fs::create_dir(&sub).unwrap();
        fs::write(&file, b"x").unwrap();
        let mut out = Vec::new();
        let mut err = Vec::new();
        let code = run(
            os(&["-d", sub.to_str().unwrap(), file.to_str().unwrap()]),
            &mut out,
            &mut err,
        );
        assert_eq!(code_repr(code), code_repr(std::process::ExitCode::SUCCESS));
        let text = String::from_utf8(out).unwrap();
        assert_eq!(text.lines().count(), 2, "expected two rows: {text}");
        // No `<path>:` label lines under -d — both args render as plain rows
        // with shared widths, like a multi-file `ls -l`.
        assert!(
            !text.lines().any(|l| l.ends_with(':')),
            "no labels expected: {text}"
        );
    }
}
