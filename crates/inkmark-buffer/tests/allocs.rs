//! Deterministic allocation checks for undo/redo and file decoding.
//!
//! Kept in a dedicated integration test binary so [`CountingAlloc`] can be
//! installed as the global allocator without affecting other test targets.

use inkmark_bench::{CountingAlloc, allocations};
use inkmark_buffer::file::{self, LineEnding};
use inkmark_buffer::{Document, Edit, EditKind, Selection};

#[global_allocator]
static ALLOC: CountingAlloc = CountingAlloc;

#[test]
fn undo_redo_and_decode_avoid_redundant_allocations() {
    // 1. `file::decode` on BOM + CRLF performs zero heap allocations (strictly in-place).
    let mut raw = b"\xEF\xBB\xBF".to_vec();
    for i in 0..8_000 {
        raw.extend_from_slice(format!("line {i:04} with some prose and café\r\n").as_bytes());
    }
    let (a0, b0) = allocations();
    let (text, enc) = file::decode(raw).unwrap();
    let (a1, b1) = allocations();
    assert!(enc.bom);
    assert_eq!(enc.line_ending, LineEnding::CrLf);
    assert_eq!(a1 - a0, 0, "file::decode should not allocate on BOM+CRLF");
    assert_eq!(b1 - b0, 0, "file::decode should allocate 0 extra bytes");
    drop(text);

    // 2. `Document::open` streams BOM + CRLF directly into a Rope without
    //    holding multiple full-file copies in memory.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bom_crlf.md");
    let mut file_bytes = b"\xEF\xBB\xBF".to_vec();
    for i in 0..16_000 {
        file_bytes.extend_from_slice(format!("paragraph {i:05} hello world\r\n").as_bytes());
    }
    let disk_len = file_bytes.len() as u64;
    std::fs::write(&path, &file_bytes).unwrap();
    drop(file_bytes);

    let (_, ob0) = allocations();
    let doc = Document::open(&path).unwrap();
    let (_, ob1) = allocations();
    let open_alloc_bytes = ob1 - ob0;
    assert!(doc.encoding().bom);
    assert_eq!(doc.encoding().line_ending, LineEnding::CrLf);
    // Streaming allocates only the 64 KiB read buffer plus the Rope leaves/tree
    // (roughly ~1.3-1.5x file bytes), well below the old ~3x (Vec + replace String + Rope).
    assert!(
        open_alloc_bytes < disk_len * 2,
        "Document::open allocated {open_alloc_bytes} bytes for a {disk_len}-byte BOM+CRLF file (expected < 2x)"
    );
    drop(doc);

    // 3. `Document::undo` and `Document::redo` on a large replacement do not
    //    clone `inverses` or allocate throwaway inverse `String`s.
    let large_old = "old line content here\n".repeat(4_000);
    let large_new = "new replacement text!!\n".repeat(4_000);
    let payload_bytes = large_old.len() as u64;
    assert!(payload_bytes > 80_000);

    let mut doc = Document::from_text(&large_old);
    doc.apply(
        vec![Edit::replace(0..doc.len(), large_new.clone())],
        Selection::caret(0),
        Selection::caret(large_new.len()),
        EditKind::Other,
    )
    .unwrap();

    // Warm up one cycle so `EditLog`'s VecDeque capacity is established.
    assert_eq!(doc.undo(), Some(Selection::caret(0)));
    assert_eq!(doc.redo(), Some(Selection::caret(large_new.len())));

    // Measure undo/redo on a 500-edit multi-edit transaction as well as the
    // large full-doc replacement: neither should allocate a full copy of the
    // replaced text for throwaway inverses.
    let (_, ub0) = allocations();
    assert_eq!(doc.undo(), Some(Selection::caret(0)));
    let (_, ub1) = allocations();
    assert_eq!(doc.redo(), Some(Selection::caret(large_new.len())));
    let (_, ub2) = allocations();

    // Rope::insert necessarily copies the inserted string into rope chunks (~1x),
    // whereas the old code also cloned `inverses` AND allocated `removed: String`
    // (~3x for undo, ~2x for redo).
    let undo_bytes = ub1 - ub0;
    let redo_bytes = ub2 - ub1;
    assert!(
        undo_bytes < payload_bytes * 2,
        "undo allocated {undo_bytes} bytes for {payload_bytes}-byte payload (expected < 2x)"
    );
    assert!(
        redo_bytes < payload_bytes * 2,
        "redo allocated {redo_bytes} bytes for {payload_bytes}-byte payload (expected < 2x)"
    );

    // For a 500-edit single-char batch, undo/redo must not allocate a cloned
    // `Vec<Edit>` or 500 throwaway inverse `String`s (should be << 500 allocs).
    let mut small_doc = Document::from_text(&"a".repeat(2_000));
    let edits: Vec<Edit> = (0..500)
        .map(|i| Edit::replace(i * 2..i * 2 + 1, "b"))
        .collect();
    small_doc
        .apply(
            edits,
            Selection::caret(0),
            Selection::caret(0),
            EditKind::Other,
        )
        .unwrap();
    // Warm up EditLog capacity.
    small_doc.undo();
    small_doc.redo();

    let (ua0, _) = allocations();
    small_doc.undo();
    let (ua1, _) = allocations();
    small_doc.redo();
    let (ua2, _) = allocations();

    // Old code did 501+ allocations on undo (cloned Vec<Edit> + 500 inverse Strings
    // + 500 throwaway removed Strings + changes Vec) and 502+ on redo.
    assert!(
        (ua1 - ua0) < 50,
        "500-edit undo made {} allocations (expected < 50)",
        ua1 - ua0
    );
    assert!(
        (ua2 - ua1) < 50,
        "500-edit redo made {} allocations (expected < 50)",
        ua2 - ua1
    );
}
