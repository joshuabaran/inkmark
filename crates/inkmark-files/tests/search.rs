//! The folder walk a search uses. The sidebar never reads ahead of an
//! expanded directory; this does, and it has to stop for a symlink cycle.

use std::fs;
use std::io;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::path::Path;

use inkmark_files::{walk_notes, walk_openable_bounded};

fn write(path: &Path, text: &str) {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::write(path, text).unwrap();
}

#[test]
fn walk_lists_markdown_notes_and_skips_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("file10.md"), "a\n");
    write(&dir.path().join("file2.md"), "b\n");
    write(&dir.path().join("notes/nested.md"), "c\n");
    write(&dir.path().join("picture.png"), "nope\n");
    write(&dir.path().join("plain.txt"), "nope\n");
    write(&dir.path().join(".hidden.md"), "dot\n");
    write(&dir.path().join(".secret/inside.md"), "dot\n");

    let notes = walk_notes(dir.path(), false, None).unwrap();
    let relative: Vec<_> = notes.iter().map(|note| note.relative.as_str()).collect();
    assert_eq!(relative, vec!["file2.md", "file10.md", "notes/nested.md"]);

    let all = walk_notes(dir.path(), true, None).unwrap();
    let relative: Vec<_> = all.iter().map(|note| note.relative.as_str()).collect();
    assert_eq!(
        relative,
        vec![
            ".hidden.md",
            ".secret/inside.md",
            "file2.md",
            "file10.md",
            "notes/nested.md",
        ]
    );
}

#[test]
fn a_symlink_cycle_is_walked_once() {
    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("sub/note.md"), "x\n");
    symlink(dir.path().join("sub"), dir.path().join("sub/again")).unwrap();
    symlink(dir.path(), dir.path().join("up")).unwrap();

    let notes = walk_notes(dir.path(), false, None).unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].relative, "sub/note.md");
    assert_eq!(notes[0].name, "note.md");
}

#[test]
fn an_unreadable_root_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path();
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o0);
    fs::set_permissions(path, perms).unwrap();
    let result = walk_notes(path, false, None);
    let mut perms = fs::metadata(path).unwrap().permissions();
    perms.set_mode(0o700);
    fs::set_permissions(path, perms).unwrap();
    assert_eq!(result.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
}

#[test]
fn an_unreadable_subdirectory_is_skipped() {
    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("note.md"), "a\n");
    let locked = dir.path().join("locked");
    write(&locked.join("secret.md"), "b\n");
    let mut perms = fs::metadata(&locked).unwrap().permissions();
    perms.set_mode(0o0);
    fs::set_permissions(&locked, perms).unwrap();
    let result = walk_notes(dir.path(), false, None);
    let mut perms = fs::metadata(&locked).unwrap().permissions();
    perms.set_mode(0o700);
    fs::set_permissions(&locked, perms).unwrap();
    let notes = result.unwrap();
    assert_eq!(notes.len(), 1);
    assert_eq!(notes[0].relative, "note.md");
}

#[test]
fn symlinks_escaping_root_are_skipped_and_internal_dedup_is_deterministic() {
    let root = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    write(&outside.path().join("secret.md"), "outside\n");
    write(&outside.path().join("nested/more.md"), "outside\n");
    write(&root.path().join("sub/note.md"), "inside\n");

    // External directory and file symlinks must never be crawled or returned.
    symlink(outside.path(), root.path().join("escape_dir")).unwrap();
    symlink(
        outside.path().join("secret.md"),
        root.path().join("escape_file.md"),
    )
    .unwrap();
    // An internal symlink whose name sorts before `sub` must still lose to the
    // real directory `sub` deterministically.
    symlink(root.path().join("sub"), root.path().join("aaa_link")).unwrap();

    let notes = walk_notes(root.path(), false, None).unwrap();
    let relative: Vec<_> = notes.iter().map(|note| note.relative.as_str()).collect();
    assert_eq!(relative, vec!["sub/note.md"]);
}

#[test]
fn walk_openable_matches_sidebar_visibility_rules() {
    let dir = tempfile::tempdir().unwrap();
    write(&dir.path().join("README.md"), "# Hi\n");
    write(&dir.path().join(".claude/rules.md"), "# Rules\n");
    write(&dir.path().join(".claude/settings.json"), "{}\n");
    write(&dir.path().join(".git/HEAD"), "ref: refs/heads/master\n");
    write(&dir.path().join("config.toml"), "[font]\n");
    write(&dir.path().join("src/main.rs"), "fn main() {}\n");
    write(&dir.path().join("photo.png"), "png\n");
    write(&dir.path().join(".hidden.md"), "secret\n");

    // Without show_all: only Markdown in visible dirs + VISIBLE_DOT_DIRS.
    let md_only = walk_openable_bounded(dir.path(), false, None).unwrap();
    let rels: Vec<_> = md_only.notes.iter().map(|n| n.relative.as_str()).collect();
    assert_eq!(rels, vec![".claude/rules.md", "README.md"]);

    // With show_all: Markdown + editable + read-only text/source, excluding binaries.
    let all = walk_openable_bounded(dir.path(), true, None).unwrap();
    let rels: Vec<_> = all.notes.iter().map(|n| n.relative.as_str()).collect();
    assert_eq!(
        rels,
        vec![
            ".claude/rules.md",
            ".claude/settings.json",
            ".git/HEAD",
            ".hidden.md",
            "config.toml",
            "README.md",
            "src/main.rs",
        ]
    );
}
