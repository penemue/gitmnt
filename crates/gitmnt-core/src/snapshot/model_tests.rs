use super::*;
use crate::invariants::{check_generation_invariants, check_invariants, check_invariants_at};
use gitmnt_git::RefSpace;
use gitmnt_git::fixture::Fixture;

use super::model::NsDirBody;
use super::template::{TemplateEntry, dir_version};

struct GenerationView<'a> {
    snap: &'a Snapshot,
    generation: Arc<Generation>,
}

impl Vfs for GenerationView<'_> {
    fn root(&self) -> NodeId {
        ROOT
    }
    fn parent(&self, node: NodeId) -> Result<NodeId, Error> {
        self.snap.parent_in(Some(&self.generation), node)
    }
    fn lookup(&self, dir: NodeId, name: &str) -> Result<NodeId, Error> {
        self.snap.lookup_in(Some(&self.generation), dir, name)
    }
    fn getattr(&self, node: NodeId) -> Result<Attr, Error> {
        self.snap.getattr_in(Some(&self.generation), node)
    }
    fn readdir(
        &self,
        dir: NodeId,
        after: Option<&str>,
        limit: usize,
    ) -> Result<Vec<DirEntry>, Error> {
        self.snap
            .readdir_in(Some(&self.generation), dir, after, limit)
    }
    fn read(&self, node: NodeId, offset: u64, buf: &mut [u8]) -> Result<usize, Error> {
        self.snap.read_in(Some(&self.generation), node, offset, buf)
    }
    fn readlink(&self, node: NodeId) -> Result<String, Error> {
        self.snap.readlink_in(Some(&self.generation), node)
    }
    fn statfs(&self) -> StatFs {
        self.snap.statfs()
    }
    fn dir_version(&self, dir: NodeId) -> Option<u64> {
        let node = self.snap.get_node_in(Some(&self.generation), dir)?;
        node.is_dir().then_some(node.version)
    }
}

fn replace_child_in_ns(node: &Node, child_name: &str, new_child: &Arc<Node>) -> NsDirBody {
    let NodeBody::NsDir(old) = &node.body else {
        panic!("expected a namespace directory");
    };
    let mut children: Vec<DirChild> = old
        .children
        .iter()
        .map(|c| {
            if c.name.as_ref() == child_name {
                DirChild {
                    name: c.name.clone(),
                    node: Arc::clone(new_child),
                }
            } else {
                DirChild {
                    name: c.name.clone(),
                    node: Arc::clone(&c.node),
                }
            }
        })
        .collect();
    children.sort_by(|a, b| a.name.as_bytes().cmp(b.name.as_bytes()));
    let subdirs = children.iter().filter(|c| c.node.is_dir()).count() as u32;
    NsDirBody {
        ns: old.ns,
        children,
        nlink: 2u32.saturating_add(subdirs),
    }
}

fn ns_node(id: NodeId, parent: Option<NodeId>, mtime: Timestamp, body: NsDirBody) -> Arc<Node> {
    let version = dir_version(
        body.children
            .iter()
            .map(|c| (c.name.as_ref(), c.node.version)),
    );
    Arc::new(Node {
        id,
        parent,
        mtime,
        version,
        body: NodeBody::NsDir(body),
    })
}

fn some_real_file_entry(template: &TreeTemplate) -> TemplateEntry {
    for entry in &template.entries {
        if entry.kind == NodeKind::File {
            return TemplateEntry {
                name: entry.name.clone(),
                kind: entry.kind,
                mode: entry.mode,
                size: entry.size,
                version: entry.version.wrapping_add(1),
                body: match &entry.body {
                    TemplateBody::Blob(oid) => TemplateBody::Blob(*oid),
                    TemplateBody::Dir(t) => TemplateBody::Dir(Arc::clone(t)),
                },
            };
        }
    }
    panic!("expected a regular file in template");
}

#[test]
fn templates_are_shared_by_oid_across_paths() {
    let fixture = Fixture::new();
    let repo = Repository::open(fixture.repo_path()).expect("repo");
    let refs = repo.refs().expect("refs");
    assert!(refs.len() >= 2);
    // Pick two refs pointing at the same commit (heads/main and remotes/origin/main).
    let mut shared: Vec<&RefEntry> = Vec::new();
    for (i, a) in refs.iter().enumerate() {
        for b in &refs[i + 1..] {
            if a.space != b.space && a.commit == b.commit {
                shared = vec![a, b];
                break;
            }
        }
        if !shared.is_empty() {
            break;
        }
    }
    let snap = Snapshot::open(fixture.repo_path()).expect("open");
    if shared.len() == 2 {
        let a_root = walk_ref(&snap, shared[0]);
        let b_root = walk_ref(&snap, shared[1]);
        assert_ne!(a_root, b_root, "different paths have distinct NodeIds");
        let a_node = snap.get_node(a_root).unwrap();
        let b_node = snap.get_node(b_root).unwrap();
        let NodeBody::TreeDir(a_dir) = &a_node.body else {
            panic!("ref root is a TreeDir");
        };
        let NodeBody::TreeDir(b_dir) = &b_node.body else {
            panic!("ref root is a TreeDir");
        };
        assert!(
            Arc::ptr_eq(&a_dir.template, &b_dir.template),
            "identical git tree_oid shares one Arc<TreeTemplate>"
        );
    }

    let commit = repo.commit(refs[0].commit).unwrap();
    let t1 = tree_template(&repo, commit.tree, &snap.templates).unwrap();
    let t2 = tree_template(&repo, commit.tree, &snap.templates).unwrap();
    assert!(Arc::ptr_eq(&t1, &t2));
}

fn walk_ref(snap: &Snapshot, entry: &RefEntry) -> NodeId {
    let space = match entry.space {
        RefSpace::Heads => "heads",
        RefSpace::Tags => "tags",
        RefSpace::Remotes => "remotes",
    };
    let mut node = snap.lookup(snap.root(), space).unwrap();
    for seg in std::str::from_utf8(&entry.name).unwrap().split('/') {
        node = snap.lookup(node, seg).unwrap();
    }
    node
}

#[test]
fn generation_overlay_keeps_old_nodes_and_directory_versions_track_children() {
    let fixture = Fixture::new();
    let snap = Snapshot::open(fixture.repo_path()).expect("open");

    let root = snap.root();
    let remotes = snap.lookup(root, "remotes").expect("remotes");
    let origin = snap.lookup(remotes, "origin").expect("origin");
    let old_main = snap.lookup(origin, "main").expect("old origin/main");
    let old_main_node = snap.get_node(old_main).unwrap();
    let old_main_attr = old_main_node.attr(snap.uid, snap.gid);
    let old_template = match &old_main_node.body {
        NodeBody::TreeDir(d) => Arc::clone(&d.template),
        _ => panic!("origin/main must be a git tree"),
    };

    // A small tree template with one real file entry whose version differs from the old tree's.
    let file_entry = some_real_file_entry(&old_template);
    let new_version = dir_version([(file_entry.name.as_ref(), file_entry.version)].into_iter());
    let small_template = Arc::new(TreeTemplate {
        entries: vec![file_entry].into_boxed_slice(),
        version: new_version,
    });

    let tags = snap.lookup(root, "tags").expect("tags");
    let tags_change_before = snap.getattr(tags).unwrap().change;

    let prev_gen = snap.generation.load_full();
    let new_leaf_id = snap.alloc_id();
    assert_ne!(new_leaf_id, old_main);
    let new_leaf = Arc::new(Node {
        id: new_leaf_id,
        parent: Some(origin),
        mtime: Timestamp {
            secs: 999,
            nanos: 0,
        },
        version: small_template.version,
        body: NodeBody::TreeDir(TreeDirBody::new(
            small_template,
            "/remotes/origin/main".len(),
        )),
    });

    let origin_node = snap.get_node(origin).unwrap();
    let new_origin = ns_node(
        origin,
        origin_node.parent,
        origin_node.mtime,
        replace_child_in_ns(&origin_node, "main", &new_leaf),
    );
    let remotes_node = snap.get_node(remotes).unwrap();
    let new_remotes = ns_node(
        remotes,
        remotes_node.parent,
        remotes_node.mtime,
        replace_child_in_ns(&remotes_node, "origin", &new_origin),
    );
    let root_node = snap.get_node(root).unwrap();
    let new_root_node = ns_node(
        ROOT,
        None,
        root_node.mtime,
        replace_child_in_ns(&root_node, "remotes", &new_remotes),
    );

    let root_change_before = snap.getattr(root).unwrap().change;
    let remotes_change_before = snap.getattr(remotes).unwrap().change;

    let mut delta = HashMap::new();
    delta.insert(new_leaf_id, Arc::clone(&new_leaf));
    delta.insert(origin, Arc::clone(&new_origin));
    delta.insert(remotes, Arc::clone(&new_remotes));
    delta.insert(ROOT, Arc::clone(&new_root_node));
    snap.install_generation(delta);

    let next_gen = snap.generation.load_full();
    let prev_view = GenerationView {
        snap: &snap,
        generation: Arc::clone(&prev_gen),
    };
    let next_view = GenerationView {
        snap: &snap,
        generation: Arc::clone(&next_gen),
    };

    assert_eq!(next_view.lookup(origin, "main"), Ok(new_leaf_id));
    assert_eq!(prev_view.lookup(origin, "main"), Ok(old_main));
    assert_eq!(next_view.getattr(old_main), Ok(old_main_attr));
    assert_ne!(snap.getattr(root).unwrap().change, root_change_before);
    assert_eq!(
        snap.dir_version(root),
        Some(snap.getattr(root).unwrap().change)
    );
    assert_ne!(snap.getattr(remotes).unwrap().change, remotes_change_before);
    assert_eq!(snap.getattr(tags).unwrap().change, tags_change_before);

    check_invariants(&snap).expect("invariants hold after swap");
    check_invariants_at(&next_view, new_leaf_id).expect("new subtree invariants");
    check_generation_invariants(&prev_view, &next_view).expect("cross-generation invariants");

    // Many further swaps compact the overlay chain; the pinned old generation stays alive.
    for _ in 0..12 {
        let mut extra_delta = HashMap::new();
        let extra_id = snap.alloc_id();
        extra_delta.insert(
            extra_id,
            Arc::new(Node {
                id: extra_id,
                parent: Some(root),
                mtime: root_node.mtime,
                version: 1,
                body: NodeBody::NsDir(NsDirBody {
                    ns: Ns::Bucket,
                    children: Vec::new(),
                    nlink: 2,
                }),
            }),
        );
        snap.install_generation(extra_delta);
        assert!(snap.generation.load().chain_len() <= MAX_GENERATION_DEPTH);
    }

    assert_eq!(prev_view.lookup(origin, "main"), Ok(old_main));
    assert_eq!(prev_view.getattr(old_main), Ok(old_main_attr));
    // Compaction prunes superseded `/remotes` nodes: unpinned lookups of the old
    // leaf id now answer Stale, while the pinned generation still reads it.
    assert_eq!(snap.getattr(old_main), Err(Error::Stale));
    check_invariants(&snap).expect("invariants hold after compaction");
    check_invariants_at(&prev_view, old_main)
        .expect("pinned old subtree invariants after compaction");
}

fn first_file_node(snap: &Snapshot) -> NodeId {
    let heads = snap.lookup(snap.root(), "heads").unwrap();
    for e in snap.readdir(heads, None, usize::MAX).unwrap() {
        if let Ok(entries) = snap.readdir(e.id, None, usize::MAX)
            && let Some(f) = entries.into_iter().find(|e| e.attr.kind == NodeKind::File)
        {
            return f.id;
        }
    }
    panic!("fixture must have a file directly inside a branch");
}

#[test]
fn cross_generation_checker_rejects_reused_file_node_id() {
    let fixture = Fixture::new();
    let snap = Snapshot::open(fixture.repo_path()).expect("open");
    let prev_gen = snap.generation.load_full();
    let file_id = first_file_node(&snap);
    let file_node = snap.get_node(file_id).unwrap();

    let fake = Arc::new(Node {
        id: file_id,
        parent: file_node.parent,
        mtime: file_node.mtime,
        version: file_node.version.wrapping_add(12345),
        body: NodeBody::Blob {
            oid: ObjectId::from_hex("0000000000000000000000000000000000000002").unwrap(),
            size: file_node.attr(snap.uid, snap.gid).size + 1,
            kind: NodeKind::File,
            mode: FILE_MODE,
        },
    });
    let mut delta = HashMap::new();
    delta.insert(file_id, fake);
    let next_gen = Arc::new(Generation {
        prev: Some(prev_gen.clone()),
        delta,
    });

    let prev_view = GenerationView {
        snap: &snap,
        generation: prev_gen,
    };
    let next_view = GenerationView {
        snap: &snap,
        generation: next_gen,
    };
    assert!(check_generation_invariants(&prev_view, &next_view).is_err());
}

#[test]
fn cross_generation_checker_rejects_change_mismatch() {
    let fixture = Fixture::new();
    let snap = Snapshot::open(fixture.repo_path()).expect("open");
    let prev_gen = snap.generation.load_full();
    let root_node = snap.get_node(snap.root()).unwrap();
    let prev_view = GenerationView {
        snap: &snap,
        generation: Arc::clone(&prev_gen),
    };

    // 1. change changes while child set and child versions do not.
    let unchanged_body = unchanged_ns_body(&root_node);
    let root_with_new_version = Arc::new(Node {
        id: ROOT,
        parent: None,
        mtime: root_node.mtime,
        version: root_node.version.wrapping_add(1),
        body: NodeBody::NsDir(NsDirBody {
            ns: unchanged_body.ns,
            children: unchanged_body.children,
            nlink: unchanged_body.nlink,
        }),
    });
    let mut delta1 = HashMap::new();
    delta1.insert(ROOT, root_with_new_version);
    let next1 = GenerationView {
        snap: &snap,
        generation: Arc::new(Generation {
            prev: Some(Arc::clone(&prev_gen)),
            delta: delta1,
        }),
    };
    assert!(check_generation_invariants(&prev_view, &next1).is_err());

    // 2. child version changes (new child node with a different version) but change does not.
    let mut swapped_children = unchanged_ns_body(&root_node);
    swapped_children.children[0].node = Arc::new(Node {
        id: swapped_children.children[0].node.id.wrapping_add(1_000_000),
        parent: Some(ROOT),
        mtime: swapped_children.children[0].node.mtime,
        version: swapped_children.children[0].node.version.wrapping_add(7),
        body: NodeBody::NsDir(NsDirBody {
            ns: Ns::Bucket,
            children: Vec::new(),
            nlink: 2,
        }),
    });
    let stale_version_root =
        ns_node_with_fixed_version(ROOT, root_node.mtime, swapped_children, root_node.version);
    let mut delta2 = HashMap::new();
    delta2.insert(ROOT, stale_version_root);
    let next2 = GenerationView {
        snap: &snap,
        generation: Arc::new(Generation {
            prev: Some(prev_gen),
            delta: delta2,
        }),
    };
    assert!(check_generation_invariants(&prev_view, &next2).is_err());
}

fn unchanged_ns_body(node: &Node) -> NsDirBody {
    match &node.body {
        NodeBody::NsDir(d) => NsDirBody {
            ns: d.ns,
            children: d
                .children
                .iter()
                .map(|c| DirChild {
                    name: c.name.clone(),
                    node: Arc::clone(&c.node),
                })
                .collect(),
            nlink: d.nlink,
        },
        _ => unreachable!(),
    }
}

fn ns_node_with_fixed_version(
    id: NodeId,
    mtime: Timestamp,
    body: NsDirBody,
    version: u64,
) -> Arc<Node> {
    Arc::new(Node {
        id,
        parent: None,
        mtime,
        version,
        body: NodeBody::NsDir(body),
    })
}

#[test]
fn concurrent_swaps_and_materialization_keep_reads_consistent() {
    let fixture = Fixture::new();
    let snap = Arc::new(Snapshot::open(fixture.repo_path()).expect("open"));
    let root = snap.root();
    let head_hex = fixture.rev_parse("main");

    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            for i in 0..200 {
                let mut delta = HashMap::new();
                let extra = snap.alloc_id();
                delta.insert(
                    extra,
                    Arc::new(Node {
                        id: extra,
                        parent: Some(root),
                        mtime: Timestamp { secs: i, nanos: 0 },
                        version: i as u64 + 1,
                        body: NodeBody::NsDir(NsDirBody {
                            ns: Ns::Bucket,
                            children: Vec::new(),
                            nlink: 2,
                        }),
                    }),
                );
                snap.install_generation(delta);
                if i % 40 == 0 {
                    // Build a real /rev subtree concurrently with readers.
                    let _ = snap.lookup(snap.lookup(root, "rev").unwrap(), &head_hex);
                }
            }
        });
        let readers: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    let heads = snap.lookup(root, "heads").unwrap();
                    for _ in 0..100 {
                        let entries = snap.readdir(heads, None, usize::MAX).unwrap();
                        for e in entries {
                            assert_eq!(snap.getattr(e.id).unwrap(), e.attr);
                            assert_eq!(snap.lookup(heads, &e.name).unwrap(), e.id);
                        }
                    }
                })
            })
            .collect();
        writer.join().unwrap();
        for reader in readers {
            reader.join().unwrap();
        }
    });
    check_invariants(snap.as_ref()).expect("invariants after concurrent stress");
}

#[test]
fn concurrent_generation_writers_do_not_lose_deltas() {
    const WRITERS: usize = 4;
    const PER_WRITER: usize = 100;

    let fixture = Fixture::new();
    let snap = Arc::new(Snapshot::open(fixture.repo_path()).expect("open"));
    let root = snap.root();
    let count_before = snap.node_count.load(Ordering::Relaxed);

    let shared_keys: Vec<NodeId> = (0..WRITERS).map(|_| snap.alloc_id()).collect();
    let allocated = Arc::new(Mutex::new(Vec::new()));

    std::thread::scope(|scope| {
        let writers: Vec<_> = (0..WRITERS)
            .map(|w| {
                let snap = Arc::clone(&snap);
                let allocated = Arc::clone(&allocated);
                let shared_key = shared_keys[w];
                scope.spawn(move || {
                    for i in 0..PER_WRITER {
                        let id = snap.alloc_id();
                        allocated.lock().unwrap().push(id);
                        let make_node = |id: NodeId, version: u64| {
                            Arc::new(Node {
                                id,
                                parent: Some(root),
                                mtime: Timestamp { secs: 1, nanos: 0 },
                                version,
                                body: NodeBody::NsDir(NsDirBody {
                                    ns: Ns::Bucket,
                                    children: Vec::new(),
                                    nlink: 2,
                                }),
                            })
                        };
                        let mut delta = HashMap::new();
                        delta.insert(id, make_node(id, 1));
                        delta.insert(shared_key, make_node(shared_key, i as u64 + 1));
                        snap.install_generation(delta);
                    }
                })
            })
            .collect();
        for writer in writers {
            writer.join().unwrap();
        }
    });

    for id in allocated.lock().unwrap().iter() {
        assert_eq!(snap.get_node(*id).map(|node| node.id), Some(*id));
    }
    for key in shared_keys {
        assert!(snap.get_node(key).is_some());
    }
    assert_eq!(
        snap.node_count.load(Ordering::Relaxed) - count_before,
        (WRITERS * PER_WRITER + WRITERS) as u64
    );
    assert!(snap.generation.load().chain_len() <= MAX_GENERATION_DEPTH);
    check_invariants(snap.as_ref()).expect("invariants after concurrent writers");
}

#[test]
fn readdir_reads_one_generation_during_concurrent_swaps() {
    const CHILDREN: usize = 256;
    const SWAPS: usize = 2000;

    let fixture = Fixture::new();
    let snap = Arc::new(Snapshot::open(fixture.repo_path()).expect("open"));
    let root = snap.root();
    let bucket_id = snap.alloc_id();

    let mtime = Timestamp { secs: 1, nanos: 0 };

    let child_ids: Vec<NodeId> = (0..CHILDREN).map(|_| snap.alloc_id()).collect();
    let delta_for = move |version: u64| {
        let mut delta = HashMap::new();
        let children: Vec<DirChild> = child_ids
            .iter()
            .enumerate()
            .map(|(i, &id)| {
                let node = Arc::new(Node {
                    id,
                    parent: Some(bucket_id),
                    mtime,
                    version,
                    body: NodeBody::NsDir(NsDirBody {
                        ns: Ns::Bucket,
                        children: Vec::new(),
                        nlink: 2,
                    }),
                });
                delta.insert(id, Arc::clone(&node));
                DirChild {
                    name: format!("c{i:04}").into_boxed_str(),
                    node,
                }
            })
            .collect();
        let bucket = ns_node(
            bucket_id,
            Some(root),
            mtime,
            NsDirBody {
                ns: Ns::Bucket,
                children,
                nlink: 2u32.saturating_add(CHILDREN as u32),
            },
        );
        delta.insert(bucket_id, bucket);
        delta
    };

    snap.install_generation(delta_for(1));
    let stop = std::sync::atomic::AtomicBool::new(false);

    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            for version in 2..=(SWAPS as u64) {
                snap.install_generation(delta_for(version));
            }
            stop.store(true, Ordering::Relaxed);
        });
        let readers: Vec<_> = (0..4)
            .map(|_| {
                scope.spawn(|| {
                    while !stop.load(Ordering::Relaxed) {
                        let entries = snap.readdir(bucket_id, None, usize::MAX).unwrap();
                        assert_eq!(entries.len(), CHILDREN);
                        assert!(
                            entries
                                .iter()
                                .all(|e| e.attr.change == entries[0].attr.change),
                            "readdir mixed child versions from different generations: {:?}",
                            entries.iter().map(|e| e.attr.change).collect::<Vec<_>>()
                        );
                    }
                })
            })
            .collect();
        writer.join().unwrap();
        for reader in readers {
            reader.join().unwrap();
        }
    });
}

#[test]
fn tree_dir_nlink_counts_only_children_that_fit_the_path_limit() {
    let fixture = Fixture::new();
    let snap = Snapshot::open(fixture.repo_path()).expect("open");
    let mtime = Timestamp { secs: 1, nanos: 0 };

    let sub_template = Arc::new(TreeTemplate {
        entries: Box::new([]),
        version: 42,
    });
    let dir_entry = |name: &str| TemplateEntry {
        name: name.into(),
        kind: NodeKind::Dir,
        mode: DIR_MODE,
        size: DIR_SIZE,
        version: sub_template.version,
        body: TemplateBody::Dir(Arc::clone(&sub_template)),
    };
    let repo = Repository::open(fixture.repo_path()).expect("repo");
    let refs = repo.refs().expect("refs");
    let commit = repo.commit(refs[0].commit).expect("commit");
    let branch_template = tree_template(&repo, commit.tree, &snap.templates).expect("template");
    let mut file_entry = some_real_file_entry(&branch_template);
    file_entry.name = "f".into();

    let entries = vec![dir_entry("a"), file_entry, dir_entry("long_dir")];
    let template = Arc::new(TreeTemplate {
        version: dir_version(entries.iter().map(|e| (e.name.as_ref(), e.version))),
        entries: entries.into_boxed_slice(),
    });

    // At this path "a" fits within MAX_PATH_BYTES but "long_dir" does not.
    let path_len = MAX_PATH_BYTES - 6;
    let deep_id = snap.alloc_id();
    let deep_dir = Arc::new(Node {
        id: deep_id,
        parent: Some(snap.root()),
        mtime,
        version: template.version,
        body: NodeBody::TreeDir(TreeDirBody::new(Arc::clone(&template), path_len)),
    });
    let mut delta = HashMap::new();
    delta.insert(deep_id, deep_dir);
    snap.install_generation(delta);

    let before = snap.getattr(deep_id).unwrap();
    assert_eq!(before.nlink, 3, "only one subdir fits under MAX_PATH_BYTES");

    let listed = snap.readdir(deep_id, None, usize::MAX).unwrap();
    let names: Vec<&str> = listed.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["a", "f"]);
    assert_eq!(snap.getattr(deep_id).unwrap(), before);
    check_invariants_at(&snap, deep_id).expect("invariants on capped directory");

    // The same shared template at a shallower path exposes both subdirs.
    let shallow_id = snap.alloc_id();
    let shallow_dir = Arc::new(Node {
        id: shallow_id,
        parent: Some(snap.root()),
        mtime,
        version: template.version,
        body: NodeBody::TreeDir(TreeDirBody::new(template, 8)),
    });
    let mut delta = HashMap::new();
    delta.insert(shallow_id, shallow_dir);
    snap.install_generation(delta);
    assert_eq!(snap.getattr(shallow_id).unwrap().nlink, 4);
}

#[test]
fn total_files_counts_distinct_nodes_across_overlays_and_materialization() {
    let fixture = Fixture::new();
    let snap = Snapshot::open(fixture.repo_path()).expect("open");
    let root = snap.root();
    let mtime = Timestamp { secs: 1, nanos: 0 };

    let initial_total = snap.statfs().total_files;
    let root_node = snap.get_node(root).unwrap();
    for _ in 0..(MAX_GENERATION_DEPTH * 4) {
        let overlaid_root = ns_node(ROOT, None, root_node.mtime, unchanged_ns_body(&root_node));
        let mut delta = HashMap::new();
        delta.insert(ROOT, overlaid_root);
        snap.install_generation(delta);
    }
    assert_eq!(
        snap.statfs().total_files,
        initial_total,
        "re-installing an existing NodeId does not add a node"
    );

    // A new container id is counted once, even when overlaid and compacted many times.
    let extra_id = snap.alloc_id();
    for round in 0..(MAX_GENERATION_DEPTH * 4) {
        let extra = Arc::new(Node {
            id: extra_id,
            parent: Some(root),
            mtime,
            version: round as u64 + 1,
            body: NodeBody::NsDir(NsDirBody {
                ns: Ns::Bucket,
                children: Vec::new(),
                nlink: 2,
            }),
        });
        let overlaid_root = ns_node(ROOT, None, root_node.mtime, unchanged_ns_body(&root_node));
        let mut delta = HashMap::new();
        delta.insert(ROOT, overlaid_root);
        delta.insert(extra_id, extra);
        snap.install_generation(delta);
        assert_eq!(snap.statfs().total_files, initial_total + 1);
    }

    // Materialising a git tree directory's children counts each new node once.
    let repo = Repository::open(fixture.repo_path()).expect("repo");
    let refs = repo.refs().expect("refs");
    let branch_root = walk_ref(&snap, &refs[0]);
    assert!(matches!(
        snap.get_node(branch_root).unwrap().body,
        NodeBody::TreeDir(_)
    ));
    let total_before_readdir = snap.statfs().total_files;
    let listed = snap.readdir(branch_root, None, usize::MAX).unwrap();
    assert_eq!(
        snap.statfs().total_files,
        total_before_readdir + listed.len() as u64
    );
    snap.readdir(branch_root, None, usize::MAX).unwrap();
    assert_eq!(
        snap.statfs().total_files,
        total_before_readdir + listed.len() as u64
    );
}

#[test]
fn unreferenced_materialized_nodes_are_reclaimed_with_generations() {
    let fixture = Fixture::new();
    let snap = Snapshot::open(fixture.repo_path()).expect("open");
    let repo = Repository::open(fixture.repo_path()).expect("repo");
    let refs = repo.refs().expect("refs");
    let mtime = Timestamp { secs: 1, nanos: 0 };
    let branch_id = walk_ref(&snap, &refs[0]);

    let listed = snap.readdir(branch_id, None, usize::MAX).unwrap();
    assert!(!listed.is_empty(), "fixture branch is not empty");
    let mut old_ids: Vec<NodeId> = listed.iter().map(|e| e.id).collect();
    let mut weak_nodes: Vec<std::sync::Weak<Node>> = old_ids
        .iter()
        .map(|&id| Arc::downgrade(&snap.get_node(id).unwrap()))
        .collect();
    if let Some(subdir) = listed.iter().find(|e| e.attr.kind == NodeKind::Dir) {
        let sub_listed = snap.readdir(subdir.id, None, usize::MAX).unwrap();
        for e in sub_listed {
            weak_nodes.push(Arc::downgrade(&snap.get_node(e.id).unwrap()));
            old_ids.push(e.id);
        }
    }
    assert!(old_ids.iter().all(|&id| snap.getattr(id).is_ok()));

    let prev_gen = snap.generation.load_full();

    let replacement = {
        let branch_node = snap.get_node(branch_id).unwrap();
        let (template, path_len, parent) = match &branch_node.body {
            NodeBody::TreeDir(d) => (Arc::clone(&d.template), d.path_len, branch_node.parent),
            _ => panic!("ref root must be a TreeDir"),
        };
        Arc::new(Node {
            id: branch_id,
            parent,
            mtime,
            version: template.version,
            body: NodeBody::TreeDir(TreeDirBody::new(template, path_len)),
        })
    };
    let mut delta = HashMap::new();
    delta.insert(branch_id, Arc::clone(&replacement));
    // Point every namespace ancestor at the replacement node too: `DirChild`
    // holds `Arc<Node>`, so only overlaying the whole root-to-leaf container
    // path detaches the old branch node from the current generation.
    let mut child = Arc::clone(&replacement);
    loop {
        let parent_id = child.parent.unwrap();
        let parent_node = snap.get_node(parent_id).unwrap();
        let (grand_parent, mtime_of_parent, child_name) = match &parent_node.body {
            NodeBody::NsDir(d) => (
                parent_node.parent,
                parent_node.mtime,
                d.children
                    .iter()
                    .find(|c| c.node.id == child.id)
                    .expect("child listed in container")
                    .name
                    .clone(),
            ),
            _ => panic!("branch ancestor must be an NsDir"),
        };
        let new_parent = ns_node(
            parent_id,
            grand_parent,
            mtime_of_parent,
            replace_child_in_ns(&parent_node, &child_name, &child),
        );
        delta.insert(parent_id, Arc::clone(&new_parent));
        child = new_parent;
        if parent_id == ROOT {
            break;
        }
    }
    drop(child);
    drop(replacement);
    snap.install_generation(delta);
    assert_eq!(
        snap.readdir(branch_id, None, usize::MAX).unwrap().len(),
        listed.len()
    );

    let dummy_delta = |version: u64| {
        let id = snap.alloc_id();
        let node = Arc::new(Node {
            id,
            parent: Some(snap.root()),
            mtime,
            version,
            body: NodeBody::NsDir(NsDirBody {
                ns: Ns::Bucket,
                children: Vec::new(),
                nlink: 2,
            }),
        });
        let mut delta = HashMap::new();
        delta.insert(id, node);
        delta
    };

    for round in 0..(MAX_GENERATION_DEPTH * 2 + 8) {
        snap.install_generation(dummy_delta(round as u64 + 1));
    }
    for &id in &old_ids {
        assert!(
            snap.get_node_in(Some(&prev_gen), id).is_some(),
            "nodes of a live pinned generation must stay resolvable"
        );
    }

    drop(prev_gen);
    for round in 0..2_000u64 {
        if weak_nodes.iter().all(|w| w.upgrade().is_none()) {
            break;
        }
        snap.install_generation(dummy_delta(round + 100));
    }

    assert!(
        weak_nodes.iter().all(|w| w.upgrade().is_none()),
        "nodes of a dropped generation must be freed, not kept alive by the slab"
    );
    for &id in &old_ids {
        assert_eq!(snap.getattr(id), Err(Error::Stale));
    }
    assert_eq!(
        snap.readdir(branch_id, None, usize::MAX).unwrap().len(),
        listed.len()
    );
}

#[test]
fn alloc_id_never_wraps_to_root_or_hands_out_max() {
    let fixture = Fixture::new();
    let snap = Snapshot::open(fixture.repo_path()).expect("open");

    // Even a zero counter never hands out ROOT.
    snap.next_id.store(0, Ordering::Relaxed);
    assert_ne!(snap.alloc_id(), ROOT);

    // The last allocatable id is u64::MAX - 1; afterwards the counter
    // saturates at u64::MAX instead of wrapping around to 0.
    snap.next_id.store(u64::MAX - 1, Ordering::Relaxed);
    assert_eq!(snap.alloc_id(), u64::MAX - 1);
    let exhausted = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| snap.alloc_id()));
    assert!(exhausted.is_err(), "exhausted NodeId space must not wrap");
    assert_eq!(snap.next_id.load(Ordering::Relaxed), u64::MAX);
    let again = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| snap.alloc_id()));
    assert!(again.is_err(), "counter stays saturated on further calls");
}

#[test]
fn slab_rejects_ids_that_do_not_fit_segment_index_usize() {
    let slab = NodeSlab::new();
    let node = Arc::new(Node {
        id: 1,
        parent: Some(ROOT),
        mtime: Timestamp { secs: 1, nanos: 0 },
        version: 1,
        body: NodeBody::NsDir(NsDirBody {
            ns: Ns::Bucket,
            children: Vec::new(),
            nlink: 2,
        }),
    });
    slab.insert(1, node);
    assert!(slab.get(1).is_some());
    assert!(slab.get(ROOT).is_none());
    assert!(slab.get(u64::MAX).is_none());
    assert!(slab.get(SLAB_SEGMENT_SIZE + 1).is_none());
    // Would alias slot 0 if seg_idx were truncated to 32-bit usize.
    let wide = SLAB_SEGMENT_SIZE * (1u64 << 32) + 1;
    assert!(slab.get(wide).is_none());
}

#[test]
fn rev_lookup_through_pinned_view_resolves_in_that_view() {
    let fixture = Fixture::new();
    let snap = Snapshot::open(fixture.repo_path()).expect("open");
    let hex = fixture.rev_parse("main");

    let prev_gen = snap.generation.load_full();
    let view = GenerationView {
        snap: &snap,
        generation: prev_gen,
    };

    let rev_dir = view.lookup(snap.root(), "rev").expect("rev dir");
    let rev_root = view
        .lookup(rev_dir, &hex)
        .expect("resolve /rev via pinned view");

    let attr = view
        .getattr(rev_root)
        .expect("rev root must resolve in the same view that looked it up");
    assert_eq!(attr.kind, NodeKind::Dir);
    let entries = view
        .readdir(rev_root, None, usize::MAX)
        .expect("readdir rev root");
    assert!(!entries.is_empty());
    for entry in &entries {
        assert_eq!(view.lookup(rev_root, &entry.name), Ok(entry.id));
        assert_eq!(view.getattr(entry.id).unwrap(), entry.attr);
    }
    assert_eq!(snap.getattr(rev_root).unwrap(), attr);

    // The /rev root stays alive across generation churn and compaction.
    for i in 0..(MAX_GENERATION_DEPTH * 3) {
        let _ = snap.lookup(snap.lookup(snap.root(), "rev").unwrap(), &hex);
        let extra_id = snap.alloc_id();
        let mut delta = HashMap::new();
        delta.insert(
            extra_id,
            Arc::new(Node {
                id: extra_id,
                parent: Some(snap.root()),
                mtime: Timestamp {
                    secs: i as i64,
                    nanos: 0,
                },
                version: i as u64 + 1,
                body: NodeBody::NsDir(NsDirBody {
                    ns: Ns::Bucket,
                    children: Vec::new(),
                    nlink: 2,
                }),
            }),
        );
        snap.install_generation(delta);
    }
    assert_eq!(view.getattr(rev_root), Ok(attr));
    assert_eq!(snap.getattr(rev_root), Ok(attr));
}
