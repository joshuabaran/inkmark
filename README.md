# inkmark

[![CI](https://github.com/joshuabaran/inkmark/actions/workflows/ci.yml/badge.svg)](https://github.com/joshuabaran/inkmark/actions/workflows/ci.yml)

A fast, local Markdown editor for Linux and Wayland. Plain `.md` files on
disk are the only source of truth: no accounts, sync or plugins.

![inkmark in split view: the notes folder in the sidebar, Markdown on the left, the rendered document on the right, and the heading outline, in the Aetheria theme](docs/screenshots/split-aetheria.png)

- **Three views of one document**: split (raw Markdown left, rendered
  right), code only, or live only. Both panes are editable; one undo history.
- **Live editing as source patches**: typing in the rendered view edits the
  Markdown at that spot and nothing else. Syntax shows around the caret
  (the element you're in, block markers on your line) and hides elsewhere.
- **Fast on big files**: rope buffer, background parsing, virtualized panes;
  responsive on 5–10 MB documents.
- **GitHub Flavored Markdown & YAML frontmatter**: tables edited as a grid,
  task lists with clickable checkboxes, strikethrough, footnotes, bare URLs
  and emails linked automatically, and leading YAML frontmatter (`SKILL.md`,
  `.mdc`, notes) rendered as a compact key/value card in the live pane that
  reveals the raw YAML when the caret enters it. Parsed by
  [pulldown-cmark](https://github.com/pulldown-cmark/pulldown-cmark) and
  checked against every example in the CommonMark and GFM specs.
- **Syntax highlighting & code copy**: fenced code blocks in the live pane,
  editable plain-text tabs (`.json`, `.jsonc`, `.yaml`, `.yml`, `.toml`,
  `.mdx`), and read-only previewed text/source files are highlighted locally
  using the active Omarchy or built-in theme palette, with a one-click **Copy**
  button on fenced code blocks in the live pane.
- **HTML & PDF export, native print, and Copy as HTML**: export any Markdown
  note to a single self-contained HTML file (tables as `<table>`, math rendered
  to inline SVG, local images base64-inlined, print CSS, zero network requests)
  or a paginated PDF (`krilla` + `cosmic-text`) from the status bar **Export**
  menu (**Export HTML…**, **Export PDF…**, **Print…** / `Ctrl+P` through
  `xdg-desktop-portal`) or headlessly via `inkmark --export-html` /
  `inkmark --export-pdf`, or copy the inner HTML fragment to the clipboard with
  **Copy as HTML**.
- **Per-pane minimaps**, images (PNG, JPEG, GIF, WebP, BMP, SVG), recent files.
- **Your desktop's look**: on [Omarchy](https://omarchy.org) it uses the
  current theme's colors and follows `omarchy theme set` live. Elsewhere it
  picks dark or light to match the desktop, or you can set `[theme]` in
  `config.toml` to `dark`, `light`, one of six bundled palettes
  (`tokyo-night`, `catppuccin-mocha`, `catppuccin-latte`, `gruvbox-dark`,
  `nord`, `rose-pine`), or a custom `colors.toml` file. The document uses
  fontconfig (Omarchy's `omarchy font set` included) unless you choose your
  own. The sidebar, status bar, and dialogs use Hack, so the folder and
  unsaved marks render the same on every machine.
- **Folder sidebar, quick switcher, and command palette**: browse a
  directory of notes; open, create, rename and move them (drag and drop
  works), or move them to the trash. Search the folder, show or hide the
  outline, fuzzy-switch files and `#headings` with `Ctrl+Shift+K`, or run
  any command from the `Ctrl+Shift+P` command palette.
- **Links you can follow**: Ctrl+click a link to open another note, jump
  to a heading or footnote, or open a web page; Alt+Left goes back.

<table>
<tr>
<td><img src="docs/screenshots/live-forest-green.png" alt="Live view only, Forest Green theme"></td>
<td><img src="docs/screenshots/code-blackgold.png" alt="Code view only, Blackgold theme"></td>
</tr>
<tr>
<td align="center">Live view · Forest Green</td>
<td align="center">Code view · Blackgold</td>
</tr>
<tr>
<td><img src="docs/screenshots/long-document-space-monkey.png" alt="A long book in split view with the heading outline and both minimaps, Space Monkey theme"></td>
<td><img src="docs/screenshots/tabs-blackturq.png" alt="Three notes open in tabs, split view, Blackturq theme"></td>
</tr>
<tr>
<td align="center">A long book with the outline and minimaps · Space Monkey</td>
<td align="center">Tabs · Blackturq</td>
</tr>
<tr>
<td><img src="docs/screenshots/cheatsheet-solarized-osaka.png" alt="The Markdown syntax cheatsheet over a split view, Solarizedosaka theme"></td>
<td><img src="docs/screenshots/split-built-in-dark.png" alt="Split view in inkmark's built-in dark theme"></td>
</tr>
<tr>
<td align="center">Syntax cheatsheet · Solarizedosaka</td>
<td align="center">Built-in dark theme</td>
</tr>
</table>

Aetheria, Forest Green, Blackgold, Space Monkey, Blackturq, and
Solarizedosaka are Omarchy themes. inkmark follows whichever one is
active when `[theme]` is left on `auto`. Without Omarchy it uses its own
dark or light theme, shown last, or any bundled or custom palette chosen
under `[theme]` in `config.toml`.

See [PLAN.md](PLAN.md) for the design, measurements and roadmap.

## Install

### From a release

Each [release](https://github.com/joshuabaran/inkmark/releases) has a
Linux x86_64 build (glibc 2.39 or newer, so current Arch, Fedora, or Ubuntu
24.04 and later). Download the `.tar.gz` and its `.sha256`, then:

```sh
sha256sum -c inkmark-*.tar.gz.sha256
tar xzf inkmark-*.tar.gz && cd inkmark-*/
install -Dm755 inkmark ~/.local/bin/inkmark
install -Dm644 inkmark.desktop ~/.local/share/applications/inkmark.desktop
install -Dm644 inkmark.svg ~/.local/share/icons/hicolor/scalable/apps/inkmark.svg
```

### Arch Linux

```sh
git clone https://github.com/joshuabaran/inkmark.git
cd inkmark/pack
makepkg -si
```

The `inkmark-git` package builds the latest commit and installs the binary,
a desktop entry (registered for Markdown files) and an icon.

### Any Linux, with Cargo

```sh
cargo build --release
install -Dm755 target/release/inkmark ~/.local/bin/inkmark
install -Dm644 pack/inkmark.desktop ~/.local/share/applications/inkmark.desktop
install -Dm644 pack/inkmark.svg ~/.local/share/icons/hicolor/scalable/apps/inkmark.svg
```

Runtime dependencies: a Wayland compositor (X11 also works), a Vulkan driver,
and `xdg-desktop-portal` for the open, save and folder dialogs (without
it, open files by passing them on the command line). Install CJK and emoji
fonts (e.g. `noto-fonts-cjk`, `noto-fonts-emoji`) to see those characters.

For machines without working Vulkan, build with `--features glow` and run
with `INKMARK_RENDERER=glow` to use OpenGL.

## Use

```sh
inkmark --help                         # usage; inkmark --version prints the version
inkmark --list-keys                    # the key bindings below, as config.toml
inkmark --bug-report                   # print system info and session log for a bug report
inkmark --export-html note.md -o note.html  # export standalone HTML headlessly (- for stdin/stdout)
inkmark --export-pdf note.md -o note.pdf    # export PDF headlessly (- for stdin/stdout)
inkmark notes.md                       # browses that file's folder; a missing path is a new file there
inkmark a.md b.md cfg.json             # opens all files as pinned tabs in order, browsing a.md's folder
inkmark ~/notes a.md b.md              # browses ~/notes and opens a.md and b.md
inkmark ~/notes                        # browses the folder, with nothing open
inkmark                                # browses the current directory and shows recent files
```

| Keys | Action |
|---|---|
| Ctrl+E | Cycle split, code, and live (`cycle_mode`) |
| Ctrl+1 | Focus the code pane (switching to it when only live shows) (`focus_code`) |
| Ctrl+2 | Focus the live pane (switching to it when only code shows) (`focus_live`) |
| Ctrl+M | Toggle the focused pane's minimap (`toggle_minimap`) |
| Ctrl+O | Open a file (`open_file`) |
| Ctrl+S | Save (`save`) |
| Ctrl+Shift+S | Save as (`save_as`) |
| Ctrl+Shift+O | Open a folder in the sidebar (`open_folder`) |
| Ctrl+Shift+E | Show or hide the sidebar (`toggle_sidebar`) |
| Ctrl+N | New Markdown file in the selected folder, or the open folder (`new_file`) |
| Ctrl+R | Recent files (`recent_files`) |
| Alt+Left | Back to where you followed the last link from (`back`) |
| Alt+Right | Forward again (`forward`) |
| F2 | Rename the selected file or folder (`rename`) |
| Delete | Move the selected file or folder to the trash (`move_to_trash`) |
| Ctrl+Z | Undo (`undo`) |
| Ctrl+Shift+Z, Ctrl+Y | Redo (`redo`) |
| Ctrl+B | Toggle bold (`bold`) |
| Ctrl+I | Toggle italic (`italic`) |
| Ctrl+Backtick | Toggle code (`code`) |
| Ctrl+Shift+X | Toggle strikethrough (`strikethrough`) |
| Ctrl+K | Insert a link (`link`) |
| Ctrl+Enter | Toggle the line's task checkbox (`toggle_task`) |
| Ctrl+Alt+0 | Turn the line into a paragraph (`heading_0`) |
| Ctrl+Alt+1 | Set heading level 1 (`heading_1`) |
| Ctrl+Alt+2 | Set heading level 2 (`heading_2`) |
| Ctrl+Alt+3 | Set heading level 3 (`heading_3`) |
| Ctrl+Alt+4 | Set heading level 4 (`heading_4`) |
| Ctrl+Alt+5 | Set heading level 5 (`heading_5`) |
| Ctrl+Alt+6 | Set heading level 6 (`heading_6`) |
| Ctrl+A | Select all (`select_all`) |
| Ctrl+Left | Move to the previous word (`word_left`) |
| Ctrl+Right | Move to the next word (`word_right`) |
| Ctrl+Backspace | Delete the previous word (`delete_word_left`) |
| Ctrl+Delete | Delete the next word (`delete_word_right`) |
| Ctrl+Home | Move to the start of the document (`document_start`) |
| Ctrl+End | Move to the end of the document (`document_end`) |
| Ctrl+Alt+Up | Insert a table row above (`insert_row_above`) |
| Ctrl+Alt+Down | Insert a table row below (`insert_row_below`) |
| Ctrl+Alt+Left | Insert a table column to the left (`insert_column_left`) |
| Ctrl+Alt+Right | Insert a table column to the right (`insert_column_right`) |
| Ctrl+Alt+Backspace | Delete the table row (`delete_row`) |
| Ctrl+Alt+Shift+Backspace | Delete the table column (`delete_column`) |
| Alt+Shift+Up | Move the table row up (`move_row_up`) |
| Alt+Shift+Down | Move the table row down (`move_row_down`) |
| Alt+Shift+Left | Move the table column left (`move_column_left`) |
| Alt+Shift+Right | Move the table column right (`move_column_right`) |
| Ctrl+Alt+F | Line up the table's pipes (`format_table`) |
| Ctrl+Alt+T | Insert a 3×3 table (`insert_table`) |
| Ctrl+F | Find in this file (`find`) |
| Ctrl+H | Replace in this file (`replace`) |
| F3 | Find the next match (`find_next`) |
| Shift+F3 | Find the previous match (`find_previous`) |
| Ctrl+G | Go to line (`go_to_line`) |
| Ctrl+D | Select word (`select_word`) |
| Ctrl+Alt+P | Select paragraph (`select_paragraph`) |
| Ctrl+Shift+Backslash | Jump to the matching fence or brackets (`match_bracket`) |
| Ctrl+Shift+F | Search the open folder (`search_folder`) |
| Ctrl+Enter | Open the selected folder-search result in a pinned tab (`pin_search_result`) |
| Ctrl+Shift+B | Show or hide the outline (`toggle_outline`) |
| Ctrl+Shift+N | New folder in the selected folder, or the open folder (`new_folder`) |
| Ctrl+/, F1 | Show or hide the key bindings (`show_keys`) |
| Ctrl+W | Close the tab (`close_tab`) |
| Ctrl+Tab | Switch to the next most recently used tab (`tab_next`) |
| Ctrl+Shift+Tab | Switch to the previous most recently used tab (`tab_previous`) |
| Ctrl+PageUp | Switch to the tab on the left (`tab_left`) |
| Ctrl+PageDown | Switch to the tab on the right (`tab_right`) |
| Alt+1 | Switch to tab 1 (`tab_1`) |
| Alt+2 | Switch to tab 2 (`tab_2`) |
| Alt+3 | Switch to tab 3 (`tab_3`) |
| Alt+4 | Switch to tab 4 (`tab_4`) |
| Alt+5 | Switch to tab 5 (`tab_5`) |
| Alt+6 | Switch to tab 6 (`tab_6`) |
| Alt+7 | Switch to tab 7 (`tab_7`) |
| Alt+8 | Switch to tab 8 (`tab_8`) |
| Alt+9 | Switch to tab 9 (`tab_9`) |
| Ctrl+Shift+T | Reopen the closed tab (`reopen_tab`) |
| Ctrl+Shift+/ | Show or hide the Markdown syntax cheatsheet (`show_syntax`) |
| Ctrl+, | Open config.toml (`open_config`) |
| — | Export as standalone HTML (`export_html`) |
| — | Copy as HTML (`copy_html`) |
| — | Export as PDF (`export_pdf`) |
| Ctrl+=, Ctrl++, Ctrl+Shift+= | Zoom in (`zoom_in`) |
| Ctrl+- | Zoom out (`zoom_out`) |
| Ctrl+0 | Reset zoom to 100% (`zoom_reset`) |
| Ctrl+Shift+P | Open the command palette (`command_palette`) |
| Ctrl+Shift+K | Quick switcher (files and headings) (`quick_switcher`) |
| Ctrl+P | Print (`print`) |

Ctrl+Shift+/ opens this list of Markdown syntax. Each row shows the source in the code font and the same text rendered as in the live pane. Escape closes it, and clicking a row inserts that snippet at the caret.

Ctrl+Shift+P opens the command palette (`>` mode), listing every available
command with its current configured shortcut—including unbound actions such
as **Export as standalone HTML**, **Export as PDF**, and **Copy as HTML**.
Ctrl+Shift+K opens the quick switcher for fuzzy-switching open tabs and
files in the open folder (following the sidebar's **All files** visibility
filter). Inside the palette, prefix the query with `>` for commands, `#`
for fuzzy `#headings` in the active Markdown document (recording your
previous position for Alt+Left), or clear the prefix for files. Escape
closes the palette and returns focus to the active pane.

Arrows, Home, End, Page Up, Page Down, Backspace, Enter and Tab edit as
usual, and holding Shift extends a selection. Those keys are not in the
table, so they can't be rebound; the Ctrl and Alt chords of them can, and
are listed above. Delete in a pane deletes a character. In the sidebar it
moves the selected file or folder to the trash, which is the binding in
the table. Ctrl+click follows a link (a note, `#heading`, footnote, or web
page). Ctrl+scroll zooms in or out on Linux and Wayland, and touchpad
pinch also zooms on macOS. These gestures are not key bindings. In the live pane, Enter continues a
list item or quote and leaves an empty one; Shift+Enter inserts a hard
line break. In a table, Tab and Shift+Tab move to the next and previous
cell, and Enter moves to the cell below, adding a row on the last. Outside
a table, a table chord keeps its ordinary meaning, so Alt+Shift+Left still
extends the selection.

Ctrl+F finds in this file and Ctrl+H replaces. A selection on one line
becomes the query. The search ignores case until Match case is on, and it
is plain text until Regex is on. Replace all is one undo step. Escape
closes the bar. Ctrl+G asks for a line number and puts the caret there.
An empty, zero, or non-numeric entry stays put, and a line past the end
lands on the last line.

In the live pane, click a task's checkbox to tick it. Right-click a table cell for the
row, column and alignment commands. Leaving an edited table keeps its spacing
as written unless `format_tables_on_leave = true` is set under `[editor]`;
**Format table** (`Ctrl+Alt+F` or the right-click menu) always pads the table on demand.
`$...$` and `$$...$$` are drawn as formulas there. The source stays as
written, and a caret in the formula shows those bytes.

In the code pane, a heading with anything under it shows ▾ in the left
margin. Click it to hide the body through the next heading of the same or
higher level; the heading line stays, and ▸ shows the body again. The
live pane still draws that text. A jump into the hidden lines opens the
fold.

The sidebar sits to the left of the panes. Its buttons are ↑ up to the
parent folder, ↗ to open a folder, ↻ to re-read the folders that are
expanded, + for a new note, ⊞ for a new folder, and ∗ to search. Each one
has a tooltip. **All files** stays words. Without it, the sidebar shows Markdown files
(`.md`, `.markdown`, `.mdown`, `.mkd`, `.mdc`), regular folders, and agent
config folders (`.agent`, `.agents`, `.claude`, `.codex`, `.cursor`,
`.gemini`, `.github`, `.grok`, `.opencode`, `.windsurf`), while hiding other
dot-entries such as `.git`. Checking it lists all dot-files, dot-folders,
and non-Markdown files. Structured text and config files
(`.json`, `.jsonc`, `.yaml`, `.yml`, `.toml`, `.mdx`) open in an editable
single-pane code tab with Save, Save As, Replace, `[editor] reload`, and crash
recovery, without changing your Markdown split/live mode. Any other non-binary
UTF-8 text or source file (up to 64 MiB, rejecting NUL bytes and invalid UTF-8)
opens in a syntax-highlighted read-only code tab where editing, Save, Save As,
and Replace are disabled and opening a missing path reports an error instead of
creating a new file. Known binary formats (images, archives, executables, PDFs,
media, fonts, databases) are shown and not opened as text. While a file open in a tab has
unsaved edits, its row shows ●, the same mark as the status bar. A file
changed on disk shows ↻, and a missing file shows ✕. Arrow keys move through
the tree, Left and Right collapse and expand a folder, and Enter opens a
Markdown or previewable text file. Ctrl+Shift+F searches this folder, and so does ∗. A file
name is listed first, and a match inside a file follows; opening either
one opens that note. Ctrl+Enter opens the selected result in a pinned
tab, and a middle click on the row does the same. A name without a
Markdown extension gets `.md`. A
new folder keeps the name you type. A blank name, a slash, a backslash,
`.`, or `..` is refused. Right-click an entry to rename it,
move it (or drag it onto a folder), move it to the trash, or create a
file or a folder next to it. Nothing is ever overwritten: a name that's
taken is refused. If a file open in a tab is renamed or moved, that tab stays open
with its unsaved edits. Trashing it keeps the text and marks the tab missing. The sidebar's width, and whether it is showing,
are remembered under `$XDG_STATE_HOME/inkmark`, with the editor layout:
which of the code and live panes are open, each pane's minimap, the split
between them, the outline's width, whether the outline is showing, and the
zoom level.
« and » at the edges of the status bar show or hide the sidebar and the
outline. Drag the lines between the sidebar, the panes, and the outline
to set those widths. Ctrl+/ or F1 lists the keys in effect.

### Settings

inkmark reads `~/.config/inkmark/config.toml` (or `$XDG_CONFIG_HOME/inkmark`)
and applies changes to it while running. Press **Ctrl+,** (`open_config`) to
open `config.toml` in an editable tab; if the file does not exist yet, inkmark
creates it with a commented template, and saving applies your changes
immediately:

```toml
[theme]
name = "auto"                  # "auto", "dark", "light", or a bundled palette:
                               # "tokyo-night", "catppuccin-mocha", "catppuccin-latte",
                               # "gruvbox-dark", "nord", "rose-pine"
# path = "/path/to/colors.toml" # custom Omarchy-format palette file (overrides name)

[font]
code = "JetBrains Mono"   # code pane and code spans; default: the system monospace font
text = "Inter"            # live pane; default: the system sans-serif font
                          # neither changes the sidebar or the other chrome
code_size = 14            # points
text_size = 16

[editor]
autosave = false               # save dirty files 1.5 s after typing stops (off by default)
format_tables_on_leave = false # re-pad an edited table in the live pane when the caret leaves it
reload = "auto"                # "auto" reloads clean tabs on disk change; "ask" shows a banner

[keys]
bold = "Ctrl+Shift+L"     # one chord, or a list of them
italic = []               # an empty list unbinds; anything left out keeps its default
```

`inkmark --list-keys` prints every binding as it stands, ready to paste
into that table. A name inkmark doesn't know, a chord it can't read, a
typing key with no Ctrl, Alt, or Super (it would also insert the
character), or two actions on one chord is reported, and that one keeps
its default; the rest of the file still applies. Super, Ctrl+Alt+Delete,
and Alt+Tab (with or without Shift or Ctrl) belong to the desktop: binding
one is kept, and the error banner says the desktop will take it.

Theme precedence is `INKMARK_THEME`, then `[theme]` in `config.toml`,
then Omarchy's current theme, then the desktop's light or dark setting.
Saving `config.toml` applies `[theme]` changes immediately without
restarting. Under `[theme]`, `name` accepts `"auto"`, `"dark"`, `"light"`,
or any of the six bundled palettes (`"tokyo-night"`, `"catppuccin-mocha"`,
`"catppuccin-latte"`, `"gruvbox-dark"`, `"nord"`, `"rose-pine"`).
Setting `path` loads a custom Omarchy-style `colors.toml` file (expanding
`~/` and resolving relative paths from `config.toml`'s directory) and
overrides `name`. Setting `INKMARK_THEME` accepts a `colors.toml` path,
`dark`, `light`, or any bundled theme name.

Ctrl+click follows a link in either pane. Links to other Markdown files
open in a tab beside this one, resolved relative to the open file. Links to non-binary UTF-8 text and source files (up to 64 MiB) open in a
syntax-highlighted code tab inside inkmark (editable for `.json`, `.jsonc`,
`.yaml`, `.yml`, `.toml`, and `.mdx`; read-only for other text and source
files); `.txt`, `.log`, `.csv`, and `.tsv` links that are not UTF-8, contain
NUL bytes, or exceed 64 MiB fall back to your default app if not executable.
`#heading` jumps by GitHub's anchor rules, and a footnote reference jumps
to its note. `http`, `https`, and `mailto` links open in your default app,
and so do links to images, PDFs, audio, video, and office documents.
Known binary formats outside that safe-document list, or any external document
marked executable, aren't opened, and the status bar says why.

inkmark keeps your line endings (LF/CRLF) and byte-order mark, saves
atomically, and never overwrites changes made by other programs on save
without asking. Autosave is off by default; set `[editor] autosave = true`
to save dirty files 1.5 seconds after typing stops, pausing when a file
changes or disappears on disk. Both the code and live panes mark added,
modified, and deleted lines in the left gutter against the document's
baseline from its last open or save; saving resets the baseline, while
reloading keeps it so external edits remain visible across reloads. When another program edits an existing file on disk, a
clean open Markdown or editable plain-text tab reloads silently (up to 4 MiB), keeping its
caret and scroll line; larger changes, unsaved edits, a previously
deleted file, or `[editor] reload = "ask"` show a **Reload** / **Keep
mine** banner instead (background tabs are marked ↻ and show the banner
when selected). If an open file is deleted, your text stays and saving
recreates it.
Opening another file keeps the unsaved tab and shows the new file beside
it. Closing one dirty tab asks Save, Discard, or Cancel for that tab.
Closing the window with several unsaved tabs asks once, names each file,
and offers Save all, Discard all, or Cancel. Closing the last tab leaves
the window open, with recent files in the empty pane. Starting with no
file reopens those tabs, which one was active, and each caret and scroll
position. Unsaved edits are copied to `$XDG_STATE_HOME/inkmark/recovery/`
a few seconds after the last edit without touching your file; on restart,
if a swap differs from disk, a banner offers to restore it or keep the
file on disk (untitled drafts offer **Keep** or **Discard**), and saving
or discarding deletes the swap. Files named on the command line open beside them in order, with the first
file active. Ctrl+Shift+T reopens the tab closed most
recently. An open read-only tab also reloads silently on external changes
up to 4 MiB (including after the file is deleted and recreated) and keeps
its caret and scroll line; larger changes prompt to reload. A missing
file keeps its text and is marked ✕. Saving a tab as a path another tab
already has open is refused.

## Develop

```sh
cargo test --workspace                                  # unit, spec, fuzz tests
scripts/bench.sh [quick|full]                           # benchmarks → target/bench/<sha>.md
scripts/measure.sh [big.md]                             # app window: startup, typing, scroll, idle
FUZZ_ITERS=5000 cargo test --release -p inkmark-view --test live_edit fuzzed
```

`scripts/bench.sh` generates its fixtures in `target/fixtures` from a fixed
seed, runs the criterion micro benches (`cargo bench -p inkmark-buffer`,
`-p inkmark-parse`, `-p inkmark-text`) and the frame benches
(`cargo bench -p inkmark-view --bench frames -- <filter>`), and writes a
JSON and Markdown report. `full` adds the older `#[ignore]`d bench tests
and the real-window numbers from `scripts/measure.sh`.
`--compare docs/perf/baseline-<sha>.json` flags medians more than 15%
slower and any p95 over the 16 ms budget. The findings and the baseline
are in [docs/perf](docs/perf/FINDINGS.md).

CI (`.github/workflows/ci.yml`) runs formatting, clippy (also with the
`glow` renderer), rustdoc, the tests, the quick benches as a smoke test,
a release build, and coverage with
[cargo-llvm-cov](https://github.com/taiki-e/cargo-llvm-cov). The coverage
summary is on each run's page, with the HTML report and `lcov.info` as an
artifact. Locally:

```sh
cargo install cargo-llvm-cov && rustup component add llvm-tools-preview
cargo llvm-cov --workspace --open
```

The workspace is split into `inkmark-buffer` (rope, edits, undo, file I/O),
`inkmark-parse` (parser seam, block tree, source map), `inkmark-text`
(cosmic-text layout and glyph atlas), `inkmark-view` (code and live panes,
and the folder sidebar), `inkmark-files` (folder tree, listing and
watching), `inkmark-minimap`, `inkmark-bench` (benchmark fixtures and reports), and
the `inkmark` app. Large test documents are generated, not committed;
`scripts/measure.sh` also takes any big `.md` file.

See [CONTRIBUTING.md](CONTRIBUTING.md) for setup, local checks, and pull
request guidelines. Include the output of `inkmark --bug-report` when
filing a bug, and redact any private file names or paths before posting.
Report security issues privately as described in [SECURITY.md](SECURITY.md).

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or
[MIT](LICENSE-MIT), at your option. The CommonMark and GFM spec examples
in `fixtures/` are CC-BY-SA 4.0 (see the README in each folder).
