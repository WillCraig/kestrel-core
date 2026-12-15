//! Fetch, pull and push over HTTPS, SSH and local paths.
//!
//! Network git that works on iOS: **no processes are spawned** by the
//! product paths here.
//!
//! * **HTTPS** uses gix's blocking HTTP transport on reqwest+rustls
//!   (pure Rust TLS, no libcurl/native-tls), with credentials supplied
//!   by a [`CredentialProvider`] — on iOS that is backed by the
//!   Keychain through FFI; the provider also sees `store` actions so
//!   it can persist accepted tokens.
//! * **SSH** uses an in-process russh transport (the same design as
//!   `kestrel-remote`'s client: public-key auth only, host keys
//!   checked through a caller callback before authentication). A
//!   dedicated thread runs a current-thread tokio runtime; russh
//!   channel data is bridged to blocking `Read`/`Write` halves that
//!   plug into gix's transport trait, and the remote command is
//!   `git-upload-pack` / `git-receive-pack`. gix's built-in SSH
//!   transport (which spawns an `ssh` binary) is never used.
//! * **Local paths / `file://`** use gix's file transport. Note that
//!   gix's file transport spawns `git-upload-pack` /
//!   `git-receive-pack` processes, so local-path remotes work on
//!   desktop/testing hosts but not inside the iOS sandbox — SSH and
//!   HTTPS are the iOS transports.
//!
//! Fetch is gix's own negotiation/pack-receive with the configured
//! (named remote) or default (`origin`, for ad-hoc URLs) refspecs.
//! Pull is fetch + fast-forward only: merge and rebase are reported
//! as [`PullOutcome::Diverged`] instead of being attempted. Push has
//! no high-level API in gix 0.77, so it speaks the v0/v1 send-pack
//! protocol directly over the same transports: advertised refs come
//! from the handshake, the packfile (objects reachable from the new
//! tips but not the server-advertised tips, written without deltas)
//! is built locally, and the server's `unpack`/`ok`/`ng` report
//! becomes the [`PushOutcome`]. Progress events are coarse phases
//! plus gix's internal step counts forwarded through
//! [`ProgressSink`].
//!
//! All operations are blocking; run them off the main thread (see
//! the threading model in `ARCHITECTURE.md`). Cancellation is
//! honoured during fetch pack-receipt and checked between push
//! phases.

use std::collections::{BTreeMap, HashSet};
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};

#[cfg(unix)]
use std::os::unix::ffi::OsStringExt;
use std::sync::{Arc, Mutex};

use gix::bstr::BStr;
use gix::protocol::transport::Protocol;
use gix::remote::Direction;
use gix_transport::client::blocking_io::Transport as _;

use crate::repo::{
    bytes_to_path, refuse_symlinked_parent_path, write_atomic, GitError, Repository,
};
use crate::status::CancelToken;
use crate::{transport_for_url, Transport};

/// Which remote to talk to.
#[derive(Debug, Clone, Copy)]
pub enum RemoteRef<'a> {
    /// A configured remote name, e.g. `"origin"`.
    Named(&'a str),
    /// An ad-hoc URL (fetch refspecs default to the `origin` mapping).
    Url(&'a str),
}

/// One HTTPS credential question, derived from gix's credential
/// helper action.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialRequest {
    /// URL being authenticated (scheme://host/path).
    pub url: String,
    /// Username already known (from the URL or config), if any.
    pub username: Option<String>,
}

/// Credentials supplied by a [`CredentialProvider`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Credential {
    pub username: String,
    pub password: String,
}

/// Supplies HTTPS credentials (Keychain-backed on iOS).
pub trait CredentialProvider: Send + Sync {
    /// Return credentials for `request`, or `None` to give up (the
    /// remote will reject the operation as unauthenticated).
    fn get_credentials(&self, request: &CredentialRequest) -> Option<Credential>;
    /// Persist credentials that the remote accepted (store action).
    /// Default: no-op.
    fn store_credentials(&self, _url: &str, _credential: &Credential) {}
}

/// SSH authentication and host-key policy (Keychain-backed on iOS).
pub trait SshAuthProvider: Send + Sync {
    /// PEM/OpenSSH private-key bytes for `user`@`host`, or `None`
    /// when no key is available.
    fn private_key(&self, user: &str, host: &str) -> Option<Vec<u8>>;
    /// Decide whether the presented host key (SHA-256 fingerprint,
    /// base64 without the `SHA256:` prefix) is trusted. Called
    /// before any authentication attempt; a changed key must return
    /// `false` (hard failure, never auto-trusted).
    fn check_host_key(&self, host: &str, port: u16, fingerprint_sha256_b64: &str) -> bool;
}

/// Coarse progress event forwarded to [`ProgressSink`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProgressEvent {
    /// Phase name (e.g. `"handshake"`, `"counting objects"`).
    pub phase: String,
    /// Current step count within the phase, when reported.
    pub current: Option<u64>,
    /// Expected total step count, when known.
    pub maximum: Option<u64>,
}

/// Receives transport progress events.
pub trait ProgressSink: Send + Sync {
    fn progress(&self, event: ProgressEvent);
}

/// Options shared by fetch/pull/push.
pub struct RemoteOptions<'a> {
    /// HTTPS credential callback.
    pub credentials: Option<&'a dyn CredentialProvider>,
    /// SSH key/host-key callback (required for SSH remotes).
    pub ssh: Option<Arc<dyn SshAuthProvider>>,
    /// Optional progress sink.
    pub progress: Option<Arc<dyn ProgressSink>>,
    /// Co-operative cancellation.
    pub cancel: &'a CancelToken,
}

impl<'a> RemoteOptions<'a> {
    /// Options with only cancellation (local remotes, no auth).
    pub fn new(cancel: &'a CancelToken) -> Self {
        RemoteOptions {
            credentials: None,
            ssh: None,
            progress: None,
            cancel,
        }
    }

    fn emit(&self, phase: &str) {
        if let Some(sink) = &self.progress {
            sink.progress(ProgressEvent {
                phase: phase.to_string(),
                current: None,
                maximum: None,
            });
        }
    }
}

/// One remote-tracking ref change produced by a fetch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchedRefUpdate {
    /// Full local ref name, e.g. `refs/remotes/origin/main`.
    pub local_ref: String,
    /// Previous hex oid (`None` for a newly created ref).
    pub old_oid: Option<String>,
    /// New hex oid.
    pub new_oid: String,
}

/// Outcome of a fetch.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct FetchOutcome {
    /// Remote-tracking refs whose value changed.
    pub refs: Vec<FetchedRefUpdate>,
    /// Whether a packfile was received and stored.
    pub received_pack: bool,
}

/// Outcome of a pull (fetch + fast-forward only).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PullOutcome {
    /// Local branch already matched the upstream tip.
    UpToDate,
    /// The branch fast-forwarded (and the worktree was updated).
    FastForwarded {
        branch: String,
        from: String,
        to: String,
    },
    /// Local and upstream diverged; merge/rebase are unsupported.
    Diverged { ahead: u64, behind: u64 },
    /// The current branch has no upstream configured/fetched.
    NoUpstream,
    /// HEAD is detached; nothing was fast-forwarded.
    DetachedHead,
}

/// Per-ref result of a push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushRefOutcome {
    /// Destination ref name as sent, e.g. `refs/heads/main`.
    pub ref_name: String,
    /// Whether the server accepted the update.
    pub accepted: bool,
    /// Server message for rejected refs, when present.
    pub message: Option<String>,
}

/// Outcome of a push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushOutcome {
    /// Whether the pack unpacked successfully on the server.
    pub unpack_ok: bool,
    /// Per-ref results in refspec order.
    pub refs: Vec<PushRefOutcome>,
    /// Packfile size in bytes (0 for delete-only pushes).
    pub pack_bytes: u64,
}

impl Repository {
    /// Fetch from `remote`, updating remote-tracking refs.
    pub fn fetch(
        &self,
        remote: RemoteRef<'_>,
        options: &RemoteOptions<'_>,
    ) -> Result<FetchOutcome, GitError> {
        options.cancel.check()?;
        options.emit("fetch");
        let gix_remote = self.resolve_remote(remote)?;
        let url = self.remote_url(&gix_remote, Direction::Fetch, remote)?;
        let before = self.tracking_refs()?;
        let received_pack = match transport_for_url(&url) {
            Transport::Ssh => {
                let target = parse_ssh_url(&url).ok_or_else(|| {
                    GitError::Object(format!("cannot parse SSH remote URL {url:?}"))
                })?;
                let ssh = options.ssh.as_ref().ok_or_else(|| {
                    GitError::Object(format!(
                        "SSH remote {url:?} requires an SshAuthProvider (private key + host-key check)"
                    ))
                })?;
                let io = ssh_connect(&target, "git-upload-pack", Arc::clone(ssh), options)?;
                let transport = ssh_git_transport(io, &target, Protocol::V2, &url);
                let connection = gix_remote.to_connection_with_transport(transport);
                self.fetch_with(connection, remote, options)?
            }
            _ => {
                let connection = gix_remote
                    .connect(Direction::Fetch)
                    .map_err(|e| GitError::Object(format!("{e}")))?;
                self.fetch_with(connection, remote, options)?
            }
        };
        options.cancel.check()?;
        let after = self.tracking_refs()?;
        let mut refs = Vec::new();
        for (name, new_oid) in &after {
            let old_oid = before.get(name).cloned();
            if old_oid.as_ref() != Some(new_oid) {
                refs.push(FetchedRefUpdate {
                    local_ref: name.clone(),
                    old_oid,
                    new_oid: new_oid.clone(),
                });
            }
        }
        Ok(FetchOutcome {
            refs,
            received_pack,
        })
    }

    fn fetch_with<T>(
        &self,
        connection: gix::remote::Connection<'_, '_, T>,
        remote_ref: RemoteRef<'_>,
        options: &RemoteOptions<'_>,
    ) -> Result<bool, GitError>
    where
        T: gix_transport::client::blocking_io::Transport,
    {
        let mut connection = connection;
        if let Some(provider) = options.credentials {
            connection.set_credentials(credential_callback(provider));
        }
        let mut refmap_options = gix::remote::ref_map::Options::default();
        if matches!(remote_ref, RemoteRef::Url(_)) {
            refmap_options.extra_refspecs = default_fetch_refspecs()?;
        }
        options.emit("handshake");
        let prepare = connection
            .prepare_fetch(
                ForwardingProgress::new(options.progress.clone()),
                refmap_options,
            )
            .map_err(|e| GitError::Object(format!("{e}")))?;
        options.emit("receiving pack");
        let interrupt = options.cancel.arc();
        let outcome = prepare
            .with_reflog_message(gix::remote::fetch::RefLogMessage::Prefixed {
                action: "fetch".to_string(),
            })
            .receive(
                ForwardingProgress::new(options.progress.clone()),
                &interrupt,
            )
            .map_err(|e| GitError::Object(format!("{e}")))?;
        Ok(matches!(
            outcome.status,
            gix::remote::fetch::Status::Change { .. }
        ))
    }

    /// Fetch, then fast-forward the current branch to its upstream.
    ///
    /// Merge and rebase are intentionally unsupported: divergence is
    /// reported as [`PullOutcome::Diverged`]. A fast-forward that
    /// would overwrite uncommitted changes on affected paths fails
    /// naming the paths (same protection as a branch checkout).
    pub fn pull(
        &self,
        remote: RemoteRef<'_>,
        options: &RemoteOptions<'_>,
    ) -> Result<PullOutcome, GitError> {
        let inner = self.inner();
        if inner.is_bare() {
            return Err(GitError::Object(
                "cannot pull into a bare repository".to_string(),
            ));
        }
        options.emit("pull: fetch");
        self.fetch(remote, options)?;
        options.cancel.check()?;

        let Some(head_name) = inner.head_name().ok().flatten() else {
            return Ok(PullOutcome::DetachedHead);
        };
        let branch = head_name.shorten().to_string();
        let Some(tracking) =
            inner.branch_remote_tracking_ref_name(head_name.as_ref(), Direction::Fetch)
        else {
            return Ok(PullOutcome::NoUpstream);
        };
        let tracking = tracking?;
        let upstream_tip = match inner.find_reference(tracking.as_ref()) {
            Ok(reference) => reference.target().try_id().map(|id| id.to_owned()),
            Err(_) => None,
        };
        let Some(upstream_tip) = upstream_tip else {
            return Ok(PullOutcome::NoUpstream);
        };
        let head_tip = match inner.head_id() {
            Ok(id) => id.detach(),
            Err(_) => {
                // Unborn branch: adopt the upstream tip wholesale.
                let tree = peel_tree_id(inner, upstream_tip)?;
                self.reset_worktree_to_tree(tree)?;
                self.set_branch_tip(&branch, upstream_tip)?;
                return Ok(PullOutcome::FastForwarded {
                    branch,
                    from: String::new(),
                    to: upstream_tip.to_string(),
                });
            }
        };
        if head_tip == upstream_tip {
            return Ok(PullOutcome::UpToDate);
        }
        let merge_base = inner
            .merge_base_octopus([head_tip, upstream_tip])
            .ok()
            .map(|id| id.detach());
        if merge_base != Some(head_tip) {
            let ahead = count_reachable(inner, head_tip, merge_base);
            let behind = count_reachable(inner, upstream_tip, merge_base);
            return Ok(PullOutcome::Diverged { ahead, behind });
        }
        options.emit("pull: fast-forward");
        let new_tree = peel_tree_id(inner, upstream_tip)?;
        self.reset_worktree_to_tree(new_tree)?;
        self.set_branch_tip(&branch, upstream_tip)?;
        Ok(PullOutcome::FastForwarded {
            branch,
            from: head_tip.to_string(),
            to: upstream_tip.to_string(),
        })
    }

    /// Push `refspecs` to `remote`.
    ///
    /// Each refspec is `src:dst`, `src` (same name both sides), or
    /// `:dst` (delete); a leading `+` is accepted and ignored (the
    /// server still decides fast-forward policy). `src` may be a
    /// branch name, a full ref name (`refs/heads/x`, `refs/tags/v1`),
    /// or a hex object id. An empty list pushes the current branch
    /// to its upstream branch (or the same-named branch when no
    /// upstream is configured).
    pub fn push(
        &self,
        remote: RemoteRef<'_>,
        refspecs: &[&str],
        options: &RemoteOptions<'_>,
    ) -> Result<PushOutcome, GitError> {
        options.cancel.check()?;
        options.emit("push");
        let inner = self.inner();
        let gix_remote = self.resolve_remote(remote)?;
        let url = self.remote_url(&gix_remote, Direction::Push, remote)?;
        let specs = if refspecs.is_empty() {
            vec![self.default_push_spec()?]
        } else {
            parse_push_refspecs(self, refspecs)?
        };

        let mut transport: Box<dyn gix_transport::client::blocking_io::Transport + Send> =
            match transport_for_url(&url) {
                Transport::Ssh => {
                    let target = parse_ssh_url(&url).ok_or_else(|| {
                        GitError::Object(format!("cannot parse SSH remote URL {url:?}"))
                    })?;
                    let ssh = options.ssh.as_ref().ok_or_else(|| {
                    GitError::Object(format!(
                        "SSH remote {url:?} requires an SshAuthProvider (private key + host-key check)"
                    ))
                })?;
                    let io = ssh_connect(&target, "git-receive-pack", Arc::clone(ssh), options)?;
                    Box::new(ssh_git_transport(io, &target, Protocol::V1, &url))
                }
                _ => {
                    let (gix_url, _) = gix_remote
                        .sanitized_url_and_version(Direction::Push)
                        .map_err(|e| GitError::Object(format!("{e}")))?;
                    gix_transport::client::blocking_io::connect::connect(
                        gix_url,
                        gix_transport::client::blocking_io::connect::Options {
                            version: Protocol::V1,
                            ssh: Default::default(),
                            trace: false,
                        },
                    )
                    .map_err(|e| GitError::Object(format!("{e}")))?
                }
            };

        options.emit("handshake");
        let mut progress = ForwardingProgress::new(options.progress.clone());
        let handshake = gix::protocol::handshake(
            &mut transport,
            gix_transport::Service::ReceivePack,
            credential_callback_opt(options.credentials),
            Vec::new(),
            &mut progress,
        )
        .map_err(|e| GitError::Object(format!("{e}")))?;
        let advertised = advertised_refs(&handshake);

        let mut updates: Vec<PushUpdate> = Vec::new();
        let mut new_tips: Vec<gix::hash::ObjectId> = Vec::new();
        let mut hide: Vec<gix::hash::ObjectId> = advertised.values().copied().collect();
        for spec in specs {
            let old = advertised.get(&spec.dst).copied().unwrap_or(null_oid());
            if let Some(new) = spec.src_oid {
                new_tips.push(new);
                if !old.is_null() {
                    hide.push(old);
                }
            }
            updates.push(PushUpdate {
                force: spec.force,
                dst: spec.dst,
                old,
                new: spec.src_oid,
            });
        }
        // Client-side non-fast-forward check, mirroring `git push`
        // (send-pack): an unforced update whose advertised old value is
        // not an ancestor of the new tip is rejected locally and never
        // sent. (Raw receive-pack accepts some such updates when the
        // claimed old value matches the current ref.)
        let mut local_rejects: Vec<PushRefOutcome> = Vec::new();
        let mut kept_updates: Vec<PushUpdate> = Vec::new();
        for update in updates {
            let non_ff = !update.force
                && !update.old.is_null()
                && update.new.is_some_and(|new| new != update.old)
                && !is_ancestor_of(inner, update.old, update.new.unwrap());
            if non_ff {
                local_rejects.push(PushRefOutcome {
                    ref_name: update.dst,
                    accepted: false,
                    message: Some("non-fast-forward".to_string()),
                });
            } else {
                kept_updates.push(update);
            }
        }
        let updates = kept_updates;
        if updates.is_empty() && !local_rejects.is_empty() {
            return Ok(PushOutcome {
                unpack_ok: true,
                refs: local_rejects,
                pack_bytes: 0,
            });
        }
        options.cancel.check()?;
        options.emit("counting objects");
        let mut objects = collect_push_objects(inner, &new_tips, &hide)?;
        for tip in &new_tips {
            collect_tag_chain(inner, *tip, &mut objects)?;
        }
        let pack = if updates.iter().any(|u| u.new.is_some()) && !objects.is_empty() {
            options.emit("building pack");
            build_pack(inner, &objects)?
        } else {
            Vec::new()
        };
        options.cancel.check()?;
        options.emit("sending pack");

        // The packetline writer frames every write() call itself (even in
        // Binary mode), so ref-update lines are written unframed and the
        // terminating flush goes through write_message. The pack must be
        // raw bytes: dissolve the writer with into_parts() first, whose
        // write half is the underlying transport verbatim.
        let mut writer = transport
            .request(
                gix_transport::client::WriteMode::Binary,
                gix_transport::client::MessageKind::Flush,
                false,
            )
            .map_err(|e| GitError::Object(format!("{e}")))?;
        let zero = null_oid().to_string();
        for (index, update) in updates.iter().enumerate() {
            let new_hex = update
                .new
                .map(|id| id.to_string())
                .unwrap_or_else(|| zero.clone());
            let mut line = format!("{} {} {}\0", update.old, new_hex, update.dst);
            if index == 0 {
                line.push_str("report-status");
            }
            writer.write_all(line.as_bytes()).map_err(io_err)?;
        }
        writer
            .write_message(gix_transport::client::MessageKind::Flush)
            .map_err(io_err)?;
        let (mut write_half, mut reader) = writer.into_parts();
        if !pack.is_empty() {
            write_half.write_all(&pack).map_err(io_err)?;
        }
        write_half.flush().map_err(io_err)?;
        // Dropping the write half signals end-of-pack (half-close for
        // process/SSH transports, body finalization for HTTP).
        drop(write_half);
        let mut response = String::new();
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => response.push_str(&line),
                // The packetline reader surfaces a clean end-of-stream
                // (after the terminating flush) as UnexpectedEof from its
                // 4-byte header read; treat that as EOF, not failure. A
                // genuinely empty/broken response is handled below.
                Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => break,
                Err(e) => return Err(io_err(e)),
            }
        }
        options.emit("done");

        if updates.iter().any(|u| u.new.is_some()) && response.trim().is_empty() {
            return Err(GitError::Object(
                "push failed: server returned no report-status (empty response)".to_string(),
            ));
        }
        let (unpack_ok, messages) = parse_push_report(&response);
        let refs = updates
            .iter()
            .map(|update| {
                let accepted = match messages.get(&update.dst) {
                    Some(msg) => msg.is_empty(),
                    None => unpack_ok || pack.is_empty(),
                };
                PushRefOutcome {
                    ref_name: update.dst.clone(),
                    accepted,
                    message: messages
                        .get(&update.dst)
                        .filter(|m| !m.is_empty())
                        .cloned()
                        .or_else(|| messages.get("*unpack*").cloned()),
                }
            })
            .collect::<Vec<_>>();
        let refs = [local_rejects, refs].concat();
        Ok(PushOutcome {
            unpack_ok: unpack_ok || pack.is_empty(),
            refs,
            pack_bytes: pack.len() as u64,
        })
    }

    fn resolve_remote(&self, remote: RemoteRef<'_>) -> Result<gix::Remote<'_>, GitError> {
        match remote {
            RemoteRef::Named(name) => self
                .inner()
                .find_remote(name)
                .map_err(|e| GitError::Object(format!("remote {name:?}: {e}"))),
            RemoteRef::Url(url) => self
                .inner()
                .remote_at(url)
                .map_err(|e| GitError::Object(format!("{e}"))),
        }
    }

    fn remote_url(
        &self,
        remote: &gix::Remote<'_>,
        direction: Direction,
        fallback: RemoteRef<'_>,
    ) -> Result<String, GitError> {
        if let Some(url) = remote.url(direction) {
            return Ok(url.to_string());
        }
        match fallback {
            RemoteRef::Url(url) => Ok(url.to_string()),
            RemoteRef::Named(name) => Err(GitError::Object(format!(
                "remote {name:?} has no URL configured"
            ))),
        }
    }

    /// Snapshot of `refs/remotes/**` (full name → hex oid).
    fn tracking_refs(&self) -> Result<BTreeMap<String, String>, GitError> {
        let references = self
            .inner()
            .references()
            .map_err(|e| GitError::Walk(format!("{e}")))?;
        let mut out = BTreeMap::new();
        for reference in references
            .remote_branches()
            .map_err(|e| GitError::Walk(format!("{e}")))?
        {
            let reference = reference.map_err(|e| GitError::Walk(format!("{e}")))?;
            if let Some(id) = reference.target().try_id() {
                out.insert(reference.name().to_string(), id.to_string());
            }
        }
        Ok(out)
    }

    fn default_push_spec(&self) -> Result<PushSpec, GitError> {
        let inner = self.inner();
        let head_name = inner
            .head_name()
            .ok()
            .flatten()
            .ok_or_else(|| GitError::Object("HEAD is detached; specify refspecs".into()))?;
        let branch = head_name.shorten().to_string();
        let tip = inner
            .head_id()
            .map(|id| id.detach())
            .map_err(|e| GitError::HeadId(Box::new(e)))?;
        let dst = match inner.branch_remote_tracking_ref_name(head_name.as_ref(), Direction::Push) {
            Some(Ok(tracking)) => {
                let tracking = tracking.to_string();
                match tracking.strip_prefix("refs/remotes/") {
                    Some(rest) => match rest.split_once('/') {
                        Some((_, branch_part)) => format!("refs/heads/{branch_part}"),
                        None => format!("refs/heads/{rest}"),
                    },
                    None => tracking,
                }
            }
            _ => format!("refs/heads/{branch}"),
        };
        Ok(PushSpec {
            src_oid: Some(tip),
            dst,
            force: false,
        })
    }

    fn set_branch_tip(&self, branch: &str, tip: gix::hash::ObjectId) -> Result<(), GitError> {
        let full = format!("refs/heads/{branch}");
        let constraint = match self.inner().find_reference(full.as_str()) {
            Ok(reference) => match reference.target().try_id() {
                Some(current) => gix::refs::transaction::PreviousValue::MustExistAndMatch(
                    gix::refs::Target::Object(current.to_owned()),
                ),
                None => gix::refs::transaction::PreviousValue::MustExist,
            },
            Err(_) => gix::refs::transaction::PreviousValue::MustNotExist,
        };
        let full_name: gix::refs::FullName = full
            .try_into()
            .map_err(|e| GitError::Object(format!("{e}")))?;
        self.inner()
            .reference(full_name, tip, constraint, "pull: fast-forward")
            .map_err(|e| GitError::Object(format!("{e}")))?;
        Ok(())
    }

    /// Replace worktree files + index with `tree`'s content, refusing
    /// when files that would change carry uncommitted changes.
    /// (No `.gitattributes` filter/smudge processing — documented
    /// limitation; contents are written as stored in the odb.)
    fn reset_worktree_to_tree(&self, tree: gix::hash::ObjectId) -> Result<(), GitError> {
        let inner = self.inner();
        let work_dir = inner
            .workdir()
            .ok_or_else(|| GitError::Object("bare repository has no worktree".into()))?
            .to_owned();
        let new_entries = tree_entry_map(self, tree)?;
        let old_entries = match inner.head_id() {
            Ok(head) => tree_entry_map(self, peel_tree_id(inner, head.detach())?)?,
            Err(_) => BTreeMap::new(),
        };
        let mut affected: Vec<PathBuf> = Vec::new();
        for (path, new) in &new_entries {
            if old_entries.get(path) != Some(new) {
                affected.push(path.clone());
            }
        }
        for path in old_entries.keys() {
            if !new_entries.contains_key(path) {
                affected.push(path.clone());
            }
        }
        if !affected.is_empty() {
            let status = self.status()?;
            let conflicts: Vec<PathBuf> = status
                .iter()
                .filter(|e| e.has_uncommitted_changes() && affected.contains(&e.path))
                .map(|e| e.path.clone())
                .collect();
            if !conflicts.is_empty() {
                return Err(GitError::Object(format!(
                    "would overwrite uncommitted changes in: {}",
                    conflicts
                        .iter()
                        .map(|p| p.display().to_string())
                        .collect::<Vec<_>>()
                        .join(", ")
                )));
            }
        }
        // Refuse before mutating anything (issue #774): a
        // symlinked parent would let the removal/write loops below
        // delete or overwrite files outside the worktree.
        for path in &affected {
            refuse_symlinked_parent_path(&work_dir, path)?;
        }
        for path in old_entries.keys() {
            if !new_entries.contains_key(path) {
                let abs = work_dir.join(path);
                if abs.is_file() || abs.is_symlink() {
                    let _ = std::fs::remove_file(&abs);
                }
                prune_empty_dirs(&work_dir, abs.parent());
            }
        }
        for (path, (oid, mode)) in &new_entries {
            if old_entries.get(path) == Some(&(*oid, *mode)) {
                continue;
            }
            let object = inner
                .find_object(*oid)
                .map_err(|e| GitError::Object(format!("{e}")))?;
            let abs = work_dir.join(path);
            if let Some(parent) = abs.parent() {
                std::fs::create_dir_all(parent).map_err(|e| GitError::Object(format!("{e}")))?;
            }
            write_blob_path(&abs, &object.data, *mode)?;
        }
        let mut index = inner
            .index_from_tree(&tree)
            .map_err(|e| GitError::Object(format!("{e}")))?;
        index
            .write(Default::default())
            .map_err(|e| GitError::Object(format!("{e}")))?;
        Ok(())
    }
}

fn null_oid() -> gix::hash::ObjectId {
    gix::hash::ObjectId::from_hex(b"0000000000000000000000000000000000000000")
        .expect("zero hex is a valid object id")
}

fn io_err(e: std::io::Error) -> GitError {
    GitError::Object(format!("{e}"))
}

fn count_reachable(
    inner: &gix::Repository,
    tip: gix::hash::ObjectId,
    prune: Option<gix::hash::ObjectId>,
) -> u64 {
    let platform = inner.rev_walk([tip]);
    let platform = match prune {
        Some(base) => platform.with_hidden([base]),
        None => platform,
    };
    match platform.all() {
        Ok(walk) => walk.count() as u64,
        Err(_) => 0,
    }
}

/// Advertised refs from a v1 handshake as name → tip oid.
fn advertised_refs(handshake: &gix::protocol::Handshake) -> BTreeMap<String, gix::hash::ObjectId> {
    let mut out = BTreeMap::new();
    let Some(refs) = &handshake.refs else {
        return out;
    };
    for reference in refs {
        let (name, object) = match reference {
            gix::protocol::handshake::Ref::Direct {
                full_ref_name,
                object,
            }
            | gix::protocol::handshake::Ref::Symbolic {
                full_ref_name,
                object,
                ..
            } => (full_ref_name.to_string(), *object),
            // Peeled entries describe the peeled target, not the ref
            // value itself; the ref's own entry appears separately.
            gix::protocol::handshake::Ref::Peeled { .. }
            | gix::protocol::handshake::Ref::Unborn { .. } => continue,
        };
        if name != "HEAD" {
            out.insert(name, object);
        }
    }
    out
}

/// Parse a report-status response into `(unpack_ok, per-ref messages)`.
fn parse_push_report(response: &str) -> (bool, BTreeMap<String, String>) {
    let mut unpack_ok = false;
    let mut messages: BTreeMap<String, String> = BTreeMap::new();
    for raw in response.lines() {
        let line = raw.trim_end_matches(['\n', '\r']);
        if line == "unpack ok" {
            unpack_ok = true;
        } else if let Some(rest) = line.strip_prefix("unpack ") {
            messages.insert("*unpack*".to_string(), rest.to_string());
        } else if let Some(rest) = line.strip_prefix("ok ") {
            messages.entry(rest.to_string()).or_default();
        } else if let Some(rest) = line.strip_prefix("ng ") {
            match rest.split_once(' ') {
                Some((name, msg)) => {
                    messages.insert(name.to_string(), msg.to_string());
                }
                None => {
                    messages.insert(rest.to_string(), "rejected".to_string());
                }
            }
        }
    }
    (unpack_ok, messages)
}

struct PushSpec {
    src_oid: Option<gix::hash::ObjectId>,
    dst: String,
    force: bool,
}

struct PushUpdate {
    dst: String,
    old: gix::hash::ObjectId,
    new: Option<gix::hash::ObjectId>,
    force: bool,
}

fn parse_push_refspecs(repo: &Repository, refspecs: &[&str]) -> Result<Vec<PushSpec>, GitError> {
    let mut out = Vec::new();
    for raw in refspecs {
        let force = raw.starts_with('+');
        let spec = raw.strip_prefix('+').unwrap_or(raw);
        let (src, dst) = match spec.split_once(':') {
            Some((src, dst)) => (src, dst),
            None => (spec, spec),
        };
        if dst.is_empty() {
            return Err(GitError::Object(format!("invalid refspec {raw:?}")));
        }
        let dst_full = if dst.starts_with("refs/") {
            dst.to_string()
        } else {
            format!("refs/heads/{dst}")
        };
        let src_oid = if src.is_empty() {
            None
        } else {
            Some(resolve_push_src(repo, src)?)
        };
        out.push(PushSpec {
            src_oid,
            dst: dst_full,
            force,
        });
    }
    Ok(out)
}

fn resolve_push_src(repo: &Repository, src: &str) -> Result<gix::hash::ObjectId, GitError> {
    let inner = repo.inner();
    if let Ok(id) = gix::hash::ObjectId::from_hex(src.as_bytes()) {
        // Must exist locally (a bare hex id that is not an object
        // would fail later at pack time; surface it here).
        inner
            .find_object(id)
            .map_err(|e| GitError::Object(format!("push source {src:?}: {e}")))?;
        return Ok(id);
    }
    let candidates = if src.starts_with("refs/") {
        vec![src.to_string()]
    } else {
        vec![
            format!("refs/heads/{src}"),
            format!("refs/tags/{src}"),
            src.to_string(),
        ]
    };
    for candidate in candidates {
        if let Ok(reference) = inner.find_reference(candidate.as_str()) {
            if let Some(id) = reference.target().try_id() {
                return Ok(id.to_owned());
            }
        }
    }
    if src == "HEAD" {
        return inner
            .head_id()
            .map(|id| id.detach())
            .map_err(|e| GitError::HeadId(Box::new(e)));
    }
    Err(GitError::Object(format!(
        "cannot resolve push source {src:?}"
    )))
}

fn default_fetch_refspecs() -> Result<Vec<gix::refspec::RefSpec>, GitError> {
    let parse = |s: &str| {
        gix::refspec::parse(BStr::new(s), gix::refspec::parse::Operation::Fetch)
            .map(|spec| spec.to_owned())
            .map(|spec| spec.to_owned())
            .map_err(|e| GitError::Object(format!("{e}")))
    };
    Ok(vec![
        parse("+refs/heads/*:refs/remotes/origin/*")?,
        parse("+refs/tags/*:refs/tags/*")?,
    ])
}

/// Bridge gix credential-helper actions to a [`CredentialProvider`].
#[allow(clippy::result_large_err)] // gix protocol::Error is a fixed public API type
fn credential_callback(
    provider: &dyn CredentialProvider,
) -> impl FnMut(gix::credentials::helper::Action) -> gix::credentials::protocol::Result + '_ {
    move |action| credential_action(provider, action)
}

#[allow(clippy::result_large_err)] // gix protocol::Error is a fixed public API type
fn credential_callback_opt<'a>(
    provider: Option<&'a dyn CredentialProvider>,
) -> impl FnMut(gix::credentials::helper::Action) -> gix::credentials::protocol::Result + 'a {
    move |action| match provider {
        Some(provider) => credential_action(provider, action),
        None => Ok(None),
    }
}

#[allow(clippy::result_large_err)] // gix protocol::Error is a fixed public API type
fn credential_action(
    provider: &dyn CredentialProvider,
    action: gix::credentials::helper::Action,
) -> gix::credentials::protocol::Result {
    use gix::credentials::helper::Action;
    match action {
        Action::Get(ctx) => {
            let request = CredentialRequest {
                url: context_url(&ctx),
                username: ctx.username.clone(),
            };
            Ok(provider.get_credentials(&request).map(|cred| {
                let username = if cred.username.is_empty() {
                    ctx.username.clone().unwrap_or_default()
                } else {
                    cred.username.clone()
                };
                gix::credentials::protocol::Outcome {
                    identity: gix::sec::identity::Account {
                        username,
                        password: cred.password.clone(),
                        oauth_refresh_token: None,
                    },
                    next: gix::credentials::helper::NextAction::from(ctx),
                }
            }))
        }
        Action::Store(bytes) => {
            if let Some((url, credential)) = parse_stored_context(&bytes) {
                provider.store_credentials(&url, &credential);
            }
            Ok(None)
        }
        Action::Erase(_) => Ok(None),
    }
}

fn context_url(ctx: &gix::credentials::protocol::Context) -> String {
    if let Some(url) = &ctx.url {
        return url.to_string();
    }
    let protocol = ctx.protocol.as_deref().unwrap_or("https");
    let host = ctx.host.as_deref().unwrap_or_default();
    let path = ctx.path.as_ref().map(|p| p.to_string()).unwrap_or_default();
    if path.is_empty() {
        format!("{protocol}://{host}")
    } else if path.starts_with('/') {
        format!("{protocol}://{host}{path}")
    } else {
        format!("{protocol}://{host}/{path}")
    }
}

fn parse_stored_context(bytes: &[u8]) -> Option<(String, Credential)> {
    let text = String::from_utf8_lossy(bytes);
    let mut fields: BTreeMap<&str, &str> = BTreeMap::new();
    for line in text.lines() {
        if let Some((key, value)) = line.split_once('=') {
            fields.insert(key.trim(), value.trim());
        }
    }
    let url = fields.get("url").map(|s| (*s).to_string()).or_else(|| {
        let protocol = fields.get("protocol")?;
        let host = fields.get("host")?;
        Some(format!("{protocol}://{host}"))
    })?;
    Some((
        url,
        Credential {
            username: fields.get("username").unwrap_or(&"").to_string(),
            password: fields.get("password").unwrap_or(&"").to_string(),
        },
    ))
}

/// Forwards prodash progress points to a [`ProgressSink`].
struct ForwardingProgress {
    sink: Option<Arc<dyn ProgressSink>>,
    state: Arc<Mutex<ProgressState>>,
    counter: Arc<std::sync::atomic::AtomicUsize>,
}

#[derive(Default)]
struct ProgressState {
    name: String,
    maximum: Option<u64>,
}

impl ForwardingProgress {
    fn new(sink: Option<Arc<dyn ProgressSink>>) -> Self {
        ForwardingProgress {
            sink,
            state: Arc::new(Mutex::new(ProgressState::default())),
            counter: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
        }
    }

    fn emit(&self) {
        if let Some(sink) = &self.sink {
            let state = self.state.lock().unwrap();
            sink.progress(ProgressEvent {
                phase: if state.name.is_empty() {
                    "progress".to_string()
                } else {
                    state.name.clone()
                },
                current: Some(self.counter.load(std::sync::atomic::Ordering::Relaxed) as u64),
                maximum: state.maximum,
            });
        }
    }
}

impl gix::progress::Progress for ForwardingProgress {
    fn init(&mut self, max: Option<gix::progress::Step>, _unit: Option<gix::progress::Unit>) {
        self.counter.store(0, std::sync::atomic::Ordering::Relaxed);
        self.state.lock().unwrap().maximum = max.map(|s| s as u64);
        self.emit();
    }

    fn set_name(&mut self, name: String) {
        self.state.lock().unwrap().name = name;
        self.emit();
    }

    fn name(&self) -> Option<String> {
        let state = self.state.lock().unwrap();
        if state.name.is_empty() {
            None
        } else {
            Some(state.name.clone())
        }
    }

    fn id(&self) -> gix::progress::Id {
        gix::progress::UNKNOWN
    }

    fn message(&self, _level: gix::progress::MessageLevel, message: String) {
        if let Some(sink) = &self.sink {
            sink.progress(ProgressEvent {
                phase: message,
                current: None,
                maximum: None,
            });
        }
    }
}

impl gix::progress::Count for ForwardingProgress {
    fn set(&self, value: gix::progress::Step) {
        self.counter
            .store(value, std::sync::atomic::Ordering::Relaxed);
        self.emit();
    }

    fn step(&self) -> gix::progress::Step {
        let value = self
            .counter
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        self.emit();
        value
    }

    fn inc_by(&self, step: gix::progress::Step) {
        self.counter
            .fetch_add(step, std::sync::atomic::Ordering::Relaxed);
        self.emit();
    }

    fn counter(&self) -> gix::progress::StepShared {
        Arc::clone(&self.counter)
    }
}

impl gix::progress::NestedProgress for ForwardingProgress {
    type SubProgress = ForwardingProgress;

    fn add_child(&mut self, name: impl Into<String>) -> Self::SubProgress {
        let mut child = ForwardingProgress::new(self.sink.clone());
        gix::progress::Progress::set_name(&mut child, name.into());
        child
    }

    fn add_child_with_id(
        &mut self,
        name: impl Into<String>,
        _id: gix::progress::Id,
    ) -> Self::SubProgress {
        self.add_child(name)
    }
}

/// Parsed SSH remote target.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SshTarget {
    pub user: String,
    pub host: String,
    pub port: u16,
    pub path: String,
}

/// Parse `ssh://[user@]host[:port]/path` and scp-like
/// `[user@]host:path` URLs. Returns `None` for non-SSH forms.
pub fn parse_ssh_url(url: &str) -> Option<SshTarget> {
    if let Some(rest) = url
        .strip_prefix("ssh://")
        .or_else(|| url.strip_prefix("SSH://"))
    {
        let (authority, path) = rest.split_once('/')?;
        let (user, hostport) = match authority.split_once('@') {
            Some((user, hp)) => (user.to_string(), hp),
            None => ("git".to_string(), authority),
        };
        let (host, port) = match hostport.rsplit_once(':') {
            Some((h, p)) if !p.is_empty() && p.chars().all(|c| c.is_ascii_digit()) => {
                (h.to_string(), p.parse().ok()?)
            }
            _ => (hostport.to_string(), 22),
        };
        return Some(SshTarget {
            user,
            host,
            port,
            path: format!("/{path}"),
        });
    }
    // Scp-like: [user@]host:path with '@' required (see lib.rs).
    if crate::transport_for_url(url) == Transport::Ssh {
        let (user_host, path) = url.split_once(':')?;
        let (user, host) = user_host.split_once('@')?;
        return Some(SshTarget {
            user: user.to_string(),
            host: host.to_string(),
            port: 22,
            path: path.to_string(),
        });
    }
    None
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

struct SshIo {
    reader: SshChannelReader,
    writer: SshChannelWriter,
    /// Remote stderr captured for error reporting.
    stderr: Arc<Mutex<String>>,
    /// Worker thread; detached by design, ends when both channel
    /// halves are dropped.
    _worker: std::thread::JoinHandle<()>,
}

struct SshChannelReader {
    rx: tokio::sync::mpsc::Receiver<Vec<u8>>,
    pending: Vec<u8>,
    pos: usize,
}

impl Read for SshChannelReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        loop {
            if self.pos < self.pending.len() {
                let n = buf.len().min(self.pending.len() - self.pos);
                buf[..n].copy_from_slice(&self.pending[self.pos..self.pos + n]);
                self.pos += n;
                if self.pos == self.pending.len() {
                    self.pending.clear();
                    self.pos = 0;
                }
                return Ok(n);
            }
            match self.rx.blocking_recv() {
                Some(chunk) => {
                    self.pending = chunk;
                    self.pos = 0;
                }
                None => return Ok(0),
            }
        }
    }
}

struct SshChannelWriter {
    tx: tokio::sync::mpsc::Sender<Vec<u8>>,
}

impl Write for SshChannelWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.tx.blocking_send(buf.to_vec()).map_err(|_| {
            std::io::Error::new(std::io::ErrorKind::BrokenPipe, "ssh channel closed")
        })?;
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct SshClientHandler {
    host: String,
    port: u16,
    auth: Arc<dyn SshAuthProvider>,
}

impl russh::client::Handler for SshClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &russh::keys::PublicKeyOrCertificate,
    ) -> Result<bool, russh::Error> {
        let public_key = server_public_key.public_key();
        let rendered = public_key
            .fingerprint(russh::keys::HashAlg::Sha256)
            .to_string();
        let fingerprint = rendered.strip_prefix("SHA256:").unwrap_or(&rendered);
        Ok(self.auth.check_host_key(&self.host, self.port, fingerprint))
    }
}

/// Connect over russh, authenticate, and exec `program` for the
/// repository at `target.path`. Returns once the channel is exec'ing.
fn ssh_connect(
    target: &SshTarget,
    program: &str,
    auth: Arc<dyn SshAuthProvider>,
    options: &RemoteOptions<'_>,
) -> Result<SshIo, GitError> {
    options.emit("ssh connect");
    let pem = auth
        .private_key(&target.user, &target.host)
        .ok_or_else(|| {
            GitError::Object(format!(
                "no SSH private key available for {}@{}",
                target.user, target.host
            ))
        })?;

    let (to_channel_tx, to_channel_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    let (from_channel_tx, from_channel_rx) = tokio::sync::mpsc::channel::<Vec<u8>>(64);
    let (ready_tx, ready_rx) = std::sync::mpsc::sync_channel::<Result<(), String>>(1);
    let stderr: Arc<Mutex<String>> = Arc::new(Mutex::new(String::new()));
    let stderr_worker = Arc::clone(&stderr);
    let target_worker = target.clone();
    let program = program.to_string();
    let worker = std::thread::Builder::new()
        .name("kestrel-git-ssh".to_string())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(rt) => rt,
                Err(e) => {
                    let _ = ready_tx.send(Err(format!("runtime: {e}")));
                    return;
                }
            };
            runtime.block_on(async move {
                let handle = match connect_and_auth(&target_worker, &pem, auth).await {
                    Ok(handle) => {
                        let _ = ready_tx.send(Ok(()));
                        handle
                    }
                    Err(e) => {
                        let _ = ready_tx.send(Err(e));
                        return;
                    }
                };
                let mut channel = match handle.channel_open_session().await {
                    Ok(ch) => ch,
                    Err(_) => return,
                };
                let command = format!("{program} {}", shell_quote(&target_worker.path));
                if channel.exec(false, command.as_bytes()).await.is_err() {
                    return;
                }
                let mut to_channel_rx = to_channel_rx;
                let stderr_sink = Arc::clone(&stderr_worker);
                let pump = tokio::spawn(async move {
                    // Single task owns the channel: forwards inbound data to
                    // the bridge reader and outbound bytes from the bridge
                    // writer, capturing stderr for diagnostics.
                    loop {
                        tokio::select! {
                            msg = channel.wait() => {
                                match msg {
                                    Some(russh::ChannelMsg::Data { data }) => {
                                        if from_channel_tx.send(data.to_vec()).await.is_err() {
                                            break;
                                        }
                                    }
                                    Some(russh::ChannelMsg::ExtendedData { data, .. }) => {
                                        let mut buf = stderr_sink.lock().unwrap();
                                        if buf.len() < 8192 {
                                            let room = 8192 - buf.len();
                                            buf.push_str(&String::from_utf8_lossy(
                                                &data[..data.len().min(room)],
                                            ));
                                        }
                                    }
                                    Some(russh::ChannelMsg::Close) | None => break,
                                    Some(_) => {}
                                }
                            }
                            bytes = to_channel_rx.recv() => {
                                match bytes {
                                    Some(bytes) => {
                                        if channel.data(std::io::Cursor::new(bytes)).await.is_err() {
                                            break;
                                        }
                                    }
                                    None => {
                                        let _ = channel.eof().await;
                                        break;
                                    }
                                }
                            }
                        }
                    }
                });
                let _ = pump.await;
            });
        })
        .map_err(|e| GitError::Object(format!("spawn ssh worker: {e}")))?;

    match ready_rx.recv_timeout(std::time::Duration::from_secs(30)) {
        Ok(Ok(())) => Ok(SshIo {
            reader: SshChannelReader {
                rx: from_channel_rx,
                pending: Vec::new(),
                pos: 0,
            },
            writer: SshChannelWriter { tx: to_channel_tx },
            stderr,
            _worker: worker,
        }),
        Ok(Err(e)) => Err(GitError::Object(format!("ssh: {e}"))),
        Err(_) => Err(GitError::Object(
            "ssh: timed out establishing connection".to_string(),
        )),
    }
}

async fn connect_and_auth(
    target: &SshTarget,
    pem: &[u8],
    auth: Arc<dyn SshAuthProvider>,
) -> Result<russh::client::Handle<SshClientHandler>, String> {
    let config = Arc::new(russh::client::Config::default());
    let handler = SshClientHandler {
        host: target.host.clone(),
        port: target.port,
        auth,
    };
    let mut handle = russh::client::connect(config, (target.host.as_str(), target.port), handler)
        .await
        .map_err(|e| {
            if matches!(e, russh::Error::UnknownKey) {
                format!(
                    "host key rejected for {}:{} (fingerprint not accepted by SshAuthProvider)",
                    target.host, target.port
                )
            } else {
                format!("connect: {e}")
            }
        })?;
    let pem_text =
        std::str::from_utf8(pem).map_err(|_| "private key is not PEM/OpenSSH text".to_string())?;
    let key = russh::keys::decode_secret_key(pem_text, None)
        .map_err(|e| format!("decode private key: {e}"))?;
    let hash_alg = if key.algorithm().is_rsa() {
        match handle.best_supported_rsa_hash().await {
            Ok(Some(Some(alg))) => Some(alg),
            _ => Some(russh::keys::HashAlg::Sha256),
        }
    } else {
        None
    };
    let authenticated = handle
        .authenticate_publickey(
            target.user.clone(),
            russh::keys::PrivateKeyWithHashAlg::new(Arc::new(key), hash_alg),
        )
        .await
        .map_err(|e| format!("auth: {e}"))?;
    if !authenticated.success() {
        return Err(format!(
            "authentication failed for {}@{}",
            target.user, target.host
        ));
    }
    Ok(handle)
}

fn ssh_git_transport(
    io: SshIo,
    target: &SshTarget,
    version: Protocol,
    url: &str,
) -> gix_transport::client::git::blocking_io::Connection<SshChannelReader, SshChannelWriter> {
    let _ = &io.stderr;
    let _ = &io._worker;
    gix_transport::client::git::blocking_io::Connection::new(
        io.reader,
        io.writer,
        version,
        target.path.as_str(),
        Some((target.host.clone(), Some(target.port))),
        gix_transport::client::git::ConnectMode::Process,
        false,
    )
    .custom_url(Some(url.to_string().into()))
}

/// Collect objects reachable from `tips` but not from `hide` tips:
/// commits via revwalk (hiding peeled hide-commits), then each
/// commit's full tree closure.
fn collect_push_objects(
    inner: &gix::Repository,
    tips: &[gix::hash::ObjectId],
    hide: &[gix::hash::ObjectId],
) -> Result<Vec<gix::hash::ObjectId>, GitError> {
    let mut seen: HashSet<gix::hash::ObjectId> = HashSet::new();
    let mut ordered: Vec<gix::hash::ObjectId> = Vec::new();

    let commit_tips: Vec<gix::hash::ObjectId> = tips
        .iter()
        .filter_map(|tip| peel_to_commit_id(inner, *tip))
        .collect();
    if !commit_tips.is_empty() {
        let hide_commits: Vec<gix::hash::ObjectId> = hide
            .iter()
            .filter_map(|tip| peel_to_commit_id(inner, *tip))
            .collect();
        let platform = inner.rev_walk(commit_tips);
        let platform = if hide_commits.is_empty() {
            platform
        } else {
            platform.with_hidden(hide_commits)
        };
        let walk = platform.all().map_err(|e| GitError::Walk(format!("{e}")))?;
        for item in walk {
            let info = item.map_err(|e| GitError::Walk(format!("{e}")))?;
            if seen.insert(info.id) {
                ordered.push(info.id);
            }
            let tree_id = peel_tree_id(inner, info.id)?;
            collect_tree(inner, tree_id, &mut seen, &mut ordered)?;
        }
    }
    Ok(ordered)
}

fn collect_tag_chain(
    inner: &gix::Repository,
    mut id: gix::hash::ObjectId,
    ordered: &mut Vec<gix::hash::ObjectId>,
) -> Result<(), GitError> {
    loop {
        let object = inner
            .find_object(id)
            .map_err(|e| GitError::Object(format!("{e}")))?;
        if object.kind != gix::objs::Kind::Tag {
            return Ok(());
        }
        if ordered.contains(&id) {
            return Ok(());
        }
        ordered.push(id);
        let tag = object
            .try_into_tag()
            .map_err(|e| GitError::Object(format!("{e}")))?;
        id = tag
            .target_id()
            .map_err(|e| GitError::Object(format!("{e}")))?
            .detach();
    }
}

fn collect_tree(
    inner: &gix::Repository,
    tree_id: gix::hash::ObjectId,
    seen: &mut HashSet<gix::hash::ObjectId>,
    ordered: &mut Vec<gix::hash::ObjectId>,
) -> Result<(), GitError> {
    if !seen.insert(tree_id) {
        return Ok(());
    }
    ordered.push(tree_id);
    let object = inner
        .find_object(tree_id)
        .map_err(|e| GitError::Object(format!("{e}")))?;
    let tree = object
        .try_into_tree()
        .map_err(|e| GitError::Object(format!("{e}")))?;
    for entry in tree
        .iter()
        .map(|e| e.map_err(|e| GitError::Object(format!("{e}"))))
    {
        let entry = entry.map_err(|e| GitError::Object(format!("{e}")))?;
        if entry.mode().is_commit() {
            continue;
        }
        if entry.mode().is_tree() {
            collect_tree(inner, entry.id().detach(), seen, ordered)?;
        } else if seen.insert(entry.id().detach()) {
            ordered.push(entry.id().detach());
        }
    }
    Ok(())
}

/// Whether `ancestor` is an ancestor of (or equal to) `descendant`,
/// determined by walking `descendant`'s history in the local object
/// store (mirroring send-pack). The advertised old tip may not exist
/// locally at all — then it cannot be an ancestor. Non-commit
/// descendants report `true` so the server arbitrates exotic refspecs.
fn is_ancestor_of(
    inner: &gix::Repository,
    ancestor: gix::hash::ObjectId,
    descendant: gix::hash::ObjectId,
) -> bool {
    let Some(desc) = peel_to_commit_id(inner, descendant) else {
        return true;
    };
    let anc = peel_to_commit_id(inner, ancestor).unwrap_or(ancestor);
    if anc == desc {
        return true;
    }
    let walk = match inner.rev_walk([desc]).all() {
        Ok(walk) => walk,
        Err(_) => return false,
    };
    for item in walk {
        match item {
            Ok(info) if info.id == anc => return true,
            Ok(_) => {}
            Err(_) => break,
        }
    }
    false
}

fn peel_to_commit_id(
    inner: &gix::Repository,
    id: gix::hash::ObjectId,
) -> Option<gix::hash::ObjectId> {
    let object = inner.find_object(id).ok()?;
    // gix's peel_to_commit resolves tags; a commit is already peeled.
    if object.kind == gix::objs::Kind::Commit {
        return Some(id);
    }
    object.peel_to_commit().ok().map(|c| c.id)
}

fn peel_tree_id(
    inner: &gix::Repository,
    commit: gix::hash::ObjectId,
) -> Result<gix::hash::ObjectId, GitError> {
    let object = inner
        .find_object(commit)
        .map_err(|e| GitError::Object(format!("{e}")))?;
    let tree = object
        .peel_to_tree()
        .map_err(|e| GitError::Object(format!("{e}")))?;
    Ok(tree.id)
}

/// Build a packfile v2 (no deltas) containing `objects`.
fn build_pack(
    inner: &gix::Repository,
    objects: &[gix::hash::ObjectId],
) -> Result<Vec<u8>, GitError> {
    let mut pack: Vec<u8> = Vec::new();
    pack.extend_from_slice(b"PACK");
    pack.extend_from_slice(&2u32.to_be_bytes());
    pack.extend_from_slice(&(objects.len() as u32).to_be_bytes());
    for id in objects {
        let object = inner
            .find_object(*id)
            .map_err(|e| GitError::Object(format!("{e}")))?;
        let type_code = match object.kind {
            gix::objs::Kind::Commit => 1u8,
            gix::objs::Kind::Tree => 2,
            gix::objs::Kind::Blob => 3,
            gix::objs::Kind::Tag => 4,
        };
        write_pack_header(&mut pack, type_code, object.data.len() as u64);
        let mut encoder = flate2::write::ZlibEncoder::new(pack, flate2::Compression::default());
        encoder
            .write_all(&object.data)
            .map_err(|e| GitError::Object(format!("{e}")))?;
        pack = encoder
            .finish()
            .map_err(|e| GitError::Object(format!("{e}")))?;
    }
    let mut hasher = gix::hash::hasher(gix::hash::Kind::Sha1);
    hasher.update(&pack);
    let trailer = hasher
        .try_finalize()
        .map_err(|e| io_err(std::io::Error::other(e.to_string())))?;
    pack.extend_from_slice(trailer.as_slice());
    Ok(pack)
}

fn write_pack_header(out: &mut Vec<u8>, type_code: u8, size: u64) {
    let mut value = size;
    let mut first = (type_code << 4) | (value as u8 & 0x0f);
    value >>= 4;
    if value > 0 {
        first |= 0x80;
    }
    out.push(first);
    while value > 0 {
        let mut byte = (value as u8) & 0x7f;
        value >>= 7;
        if value > 0 {
            byte |= 0x80;
        }
        out.push(byte);
    }
}

/// Flattened tree entries: path → (oid, mode bits). Gitlinks skipped.
fn tree_entry_map(
    repo: &Repository,
    tree: gix::hash::ObjectId,
) -> Result<BTreeMap<PathBuf, (gix::hash::ObjectId, u32)>, GitError> {
    let index = repo
        .inner()
        .index_from_tree(&tree)
        .map_err(|e| GitError::Object(format!("{e}")))?;
    let mut out = BTreeMap::new();
    for entry in index.entries() {
        if entry.mode == gix::index::entry::Mode::COMMIT {
            continue;
        }
        let path: &[u8] = entry.path(&index).as_ref();
        out.insert(bytes_to_path(path), (entry.id, entry.mode.bits()));
    }
    Ok(out)
}

fn write_blob_path(abs: &Path, data: &[u8], mode_bits: u32) -> Result<(), GitError> {
    if mode_bits == 0o120000 {
        // Symlink blob: replace whatever is there with a fresh link
        // (an atomic rename cannot create a symlink).
        let _ = std::fs::remove_file(abs);
        #[cfg(unix)]
        {
            // Byte-exact target (issue #588): symlink targets are
            // arbitrary bytes on Unix, and staging already preserves
            // them via os_str_bytes — a lossy UTF-8 decode here
            // mangled non-UTF8 targets into U+FFFD on checkout, so
            // stage -> checkout was not a round trip.
            let target = std::ffi::OsString::from_vec(data.to_vec());
            std::os::unix::fs::symlink(target, abs)
                .map_err(|e| GitError::Object(format!("{e}")))?;
        }
        #[cfg(not(unix))]
        {
            write_atomic(abs, data).map_err(|e| GitError::Object(format!("{e}")))?;
        }
    } else {
        // Regular file: atomic temp+rename (issue #453) so a crash
        // mid-checkout leaves the old file or the new file, never a
        // torn one. The rename also replaces an existing symlink
        // itself rather than writing through it.
        write_atomic(abs, data).map_err(|e| GitError::Object(format!("{e}")))?;
        #[cfg(unix)]
        {
            // Normalize the exec bit to the blob mode (issue #502):
            // write_atomic copies an existing file's mode onto the
            // temp file, so checking out 100644 over a 0755 file
            // would otherwise leave it executable (a phantom
            // mode-change in status). Adjust only the 0o111 bits,
            // preserving the read/write bits write_atomic produced.
            use std::os::unix::fs::PermissionsExt;
            if let Ok(metadata) = std::fs::metadata(abs) {
                let mode = metadata.permissions().mode();
                let want_exec = mode_bits == 0o100755;
                let has_exec = mode & 0o111 != 0;
                if want_exec != has_exec {
                    let adjusted = if want_exec {
                        mode | 0o111
                    } else {
                        mode & !0o111
                    };
                    let _ =
                        std::fs::set_permissions(abs, std::fs::Permissions::from_mode(adjusted));
                }
            }
        }
    }
    Ok(())
}

fn prune_empty_dirs(root: &Path, mut dir: Option<&Path>) {
    while let Some(path) = dir {
        if path == root || !path.starts_with(root) {
            break;
        }
        match std::fs::remove_dir(path) {
            Ok(()) => dir = path.parent(),
            Err(_) => break,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ssh_urls() {
        let t = parse_ssh_url("ssh://git@github.com/WillCraig/kestrel.git").unwrap();
        assert_eq!(
            (t.user.as_str(), t.host.as_str(), t.port, t.path.as_str()),
            ("git", "github.com", 22, "/WillCraig/kestrel.git")
        );
        let t = parse_ssh_url("ssh://alice@example.com:2222/srv/repo.git").unwrap();
        assert_eq!(
            (t.user.as_str(), t.host.as_str(), t.port, t.path.as_str()),
            ("alice", "example.com", 2222, "/srv/repo.git")
        );
        let t = parse_ssh_url("ssh://example.com/repo.git").unwrap();
        assert_eq!(t.user, "git");
        assert_eq!(
            parse_ssh_url("git@github.com:WillCraig/kestrel.git").map(|t| (t.user, t.host, t.path)),
            Some((
                "git".to_string(),
                "github.com".to_string(),
                "WillCraig/kestrel.git".to_string()
            ))
        );
        assert!(parse_ssh_url("https://github.com/x/y").is_none());
        assert!(parse_ssh_url("/tmp/repo").is_none());
        assert!(parse_ssh_url("git@github.com").is_none());
    }

    #[test]
    fn pack_headers() {
        let mut out = Vec::new();
        write_pack_header(&mut out, 1, 0);
        assert_eq!(out, vec![0x10]);
        let mut out = Vec::new();
        write_pack_header(&mut out, 3, 0x1234);
        let mut size = (out[0] & 0x0f) as u64;
        let mut shift = 4;
        let mut i = 1;
        loop {
            size |= ((out[i] & 0x7f) as u64) << shift;
            let cont = out[i] & 0x80 != 0;
            i += 1;
            shift += 7;
            if !cont {
                break;
            }
        }
        assert_eq!(size, 0x1234);
        assert_eq!((out[0] >> 4) & 0x07, 3); // type bits, excluding continuation
    }

    #[test]
    fn shell_quoting_is_safe() {
        assert_eq!(shell_quote("/srv/repo.git"), "'/srv/repo.git'");
        assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    }

    #[test]
    fn push_report_parsing() {
        let (ok, messages) =
            parse_push_report("unpack ok\nok refs/heads/main\nng refs/heads/dev rejected: bad\n");
        assert!(ok);
        assert_eq!(
            messages.get("refs/heads/main").map(|s| s.as_str()),
            Some("")
        );
        assert_eq!(
            messages.get("refs/heads/dev").map(|s| s.as_str()),
            Some("rejected: bad")
        );
        let (ok, messages) = parse_push_report("unpack error index-pack failed\n");
        assert!(!ok);
        assert!(messages.contains_key("*unpack*"));
    }

    struct FixedProvider;
    impl CredentialProvider for FixedProvider {
        fn get_credentials(&self, request: &CredentialRequest) -> Option<Credential> {
            assert_eq!(request.url, "https://example.com/repo.git");
            Some(Credential {
                username: "will".to_string(),
                password: "secret-token".to_string(),
            })
        }
    }

    /// Issue #502: checking out a 100644 blob over an existing 0755
    /// worktree file must clear the exec bit (`write_atomic` copies
    /// the existing mode onto the temp file, and the old code only
    /// ever *set* exec for 100755). The reverse direction sets it.
    #[cfg(unix)]
    #[test]
    fn write_blob_path_normalizes_exec_bit_both_ways() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!(
            "kestrel-git-exec-bit-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("script.sh");
        let mode_of = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;

        // Start 0755 on disk; blob mode 100644 must clear exec bits
        // while leaving content exact.
        std::fs::write(&file, b"old").unwrap();
        std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        write_blob_path(&file, b"new", 0o100644).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"new");
        assert_eq!(
            mode_of(&file) & 0o111,
            0,
            "100644 checkout must clear exec bits, mode is {:o}",
            mode_of(&file)
        );

        // And 100755 over the now-0644 file sets them again.
        write_blob_path(&file, b"newer", 0o100755).unwrap();
        assert_eq!(std::fs::read(&file).unwrap(), b"newer");
        assert_ne!(
            mode_of(&file) & 0o111,
            0,
            "100755 checkout must set exec bits, mode is {:o}",
            mode_of(&file)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn write_blob_path_symlink_target_is_byte_exact() {
        // Regression (issue #588): the target was built with
        // String::from_utf8_lossy, mangling non-UTF8 target bytes
        // into U+FFFD — while staging (stage_one_worktree_file)
        // preserves them byte-exactly, so a round trip corrupted
        // the link.
        use std::os::unix::ffi::OsStrExt;
        let dir = std::env::temp_dir().join(format!(
            "kestrel-git-symlink-bytes-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let link = dir.join("link");
        let target: &[u8] = &[0xFF, b'-', 0x80, b'x'];
        write_blob_path(&link, target, 0o120000).unwrap();
        let got = std::fs::read_link(&link).unwrap();
        assert_eq!(got.as_os_str().as_bytes(), target);
        // And replacing an existing regular file with the symlink
        // blob works (remove + create path).
        std::fs::remove_file(&link).unwrap();
        std::fs::write(&link, b"plain").unwrap();
        write_blob_path(&link, b"other", 0o120000).unwrap();
        assert_eq!(std::fs::read_link(&link).unwrap(), Path::new("other"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn credential_action_roundtrip() {
        let provider = FixedProvider;
        let action = gix::credentials::helper::Action::get_for_url("https://example.com/repo.git");
        let outcome = credential_action(&provider, action)
            .expect("credential result")
            .expect("credentials returned");
        assert_eq!(outcome.identity.username, "will");
        assert_eq!(outcome.identity.password, "secret-token");
        let stored = b"protocol=https\nhost=example.com\npath=repo.git\nusername=will\npassword=secret-token\nurl=https://example.com/repo.git\n";
        let (url, cred) = parse_stored_context(stored).expect("parsed store context");
        assert_eq!(url, "https://example.com/repo.git");
        assert_eq!(cred.password, "secret-token");
    }
}
