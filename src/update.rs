// Copyright (c) 2026 Mikko Tanner. All rights reserved.

/*!
Diff-rescan ("update") for [`DirTree`]: re-list a directory and apply
the differences to the tree - insert entries that appeared, remove
entries that vanished, replace entries whose inode changed, and
optionally recurse into unchanged subdirectories to diff them too.

This is the repair primitive behind [`TreeOp::Update`], the inotify
queue-overflow recovery in [`TreeWatcher`](super::TreeWatcher), and
[`DirTree::apply_changes`], which applies what any other change source
(fanotify, a change log, a poll) reports. Unlike
a blind re-scan (which can only ever add nodes), the diff detects and
removes stale tree entries as well.

Policy matches the walk: what a diff leaves is what a walk would have
built. [`Filters`](super::Filters) are honored (a filtered-out entry is
treated as absent from disk, so tree entries admitted by earlier, laxer
filters get removed), and so is the tree's [`Visitor`](super::Visitor),
in the context the walk gives it (the scope, the names, the depth from
the walk root), rebuilt from the tree:

- `visit_dir` sees the fresh listing of each directory the diff lists:
  its verdict refreshes the tag, sets the scope its entries are diffed
  under, and a declined directory keeps no entries;
- `prune_child` drops entries as in the walk: a pruned entry is absent,
  like a filtered one;
- `visit_file` decides on each file the diff adds or replaces (with a
  file mode that stores none, that is every file it did not have stored
  before), `Store` keeping it as in the walk;
- a subtree that appeared is walked in the context of the directory it
  appeared in (in a tree that walks recursively, even by a diff that
  does not recurse), and one whose scope changed is walked again in
  full, since everything below was decided under the other scope.

A directory the pre-check skips is not visited: nothing in its listing
changed. In Name filemode files carry no inode, so file replacement is
undetectable there; adds and removes still work.
*/

use super::dirtree::{DirAt, DirTree, ENTRY_BATCH_MIN, MAX_RECURSE_DEPTH, WalkState};
use super::event::{FaultKind, TreeEvent, TreeOp};
use super::hash::DirTreeXxh3Hasher;
use super::conf::NodeCounts;
use super::dirtree::NewChild;
use super::node::{Child, DirTreeHashMap, Directory, FileEntry, FileKind, NodeRef, ctime_stamp};
use super::osname::{decode_os, encode_os};
use super::visitor::{DirContext, FileContext, FileVerdict, ScopeTag, Visitor, WalkContext};

use dirhandle::{DirFd, DirHandle, EntryExt, nix::sys::stat::fstat};
use rayon::prelude::*;
use timesince::SecondsSinceEpoch;
use tracing::{debug, instrument, trace};

use std::{
    borrow::Cow,
    collections::HashSet,
    ffi::OsStr,
    fmt::{self, Display, Formatter},
    ops::AddAssign,
    io::{Error, ErrorKind},
    os::fd::{AsRawFd, BorrowedFd, OwnedFd},
    path::{Path, PathBuf},
    sync::Arc,
    sync::atomic::{AtomicU32, Ordering::Relaxed},
};

/**
A directory's ctime must be this many seconds older than the start of a
full diff for that diff to establish a pre-check baseline. A change
landing within the stamp's own timestamp granule would not move it, so
a fresher stamp cannot prove "unchanged" later (mirrors dirhandle's
slack).
*/
const MTIME_SLACK_SECS: u64 = 2;

/// Counters describing what a [`DirTree::update`] pass changed.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpdateStats {
    /// Directories whose entry lists were diffed.
    pub scanned_dirs: u32,
    /// Directories skipped by the mtime/ctime pre-check (a single stat
    /// showed the entry list cannot have changed since the last scan).
    pub skipped_dirs: u32,
    pub added_dirs: u32,
    pub added_files: u32,
    /// Special files added (see [FileKind]).
    pub added_specials: u32,
    /// Directory nodes removed (including subtree contents).
    pub removed_dirs: u32,
    /// File nodes / name entries removed (including subtree contents).
    pub removed_files: u32,
    /// Special file nodes removed (including subtree contents).
    pub removed_specials: u32,
    /// Entries whose inode or type changed (counted once each; their
    /// old subtree contents are included in the removed counters).
    pub replaced: u32,
    pub errors: u32,
}

impl UpdateStats {
    /// Whether the pass changed the tree at all.
    pub fn changed(&self) -> bool {
        self.added_dirs != 0
            || self.added_files != 0
            || self.added_specials != 0
            || self.removed_dirs != 0
            || self.removed_files != 0
            || self.removed_specials != 0
            || self.replaced != 0
    }
}

impl Display for UpdateStats {
    fn fmt(&self, f: &mut Formatter) -> fmt::Result {
        write!(
            f,
            "+{}d/+{}f/+{}s, -{}d/-{}f/-{}s, ~{} replaced ({} dirs diffed, {} skipped, {} errors)",
            self.added_dirs,
            self.added_files,
            self.added_specials,
            self.removed_dirs,
            self.removed_files,
            self.removed_specials,
            self.replaced,
            self.scanned_dirs,
            self.skipped_dirs,
            self.errors
        )
    }
}

impl AddAssign for UpdateStats {
    fn add_assign(&mut self, o: Self) {
        self.scanned_dirs += o.scanned_dirs;
        self.skipped_dirs += o.skipped_dirs;
        self.added_dirs += o.added_dirs;
        self.added_files += o.added_files;
        self.added_specials += o.added_specials;
        self.removed_dirs += o.removed_dirs;
        self.removed_files += o.removed_files;
        self.removed_specials += o.removed_specials;
        self.replaced += o.replaced;
        self.errors += o.errors;
    }
}

/**
A change to apply to a tree ([`DirTree::apply_changes`]), as a change
source reports it. Each names the directory by its node: a source that
has a directory fd (fanotify's file handles, through
`open_by_handle_at`) finds it with [`DirTree::dir_by_fd`]. A file
changed in place needs none: the tree holds no content, and its entry
stays the same.
*/
#[derive(Clone, Debug)]
pub enum TreeChange {
    /// Entries of this directory came, went or were replaced: diff its listing.
    Dir(Arc<Directory>),
    /// Anything below this directory may have changed: diff the whole subtree.
    Subtree(Arc<Directory>),
    /// The source lost changes (its queue overflowed): diff every walk root's subtree.
    Lost,
}

/// Internal atomic accumulator shared across the parallel diff.
#[derive(Default)]
struct UpdateCtr {
    scanned_dirs: AtomicU32,
    skipped_dirs: AtomicU32,
    added_dirs: AtomicU32,
    added_files: AtomicU32,
    added_specials: AtomicU32,
    removed_dirs: AtomicU32,
    removed_files: AtomicU32,
    removed_specials: AtomicU32,
    replaced: AtomicU32,
    errors: AtomicU32,
}

impl UpdateCtr {
    fn snapshot(&self) -> UpdateStats {
        UpdateStats {
            scanned_dirs: self.scanned_dirs.load(Relaxed),
            skipped_dirs: self.skipped_dirs.load(Relaxed),
            added_dirs: self.added_dirs.load(Relaxed),
            added_files: self.added_files.load(Relaxed),
            added_specials: self.added_specials.load(Relaxed),
            removed_dirs: self.removed_dirs.load(Relaxed),
            removed_files: self.removed_files.load(Relaxed),
            removed_specials: self.removed_specials.load(Relaxed),
            replaced: self.replaced.load(Relaxed),
            errors: self.errors.load(Relaxed),
        }
    }

    /// Count what a removal took off the tree.
    fn removed(&self, c: NodeCounts) {
        self.removed_dirs.fetch_add(c.dirs, Relaxed);
        self.removed_files.fetch_add(c.files, Relaxed);
        self.removed_specials.fetch_add(c.specials, Relaxed);
    }
}

/**
What a diff resolves once, at its start, and every directory of it
shares by reference: the visitor it consults, whether it recurses, and
its counters.
*/
struct Diff {
    visitor: Option<Arc<dyn Visitor>>,
    recursive: bool,
    ctr: UpdateCtr,
}

/**
The pre-check baseline a complete listing leaves: its `stamp` (see
[ctime_stamp]), or 0 when that is too recent to prove "unchanged" later
(see [MTIME_SLACK_SECS]). `pass_time` is when the listing began, in
seconds by the local clock. The walk and the diff both stamp this way.
*/
pub(super) fn settled_stamp(stamp: u64, pass_time: u64) -> u64 {
    match stamp / 1_000_000_000 + MTIME_SLACK_SECS < pass_time {
        true => stamp,
        false => 0,
    }
}

impl DirTree {
    /**
    Diff-rescan a directory that is already in the tree, applying any
    differences found on disk (see the module docs for the semantics).
    With `recursive` (or the tree default when [None]) the diff also
    descends into subdirectories that exist on both sides. A subdirectory
    that appeared is walked in full when the diff recurses or the tree
    walks recursively, as the walk would have; in a tree that walks one
    level, a diff that does not recurse only inserts it.

    Blocking; runs the per-directory diffs in parallel on the rayon
    pool. For the queued (non-blocking) form, see [DirTree::rescan].
    */
    #[instrument(level = "debug", skip(self))]
    pub fn update(
        &self,
        path: &str,
        recursive: Option<bool>,
    ) -> Result<UpdateStats, Error> {
        match self.get_node(path) {
            Some(NodeRef::Dir(dir)) => self.update_node(&dir, recursive),
            Some(NodeRef::File { .. }) => Err(Error::new(
                ErrorKind::InvalidInput,
                format!("Not a directory: {path}"),
            )),
            None => Err(Error::new(ErrorKind::NotFound, format!("Not in tree: {path}"))),
        }
    }

    /// [DirTree::update] of the directory `node`, for a caller that holds it already.
    pub fn update_node(&self, node: &Arc<Directory>, recursive: Option<bool>) -> Result<UpdateStats, Error> {
        if self.conf.discover_only() {
            return Err(Error::new(ErrorKind::InvalidInput, "A discover-only tree holds nothing to diff"));
        }
        if !node.is_attached() {
            return Err(Error::new(ErrorKind::NotFound, "Directory no longer in the tree"));
        }
        let node: Arc<Directory> = node.clone();
        /*
        The trie root and the intermediate nodes above a walk root (inode
        0, created without a stat) were never listed: their children are
        only the path to the walk root. Diffing one would treat all of
        its other entries on disk as new and fully scan them (all of `/`
        for the trie root).
        */
        // canonical path from the trie (normalizes e.g. trailing slashes)
        let full: PathBuf = node.path(&self.strings);
        if node.inode() == 0 {
            return Err(Error::new(
                ErrorKind::InvalidInput,
                format!("Not a scanned directory (above the tree root?): {}", full.display()),
            ));
        }
        let diff: Diff = Diff {
            visitor: self.conf.visitor(),
            recursive: recursive.unwrap_or(self.conf.recursive()),
            ctr: UpdateCtr::default(),
        };
        // the context a walk reaches the directory with
        let (state, depth): (WalkState, usize) = self.state_of(&node);
        // opened from its walk root (or a pooled ancestor), not by its path
        match self.dir_at(&node) {
            Ok(at) => self.scope(|s| self.update_inner(&diff, &full, node, at, state, depth, s, 0)),
            Err(e) => self.update_open_failed(&full, &node, e, &diff.ctr),
        }
        let stats: UpdateStats = diff.ctr.snapshot();
        debug!(target: "UPDATE", "{}: {stats}", full.display());
        Ok(stats)
    }

    /**
    Diff one directory, opened from `at` (see [DirAt]), and recurse: its
    subdirectories are diffed in parallel, as the walk's are, and
    `frames` bounds direct recursion before offloading to the rayon
    scope, like the parallel walker. `state` is what a walk reaches the
    directory with (its device: the parent's when the tree stays on one
    filesystem and it is known, else 0), and `depth` its distance from
    its walk root.

    The directory is held as an `O_PATH` fd throughout: the pre-check
    stats it, the diff lists it, and its subdirectories are opened
    relative to it, never by a path.
    */
    #[allow(clippy::too_many_arguments)]
    fn update_inner<'env>(
        &'env self,
        diff: &'env Diff,
        path: &PathBuf,
        node: Arc<Directory>,
        at: DirAt,
        state: WalkState,
        depth: usize,
        rs: &rayon::Scope<'env>,
        frames: usize,
    ) {
        if self.conf.is_cancelled() {
            return;
        }
        let ctr: &UpdateCtr = &diff.ctr;
        // the walker's per-scope depth cap: a directory past it was never listed, and is not now
        if let Some(v) = &diff.visitor {
            let cap: usize = v.max_depth(state.scope);
            if cap > 0 && depth >= cap {
                return;
            }
        }
        let here: Arc<OwnedFd> = match at.path_fd(path) {
            Ok(fd) => Arc::new(fd),
            Err(e) => return self.update_open_failed(path, &node, e, ctr),
        };
        let stamp: u64 = node.scan_stamp();
        let one_fs: bool = self.conf.one_fs();
        let st: Option<libc::stat> = match one_fs || stamp != 0 {
            true => fstat(&*here).ok(),
            false => None,
        };
        // staying on one filesystem: a mount point is left unlisted, as by the walker
        let mut state: WalkState = state;
        if let Some(st) = st
            && one_fs
        {
            if state.dev != 0 && st.st_dev != state.dev {
                debug!(target: "MOUNT_SKIP", "{}", path.display());
                self.conf.observer().mount_skipped(path);
                return;
            }
            state.dev = st.st_dev;
        }
        // what a walk hands down to the subdirectory `name_idx`: the scope this directory's entries are under
        let child_state = |name_idx: u32| WalkState {
            scope: node.children_scope(),
            name_idx,
            parent_name_idx: Some(state.name_idx),
            dev: state.dev,
        };
        // a subdirectory of this one, to diff (or scan) next
        let recurse = |child_p: PathBuf, child: Arc<Directory>, name: &OsStr| {
            let Some(at) = DirAt::child(&here, name) else {
                return;
            };
            let next: WalkState = child_state(child.name_idx());
            if frames < MAX_RECURSE_DEPTH {
                self.update_inner(diff, &child_p, child, at, next, depth + 1, rs, frames + 1);
            } else {
                rs.spawn(move |s| self.update_inner(diff, &child_p, child, at, next, depth + 1, s, 0));
            }
        };
        /*
        The subdirectories to diff next, fanned out over the pool as the
        walk fans out its own: one after another, a whole tree's diff
        would run on one thread, as spawning starts only past
        MAX_RECURSE_DEPTH frames.
        */
        let diff_subdirs = |subdirs: Vec<(u32, Arc<Directory>)>| {
            subdirs.par_iter().for_each(|(name_idx, child)| {
                let name: Cow<OsStr> = decode_os(self.get_string(*name_idx));
                recurse(path.join(&name), child.clone(), &name);
            });
        };

        /*
        Fast path: a directory's ctime moves whenever its entry list
        changes (create / remove / rename), so if it still equals the
        stamp recorded before the last full diff, the entry list cannot
        have changed - skip the listing and diff on a single stat and
        only descend into subdirectories (their own stamps decide for
        themselves). Stamps are compared with stamps only, never with
        the local clock, so clock skew against an NFS / SMB / FUSE
        server cannot hide a change. Only nodes whose baseline was set
        by an earlier, settled full diff (or walk) qualify (see
        [MTIME_SLACK_SECS]).
        */
        if stamp != 0
            && let Some(st) = st
            && ctime_stamp(st.st_ctime, st.st_ctime_nsec) == stamp
        {
            trace!(target: "UPDATE_SKIP", "{} unchanged since {stamp}", path.display());
            ctr.skipped_dirs.fetch_add(1, Relaxed);
            if diff.recursive {
                let subdirs: Vec<(u32, Arc<Directory>)> = node
                    .children()
                    .read()
                    .iter()
                    .filter_map(|(k, v)| v.as_dir().map(|d: &Arc<Directory>| (*k, d.clone())))
                    .collect();
                diff_subdirs(subdirs);
            }
            return;
        }

        // the pass start, for the settle check of the new baseline below
        let pass_time: u64 = *SecondsSinceEpoch::new();

        let mut handle: DirHandle = match DirHandle::open_at(&*here, c".") {
            Ok(h) => h,
            Err(e) => return self.update_open_failed(path, &node, e, ctr),
        };
        ctr.scanned_dirs.fetch_add(1, Relaxed);
        /*
        Stamp the directory BEFORE listing it (fstat on the open handle,
        so it is the very directory being listed): a change racing the
        diff moves ctime past the stamp, and the next pre-check falls
        through to a full diff again.
        */
        let stamp: u64 = handle
            .stat()
            .map(|st: libc::stat| ctime_stamp(st.st_ctime, st.st_ctime_nsec))
            .unwrap_or(0);
        // children of this directory sit one path component deeper
        let child_depth: u8 = path.components().count().min(u8::MAX as usize) as u8;

        /*
        The diff keeps its own stamp (above), so the handle's own state
        tracking would be wasted work: iterate untracked.
        */
        // for the visitor's context; the handle outlives the entries
        let dirfd: BorrowedFd<'_> = unsafe { BorrowedFd::borrow_raw(handle.as_raw_fd()) };
        let mut iter = handle.iter_untracked();
        let entries: Vec<EntryExt> = iter.by_ref().collect();
        if let Some(e) = iter.error() {
            /*
            A readdir error cut the listing short. Diffing against it
            would remove every entry not read yet, and a refreshed
            baseline would then let the pre-check skip this directory
            for good. Leave the tree (and the baseline) as they are.
            */
            ctr.errors.fetch_add(1, Relaxed);
            self.add_error(
                TreeEvent::error(FaultKind::ReadDir, &format!("readdir failed, listing incomplete: {e}"))
                    .path(&encode_os(path))
                    .errno(e as i32)
                    .op(&TreeOp::Update(path.clone())),
            );
            return;
        }
        drop(iter);

        /*
        The visitor sees the fresh listing as the walk would. A verdict
        that declines the entries leaves the directory none. Entries
        decided under a scope or a tag other than the ones the verdict
        sets now were all decided under the wrong ones: they are removed
        and walked again, whatever `recursive` says, as unchanged
        subdirectories would otherwise keep what the old scope let in.
        */
        let mut descend: bool = true;
        let mut rewalk: bool = false;
        if let Some(v) = &diff.visitor {
            let walked_under: (ScopeTag, Option<ScopeTag>) = (node.children_scope(), node.tag());
            let verdict = v.visit_dir(DirContext {
                walk: &state.context(path, dirfd, depth, &self.strings),
                entries: &entries,
            });
            let (scope, walk_entries) = self.apply_verdict(&node, verdict, path, &state, depth);
            descend = walk_entries;
            rewalk = descend && (scope, node.tag()) != walked_under;
        }
        // the entries are decided under the scope and the tag the verdict set, as in the walk
        let ctx: WalkContext = state.entries_context(path, dirfd, depth, &self.strings, &node);

        /*
        Disk view: interned name -> dirent. Filtered entries and those
        the visitor prunes are treated as absent. An entry whose type
        cannot be determined at all (DT_UNKNOWN and a failed fstatat) is
        neither: it exists, so whatever the tree has under that name is
        kept as-is.

        The passing names are interned after the loop, ENTRY_BATCH_MIN at
        a time: one insert_many() takes stringstore's writer mutex once per
        batch instead of once per new name (as the walker does). Batches
        stay moderate, as every reader and writer waiting on the mutex
        waits out the whole batch. The visitor prunes by the interned
        name, so after that.
        */
        let mut names: Vec<Cow<str>> = Vec::with_capacity(entries.len());
        let mut passing: Vec<&EntryExt> = Vec::with_capacity(entries.len());
        let mut unknown: Vec<u32> = Vec::new();
        for e in entries.iter().filter(|_| descend) {
            let name_os: &OsStr = e.file_name_os();
            if e.file_type().is_none() {
                // lookup only: a name the store lacks is not in the tree either
                if let Some(idx) = self.strings.idx(encode_os(name_os).as_ref()) {
                    unknown.push(idx);
                }
                continue;
            }
            let is_dir: bool = e.is_dir();
            if !is_dir && e.file_type().and_then(FileKind::from_type).is_none() {
                continue;
            }
            if !self.conf.filters().passes(name_os, is_dir) {
                continue;
            }
            names.push(encode_os(name_os));
            passing.push(e);
        }
        let mut disk: DirTreeHashMap<u32, &EntryExt> =
            DirTreeHashMap::with_capacity_and_hasher(passing.len(), DirTreeXxh3Hasher::default());
        for (batch, batch_entries) in names
            .chunks(ENTRY_BATCH_MIN)
            .zip(passing.chunks(ENTRY_BATCH_MIN))
        {
            let indices: Vec<u32> = self.strings.insert_many(batch);
            for (idx, e) in indices.into_iter().zip(batch_entries.iter().copied()) {
                if !diff.visitor.as_ref().is_some_and(|v| v.prune_child(&ctx, idx, e.is_dir())) {
                    disk.insert(idx, e);
                }
            }
        }

        // tree view snapshot (file copies and directory Arc clones, one read lock hold)
        let mut tree_view: DirTreeHashMap<u32, Child> = node.children().read().clone();

        // pass 1: remove what is no longer on disk (or everything, to be walked again)
        for (name_idx, child) in &tree_view {
            if !rewalk && (disk.contains_key(name_idx) || unknown.contains(name_idx)) {
                continue;
            }
            trace!(target: "UPDATE_RM", "{:?} in {}", name_idx, path.display());
            ctr.removed(self.remove_child_node(&node, *name_idx, child));
        }
        if rewalk {
            tree_view.clear();
        }
        /*
        How a new subdirectory is walked, if it is: as the walk would have,
        so in a tree that walks recursively even when this diff does not
        recurse. A directory moved in from elsewhere shows only as an entry
        of its parent, and nothing else would list what it holds.
        */
        let walk_new = |name_idx: u32| -> Option<(WalkState, usize)> {
            (diff.recursive || rewalk || self.conf.recursive()).then(|| (child_state(name_idx), depth + 1))
        };

        // pass 2: add what is new, replace what changed, and note the rest to recurse into
        let mut unchanged: Vec<(u32, Arc<Directory>)> = Vec::new();
        for (name_idx, entry) in disk {
            let is_dir: bool = entry.is_dir();
            let disk_ino: u64 = entry.ino();
            let name_os: &OsStr = entry.file_name_os();
            /*
            What a new or replaced non-directory is recorded as, if it is
            at all: the visitor's verdict decides as in the walk, else
            the file mode.
            */
            let leaf = || -> Option<FileEntry> {
                let kind: FileKind = entry.file_type().and_then(FileKind::from_type).unwrap_or_default();
                let verdict: FileVerdict = match &diff.visitor {
                    Some(v) => v.visit_file(&FileContext { walk: &ctx, entry, name_idx, kind, listing: &entries }),
                    None => FileVerdict::Keep,
                };
                let store: bool = match verdict {
                    FileVerdict::Keep => self.filemode().is_node(),
                    FileVerdict::Store => true,
                    FileVerdict::Drop => false,
                };
                if !store {
                    return None;
                }
                let target: Option<u32> = match kind {
                    FileKind::Symlink => self.link_target_of(self.conf.observer(), entry, path),
                    _ => None,
                };
                Some(FileEntry::new(disk_ino, kind, target))
            };

            match tree_view.get(&name_idx) {
                // new on disk
                None => {
                    if is_dir {
                        let child_p: PathBuf = path.join(name_os);
                        self.update_add_dir(
                            &node, name_idx, disk_ino, child_depth, &child_p, &here, walk_new(name_idx),
                            ctr,
                        );
                    } else if let Some(file) = leaf() {
                        self.update_add_file(&node, name_idx, file, child_depth, ctr);
                    }
                }

                Some(existing) => {
                    /*
                    A directory has no FileKind on either side. A kind change
                    under the same inode is a freed inode number reused at
                    once (a file deleted and a FIFO created, say): replaced.
                    */
                    let type_match: bool = existing.is_dir() == is_dir
                        && existing.file_kind() == entry.file_type().and_then(FileKind::from_type);
                    let tree_ino: u64 = existing.inode();
                    /*
                    Inode 0 marks an intermediate node created without a
                    stat - treat it as "unknown" rather than "changed".
                    */
                    let replaced: bool =
                        !type_match || (tree_ino != 0 && disk_ino != 0 && tree_ino != disk_ino);
                    if replaced {
                        trace!(target: "UPDATE_REPLACE", "{:?} in {}", name_os, path.display());
                        ctr.removed(self.remove_child_node(&node, name_idx, existing));
                        ctr.replaced.fetch_add(1, Relaxed);
                        if is_dir {
                            let child_p: PathBuf = path.join(name_os);
                            self.update_add_dir(
                                &node, name_idx, disk_ino, child_depth, &child_p, &here, walk_new(name_idx),
                                ctr,
                            );
                        } else if let Some(file) = leaf() {
                            self.update_add_file(&node, name_idx, file, child_depth, ctr);
                        }
                    } else if let Child::Dir(child) = existing
                        && diff.recursive
                    {
                        unchanged.push((name_idx, child.clone()));
                    }
                }
            }
        }

        // the listing is done with: its fd is not held while the subtrees below are diffed
        drop(entries);
        drop(handle);
        diff_subdirs(unchanged);

        /*
        A completed full diff establishes a fresh pre-check baseline -
        unless the stamp is too recent to be trusted (see
        [MTIME_SLACK_SECS]), which clears the baseline instead.
        */
        node.set_scan_stamp(settled_stamp(stamp, pass_time));
    }

    /**
    Insert a directory that appeared on disk and, when `walk` gives the
    state and depth to walk it with, scan its contents in full
    (visitor- and resident-aware), as the walk of its parent would have.
    */
    #[allow(clippy::too_many_arguments)]
    fn update_add_dir(
        &self,
        parent: &Arc<Directory>,
        name_idx: u32,
        inode: u64,
        depth: u8,
        child_p: &Path,
        parent_fd: &Arc<OwnedFd>,
        walk: Option<(WalkState, usize)>,
        ctr: &UpdateCtr,
    ) {
        trace!(target: "UPDATE_ADD", "dir {}", child_p.display());
        let (child, created) = self.insert_child(parent, name_idx, NewChild::Dir(inode), depth);
        if created {
            ctr.added_dirs.fetch_add(1, Relaxed);
            self.conf.observer().dirs_added(1);
        }
        if let Some((state, depth)) = walk
            && let Child::Dir(node) = child
            && let Some(at) = child_p.file_name().and_then(|n: &OsStr| DirAt::child(parent_fd, n))
        {
            // a whole new subtree: full scan instead of a diff
            self.populate_par_below(child_p, &at, node, state, depth);
        }
    }

    /**
    The directory at `path` could not be opened for a diff. If the kernel
    says it is gone, it vanished between its parent's diff and this open:
    detach it here, since the parent pass has already moved on. Anything
    else is a fault, a `NotFound` of the tree's own included (nothing to
    open the directory from, see [DirTree::path_fd]): the directory may
    well be there, so the tree keeps it.
    */
    fn update_open_failed(&self, path: &PathBuf, node: &Arc<Directory>, e: Error, ctr: &UpdateCtr) {
        if e.raw_os_error() == Some(libc::ENOENT)
            && let Some(parent) = node.parent()
        {
            let child: Child = Child::Dir(node.clone());
            ctr.removed(self.remove_child_node(&parent, node.name_idx(), &child));
            return;
        }
        ctr.errors.fetch_add(1, Relaxed);
        self.add_error(
            TreeEvent::error(FaultKind::OpenDir, &e.to_string())
                .path(&encode_os(path))
                .io(&e)
                .op(&TreeOp::Update(path.clone())),
        );
    }

    /// Insert a file that appeared on disk, one the visitor or the tree's filemode keeps.
    fn update_add_file(
        &self,
        parent: &Arc<Directory>,
        name_idx: u32,
        file: FileEntry,
        depth: u8,
        ctr: &UpdateCtr,
    ) {
        let (_, created) = self.insert_child(parent, name_idx, NewChild::File(file), depth);
        if created && file.kind().is_special() {
            ctr.added_specials.fetch_add(1, Relaxed);
            self.conf.observer().specials_added(1);
        } else if created {
            ctr.added_files.fetch_add(1, Relaxed);
            self.conf.observer().files_added(1, 0);
        }
    }
}

/* ===== change sources ===== */

impl DirTree {
    /**
    Apply a batch of changes from a change source (see [TreeChange]):
    each directory named is diffed, a subtree in full. A change already
    covered by a subtree change in the batch is dropped, as is a second
    change of one directory; one that is no longer in the tree (removed
    by an earlier change) is skipped. A [TreeChange::Lost] diffs the
    subtree of every walk root instead. Returns what the diffs did.
    */
    pub fn apply_changes<I: IntoIterator<Item = TreeChange>>(&self, changes: I) -> UpdateStats {
        let mut subtrees: Vec<Arc<Directory>> = Vec::new();
        let mut dirs: Vec<Arc<Directory>> = Vec::new();
        for change in changes {
            match change {
                TreeChange::Dir(d) => dirs.push(d),
                TreeChange::Subtree(d) => subtrees.push(d),
                TreeChange::Lost => {
                    subtrees = self.walk_roots();
                    dirs.clear();
                    break;
                }
            }
        }
        let whole: HashSet<*const Directory> = subtrees.iter().map(Arc::as_ptr).collect();
        let covered = |d: &Arc<Directory>, from_parent: bool| -> bool {
            let mut current: Option<Arc<Directory>> = if from_parent { d.parent() } else { Some(d.clone()) };
            while let Some(c) = current {
                if whole.contains(&Arc::as_ptr(&c)) {
                    return true;
                }
                current = c.parent();
            }
            false
        };
        let mut seen: HashSet<*const Directory> = HashSet::new();
        let mut stats: UpdateStats = UpdateStats::default();
        let todo = subtrees
            .iter()
            .filter(|d| !covered(d, true))
            .map(|d| (d, true))
            .chain(dirs.iter().filter(|d| !covered(d, false)).map(|d| (d, false)));
        for (dir, recursive) in todo {
            if !seen.insert(Arc::as_ptr(dir)) {
                continue;
            }
            match self.update_node(dir, Some(recursive)) {
                Ok(s) => stats += s,
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(_) => stats.errors += 1,
            }
        }
        stats
    }

    /**
    The tree's directory open as `fd`, for a change source that reports
    a directory by an fd or a file handle (fanotify; `open_by_handle_at`
    gives the fd). Found by the path the kernel has for the fd
    (dirhandle's `DirFd::path`, which has none for a directory unlinked
    since, where a bare `readlink` gives its old path with ` (deleted)`
    after it), and checked by inode, so [None] for a directory the tree
    does not hold, one removed since, or one the tree knows by another
    path (a walk root named through a symlink: the kernel's path has
    none).
    */
    pub fn dir_by_fd(&self, fd: BorrowedFd<'_>) -> Option<Arc<Directory>> {
        let st: libc::stat = fstat(fd).ok()?;
        let path: PathBuf = DirFd::new(&fd).path().ok()?;
        let dir: Arc<Directory> = self.get_dir(encode_os(&path).as_ref())?;
        (dir.inode() == st.st_ino).then_some(dir)
    }

    /**
    The topmost walk roots: the directories a caller named, by their path
    ([Directory::is_walk_root]) or beneath an fd ([Directory::is_anchored]),
    with no such directory above them.
    */
    pub(super) fn walk_roots(&self) -> Vec<Arc<Directory>> {
        let mut roots: Vec<Arc<Directory>> = Vec::new();
        let mut todo: Vec<Arc<Directory>> = vec![self.root()];
        while let Some(dir) = todo.pop() {
            if dir.is_walk_root() || dir.is_anchored() {
                roots.push(dir);
                continue;
            }
            todo.extend(dir.children().read().values().filter_map(|c: &Child| c.as_dir().cloned()));
        }
        roots
    }
}
