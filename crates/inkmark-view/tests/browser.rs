//! Drives the file sidebar with synthetic egui events. Listings arrive from
//! the worker thread, so waits poll until a deadline instead of sleeping a
//! fixed time.

use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};

use egui::{Event, Key, Modifiers, PointerButton, Pos2, RawInput, Rect, pos2};
use inkmark_view::{BrowserOutput, FileBrowser, OpenFile};

const SCREEN: Rect = Rect::from_min_max(Pos2::ZERO, pos2(800.0, 600.0));

struct Harness {
    ctx: egui::Context,
    browser: FileBrowser,
    time: f64,
    /// What the last frame drew, to find menu items by their text.
    shapes: Vec<egui::epaint::ClippedShape>,
}

impl Harness {
    fn new(root: &Path) -> Self {
        let ctx = egui::Context::default();
        ctx.set_theme(egui::Theme::Dark);
        let mut harness = Self {
            ctx,
            browser: FileBrowser::new(root),
            time: 0.0,
            shapes: Vec::new(),
        };
        harness.frame(vec![]);
        harness
    }

    fn frame(&mut self, events: Vec<Event>) -> BrowserOutput {
        self.time += 1.0 / 60.0;
        let input = RawInput {
            screen_rect: Some(SCREEN),
            time: Some(self.time),
            events,
            ..Default::default()
        };
        let browser = &mut self.browser;
        let mut output = BrowserOutput::default();
        let mut out = self.ctx.run_ui(input, |ui| {
            output = browser.show(ui);
        });
        out.textures_delta.clear();
        self.shapes = out.shapes;
        output
    }

    /// Where the last frame drew `text`, e.g. a context-menu item.
    fn text_rect(&self, text: &str) -> Option<Rect> {
        fn find(shape: &egui::Shape, text: &str) -> Option<Rect> {
            match shape {
                egui::Shape::Text(t) if t.galley.text() == text => {
                    Some(t.galley.rect.translate(t.pos.to_vec2()))
                }
                egui::Shape::Vec(shapes) => shapes.iter().find_map(|s| find(s, text)),
                _ => None,
            }
        }
        self.shapes.iter().find_map(|c| find(&c.shape, text))
    }

    /// Every place the last frame drew `text`.
    fn text_rects(&self, text: &str) -> Vec<Rect> {
        fn walk(shape: &egui::Shape, text: &str, out: &mut Vec<Rect>) {
            match shape {
                egui::Shape::Text(t) if t.galley.text() == text => {
                    out.push(t.galley.rect.translate(t.pos.to_vec2()));
                }
                egui::Shape::Vec(shapes) => {
                    for shape in shapes {
                        walk(shape, text, out);
                    }
                }
                _ => {}
            }
        }
        let mut out = Vec::new();
        for clip in &self.shapes {
            walk(&clip.shape, text, &mut out);
        }
        out
    }

    fn press(&mut self, key: Key) -> BrowserOutput {
        self.frame(vec![Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }])
    }

    fn click(&mut self, pos: Pos2) -> BrowserOutput {
        self.click_button(pos, PointerButton::Primary)
    }

    fn click_button(&mut self, pos: Pos2, button: PointerButton) -> BrowserOutput {
        let event = |pressed| Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: Modifiers::NONE,
        };
        self.frame(vec![Event::PointerMoved(pos), event(true)]);
        self.frame(vec![event(false)])
    }

    fn wait_until(&mut self, mut pred: impl FnMut(&mut FileBrowser) -> bool) {
        let start = Instant::now();
        loop {
            self.frame(vec![]);
            if pred(&mut self.browser) {
                return;
            }
            if start.elapsed() > Duration::from_secs(2) {
                panic!(
                    "sidebar did not update in time, rows: {:?}",
                    self.browser.row_names()
                );
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }
}

#[test]
fn keyboard_expands_collapses_moves_and_opens() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("sub");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("a.md"), "a\n").unwrap();
    fs::write(dir.path().join("b.md"), "b\n").unwrap();
    let mut h = Harness::new(dir.path());
    h.wait_until(|browser| browser.row_names() == ["sub", "b.md"]);

    h.browser.request_focus();
    h.press(Key::ArrowDown);
    h.press(Key::ArrowRight);
    h.wait_until(|browser| browser.row_names() == ["sub", "a.md", "b.md"]);

    // Left on an expanded folder collapses it.
    h.press(Key::ArrowLeft);
    h.frame(vec![]);
    assert_eq!(h.browser.row_names(), ["sub", "b.md"]);

    // Down onto the file, then Enter opens it.
    let output = h.press(Key::Enter);
    // Enter still lands on `sub` (a folder): it expands again.
    assert!(output.open_file.is_none());
    h.wait_until(|browser| browser.row_names().len() == 3);
    h.press(Key::ArrowDown);
    let output = h.press(Key::Enter);
    assert_eq!(
        output.open_file,
        Some(OpenFile {
            path: sub.join("a.md"),
            pin: false,
        })
    );
}

#[test]
fn clicking_a_file_opens_it_and_a_folder_expands() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("sub");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("a.md"), "a\n").unwrap();
    fs::write(dir.path().join("b.md"), "b\n").unwrap();
    let mut h = Harness::new(dir.path());
    h.wait_until(|browser| browser.row_rect(&dir.path().join("b.md")).is_some());

    let file = h.browser.row_rect(&dir.path().join("b.md")).unwrap();
    let output = h.click(file.center());
    assert_eq!(
        output.open_file,
        Some(OpenFile {
            path: dir.path().join("b.md"),
            pin: false,
        })
    );

    let folder = h.browser.row_rect(&sub).unwrap();
    let output = h.click(folder.center());
    assert!(output.open_file.is_none());
    h.wait_until(|browser| browser.row_names().contains(&"a.md".to_string()));
    let folder = h.browser.row_rect(&sub).unwrap();
    h.click(folder.center());
    h.frame(vec![]);
    assert!(!h.browser.row_names().contains(&"a.md".to_string()));
}

#[test]
fn a_double_click_pins_and_a_single_click_does_not() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("b.md");
    fs::write(&file, "b\n").unwrap();
    let mut h = Harness::new(dir.path());
    h.wait_until(|browser| browser.row_rect(&file).is_some());
    let at = h.browser.row_rect(&file).unwrap().center();
    let first = h.click(at);
    assert_eq!(
        first.open_file,
        Some(OpenFile {
            path: file.clone(),
            pin: false,
        })
    );
    let second = h.click(at);
    assert_eq!(
        second.open_file,
        Some(OpenFile {
            path: file,
            pin: true
        })
    );
}

#[test]
fn a_click_beside_another_row_does_not_pin() {
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.md");
    let b = dir.path().join("b.md");
    fs::write(&a, "a\n").unwrap();
    fs::write(&b, "b\n").unwrap();
    let mut h = Harness::new(dir.path());
    h.wait_until(|browser| browser.row_rect(&a).is_some() && browser.row_rect(&b).is_some());
    let a_rect = h.browser.row_rect(&a).unwrap();
    let b_rect = h.browser.row_rect(&b).unwrap();
    let (above, below, below_path) = if a_rect.top() < b_rect.top() {
        (a_rect, b_rect, b)
    } else {
        (b_rect, a_rect, a)
    };
    // Two pixels each side of the boundary is four pixels apart, inside
    // egui's six-pixel double-click distance, and on two different rows.
    let boundary = below.top();
    let on_above = pos2(above.center().x, boundary - 2.0);
    let on_below = pos2(below.center().x, boundary + 2.0);
    assert!(above.contains(on_above));
    assert!(below.contains(on_below));
    assert!(on_above.distance(on_below) < 6.0);
    let first = h.click(on_above);
    assert_eq!(first.open_file.as_ref().map(|open| open.pin), Some(false));
    let second = h.click(on_below);
    assert_eq!(
        second.open_file,
        Some(OpenFile {
            path: below_path,
            pin: false,
        })
    );
}

#[test]
fn a_middle_click_does_not_make_the_next_primary_click_a_pin() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("b.md");
    fs::write(&file, "b\n").unwrap();
    let mut h = Harness::new(dir.path());
    h.wait_until(|browser| browser.row_rect(&file).is_some());
    let at = h.browser.row_rect(&file).unwrap().center();
    let middle = h.click_button(at, PointerButton::Middle);
    assert!(middle.open_file.is_none());
    let primary = h.click(at);
    assert_eq!(
        primary.open_file,
        Some(OpenFile {
            path: file,
            pin: false,
        })
    );
}

#[test]
fn up_open_folder_and_refresh_are_in_the_header() {
    let dir = tempfile::tempdir().unwrap();
    let nested = dir.path().join("nested");
    fs::create_dir(&nested).unwrap();
    fs::write(nested.join("note.md"), "n\n").unwrap();
    let mut h = Harness::new(&nested);
    h.wait_until(|browser| browser.row_names() == ["note.md"]);

    let open = h.browser.open_folder_rect().unwrap();
    let output = h.click(open.center());
    assert!(output.open_folder);

    let up = h.browser.up_rect().unwrap();
    h.click(up.center());
    assert_eq!(h.browser.root(), dir.path());

    h.wait_until(|browser| browser.row_names().iter().any(|name| name == "nested"));
    fs::write(dir.path().join("later.md"), "l\n").unwrap();
    let refresh = h.browser.refresh_rect().expect("refresh button");
    h.click(refresh.center());
    h.wait_until(|browser| browser.row_names().iter().any(|name| name == "later.md"));
}

#[test]
fn keyboard_scroll_keeps_the_selected_row_in_view() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..80 {
        fs::write(dir.path().join(format!("note{i:02}.md")), "").unwrap();
    }
    let mut h = Harness::new(dir.path());
    h.wait_until(|browser| browser.row_count() == 80);
    let names = h.browser.row_names();
    h.browser.request_focus();
    for _ in 0..40 {
        h.press(Key::ArrowDown);
    }
    let selected = dir.path().join(&names[39]);
    let before = h
        .browser
        .row_rect(&selected)
        .expect("the selected row should be on screen");
    assert!(
        h.browser.row_rect(&dir.path().join(&names[0])).is_none(),
        "the list never left the top"
    );

    let next = dir.path().join(&names[40]);
    h.press(Key::ArrowDown);
    let after = h
        .browser
        .row_rect(&next)
        .expect("the next row should be on screen");
    assert!(
        (after.top() - before.top()).abs() < 40.0,
        "one row down jumped from {} to {}",
        before.top(),
        after.top()
    );

    h.browser.set_current(Some(dir.path().join(&names[0])));
    h.frame(vec![]);
    assert!(
        h.browser.row_rect(&dir.path().join(&names[0])).is_some(),
        "a file above the window was not scrolled back into view"
    );
}

#[test]
fn only_visible_rows_are_painted() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..400 {
        fs::write(dir.path().join(format!("note{i}.md")), "").unwrap();
    }
    let mut h = Harness::new(dir.path());
    h.wait_until(|browser| browser.row_count() == 400);
    let painted = h.browser.painted();
    assert!((1..40).contains(&painted), "painted {painted} rows of 400");
}

fn wait_for_names(h: &mut Harness, mut pred: impl FnMut(&[String]) -> bool) {
    let start = Instant::now();
    loop {
        h.frame(vec![]);
        let names = h.browser.row_names();
        if pred(&names) {
            return;
        }
        if start.elapsed() > Duration::from_secs(1) {
            panic!("sidebar did not update within 1s, rows: {names:?}");
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn a_new_sibling_does_not_collapse_an_expanded_folder() {
    let dir = tempfile::tempdir().unwrap();
    let projects = dir.path().join("projects");
    fs::create_dir(&projects).unwrap();
    fs::write(projects.join("note.md"), "n\n").unwrap();
    fs::write(dir.path().join("todo.md"), "t\n").unwrap();
    let mut h = Harness::new(dir.path());
    h.wait_until(|browser| browser.row_names().iter().any(|name| name == "projects"));
    h.browser.request_focus();
    h.press(Key::ArrowDown);
    h.press(Key::ArrowRight);
    h.wait_until(|browser| browser.row_names().iter().any(|name| name == "note.md"));

    fs::write(dir.path().join("later.md"), "l\n").unwrap();
    wait_for_names(&mut h, |names| names.iter().any(|name| name == "later.md"));
    assert!(
        h.browser.row_names().iter().any(|name| name == "note.md"),
        "expanded folder collapsed: {:?}",
        h.browser.row_names()
    );
}

#[test]
fn external_create_rename_and_delete_show_up_in_the_sidebar() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.md"), "a\n").unwrap();
    let mut h = Harness::new(dir.path());
    h.wait_until(|browser| browser.row_names() == ["a.md"]);

    fs::write(dir.path().join("b.md"), "b\n").unwrap();
    wait_for_names(&mut h, |names| names.iter().any(|name| name == "b.md"));

    fs::rename(dir.path().join("b.md"), dir.path().join("c.md")).unwrap();
    wait_for_names(&mut h, |names| {
        names.iter().any(|name| name == "c.md") && !names.iter().any(|name| name == "b.md")
    });

    fs::remove_file(dir.path().join("c.md")).unwrap();
    wait_for_names(&mut h, |names| !names.iter().any(|name| name == "c.md"));
}

#[test]
#[ignore]
fn bench_sidebar_10k_folder() {
    let dir = tempfile::tempdir().unwrap();
    for i in 0..10_000 {
        fs::write(dir.path().join(format!("file{i}.md")), "").unwrap();
    }
    let mut h = Harness::new(dir.path());
    h.wait_until(|browser| browser.row_count() == 10_000);
    let mut samples = Vec::new();
    for _ in 0..60 {
        let start = Instant::now();
        h.frame(vec![]);
        samples.push(start.elapsed().as_secs_f64() * 1000.0);
    }
    samples.sort_by(f64::total_cmp);
    let at = |q: f64| samples[((samples.len() - 1) as f64 * q) as usize];
    println!(
        "10k sidebar frame ms p50 {:.2} p95 {:.2} max {:.2}, painted {}",
        at(0.5),
        at(0.95),
        at(1.0),
        h.browser.painted()
    );
    assert!(at(0.95) < 16.0, "p95 {:.2} ms", at(0.95));
    assert!(h.browser.painted() < 40);
}

impl Harness {
    /// Press on `from`, move to `to` in steps, release there. Returns the
    /// outputs of every frame, so a drop on any of them is seen.
    fn drag(&mut self, from: Pos2, to: Pos2) -> Vec<BrowserOutput> {
        let button = |pos, pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        let mut outputs = vec![self.frame(vec![Event::PointerMoved(from), button(from, true)])];
        for i in 1..=10 {
            let pos = from + (to - from) * (i as f32 / 10.0);
            outputs.push(self.frame(vec![Event::PointerMoved(pos)]));
        }
        outputs.push(self.frame(vec![button(to, false)]));
        outputs.push(self.frame(vec![]));
        outputs
    }
}

fn dropped(outputs: Vec<BrowserOutput>) -> Option<(std::path::PathBuf, std::path::PathBuf)> {
    outputs.into_iter().find_map(|o| o.dropped)
}

#[test]
fn f2_and_delete_ask_about_the_selected_row() {
    let dir = tempfile::tempdir().unwrap();
    let b = dir.path().join("b.md");
    fs::write(&b, "b\n").unwrap();
    let mut h = Harness::new(dir.path());
    h.wait_until(|browser| browser.row_rect(&b).is_some());
    h.click(h.browser.row_rect(&b).unwrap().center());
    let output = h.press(Key::F2);
    assert_eq!(output.rename, Some(b.clone()));
    assert!(output.trash.is_none());
    let output = h.press(Key::Delete);
    assert_eq!(output.trash, Some(b));
}

#[test]
fn shift_delete_does_not_trash_and_a_rebind_wins_over_the_arrow_keys() {
    // consume_key treated Shift+Delete as Delete. Exact matching does not.
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a.md");
    let b = dir.path().join("b.md");
    fs::write(&a, "a\n").unwrap();
    fs::write(&b, "b\n").unwrap();
    let mut h = Harness::new(dir.path());
    h.wait_until(|browser| browser.row_rect(&b).is_some());
    h.click(h.browser.row_rect(&b).unwrap().center());
    let output = h.frame(vec![Event::Key {
        key: Key::Delete,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::SHIFT,
    }]);
    assert!(output.trash.is_none());

    // Rename bound to Up has to be taken before Up moves the selection.
    let mut keys = inkmark_view::keys::KeyMap::builtin();
    keys.set(
        inkmark_view::keys::Action::Rename,
        vec![inkmark_view::keys::Chord::parse("ArrowUp").unwrap()],
    );
    h.browser.set_keys(keys);
    let output = h.press(Key::ArrowUp);
    assert_eq!(output.rename, Some(b));
    let output = h.press(Key::F2);
    assert!(output.rename.is_none(), "F2 was given away");
}

#[test]
fn dragging_a_row_onto_a_folder_drops_it_there() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("sub");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("inner.md"), "").unwrap();
    let b = dir.path().join("b.md");
    fs::write(&b, "b\n").unwrap();
    let mut h = Harness::new(dir.path());
    h.wait_until(|browser| browser.row_rect(&b).is_some() && browser.row_rect(&sub).is_some());

    let (from, to) = (
        h.browser.row_rect(&b).unwrap(),
        h.browser.row_rect(&sub).unwrap(),
    );
    assert_eq!(
        dropped(h.drag(from.center(), to.center())),
        Some((b.clone(), sub.clone()))
    );

    // Onto itself, or onto a sibling in the folder it's already in: no drop.
    let from = h.browser.row_rect(&sub).unwrap();
    assert_eq!(
        dropped(h.drag(from.center(), from.center() + egui::vec2(30.0, 2.0))),
        None
    );
    let from = h.browser.row_rect(&b).unwrap();
    let to = h.browser.row_rect(&sub).unwrap();
    // Dragging b onto itself.
    assert_eq!(
        dropped(h.drag(from.center(), from.center() + egui::vec2(40.0, 0.0))),
        None
    );

    // A file inside `sub`, dropped on empty space below the rows: the root.
    h.click(to.center());
    let inner = sub.join("inner.md");
    h.wait_until(|browser| browser.row_rect(&inner).is_some());
    let from = h.browser.row_rect(&inner).unwrap();
    assert_eq!(
        dropped(h.drag(from.center(), pos2(from.center().x, 500.0))),
        Some((inner, dir.path().to_path_buf()))
    );
}

#[test]
fn the_context_menu_offers_rename_move_trash_and_new_file() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("sub");
    fs::create_dir(&sub).unwrap();
    let b = dir.path().join("b.md");
    fs::write(&b, "b\n").unwrap();
    let mut h = Harness::new(dir.path());
    h.wait_until(|browser| browser.row_rect(&b).is_some() && browser.row_rect(&sub).is_some());
    let right_click = |h: &mut Harness, pos: Pos2| {
        let button = |pressed| Event::PointerButton {
            pos,
            button: PointerButton::Secondary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        // Hover first, as a real pointer does after the last menu closed.
        h.frame(vec![Event::PointerMoved(pos)]);
        h.frame(vec![button(true)]);
        h.frame(vec![button(false)]);
        h.frame(vec![]);
    };
    let choose = |h: &mut Harness, row: &Path, item: &str| -> BrowserOutput {
        right_click(h, h.browser.row_rect(row).unwrap().center());
        let at = h.text_rect(item).unwrap_or_else(|| {
            let mut texts = Vec::new();
            fn all(shape: &egui::Shape, out: &mut Vec<String>) {
                match shape {
                    egui::Shape::Text(t) => out.push(t.galley.text().to_owned()),
                    egui::Shape::Vec(v) => v.iter().for_each(|s| all(s, out)),
                    _ => {}
                }
            }
            h.shapes.iter().for_each(|c| all(&c.shape, &mut texts));
            panic!("no {item:?} in the menu; drawn: {texts:?}")
        });
        h.click(at.center())
    };
    assert_eq!(choose(&mut h, &b, "Rename…").rename, Some(b.clone()));
    assert_eq!(choose(&mut h, &b, "Move to…").move_to, Some(b.clone()));
    assert_eq!(choose(&mut h, &b, "Move to Trash").trash, Some(b.clone()));
    let output = choose(&mut h, &sub, "New file here…");
    assert!(output.new_file);
    assert_eq!(h.browser.new_file_dir(), sub);
    let output = choose(&mut h, &b, "New folder here…");
    assert!(output.new_folder);
    assert_eq!(h.browser.new_file_dir(), dir.path());
}

#[test]
fn a_hidden_new_folder_stays_unselected() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.md"), "a\n").unwrap();
    let mut h = Harness::new(dir.path());
    h.wait_until(|browser| browser.row_names() == ["a.md"]);

    let hidden = dir.path().join(".drafts");
    fs::create_dir(&hidden).unwrap();
    h.browser.note_dir_created(&hidden);
    assert_eq!(h.browser.new_file_dir(), dir.path());

    let all = h.text_rect("All files").expect("All files");
    h.click(all.center());
    h.wait_until(|browser| browser.row_names().iter().any(|name| name == ".drafts"));
    assert_eq!(
        h.browser.new_file_dir(),
        dir.path(),
        "turning All files on selected the hidden folder"
    );
}

#[test]
fn a_visible_agent_dot_folder_is_revealed_and_selected_on_create() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.md"), "a\n").unwrap();
    let mut h = Harness::new(dir.path());
    h.wait_until(|browser| browser.row_names() == ["a.md"]);
    assert!(!h.browser.show_all());

    let codex = dir.path().join(".codex");
    fs::create_dir(&codex).unwrap();
    h.browser.note_dir_created(&codex);
    h.wait_until(|browser| browser.row_names() == [".codex", "a.md"]);
    assert_eq!(h.browser.new_file_dir(), codex);

    let hidden = dir.path().join(".drafts");
    fs::create_dir(&hidden).unwrap();
    h.browser.note_dir_created(&hidden);
    h.frame(vec![]);
    assert_eq!(h.browser.new_file_dir(), codex);
}

#[test]
fn the_open_file_shows_the_unsaved_mark() {
    let dir = tempfile::tempdir().unwrap();
    let note = dir.path().join("note.md");
    let other = dir.path().join("other.md");
    fs::write(&note, "a\n").unwrap();
    fs::write(&other, "b\n").unwrap();
    let mut h = Harness::new(dir.path());
    h.wait_until(|browser| browser.row_rect(&note).is_some() && browser.row_rect(&other).is_some());

    h.browser.set_current(Some(note.clone()));
    h.browser.set_dirty(&HashSet::new());
    h.frame(vec![]);
    assert!(h.text_rect("note.md").is_some());
    assert!(
        h.text_rect("●").is_none(),
        "a saved file was marked unsaved"
    );

    h.browser.set_dirty(&HashSet::from([note.clone()]));
    h.frame(vec![]);
    let name = h.text_rect("note.md").expect("file name");
    let mark = h.text_rect("●").expect("unsaved mark");
    assert!(
        mark.left() >= name.right() - 1.0,
        "the mark should sit beside the name"
    );
    assert!(
        (mark.center().y - name.center().y).abs() < 2.0,
        "the mark should share the file's row"
    );
    // The other file has no buffer, so it stays unmarked.
    let other_name = h.text_rect("other.md").expect("other file");
    assert!(
        (mark.center().y - name.center().y).abs() < (mark.center().y - other_name.center().y).abs(),
        "the mark belongs on the open file"
    );

    h.browser.set_dirty(&HashSet::new());
    h.frame(vec![]);
    assert!(h.text_rect("●").is_none(), "a saved file was still marked");

    // A dirty file that is not the one on screen is marked too.
    h.browser.set_dirty(&HashSet::from([other.clone()]));
    h.frame(vec![]);
    let mark = h.text_rect("●").expect("the other file is unsaved");
    let other_row = h.browser.row_rect(&other).expect("other row");
    let note_row = h.browser.row_rect(&note).expect("note row");
    assert!(
        other_row.contains(mark.center()),
        "the mark should sit on the dirty file"
    );
    assert!(
        !note_row.contains(mark.center()),
        "the clean open file should not be marked"
    );
    h.browser
        .set_dirty(&HashSet::from([note.clone(), other.clone()]));
    h.frame(vec![]);
    let marks = h.text_rects("●");
    assert!(
        marks.iter().any(|mark| note_row.contains(mark.center())),
        "the open dirty file should be marked"
    );
    assert!(
        marks.iter().any(|mark| other_row.contains(mark.center())),
        "the other dirty file should be marked"
    );
}

#[test]
fn a_long_name_keeps_the_unsaved_mark_in_the_row() {
    let dir = tempfile::tempdir().unwrap();
    let name = format!("{}.md", "n".repeat(200));
    let note = dir.path().join(&name);
    fs::write(&note, "a\n").unwrap();
    let mut h = Harness::new(dir.path());
    h.wait_until(|browser| browser.row_rect(&note).is_some());

    h.browser.set_current(Some(note.clone()));
    h.browser.set_dirty(&HashSet::from([note.clone()]));
    h.frame(vec![]);
    let row = h.browser.row_rect(&note).expect("row");
    let mark = h.text_rect("●").expect("unsaved mark");
    assert!(
        mark.right() <= row.right(),
        "mark {mark:?} extends past row {row:?}"
    );
    assert!(
        mark.center().y >= row.top() && mark.center().y <= row.bottom(),
        "mark {mark:?} is not on row {row:?}"
    );
}

/// The delay egui would wait before the next frame, after one idle frame.
fn idle_repaint_delay(h: &mut Harness) -> Duration {
    repaint_delay_after(h, vec![])
}

/// The delay egui would wait before the next frame, after a frame with
/// `events`.
fn repaint_delay_after(h: &mut Harness, events: Vec<Event>) -> Duration {
    h.time += 1.0 / 60.0;
    let input = RawInput {
        screen_rect: Some(SCREEN),
        time: Some(h.time),
        events,
        ..Default::default()
    };
    let browser = &mut h.browser;
    let mut out = h.ctx.run_ui(input, |ui| {
        browser.show(ui);
    });
    out.textures_delta.clear();
    out.viewport_output[&egui::ViewportId::ROOT].repaint_delay
}

#[test]
fn an_idle_sidebar_sets_no_repaint_timer() {
    let dir = tempfile::tempdir().unwrap();
    fs::create_dir(dir.path().join("sub")).unwrap();
    for name in ["a.md", "b.md", "sub/c.md"] {
        fs::write(dir.path().join(name), "").unwrap();
    }
    let mut h = Harness::new(dir.path());
    h.wait_until(|b| b.row_count() == 3);
    // Let any listing still in flight finish.
    for _ in 0..5 {
        h.frame(vec![]);
        std::thread::sleep(Duration::from_millis(10));
    }
    // The root is expanded and watched. Nothing has changed, so the sidebar
    // asks for no frame on a timer: the watch thread wakes the window when
    // something does (CRO-117).
    let delay = idle_repaint_delay(&mut h);
    assert!(
        delay >= Duration::from_secs(1),
        "idle repaint after {delay:?}"
    );
}

#[test]
fn an_external_change_wakes_the_window_without_a_timer() {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("a.md"), "").unwrap();
    let mut h = Harness::new(dir.path());
    h.wait_until(|b| b.row_count() == 1);
    for _ in 0..5 {
        h.frame(vec![]);
        std::thread::sleep(Duration::from_millis(10));
    }
    let woken = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = woken.clone();
    h.ctx.set_request_repaint_callback(move |_| {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    fs::write(dir.path().join("new.md"), "").unwrap();
    // No frames run here: only the watch thread can ask for one.
    let start = Instant::now();
    while !woken.load(std::sync::atomic::Ordering::SeqCst) {
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "the window was not woken for the new file"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    h.wait_until(|b| b.row_count() == 2);
}

/// Records whether egui was asked for a frame since the last reset.
fn repaint_flag(h: &Harness) -> std::sync::Arc<std::sync::atomic::AtomicBool> {
    let woken = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = woken.clone();
    h.ctx.set_request_repaint_callback(move |_| {
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    woken
}

#[test]
fn a_root_set_between_frames_asks_for_the_frame_that_lists_it() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("sub");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("a.md"), "").unwrap();
    let mut h = Harness::new(dir.path());
    h.wait_until(|b| b.row_count() == 1);
    for _ in 0..5 {
        h.frame(vec![]);
        std::thread::sleep(Duration::from_millis(10));
    }
    let woken = repaint_flag(&h);
    // As the app does when the Open Folder dialog returns: no input, no
    // frame running. Without a wake the listing would wait for the next
    // timed frame, a second away.
    h.browser.set_root(sub.clone());
    assert!(
        woken.load(std::sync::atomic::Ordering::SeqCst),
        "set_root asked for no frame"
    );
    h.wait_until(|b| b.row_names() == ["a.md"]);
}

#[test]
fn expanding_a_folder_lists_it_without_waiting_for_a_timer() {
    let dir = tempfile::tempdir().unwrap();
    let sub = dir.path().join("sub");
    fs::create_dir(&sub).unwrap();
    fs::write(sub.join("a.md"), "").unwrap();
    let mut h = Harness::new(dir.path());
    h.wait_until(|b| b.row_rect(&sub).is_some());
    for _ in 0..5 {
        h.frame(vec![]);
        std::thread::sleep(Duration::from_millis(10));
    }
    let c = h.browser.row_rect(&sub).unwrap().center();
    let button = |pressed| Event::PointerButton {
        pos: c,
        button: PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    };
    repaint_delay_after(&mut h, vec![Event::PointerMoved(c), button(true)]);
    // The release expands the folder after this frame's poll ran.
    let delay = repaint_delay_after(&mut h, vec![button(false)]);
    assert!(
        delay < Duration::from_millis(100),
        "next frame after {delay:?}"
    );
    // Each following frame comes promptly until the listing lands.
    let start = Instant::now();
    while !h.browser.row_names().contains(&"a.md".to_string()) {
        let delay = idle_repaint_delay(&mut h);
        if h.browser.row_names().contains(&"a.md".to_string()) {
            break;
        }
        assert!(
            delay < Duration::from_millis(100),
            "waited {delay:?} for the listing"
        );
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "the listing never landed"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}
