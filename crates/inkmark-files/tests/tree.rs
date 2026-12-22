//! Temp-directory coverage for sorting, filtering, lazy expand, symlinks,
//! unreadable folders, and command-line root selection.

use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::{Path, PathBuf};

use inkmark_files::{Entry, Kind, Launch, Tree, choose_root, list_dir, walk_notes};

fn names(tree: &mut Tree) -> Vec<String> {
    tree.rows()
        .iter()
        .map(|row| format!("{}{}", "  ".repeat(row.depth as usize), row.name))
        .collect()
}

fn row(tree: &mut Tree, name: &str) -> inkmark_files::Row {
    tree.rows()
        .iter()
        .find(|row| row.name == name)
        .cloned()
        .unwrap_or_else(|| panic!("no row {name}"))
}

fn touch(path: &Path) {
    fs::write(path, "").unwrap();
}

#[test]
fn folders_sort_first_and_names_sort_naturally_ignoring_case() {
    let dir = tempfile::tempdir().unwrap();
    for name in ["file10.md", "file2.md", "File2.md", "zed.md", "b.md"] {
        touch(&dir.path().join(name));
    }
    fs::create_dir(dir.path().join("dir10")).unwrap();
    fs::create_dir(dir.path().join("dir2")).unwrap();
    touch(&dir.path().join("dir2").join("nested.md"));

    let listed: Vec<_> = list_dir(dir.path(), false, None)
        .unwrap()
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert_eq!(
        listed,
        vec![
            "dir2".to_string(),
            "dir10".to_string(),
            "b.md".to_string(),
            "File2.md".to_string(),
            "file2.md".to_string(),
            "file10.md".to_string(),
            "zed.md".to_string(),
        ]
    );

    // The nested file is not part of the root listing.
    assert!(!listed.iter().any(|name| name == "nested.md"));

    let mut tree = Tree::new(dir.path());
    assert!(tree.rows().is_empty(), "root children are not read yet");
    assert_eq!(tree.pending().len(), 1);
    tree.load_pending();
    assert_eq!(
        names(&mut tree),
        vec![
            "dir2",
            "dir10",
            "b.md",
            "File2.md",
            "file2.md",
            "file10.md",
            "zed.md"
        ]
    );
    // Still lazy: dir2's child stays unread until dir2 is expanded.
    assert!(!names(&mut tree).iter().any(|name| name.contains("nested")));
    let dir2 = row(&mut tree, "dir2").index;
    tree.expand(dir2);
    assert!(names(&mut tree).iter().any(|name| name == "  nested.md"));
}

#[test]
fn markdown_extensions_dotfiles_and_the_show_all_toggle() {
    let dir = tempfile::tempdir().unwrap();
    for name in [
        "notes.md",
        "guide.markdown",
        "old.mdown",
        "draft.mkd",
        "README.MD",
        "notes.txt",
        "config.json",
        "photo.png",
        "app.exe",
        ".secret.md",
    ] {
        touch(&dir.path().join(name));
    }
    fs::create_dir(dir.path().join(".hidden")).unwrap();
    touch(&dir.path().join(".hidden").join("x.md"));
    fs::create_dir(dir.path().join("empty")).unwrap();

    let visible: Vec<_> = list_dir(dir.path(), false, None)
        .unwrap()
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert_eq!(
        visible,
        vec![
            "empty".to_string(),
            "draft.mkd".to_string(),
            "guide.markdown".to_string(),
            "notes.md".to_string(),
            "old.mdown".to_string(),
            "README.MD".to_string(),
        ]
    );

    let all = list_dir(dir.path(), true, None).unwrap();
    let find = |name: &str| -> Entry {
        all.iter()
            .find(|entry| entry.name == name)
            .cloned()
            .unwrap_or_else(|| panic!("missing {name}"))
    };
    assert!(find("notes.txt").kind.openable());
    assert!(find("config.json").kind.openable());
    assert!(!find("photo.png").kind.openable());
    assert!(!find("app.exe").kind.openable());
    assert!(find(".secret.md").kind.openable());
    assert!(find(".hidden").kind.is_dir());
    assert!(find("empty").kind.is_dir());
    assert!(find("notes.md").kind.openable());

    let mut tree = Tree::new(dir.path());
    tree.load_pending();
    assert!(!names(&mut tree).iter().any(|name| name.contains("secret")));
    let root = tree.dirs_at(dir.path())[0];
    tree.invalidate(root);
    let generation = tree.pending()[0].generation;
    tree.set_show_all(true);
    let pending = tree.pending();
    assert_eq!(pending.len(), 1);
    assert_ne!(
        pending[0].generation, generation,
        "a listing still being read kept the old filter"
    );
    assert!(pending[0].show_all);
    tree.load_pending();
    let shown = names(&mut tree);
    assert!(shown.iter().any(|name| name == ".secret.md"));
    assert!(shown.iter().any(|name| name == ".hidden"));
    assert!(shown.iter().any(|name| name == "photo.png"));
}

#[test]
fn a_folder_lists_only_when_expanded_and_sees_files_added_before_that() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("sub");
    fs::create_dir(&sub).unwrap();
    let mut tree = Tree::new(dir.path());
    tree.load_pending();
    assert_eq!(names(&mut tree), vec!["sub".to_string()]);
    touch(&sub.join("late.md"));
    assert_eq!(names(&mut tree), vec!["sub".to_string()]);
    let sub_index = row(&mut tree, "sub").index;
    tree.expand(sub_index);
    assert_eq!(
        names(&mut tree),
        vec!["sub".to_string(), "  late.md".to_string()]
    );
}

#[test]
fn symlinks_list_their_target_but_loops_and_dangling_links_do_not_recurse() {
    let dir = tempfile::tempdir().unwrap();
    let docs = dir.path().join("docs");
    fs::create_dir(&docs).unwrap();
    touch(&docs.join("a.md"));
    symlink("docs", dir.path().join("linkdir")).unwrap();
    symlink("loop", dir.path().join("loop")).unwrap();
    symlink("missing.md", dir.path().join("gone.md")).unwrap();
    let sub = dir.path().join("sub");
    fs::create_dir(&sub).unwrap();
    touch(&sub.join("note.md"));
    // Points at the tree root: expanding it must not walk the tree again.
    symlink("..", sub.join("up")).unwrap();

    let mut tree = Tree::new(dir.path());
    tree.load_pending();
    let loop_row = row(&mut tree, "loop");
    assert!(matches!(loop_row.kind, Kind::Dir { looped: true, .. }));
    tree.expand(loop_row.index);
    assert_eq!(
        names(&mut tree)
            .iter()
            .filter(|name| *name == "loop")
            .count(),
        1
    );

    let gone = row(&mut tree, "gone.md");
    assert!(matches!(gone.kind, Kind::File { openable: true }));

    let link = row(&mut tree, "linkdir").index;
    tree.expand(link);
    assert!(names(&mut tree).iter().any(|name| name == "  a.md"));

    let sub_index = row(&mut tree, "sub").index;
    tree.expand(sub_index);
    let up = row(&mut tree, "up");
    tree.expand(up.index);
    let up = row(&mut tree, "up");
    assert!(matches!(up.kind, Kind::Dir { looped: true, .. }));
    // `sub` is not listed again under `up`.
    assert_eq!(
        names(&mut tree)
            .iter()
            .filter(|name| name.ends_with("sub"))
            .count(),
        1
    );
    assert!(names(&mut tree).iter().any(|name| name == "  note.md"));
}

#[test]
fn an_unreadable_folder_is_marked_and_the_rest_of_the_tree_still_lists() {
    let dir = tempfile::tempdir().unwrap();
    touch(&dir.path().join("ok.md"));
    let secret = dir.path().join("secret");
    fs::create_dir(&secret).unwrap();
    touch(&secret.join("hidden.md"));
    let _restore = ModeGuard(secret.clone());
    let mut perms = fs::metadata(&secret).unwrap().permissions();
    perms.set_mode(0o000);
    fs::set_permissions(&secret, perms).unwrap();
    if fs::read_dir(&secret).is_ok() {
        // Running as root ignores the mode bits; the case can't be asserted.
        return;
    }

    let mut tree = Tree::new(dir.path());
    tree.load_pending();
    assert!(names(&mut tree).iter().any(|name| name == "ok.md"));
    let secret_row = row(&mut tree, "secret");
    tree.expand(secret_row.index);
    let secret_row = row(&mut tree, "secret");
    assert!(matches!(
        secret_row.kind,
        Kind::Dir {
            unreadable: true,
            ..
        }
    ));
    assert!(!names(&mut tree).iter().any(|name| name.contains("hidden")));

    let mut perms = fs::metadata(dir.path()).unwrap().permissions();
    perms.set_mode(0o000);
    let _root_restore = ModeGuard(dir.path().to_path_buf());
    fs::set_permissions(dir.path(), perms).unwrap();
    let mut rooted = Tree::new(dir.path());
    rooted.load_pending();
    assert!(matches!(
        rooted.root_kind(),
        Kind::Dir {
            unreadable: true,
            ..
        }
    ));
    assert!(rooted.rows().is_empty());
}

#[test]
fn the_root_follows_a_file_a_folder_a_missing_path_or_no_argument() {
    let cwd = tempfile::tempdir().unwrap();
    let cwd = cwd.path();
    fs::create_dir(cwd.join("notes")).unwrap();
    fs::create_dir(cwd.join("other")).unwrap();
    touch(&cwd.join("notes.md"));
    touch(&cwd.join("notes").join("a.md"));
    symlink("notes.md", cwd.join("link.md")).unwrap();
    symlink("notes", cwd.join("linkdir")).unwrap();

    assert_eq!(
        choose_root(&[], cwd),
        Ok(Launch::Folder {
            root: cwd.to_path_buf()
        })
    );
    assert_eq!(
        choose_root(&[PathBuf::from("notes.md")], cwd),
        Ok(Launch::Files {
            root: cwd.to_path_buf(),
            files: vec![cwd.join("notes.md")],
        })
    );
    assert_eq!(
        choose_root(&[cwd.join("notes.md")], cwd),
        Ok(Launch::Files {
            root: cwd.to_path_buf(),
            files: vec![cwd.join("notes.md")],
        })
    );
    assert_eq!(
        choose_root(&[cwd.join("notes")], cwd),
        Ok(Launch::Folder {
            root: cwd.join("notes")
        })
    );
    let missing = cwd.join("notes").join("brand-new.md");
    assert_eq!(
        choose_root(std::slice::from_ref(&missing), cwd),
        Ok(Launch::Files {
            root: cwd.join("notes"),
            files: vec![missing.clone()],
        })
    );
    // A link to a file browses the link's parent, not the target's.
    assert_eq!(
        choose_root(&[cwd.join("link.md")], cwd),
        Ok(Launch::Files {
            root: cwd.to_path_buf(),
            files: vec![cwd.join("link.md")],
        })
    );
    assert_eq!(
        choose_root(&[cwd.join("linkdir")], cwd),
        Ok(Launch::Folder {
            root: cwd.join("linkdir")
        })
    );
    assert_eq!(
        choose_root(
            &[PathBuf::from("notes/a.md"), PathBuf::from("notes.md")],
            cwd
        ),
        Ok(Launch::Files {
            root: cwd.join("notes"),
            files: vec![cwd.join("notes/a.md"), cwd.join("notes.md")],
        })
    );
    assert_eq!(
        choose_root(
            &[
                PathBuf::from("notes.md"),
                PathBuf::from("notes"),
                missing.clone(),
            ],
            cwd,
        ),
        Ok(Launch::Files {
            root: cwd.join("notes"),
            files: vec![cwd.join("notes.md"), missing],
        })
    );
    assert_eq!(
        choose_root(&[PathBuf::from("notes"), PathBuf::from("other")], cwd),
        Err("only one folder can be opened".into())
    );
    assert_eq!(
        choose_root(
            &[
                PathBuf::from("notes"),
                PathBuf::from("notes.md"),
                PathBuf::from("linkdir"),
            ],
            cwd,
        ),
        Err("only one folder can be opened".into())
    );
    let dangling = cwd.join("dangling.md");
    symlink("missing-target.md", &dangling).unwrap();
    assert_eq!(
        choose_root(std::slice::from_ref(&dangling), cwd),
        Ok(Launch::Files {
            root: cwd.to_path_buf(),
            files: vec![dangling],
        })
    );
    assert_eq!(
        choose_root(&[PathBuf::from("notes"), PathBuf::from("notes")], cwd),
        Err("only one folder can be opened".into())
    );
    assert_eq!(
        choose_root(&[PathBuf::from("notes.md")], Path::new("")),
        Ok(Launch::Files {
            root: PathBuf::new(),
            files: vec![PathBuf::from("notes.md")],
        })
    );
    // No argument is the current directory even when a relative file would
    // have used that same directory as its parent.
    assert!(matches!(
        choose_root(&[], Path::new("/tmp")),
        Ok(Launch::Folder { root }) if root == Path::new("/tmp")
    ));
}

#[test]
fn mdc_and_agent_dot_folders_are_visible_without_show_all() {
    let dir = tempfile::tempdir().unwrap();
    let expected_dirs = [
        ".agent",
        ".agents",
        ".claude",
        ".codex",
        ".cursor",
        ".gemini",
        ".github",
        ".grok",
        ".opencode",
        ".windsurf",
    ];
    for name in expected_dirs {
        fs::create_dir_all(dir.path().join(name)).unwrap();
    }
    fs::create_dir_all(dir.path().join(".cursor/rules")).unwrap();
    fs::create_dir_all(dir.path().join(".git")).unwrap();
    fs::create_dir_all(dir.path().join(".hidden")).unwrap();

    touch(&dir.path().join(".agent/rules.md"));
    touch(&dir.path().join(".agents/skills.md"));
    touch(&dir.path().join(".claude/rules.md"));
    touch(&dir.path().join(".claude/.secret.md"));
    touch(&dir.path().join(".codex/instructions.md"));
    touch(&dir.path().join(".cursor/rules/style.mdc"));
    touch(&dir.path().join(".gemini/context.md"));
    touch(&dir.path().join(".github/copilot-instructions.md"));
    touch(&dir.path().join(".grok/prompt.md"));
    touch(&dir.path().join(".opencode/agent.md"));
    touch(&dir.path().join(".windsurf/rules.md"));
    touch(&dir.path().join(".git/HEAD"));
    touch(&dir.path().join(".git/notes.md"));
    touch(&dir.path().join(".hidden/x.md"));
    touch(&dir.path().join("guide.mdc"));

    let visible: Vec<_> = list_dir(dir.path(), false, None)
        .unwrap()
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert_eq!(
        visible,
        vec![
            ".agent".to_string(),
            ".agents".to_string(),
            ".claude".to_string(),
            ".codex".to_string(),
            ".cursor".to_string(),
            ".gemini".to_string(),
            ".github".to_string(),
            ".grok".to_string(),
            ".opencode".to_string(),
            ".windsurf".to_string(),
            "guide.mdc".to_string(),
        ]
    );

    let walked: Vec<_> = walk_notes(dir.path(), false, None)
        .unwrap()
        .into_iter()
        .map(|note| note.relative)
        .collect();
    assert_eq!(
        walked,
        vec![
            ".agent/rules.md".to_string(),
            ".agents/skills.md".to_string(),
            ".claude/rules.md".to_string(),
            ".codex/instructions.md".to_string(),
            ".cursor/rules/style.mdc".to_string(),
            ".gemini/context.md".to_string(),
            ".github/copilot-instructions.md".to_string(),
            ".grok/prompt.md".to_string(),
            ".opencode/agent.md".to_string(),
            ".windsurf/rules.md".to_string(),
            "guide.mdc".to_string(),
        ]
    );

    let file_case = tempfile::tempdir().unwrap();
    for name in expected_dirs {
        touch(&file_case.path().join(name));
    }
    touch(&file_case.path().join("note.md"));
    let listed: Vec<_> = list_dir(file_case.path(), false, None)
        .unwrap()
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert_eq!(listed, vec!["note.md".to_string()]);
    let walked_file_case: Vec<_> = walk_notes(file_case.path(), false, None)
        .unwrap()
        .into_iter()
        .map(|note| note.relative)
        .collect();
    assert_eq!(walked_file_case, vec!["note.md".to_string()]);
    let listed_all: Vec<_> = list_dir(file_case.path(), true, None)
        .unwrap()
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert_eq!(
        listed_all,
        vec![
            ".agent".to_string(),
            ".agents".to_string(),
            ".claude".to_string(),
            ".codex".to_string(),
            ".cursor".to_string(),
            ".gemini".to_string(),
            ".github".to_string(),
            ".grok".to_string(),
            ".opencode".to_string(),
            ".windsurf".to_string(),
            "note.md".to_string(),
        ]
    );

    let outside = tempfile::tempdir().unwrap();
    touch(&outside.path().join("secret.md"));
    touch(&outside.path().join("secret.mdc"));

    let link_case = tempfile::tempdir().unwrap();
    let target_dir = link_case.path().join("agent-config");
    fs::create_dir(&target_dir).unwrap();
    touch(&target_dir.join("prompt.mdc"));
    symlink("agent-config", link_case.path().join(".claude")).unwrap();
    symlink("missing", link_case.path().join(".cursor")).unwrap();
    symlink(outside.path(), link_case.path().join(".github")).unwrap();
    symlink("agent-config/prompt.mdc", link_case.path().join(".codex")).unwrap();
    let listed_links: Vec<_> = list_dir(link_case.path(), false, None)
        .unwrap()
        .into_iter()
        .map(|entry| entry.name)
        .collect();
    assert_eq!(
        listed_links,
        vec![
            ".claude".to_string(),
            ".github".to_string(),
            "agent-config".to_string(),
        ]
    );
    let walked_links: Vec<_> = walk_notes(link_case.path(), false, None)
        .unwrap()
        .into_iter()
        .map(|note| note.relative)
        .collect();
    assert_eq!(walked_links, vec!["agent-config/prompt.mdc".to_string()]);
}

#[test]
fn a_folder_change_keeps_a_sibling_subfolder_expanded() {
    let dir = tempfile::tempdir().unwrap();
    let projects = dir.path().join("projects");
    let src = projects.join("src");
    fs::create_dir_all(&src).unwrap();
    touch(&src.join("main.md"));
    touch(&dir.path().join("todo.md"));

    let mut tree = Tree::new(dir.path());
    tree.load_pending();
    let projects_index = row(&mut tree, "projects").index;
    tree.expand(projects_index);
    let src_index = row(&mut tree, "src").index;
    tree.expand(src_index);
    assert!(row(&mut tree, "projects").expanded);
    assert!(row(&mut tree, "src").expanded);

    // A sibling save re-lists the parent. The expanded folders have to stay.
    fs::remove_file(dir.path().join("todo.md")).unwrap();
    touch(&dir.path().join("later.md"));
    let root = tree.dirs_at(dir.path())[0];
    tree.invalidate(root);
    tree.load_pending();

    assert!(row(&mut tree, "projects").expanded, "projects collapsed");
    assert!(row(&mut tree, "src").expanded, "src collapsed");
    let listed = names(&mut tree);
    assert!(
        listed.iter().any(|name| name == "    main.md"),
        "{listed:?}"
    );
    assert!(listed.iter().any(|name| name == "later.md"), "{listed:?}");
    assert!(
        !listed.iter().any(|name| name == "todo.md"),
        "removed file stayed: {listed:?}"
    );
}

#[test]
fn a_listing_for_a_removed_folder_does_not_land_on_the_reused_slot() {
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("old");
    fs::create_dir(&old).unwrap();
    touch(&old.join("a.md"));
    let mut tree = Tree::new(dir.path());
    tree.load_pending();
    let index = row(&mut tree, "old").index;
    tree.set_expanded(index, true);
    let generation = tree
        .pending()
        .into_iter()
        .find(|job| job.index == index)
        .expect("old should be waiting to list")
        .generation;

    fs::remove_dir_all(&old).unwrap();
    touch(&dir.path().join("new.md"));
    let root = tree.dirs_at(dir.path())[0];
    tree.invalidate(root);
    tree.load_pending();

    let replacement = row(&mut tree, "new.md");
    assert_eq!(
        replacement.index, index,
        "the removed folder's slot was not reused"
    );
    // The worker answers with the generation it started with.
    tree.apply(
        index,
        generation,
        Ok(vec![Entry {
            name: "a.md".into(),
            path: old.join("a.md"),
            kind: Kind::File { openable: true },
        }]),
    );
    let replacement = row(&mut tree, "new.md");
    assert!(
        matches!(replacement.kind, Kind::File { .. }),
        "stale listing rewrote the new file: {:?}",
        replacement.kind
    );
    assert!(!names(&mut tree).iter().any(|name| name.contains("a.md")));
}

#[test]
fn replacing_a_folders_entries_does_not_grow_the_node_table() {
    let dir = tempfile::tempdir().unwrap();
    let mut tree = Tree::new(dir.path());
    for round in 0..20 {
        if round > 0 {
            for i in 0..40 {
                fs::remove_file(dir.path().join(format!("f{}-{i}.md", round - 1))).unwrap();
            }
        }
        for i in 0..40 {
            touch(&dir.path().join(format!("f{round}-{i}.md")));
        }
        let root = tree.dirs_at(dir.path())[0];
        tree.invalidate(root);
        tree.load_pending();
    }
    assert_eq!(tree.rows().len(), 40);
    let stored = tree.stored_nodes();
    assert!(
        stored <= 50,
        "stored {stored} nodes after replacing the folder 20 times"
    );
}

#[test]
fn expanding_again_reads_the_folder() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("sub");
    fs::create_dir(&sub).unwrap();
    touch(&sub.join("a.md"));
    let mut tree = Tree::new(dir.path());
    tree.load_pending();
    let index = row(&mut tree, "sub").index;
    tree.expand(index);
    assert!(names(&mut tree).iter().any(|name| name == "  a.md"));

    tree.collapse(index);
    touch(&sub.join("b.md"));
    tree.expand(index);
    let listed = names(&mut tree);
    assert!(listed.iter().any(|name| name == "  a.md"));
    assert!(listed.iter().any(|name| name == "  b.md"));
}

#[test]
fn a_finished_listing_says_when_a_path_is_missing() {
    let dir = tempfile::tempdir().unwrap();
    let pics = dir.path().join("Pics");
    let mut tree = Tree::new(dir.path());
    assert!(
        !tree.settled_without(&pics),
        "the root has not been read yet"
    );

    tree.load_pending();
    assert!(tree.settled_without(&pics));
    assert!(tree.settled_without(Path::new("/tmp/inkmark-not-in-this-tree")));

    fs::create_dir(&pics).unwrap();
    let root = tree.dirs_at(dir.path())[0];
    tree.invalidate(root);
    assert!(
        !tree.settled_without(&pics),
        "a reload in flight still counts as waiting"
    );
    tree.load_pending();
    assert!(!tree.settled_without(&pics));

    let nested = pics.join("More");
    tree.reveal(&nested);
    tree.load_pending();
    assert!(tree.settled_without(&nested));
    fs::create_dir(&nested).unwrap();
    let pics_index = row(&mut tree, "Pics").index;
    tree.invalidate(pics_index);
    assert!(!tree.settled_without(&nested));
    tree.load_pending();
    assert!(!tree.settled_without(&nested));
}

#[test]
fn reveal_clears_after_reaching_target_and_does_not_reexpand_collapsed_ancestor() {
    let dir = tempfile::tempdir().unwrap();
    let deep = dir.path().join("a/b");
    fs::create_dir_all(&deep).unwrap();
    let target = deep.join("c.md");
    touch(&target);

    let mut tree = Tree::new(dir.path());
    tree.reveal(&target);
    tree.load_pending();

    assert!(names(&mut tree).iter().any(|name| name == "    c.md"));
    assert_eq!(tree.reveal_target(), None);

    let a_index = row(&mut tree, "a").index;
    tree.collapse(a_index);
    assert!(!row(&mut tree, "a").expanded);

    // Subsequent invalidations or expansions must not undo the manual collapse.
    let root = tree.dirs_at(dir.path())[0];
    tree.invalidate(root);
    tree.load_pending();
    assert!(
        !row(&mut tree, "a").expanded,
        "stale reveal re-expanded a manually collapsed ancestor"
    );

    // Aborted reveals (outside root, or missing under a loaded folder) also clear.
    tree.reveal(Path::new("/tmp/inkmark-outside-root/x.md"));
    assert_eq!(tree.reveal_target(), None);

    tree.reveal(&dir.path().join("missing.md"));
    assert_eq!(tree.reveal_target(), None);
}

#[test]
fn reveal_handles_non_utf8_path_components() {
    use std::ffi::OsStr;
    use std::os::unix::ffi::OsStrExt;

    let dir = tempfile::tempdir().unwrap();
    let non_utf8 = dir.path().join(OsStr::from_bytes(b"dir\xff"));
    fs::create_dir(&non_utf8).unwrap();
    let note = non_utf8.join("note.md");
    touch(&note);

    let mut tree = Tree::new(dir.path());
    tree.reveal(&note);
    tree.load_pending();

    assert!(
        tree.rows().iter().any(|r| r.path == note),
        "reveal did not expand non-UTF-8 ancestor directory"
    );
    assert_eq!(tree.reveal_target(), None);
}

#[test]
fn reuse_resets_looped_when_cyclic_symlink_is_replaced_by_normal_dir() {
    let dir = tempfile::tempdir().unwrap();
    let self_loop = dir.path().join("loop");
    symlink("loop", &self_loop).unwrap();
    let sub = dir.path().join("sub");
    fs::create_dir(&sub).unwrap();
    let up = sub.join("up");
    symlink("..", &up).unwrap();

    let mut tree = Tree::new(dir.path());
    tree.load_pending();
    assert!(matches!(
        row(&mut tree, "loop").kind,
        Kind::Dir { looped: true, .. }
    ));

    let sub_index = row(&mut tree, "sub").index;
    tree.expand(sub_index);
    let up_index = row(&mut tree, "up").index;
    tree.expand(up_index);
    assert!(matches!(
        row(&mut tree, "up").kind,
        Kind::Dir { looped: true, .. }
    ));

    // Replace both cyclic symlinks with real directories.
    fs::remove_file(&self_loop).unwrap();
    fs::create_dir(&self_loop).unwrap();
    touch(&self_loop.join("fresh.md"));

    fs::remove_file(&up).unwrap();
    fs::create_dir(&up).unwrap();
    touch(&up.join("inside.md"));

    let root = tree.dirs_at(dir.path())[0];
    tree.invalidate(root);
    tree.invalidate(sub_index);
    tree.load_pending();

    let loop_row = row(&mut tree, "loop");
    assert!(
        matches!(loop_row.kind, Kind::Dir { looped: false, .. }),
        "replaced self-loop stayed marked looped: {:?}",
        loop_row.kind
    );
    tree.expand(loop_row.index);
    assert!(names(&mut tree).iter().any(|name| name == "  fresh.md"));

    let up_row = row(&mut tree, "up");
    assert!(
        matches!(up_row.kind, Kind::Dir { looped: false, .. }),
        "replaced ancestor-loop stayed marked looped: {:?}",
        up_row.kind
    );
    assert!(names(&mut tree).iter().any(|name| name == "    inside.md"));
}

#[test]
fn reuse_clears_cached_canon_when_symlink_target_changes() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a");
    let b = dir.path().join("b");
    fs::create_dir_all(a.join("sub")).unwrap();
    fs::create_dir(&b).unwrap();
    touch(&a.join("note.md"));
    symlink("../a", b.join("sub")).unwrap();
    let link = dir.path().join("link");
    symlink("a", &link).unwrap();

    let mut tree = Tree::new(dir.path());
    tree.load_pending();
    let link_index = row(&mut tree, "link").index;
    tree.expand(link_index);
    let sub_index = row(&mut tree, "sub").index;

    // Retarget `link` from `a` to `b` and reload only the parent (`root`),
    // as the watcher does when a symlink entry in `root` is replaced.
    // Now `link/sub` resolves through `b/sub` to `a`, which is not an ancestor.
    fs::remove_file(&link).unwrap();
    symlink("b", &link).unwrap();

    let root = tree.dirs_at(dir.path())[0];
    tree.invalidate(root);
    tree.load_pending();

    tree.expand(sub_index);
    let sub_row = row(&mut tree, "sub");
    assert!(
        matches!(sub_row.kind, Kind::Dir { looped: false, .. }),
        "stale cached canon caused false loop detection: {:?}",
        sub_row.kind
    );
    assert!(names(&mut tree).iter().any(|name| name == "    note.md"));
}

struct ModeGuard(PathBuf);

impl Drop for ModeGuard {
    fn drop(&mut self) {
        let Ok(meta) = fs::metadata(&self.0) else {
            return;
        };
        let mut perms = meta.permissions();
        perms.set_mode(0o755);
        let _ = fs::set_permissions(&self.0, perms);
    }
}
