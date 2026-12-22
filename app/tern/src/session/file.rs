//! File blocks: panes showing a file beside the terminals.
//!
//! The session keeps each file block's [`FileBlock`]: which file
//! ([`FileRef`]: host and path), its kind and mode, whether it is a preview
//! (replaced by the next preview open) or dirty, where its view stood, and
//! the files it showed before (its back and forward history). The text
//! itself lives with the window ([`crate::view::file`]) and the file hub
//! of the host that owns the file ([`crate::files`]); the published
//! structure carries only the path and the view ([`SavedFile`]), which
//! restores the block after a restart and in every attached window.
//!
//! [`Session::open_file`] is the one open policy every entry point goes
//! through ([`Where`]): a file already shown is focused, not opened twice;
//! a tab reuses its preview block, then its most recently focused clean
//! file block, before it splits, so browsing doesn't fill a tab with
//! splits; a dirty block is never replaced.
//!
//! A **note** ([`Session::new_note`]) is a file block on `note:<id>`
//! ([`FileRef::note`]): Markdown the user never names, which the host's
//! hub keeps in its state directory and saves by itself. It opens
//! rendered, is never taken over by another open, and is called by its
//! first heading or line ([`note_title`]).

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use stencil_code::{Kind, Mode};
use stencil_encoding::hex;
use stencil_filetype::{Class, FileType};

use super::{
	Body, Pane, Session, Tab,
	hosts::{self, HostId},
};
#[cfg(native)]
use crate::view::services::Capability;
use crate::{
	files::wire::{NOTE_PREFIX, note_id},
	layout::{Axis, Dir, Placement},
};

/// A file on a host: identity is (host, canonical path), canonicalized by
/// the host's file hub.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FileRef {
	/// The machine the file is on.
	pub host: HostId,
	/// Its path there (absolute).
	pub path: PathBuf,
}

impl FileRef {
	/// `path` on this machine.
	pub fn local(path: impl Into<PathBuf>) -> Self {
		Self { host: hosts::LOCAL, path: path.into() }
	}

	/// The file's name (the path itself when it has none): a Windows
	/// host's by Windows' rules on any machine.
	pub fn name(&self) -> &str {
		if let Some((_, name)) = self.path.to_str().and_then(crate::pathlink::windows_split) {
			return name;
		}
		self
			.path
			.file_name()
			.and_then(|n| n.to_str())
			.or_else(|| self.path.to_str())
			.unwrap_or_default()
	}

	/// The directory holding the file (none for a note): a Windows host's
	/// by Windows' rules on any machine, where [`Path::parent`] on a Mac
	/// finds none in `E:\x\y.rs` and the Files pane would follow nothing.
	pub fn dir(&self) -> PathBuf {
		if let Some((dir, _)) = self.path.to_str().and_then(crate::pathlink::windows_split) {
			return PathBuf::from(dir);
		}
		self
			.path
			.parent()
			.map_or_else(|| self.path.clone(), Path::to_path_buf)
	}

	/// Note `id` on `host`: `note:<id>`.
	pub fn note(host: HostId, id: &str) -> Self {
		Self { host, path: PathBuf::from(format!("{NOTE_PREFIX}{id}")) }
	}

	/// Whether it names a note rather than a file.
	pub fn is_note(&self) -> bool {
		self.path.to_str().is_some_and(|p| note_id(p).is_some())
	}
}

/// Whether `n` is zero (serde: left out).
#[expect(clippy::trivially_copy_pass_by_ref, reason = "serde passes a reference")]
const fn is_zero(n: &u32) -> bool {
	*n == 0
}

/// Whether `y` is zero (serde: left out).
#[expect(clippy::trivially_copy_pass_by_ref, reason = "serde passes a reference")]
fn is_origin(y: &f32) -> bool {
	*y == 0.0
}

/// What a note is called before it has a first line.
pub const UNTITLED_NOTE: &str = "Untitled note";

/// Longest note title (characters).
const TITLE_MAX: usize = 80;

/// How many non-empty lines a note's title looks through for a heading.
const TITLE_LINES: usize = 64;

/// A note's title from its lines.
///
/// Its first ATX heading among the first
/// few non-empty lines, else its first non-empty line, with the Markdown
/// markers (heading, list, quote and task markers, emphasis, code, links)
/// taken out; `None` for a note without words.
pub fn note_title(lines: impl IntoIterator<Item = impl AsRef<str>>) -> Option<String> {
	let mut first: Option<String> = None;
	let mut seen = 0;
	for line in lines {
		let line = line.as_ref();
		if line.trim().is_empty() {
			continue;
		}
		seen += 1;
		if seen > TITLE_LINES {
			break;
		}
		let trimmed = line.trim_start();
		let heading = trimmed
			.strip_prefix('#')
			.map(|rest| rest.trim_start_matches('#'))
			.filter(|rest| rest.is_empty() || rest.starts_with([' ', '\t']));
		if let Some(text) = heading.map(plain).filter(|t| !t.is_empty()) {
			return Some(text);
		}
		if first.is_none() {
			first = Some(plain(strip_block_marker(trimmed))).filter(|t| !t.is_empty());
		}
	}
	first
}

/// `line` without a leading list, quote or task marker.
fn strip_block_marker(mut line: &str) -> &str {
	loop {
		let before = line;
		line = line.trim_start();
		if let Some(rest) = line.strip_prefix('>') {
			line = rest;
		} else if let Some(rest) = ["- ", "* ", "+ "].iter().find_map(|m| line.strip_prefix(m)) {
			line = rest;
		} else if let Some(dot) = line.find(['.', ')']).filter(|&i| i > 0 && i <= 9)
			&& line[..dot].bytes().all(|b| b.is_ascii_digit())
			&& line[dot + 1..].starts_with(' ')
		{
			line = &line[dot + 1..];
		} else if let Some(rest) = ["[ ] ", "[x] ", "[X] "]
			.iter()
			.find_map(|m| line.strip_prefix(m))
		{
			line = rest;
		}
		if line == before {
			return line;
		}
	}
}

/// `text` as words: inline Markdown markers dropped (`*`, `_`, `` ` ``,
/// `~~`), links and images as their text, closing heading hashes and
/// surrounding space trimmed, at most [`TITLE_MAX`] characters.
fn plain(text: &str) -> String {
	let mut out = String::with_capacity(text.len().min(TITLE_MAX * 4));
	let mut chars = text.chars().peekable();
	let mut in_url = false;
	while let Some(c) = chars.next() {
		match c {
			'*' | '_' | '`' | '~' | '[' => {},
			'!' if chars.peek() == Some(&'[') => {},
			']' if chars.peek() == Some(&'(') => {
				chars.next();
				in_url = true;
			},
			']' => {},
			')' if in_url => in_url = false,
			_ if in_url => {},
			c => out.push(c),
		}
	}
	let trimmed = out.trim().trim_end_matches('#').trim_end();
	let words: String = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
	match words.char_indices().nth(TITLE_MAX) {
		Some((at, _)) => format!("{}…", words[..at].trim_end()),
		None => words,
	}
}

/// Which block shows a file [`Session::open_file`] opens.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Where {
	/// The block already showing it, else the tab's preview block, else
	/// its most recently focused clean file block, else a split beside the
	/// focused pane; it takes focus. A file open in another tab is revealed
	/// there.
	Default,
	/// As [`Where::Default`] within the tab, but focus stays with the
	/// caller and the block used becomes the tab's preview block.
	Preview,
	/// A new pane where the focused pane's tab has room for it (automatic
	/// placement, `Node::placement`).
	Beside,
	/// A new split below the focused pane.
	Below,
	/// A new floating pane over the focused pane's leaf, without changing
	/// its split tree. Requires an existing tab.
	Pip,
	/// A new split on side `dir` of pane `id` (the leaf a `PiP` floats
	/// over), in that pane's tab: a file dropped on a pane's edge.
	Split(u64, Dir),
	/// A new tab.
	Tab,
	/// Block `id` shows it (when it is clean or a preview; a dirty block is
	/// split instead).
	Replace(u64),
	/// A new block in pane `id`'s place, `id` parked (its program keeps
	/// running) until the new block closes, when it goes back into that
	/// slot ([`Session::open_over`]).
	Over(u64),
	/// Shown over the active tab for a look, in no split
	/// ([`Session::open_glimpse`]): it replaces the tab's glimpse (a clean
	/// file glimpse shows the file instead) and focus stays with the
	/// caller. Without a tab, a tab of its own.
	Glimpse,
}

/// Where a block placed without taking focus goes ([`Focus::Keep`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Slot {
	/// Beside a pane, where automatic placement says.
	Beside,
	/// Below a pane.
	Below,
	/// A tab of its own.
	Tab,
}

impl Where {
	/// The slot a block that takes no focus can have. `None` for the
	/// placements that are a gesture on a pane ([`Where::Pip`],
	/// [`Where::Split`], [`Where::Replace`], [`Where::Over`]) and for
	/// [`Where::Glimpse`], which is not a slot of a tab's layout.
	pub(super) const fn slot(self) -> Option<Slot> {
		match self {
			Self::Default | Self::Preview | Self::Beside => Some(Slot::Beside),
			Self::Below => Some(Slot::Below),
			Self::Tab => Some(Slot::Tab),
			Self::Pip | Self::Split(..) | Self::Replace(_) | Self::Over(_) | Self::Glimpse => None,
		}
	}

	/// Whether a block can open here without taking the focus
	/// ([`Focus::Keep`]).
	pub const fn keeps_focus(self) -> bool {
		matches!(self, Self::Glimpse) || self.slot().is_some()
	}
}

/// What an open does with the keyboard and the tab shown.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Focus {
	/// The block takes the focus: its tab and session show, and the pane it
	/// was asked beside is focused first.
	Take,
	/// Nothing takes the focus and nothing else shows. The block is placed
	/// in the tab of pane `near` (else of the pane focused in the tab shown)
	/// and is left unfocused there. A file already open is not revealed. A
	/// summoned pane, a tab's focused block, the focus order, the input
	/// broadcast, and the tab and session shown all stay as they are.
	/// A [`Where::Glimpse`] shows over the tab shown when the block goes
	/// there, else it gets a tab of its own. Opening fails for the other
	/// [`Where`]s without a [`Where::slot`], for a file whose host has no
	/// session to place it in, and for a plugin route that answers with a URL
	/// (following one takes the focus).
	Keep(Option<u64>),
}

/// What to open, where, and where to put the caret.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Open {
	/// The file.
	pub file: FileRef,
	/// The line to show (1-based).
	pub line: Option<u32>,
	/// The column on that line (1-based, in characters).
	pub col:  Option<u32>,
	/// Which block shows it.
	pub how:  Where,
}

impl Open {
	/// `file` in the default place, with no caret target.
	pub const fn new(file: FileRef, how: Where) -> Self {
		Self { file, line: None, col: None, how }
	}
}

/// The place a block that takes no focus goes in: beside pane `near` of
/// `space`'s tabs, or in a tab of `space` alone when it has none.
#[derive(Clone, Copy, Debug)]
pub(super) struct Anchor {
	near:  Option<u64>,
	space: u64,
}

/// Where a file block's view stood.
///
/// Persisted, restored when the block
/// shows its text again: a reopen, a restart, a note's Undo. Positions
/// are lines and character columns, so they survive the file changing
/// elsewhere better than byte offsets.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ViewState {
	/// Caret line (0-based).
	pub line:    u32,
	/// Caret column (0-based, characters).
	pub col:     u32,
	/// The selection's other end (line, column) when it is not a caret.
	pub sel:     Option<(u32, u32)>,
	/// The scroll anchor's line (0-based): the caret when it was on
	/// screen, else the first line or block on screen.
	pub top:     u32,
	/// The scroll anchor's column (characters).
	pub top_col: u32,
	/// The scroll anchor's distance below the viewport's top, px.
	pub dy:      f32,
	/// Image zoom (`None`: fit).
	pub zoom:    Option<f32>,
}

/// A file block's state in the session.
#[derive(Clone, Debug, PartialEq)]
pub struct FileBlock {
	/// The file shown.
	pub file:       FileRef,
	/// What it is: its name's guess until its document settles it from the
	/// content ([`Session::set_file_kind`]).
	pub kind:       Kind,
	/// How it is shown.
	pub mode:       Mode,
	/// The text differs from the file on disk.
	pub dirty:      bool,
	/// A preview: the next preview open replaces it; an edit pins it.
	pub preview:    bool,
	/// Its unsaved text was restored after a quit (hot exit).
	pub restored:   bool,
	/// Where the view stood.
	pub view:       ViewState,
	/// [`Self::view`] is a place to go back to: the block was restored
	/// (a restart, another window's structure), reopened (a note's Undo) or
	/// recorded where its view stood. Without one, a new look at the file
	/// starts at its first git change ([`Start`]).
	pub saved_view: bool,
	/// A caret target the view applies once (line and column, 0-based).
	pub goto:       Option<(u32, u32)>,
	/// A 3D scene's viewpoint, by name, the view binds once (an `Anchor`
	/// to `world.wrl#Entry` opened the file).
	pub viewpoint:  Option<String>,
	/// A Markdown heading, by a link's fragment, the view scrolls to once
	/// its text arrives (a `guide.md#setup` link opened the file).
	pub heading:    Option<String>,
	/// Files it showed before, oldest first (toolbar ‹).
	pub back:       Vec<FileRef>,
	/// Files it went back from, nearest first (toolbar ›).
	pub forward:    Vec<FileRef>,
	/// When it last had focus ([`Session::note_file_focus`]'s clock).
	pub focused_at: u64,
	/// Bumped whenever it starts showing another file, so views reload.
	pub epoch:      u64,
	/// A note's title ([`note_title`]; `None`: no words yet).
	pub title:      Option<String>,
}

/// Where a file block's view starts once its text is in
/// ([`FileBlock::start`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Start {
	/// On a caret target (an opened `FILE:LINE:COL`, a link): line and
	/// column, 0-based.
	Goto(u32, u32),
	/// Where it stood ([`FileBlock::view`]).
	Saved,
	/// On the file's first change against git once the diff lands (scrolled
	/// to it, the caret on its first line), unless the view moved first; at
	/// the top for a file without changes or outside a repository.
	FirstChange,
}

/// A file block as the published structure keeps it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedFile {
	/// The file's path on the block's host.
	pub path:    String,
	/// The mode's name ([`Mode::name`]).
	pub mode:    String,
	/// Caret line (0-based).
	#[serde(default)]
	pub line:    u32,
	/// Caret column (0-based).
	#[serde(default)]
	pub col:     u32,
	/// The scroll anchor's line.
	#[serde(default)]
	pub top:     u32,
	/// The scroll anchor's column.
	#[serde(default, skip_serializing_if = "is_zero")]
	pub top_col: u32,
	/// The scroll anchor's distance below the viewport's top, px.
	#[serde(default, skip_serializing_if = "is_origin")]
	pub dy:      f32,
	/// The selection's other end (line, column) when it is not a caret.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub sel:     Option<[u32; 2]>,
	/// Image zoom (`None`: fit).
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub zoom:    Option<f32>,
	/// It is its tab's preview block.
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub preview: bool,
	/// A note's title, so every window names it before its text loads.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub title:   Option<String>,
	/// Its text differs from the file (what `tern open --wait` tells a
	/// discard from a save by).
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub dirty:   bool,
	/// A caret target (line and column, 0-based) every window adopting the
	/// structure moves to once (`tern open FILE:LINE:COL`); windows never
	/// publish one.
	#[serde(default, skip_serializing_if = "Option::is_none")]
	pub goto:    Option<(u32, u32)>,
}

impl FileBlock {
	/// A block showing `file` (`rendered`: Markdown opens rendered; a note
	/// always does).
	pub fn new(file: FileRef, rendered: bool) -> Self {
		let (kind, mode) = kind_of(&file, rendered);
		Self {
			file,
			kind,
			mode,
			dirty: false,
			preview: false,
			restored: false,
			view: ViewState::default(),
			saved_view: false,
			goto: None,
			viewpoint: None,
			heading: None,
			back: Vec::new(),
			forward: Vec::new(),
			focused_at: 0,
			epoch: 0,
			title: None,
		}
	}

	/// Whether it shows a note.
	pub fn is_note(&self) -> bool {
		self.file.is_note()
	}

	/// What the block is called: a note's title (or [`UNTITLED_NOTE`]),
	/// else the file's name.
	pub fn name(&self) -> &str {
		if self.is_note() {
			self.title.as_deref().unwrap_or(UNTITLED_NOTE)
		} else {
			self.file.name()
		}
	}

	/// What the published structure keeps of it.
	pub fn saved(&self) -> SavedFile {
		SavedFile {
			path:    self.file.path.to_string_lossy().into_owned(),
			mode:    self.mode.name().to_owned(),
			line:    self.view.line,
			col:     self.view.col,
			top:     self.view.top,
			top_col: self.view.top_col,
			dy:      self.view.dy,
			sel:     self.view.sel.map(|(l, c)| [l, c]),
			zoom:    self.view.zoom,
			preview: self.preview,
			title:   self.title.clone().filter(|_| self.is_note()),
			dirty:   self.dirty,
			goto:    None,
		}
	}

	/// The block a published structure describes, on host `host`.
	pub fn restore(host: HostId, saved: &SavedFile) -> Self {
		let file = FileRef { host, path: PathBuf::from(&saved.path) };
		let mut block = Self::new(file, true);
		block.apply(saved);
		block
	}

	/// Follows another window's change to the block: another file, mode or
	/// preview state, or a script's caret target (its own view position
	/// stays its own).
	pub fn follow(&mut self, host: HostId, saved: &SavedFile) {
		let file = FileRef { host, path: PathBuf::from(&saved.path) };
		if file == self.file {
			if saved.goto.is_some() {
				self.goto = saved.goto;
			}
			if let Some(mode) = Mode::parse(&saved.mode).filter(|&m| self.allows(m)) {
				self.mode = mode;
			}
			self.preview = saved.preview;
			if self.is_note() && saved.title.is_some() {
				self.title.clone_from(&saved.title);
			}
		} else {
			self.show(file, true);
			self.apply(saved);
		}
	}

	/// Takes a saved block's mode, view, preview state, note title and
	/// caret target.
	fn apply(&mut self, saved: &SavedFile) {
		if saved.goto.is_some() {
			self.goto = saved.goto;
		}
		if self.is_note() && saved.title.is_some() {
			self.title.clone_from(&saved.title);
		}
		if let Some(mode) = Mode::parse(&saved.mode).filter(|&m| self.allows(m)) {
			self.mode = mode;
		}
		self.view = ViewState {
			line:    saved.line,
			col:     saved.col,
			sel:     saved.sel.map(|[l, c]| (l, c)),
			top:     saved.top,
			top_col: saved.top_col,
			dy:      saved.dy,
			zoom:    saved.zoom,
		};
		self.saved_view = true;
		self.preview = saved.preview;
	}

	/// Where its view starts once the text is in: a caret target wins, then
	/// a saved place, else the file's first git change.
	pub const fn start(&self) -> Start {
		match self.goto {
			Some((line, col)) => Start::Goto(line, col),
			None if self.saved_view => Start::Saved,
			None => Start::FirstChange,
		}
	}

	/// A line link into JSON Lines addresses the source, not a record row.
	fn target_line(&mut self, position: (u32, u32)) {
		self.goto = Some(position);
		if self.kind == Kind::Data && stencil_db::format::JSONL.names(&self.file.path) {
			self.mode = Mode::Source;
		}
	}

	/// Whether the block's kind can be shown in `mode`.
	pub fn allows(&self, mode: Mode) -> bool {
		self.kind.modes(true).contains(&mode)
	}

	/// Starts showing `file` (the current one goes on the back history
	/// unless `forget`); the view reloads.
	fn show(&mut self, file: FileRef, rendered: bool) {
		let old = std::mem::replace(&mut self.file, file);
		if old != self.file {
			self.back.push(old);
			self.forward.clear();
		}
		self.reset(rendered);
	}

	/// Resets what the block knew of its previous file.
	fn reset(&mut self, rendered: bool) {
		(self.kind, self.mode) = kind_of(&self.file, rendered);
		self.title = None;
		self.dirty = false;
		self.restored = false;
		self.view = ViewState::default();
		self.saved_view = false;
		self.goto = None;
		self.viewpoint = None;
		self.heading = None;
		self.epoch += 1;
	}

	/// Whether another file may take its place: it is clean (a preview's
	/// first edit pins it, so a dirty preview is pinned) and not a note
	/// (a note is its own place).
	pub fn replaceable(&self) -> bool {
		!self.dirty && !self.is_note()
	}

	/// What its file is to the eye: a note, or the file's type from its
	/// settled kind and its name (tabs, rows and headers show its icon).
	pub fn glyph(&self) -> FileGlyph {
		if self.is_note() {
			return FileGlyph::Note;
		}
		match self.kind {
			Kind::Markdown => FileGlyph::Markdown,
			Kind::Image => FileGlyph::Image,
			Kind::Vector => FileGlyph::Vector,
			Kind::Model => FileGlyph::Model,
			Kind::Hex => FileGlyph::Binary,
			Kind::Document | Kind::Markup => FileGlyph::Document,
			Kind::Pdf => FileGlyph::Pdf,
			Kind::Audio => FileGlyph::Audio,
			Kind::Video => FileGlyph::Video,
			Kind::Archive => FileGlyph::Archive,
			Kind::Diagram => FileGlyph::Diagram,
			Kind::Slides => FileGlyph::Slides,
			Kind::Font => FileGlyph::Font,
			Kind::BinaryData => FileGlyph::Data,
			Kind::External => match FileType::from_path(&self.file.path).map(FileType::class) {
				Some(Class::Audio) => FileGlyph::Audio,
				_ => FileGlyph::Video,
			},
			Kind::Unsupported
			| Kind::Code
			| Kind::Data
			| Kind::Manifest
			| Kind::Lockfile
			| Kind::Tasks
			| Kind::Rules => {
				use stencil_files::kind::FileKind;
				let ty = FileType::from_path(&self.file.path);
				match ty.map_or(FileKind::Other, FileKind::from) {
					FileKind::Code => match ty {
						Some(FileType::Python) => FileGlyph::Python,
						Some(FileType::Go) => FileGlyph::Go,
						Some(FileType::JavaScript | FileType::Jsx) => FileGlyph::Node,
						_ => FileGlyph::Code,
					},
					FileKind::Markdown => FileGlyph::Markdown,
					FileKind::Data => FileGlyph::Data,
					FileKind::Lock => FileGlyph::Lock,
					FileKind::Image => FileGlyph::Image,
					FileKind::Archive => FileGlyph::Archive,
					FileKind::Script => FileGlyph::Script,
					FileKind::Docker => FileGlyph::Docker,
					FileKind::Build => FileGlyph::Build,
					FileKind::Node => FileGlyph::Node,
					FileKind::Git => FileGlyph::Git,
					FileKind::Text => FileGlyph::Text,
					FileKind::Font => FileGlyph::Font,
					// A model's name on content that is not one.
					FileKind::Folder | FileKind::Model | FileKind::Other if self.kind == Kind::Code => {
						FileGlyph::Text
					},
					// Structured data under a name of no known type.
					FileKind::Folder | FileKind::Model | FileKind::Other
						if self.kind != Kind::Unsupported =>
					{
						FileGlyph::Data
					},
					FileKind::Folder | FileKind::Model | FileKind::Other => FileGlyph::Other,
				}
			},
		}
	}
}

/// What a file block shows, as its icon says it ([`FileBlock::glyph`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum FileGlyph {
	/// A note (New Note).
	Note,
	/// Markdown.
	Markdown,
	/// A raster image.
	Image,
	/// An SVG drawing.
	Vector,
	/// A diagram (Mermaid or Graphviz DOT).
	Diagram,
	/// A 3D model.
	Model,
	/// Source code without a mark of its own.
	Code,
	/// Python.
	Python,
	/// Go.
	Go,
	/// JavaScript, `package.json`.
	Node,
	/// A shell script.
	Script,
	/// Data or configuration.
	Data,
	/// A lock file.
	Lock,
	/// A Dockerfile or compose file.
	Docker,
	/// A Makefile or justfile.
	Build,
	/// Git's own files.
	Git,
	/// Plain text.
	Text,
	/// An archive.
	Archive,
	/// A PDF.
	Pdf,
	/// A Word document.
	Document,
	/// A presentation deck (`.pptx`).
	Slides,
	/// A font file.
	Font,
	/// A video.
	Video,
	/// Audio.
	Audio,
	/// Binary content in hex.
	Binary,
	/// A format nothing here shows.
	Other,
}

impl FileGlyph {
	/// Its icon (the file tree's for the same kinds of file).
	pub const fn icon(self) -> tern_icons::Icon {
		use tern_icons::Icon;
		match self {
			Self::Note => Icon::Note,
			Self::Markdown => Icon::Markdown,
			Self::Image => Icon::Image,
			Self::Vector => Icon::Vector,
			Self::Diagram => Icon::Diagram,
			Self::Model => Icon::Cube,
			Self::Code | Self::Script => Icon::FileCode,
			Self::Python => Icon::AppPython,
			Self::Go => Icon::AppGo,
			Self::Node => Icon::AppNode,
			Self::Data => Icon::Braces,
			Self::Lock => Icon::Lock,
			Self::Docker => Icon::AppDocker,
			Self::Build => Icon::AppHammer,
			Self::Git => Icon::Branch,
			Self::Text => Icon::Doc,
			Self::Archive => Icon::Box,
			Self::Pdf => Icon::FilePdf,
			Self::Document => Icon::Doc,
			Self::Slides => Icon::Layers,
			Self::Font => Icon::Type,
			Self::Video => Icon::Play,
			Self::Audio => Icon::Wave,
			Self::Binary => Icon::Binary,
			Self::Other => Icon::File,
		}
	}

	/// Its full-color app icon (`tile-*`), the one a file block's Deck card
	/// shows: a language's own where it has one, else the kind of file's.
	pub const fn tile(self) -> tern_icons::Icon {
		use tern_icons::Icon;
		match self {
			Self::Note => Icon::TileNote,
			Self::Markdown => Icon::TileMarkdown,
			Self::Image => Icon::TileImage,
			Self::Vector => Icon::TileVector,
			Self::Diagram => Icon::TileVector,
			Self::Model => Icon::TileModel,
			Self::Code => Icon::TileCode,
			Self::Python => Icon::TilePython,
			Self::Go => Icon::TileGo,
			Self::Node => Icon::TileNode,
			Self::Script => Icon::TileScript,
			Self::Data => Icon::TileData,
			Self::Lock => Icon::TileLock,
			Self::Docker => Icon::TileDocker,
			Self::Build => Icon::TileMake,
			Self::Git => Icon::TileGit,
			Self::Text => Icon::TileText,
			Self::Archive => Icon::TileArchive,
			Self::Pdf => Icon::TilePdf,
			Self::Document => Icon::TileDocument,
			Self::Slides => Icon::TileDocument,
			Self::Font => Icon::TileDocument,
			Self::Video => Icon::TileVideo,
			Self::Audio => Icon::TileAudio,
			Self::Binary => Icon::TileBinary,
			Self::Other => Icon::TileDocument,
		}
	}

	/// What it is called (tooltips, `state`).
	pub const fn label(self) -> &'static str {
		match self {
			Self::Note => "Note",
			Self::Markdown => "Markdown",
			Self::Image => "Image",
			Self::Vector => "SVG",
			Self::Diagram => "Diagram",
			Self::Model => "3D model",
			Self::Code => "Code",
			Self::Python => "Python",
			Self::Go => "Go",
			Self::Node => "JavaScript",
			Self::Script => "Script",
			Self::Data => "Data",
			Self::Lock => "Lock file",
			Self::Docker => "Docker",
			Self::Build => "Build file",
			Self::Git => "Git",
			Self::Text => "Text",
			Self::Archive => "Archive",
			Self::Pdf => "PDF",
			Self::Document => "Document",
			Self::Slides => "Slides",
			Self::Font => "Font",
			Self::Video => "Video",
			Self::Audio => "Audio",
			Self::Binary => "Binary",
			Self::Other => "File",
		}
	}
}

/// What `file` is and how a new block shows it: a note is Markdown,
/// rendered; a file goes by its name (`rendered`: Markdown opens
/// rendered).
fn kind_of(file: &FileRef, rendered: bool) -> (Kind, Mode) {
	if file.is_note() {
		return (Kind::Markdown, Kind::Markdown.default_mode(true));
	}
	let kind = Kind::guess(&file.path);
	(kind, opening_mode(kind, &file.path, rendered, false))
}

/// The default presentation of a file block opened by a window or the
/// daemon. JSON Lines opens as records, unless a link addresses its source.
pub(crate) fn opening_mode(kind: Kind, path: &Path, rendered: bool, at_line: bool) -> Mode {
	if kind == Kind::Data && !at_line && stencil_db::format::JSONL.names(path) {
		Mode::Outline
	} else {
		kind.default_mode(rendered)
	}
}

/// What [`Session::open_file`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Opened {
	/// The block showing the file.
	pub id:    u64,
	/// The block started showing it now (a new block or another file):
	/// its view loads the file.
	pub fresh: bool,
}

impl Session {
	/// Publishes the specialized viewer chosen by the host's file header,
	/// preserving the block ID handed to the opener and its placement.
	pub(crate) fn bind_file_body(&mut self, id: u64, body: super::Body) {
		if let Some(pane) = self.pane_mut(id) {
			pane.body = body;
			self.touch();
		}
	}

	/// Opens `open.file` per `open.how` (see [`Where`]), taking the focus;
	/// `None` when the file's host is not attached.
	pub fn open_file(&mut self, open: &Open) -> Option<Opened> {
		self.open_file_with(open, Focus::Take)
	}

	/// [`Self::open_file`] with `focus` saying whether the block takes the
	/// focus ([`Focus`]).
	pub fn open_file_with(&mut self, open: &Open, focus: Focus) -> Option<Opened> {
		let file = &open.file;
		let _span = tracing::debug_span!("file_block_open", host = file.host,
			path = %file.path.display())
		.entered();
		self.host(file.host)?;
		if let Focus::Keep(near) = focus {
			let anchor = self.kept_anchor(file.host, near)?;
			return self.open_kept(open, anchor);
		}
		// Tabs hold one host's blocks: a file elsewhere opens among that
		// host's sessions.
		if file.host != self.current_host() {
			self.switch_host(file.host);
		}
		let rendered = self.settings.files.markdown_rendered;
		let goto = open
			.line
			.map(|l| (l.saturating_sub(1), open.col.unwrap_or(1).saturating_sub(1)));
		let glimpse = self.glimpse().map(|g| g.pane);
		// Opening the file the glimpse shows somewhere lasting keeps the
		// glimpse there instead of opening it twice.
		if let Some(id) = glimpse.filter(|&id| self.shows(id, file))
			&& !matches!(open.how, Where::Glimpse | Where::Preview)
			&& self.keep_glimpse(open.how).is_some()
		{
			if let Some(block) = self.pane_mut(id).and_then(Pane::file_mut)
				&& let Some(position) = goto
			{
				block.target_line(position);
			}
			return Some(Opened { id, fresh: false });
		}
		let opened = match open.how {
			Where::Glimpse => {
				let clean = glimpse.filter(|&id| {
					hosts::host_of(id) == file.host
						&& self
							.pane(id)
							.and_then(Pane::file)
							.is_some_and(FileBlock::replaceable)
				});
				if let Some(id) = glimpse.filter(|&id| self.shows(id, file)) {
					Opened { id, fresh: false }
				} else if let Some(id) = clean {
					self.retarget(id, file.clone(), rendered);
					self.touch();
					Opened { id, fresh: true }
				} else {
					let id = self.add_file_block(file.clone(), rendered, false);
					let focus = self.focus_id();
					self.put(focus, id, Where::Glimpse);
					Opened { id, fresh: true }
				}
			},
			Where::Default | Where::Preview => {
				let preview = open.how == Where::Preview;
				if let Some(id) = self
					.tab_blocks()
					.into_iter()
					.find(|&id| self.shows(id, file))
				{
					if !preview {
						self.focus(id);
					}
					Opened { id, fresh: false }
				} else if let Some(id) = (!preview)
					.then(|| {
						self
							.file_block_ids()
							.into_iter()
							.find(|&id| self.shows(id, file))
					})
					.flatten()
				{
					// Open in another tab: reveal it there.
					self.focus(id);
					Opened { id, fresh: false }
				} else if let Some(id) = self.reusable(self.tab_blocks(), preview) {
					self.retarget(id, file.clone(), rendered);
					if let Some(block) = self.pane_mut(id).and_then(Pane::file_mut) {
						block.preview = preview || block.preview;
					}
					if !preview {
						self.focus(id);
					}
					Opened { id, fresh: true }
				} else {
					let id = self.add_file_block(file.clone(), rendered, preview);
					let focus = self.focus_id();
					self.open_beside(focus, id);
					if preview && let (Some(back), Some(tab)) = (focus, self.tab_mut()) {
						tab.focus = back;
					}
					Opened { id, fresh: true }
				}
			},
			Where::Beside => {
				let id = self.add_file_block(file.clone(), rendered, false);
				let focus = self.focus_id();
				self.open_beside(focus, id);
				Opened { id, fresh: true }
			},
			Where::Below => {
				let id = self.add_file_block(file.clone(), rendered, false);
				let focus = self.focus_id();
				self.open_split(focus, id, Some(Axis::Column));
				Opened { id, fresh: true }
			},
			Where::Pip => {
				self.tab()?;
				let id = self.add_file_block(file.clone(), rendered, false);
				self.open_pip(id)?;
				Opened { id, fresh: true }
			},
			Where::Split(target, dir) => {
				let id = self.add_file_block(file.clone(), rendered, false);
				self.split_file(target, id, dir);
				Opened { id, fresh: true }
			},
			Where::Tab => {
				let id = self.add_file_block(file.clone(), rendered, false);
				self.open_beside(None, id);
				Opened { id, fresh: true }
			},
			Where::Over(target) => {
				let id = self.add_file_block(file.clone(), rendered, false);
				self.open_over(target, id);
				Opened { id, fresh: true }
			},
			Where::Replace(target) => {
				let clean = self
					.pane(target)
					.and_then(Pane::file)
					.is_some_and(FileBlock::replaceable);
				if clean {
					if !self.shows(target, file) {
						self.retarget(target, file.clone(), rendered);
					}
					self.focus(target);
					Opened { id: target, fresh: true }
				} else {
					let id = self.add_file_block(file.clone(), rendered, false);
					if self.tab_of(target).is_some() {
						self.focus(target);
					}
					let focus = self.focus_id();
					self.open_beside(focus, id);
					Opened { id, fresh: true }
				}
			},
		};
		if let Some(block) = self.pane_mut(opened.id).and_then(Pane::file_mut)
			&& let Some(position) = goto
		{
			block.target_line(position);
		}
		tracing::debug!(id = opened.id, host = file.host, fresh = opened.fresh, "file block opened");
		self.note_file_focus();
		self.touch();
		Some(opened)
	}

	/// The focused, else the most recently focused, file block of the
	/// active tab: the file the file tree follows.
	pub fn active_file(&self) -> Option<FileRef> {
		self
			.active_file_block()
			.and_then(|id| self.pane(id))
			.and_then(Pane::file)
			.map(|b| b.file.clone())
	}

	/// The id of [`Self::active_file`]'s block.
	pub fn active_file_block(&self) -> Option<u64> {
		let tab = self.tab()?;
		if self.pane(tab.focus).and_then(Pane::file).is_some() {
			return Some(tab.focus);
		}
		self
			.tab_blocks()
			.into_iter()
			.filter_map(|id| Some((id, self.pane(id)?.file()?.focused_at)))
			.max_by_key(|&(_, at)| at)
			.map(|(id, _)| id)
	}

	/// Every file block showing `file`, in every tab.
	pub fn blocks_showing(&self, file: &FileRef) -> Vec<u64> {
		self
			.panes
			.iter()
			.filter(|p| p.file().is_some_and(|b| &b.file == file))
			.map(|p| p.id)
			.collect()
	}

	/// Whether note `file` is a session's or a block's note
	/// ([`Self::session_note`], [`Self::pane_note`]): the structure names
	/// it, so closing the blocks showing it keeps it.
	pub fn note_attached(&self, file: &FileRef) -> bool {
		let Some(path) = file.path.to_str() else {
			return false;
		};
		let named = |note: &Option<String>| note.as_deref() == Some(path);
		self.spaces.iter().any(|s| named(&s.note)) || self.panes.iter().any(|p| named(&p.note))
	}

	/// Every file block's id.
	pub fn file_block_ids(&self) -> Vec<u64> {
		self
			.panes
			.iter()
			.filter(|p| p.file().is_some())
			.map(|p| p.id)
			.collect()
	}

	/// Stamps the focused pane when it is a file block, so
	/// [`Self::active_file`] and the reuse rule know which was last used.
	pub fn note_file_focus(&mut self) {
		let Some(id) = self.focus_id() else {
			return;
		};
		let latest = self
			.panes
			.iter()
			.filter_map(|p| p.file().map(|b| b.focused_at))
			.max()
			.unwrap_or(0);
		if let Some(block) = self.pane_mut(id).and_then(Pane::file_mut)
			&& (block.focused_at < latest || block.focused_at == 0)
		{
			block.focused_at = latest + 1;
		}
	}

	/// Pins preview block `id` (its first edit, a double-click on its
	/// header or tab, ⏎ from the tree).
	pub fn pin(&mut self, id: u64) {
		if let Some(block) = self.pane_mut(id).and_then(Pane::file_mut)
			&& block.preview
		{
			block.preview = false;
			self.touch();
		}
	}

	/// Marks file block `id` dirty or clean (an edit pins a preview).
	pub fn set_file_dirty(&mut self, id: u64, dirty: bool) {
		let Some(block) = self.pane_mut(id).and_then(Pane::file_mut) else {
			return;
		};
		if block.dirty == dirty && !(dirty && block.preview) {
			return;
		}
		block.dirty = dirty;
		if dirty {
			block.preview = false;
		}
		self.touch();
	}

	/// Shows file block `id` in `mode` (when its kind allows it).
	pub fn set_file_mode(&mut self, id: u64, mode: Mode) {
		if let Some(block) = self.pane_mut(id).and_then(Pane::file_mut)
			&& block.mode != mode
			&& block.allows(mode)
		{
			block.mode = mode;
			self.touch();
		}
	}

	/// Shows file block `id` as `kind`: its document's settled kind
	/// (`crate::view::file` keeps every block on it), or "Open as Text
	/// Anyway". A changed kind keeps the block's mode when it still
	/// applies, else takes the kind's default; content found binary always
	/// shows its bytes (there is no text for the Text mode its name chose).
	pub fn set_file_kind(&mut self, id: u64, kind: Kind) {
		let rendered = self.settings.files.markdown_rendered;
		if let Some(block) = self.pane_mut(id).and_then(Pane::file_mut)
			&& block.kind != kind
		{
			block.kind = kind;
			if kind == Kind::Hex || !kind.modes(rendered).contains(&block.mode) {
				block.mode = opening_mode(kind, &block.file.path, rendered, block.goto.is_some());
			}
			self.touch();
		}
	}

	/// Every block showing `file` starts over on it as a fresh open does:
	/// kind and mode from its name, view at the top (its file now holds
	/// other content than the block knew, as a text turned binary).
	pub fn reset_file(&mut self, file: &FileRef) {
		let rendered = self.settings.files.markdown_rendered;
		let mut any = false;
		for block in self.panes.iter_mut().filter_map(Pane::file_mut) {
			if &block.file == file {
				block.reset(rendered);
				any = true;
			}
		}
		if any {
			self.touch();
		}
	}

	/// Remembers where file block `id`'s view stands; a change is
	/// published with the structure (the caller debounces).
	pub fn set_file_view(&mut self, id: u64, view: ViewState) {
		if let Some(block) = self.pane_mut(id).and_then(Pane::file_mut) {
			block.saved_view = true;
			if block.view != view {
				block.view = view;
				self.touch();
			}
		}
	}

	/// Goes back (`forward`: forward) through file block `id`'s history;
	/// false when there is nowhere to go or the block is dirty.
	pub fn file_history(&mut self, id: u64, forward: bool) -> bool {
		let rendered = self.settings.files.markdown_rendered;
		let Some(block) = self
			.pane_mut(id)
			.and_then(Pane::file_mut)
			.filter(|b| b.replaceable())
		else {
			return false;
		};
		let next = if forward {
			block.forward.pop()
		} else {
			block.back.pop()
		};
		let Some(next) = next else {
			return false;
		};
		let old = std::mem::replace(&mut block.file, next);
		if forward {
			block.back.push(old);
		} else {
			block.forward.push(old);
		}
		block.reset(rendered);
		self.touch();
		true
	}

	/// A tree rename or move: blocks showing `from` (or a file under it,
	/// when it was a directory) show the file at its new path, keeping
	/// their text, dirty state and view.
	pub fn file_moved(&mut self, from: &FileRef, to: &FileRef) -> Vec<u64> {
		let mut moved = Vec::new();
		for pane in &mut self.panes {
			let id = pane.id;
			let Some(block) = pane.file_mut().filter(|b| b.file.host == from.host) else {
				continue;
			};
			let path = if block.file.path == from.path {
				Some(to.path.clone())
			} else {
				block
					.file
					.path
					.strip_prefix(&from.path)
					.ok()
					.map(|rest| to.path.join(rest))
			};
			if let Some(path) = path {
				block.file = FileRef { host: to.host, path };
				pane.dir.path = block.file.dir();
				moved.push(id);
			}
		}
		if !moved.is_empty() {
			self.touch();
		}
		moved
	}

	/// What in-process pane `pane`'s programs get for `tern open` to reach
	/// this window ([`crate::daemon::open`]): its socket (started with the
	/// first such pane) and the pane's id. Nothing when the socket cannot
	/// be made (`tern open` then goes to the daemon).
	#[cfg(native)]
	pub(super) fn open_env(&mut self, pane: u64) -> Vec<(String, String)> {
		use crate::daemon::open::{Listener, WINDOW_PANE_ENV, WINDOW_SOCKET_ENV};
		if self.daemon.opens.is_none() {
			self.daemon.opens = Listener::start(self.waker_for(Capability::Open))
				.inspect_err(|error| {
					tracing::warn!(error = %error, "cannot start window file-open listener");
				})
				.ok();
		}
		self.daemon.opens.as_ref().map_or_default(|opens| {
			vec![
				(String::from(WINDOW_SOCKET_ENV), opens.socket().to_string_lossy().into_owned()),
				(String::from(WINDOW_PANE_ENV), pane.to_string()),
			]
		})
	}

	/// The `tern open` requests this window's panes made since the last
	/// call.
	#[cfg(native)]
	pub fn take_opens(&self) -> Vec<crate::daemon::open::Incoming> {
		self.daemon.take_opens()
	}

	/// Enables relay routing once a view owns this session and consumes
	/// its opens. Existing and subsequently attached hosts then route
	/// `tern open` through that view's plugins; session-only clients leave
	/// the requests to the daemon's structure-edit path.
	#[cfg(native)]
	pub(crate) fn enable_open_routes(&mut self) {
		if !self.daemon.enable_open_routes() {
			return;
		}
		for client in self.hosts.iter().filter_map(|h| h.link.client.as_ref()) {
			client.take_opens();
		}
	}

	/// Queues the `tern open` host `host`'s daemon relayed through `client`
	/// as call `call` (`request`: `open::Request` JSON, its pane the
	/// daemon's id) for the view, and wakes the window; a request that does
	/// not decode is answered failed at once.
	#[cfg(native)]
	pub(super) fn hear_open_call(
		&mut self,
		host: HostId,
		client: &crate::daemon::client::Client,
		call: u64,
		request: &str,
	) {
		use crate::daemon::open::{Incoming, Replier, Reply, Request};
		let mut reply = Replier::relayed(client.clone(), call);
		let mut request = match serde_json::from_str::<Request>(request) {
			Ok(request) => request,
			Err(error) => {
				tracing::warn!(host, error = %error, "malformed relayed open request");
				reply.send(&Reply::Failed {
					error: stencil_i18n::tr!(
						"cli.session_file.not_a_request",
						error = stencil_i18n::Arg::display(&error),
					),
				});
				return;
			},
		};
		request.pane = request.pane.map(|p| hosts::tagged(host, p));
		self
			.out
			.relayed_opens
			.push((host, Incoming { request, reply }));
		self.wakes.publish(Capability::Open);
	}

	/// The daemon client of every attached host, for the file hub links
	/// (a host without one — this machine without a daemon — is absent).
	pub fn file_links(&self) -> Vec<(HostId, crate::daemon::client::Client)> {
		self
			.hosts
			.iter()
			.filter_map(|h| Some((h.id, h.link.client.clone()?)))
			.collect()
	}

	/// The active tab's blocks, in reading order.
	fn tab_blocks(&self) -> Vec<u64> {
		self.tab().map_or_default(|t| t.root.leaves())
	}

	/// Whether pane `id` is a file block showing `file`.
	fn shows(&self, id: u64, file: &FileRef) -> bool {
		self
			.pane(id)
			.and_then(Pane::file)
			.is_some_and(|b| &b.file == file)
	}

	/// The block of `leaves` (a tab's blocks) a new file may take over: its
	/// clean preview block, else (unless `preview`) its most recently
	/// focused clean file block.
	fn reusable(&self, leaves: Vec<u64>, preview: bool) -> Option<u64> {
		let blocks: Vec<(u64, &FileBlock)> = leaves
			.into_iter()
			.filter_map(|id| Some((id, self.pane(id)?.file()?)))
			.filter(|(_, b)| b.replaceable())
			.collect();
		if let Some(&(id, _)) = blocks.iter().find(|(_, b)| b.preview) {
			return Some(id);
		}
		if preview {
			return None;
		}
		blocks
			.iter()
			.max_by_key(|(_, b)| b.focused_at)
			.map(|&(id, _)| id)
	}

	/// File block `id` starts showing `file`.
	fn retarget(&mut self, id: u64, file: FileRef, rendered: bool) {
		let Some(pane) = self.pane_mut(id) else {
			return;
		};
		pane.dir.path = file.dir();
		if let Body::File(block) = &mut pane.body {
			block.show(file, rendered);
		}
	}

	/// Text (a CSV file's Table / Text switch): a new file block on SQLite
	/// block `id`'s file takes the SQLite block's place, which closes
	/// ([`Session::swap_pane`]). Returns the file block; `None` when `id` is
	/// no SQLite block on a file.
	pub fn swap_to_text(&mut self, id: u64) -> Option<u64> {
		let path = self.pane(id)?.sqlite()?.target.path()?.to_path_buf();
		let file = FileRef { host: hosts::host_of(id), path };
		let new = self.add_file_block(file, self.settings.files.markdown_rendered, false);
		// The SQLite switch explicitly requests the source, even for files
		// which would normally open in their outline.
		self.set_file_mode(new, Mode::Source);
		self.swap_pane(id, new);
		Some(new)
	}

	/// Adds a file block showing `file` on its host (not yet in a tab). A
	/// note, which has no directory, works in the focused pane's.
	fn add_file_block(&mut self, file: FileRef, rendered: bool, preview: bool) -> u64 {
		let id = self.id_on(file.host);
		let note = file.is_note();
		let mut block = FileBlock::new(file, rendered);
		block.preview = preview;
		let mut pane = Pane::file_block(id, block);
		if note {
			pane.dir.path = self.start_dir();
		}
		self.push_pane(pane);
		id
	}

	/// Puts new block `id` on the `dir` side of pane `target` (the leaf a
	/// `PiP` or the glimpse floats over), half and half, and focuses it;
	/// beside the focused pane when `target` is gone or has its tab to
	/// itself ([`Self::indivisible`]). A card on a Workplane has no side to
	/// split: the block hangs off its sheet ([`Self::new_tile`]).
	pub(super) fn split_file(&mut self, target: u64, id: u64, dir: Dir) {
		if self.on_plane(target)
			&& let Some(at) = self.panes.iter().position(|pane| pane.id == id)
		{
			let pane = self.panes.remove(at);
			if self.new_tile(pane, target).is_some() {
				self.focus(id);
			}
			return;
		}
		let target = self.leaf_under(target);
		let split = self.id_on(hosts::host_of(target));
		let placed = !self.indivisible(target)
			&& self
				.tab_of(target)
				.is_some_and(|at| self.tabs[at].root.insert(target, id, split, dir));
		if placed {
			self.focus(id);
		} else {
			let focus = self.focus_id();
			self.open_beside(focus, id);
		}
	}

	/// Puts new block `id` where `how` says and focuses it, `focus` being
	/// the pane focused before it was added: a tab of its own, a split below
	/// `focus` or on a side of a pane, floating over the focused leaf (a tab
	/// of its own when none can take it), in a pane's place until it closes
	/// ([`Self::open_over`]), else beside `focus`. Only file blocks reuse a
	/// block ([`Self::open_file`]): for every other kind `Default`, `Preview`
	/// and `Replace` place it beside. A block that has its tab to itself
	/// ([`Self::indivisible`]) gets a tab of its own whatever `how` says.
	pub(super) fn put(&mut self, focus: Option<u64>, id: u64, how: Where) {
		let how = if self.indivisible(id) {
			Where::Tab
		} else {
			how
		};
		match how {
			Where::Tab => self.open_beside(None, id),
			Where::Over(target) => self.open_over(target, id),
			Where::Below => self.open_split(focus, id, Some(super::Axis::Column)),
			Where::Pip => {
				if self.open_pip(id).is_none() {
					self.open_beside(None, id);
				}
			},
			Where::Split(target, dir) => self.split_file(target, id, dir),
			Where::Glimpse => {
				if self.open_glimpse(id).is_none() {
					self.open_beside(None, id);
				}
			},
			Where::Default | Where::Preview | Where::Beside | Where::Replace(_) => {
				self.open_beside(focus, id);
			},
		}
	}

	/// Where a block of host `host` that takes no focus goes: beside `near`
	/// when it is in a tab on that host, else beside the focused block of
	/// the tab its session shows (the tab shown, for the session shown). Never
	/// switches session. `None` when `host` has no session.
	pub(super) fn kept_anchor(&self, host: HostId, near: Option<u64>) -> Option<Anchor> {
		let placed = near
			.filter(|&pane| hosts::host_of(pane) == host)
			.and_then(|pane| Some((pane, self.tab_of(pane)?)));
		if let Some((pane, at)) = placed {
			return Some(Anchor { near: Some(pane), space: self.tabs[at].space });
		}
		let space = if self.current_host() == host {
			self.space
		} else {
			self
				.host(host)?
				.space
				.filter(|&space| self.space_of(space).is_some())
				.or_else(|| self.host_spaces(host).first().map(|s| s.id))?
		};
		let shown = if space == self.space {
			self.tab()
		} else {
			self
				.nav
				.recent
				.get(&space)
				.and_then(|&tab| self.tab_index(tab))
				.or_else(|| self.space_tabs(space).first().copied())
				.map(|at| &self.tabs[at])
		};
		Some(Anchor { near: shown.map(|t| t.focus), space })
	}

	/// Puts new block `pane` in `slot` of `anchor`'s tab without focusing it,
	/// zooming out, or changing the tab or session shown: a tab of its own
	/// goes after the anchor's. A block that has its tab to itself
	/// ([`Self::indivisible`]) gets one whatever `slot` says. Landing and
	/// a focused chooser are for blocks that take the focus.
	pub(super) fn place_kept(&mut self, anchor: Anchor, pane: u64, slot: Slot) {
		let slot = if self.indivisible(pane) {
			Slot::Tab
		} else {
			slot
		};
		let near = anchor
			.near
			.filter(|_| slot != Slot::Tab)
			.map(|near| self.leaf_under(near))
			.filter(|&leaf| !self.indivisible(leaf));
		let id = self.id_on(hosts::host_of(pane));
		match near.and_then(|near| Some((near, self.tab_of(near)?))) {
			Some((near, at)) => {
				let at_near = match slot {
					Slot::Below => Placement::Split(near, Axis::Column),
					Slot::Beside | Slot::Tab => self.placement(near),
				};
				self.tabs[at].root.place(at_near, pane, id);
			},
			None => self.add_tab_kept(id, anchor, pane),
		}
		self.touch();
	}

	/// Adds tab `id` of `anchor`'s session holding `pane` alone, right after
	/// the anchor's tab (else after every tab); the tab shown stays shown,
	/// unless the session shows none.
	fn add_tab_kept(&mut self, id: u64, anchor: Anchor, pane: u64) {
		tracing::debug!(id, space = anchor.space, pane, "tab created");
		self
			.plugin
			.events
			.push(crate::plugins::Event::TabCreated { tab: id });
		let shown = self.tab().map(|t| t.id);
		let at = anchor
			.near
			.and_then(|near| self.tab_of(near))
			.map_or(self.tabs.len(), |after| after + 1);
		self.tabs.insert(at, Tab::alone(id, anchor.space, pane));
		self.nav.active = shown.and_then(|tab| self.tab_index(tab)).unwrap_or(at);
	}

	/// Shows new block `id` as a glimpse over the tab shown when `anchor` is
	/// in it, else in a tab of its own, without moving the focus: a glimpse
	/// belongs to the tab shown ([`Self::open_glimpse`]).
	pub(super) fn place_kept_glimpse(&mut self, anchor: Anchor, id: u64) {
		let shown = anchor
			.near
			.is_some_and(|near| self.tab().is_some_and(|t| t.holds(near)));
		// A new glimpse ends the one before, which hands its tab's focus back
		// when it had it.
		let focused = self
			.tabs
			.iter()
			.any(|t| t.glimpse.is_some_and(|g| t.focus == g.pane));
		if !(shown && !focused && self.open_glimpse(id).is_some()) {
			self.place_kept(anchor, id, Slot::Tab);
		}
	}

	/// [`Where::Glimpse`] for [`Focus::Keep`]: the glimpse of the tab shown
	/// when `anchor` is in it shows the file ([`Self::place_kept_glimpse`]),
	/// as for a block that takes the focus.
	fn glimpse_kept(&mut self, file: &FileRef, rendered: bool, anchor: Anchor) -> Opened {
		let shown = anchor
			.near
			.is_some_and(|near| self.tab().is_some_and(|t| t.holds(near)));
		let glimpse = self.glimpse().map(|g| g.pane).filter(|_| shown);
		if let Some(id) = glimpse.filter(|&id| self.shows(id, file)) {
			return Opened { id, fresh: false };
		}
		// A glimpse with the focus is being used: another file does not take
		// its place.
		let clean = glimpse.filter(|&id| {
			self.tab().is_some_and(|t| t.focus != id)
				&& hosts::host_of(id) == file.host
				&& self
					.pane(id)
					.and_then(Pane::file)
					.is_some_and(FileBlock::replaceable)
		});
		if let Some(id) = clean {
			self.retarget(id, file.clone(), rendered);
			return Opened { id, fresh: true };
		}
		let id = self.add_file_block(file.clone(), rendered, false);
		self.place_kept_glimpse(anchor, id);
		Opened { id, fresh: true }
	}

	/// [`Self::open_file`] for [`Focus::Keep`]: `anchor` says where, and
	/// nothing takes the focus, becomes the tab shown, or counts as used (the
	/// focus order, the jump history, the tab's focused block).
	fn open_kept(&mut self, open: &Open, anchor: Anchor) -> Option<Opened> {
		let slot = match open.how {
			Where::Glimpse => None,
			how => Some(how.slot()?),
		};
		let file = &open.file;
		let rendered = self.settings.files.markdown_rendered;
		let preview = open.how == Where::Preview;
		let reuse = matches!(open.how, Where::Default | Where::Preview);
		let leaves = anchor
			.near
			.filter(|_| reuse)
			.and_then(|near| self.tab_of(near))
			.map_or_default(|at| self.tabs[at].root.leaves());
		// The block showing it in the tab, else (unless a preview) in any tab.
		let showing = |ids: &[u64]| ids.iter().copied().find(|&id| self.shows(id, file));
		let existing = reuse
			.then(|| {
				showing(&leaves).or_else(|| {
					(!preview)
						.then(|| showing(&self.file_block_ids()))
						.flatten()
				})
			})
			.flatten();
		let opened = if let Some(id) = existing {
			Opened { id, fresh: false }
		} else if let Some(id) = reuse.then(|| self.reusable(leaves, preview)).flatten() {
			self.retarget(id, file.clone(), rendered);
			if let Some(block) = self.pane_mut(id).and_then(Pane::file_mut) {
				block.preview = preview || block.preview;
			}
			Opened { id, fresh: true }
		} else if let Some(slot) = slot {
			let id = self.add_file_block(file.clone(), rendered, preview);
			self.place_kept(anchor, id, slot);
			Opened { id, fresh: true }
		} else {
			self.glimpse_kept(file, rendered, anchor)
		};
		if let Some(block) = self.pane_mut(opened.id).and_then(Pane::file_mut)
			&& let Some(line) = open.line
		{
			block.target_line((line.saturating_sub(1), open.col.unwrap_or(1).saturating_sub(1)));
		}
		tracing::debug!(id = opened.id, host = file.host, fresh = opened.fresh, "file block opened");
		self.touch();
		Some(opened)
	}

	/// Opens a new, empty note beside the focused block (on the current
	/// host) and focuses it; its block id, `None` when the host is not
	/// attached.
	pub fn new_note(&mut self) -> Option<u64> {
		let id = self.new_note_id();
		let file = FileRef::note(self.current_host(), &id);
		self
			.open_file(&Open::new(file, Where::Beside))
			.map(|o| o.id)
	}

	/// Shows the current session's note (creating it the first time):
	/// the current tab's block showing it takes focus, else it opens beside
	/// the focused block. Every tab of the session reaches the same note.
	/// Its block id; `None` when the session's host is not attached.
	pub fn session_note(&mut self) -> Option<u64> {
		let host = self.current_host();
		self.host(host)?;
		let space = self.space;
		let path = if let Some(path) = self.space_of(space).and_then(|s| s.note.clone()) {
			path
		} else {
			let path = format!("{NOTE_PREFIX}{}", self.new_note_id());
			self.spaces.iter_mut().find(|s| s.id == space)?.note = Some(path.clone());
			path
		};
		self.show_note(FileRef { host, path: PathBuf::from(path) })
	}

	/// Shows the focused block's note (creating it the first time) as
	/// [`Session::session_note`] does; `None` when no block is focused, the
	/// focused block is a note itself or its host is not attached.
	pub fn pane_note(&mut self) -> Option<u64> {
		let owner = self.focus_id()?;
		let host = hosts::host_of(owner);
		self.host(host)?;
		let pane = self.pane(owner)?;
		if pane.file().is_some_and(FileBlock::is_note) {
			return None;
		}
		let path = if let Some(path) = pane.note.clone() {
			path
		} else {
			let path = format!("{NOTE_PREFIX}{}", self.new_note_id());
			self.pane_mut(owner)?.note = Some(path.clone());
			path
		};
		self.show_note(FileRef { host, path: PathBuf::from(path) })
	}

	/// Focuses the current tab's block showing note `file`, else opens it
	/// beside the focused block; its block id.
	fn show_note(&mut self, file: FileRef) -> Option<u64> {
		if let Some(id) = self
			.tab_blocks()
			.into_iter()
			.find(|&id| self.shows(id, &file))
		{
			self.focus(id);
			self.touch();
			return Some(id);
		}
		self
			.open_file(&Open::new(file, Where::Beside))
			.map(|o| o.id)
	}

	/// A fresh note (or canvas) id: 128 random bits in hex (a fixed
	/// sequence in ephemeral sessions, so headless runs repeat).
	pub(super) fn new_note_id(&mut self) -> String {
		let mut bytes = [0u8; 16];
		#[cfg(native)]
		let random = !self.ephemeral
			&& getrandom::fill(&mut bytes)
				.inspect_err(|error| {
					tracing::warn!(error = %error, "cannot randomize note identity; using session sequence");
				})
				.is_ok();
		#[cfg(wasm)]
		let random = false;
		if !random {
			// The session's seeded sequence (its clock outside ephemeral
			// sessions).
			let (a, b) = (super::splitmix(&mut self.names), super::splitmix(&mut self.names));
			bytes[..8].copy_from_slice(&a.to_le_bytes());
			bytes[8..].copy_from_slice(&b.to_le_bytes());
		}
		hex::encode(&bytes)
	}

	/// Names note block `id` from its text's lines ([`note_title`]); the
	/// structure is published only when the name changed.
	pub fn set_note_title(&mut self, id: u64, title: Option<String>) {
		if let Some(block) = self.pane_mut(id).and_then(Pane::file_mut)
			&& block.is_note()
			&& block.title != title
		{
			block.title = title;
			self.touch();
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;
	use crate::settings::Settings;

	fn session() -> Session {
		Session::new(Settings::default(), std::env::temp_dir(), true)
	}

	fn open(s: &mut Session, path: &str, how: Where) -> Opened {
		s.open_file(&Open::new(FileRef::local(path), how))
			.expect("this machine is attached")
	}

	#[test]
	fn pip_files_leave_the_split_tree_unchanged_even_when_a_pip_is_focused() {
		let mut s = session();
		let owner = s.focus_id().unwrap();
		s.split(super::super::Axis::Row);
		let leaf = s.focus_id().unwrap();
		let root = s.tab().unwrap().root.clone();
		let a = open(&mut s, "/tmp/floating-a.rs", Where::Pip);
		assert_eq!(s.tab().unwrap().root, root);
		assert_eq!(s.pip(a.id).unwrap().owner, leaf);
		assert_eq!(s.focus_id(), Some(a.id));
		let b = open(&mut s, "/tmp/floating-b.rs", Where::Pip);
		assert_eq!(s.tab().unwrap().root, root);
		assert_eq!(s.pip(b.id).unwrap().owner, leaf);
		assert_eq!(s.tab().unwrap().root.leaves(), [owner, leaf]);
		assert_eq!(s.tab().unwrap().pips.len(), 2);
	}

	#[test]
	fn default_reuses_the_last_clean_file_block_and_never_a_dirty_one() {
		let mut s = session();
		let shell = s.focus_id().expect("a shell pane");
		let a = open(&mut s, "/tmp/a.rs", Where::Default);
		assert!(a.fresh);
		assert_eq!(s.tab().expect("tab").root.leaves(), [shell, a.id]);
		// Browsing on replaces the clean block; the old file goes back.
		let b = open(&mut s, "/tmp/b.rs", Where::Default);
		assert_eq!(b.id, a.id);
		let block = s.pane(a.id).and_then(Pane::file).expect("file block");
		assert_eq!(block.file, FileRef::local("/tmp/b.rs"));
		assert_eq!(block.back, [FileRef::local("/tmp/a.rs")]);
		// A dirty block is kept: the next file splits.
		s.set_file_dirty(a.id, true);
		let c = open(&mut s, "/tmp/c.rs", Where::Default);
		assert_ne!(c.id, a.id);
		assert_eq!(s.tab().expect("tab").root.leaves().len(), 3);
		// A file already shown is focused, not opened again.
		s.focus(shell);
		let again = open(&mut s, "/tmp/b.rs", Where::Default);
		assert_eq!(again, Opened { id: a.id, fresh: false });
		assert_eq!(s.focus_id(), Some(a.id));
	}

	#[test]
	fn preview_keeps_focus_and_reuses_only_the_preview_block() {
		let mut s = session();
		let shell = s.focus_id().expect("a shell pane");
		let pinned = open(&mut s, "/tmp/pinned.rs", Where::Default);
		s.focus(shell);
		let p = open(&mut s, "/tmp/p1.rs", Where::Preview);
		assert_ne!(p.id, pinned.id, "a pinned block is not a preview slot");
		assert_eq!(s.focus_id(), Some(shell));
		assert!(s.pane(p.id).and_then(Pane::file).is_some_and(|b| b.preview));
		let q = open(&mut s, "/tmp/p2.rs", Where::Preview);
		assert_eq!(q.id, p.id);
		// The first edit pins it; the next preview gets a block of its own.
		s.set_file_dirty(p.id, true);
		assert!(
			s.pane(p.id)
				.and_then(Pane::file)
				.is_some_and(|b| !b.preview)
		);
		let r = open(&mut s, "/tmp/p3.rs", Where::Preview);
		assert_ne!(r.id, p.id);
	}

	#[test]
	fn a_file_open_in_another_tab_is_revealed_there() {
		let mut s = session();
		let a = open(&mut s, "/tmp/a.md", Where::Tab);
		let first = s.nav.active;
		s.new_tab();
		assert_ne!(s.nav.active, first);
		let again = open(&mut s, "/tmp/a.md", Where::Default);
		assert_eq!(again, Opened { id: a.id, fresh: false });
		assert_eq!(s.nav.active, first);
		assert_eq!(s.active_file(), Some(FileRef::local("/tmp/a.md")));
	}

	#[test]
	fn split_opens_on_that_side_of_the_target_not_the_focus() {
		let mut s = session();
		let shell = s.focus_id().expect("a shell pane");
		let other = open(&mut s, "/tmp/other.rs", Where::Beside);
		assert_eq!(s.focus_id(), Some(other.id));
		let a = open(&mut s, "/tmp/a.rs", Where::Split(shell, Dir::Left));
		assert_eq!(s.tab().expect("tab").root.leaves(), [a.id, shell, other.id]);
		assert_eq!(s.focus_id(), Some(a.id));
	}

	#[test]
	fn json_lines_open_in_outline_but_line_links_and_table_text_show_source() {
		let mut s = session();
		let file = FileRef::local("/tmp/events.NDJSON");
		let id = open(&mut s, "/tmp/events.NDJSON", Where::Default).id;
		let mode = |s: &Session, id| s.pane(id).unwrap().file().unwrap().mode;
		assert_eq!(mode(&s, id), Mode::Outline);
		let mut link = Open::new(file, Where::Default);
		link.line = Some(3);
		assert_eq!(s.open_file(&link).unwrap().id, id);
		assert_eq!(mode(&s, id), Mode::Source);
		assert_eq!(s.pane(id).unwrap().file().unwrap().goto, Some((2, 0)));
		assert_eq!(open(&mut s, "/tmp/events.NDJSON", Where::Default).id, id);
		assert_eq!(mode(&s, id), Mode::Source, "revealing a file keeps its mode");
		let table = s.swap_to_table(id).unwrap();
		let text = s.swap_to_text(table).unwrap();
		assert_eq!(mode(&s, text), Mode::Source);
	}

	#[test]
	fn a_glimpsed_csv_switches_between_table_and_text_in_the_glimpse() {
		let mut s = session();
		let text = open(&mut s, "/tmp/people.csv", Where::Glimpse).id;
		assert_eq!(s.glimpse().map(|g| g.pane), Some(text));
		let table = s.swap_to_table(text).expect("a file block");
		assert_eq!(s.glimpse().map(|g| g.pane), Some(table), "the table shows in the glimpse");
		assert_eq!(s.focus_id(), Some(table));
		let back = s.swap_to_text(table).expect("a SQLite block on a file");
		assert_eq!(s.glimpse().map(|g| g.pane), Some(back), "so does the text");
		assert!(s.pane(back).is_some());
	}

	#[test]
	fn a_csv_files_table_and_text_take_each_others_place() {
		use crate::{layout::Corner, session::sqlite::Target};
		let mut s = session();
		let shell = s.focus_id().expect("a shell pane");
		let text = open(&mut s, "/tmp/people.csv", Where::Beside).id;
		let pip = open(&mut s, "/tmp/notes.rs", Where::Beside).id;
		assert!(s.float(pip, Some(text), Some(Corner::TopLeft)));
		s.focus(text);
		let table = s.swap_to_table(text).expect("a file block");
		assert!(s.pane(text).is_none(), "the text block closed");
		assert_eq!(s.tab().expect("tab").root.leaves(), [shell, table]);
		assert_eq!(s.focus_id(), Some(table));
		assert_eq!(s.pip(pip).map(|p| p.owner), Some(table), "PiPs follow the slot");
		let target = s
			.pane(table)
			.and_then(Pane::sqlite)
			.map(|b| b.target.clone());
		assert_eq!(
			target,
			Some(Target::File { path: PathBuf::from("/tmp/people.csv"), read_only: false })
		);
		let back = s.swap_to_text(table).expect("a SQLite block on a file");
		assert!(s.pane(table).is_none(), "the table closed");
		assert_eq!(s.tab().expect("tab").root.leaves(), [shell, back]);
		assert_eq!(s.blocks_showing(&FileRef::local("/tmp/people.csv")), [back]);
		assert_eq!(s.pip(pip).map(|p| p.owner), Some(back));
		// A floating one keeps floating.
		assert!(s.float(back, Some(shell), Some(Corner::TopLeft)));
		let floating = s.swap_to_table(back).expect("a file block");
		assert_eq!(s.pip(floating).map(|p| p.owner), Some(shell));
		assert_eq!(s.focus_id(), Some(floating));
	}

	#[test]
	fn replace_splits_instead_of_losing_unsaved_text() {
		let mut s = session();
		let a = open(&mut s, "/tmp/a.rs", Where::Beside);
		s.set_file_dirty(a.id, true);
		let b = open(&mut s, "/tmp/b.rs", Where::Replace(a.id));
		assert_ne!(b.id, a.id);
		assert!(
			s.pane(a.id)
				.and_then(Pane::file)
				.is_some_and(|x| x.file == FileRef::local("/tmp/a.rs"))
		);
	}

	#[test]
	fn history_walks_back_and_forward() {
		let mut s = session();
		let a = open(&mut s, "/tmp/1.rs", Where::Default);
		open(&mut s, "/tmp/2.rs", Where::Default);
		open(&mut s, "/tmp/3.rs", Where::Default);
		assert!(s.file_history(a.id, false));
		assert_eq!(s.active_file(), Some(FileRef::local("/tmp/2.rs")));
		assert!(s.file_history(a.id, true));
		assert_eq!(s.active_file(), Some(FileRef::local("/tmp/3.rs")));
		assert!(!s.file_history(a.id, true));
	}

	#[test]
	fn moves_follow_files_and_directories() {
		let mut s = session();
		let a = open(&mut s, "/tmp/src/a.rs", Where::Beside);
		let b = open(&mut s, "/tmp/src/deep/b.rs", Where::Beside);
		let moved = s.file_moved(&FileRef::local("/tmp/src"), &FileRef::local("/tmp/lib"));
		assert_eq!(moved, [a.id, b.id]);
		assert_eq!(s.blocks_showing(&FileRef::local("/tmp/lib/deep/b.rs")), [b.id]);
	}

	#[test]
	fn a_note_opens_rendered_beside_the_focus_and_is_never_taken_over() {
		let mut s = session();
		let shell = s.focus_id().expect("a shell pane");
		let cwd = s.pane(shell).expect("shell").dir.path.clone();
		let note = s.new_note().expect("this machine is attached");
		assert_eq!(s.focus_id(), Some(note));
		assert_eq!(s.tab().expect("tab").root.leaves(), [shell, note]);
		let pane = s.pane(note).expect("note pane");
		let block = pane.file().expect("file block");
		assert!(block.is_note());
		assert_eq!((block.kind, block.mode), (Kind::Markdown, Mode::Rendered));
		assert_eq!(pane.dir.path, cwd, "a note works where its neighbor does");
		assert_eq!(pane.label(), UNTITLED_NOTE);
		// Opening a file keeps the note and splits instead.
		let file = open(&mut s, "/tmp/a.rs", Where::Default);
		assert_ne!(file.id, note);
		// Two notes never share an id.
		let other = s.new_note().expect("attached");
		let path = |id| s.pane(id).and_then(Pane::file).map(|b| b.file.clone());
		assert_ne!(path(note), path(other));
	}

	#[test]
	fn a_note_is_named_by_its_first_heading_or_line() {
		assert_eq!(note_title(["", "  ", "# Groceries ##", "milk"]).as_deref(), Some("Groceries"));
		assert_eq!(note_title(["Call **Ana** about `tern`", "## Later"]).as_deref(), Some("Later"));
		assert_eq!(
			note_title(["- [ ] buy [oat milk](https://x.y)"]).as_deref(),
			Some("buy oat milk")
		);
		assert_eq!(note_title(["> 1. quoted _item_"]).as_deref(), Some("quoted item"));
		assert_eq!(note_title(["#hashtag"]).as_deref(), Some("#hashtag"));
		assert_eq!(note_title(["", "   ", "#", "***"]), None);
		let long = "word ".repeat(40);
		let title = note_title([long.as_str()]).expect("a title");
		assert!(title.chars().count() <= TITLE_MAX + 1, "{title}");
		assert!(title.ends_with('…'));
	}

	#[test]
	fn a_note_keeps_its_id_title_and_caret_through_the_structure() {
		let mut s = session();
		let id = s.new_note().expect("attached");
		s.set_note_title(id, Some(String::from("Groceries")));
		s.set_file_view(id, ViewState { line: 3, col: 5, ..ViewState::default() });
		let block = s.pane(id).and_then(Pane::file).expect("note").clone();
		let json = serde_json::to_string(&block.saved()).expect("serializes");
		let back: SavedFile = serde_json::from_str(&json).expect("parses");
		let restored = FileBlock::restore(hosts::LOCAL, &back);
		assert_eq!(restored.file, block.file);
		assert!(restored.is_note());
		assert_eq!(restored.name(), "Groceries");
		assert_eq!((restored.view.line, restored.view.col), (3, 5));
		assert_eq!(restored.mode, Mode::Rendered);
	}

	#[test]
	fn saved_blocks_round_trip() {
		let mut block = FileBlock::new(FileRef::local("/tmp/notes.md"), true);
		block.mode = Mode::Source;
		block.view = ViewState {
			line:    12,
			col:     3,
			sel:     Some((10, 0)),
			top:     4,
			top_col: 2,
			dy:      18.5,
			zoom:    None,
		};
		block.preview = true;
		let json = serde_json::to_string(&block.saved()).expect("serializes");
		let back: SavedFile = serde_json::from_str(&json).expect("parses");
		let restored = FileBlock::restore(hosts::LOCAL, &back);
		assert_eq!(restored.mode, Mode::Source);
		assert_eq!(restored.view, block.view);
		assert!(restored.preview);
		assert_eq!(restored.kind, Kind::Markdown);
	}

	#[test]
	fn a_view_starts_at_a_line_then_its_saved_place_then_the_first_change() {
		let mut s = session();
		// A new look at a file: its first change (the top without one).
		let id = open(&mut s, "/tmp/start-a.rs", Where::Default).id;
		let start = |s: &Session, id| s.pane(id).and_then(Pane::file).map(FileBlock::start);
		assert_eq!(start(&s, id), Some(Start::FirstChange));
		// An explicit line wins over everything.
		let line = Open {
			line: Some(12),
			col: Some(3),
			..Open::new(FileRef::local("/tmp/start-b.rs"), Where::Beside)
		};
		let lined = s.open_file(&line).expect("attached").id;
		assert_ne!(lined, id);
		assert_eq!(start(&s, lined), Some(Start::Goto(11, 2)));
		// Once its view stood somewhere, that is where it goes back to; a
		// line target still wins.
		s.set_file_view(id, ViewState { line: 40, ..ViewState::default() });
		assert_eq!(start(&s, id), Some(Start::Saved));
		let block = s.pane(id).and_then(Pane::file).expect("block").clone();
		let mut restored = FileBlock::restore(hosts::LOCAL, &block.saved());
		assert_eq!(restored.start(), Start::Saved);
		restored.goto = Some((7, 0));
		assert_eq!(restored.start(), Start::Goto(7, 0));
		// The same block shown another file (the glimpse following the tree)
		// is a new look.
		let glimpse = open(&mut s, "/tmp/start-c.rs", Where::Glimpse).id;
		s.set_file_view(glimpse, ViewState { line: 9, ..ViewState::default() });
		let next = open(&mut s, "/tmp/start-d.rs", Where::Glimpse);
		assert_eq!((next.id, next.fresh), (glimpse, true));
		assert_eq!(start(&s, glimpse), Some(Start::FirstChange));
	}

	/// What an open that keeps the focus must leave alone: the tab shown and
	/// each tab's focused block and zoom, the summoned panes, the order the
	/// panes were focused in, the sessions shown, the input broadcast, the
	/// events plugins hear about the focus, and when each file block was last
	/// used.
	#[derive(Debug, PartialEq)]
	struct Untouched {
		shown:        Option<u64>,
		focus:        Option<u64>,
		tabs:         Vec<(u64, u64, bool)>,
		summoned:     Vec<u64>,
		focused:      Vec<u64>,
		visited:      Vec<u64>,
		previous:     Option<u64>,
		broadcast:    bool,
		plugin_focus: Option<u64>,
		focus_events: usize,
		used:         Vec<(u64, u64)>,
	}

	/// `s` as [`Untouched`], for the tabs and file blocks `like` has.
	fn untouched(s: &Session, like: Option<&Untouched>) -> Untouched {
		let has = |id: u64| like.is_none_or(|l| l.tabs.iter().any(|t| t.0 == id));
		let seen = |id: u64| like.is_none_or(|l| l.used.iter().any(|u| u.0 == id));
		Untouched {
			shown:        s.tab().map(|t| t.id),
			focus:        s.focus_id(),
			tabs:         s
				.tabs
				.iter()
				.filter(|t| has(t.id))
				.map(|t| (t.id, t.focus, t.zoomed))
				.collect(),
			summoned:     s.summoned().to_vec(),
			focused:      s.nav.focused.clone(),
			visited:      s.nav.visited.clone(),
			previous:     s.nav.previous_tab,
			broadcast:    s.nav.broadcast,
			plugin_focus: s.plugin.focus,
			focus_events: s
				.plugin
				.events
				.iter()
				.filter(|e| matches!(e, crate::plugins::Event::Focus { .. }))
				.count(),
			used:         s
				.panes
				.iter()
				.filter(|p| seen(p.id))
				.filter_map(|p| Some((p.id, p.file()?.focused_at)))
				.collect(),
		}
	}

	/// A block opened with [`Focus::Keep`] lands where its slot says in the
	/// tab of the pane it goes beside, whichever tab that is, and changes
	/// nothing else: not the tab or session shown, a tab's focused block or
	/// zoom, the summoned panes, the focus order, the broadcast, nor when a
	/// file block was last used.
	#[test]
	fn a_block_opened_keeping_the_focus_leaves_the_session_as_it_was() {
		let mut s = session();
		s.split(Axis::Row);
		s.new_tab();
		let background = s.focus_id().expect("a pane");
		s.split(Axis::Row);
		let away = s.focus_id().expect("a pane");
		s.select_tab(0);
		let here = s.focus_id().expect("a pane");
		let seeded = open(&mut s, "/tmp/kept-seed.rs", Where::Default).id;
		s.focus(here);
		s.toggle_zoom();
		s.toggle_broadcast();
		assert!(s.summon(away), "a pane of the tab that is not shown");
		let before = untouched(&s, None);
		assert_eq!(before.focus, Some(away), "the summoned pane has the keys");
		assert!(before.broadcast && before.tabs.iter().any(|t| t.2), "a broadcast and a zoomed tab");
		let tabs = s.tabs.len();

		let keep = |s: &mut Session, near, how, path: &str| {
			s.open_file_with(&Open::new(FileRef::local(path), how), Focus::Keep(near))
		};
		let mut placed = Vec::new();
		for (near, how, path) in [
			(Some(away), Where::Beside, "/tmp/kept-a.rs"),
			(Some(away), Where::Below, "/tmp/kept-b.rs"),
			(Some(background), Where::Default, "/tmp/kept-c.rs"),
			(None, Where::Beside, "/tmp/kept-d.rs"),
			(None, Where::Preview, "/tmp/kept-e.rs"),
			(Some(away), Where::Tab, "/tmp/kept-f.rs"),
			(None, Where::Tab, "/tmp/kept-g.rs"),
		] {
			let opened = keep(&mut s, near, how, path).expect("opened");
			assert!(opened.fresh, "{path} opened a block");
			assert_eq!(untouched(&s, Some(&before)), before, "{path} left the session alone");
			placed.push(opened.id);
		}
		assert_eq!(s.tabs.len(), tabs + 2, "two blocks got a tab of their own");

		let background_tab = s.tab_of(away).expect("a tab");
		assert!(s.tabs[background_tab].holds(placed[0]), "beside the asking pane, in its tab");
		assert!(s.tabs[background_tab].holds(placed[1]), "below it, in its tab");
		assert!(s.tab().expect("a tab").holds(placed[3]), "with no asking pane, in the tab shown");
		let own = s.tab_of(placed[5]).expect("a tab");
		assert_eq!(s.tabs[own].root.leaves(), [placed[5]], "a tab of its own");
		assert_eq!(own, background_tab + 1, "right after the asking pane's tab");
		assert_eq!(s.tab_of(seeded), s.tab_of(here), "the file open before stayed put");

		// A file open elsewhere is not revealed, and one that cannot be placed
		// without a gesture fails.
		let again = keep(&mut s, None, Where::Default, "/tmp/kept-c.rs").expect("opened");
		assert_eq!((again.id, again.fresh), (placed[2], false), "the block showing it");
		assert_eq!(untouched(&s, Some(&before)), before, "an open file stayed where it was");
		assert_eq!(keep(&mut s, None, Where::Over(here), "/tmp/kept-h.rs"), None);
		assert_eq!(untouched(&s, Some(&before)), before, "a refused open stayed out of the way");

		// A glimpse shows over the tab shown, and gets a tab of its own when
		// asked from a tab that is not shown.
		let glimpse = keep(&mut s, None, Where::Glimpse, "/tmp/kept-i.rs").expect("opened");
		assert_eq!(s.glimpse().map(|g| g.pane), Some(glimpse.id), "over the tab shown");
		assert_eq!(untouched(&s, Some(&before)), before, "a glimpse took no focus");
		let apart = keep(&mut s, Some(away), Where::Glimpse, "/tmp/kept-j.rs").expect("opened");
		assert_eq!(s.tabs[s.tab_of(apart.id).expect("a tab")].root.leaves(), [apart.id]);
		assert_eq!(s.glimpse().map(|g| g.pane), Some(glimpse.id), "the glimpse stayed");
		assert_eq!(untouched(&s, Some(&before)), before, "a tab of its own took no focus");

		// A glimpse that has the focus stays as it is, with its focus, and
		// the new block gets a tab of its own.
		let looked = open(&mut s, "/tmp/kept-k.rs", Where::Glimpse);
		s.focus(looked.id);
		assert_eq!(s.tab().expect("a tab").focus, looked.id, "the glimpse has the focus");
		let focused = untouched(&s, None);
		let tabs = s.tabs.len();
		let next = keep(&mut s, None, Where::Glimpse, "/tmp/kept-l.rs").expect("opened");
		assert_eq!(s.glimpse().map(|g| g.pane), Some(looked.id), "the glimpse stayed");
		assert_eq!(s.tabs.len(), tabs + 1, "a tab of its own");
		assert_ne!(s.tab_of(next.id), s.tab_of(looked.id), "not in the tab with the glimpse");
		assert_eq!(untouched(&s, Some(&focused)), focused, "and so did its focus");
		let reused = keep(&mut s, None, Where::Glimpse, "/tmp/kept-k.rs").expect("opened");
		assert_eq!((reused.id, reused.fresh), (looked.id, false), "the file it shows");
	}
}
