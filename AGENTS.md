# kestrel-core — agent instructions

See README.md for the project.

<!-- will-agent-hygiene v1 2026-12-21 -->
## Agent hygiene — finish clean (hard rule)

You are not done when the code works. You are done when nothing you created
is left lying around. Disk and branches have run away before (Mac 5 GiB free,
Dec 2026); do not add to it.

1. **Work only where you were put.** Your assigned worktree/project. Never
   edit root `main`, never scratch-clone a repo that has a registered T3
   project, scratch in `/tmp`, not the repo.
2. **Commit and push everything you intend to keep.** Uncommitted or
   unpushed work at the end of a run is a failure, not a handover. If you
   cannot finish, still commit+push what exists on your branch (WIP commit
   is fine) and say so.
3. **PR it.** Code changes go up as a PR against `main` (`Closes #N` when
   there is an issue, tests actually run with counts). Docs-only and
   clean+safe+green PRs self-merge; holds are only art gates Will named,
   data/signing/release risk, credentials, destructive ops, explicit
   eyeballs. Merge with `--delete-branch` (repos also delete head on merge).
   Never squash a subtree/monorepo history merge — merge commit.
4. **Delete your branch when it lands.** After merge/close: remote branch
   gone (verify), local branch deleted, `git fetch --prune`. Never delete
   `main`, long-lived/kept branches named in the brief, or anyone else's
   branch.
5. **Clean your build artifacts before you finish.** Remove what you made:
   `target/`, DerivedData for your build, `.build/`, `node_modules` you
   installed, renders/exports not committed. Regenerable = delete it.
   Never delete tracked files, user data, caches other threads are using,
   or anything outside your worktree you did not create.
6. **Worktree:** you usually cannot remove the worktree you are running in.
   Leave it **git-clean and pushed** so settle can remove it, and end your
   report with the exact worktree path + `safe to remove: yes/no + why`.
   If you are a coordinator/merger, remove finished slices' worktrees
   yourself (`git worktree remove`, then prune) — never dirty, unpushed,
   live, or coordinator trees.
7. **Settle yourself.** When your run is truly finished, settle your own
   T3 thread if your tools allow it; otherwise say `ready to settle` in
   the final line. Only running work or work genuinely awaiting Will
   stays unsettled.
8. **Check disk before heavy builds.** Under 20 GiB free: no parallel
   build-heavy work; clean your own artifacts first or report. Never dump
   whole config directories or print secrets.
9. **Final report must include a hygiene line:** branch/PR state, branch
   deleted or why not, artifacts cleaned (approx size), worktree path +
   safe-to-remove, thread settled/ready. No hygiene line = not done.

If a brief contradicts this (e.g. "no merge", "keep the worktree"), the
brief wins for that item — say which item you skipped and why.
<!-- /will-agent-hygiene -->
