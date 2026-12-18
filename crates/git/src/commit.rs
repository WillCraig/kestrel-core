//! Creating commits from the index, and amending HEAD.
//!
//! Everything is built on `gix` only (no `git` binary; see the
//! [`repo`](crate::repo) module docs). The commit tree is written from
//! the current index by [`write_index_tree`](Repository::commit)'s
//! helper: index entries are folded into nested tree objects with
//! git's entry ordering, so the resulting tree is exactly the tree
//! `git commit` would record for the same index.
//!
//! # Identity
//!
//! Author and committer default to the repository configuration
//! (`user.name`/`user.email`, plus gix's `author.*`/`committer.*` and
//! `GIT_AUTHOR_*`/`GIT_COMMITTER_*` environment handling) via
//! `gix::Repository::author`/`committer`. Either can be overridden
//! per commit with [`Identity`] values in [`CommitOptions`]; overrides
//! are stamped with the current local time. Note gix caches config
//! personas when a repository is opened: after changing
//! `user.name`/`user.email`, reopen the repository (or pass explicit
//! overrides) for commits to pick the new identity up.
//!
//! # Hooks and signing — unsupported on iOS
//!
//! Git hooks (`pre-commit`, `commit-msg`, …) are **not run**.
//! iPadOS cannot spawn the hook processes, and `gix` does not execute
//! them either; a failing `pre-commit` hook in `.git/hooks` therefore
//! does not block a Kestrel commit (pinned by a test so the behavior
//! is deliberate, not accidental). GPG signing (`commit.gpgsign`) is
//! likewise unsupported: commits are created unsigned. Both are
//! documented here so the iPad UI can set user expectations; a future
//! remote-side commit could run hooks on the daemon host.

use std::collections::BTreeMap;

use gix::bstr::ByteSlice;
use gix::objs::tree::EntryMode;

use crate::repo::{GitError, Repository};

/// A name/email pair used to override the configured author or
/// committer for one commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub name: String,
    pub email: String,
}

impl Identity {
    pub fn new(name: impl Into<String>, email: impl Into<String>) -> Self {
        Identity {
            name: name.into(),
            email: email.into(),
        }
    }
}

/// Options for [`Repository::commit`] and [`Repository::amend`].
#[derive(Debug, Clone, Default)]
pub struct CommitOptions {
    /// Explicit commit message. Wins over `template` when both are
    /// set. The message is trimmed and terminated with a single
    /// newline; `#` comment lines are kept (like `git commit -m`).
    pub message: Option<String>,
    /// Message template (e.g. text the editor pre-filled from
    /// [`default_commit_template`], possibly edited by the user).
    /// Used only when `message` is `None`, and cleaned with
    /// [`clean_commit_message`] (comment lines stripped, blank runs
    /// collapsed) like an editor-supplied message in git.
    pub template: Option<String>,
    /// Author override; defaults to the configured author identity.
    pub author: Option<Identity>,
    /// Committer override; defaults to the configured committer
    /// identity.
    pub committer: Option<Identity>,
    /// Allow creating a commit whose tree equals HEAD's tree
    /// (`git commit --allow-empty`). Irrelevant for amend, which may
    /// always reword.
    pub allow_empty: bool,
}

/// A commit read back through `gix`, for display and for amend's
/// author/message preservation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommitDetails {
    pub oid: String,
    pub tree_oid: String,
    pub parents: Vec<String>,
    pub author: Identity,
    /// Raw git author timestamp (`"<unix-seconds> <±HHMM>"`).
    pub author_time: String,
    pub committer: Identity,
    /// Raw git committer timestamp (`"<unix-seconds> <±HHMM>"`).
    pub committer_time: String,
    pub message: String,
}

/// The default commit-message template the editor can pre-fill.
/// Comment lines (starting with `#`) are stripped by
/// [`clean_commit_message`] before committing.
pub const DEFAULT_COMMIT_TEMPLATE: &str = "\
# Kestrel commit message
#
# First line: short summary of the change.
# Blank line, then optional body: why the change was made, and
# anything a reviewer needs that the diff does not show.
#
# Lines starting with # are comments and are removed before
# committing. Git hooks are not run by Kestrel on iPadOS.
";

/// Returns [`DEFAULT_COMMIT_TEMPLATE`].
pub fn default_commit_template() -> &'static str {
    DEFAULT_COMMIT_TEMPLATE
}

/// Cleans an editor-supplied commit message the way git's default
/// cleanup does: drop `#` comment lines, trailing whitespace per
/// line, collapse runs of blank lines to one, and trim leading/
/// trailing blank lines. The result ends with a single newline when
/// non-empty, and is empty when nothing but comments/whitespace was
/// supplied.
///
/// # Examples
///
/// ```
/// use kestrel_git::commit::clean_commit_message;
///
/// assert_eq!(clean_commit_message("# note\nfix bug\n\n\nbody  \n# end\n"), "fix bug\n\nbody\n");
/// assert_eq!(clean_commit_message("# only a comment\n"), "");
/// ```
pub fn clean_commit_message(raw: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    let mut pending_blank = false;
    for line in raw.split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.starts_with('#') {
            continue;
        }
        let line = line.trim_end();
        if line.is_empty() {
            if !out.is_empty() {
                pending_blank = true;
            }
            continue;
        }
        if pending_blank {
            out.push("");
            pending_blank = false;
        }
        out.push(line);
    }
    if out.is_empty() {
        String::new()
    } else {
        let mut cleaned = out.join("\n");
        cleaned.push('\n');
        cleaned
    }
}

impl Repository {
    /// Create a commit from the current index and advance HEAD
    /// (through the branch ref, or detached HEAD itself). Returns the
    /// new commit's hex object id.
    ///
    /// The author/committer come from [`CommitOptions`] overrides or
    /// the repository configuration. When the index tree equals
    /// HEAD's tree this fails with [`GitError::NothingToCommit`]
    /// unless `allow_empty` is set; on an unborn branch an empty
    /// index likewise needs `allow_empty`. Unmerged index entries
    /// fail with [`GitError::UnmergedEntries`].
    ///
    /// # Examples
    ///
    /// ```no_run
    /// # fn main() -> Result<(), kestrel_git::GitError> {
    /// use kestrel_git::commit::CommitOptions;
    /// use kestrel_git::Repository;
    ///
    /// let repo = Repository::open("/path/to/repo")?;
    /// let oid = repo.commit(&CommitOptions {
    ///     message: Some("fix the thing".to_string()),
    ///     ..Default::default()
    /// })?;
    /// println!("{oid}");
    /// # Ok(())
    /// # }
    /// ```
    pub fn commit(&self, options: &CommitOptions) -> Result<String, GitError> {
        self.require_worktree()?;
        let message = resolve_message(options, None)?;
        let author = self.resolve_config_or_override(&options.author, Role::Author)?;
        let committer = self.resolve_config_or_override(&options.committer, Role::Committer)?;

        let state = self.load_index_state()?;
        let tree = self.write_index_tree(&state)?;

        let (parents, head_tree) = match self.inner().head_id() {
            Ok(head) => {
                let head_oid = head.detach();
                let head_commit = self
                    .inner()
                    .find_commit(head_oid)
                    .map_err(|e| GitError::Object(format!("HEAD commit {head_oid}: {e}")))?;
                let tree_id = head_commit
                    .tree_id()
                    .map_err(|e| GitError::Object(format!("HEAD tree: {e}")))?
                    .detach();
                (vec![head_oid], Some(tree_id))
            }
            Err(_) => (Vec::new(), None),
        };
        let empty = match head_tree {
            Some(head_tree) => tree == head_tree,
            None => tree == gix::hash::ObjectId::empty_tree(self.inner().object_hash()),
        };
        if empty && !options.allow_empty {
            return Err(GitError::NothingToCommit);
        }

        let author_sig = author.to_signature();
        let committer_sig = committer.to_signature();
        let mut author_buf = gix::date::parse::TimeBuf::default();
        let mut committer_buf = gix::date::parse::TimeBuf::default();
        let id = self
            .inner()
            .commit_as(
                committer_sig.to_ref(&mut committer_buf),
                author_sig.to_ref(&mut author_buf),
                "HEAD",
                &message,
                tree,
                parents,
            )
            .map_err(|e| GitError::Object(format!("creating commit: {e}")))?;
        Ok(id.detach().to_string())
    }

    /// Amend HEAD: replace the HEAD commit with a new commit carrying
    /// the current index tree and HEAD's parents. Returns the new
    /// commit's hex object id.
    ///
    /// Author identity and author timestamp are preserved from the
    /// commit being amended (like `git commit --amend`), unless
    /// `options.author` overrides the name/email (timestamp still
    /// preserved). The message comes from `options.message` /
    /// `options.template`, or the old message unchanged. Amending a
    /// root commit works — this path writes the commit object and
    /// moves HEAD with a compare-and-swap ref edit instead of
    /// `commit_as`, whose parent check cannot express replacement.
    pub fn amend(&self, options: &CommitOptions) -> Result<String, GitError> {
        self.require_worktree()?;
        let Some(old) = self.head_commit()? else {
            return Err(GitError::NoHeadCommit);
        };
        let message = resolve_message(options, Some(&old.message))?;

        let author = match &options.author {
            Some(id) => {
                let mut owned = owned_from_identity(id, Role::Author)?;
                owned.time = parse_git_time(&old.author_time);
                owned
            }
            None => OwnedSignature {
                name: old.author.name.clone(),
                email: old.author.email.clone(),
                time: parse_git_time(&old.author_time),
            },
        };
        let committer = self.resolve_config_or_override(&options.committer, Role::Committer)?;

        let state = self.load_index_state()?;
        let tree = self.write_index_tree(&state)?;
        let parents: Vec<gix::hash::ObjectId> = old
            .parents
            .iter()
            .map(|p| {
                gix::hash::ObjectId::from_hex(p.as_bytes())
                    .map_err(|e| GitError::Object(format!("parent id {p:?}: {e}")))
            })
            .collect::<Result<Vec<_>, GitError>>()?;
        let old_oid = gix::hash::ObjectId::from_hex(old.oid.as_bytes())
            .map_err(|e| GitError::Object(format!("HEAD id {:?}: {e}", old.oid)))?;

        let commit = gix::objs::Commit {
            message: message.as_str().into(),
            tree,
            author: author.to_signature(),
            committer: committer.to_signature(),
            encoding: None,
            parents: parents.iter().copied().collect(),
            extra_headers: Vec::new(),
        };
        let new_id = self
            .inner()
            .write_object(commit)
            .map_err(|e| GitError::Object(format!("writing amended commit: {e}")))?
            .detach();

        use gix::refs::transaction::{Change, LogChange, PreviousValue, RefEdit, RefLog};
        use gix::refs::Target;
        let edit = RefEdit {
            change: Change::Update {
                log: LogChange {
                    mode: RefLog::AndReference,
                    force_create_reflog: false,
                    message: gix::reference::log::message(
                        "commit (amend)",
                        message.as_bytes().as_bstr(),
                        parents.len(),
                    ),
                },
                expected: PreviousValue::MustExistAndMatch(Target::Object(old_oid)),
                new: Target::Object(new_id),
            },
            name: "HEAD".try_into().expect("static valid refname"),
            deref: true,
        };
        self.inner()
            .edit_reference(edit)
            .map_err(|e| GitError::Object(format!("moving HEAD for amend: {e}")))?;
        Ok(new_id.to_string())
    }

    /// The commit HEAD points at, read back through `gix`, or `None`
    /// when HEAD is unborn (no commits yet) or cannot be resolved.
    pub fn head_commit(&self) -> Result<Option<CommitDetails>, GitError> {
        match self.inner().head_commit() {
            Ok(commit) => Ok(Some(commit_info_from(&commit)?)),
            Err(_) => Ok(None),
        }
    }

    /// Reads the commit with hex id `oid` through `gix`.
    pub fn commit_info(&self, oid: &str) -> Result<CommitDetails, GitError> {
        let oid = gix::hash::ObjectId::from_hex(oid.as_bytes())
            .map_err(|e| GitError::Object(format!("invalid object id {oid:?}: {e}")))?;
        let commit = self
            .inner()
            .find_commit(oid)
            .map_err(|e| GitError::Object(format!("commit {oid}: {e}")))?;
        commit_info_from(&commit)
    }

    /// Writes the tree objects for the index `state` and returns the
    /// root tree id. Intent-to-add entries contribute an empty blob;
    /// sparse directory entries are skipped; unmerged entries are an
    /// error.
    pub(crate) fn write_index_tree(
        &self,
        state: &gix::index::State,
    ) -> Result<gix::hash::ObjectId, GitError> {
        #[derive(Default)]
        struct Node {
            files: Vec<(Vec<u8>, EntryMode, gix::hash::ObjectId)>,
            dirs: BTreeMap<Vec<u8>, Node>,
        }
        fn insert(
            node: &mut Node,
            parts: &[&[u8]],
            mode: EntryMode,
            oid: gix::hash::ObjectId,
            full: &[u8],
        ) -> Result<(), GitError> {
            if parts.len() == 1 {
                if node.files.iter().any(|(name, _, _)| name == parts[0]) {
                    return Err(GitError::Object(format!(
                        "duplicate index entry for {}",
                        String::from_utf8_lossy(full)
                    )));
                }
                node.files.push((parts[0].to_vec(), mode, oid));
                return Ok(());
            }
            insert(
                node.dirs.entry(parts[0].to_vec()).or_default(),
                &parts[1..],
                mode,
                oid,
                full,
            )
        }
        fn write_node(
            repo: &gix::Repository,
            node: &Node,
        ) -> Result<gix::hash::ObjectId, GitError> {
            let mut entries: Vec<gix::objs::tree::Entry> =
                Vec::with_capacity(node.files.len() + node.dirs.len());
            for (name, mode, oid) in &node.files {
                entries.push(gix::objs::tree::Entry {
                    mode: *mode,
                    filename: name.clone().into(),
                    oid: *oid,
                });
            }
            for (name, child) in &node.dirs {
                entries.push(gix::objs::tree::Entry {
                    mode: gix::objs::tree::EntryKind::Tree.into(),
                    filename: name.clone().into(),
                    oid: write_node(repo, child)?,
                });
            }
            // `Entry`'s Ord is git's tree ordering (directories compare
            // as if their names ended in `/`).
            entries.sort();
            repo.write_object(gix::objs::Tree { entries })
                .map(|id| id.detach())
                .map_err(|e| GitError::Object(format!("writing tree: {e}")))
        }

        let mut root = Node::default();
        let empty_blob = self.write_blob(b"")?;
        for (_path, (path, oid, tree_mode, flags, stage)) in
            state.entries_with_paths_by_filter_map(|path, entry| {
                Some((
                    path.to_vec(),
                    entry.id,
                    entry.mode.to_tree_entry_mode(),
                    entry.flags,
                    entry.flags.stage(),
                ))
            })
        {
            if stage != gix::index::entry::Stage::Unconflicted {
                return Err(GitError::UnmergedEntries(
                    String::from_utf8_lossy(&path).into_owned(),
                ));
            }
            let Some(tree_mode) = tree_mode else {
                continue; // sparse-checkout directory cone, not a file
            };
            let oid = if flags.contains(gix::index::entry::Flags::INTENT_TO_ADD) {
                empty_blob
            } else {
                oid
            };
            let parts: Vec<&[u8]> = path.split(|b| *b == b'/').collect();
            if parts
                .iter()
                .any(|p| p.is_empty() || *p == b"." || *p == b"..")
            {
                return Err(GitError::Object(format!(
                    "invalid index path {}",
                    String::from_utf8_lossy(&path)
                )));
            }
            insert(&mut root, &parts, tree_mode, oid, &path)?;
        }
        write_node(self.inner(), &root)
    }

    fn resolve_config_or_override(
        &self,
        override_: &Option<Identity>,
        role: Role,
    ) -> Result<OwnedSignature, GitError> {
        if let Some(id) = override_ {
            return owned_from_identity(id, role);
        }
        let configured = match role {
            Role::Author => self.inner().author(),
            Role::Committer => self.inner().committer(),
        };
        let Some(sig) = configured else {
            return Err(GitError::MissingIdentity(role.name().to_string()));
        };
        let sig =
            sig.map_err(|e| GitError::Object(format!("{} date from config: {e}", role.name())))?;
        let owned = OwnedSignature {
            name: sig.name.to_string(),
            email: sig.email.to_string(),
            time: parse_git_time(sig.time),
        };
        owned.validate(role)?;
        Ok(owned)
    }
}

#[derive(Clone, Copy)]
enum Role {
    Author,
    Committer,
}

impl Role {
    fn name(self) -> &'static str {
        match self {
            Role::Author => "author",
            Role::Committer => "committer",
        }
    }
}

struct OwnedSignature {
    name: String,
    email: String,
    time: gix::date::Time,
}

impl OwnedSignature {
    fn validate(&self, role: Role) -> Result<(), GitError> {
        validate_name_email(&self.name, &self.email, role)
    }

    fn to_signature(&self) -> gix::actor::Signature {
        gix::actor::Signature {
            name: self.name.as_str().into(),
            email: self.email.as_str().into(),
            time: self.time,
        }
    }
}

fn owned_from_identity(id: &Identity, role: Role) -> Result<OwnedSignature, GitError> {
    let name = id.name.trim().to_string();
    let email = id.email.trim().to_string();
    validate_name_email(&name, &email, role)?;
    Ok(OwnedSignature {
        name,
        email,
        time: gix::date::Time::now_local_or_utc(),
    })
}

fn validate_name_email(name: &str, email: &str, role: Role) -> Result<(), GitError> {
    let bad = |field: &str, value: &str| {
        GitError::InvalidIdentity(format!("{} {field} {value:?} is invalid", role.name()))
    };
    if name.trim().is_empty() {
        return Err(bad("name", name));
    }
    if email.trim().is_empty() {
        return Err(bad("email", email));
    }
    for value in [name, email] {
        if value
            .chars()
            .any(|c| c == '\n' || c == '\r' || c == '<' || c == '>' || (c as u32) < 0x20)
        {
            return Err(bad("field", value));
        }
    }
    Ok(())
}

fn parse_git_time(raw: &str) -> gix::date::Time {
    gix::date::parse(raw, None).unwrap_or_default()
}

fn resolve_message(options: &CommitOptions, fallback: Option<&str>) -> Result<String, GitError> {
    if let Some(message) = &options.message {
        let trimmed = message.trim();
        if trimmed.is_empty() {
            return Err(GitError::EmptyCommitMessage);
        }
        return Ok(format!("{trimmed}\n"));
    }
    if let Some(template) = &options.template {
        let cleaned = clean_commit_message(template);
        if cleaned.is_empty() {
            return Err(GitError::EmptyCommitMessage);
        }
        return Ok(cleaned);
    }
    match fallback {
        Some(old) => {
            let trimmed = old.trim();
            if trimmed.is_empty() {
                return Err(GitError::EmptyCommitMessage);
            }
            Ok(format!("{trimmed}\n"))
        }
        None => Err(GitError::EmptyCommitMessage),
    }
}

fn commit_info_from(commit: &gix::Commit<'_>) -> Result<CommitDetails, GitError> {
    let author = commit
        .author()
        .map_err(|e| GitError::Object(format!("author: {e}")))?;
    let committer = commit
        .committer()
        .map_err(|e| GitError::Object(format!("committer: {e}")))?;
    let message_raw = commit
        .message_raw()
        .map_err(|e| GitError::Object(format!("message: {e}")))?;
    Ok(CommitDetails {
        oid: commit.id().detach().to_string(),
        tree_oid: commit
            .tree_id()
            .map_err(|e| GitError::Object(format!("tree: {e}")))?
            .detach()
            .to_string(),
        parents: commit
            .parent_ids()
            .map(|id| id.detach().to_string())
            .collect(),
        author: Identity {
            name: author.name.to_string(),
            email: author.email.to_string(),
        },
        author_time: author.time.to_string(),
        committer: Identity {
            name: committer.name.to_string(),
            email: committer.email.to_string(),
        },
        committer_time: committer.time.to_string(),
        message: String::from_utf8_lossy(message_raw).into_owned(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clean_strips_comments_and_collapses_blanks() {
        assert_eq!(clean_commit_message("# c\nsubject\n"), "subject\n");
        assert_eq!(
            clean_commit_message("\n\nsubject\n\n\n\nbody\n\n"),
            "subject\n\nbody\n"
        );
        assert_eq!(clean_commit_message("# only\n# comments\n"), "");
        assert_eq!(clean_commit_message(""), "");
        assert_eq!(clean_commit_message("  \n\t\n"), "");
        // Trailing whitespace trimmed per line; interior kept.
        assert_eq!(clean_commit_message("a  \nb\t\n"), "a\nb\n");
        // A # after leading spaces is not a comment line in git.
        assert_eq!(
            clean_commit_message("  # not comment\n"),
            "  # not comment\n"
        );
        // CRLF input.
        assert_eq!(
            clean_commit_message("subject\r\nbody\r\n"),
            "subject\nbody\n"
        );
    }

    #[test]
    fn resolve_message_precedence() {
        let opts = CommitOptions {
            message: Some("  explicit  ".to_string()),
            template: Some("from template".to_string()),
            ..Default::default()
        };
        assert_eq!(
            resolve_message(&opts, Some("fallback")).unwrap(),
            "explicit\n"
        );

        let opts = CommitOptions {
            template: Some("# comment\nfrom template\n".to_string()),
            ..Default::default()
        };
        assert_eq!(
            resolve_message(&opts, Some("fallback")).unwrap(),
            "from template\n"
        );

        let opts = CommitOptions::default();
        assert_eq!(
            resolve_message(&opts, Some("old message\n")).unwrap(),
            "old message\n"
        );
        assert!(matches!(
            resolve_message(&opts, None),
            Err(GitError::EmptyCommitMessage)
        ));

        let opts = CommitOptions {
            message: Some("   ".to_string()),
            ..Default::default()
        };
        assert!(matches!(
            resolve_message(&opts, Some("old")),
            Err(GitError::EmptyCommitMessage)
        ));
    }

    #[test]
    fn identity_validation() {
        let owned = owned_from_identity(
            &Identity::new("Ada Lovelace", "ada@example.com"),
            Role::Author,
        )
        .unwrap();
        assert_eq!(owned.name, "Ada Lovelace");
        for (name, email) in [
            ("", "a@b.c"),
            ("  ", "a@b.c"),
            ("Ada", ""),
            ("Ada <ada>", "a@b.c"),
            ("Ada", "a<@b.c"),
            ("Ada\nBob", "a@b.c"),
            ("Ada", "a@b\n@c"),
        ] {
            let result = owned_from_identity(&Identity::new(name, email), Role::Committer);
            assert!(
                matches!(result, Err(GitError::InvalidIdentity(_))),
                "{name:?}/{email:?} must be invalid"
            );
        }
        // Surrounding whitespace is trimmed, not rejected.
        let owned =
            owned_from_identity(&Identity::new("  Ada  ", " ada@example.com "), Role::Author)
                .unwrap();
        assert_eq!(
            (owned.name.as_str(), owned.email.as_str()),
            ("Ada", "ada@example.com")
        );
    }

    #[test]
    fn default_template_is_all_comments() {
        // The shipped template must clean to nothing until the user
        // writes a message: every non-empty line is a comment.
        assert_eq!(clean_commit_message(default_commit_template()), "");
        assert!(default_commit_template().contains("Kestrel commit message"));
    }
}

#[cfg(test)]
mod prop_tests {
    use super::*;
    use tear_pbt::prelude::*;

    /// Proptest's `".*"` regex generator: arbitrary text without newlines.
    fn no_newline_text() -> Gen<String> {
        gens::string().max_len(128).filter(|s| !s.contains('\n'))
    }

    #[test]
    fn clean_is_idempotent_and_comment_free() {
        property(no_newline_text(), |_cx, raw: String| {
            let once = clean_commit_message(&raw);
            prop_assert_eq!(clean_commit_message(&once), once.clone());
            prop_assert!(once.lines().all(|l| !l.starts_with('#')));
            prop_assert!(once.lines().all(|l| l == l.trim_end()));
            if !once.is_empty() {
                prop_assert!(once.ends_with('\n') && !once.ends_with("\n\n"));
                prop_assert!(!once.starts_with('\n'));
            }
        })
        .runs(256)
        .failure_dir("none")
        .check();
    }

    #[test]
    fn visible_text_survives_cleaning() {
        property(
            gens::vec(no_newline_text(), 0..12),
            |_cx, lines: Vec<String>| {
                // If any line is non-comment, non-blank, the cleaned
                // message must be non-empty and contain its trimmed form.
                if let Some(line) = lines
                    .iter()
                    .find(|l| !l.starts_with('#') && !l.trim().is_empty())
                {
                    let raw = lines.join("\n");
                    let cleaned = clean_commit_message(&raw);
                    prop_assert!(!cleaned.is_empty());
                    prop_assert!(cleaned.contains(line.trim_end()));
                }
            },
        )
        .runs(256)
        .failure_dir("none")
        .check();
    }
}
