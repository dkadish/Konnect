//! Sheet files, and every place a project names one.
//!
//! A `.kicad_sch` file is named in two ways: by the `Sheetfile` property of
//! each sheet symbol that places it, and by the `(sheetfile …)` of each board
//! footprint whose symbol sits on it. KiCad copies the first into the second
//! unchanged, so both are relative to the folder of the *parent sheet's* file,
//! not to the project folder. A footprint on a root sheet carries that root's
//! filename.
//!
//! The board value alone is therefore ambiguous: two footprints saying
//! `child.kicad_sch` can mean different files. Its `(path …)` settles it,
//! since that is the chain of sheet symbol UUIDs leading to its symbol.

use crate::mcp::{error::ToolErrorKind, protocol::CallToolResult};
use crate::tools::sch_hierarchy::MAX_HIERARCHY_DEPTH;
use konnect_sexp::writer::find_direct_child_blocks;
use konnect_sexp::{
    apply_edits, parse_sexp, read_consistent, roll_back_file_transaction,
    try_commit_file_transaction, FileTransition, SexpEdit, SexpError, SexpNode, TransactionFailure,
};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Component, Path, PathBuf};

// ─── Hierarchy ───────────────────────────────────────────────────────────────

/// One sheet symbol: the parent sheet that holds it and the file it places.
#[derive(Debug, Clone)]
pub(crate) struct SheetUse {
    pub parent: PathBuf,
    /// The `Sheetfile` text as saved.
    pub file: String,
    /// The file that text names, whether or not it exists.
    pub child: PathBuf,
    /// Byte range of the quoted `Sheetfile` text in the parent.
    span: (usize, usize),
}

/// Every sheet file reachable from a project's root sheets, as read once.
#[derive(Debug, Default)]
pub(crate) struct SheetHierarchy {
    pub roots: Vec<PathBuf>,
    /// Each existing sheet file with the text that was read.
    pub files: BTreeMap<PathBuf, String>,
    /// One entry per sheet symbol; a file placed twice has two.
    pub uses: Vec<SheetUse>,
    /// Sheet symbol UUID chain (`/a/b`, as a footprint's `path` spells it
    /// before the symbol's own UUID) to an index into `uses`.
    pub placements: BTreeMap<String, usize>,
    /// Files a sheet symbol names that are not on disk.
    pub missing: Vec<PathBuf>,
}

impl SheetHierarchy {
    /// Read the hierarchy of the project at `project_file`.
    ///
    /// # Errors
    ///
    /// When any reachable sheet cannot be read or parsed: what it places would
    /// be unknown, so no caller could claim to have found every reference.
    pub fn read(project_file: &Path) -> anyhow::Result<Self> {
        let mut hierarchy = Self {
            roots: root_sheets(project_file)?,
            ..Self::default()
        };
        let mut symbols: BTreeMap<PathBuf, Vec<(String, usize)>> = BTreeMap::new();
        let mut queue: VecDeque<PathBuf> = hierarchy.roots.iter().cloned().collect();
        while let Some(path) = queue.pop_front() {
            if hierarchy.files.contains_key(&path) || hierarchy.missing.contains(&path) {
                continue;
            }
            if !path.exists() {
                hierarchy.missing.push(path);
                continue;
            }
            let source = read_consistent(&path).map_err(|error| {
                anyhow::anyhow!("Cannot read sheet {}: {error}", path.display())
            })?;
            let placed = sheet_symbols(&source).ok_or_else(|| {
                anyhow::anyhow!(
                    "Cannot parse sheet {}, so the sheets it places are unknown. Nothing was \
                     changed.",
                    path.display()
                )
            })?;
            let folder = path.parent().unwrap_or_else(|| Path::new("."));
            let entries = symbols.entry(path.clone()).or_default();
            for SheetSymbol { uuid, file, span } in placed {
                let child = resolve(&folder.join(&file));
                queue.push_back(child.clone());
                entries.push((uuid, hierarchy.uses.len()));
                hierarchy.uses.push(SheetUse {
                    parent: path.clone(),
                    file,
                    child,
                    span,
                });
            }
            hierarchy.files.insert(path, source);
        }
        for root in hierarchy.roots.clone() {
            hierarchy.place(&root, "", &symbols, &mut Vec::new());
        }
        Ok(hierarchy)
    }

    fn place(
        &mut self,
        file: &Path,
        chain: &str,
        symbols: &BTreeMap<PathBuf, Vec<(String, usize)>>,
        ancestors: &mut Vec<PathBuf>,
    ) {
        if ancestors.len() > MAX_HIERARCHY_DEPTH || ancestors.iter().any(|seen| seen == file) {
            return;
        }
        ancestors.push(file.to_path_buf());
        for (uuid, index) in symbols.get(file).into_iter().flatten() {
            let chain = format!("{chain}/{uuid}");
            let child = self.uses[*index].child.clone();
            self.placements.insert(chain.clone(), *index);
            self.place(&child, &chain, symbols, ancestors);
        }
        ancestors.pop();
    }

    /// `parent`'s text with the given uses naming new files.
    pub fn with_sheetfiles(&self, parent: &Path, renamed: &BTreeMap<usize, String>) -> String {
        let edits = renamed
            .iter()
            .map(|(index, file)| (&self.uses[*index], file))
            .filter(|(sheet, _)| sheet.parent == parent)
            .map(|(sheet, file)| SexpEdit::replace(sheet.span.0, sheet.span.1, quoted(file)))
            .collect();
        apply_edits(self.files[parent].clone(), edits)
    }
}

/// A project's root sheets: the one named after it, then any other KiCad 10
/// lists under `schematic.top_level_sheets`.
pub(super) fn root_sheets(project_file: &Path) -> anyhow::Result<Vec<PathBuf>> {
    let folder = project_file.parent().unwrap_or_else(|| Path::new("."));
    let mut roots = Vec::new();
    let main = resolve(&project_file.with_extension("kicad_sch"));
    if main.exists() {
        roots.push(main);
    }
    let source = std::fs::read_to_string(project_file)?;
    // An unparseable project file names no further roots; KiCad cannot open
    // it either.
    let settings: serde_json::Value = serde_json::from_str(&source).unwrap_or_default();
    for sheet in settings["schematic"]["top_level_sheets"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if let Some(file) = sheet["filename"].as_str().filter(|file| !file.is_empty()) {
            let root = resolve(&folder.join(file));
            if !roots.contains(&root) {
                roots.push(root);
            }
        }
    }
    Ok(roots)
}

/// A sheet symbol as its own schematic saves it.
struct SheetSymbol {
    uuid: String,
    file: String,
    /// Byte range of the quoted `Sheetfile` text.
    span: (usize, usize),
}

/// Each sheet symbol in a schematic. `None` when the document does not parse.
fn sheet_symbols(source: &str) -> Option<Vec<SheetSymbol>> {
    let document = parse_sexp(source).ok()?;
    if document.head() != Some("kicad_sch") {
        return None;
    }
    let mut found = Vec::new();
    for (start, end) in children(source, (0, source.len()), "kicad_sch", "sheet") {
        let sheet = parse_sexp(&source[start..end]).ok()?;
        let uuid = sheet.find_str("uuid").unwrap_or_default().to_owned();
        for property in children(source, (start, end), "sheet", "property") {
            let node = parse_sexp(&source[property.0..property.1]).ok()?;
            if node.get(1).and_then(SexpNode::as_str) != Some("Sheetfile") {
                continue;
            }
            let file = node.get(2)?.as_str()?.to_owned();
            let span = quoted_strings(source, property).nth(1)?;
            found.push(SheetSymbol {
                uuid: uuid.clone(),
                file,
                span,
            });
        }
    }
    Some(found)
}

/// Byte ranges in `source` of the `(tag …)` blocks directly inside the
/// `(parent …)` block that starts `block`.
fn children(source: &str, block: (usize, usize), parent: &str, tag: &str) -> Vec<(usize, usize)> {
    find_direct_child_blocks(&source[block.0..block.1], parent)
        .into_iter()
        .map(|(start, end)| (block.0 + start, block.0 + end))
        .filter(|(start, _)| {
            source[start + 1..]
                .strip_prefix(tag)
                .is_some_and(|rest| rest.starts_with(|c: char| c.is_whitespace() || c == '('))
        })
        .collect()
}

/// Byte ranges of the quoted strings in a block, quotes included.
fn quoted_strings(
    source: &str,
    (start, end): (usize, usize),
) -> impl Iterator<Item = (usize, usize)> {
    let mut ranges = Vec::new();
    let mut open = None;
    let mut escaped = false;
    for (offset, byte) in source.as_bytes()[start..end].iter().enumerate() {
        match open {
            Some(_) if escaped => escaped = false,
            Some(_) if *byte == b'\\' => escaped = true,
            Some(from) if *byte == b'"' => {
                ranges.push((from, start + offset + 1));
                open = None;
            }
            None if *byte == b'"' => open = Some(start + offset),
            _ => {}
        }
    }
    ranges.into_iter()
}

fn quoted(value: &str) -> String {
    format!("\"{}\"", value.replace('\\', "\\\\").replace('"', "\\\""))
}

// ─── Paths ───────────────────────────────────────────────────────────────────

/// `path` with `.` and `..` removed and symlinks followed as far as it exists,
/// so two spellings of one file compare equal.
pub(crate) fn resolve(path: &Path) -> PathBuf {
    if let Ok(canonical) = path.canonicalize() {
        return canonical;
    }
    match (path.parent(), path.components().next_back()) {
        (Some(parent), Some(Component::ParentDir)) => {
            let parent = resolve(parent);
            parent.parent().map(Path::to_path_buf).unwrap_or(parent)
        }
        (Some(parent), Some(Component::Normal(name))) => {
            let parent = if parent.as_os_str().is_empty() {
                Path::new(".")
            } else {
                parent
            };
            resolve(parent).join(name)
        }
        _ => path.to_path_buf(),
    }
}

/// `file` as a sheet in `folder` would name it: relative, with `/` separators.
/// Both must be [`resolve`]d. Absolute when no relative path exists.
pub(crate) fn relative_sheetfile(folder: &Path, file: &Path) -> String {
    let from: Vec<Component> = folder.components().collect();
    let to: Vec<Component> = file.components().collect();
    let shared = from.iter().zip(&to).take_while(|(a, b)| a == b).count();
    if shared == 0 {
        return file.to_string_lossy().into_owned();
    }
    let mut parts = vec!["..".to_owned(); from.len() - shared];
    parts.extend(
        to[shared..]
            .iter()
            .map(|part| part.as_os_str().to_string_lossy().into_owned()),
    );
    parts.join("/")
}

/// The deepest folder that holds `folder` and every file, where one journal
/// can cover them all: `folder` as given, unless a sheet lies outside it.
pub(crate) fn journal_folder<'a>(
    folder: &Path,
    files: impl IntoIterator<Item = &'a Path>,
) -> PathBuf {
    let resolved = resolve(folder);
    let mut shared = resolved.clone();
    for file in files {
        let file = resolve(file);
        while !file.starts_with(&shared) {
            if !shared.pop() {
                break;
            }
        }
    }
    if shared == resolved {
        folder.to_path_buf()
    } else {
        shared
    }
}

// ─── Board ───────────────────────────────────────────────────────────────────

/// Rewrite the `(sheetfile …)` of board footprints. `rename` receives the
/// footprint's sheet chain (`""` on a root sheet, `None` without a `path`) and
/// its current text, and returns the new text or `None` to leave it.
pub(crate) fn rewrite_board_sheetfiles(
    board: &str,
    mut rename: impl FnMut(Option<&str>, &str) -> Option<String>,
) -> (String, usize) {
    let mut edits = Vec::new();
    for footprint in children(board, (0, board.len()), "kicad_pcb", "footprint") {
        let text = |tag| {
            let block = *children(board, footprint, "footprint", tag).first()?;
            let node = parse_sexp(&board[block.0..block.1]).ok()?;
            let span = quoted_strings(board, block).next()?;
            Some((node.get(1)?.as_str()?.to_owned(), span))
        };
        let Some((current, span)) = text("sheetfile") else {
            continue;
        };
        let path = text("path").map(|(path, _)| path);
        let chain = path
            .as_deref()
            .and_then(|path| path.rsplit_once('/'))
            .map(|(chain, _)| chain);
        if let Some(new) = rename(chain, &current).filter(|new| *new != current) {
            edits.push(SexpEdit::replace(span.0, span.1, quoted(&new)));
        }
    }
    let hits = edits.len();
    (apply_edits(board.to_owned(), edits), hits)
}

// ─── Renaming files and rewriting their references ───────────────────────────

/// File renames and the rewrites that belong with them, applied as one change.
pub(crate) struct RenameSet<'a> {
    pub operation: &'static str,
    /// Holds the journal; every rewritten file lies under it.
    pub folder: &'a Path,
    pub renames: &'a [(PathBuf, PathBuf)],
    /// Rewrites, naming each file as it is called after the renames.
    pub transitions: Vec<FileTransition>,
    /// Every file involved, as called before and after, so a refusal can name
    /// the one the caller has on disk.
    pub targets: &'a [(PathBuf, PathBuf)],
}

impl RenameSet<'_> {
    /// Rename the files, then rewrite them in one journaled transaction that
    /// replaces a file only if it still holds what was read. Any failure
    /// restores the files and undoes the renames.
    ///
    /// `Ok(None)` when everything was applied.
    pub fn commit(self) -> anyhow::Result<Option<CallToolResult>> {
        for (i, (from, to)) in self.renames.iter().enumerate() {
            if let Err(e) = std::fs::rename(from, to) {
                let failures = undo_renames(&self.renames[..i]);
                if !failures.is_empty() {
                    return Ok(Some(self.not_undone(
                        format!("Rename failed on {} ({e})", to.display()),
                        failures,
                    )));
                }
                return Ok(Some(CallToolResult::error(format!(
                    "Rename failed on {} ({e}); rolled back, nothing was changed.",
                    to.display()
                ))));
            }
        }

        #[cfg(test)]
        rewrite_hook::run();
        if self.transitions.is_empty() {
            return Ok(None);
        }
        match try_commit_file_transaction(self.folder, self.transitions.clone()) {
            Ok(_) => Ok(None),
            Err(failure) => self.rewrite_failed(failure).map(Some),
        }
    }

    /// Report a failed rewrite, after restoring what it changed and undoing
    /// the renames.
    fn rewrite_failed(&self, failure: TransactionFailure) -> anyhow::Result<CallToolResult> {
        if let Some(journal) = failure.journal {
            if let Err(error) = roll_back_file_transaction(self.folder, &journal) {
                // Renaming back would strand the journal, which names the new
                // paths.
                return Ok(self.uncertain(
                    &journal,
                    format!(
                        "The files were renamed, but rewriting their references failed after this \
                         journal was written ({}), and restoring them failed too ({error}), so \
                         some may already hold the new name. Run `konnect transaction status` in \
                         the journal's folder.",
                        failure.error
                    ),
                ));
            }
        }
        let failures = undo_renames(self.renames);
        if !failures.is_empty() {
            return Ok(self.not_undone(
                format!("Rewriting references was refused ({})", failure.error),
                failures,
            ));
        }
        // The transaction names a target by its new, canonical path; after the
        // rollback the caller's file is its source.
        let on_disk = |path: &Path| {
            self.targets
                .iter()
                .find(|(_, target)| resolve(target) == path)
                .map_or_else(|| path.to_path_buf(), |(source, _)| source.clone())
        };
        match failure.error {
            SexpError::Conflict { path } | SexpError::TransactionConflict { path, .. } => {
                let path = on_disk(&path);
                Ok(CallToolResult::error_kind(
                    ToolErrorKind::Conflict {
                        paths: vec![path.display().to_string()],
                    },
                    format!(
                        "{} changed while {} was running; rolled back, nothing was changed. \
                         Retry the call.",
                        path.display(),
                        self.operation
                    ),
                ))
            }
            // Dispatch classifies a KiCad lock, as it does the one checked
            // before the renames.
            SexpError::KiCadEditorLocked {
                path,
                lock_path,
                inspection_error,
            } => Err(SexpError::KiCadEditorLocked {
                path: on_disk(&path),
                lock_path,
                inspection_error,
            }
            .into()),
            other => Err(anyhow::Error::from(other).context(format!(
                "{} failed; rolled back, nothing was changed",
                self.operation
            ))),
        }
    }

    /// The call stopped with the project in a state it could not prove.
    fn uncertain(&self, path: &Path, reason: String) -> CallToolResult {
        let path = path.display().to_string();
        let message = format!(
            "{} did not finish cleanly. {reason} Inspect '{path}' before retrying.",
            self.operation
        );
        CallToolResult::error_kind(
            ToolErrorKind::MutationOutcomeUncertain {
                operation: self.operation.to_owned(),
                path,
                reason,
            },
            message,
        )
    }

    fn not_undone(&self, cause: String, failures: Vec<String>) -> CallToolResult {
        self.uncertain(
            self.folder,
            format!(
                "{cause}, and undoing the renames failed ({}).",
                failures.join("; ")
            ),
        )
    }
}

/// Undo `done` renames, last first, returning the ones that failed.
fn undo_renames(done: &[(PathBuf, PathBuf)]) -> Vec<String> {
    done.iter()
        .rev()
        .filter_map(|(from, to)| {
            std::fs::rename(to, from)
                .err()
                .map(|e| format!("{} back to {}: {e}", to.display(), from.display()))
        })
        .collect()
}

/// Runs a test's edit between the renames and the rewrite, where KiCad or
/// another writer could save one of the files.
#[cfg(test)]
pub(crate) mod rewrite_hook {
    use std::cell::RefCell;

    type Hook = Box<dyn FnOnce()>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = RefCell::new(None);
    }

    pub(crate) fn set(hook: impl FnOnce() + 'static) {
        HOOK.with(|slot| *slot.borrow_mut() = Some(Box::new(hook)));
    }

    pub(crate) fn armed() -> bool {
        HOOK.with(|slot| slot.borrow().is_some())
    }

    pub(super) fn run() {
        if let Some(hook) = HOOK.with(|slot| slot.borrow_mut().take()) {
            hook();
        }
    }
}

/// The `sheet_files_kicad10` project, copied for one test.
#[cfg(test)]
pub(crate) mod fixture {
    use std::collections::BTreeMap;
    use std::path::Path;

    const FILES: [&str; 6] = [
        "demo.kicad_pro",
        "demo.kicad_sch",
        "demo.kicad_pcb",
        "strip.kicad_sch",
        "sub/mid.kicad_sch",
        "sub/deep/leaf.kicad_sch",
    ];

    pub(crate) fn project() -> tempfile::TempDir {
        let tmp = tempfile::tempdir().unwrap();
        copy_to(tmp.path());
        tmp
    }

    pub(crate) fn copy_to(folder: &Path) {
        let source =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/sheet_files_kicad10");
        std::fs::create_dir_all(folder.join("sub/deep")).unwrap();
        for file in FILES {
            std::fs::copy(source.join(file), folder.join(file)).unwrap();
        }
    }

    pub(crate) fn read(path: &Path) -> String {
        std::fs::read_to_string(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    /// Root UUID of `other.kicad_sch`, as [`add_second_root`] writes it.
    pub(crate) const OTHER_ROOT: &str = "0e0e0e0e-fd00-4536-b512-b225e546d529";

    /// Give the project a second root, `other.kicad_sch`, listed the way
    /// KiCad 10 lists one. It places `own.kicad_sch`, which nothing else does,
    /// and `strip.kicad_sch` twice, which the first root also places.
    pub(crate) fn add_second_root(folder: &Path) {
        let root = read(&folder.join("demo.kicad_sch"))
            .replace("d0dc0cde-fd00-4536-b512-b225e546d529", OTHER_ROOT)
            .replace("\"sub/mid.kicad_sch\"", "\"own.kicad_sch\"")
            .replace("(reference \"R1\")", "(reference \"R40\")");
        std::fs::write(folder.join("other.kicad_sch"), root).unwrap();
        let own = read(&folder.join("strip.kicad_sch"));
        std::fs::write(folder.join("own.kicad_sch"), own).unwrap();
        list_second_root(folder);
    }

    /// The project file entry alone.
    pub(crate) fn list_second_root(folder: &Path) {
        let project = folder.join("demo.kicad_pro");
        let mut settings: serde_json::Value = serde_json::from_str(&read(&project)).unwrap();
        settings["schematic"]["top_level_sheets"]
            .as_array_mut()
            .unwrap()
            .push(serde_json::json!({
                "filename": "other.kicad_sch", "name": "other", "uuid": OTHER_ROOT
            }));
        std::fs::write(&project, serde_json::to_string_pretty(&settings).unwrap()).unwrap();
    }

    /// Every file and folder under `folder`, with each file's content.
    pub(crate) fn snapshot(folder: &Path) -> BTreeMap<String, Option<String>> {
        fn walk(root: &Path, folder: &Path, found: &mut BTreeMap<String, Option<String>>) {
            for entry in std::fs::read_dir(folder).unwrap() {
                let path = entry.unwrap().path();
                let name = path.strip_prefix(root).unwrap().display().to_string();
                if path.is_dir() {
                    found.insert(name, None);
                    walk(root, &path, found);
                } else {
                    found.insert(name, Some(read(&path)));
                }
            }
        }
        let mut found = BTreeMap::new();
        walk(folder, folder, &mut found);
        found
    }

    /// Each footprint's reference and `sheetfile`, read line by line from
    /// KiCad's own layout rather than through the code under test.
    pub(crate) fn board_sheetfiles(board: &str) -> Vec<(String, String)> {
        let value = |line: &str, key: &str| {
            line.trim()
                .strip_prefix(key)
                .map(|rest| rest.split('"').next().unwrap().to_owned())
        };
        let mut reference = String::new();
        let mut found = Vec::new();
        for line in board.lines() {
            if let Some(name) = value(line, "(property \"Reference\" \"") {
                reference = name;
            }
            if let Some(file) = value(line, "(sheetfile \"") {
                found.push((reference.clone(), file));
            }
        }
        found
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sheetfiles_are_relative_to_the_parent_sheet() {
        let tmp = fixture::project();
        let dir = tmp.path().canonicalize().unwrap();
        let hierarchy = SheetHierarchy::read(&dir.join("demo.kicad_pro")).unwrap();
        assert_eq!(
            hierarchy.files.keys().cloned().collect::<Vec<_>>(),
            [
                "demo.kicad_sch",
                "strip.kicad_sch",
                "sub/deep/leaf.kicad_sch",
                "sub/mid.kicad_sch"
            ]
            .map(|file| dir.join(file))
        );
        assert!(hierarchy.missing.is_empty());
        // Four sheet symbols; the shared file is placed by two of them.
        assert_eq!(hierarchy.placements.len(), 4);
        // The chain KiCad gives R3's sheet in its netlist.
        let leaf = hierarchy.placements
            ["/5c0eb261-ed77-46f8-b89a-8b0c68833e04/7b1f7a52-0d7e-4a56-9d3c-1f0a2b3c4d5e"];
        assert_eq!(hierarchy.uses[leaf].file, "deep/leaf.kicad_sch");
        assert_eq!(
            hierarchy.uses[leaf].child,
            dir.join("sub/deep/leaf.kicad_sch")
        );
    }

    #[test]
    fn other_top_level_sheets_are_followed_and_a_cycle_ends() {
        let tmp = fixture::project();
        let dir = tmp.path().canonicalize().unwrap();
        let pro = dir.join("demo.kicad_pro");
        let source = fixture::read(&pro).replace(
            "\"top_level_sheets\": [",
            "\"top_level_sheets\": [ { \"filename\": \"other.kicad_sch\" },",
        );
        std::fs::write(&pro, source).unwrap();
        std::fs::write(
            dir.join("other.kicad_sch"),
            "(kicad_sch (sheet (uuid \"s\") (property \"Sheetfile\" \"other.kicad_sch\")))",
        )
        .unwrap();
        let hierarchy = SheetHierarchy::read(&pro).unwrap();
        assert!(hierarchy.files.contains_key(&dir.join("other.kicad_sch")));
        assert!(hierarchy.placements.contains_key("/s"));
    }

    #[test]
    fn relative_sheetfiles_climb_and_descend() {
        let name = |from: &str, to: &str| relative_sheetfile(Path::new(from), Path::new(to));
        assert_eq!(name("/p", "/p/a.kicad_sch"), "a.kicad_sch");
        assert_eq!(name("/p", "/p/s/a.kicad_sch"), "s/a.kicad_sch");
        assert_eq!(name("/p/s", "/p/a.kicad_sch"), "../a.kicad_sch");
        assert_eq!(name("/p/s/t", "/p/u/a.kicad_sch"), "../../u/a.kicad_sch");
    }

    #[test]
    fn a_path_resolves_past_folders_that_do_not_exist_yet() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        assert_eq!(
            resolve(&tmp.path().join("new/./deeper/../a.kicad_sch")),
            dir.join("new/a.kicad_sch")
        );
    }

    /// KiCad's own board: 56 footprints on the root, 7 on a child sheet.
    #[test]
    fn a_kicad_demo_board_changes_only_in_the_entries_asked_for() {
        let board = include_str!("../../../konnect-sexp/tests/fixtures/pic_programmer.kicad_pcb");
        let (after, hits) = rewrite_board_sheetfiles(board, |chain, file| {
            (chain == Some("") && file == "pic_programmer.kicad_sch")
                .then(|| "renamed.kicad_sch".to_owned())
        });
        assert_eq!(hits, 56);
        assert_eq!(
            after.replace(
                "(sheetfile \"renamed.kicad_sch\")",
                "(sheetfile \"pic_programmer.kicad_sch\")"
            ),
            board
        );
    }
}
