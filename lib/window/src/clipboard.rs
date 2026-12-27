//! Pastes that read the system clipboard off the UI thread
//! ([`read_clipboard`]): reading it waits on whichever app holds it (a
//! promised or delayed flavor rendered on request, another X11 or Wayland
//! client's selection), and a slow or hung one held the window for seconds.

#[cfg(native)]
use std::sync::LazyLock;

use stencil_platform::Clipboard;
#[cfg(target_os = "linux")]
use stencil_platform::ClipboardData;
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

/// Reads `reader` (a clipboard [`Clipboard::detach`] answered) with `read`
/// on the clipboard reader thread, then lands what it read with `land` on
/// the UI thread, while `owner` lives. Reads run and land in the order they
/// were asked, a later one waiting for the ones before it. Removing `owner`
/// first drops the read (logged): `land` never runs.
pub fn read_clipboard<T: Send + 'static>(
	ui: &mut Document,
	owner: NodeId,
	reader: Box<dyn Clipboard + Send>,
	read: impl FnOnce(&dyn Clipboard) -> T + Send + 'static,
	land: impl FnOnce(&mut Document, T) + 'static,
) {
	let (tx, rx) = flume::bounded(1);
	let mut land = Some(land);
	let wake = ui.receive(owner, rx, move |doc, value| {
		if let Some(land) = land.take() {
			land(doc, value);
		}
	});
	let job = move || {
		let _span = tracing::debug_span!("clipboard_read_off_ui").entered();
		if tx.send(read(&*reader)).is_ok() {
			wake.wake();
		} else {
			tracing::debug!("a paste's target closed before the clipboard was read: dropped");
		}
	};
	#[cfg(native)]
	if let Some(thread) = READER.as_ref() {
		if let Err(flume::SendError(job)) = thread.send(Box::new(job)) {
			job();
		}
		return;
	}
	job();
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

/// The primary selection as a middle click pastes it: its text alone, read
/// off the UI thread as the system clipboard is.
#[cfg(target_os = "linux")]
pub(crate) struct Primary(pub(crate) Box<dyn Clipboard + Send>);

#[cfg(target_os = "linux")]
impl Clipboard for Primary {
	fn text(&self) -> Option<String> {
		self.0.text()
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
		Some(Box::new(Self(self.0.detach()?)))
	}

	fn is_primary(&self) -> bool {
		true
	}
}

#[cfg(all(test, native))]
mod tests {
	use std::{
		cell::RefCell,
		rc::Rc,
		thread,
		time::{Duration, Instant},
	};

	use stencil_platform::ClipboardData;

	use super::*;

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
}
