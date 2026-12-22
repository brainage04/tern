//! Pastes that read the system clipboard off the UI thread
//! ([`read_clipboard`]): reading it waits on whichever app holds it (a
//! promised or delayed flavor rendered on request, another X11 or Wayland
//! client's selection), and a slow or hung one held the window for seconds.
//! A paste still waits a moment for its read ([`PASTE_WAIT`]), so the keys
//! typed after it land after it unless that app is slower.

#[cfg(target_os = "linux")]
use std::collections::VecDeque;
#[cfg(native)]
use std::{
	sync::{
		Arc, LazyLock,
		atomic::{AtomicUsize, Ordering},
	},
	time::Duration,
};

use stencil_platform::Clipboard;
use stencil_ui::{Document, InputEvent, NodeId, Tag};

/// A read for [`READER`].
#[cfg(native)]
type Job = Box<dyn FnOnce() + Send>;

/// The thread pastes read the clipboard on, one read at a time in the order
/// they were asked, so pastes land in that order; `None` when it could not
/// start, and reads then run where they are asked.
#[cfg(native)]
static READER: LazyLock<Option<flume::Sender<Job>>> = LazyLock::new(|| {
	let (tx, rx) = flume::unbounded::<Job>();
	let spawned = stencil_thread::Builder::new("clipboard-reader", stencil_thread::Qos::User).spawn(
		move || {
			for job in &rx {
				job();
			}
		},
	);
	match spawned {
		Ok(_) => Some(tx),
		Err(error) => {
			tracing::warn!(%error, "cannot start the clipboard reader");
			None
		},
	}
});

/// How long a paste waits for its clipboard read before the window goes on.
/// The keys typed after a paste wait in the window's event queue meanwhile,
/// so an app whose whole read takes less pastes before them. A slower one is
/// waited for no longer: its paste lands when it answers, and a dead one
/// holds the window this long once.
///
/// Not at all on Windows, where a read waits its turn behind copies whose
/// `EmptyClipboard` waits for the UI thread
/// (`stencil_platform`'s `win/clipboard.rs`).
#[cfg(native)]
pub const PASTE_WAIT: Duration = Duration::from_millis(if cfg!(windows) { 0 } else { 100 });

/// Reads asked of [`READER`] that are still running, or whose result the
/// document has not delivered, so a read asked while an earlier one is still
/// stuck or undelivered neither waits nor lands ahead of it.
#[cfg(native)]
static OPEN_READS: AtomicUsize = AtomicUsize::new(0);

/// One of [`OPEN_READS`], until the reader thread and the document are both
/// done with it.
#[cfg(native)]
struct OpenRead;

#[cfg(native)]
impl OpenRead {
	/// Counts a read, and whether none was open before it.
	fn begin() -> (Self, bool) {
		(Self, OPEN_READS.fetch_add(1, Ordering::AcqRel) == 0)
	}
}

#[cfg(native)]
impl Drop for OpenRead {
	fn drop(&mut self) {
		OPEN_READS.fetch_sub(1, Ordering::AcqRel);
	}
}

/// Reads `reader` (a clipboard [`Clipboard::detach`] answered) with `read`
/// on the clipboard reader thread, then lands what it read with `land` on
/// the UI thread, while `owner` lives. Reads run and land in the order they
/// were asked, a later one waiting for the ones before it. Removing `owner`
/// first drops the read (logged): `land` never runs.
///
/// A read that finishes within [`PASTE_WAIT`] lands before this returns, so
/// the keys that follow it in the window's queue land after it. A slower
/// one, or one asked while an earlier read is still open, lands when it
/// finishes, from [`Document::receive`].
pub fn read_clipboard<T: Send + 'static>(
	ui: &mut Document,
	owner: NodeId,
	reader: Box<dyn Clipboard + Send>,
	read: impl FnOnce(&dyn Clipboard) -> T + Send + 'static,
	land: impl FnOnce(&mut Document, T) + 'static,
) {
	#[cfg(native)]
	read_clipboard_within(ui, owner, reader, read, land, paste_wait());
	// No threads on the web: the read runs where it is asked and lands through
	// the same receiver.
	#[cfg(not(native))]
	{
		let (tx, rx) = flume::bounded(1);
		let mut land = Some(land);
		let wake = ui.receive(owner, rx, move |doc, value| {
			if let Some(land) = land.take() {
				land(doc, value);
			}
		});
		let _span = tracing::debug_span!("clipboard_read_off_ui").entered();
		if tx.send(read(&*reader)).is_ok() {
			wake.wake();
		} else {
			tracing::debug!("a paste's target closed before the clipboard was read: dropped");
		}
	}
}

/// [`PASTE_WAIT`], or what the test on this thread set.
#[cfg(native)]
fn paste_wait() -> Duration {
	#[cfg(test)]
	if let Some(wait) = tests::WAIT.with(std::cell::Cell::get) {
		return wait;
	}
	PASTE_WAIT
}

/// [`read_clipboard`], waiting up to `wait` for the read before it lands
/// later.
#[cfg(native)]
fn read_clipboard_within<T: Send + 'static>(
	ui: &mut Document,
	owner: NodeId,
	reader: Box<dyn Clipboard + Send>,
	read: impl FnOnce(&dyn Clipboard) -> T + Send + 'static,
	land: impl FnOnce(&mut Document, T) + 'static,
	wait: Duration,
) {
	let (tx, rx) = flume::bounded(1);
	let wake = ui.work_wake();
	let (open, alone) = OpenRead::begin();
	let open = Arc::new(open);
	let running = Arc::clone(&open);
	let job = move || {
		let _span = tracing::debug_span!("clipboard_read_off_ui").entered();
		let value = read(&*reader);
		// Before the send: the paste after this one counts it as done.
		drop(running);
		if tx.send(value).is_ok() {
			wake.wake();
		} else {
			tracing::debug!("a paste's target closed before the clipboard was read: dropped");
		}
	};
	match READER.as_ref() {
		Some(thread) => {
			if let Err(flume::SendError(job)) = thread.send(Box::new(job)) {
				job();
			}
		},
		None => job(),
	}
	if alone && let Ok(value) = rx.recv_timeout(wait) {
		if ui.contains(owner) {
			land(ui, value);
		} else {
			tracing::debug!("a paste's target closed before the clipboard was read: dropped");
		}
		return;
	}
	// The read stays open until the reader thread is done with it and the
	// document delivered or dropped it, so a paste asked meanwhile neither
	// waits behind it nor lands ahead of it.
	let mut land = Some((land, open));
	ui.receive(owner, rx, move |doc, value| {
		if let Some((land, _open)) = land.take() {
			land(doc, value);
		}
	});
}

/// Pastes `clipboard`'s plain text into `ui`'s focused text field or edit
/// context: what a paste no part of the document took does
/// ([`Doc::paste`](crate::Doc::paste)). The system clipboard is read off the
/// UI thread ([`read_clipboard`]); its text lands in the field that had
/// focus once read, and is dropped (logged) when focus moved on meanwhile.
/// Whether a field takes the paste.
pub(crate) fn paste_text(ui: &mut Document, clipboard: &dyn Clipboard) -> bool {
	let Some(reader) = clipboard.detach() else {
		return clipboard
			.text()
			.is_some_and(|text| ui.handle_input(InputEvent::Paste(text)));
	};
	let Some(field) = ui.focused().filter(|&node| {
		ui.node(node).tag().is_some_and(Tag::is_text_field) || ui.edit_context(node).is_some()
	}) else {
		return false;
	};
	read_clipboard(
		ui,
		field,
		reader,
		|clipboard| clipboard.text(),
		move |doc, text| {
			let Some(text) = text else {
				return;
			};
			if doc.focused() == Some(field) {
				doc.handle_input(InputEvent::Paste(text));
			} else {
				tracing::debug!("focus left the field before the clipboard was read: paste dropped");
			}
		},
	);
	true
}

/// Middle-click pastes whose primary selection was read, oldest first,
/// waiting for the window to paste them ([`take_primary`]): the node focused
/// when the click asked, and the text.
#[cfg(target_os = "linux")]
#[derive(Default)]
struct PrimaryPastes(VecDeque<(Option<NodeId>, String)>);

/// Reads the primary selection's text off the UI thread for a middle
/// click's paste ([`read_clipboard`]); [`take_primary`] hands it over.
#[cfg(target_os = "linux")]
pub(crate) fn read_primary(ui: &mut Document, reader: Box<dyn Clipboard + Send>) {
	let (root, focused) = (ui.root(), ui.focused());
	read_clipboard(
		ui,
		root,
		reader,
		|primary| primary.text(),
		move |doc, text| {
			let Some(text) = text else {
				return;
			};
			match doc.state_mut::<PrimaryPastes>(root) {
				Some(pastes) => pastes.0.push_back((focused, text)),
				None => doc.set_state(root, PrimaryPastes(VecDeque::from([(focused, text)]))),
			}
		},
	);
}

/// The texts of the middle-click pastes read since the last call
/// ([`read_primary`]), oldest first; one whose click's focus moved on is
/// dropped (logged).
#[cfg(target_os = "linux")]
pub(crate) fn take_primary(ui: &mut Document) -> VecDeque<String> {
	let Some(PrimaryPastes(pastes)) = ui.take_state::<PrimaryPastes>(ui.root()) else {
		return VecDeque::new();
	};
	let focused = ui.focused();
	pastes
		.into_iter()
		.filter_map(|(asked, text)| {
			if asked == focused {
				return Some(text);
			}
			tracing::debug!("focus moved before the primary selection was read: paste dropped");
			None
		})
		.collect()
}

#[cfg(all(test, native))]
mod tests {
	use std::{
		cell::{Cell, RefCell},
		rc::Rc,
		thread,
		time::{Duration, Instant},
	};

	use stencil_platform::ClipboardData;

	use super::*;

	/// The tests share the one reader thread and its open-read count, so they
	/// run one at a time in a test binary that runs tests in threads.
	static SERIAL: parking_lot::Mutex<()> = parking_lot::Mutex::new(());

	thread_local! {
		/// How long [`read_clipboard`] waits on this thread ([`paste_wait`]);
		/// `None` is [`PASTE_WAIT`].
		pub(super) static WAIT: Cell<Option<Duration>> = const { Cell::new(None) };
	}

	/// A document whose one text field has focus.
	fn field_document() -> (Document, NodeId) {
		let mut ui = Document::new();
		let body = ui.body();
		let field = ui.create(Tag::Input);
		ui.append(body, field);
		ui.update(0.0);
		ui.focus(field);
		ui.update(16.0);
		(ui, field)
	}

	/// An app that answers a stalled read once `delay` passed.
	fn answer_after(answer: flume::Sender<()>, delay: Duration) -> thread::JoinHandle<()> {
		stencil_thread::Builder::new("clipboard-owner", stencil_thread::Qos::User)
			.spawn(move || {
				thread::sleep(delay);
				drop(answer);
			})
			.unwrap()
	}

	/// Typing, as the window delivers it to the focused field.
	fn type_text(ui: &mut Document, text: &str) {
		assert!(ui.handle_input(InputEvent::Text(text.to_owned())), "the field took no text");
	}

	/// Drains landed reads until the field holds `want`.
	fn settle(ui: &mut Document, field: NodeId, want: &str) {
		let deadline = Instant::now() + Duration::from_secs(10);
		while ui.input_value(field) != want {
			assert!(
				Instant::now() < deadline,
				"the field holds {:?}, not {want:?}",
				ui.input_value(field)
			);
			thread::sleep(Duration::from_millis(5));
			ui.drain_work();
		}
	}

	/// A system clipboard holding `text` whose reads wait for `gate` to
	/// close (a few seconds at most): an app that copied and stopped
	/// answering.
	#[derive(Clone)]
	struct Stalled {
		gate: flume::Receiver<()>,
		text: &'static str,
	}

	impl Clipboard for Stalled {
		fn text(&self) -> Option<String> {
			let _ = self.gate.recv_timeout(Duration::from_secs(3));
			Some(self.text.to_owned())
		}

		fn data(&self) -> ClipboardData {
			ClipboardData { text: self.text(), ..ClipboardData::default() }
		}

		fn types(&self) -> Vec<String> {
			Vec::new()
		}

		fn flavors(&self, _types: &[&str]) -> Vec<(String, Vec<u8>)> {
			Vec::new()
		}

		fn detach(&self) -> Option<Box<dyn Clipboard + Send>> {
			Some(Box::new(self.clone()))
		}
	}

	#[test]
	fn reads_return_at_once_and_land_in_the_order_asked() {
		let _serial = SERIAL.lock();
		let mut ui = Document::new();
		let root = ui.root();
		let (answer, gate) = flume::bounded::<()>(0);
		let landed = Rc::new(RefCell::new(Vec::new()));
		let started = Instant::now();
		let first = Stalled { gate, text: "first" };
		let second = ClipboardData { text: Some(String::from("second")), ..ClipboardData::default() };
		let readers: [Box<dyn Clipboard + Send>; 2] = [first.detach().unwrap(), Box::new(second)];
		for reader in readers {
			let landed = Rc::clone(&landed);
			read_clipboard(
				&mut ui,
				root,
				reader,
				|clipboard| clipboard.text(),
				move |_, text| {
					landed.borrow_mut().push(text);
				},
			);
		}
		assert!(started.elapsed() < Duration::from_secs(1), "a read waited on the clipboard");
		thread::sleep(Duration::from_millis(100));
		ui.drain_work();
		assert!(landed.borrow().is_empty(), "the second read waits for the first");
		drop(answer);
		let deadline = Instant::now() + Duration::from_secs(10);
		while landed.borrow().len() < 2 {
			assert!(Instant::now() < deadline, "never landed: {:?}", landed.borrow());
			thread::sleep(Duration::from_millis(10));
			ui.drain_work();
		}
		assert_eq!(*landed.borrow(), [Some(String::from("first")), Some(String::from("second"))]);
	}

	#[test]
	fn keys_typed_after_a_slow_paste_land_after_it() {
		let _serial = SERIAL.lock();
		WAIT.set(Some(Duration::from_secs(10)));
		let (mut ui, field) = field_document();
		let (answer, gate) = flume::bounded::<()>(0);
		let owner = answer_after(answer, Duration::from_millis(50));
		assert!(paste_text(&mut ui, &Stalled { gate, text: "pasted " }));
		type_text(&mut ui, "typed");
		assert_eq!(ui.input_value(field), "pasted typed");
		owner.join().unwrap();
	}

	#[test]
	fn an_owner_that_never_answers_holds_the_window_only_for_the_wait() {
		let _serial = SERIAL.lock();
		WAIT.set(Some(Duration::from_millis(30)));
		let (mut ui, field) = field_document();
		let (answer, gate) = flume::bounded::<()>(0);
		let started = Instant::now();
		assert!(paste_text(&mut ui, &Stalled { gate, text: "late" }));
		assert!(started.elapsed() < Duration::from_secs(2), "the window waited on a stalled owner");
		type_text(&mut ui, "typed");
		assert_eq!(ui.input_value(field), "typed");
		drop(answer);
		settle(&mut ui, field, "typedlate");
	}

	#[test]
	fn a_paste_after_a_timed_out_read_lands_after_it() {
		let _serial = SERIAL.lock();
		let (mut ui, field) = field_document();
		let (answer, gate) = flume::bounded::<()>(0);
		WAIT.set(Some(Duration::from_millis(30)));
		assert!(paste_text(&mut ui, &Stalled { gate, text: "first " }));
		drop(answer);
		// The first read finished on the reader thread but is not delivered.
		thread::sleep(Duration::from_millis(100));
		WAIT.set(Some(Duration::from_secs(10)));
		let (second, second_gate) = flume::bounded::<()>(0);
		drop(second);
		assert!(paste_text(&mut ui, &Stalled { gate: second_gate, text: "second" }));
		settle(&mut ui, field, "first second");
	}

	#[test]
	fn a_paste_behind_a_stuck_read_whose_field_closed_does_not_wait() {
		const WAITED: Duration = Duration::from_secs(1);
		let _serial = SERIAL.lock();
		WAIT.set(Some(Duration::ZERO));
		let (mut ui, field) = field_document();
		let (answer, gate) = flume::bounded::<()>(0);
		assert!(paste_text(&mut ui, &Stalled { gate: gate.clone(), text: "closed" }));
		ui.remove(field);
		drop(ui);

		let (mut ui, field) = field_document();
		WAIT.set(Some(WAITED));
		let started = Instant::now();
		assert!(paste_text(&mut ui, &Stalled { gate, text: "second" }));
		assert!(started.elapsed() < WAITED, "waited behind the stuck read");
		drop(answer);
		settle(&mut ui, field, "second");
	}

	#[cfg(not(windows))]
	#[test]
	fn the_production_wait_covers_a_slow_owner() {
		let _serial = SERIAL.lock();
		WAIT.set(None);
		let (mut ui, field) = field_document();
		let (answer, gate) = flume::bounded::<()>(0);
		let owner = answer_after(answer, Duration::from_millis(20));
		assert!(paste_text(&mut ui, &Stalled { gate, text: "pasted " }));
		type_text(&mut ui, "typed");
		assert_eq!(ui.input_value(field), "pasted typed");
		owner.join().unwrap();
	}

	#[test]
	fn a_paste_behind_a_stalled_read_does_not_wait_again() {
		let _serial = SERIAL.lock();
		let (mut ui, field) = field_document();
		let (answer, gate) = flume::bounded::<()>(0);
		WAIT.set(Some(Duration::from_millis(30)));
		assert!(paste_text(&mut ui, &Stalled { gate, text: "first " }));
		WAIT.set(Some(Duration::from_secs(10)));
		let (second, second_gate) = flume::bounded::<()>(0);
		drop(second);
		let started = Instant::now();
		assert!(paste_text(&mut ui, &Stalled { gate: second_gate, text: "second" }));
		assert!(started.elapsed() < Duration::from_secs(2), "a read behind a stalled one waited");
		drop(answer);
		settle(&mut ui, field, "first second");
	}
}
